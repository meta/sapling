/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Debug commands served on an opt-in Unix domain socket (`--debug-socket`).
//!
//! Each request is one line: a command name and its space-separated
//! arguments. Each response is one line of JSON. A connection may send
//! several requests in turn, and the responses come back in order.
//!
//! - `list`: `{"ok": true, "commands": [...], "reloads": [...]}`, sorted.
//! - `reload [NAME...]`: runs the named reloads, or every reload, at once:
//!   `{"ok": <all ok>, "reloads": {"<name>": {"ok": true, "state": <value>}}}`,
//!   where a failed reload's entry is
//!   `{"ok": false, "error": "<message>", "state": <value or null>}`.
//!
//! An unknown command or reload is `{"ok": false, "error": "unknown ..."}`.
//! There is no server-side timeout: the client bounds the wait.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fmt::Display;
use std::future::Future;
use std::io::ErrorKind;
use std::os::unix::fs::FileTypeExt;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::Weak;
use std::time::Duration;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use anyhow::ensure;
use futures::FutureExt;
use futures::future::BoxFuture;
use futures::stream;
use futures::stream::StreamExt;
use mononoke_macros::mononoke;
use serde_json::Value;
use serde_json::json;
use tokio::io::AsyncBufReadExt;
use tokio::io::AsyncWriteExt;
use tokio::io::BufReader;
use tokio::net::UnixListener;
use tokio::net::UnixStream;
use tokio::runtime::Handle;
use tracing::debug;
use tracing::info;
use tracing::warn;

/// The commands every server answers.
const COMMANDS: [&str; 2] = ["list", "reload"];

/// How long to wait before accepting again after a failed accept, which
/// fails again at once while, say, the process is out of file descriptors.
const ACCEPT_RETRY_DELAY: Duration = Duration::from_millis(100);

/// Why a reload failed, with the state the component reached if it has one.
#[derive(Debug)]
pub struct ReloadError {
    pub error: anyhow::Error,
    pub state: Option<Value>,
}

impl ReloadError {
    /// A failure that still reports the state the component reached.
    pub fn with_state(error: anyhow::Error, state: Value) -> Self {
        Self {
            error,
            state: Some(state),
        }
    }
}

impl From<anyhow::Error> for ReloadError {
    fn from(error: anyhow::Error) -> Self {
        Self { error, state: None }
    }
}

type Reload = Arc<dyn Fn() -> BoxFuture<'static, Result<Value, ReloadError>> + Send + Sync>;

type Reloads = Mutex<BTreeMap<String, Reload>>;

/// The debug commands a process serves. Components extend them by registering
/// reloads under a name.
#[derive(Clone, Default)]
pub struct DebugCommands {
    reloads: Arc<Reloads>,
}

/// Keeps a registered reload served; dropping it unregisters the reload.
#[must_use = "dropping the registration unregisters the reload"]
pub struct DebugRegistration {
    reloads: Weak<Reloads>,
    name: String,
}

impl Drop for DebugRegistration {
    fn drop(&mut self) {
        if let Some(reloads) = self.reloads.upgrade() {
            reloads
                .lock()
                .expect("debug reloads poisoned")
                .remove(&self.name);
        }
    }
}

impl DebugCommands {
    /// Registers the reload called `name`: a function that makes a component
    /// re-read its source now, waits until nothing is outstanding, and returns
    /// the state the component loaded. Fails if `name` is taken or is not one
    /// word.
    pub fn register_reload<F, Fut>(&self, name: &str, reload: F) -> Result<DebugRegistration>
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Value, ReloadError>> + Send + 'static,
    {
        ensure!(
            !name.is_empty() && !name.contains(char::is_whitespace),
            "A reload name must be one word, not {name:?}"
        );
        let mut reloads = self.reloads.lock().expect("debug reloads poisoned");
        ensure!(
            !reloads.contains_key(name),
            "A reload called {name} is already registered"
        );
        reloads.insert(name.to_owned(), Arc::new(move || reload().boxed()));
        Ok(DebugRegistration {
            reloads: Arc::downgrade(&self.reloads),
            name: name.to_owned(),
        })
    }

    /// The response to one request line.
    pub(crate) async fn respond(&self, request: &str) -> Value {
        let mut words = request.split_whitespace();
        match words.next() {
            None => failure("empty request"),
            Some("list") => self.list(),
            Some("reload") => self.reload(&words.collect::<Vec<_>>()).await,
            Some(command) => failure(format!("unknown command: {command}")),
        }
    }

    fn list(&self) -> Value {
        let reloads: Vec<String> = self
            .reloads
            .lock()
            .expect("debug reloads poisoned")
            .keys()
            .cloned()
            .collect();
        json!({"ok": true, "commands": COMMANDS, "reloads": reloads})
    }

