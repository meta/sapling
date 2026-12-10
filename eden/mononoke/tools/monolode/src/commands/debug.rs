/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! `debug`: observe server state through the same clients a user would,
//! with wait semantics for tests. Output is part of the test surface:
//! one line on success, last observed value (and client error) on timeout.

use std::process::Command;
use std::process::Stdio;
use std::time::Duration;
use std::time::Instant;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use clap::Subcommand;

use crate::clients;
use crate::deployment::Binary;
use crate::deployment::LocalDeployment;
use crate::services;
use crate::services::Service;

#[derive(clap::Args)]
pub(crate) struct ScsArgs {
    #[command(subcommand)]
    pub(crate) command: ScsCommand,
}

#[derive(Subcommand)]
pub(crate) enum ScsCommand {
    /// Wait until a bookmark exists (and optionally at an expected commit)
    BookmarkWait(BookmarkWaitArgs),
}

#[derive(clap::Args)]
pub(crate) struct BookmarkWaitArgs {
    /// Repository name
    #[arg(short = 'R', long)]
    repo: String,
    /// Bookmark name
    #[arg(short = 'B', long)]
    bookmark: String,
    /// Wait until the bookmark is at this commit, not just present
    #[arg(long)]
    expect: Option<String>,
    /// Seconds to wait before failing
    #[arg(long, default_value_t = 60)]
    timeout: u64,
}

/// How long a lookup may run past the deadline before it is killed, so one
/// started just before the deadline still gets to answer.
const LOOKUP_GRACE: Duration = Duration::from_secs(5);

/// The outcome of one `scsc lookup`.
enum Lookup {
    /// It printed the bookmark's commit.
    Found(String),
    /// It failed, or was killed for running too long, with this error.
    Failed(String),
}

