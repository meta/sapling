/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

//! The default runtime: tokio.

use std::io;
use std::sync::OnceLock;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::SystemTime;

pub(crate) use tokio::net::TcpStream;
use tokio::runtime::Builder;
use tokio::runtime::Handle;
pub(crate) use tokio::runtime::Handle as Spawner;
use tokio::runtime::Runtime;
pub(crate) use tokio::spawn;
pub(crate) use tokio::time::Instant;
pub(crate) use tokio::time::Sleep;
pub(crate) use tokio::time::sleep;
pub(crate) use tokio::time::timeout;

use crate::error::ThriftError;

/// The host name a connection's setup reports, as C++'s does.
pub(crate) fn hostname() -> Option<String> {
    ::hostname::get()
        .ok()
        .and_then(|name| name.into_string().ok())
}

pub(crate) fn random_u64() -> u64 {
    rand::random()
}

pub(crate) fn read_file(path: &str) -> io::Result<Vec<u8>> {
    std::fs::read(path)
}

/// When `path` was last modified, if that can be told, and its length.
pub(crate) fn file_stamp(path: &str) -> Option<(Option<SystemTime>, u64)> {
    std::fs::metadata(path)
        .ok()
        .map(|data| (data.modified().ok(), data.len()))
}

pub(crate) fn env_var(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// Connection drivers run in an Executor.
///
/// The default is a private runtime and a channel behaves like in bareclient.
/// It can be built and called from a thread with no reactor of its own, and the
/// returned futures can be awaited on any executor. Callers already inside a
/// tokio runtime can hand theirs over instead.
#[derive(Clone, Debug, Default)]
pub enum Executor {
    /// A process-wide multi-threaded runtime, started on first use.
    #[default]
    Shared,

    /// A process-wide pool of single-threaded reactors, one per thread, with
    /// each connection assigned to one for life. This is how folly's
    /// `IOThreadPoolExecutor` behaves.
    SharedReactors,

    /// The caller's own runtime, whatever shape it is: a handle from a
    /// multi-threaded or a current-thread runtime both work. Nothing extra is
    /// started, and no request crosses between runtimes.
    ///
    /// The runtime must outlive every channel built on it. A driver is a
    /// spawned task, so a channel whose runtime has shut down cannot send.
    Handle(Handle),
}

impl Executor {
    /// One handle per connection a channel is about to open.
    pub(crate) fn handles(&self, count: usize) -> Result<Vec<Handle>, ThriftError> {
        match self {
            Executor::Shared => Ok(vec![shared()?.clone(); count]),
            Executor::SharedReactors => {
                let reactors = reactors()?;
                Ok((0..count).map(|_| reactors.next()).collect())
            }
            Executor::Handle(handle) => Ok(vec![handle.clone(); count]),
        }
    }
}

/// What C++ gets: `bareclient`'s `IOThreadPoolExecutor(10)`. Tokio would
/// otherwise take one worker per core.
const WORKER_THREADS: usize = 10;

fn shared() -> Result<&'static Handle, ThriftError> {
    static SHARED: OnceLock<Result<Runtime, String>> = OnceLock::new();
    let runtime = SHARED
        .get_or_init(|| {
            Builder::new_multi_thread()
                .worker_threads(WORKER_THREADS)
                .enable_all()
                .thread_name("thrift-nativeclient")
                .build()
                .map_err(|error| error.to_string())
        })
        .as_ref()
        .map_err(failed_to_start)?;
    Ok(runtime.handle())
}

struct Reactors {
    handles: Vec<Handle>,
    cursor: AtomicUsize,
}

impl Reactors {
    fn next(&self) -> Handle {
        let index = self.cursor.fetch_add(1, Ordering::Relaxed);
        self.handles[index % self.handles.len()].clone()
    }
}

fn start_reactors() -> Result<Reactors, String> {
    let mut handles = Vec::with_capacity(WORKER_THREADS);
    for _ in 0..WORKER_THREADS {
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        thread::Builder::new()
            .name("thrift-nativeclient".to_owned())
            .spawn(move || {
                let runtime = match Builder::new_current_thread().enable_all().build() {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        let _ = sender.send(Err(error.to_string()));
                        return;
                    }
                };
                if sender.send(Ok(runtime.handle().clone())).is_err() {
                    return;
                }
                // The runtime is a process singleton with no owner to shut it
                // down, so the thread parks here and drives whatever is
                // spawned onto it for the life of the process.
                runtime.block_on(std::future::pending::<()>());
            })
            .map_err(|error| error.to_string())?;
        handles.push(
            receiver
                .recv()
                .map_err(|_| "a runtime thread stopped before reporting".to_owned())??,
        );
    }
    Ok(Reactors {
        handles,
        cursor: AtomicUsize::new(0),
    })
}

fn reactors() -> Result<&'static Reactors, ThriftError> {
    static REACTORS: OnceLock<Result<Reactors, String>> = OnceLock::new();
    REACTORS
        .get_or_init(start_reactors)
        .as_ref()
        .map_err(failed_to_start)
}

fn failed_to_start(error: &String) -> ThriftError {
    ThriftError::other(anyhow::anyhow!(
        "could not start the shared nativeclient runtime: {error}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn thread_of(handle: &Handle) -> std::thread::ThreadId {
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        handle.spawn(async move {
            let _ = sender.send(std::thread::current().id());
        });
        receiver.recv().expect("the reactor ran the probe")
    }

    fn threads_behind(
        executor: &Executor,
        count: usize,
    ) -> std::collections::HashSet<std::thread::ThreadId> {
        executor
            .handles(count)
            .expect("handles")
            .iter()
            .map(thread_of)
            .collect()
    }

    #[test]
    fn a_pool_is_dealt_across_every_reactor() {
        assert_eq!(
            threads_behind(&Executor::SharedReactors, WORKER_THREADS * 2).len(),
            WORKER_THREADS,
            "a pool should spread over all {WORKER_THREADS} reactors, not pile onto one"
        );
    }

    #[test]
    fn shared_runtimes_are_reused() {
        assert_eq!(
            threads_behind(&Executor::SharedReactors, WORKER_THREADS),
            threads_behind(&Executor::SharedReactors, WORKER_THREADS),
            "a second channel should reuse the reactors the first one started"
        );
        assert_eq!(
            Executor::Shared.handles(1).expect("handle").len(),
            1,
            "the default executor should start without error and hand back a handle"
        );
    }

    #[test]
    fn the_default_executor_is_the_multi_threaded_runtime() {
        let handles = Executor::default()
            .handles(WORKER_THREADS)
            .expect("handles");
        assert_eq!(handles.len(), WORKER_THREADS);
        assert!(
            handles[0].metrics().num_workers() > 1,
            "the default should be the multi-threaded runtime, not a single reactor"
        );
    }

    #[test]
    fn a_given_handle_is_used_as_is() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .build()
            .expect("runtime");
        let threads = threads_behind(&Executor::Handle(runtime.handle().clone()), 4);
        assert_eq!(
            threads.len(),
            1,
            "a caller's own runtime should be used as given, not spread over the shared one"
        );
    }
}
