/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Waiting for running services to apply changes. Each service serves a
//! debug socket (`run/<service>.sock`) with a line protocol: one request
//! line (`list`, `reload [NAME...]`), one JSON line back. A reload makes the
//! service re-read its source now and returns once nothing is outstanding.

use std::io::BufRead;
use std::io::BufReader;
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use anyhow::ensure;
use serde_json::Value;
use strum::VariantArray;

use crate::deployment::LocalDeployment;
use crate::services;
use crate::services::Service;

/// Send one request line to a debug socket and read the JSON reply.
pub(crate) fn request(socket: &Path, line: &str, timeout: Duration) -> Result<Value> {
    let mut stream = UnixStream::connect(socket)
        .with_context(|| format!("connecting to {}", socket.display()))?;
    stream
        .set_read_timeout(Some(timeout))
        .and_then(|()| stream.set_write_timeout(Some(timeout)))
        .and_then(|()| stream.write_all(format!("{line}\n").as_bytes()))
        .with_context(|| format!("sending {line:?} to {}", socket.display()))?;
    let mut reply = String::new();
    BufReader::new(stream)
        .read_line(&mut reply)
        .with_context(|| format!("waiting for {} to answer {line:?}", socket.display()))?;
    if reply.is_empty() {
        bail!("{} closed the connection", socket.display());
    }
    serde_json::from_str(&reply).with_context(|| format!("parsing reply {reply:?}"))
}

/// What one service reported for a reload request.
pub(crate) struct ServiceReload {
    pub(crate) service: Service,
    /// The reply's `reloads` object: `{name: {"ok", "state" | "error"}}`.
    pub(crate) reloads: serde_json::Map<String, Value>,
    /// Requested reloads this service does not serve.
    pub(crate) missing: Vec<String>,
}