/// Run one lookup, killing it if it is still running at `kill_at`.
fn lookup(cmd: &mut Command, kill_at: Instant) -> Result<Lookup> {
    let mut child = cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    // The output is a line or a short error, well under a pipe buffer, so
    // waiting before reading cannot leave the child blocked on a full pipe.
    while child.try_wait()?.is_none() {
        if Instant::now() >= kill_at {
            child.kill().ok();
            child.wait().ok();
            return Ok(Lookup::Failed(
                "lookup did not finish in time and was killed".to_owned(),
            ));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let output = child.wait_with_output()?;
    Ok(if output.status.success() {
        Lookup::Found(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    } else {
        Lookup::Failed(String::from_utf8_lossy(&output.stderr).trim().to_owned())
    })
}

pub(crate) fn scs(deployment: &LocalDeployment, args: ScsArgs) -> Result<()> {
    match args.command {
        ScsCommand::BookmarkWait(args) => bookmark_wait(deployment, args),
    }
}

fn bookmark_wait(deployment: &LocalDeployment, args: BookmarkWaitArgs) -> Result<()> {
    wait_for_bookmark(deployment, args, LOOKUP_GRACE)
}

fn wait_for_bookmark(
    deployment: &LocalDeployment,
    args: BookmarkWaitArgs,
    grace: Duration,
) -> Result<()> {
    let scsc = deployment.binary(Binary::Scsc)?;
    let addr = services::read_addr(deployment, Service::Scs)
        .ok_or_else(|| anyhow!("scs is not running (no bound address)"))?;
    let deadline = Instant::now() + Duration::from_secs(args.timeout);
    let mut last = String::from("<absent>");
    loop {
        let mut cmd = Command::new(&scsc);
        cmd.envs(clients::scsc_env(deployment)).args([
            "--host",
            &addr,
            "lookup",
            "-S",
            "bonsai",
            "-R",
            &args.repo,
            "-B",
            &args.bookmark,
        ]);
        let kill_at = deadline.max(Instant::now() + grace);
        let error = match lookup(&mut cmd, kill_at)
            .with_context(|| format!("running {}", scsc.display()))?
        {
            Lookup::Found(commit) => {
                if args.expect.as_deref().is_none_or(|e| e == commit) {
                    println!("bookmark {} at {}", args.bookmark, commit);
                    return Ok(());
                }
                last = commit;
                None
            }
            Lookup::Failed(error) => Some(error),
        };
        if Instant::now() >= deadline {
            let error = error
                .map(|e| format!("; last scsc error: {e}"))
                .unwrap_or_default();
            bail!(
                "bookmark {} in {} not ready within {}s; last observed: {}{}",
                args.bookmark,
                args.repo,
                args.timeout,
                last,
                error
            );
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::deployment::BinaryMode;
    use crate::deployment::DeploymentState;
    use crate::test_util::retry_while_busy;

    /// A deployment whose `scsc` is a shell script with this body.
    fn deployment_with_scsc(dir: &std::path::Path, script: &str) -> LocalDeployment {
        let deployment = LocalDeployment {
            dir: dir.to_path_buf(),
            state: DeploymentState {
                version: 1,
                deployment: "test".to_owned(),
                binary_mode: BinaryMode::BinDir,
                buck_mode: None,
                checkout: None,
                ports: Default::default(),
            },
        };
        let scsc = dir.join("scsc");
        std::fs::write(&scsc, format!("#!/bin/sh\n{script}\n")).expect("write scsc");
        std::fs::set_permissions(&scsc, std::fs::Permissions::from_mode(0o755))
            .expect("make scsc executable");
        std::fs::write(
            dir.join("binaries.txt"),
            format!("scsc={}\n", scsc.display()),
        )
        .expect("binaries.txt");
        std::fs::create_dir_all(deployment.run_dir()).expect("run dir");
        std::fs::write(deployment.run_dir().join("scs.addr"), "[::1]:1\n").expect("scs.addr");
        deployment
    }

    fn wait_args(expect: Option<&str>) -> BookmarkWaitArgs {
        BookmarkWaitArgs {
            repo: "repo".to_owned(),
            bookmark: "main".to_owned(),
            expect: expect.map(str::to_owned),
            timeout: 0,
        }
    }

    #[test]
    fn bookmark_wait_reports_the_client_error_on_timeout() {
        let dir = tempfile::tempdir().expect("tempdir");
        let deployment =
            deployment_with_scsc(dir.path(), "echo 'error: repo not found' >&2; exit 1");
        let err = retry_while_busy(|| bookmark_wait(&deployment, wait_args(None)))
            .expect_err("lookup keeps failing");
        assert_eq!(
            err.to_string(),
            "bookmark main in repo not ready within 0s; last observed: <absent>; \
             last scsc error: error: repo not found"
        );
    }

    #[test]
    fn bookmark_wait_kills_a_hung_lookup() {
        let dir = tempfile::tempdir().expect("tempdir");
        let deployment = deployment_with_scsc(dir.path(), "exec sleep 30");
        let started = Instant::now();
        let err = retry_while_busy(|| {
            wait_for_bookmark(&deployment, wait_args(None), Duration::from_millis(200))
        })
        .expect_err("the lookup never answers");
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the hung lookup is killed rather than waited for"
        );
        assert_eq!(
            err.to_string(),
            "bookmark main in repo not ready within 0s; last observed: <absent>; \
             last scsc error: lookup did not finish in time and was killed"
        );
    }

    #[test]
    fn bookmark_wait_reports_the_last_value_without_an_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let deployment = deployment_with_scsc(dir.path(), "echo abc");
        retry_while_busy(|| bookmark_wait(&deployment, wait_args(Some("abc"))))
            .expect("bookmark at expected commit");
        let err = retry_while_busy(|| bookmark_wait(&deployment, wait_args(Some("def"))))
            .expect_err("bookmark at another commit");
        assert_eq!(
            err.to_string(),
            "bookmark main in repo not ready within 0s; last observed: abc",
            "a lookup that succeeds at another commit is not a client error"
        );
    }
}

#[derive(clap::Args)]
pub(crate) struct ReloadArgs {
    /// Reloads to run (config, acls, knobs, bookmarks); all when omitted
    names: Vec<String>,
    /// Seconds to wait before failing
    #[arg(long, default_value_t = 60)]
    timeout: u64,
}

/// Reload the named changes (or everything) on every running service.
pub(crate) fn reload(deployment: &LocalDeployment, args: ReloadArgs, json: bool) -> Result<()> {
    let reloaded =
        crate::reload::reload_running(deployment, &args.names, Duration::from_secs(args.timeout))?;
    if json {
        let by_service: serde_json::Map<String, serde_json::Value> = reloaded
            .iter()
            .map(|s| {
                (
                    s.service.to_string(),
                    serde_json::json!({"reloads": s.reloads, "missing": s.missing}),
                )
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&by_service)?);
    } else {
        for line in crate::reload::summary(&reloaded) {
            println!("{line}");
        }
    }
    Ok(())
}