    async fn reload(&self, names: &[&str]) -> Value {
        let chosen = match self.chosen_reloads(names) {
            Ok(chosen) => chosen,
            Err(e) => return failure(e),
        };
        let concurrency = chosen.len().max(1);
        // Boxed before they are polled: a stream over the unboxed futures
        // trips the compiler's `Send` inference for the connection task.
        let runs: Vec<BoxFuture<'static, (String, Value)>> = chosen
            .into_iter()
            .map(|(name, reload)| async move { (name, reload_report(reload().await)) }.boxed())
            .collect();
        let reports: BTreeMap<String, Value> = stream::iter(runs)
            .buffer_unordered(concurrency)
            .collect()
            .await;
        let ok = reports.values().all(|report| report["ok"] == true);
        json!({"ok": ok, "reloads": reports})
    }

    /// The reloads `names` asks for, or every reload when it names none.
    fn chosen_reloads(&self, names: &[&str]) -> Result<Vec<(String, Reload)>> {
        let reloads = self.reloads.lock().expect("debug reloads poisoned");
        if names.is_empty() {
            return Ok(reloads
                .iter()
                .map(|(name, reload)| (name.clone(), reload.clone()))
                .collect());
        }
        if let Some(unknown) = names.iter().find(|name| !reloads.contains_key(**name)) {
            return Err(anyhow!("unknown reload: {unknown}"));
        }
        Ok(names
            .iter()
            .copied()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .filter_map(|name| Some((name.to_owned(), reloads.get(name)?.clone())))
            .collect())
    }
}

fn failure(error: impl Display) -> Value {
    json!({"ok": false, "error": error.to_string()})
}

fn reload_report(result: Result<Value, ReloadError>) -> Value {
    match result {
        Ok(state) => json!({"ok": true, "state": state}),
        Err(ReloadError { error, state }) => {
            json!({"ok": false, "error": format!("{error:#}"), "state": state})
        }
    }
}

/// Serves `commands` on a Unix domain socket at `path` for the life of
/// `runtime`, replacing a socket an earlier process left there but no
/// longer serves.
pub(crate) fn serve(path: &Path, commands: DebugCommands, runtime: &Handle) -> Result<()> {
    remove_stale_socket(path)?;
    let _entered = runtime.enter();
    let listener = UnixListener::bind(path)
        .with_context(|| format!("Failed to bind the debug socket at {}", path.display()))?;
    info!("Serving debug commands on {}", path.display());
    mononoke::spawn_task(accept_connections(listener, commands));
    Ok(())
}

/// Removes a socket at `path`, refusing to remove anything else. Runs once,
/// synchronously, while the app starts.
fn remove_stale_socket(path: &Path) -> Result<()> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => {
            return Err(e).with_context(|| format!("Failed to check {}", path.display()));
        }
    };
    ensure!(
        metadata.file_type().is_socket(),
        "Refusing to replace {} with the debug socket: it is not a socket",
        path.display()
    );
    // Only a refused connection shows that nothing serves the socket.
    match std::os::unix::net::UnixStream::connect(path) {
        Err(e) if e.kind() == ErrorKind::ConnectionRefused => {}
        Ok(_) => bail!(
            "Refusing to replace the debug socket {}: another process is serving it",
            path.display()
        ),
        Err(e) => {
            return Err(e).with_context(|| {
                format!("Failed to check whether {} is still served", path.display())
            });
        }
    }
    std::fs::remove_file(path)
        .with_context(|| format!("Failed to remove the old debug socket {}", path.display()))
}

async fn accept_connections(listener: UnixListener, commands: DebugCommands) {
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                mononoke::spawn_task(serve_connection(stream, commands.clone()));
            }
            Err(e) => {
                warn!("Failed to accept a debug socket connection: {e}");
                tokio::time::sleep(ACCEPT_RETRY_DELAY).await;
            }
        }
    }
}

async fn serve_connection(stream: UnixStream, commands: DebugCommands) {
    if let Err(e) = serve_requests(stream, &commands).await {
        debug!("Debug socket connection closed: {e:#}");
    }
}

/// Answers the requests on one connection in turn, until the client closes it.
async fn serve_requests(stream: UnixStream, commands: &DebugCommands) -> Result<()> {
    let (reader, mut writer) = stream.into_split();
    let mut reader = BufReader::new(reader);
    let mut request = Vec::new();
    loop {
        request.clear();
        if reader.read_until(b'\n', &mut request).await? == 0 {
            return Ok(());
        }
        let response = match std::str::from_utf8(&request) {
            Ok(request) => commands.respond(request).await,
            Err(_) => failure("request is not UTF-8"),
        };
        let mut line = serde_json::to_vec(&response)?;
        line.push(b'\n');
        writer.write_all(&line).await?;
    }
}

#[cfg(test)]
mod tests;
