/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use anyhow::Result;
use anyhow::anyhow;
use mononoke_macros::mononoke;
use serde_json::Value;
use serde_json::json;
use tokio::io::AsyncBufReadExt;
use tokio::io::AsyncWriteExt;
use tokio::io::BufReader;
use tokio::net::UnixStream;
use tokio::sync::Barrier;

use super::*;

/// Registers a reload called `name` that returns `state` and counts its runs.
fn counting_reload(
    commands: &DebugCommands,
    name: &str,
    state: Value,
) -> Result<(DebugRegistration, Arc<AtomicUsize>)> {
    let runs = Arc::new(AtomicUsize::new(0));
    let registration = commands.register_reload(name, {
        let runs = runs.clone();
        move || {
            runs.fetch_add(1, Ordering::SeqCst);
            let state = state.clone();
            async move { Ok(state) }
        }
    })?;
    Ok((registration, runs))
}

#[mononoke::test]
async fn test_list_reports_the_commands_and_reloads_sorted() -> Result<()> {
    let commands = DebugCommands::default();
    let _config = counting_reload(&commands, "config", json!({}))?;
    let _acls = counting_reload(&commands, "acls", json!({}))?;
    assert_eq!(
        commands.respond("list\n").await,
        json!({"ok": true, "commands": ["list", "reload"], "reloads": ["acls", "config"]})
    );
    Ok(())
}

#[mononoke::test]
async fn test_reload_runs_every_reload_or_the_named_ones() -> Result<()> {
    let commands = DebugCommands::default();
    let (_config, config_runs) = counting_reload(&commands, "config", json!({"repos": {}}))?;
    let (_acls, acls_runs) = counting_reload(&commands, "acls", json!({"hash": "ab"}))?;

    assert_eq!(
        commands.respond("reload").await,
        json!({"ok": true, "reloads": {
            "acls": {"ok": true, "state": {"hash": "ab"}},
            "config": {"ok": true, "state": {"repos": {}}},
        }})
    );
    assert_eq!(config_runs.load(Ordering::SeqCst), 1);
    assert_eq!(acls_runs.load(Ordering::SeqCst), 1);

    assert_eq!(
        commands.respond("reload acls acls").await,
        json!({"ok": true, "reloads": {"acls": {"ok": true, "state": {"hash": "ab"}}}})
    );
    assert_eq!(
        acls_runs.load(Ordering::SeqCst),
        2,
        "a repeated name runs once"
    );
    assert_eq!(
        config_runs.load(Ordering::SeqCst),
        1,
        "an unnamed reload does not run"
    );
    Ok(())
}

#[mononoke::test]
async fn test_reload_with_none_registered_is_ok() {
    assert_eq!(
        DebugCommands::default().respond("reload").await,
        json!({"ok": true, "reloads": {}})
    );
}

#[mononoke::test]
async fn test_reloads_run_at_once() -> Result<()> {
    let commands = DebugCommands::default();
    // Each reload waits for the other, so they finish only if they run at once.
    let barrier = Arc::new(Barrier::new(2));
    let mut registrations = Vec::new();
    for name in ["first", "second"] {
        let barrier = barrier.clone();
        registrations.push(commands.register_reload(name, move || {
            let barrier = barrier.clone();
            async move {
                barrier.wait().await;
                Ok(json!(null))
            }
        })?);
    }
    let response = tokio::time::timeout(Duration::from_secs(60), commands.respond("reload"))
        .await
        .expect("reloads run at once");
    assert_eq!(response["ok"], true);
    Ok(())
}

#[mononoke::test]
async fn test_failed_reload_reports_its_error_and_state() -> Result<()> {
    let commands = DebugCommands::default();
    let _with_state = commands.register_reload("with_state", || async {
        Err(ReloadError::with_state(
            anyhow!("repo a failed").context("1 repo failed to build"),
            json!({"repos": {"a": {"state": "failed"}}}),
        ))
    })?;
    let _without_state = commands.register_reload("without_state", || async {
        Err(anyhow!("source unreadable").into())
    })?;
    let (_fine, _) = counting_reload(&commands, "fine", json!(1))?;

    assert_eq!(
        commands.respond("reload").await,
        json!({"ok": false, "reloads": {
            "fine": {"ok": true, "state": 1},
            "with_state": {
                "ok": false,
                "error": "1 repo failed to build: repo a failed",
                "state": {"repos": {"a": {"state": "failed"}}},
            },
            "without_state": {"ok": false, "error": "source unreadable", "state": null},
        }})
    );
    Ok(())
}