/// Reload `names` (every reload the service serves when empty) on every
/// running service, concurrently. Errors name each service and reload that
/// failed.
pub(crate) fn reload_running(
    deployment: &LocalDeployment,
    names: &[String],
    timeout: Duration,
) -> Result<Vec<ServiceReload>> {
    let running: Vec<Service> = Service::VARIANTS
        .iter()
        .copied()
        .filter(|s| services::is_running(deployment, *s))
        .collect();
    let results: Vec<Result<ServiceReload>> = thread::scope(|scope| {
        let handles: Vec<_> = running
            .iter()
            .map(|service| {
                let socket = services::debug_socket(deployment, *service);
                scope.spawn(move || match socket? {
                    Some(socket) => reload_one(*service, &socket, names, timeout),
                    None => bail!(
                        "{service} has no debug socket, as its binary predates \
                         --debug-socket, so it cannot reload on request; restart it \
                         from a newer binary"
                    ),
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| {
                h.join()
                    .unwrap_or_else(|_| Err(anyhow!("reload thread panicked")))
            })
            .collect()
    });
    let mut reloaded = Vec::new();
    let mut errors = Vec::new();
    let mut unreachable = false;
    for result in results {
        match result {
            Ok(s) => {
                errors.extend(failures(&s));
                reloaded.push(s);
            }
            Err(e) => {
                unreachable = true;
                errors.push(format!("{e:#}"));
            }
        }
    }
    // A name no running service serves is a mistake, not a wait that is
    // already over. A service that did not answer may serve it, so only
    // check when every one did.
    if !unreachable && !reloaded.is_empty() {
        errors.extend(
            names
                .iter()
                .filter(|name| reloaded.iter().all(|s| s.missing.contains(name)))
                .map(|name| format!("no running service has a {name} reload")),
        );
    }
    if !errors.is_empty() {
        bail!("{}", errors.join("\n"));
    }
    Ok(reloaded)
}

fn reload_one(
    service: Service,
    socket: &Path,
    names: &[String],
    timeout: Duration,
) -> Result<ServiceReload> {
    // One budget for both requests.
    let deadline = Instant::now() + timeout;
    let remaining = || {
        deadline
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
            .ok_or_else(|| anyhow!("{service}: timed out"))
    };
    let listed = request(socket, "list", remaining()?).with_context(|| format!("{service}"))?;
    let Some(served) = listed["reloads"].as_array() else {
        bail!(
            "{service}: {}",
            listed["error"].as_str().unwrap_or("malformed list reply")
        );
    };
    let served: Vec<String> = served
        .iter()
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect();
    let (wanted, missing): (Vec<String>, Vec<String>) = if names.is_empty() {
        (served.clone(), Vec::new())
    } else {
        names.iter().cloned().partition(|n| served.contains(n))
    };
    if wanted.is_empty() {
        return Ok(ServiceReload {
            service,
            reloads: serde_json::Map::new(),
            missing,
        });
    }
    let reply = request(
        socket,
        &format!("reload {}", wanted.join(" ")),
        remaining()?,
    )
    .with_context(|| format!("{service}"))?;
    let reloads = match reply.get("reloads") {
        Some(Value::Object(map)) => map.clone(),
        _ => bail!(
            "{service}: {}",
            reply["error"].as_str().unwrap_or("malformed reload reply")
        ),
    };
    let unanswered: Vec<&str> = wanted
        .iter()
        .filter(|name| !reloads.contains_key(*name))
        .map(String::as_str)
        .collect();
    ensure!(
        unanswered.is_empty(),
        "{service}: the reply has no result for {}",
        unanswered.join(", ")
    );
    Ok(ServiceReload {
        service,
        reloads,
        missing,
    })
}

/// One line per failed reload: `<service>: <reload>: <error>`.
fn failures(s: &ServiceReload) -> Vec<String> {
    s.reloads
        .iter()
        .filter(|(_, v)| v["ok"] != Value::Bool(true))
        .map(|(name, v)| {
            format!(
                "{}: {name}: {}",
                s.service,
                v["error"].as_str().unwrap_or("failed")
            )
        })
        .collect()
}

/// `<service>: reloaded a, b` lines, plus a note for each service that does
/// not serve a requested reload.
pub(crate) fn summary(reloaded: &[ServiceReload]) -> Vec<String> {
    let mut lines = Vec::new();
    for s in reloaded {
        if !s.reloads.is_empty() {
            let names: Vec<&str> = s.reloads.keys().map(String::as_str).collect();
            lines.push(format!("{}: reloaded {}", s.service, names.join(", ")));
        }
        for name in &s.missing {
            lines.push(format!("{}: has no {name} reload", s.service));
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixListener;

    use serde_json::json;

    use super::*;

    #[test]
    fn request_sends_a_line_and_parses_the_reply() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("test.sock");
        let listener = UnixListener::bind(&socket).expect("bind");
        let reply = thread::scope(|scope| {
            scope.spawn(|| {
                let (stream, _) = listener.accept().expect("accept");
                let mut line = String::new();
                BufReader::new(&stream).read_line(&mut line).expect("read");
                let mut stream = stream;
                writeln!(stream, "{}", json!({"ok": true, "echo": line.trim_end()}))
                    .expect("write");
            });
            request(&socket, "reload config", Duration::from_secs(5)).expect("request")
        });
        assert_eq!(
            reply["echo"], "reload config",
            "the request line arrives as sent"
        );
    }

    #[test]
    fn failures_name_the_service_and_reload() {
        let s = ServiceReload {
            service: Service::Slapi,
            reloads: json!({
                "acls": {"ok": true, "state": {}},
                "config": {"ok": false, "error": "repo repo failed"},
            })
            .as_object()
            .expect("object")
            .clone(),
            missing: vec!["knobs".to_owned()],
        };
        assert_eq!(failures(&s), ["slapi: config: repo repo failed"]);
        assert_eq!(
            summary(&[s]),
            ["slapi: reloaded acls, config", "slapi: has no knobs reload"]
        );
    }
}