#[mononoke::test]
async fn test_unknown_commands_and_reloads_are_errors() -> Result<()> {
    let commands = DebugCommands::default();
    let (_acls, acls_runs) = counting_reload(&commands, "acls", json!({}))?;
    assert_eq!(
        commands.respond("frobnicate config").await,
        json!({"ok": false, "error": "unknown command: frobnicate"})
    );
    assert_eq!(
        commands.respond("reload acls nope").await,
        json!({"ok": false, "error": "unknown reload: nope"})
    );
    assert_eq!(
        acls_runs.load(Ordering::SeqCst),
        0,
        "no reload runs when one name is unknown"
    );
    assert_eq!(
        commands.respond("  \n").await,
        json!({"ok": false, "error": "empty request"})
    );
    Ok(())
}

#[mononoke::test]
fn test_registration_names_one_reload_until_dropped() -> Result<()> {
    let commands = DebugCommands::default();
    let (registration, _) = counting_reload(&commands, "config", json!({}))?;
    assert!(
        counting_reload(&commands, "config", json!({})).is_err(),
        "a name is registered once"
    );
    assert!(counting_reload(&commands, "two words", json!({})).is_err());
    assert!(counting_reload(&commands, "", json!({})).is_err());

    drop(registration);
    assert_eq!(
        commands.list()["reloads"],
        json!([]),
        "dropping unregisters"
    );
    let _again = counting_reload(&commands, "config", json!({}))?;
    Ok(())
}

/// Sends `requests` on one connection to the socket at `path` and reads one
/// response line for each.
async fn exchange(path: &Path, requests: &[u8], responses: usize) -> Result<Vec<Value>> {
    let stream = UnixStream::connect(path).await?;
    let (reader, mut writer) = stream.into_split();
    writer.write_all(requests).await?;
    let mut lines = BufReader::new(reader).lines();
    let mut parsed = Vec::new();
    for _ in 0..responses {
        let line = lines
            .next_line()
            .await?
            .context("a response for each request")?;
        parsed.push(serde_json::from_str(&line)?);
    }
    Ok(parsed)
}

#[mononoke::test]
async fn test_socket_answers_requests_in_order() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("debug.sock");
    let commands = DebugCommands::default();
    let (_acls, _) = counting_reload(&commands, "acls", json!({"hash": "ab"}))?;
    serve(&path, commands, &Handle::current())?;

    let responses = exchange(&path, b"list\nreload acls\n\xff\nnope\n", 4).await?;
    assert_eq!(
        responses,
        vec![
            json!({"ok": true, "commands": ["list", "reload"], "reloads": ["acls"]}),
            json!({"ok": true, "reloads": {"acls": {"ok": true, "state": {"hash": "ab"}}}}),
            json!({"ok": false, "error": "request is not UTF-8"}),
            json!({"ok": false, "error": "unknown command: nope"}),
        ]
    );
    let again = exchange(&path, b"reload\n", 1).await?;
    assert_eq!(again[0]["ok"], true, "a second connection is served too");
    Ok(())
}

#[mononoke::test]
async fn test_socket_replaces_an_old_socket() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("debug.sock");
    drop(std::os::unix::net::UnixListener::bind(&path)?);
    assert!(path.exists(), "a closed listener leaves its socket file");

    serve(&path, DebugCommands::default(), &Handle::current())?;
    let responses = exchange(&path, b"list\n", 1).await?;
    assert_eq!(responses[0]["ok"], true);
    Ok(())
}

#[mononoke::test]
async fn test_socket_does_not_replace_a_served_socket() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("debug.sock");
    let _live = std::os::unix::net::UnixListener::bind(&path)?;
    assert!(
        serve(&path, DebugCommands::default(), &Handle::current()).is_err(),
        "a socket another process still serves is not taken over"
    );
    assert!(
        std::os::unix::net::UnixStream::connect(&path).is_ok(),
        "it is kept"
    );
    Ok(())
}

#[mononoke::test]
async fn test_socket_does_not_replace_another_file() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("debug.sock");
    std::fs::write(&path, "data")?;
    assert!(serve(&path, DebugCommands::default(), &Handle::current()).is_err());
    assert_eq!(std::fs::read_to_string(&path)?, "data", "the file is kept");
    Ok(())
}
