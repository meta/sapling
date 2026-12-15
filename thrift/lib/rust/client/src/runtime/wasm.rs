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

//! The runtime under the `wasm` feature: the JavaScript event loop of whatever
//! loaded the module, reached through `wasm-bindgen`.
//!
//! Tasks are `spawn_local`ed onto that loop and timers are `setTimeout`s.
//! Sockets, files and environment variables come from Node (see `net.rs` for
//! sockets), so a channel works where Node's modules do: Node, and the runtimes
//! that offer them (Deno, Bun). A browser has none to give. They are looked up
//! when first needed rather than imported, so a module linking this still loads
//! where there are none.

mod net;

use std::cell::Cell;
use std::cell::RefCell;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::pin::pin;
use std::rc::Rc;
use std::task::Context;
use std::task::Poll;
use std::task::Waker;
use std::time::Duration;
use std::time::SystemTime;

use futures::future::Either;
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;
pub(crate) use web_time::Instant;

pub(crate) use self::net::TcpStream;
use crate::error::ThriftError;

/// Connection drivers run in an Executor. Under the `wasm` feature there is
/// only the one.
#[derive(Clone, Debug, Default)]
pub enum Executor {
    /// The event loop the module was loaded into.
    #[default]
    EventLoop,
}

impl Executor {
    /// One connection per channel whatever the pool size: a pool spreads
    /// connections over threads, and an event loop is one thread.
    #[expect(
        clippy::unnecessary_wraps,
        reason = "the signature of the native build's, which can fail"
    )]
    pub(crate) fn handles(&self, _count: usize) -> Result<Vec<Spawner>, ThriftError> {
        match self {
            Executor::EventLoop => Ok(vec![Spawner]),
        }
    }
}

/// Puts a connection's driver on the event loop.
#[derive(Clone, Debug)]
pub(crate) struct Spawner;

impl Spawner {
    #[expect(
        clippy::unused_self,
        reason = "called as tokio's `Handle::spawn` is, which the native build uses"
    )]
    pub(crate) fn spawn(&self, task: impl Future<Output = ()> + 'static) {
        spawn(task);
    }
}

/// Runs `task` on the event loop, between the host's own callbacks.
pub(crate) fn spawn(task: impl Future<Output = ()> + 'static) {
    wasm_bindgen_futures::spawn_local(task);
}

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_name = setTimeout)]
    fn set_timeout(callback: &js_sys::Function, millis: f64) -> JsValue;

    #[wasm_bindgen(js_name = clearTimeout)]
    fn clear_timeout(handle: &JsValue);

    /// Node's `process.getBuiltinModule`, which throws where there is no Node
    /// to ask.
    #[wasm_bindgen(catch, js_namespace = ["globalThis", "process"], js_name = getBuiltinModule)]
    fn builtin_module(name: &str) -> Result<JsValue, JsValue>;

    #[wasm_bindgen(catch, js_namespace = ["globalThis", "crypto"], js_name = getRandomValues)]
    fn get_random_values(array: &js_sys::Uint8Array) -> Result<JsValue, JsValue>;

    /// `node:os`
    type Os;

    #[wasm_bindgen(method, catch)]
    fn hostname(this: &Os) -> Result<String, JsValue>;

    /// `node:fs`
    type Fs;

    #[wasm_bindgen(method, catch, js_name = readFileSync)]
    fn read_file_sync(this: &Fs, path: &str) -> Result<js_sys::Uint8Array, JsValue>;

    #[wasm_bindgen(method, catch, js_name = statSync)]
    fn stat_sync(this: &Fs, path: &str) -> Result<Stats, JsValue>;

    /// `fs.Stats`
    type Stats;

    #[wasm_bindgen(method, getter, js_name = mtimeMs)]
    fn mtime_ms(this: &Stats) -> f64;

    #[wasm_bindgen(method, getter)]
    fn size(this: &Stats) -> f64;

    /// The `Error` a Node call throws.
    type SystemError;

    #[wasm_bindgen(method, getter)]
    fn code(this: &SystemError) -> Option<String>;

    #[wasm_bindgen(method, getter)]
    fn message(this: &SystemError) -> Option<String>;
}

/// The Node module `name`, or `Unsupported` where the host has no such module.
fn node<T: JsCast>(name: &str) -> io::Result<T> {
    builtin_module(name)
        .ok()
        .filter(JsValue::is_object)
        .map(JsCast::unchecked_into)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::Unsupported,
                format!("this host has no `{name}`"),
            )
        })
}

/// What a Node call threw, as the `io::Error` std would have returned.
fn io_error(error: &JsValue) -> io::Error {
    let error = error.unchecked_ref::<SystemError>();
    let kind = match error.code().as_deref() {
        Some("ENOENT") => io::ErrorKind::NotFound,
        Some("EACCES" | "EPERM") => io::ErrorKind::PermissionDenied,
        Some("ECONNREFUSED") => io::ErrorKind::ConnectionRefused,
        Some("ECONNRESET") => io::ErrorKind::ConnectionReset,
        Some("ECONNABORTED") => io::ErrorKind::ConnectionAborted,
        Some("EPIPE") => io::ErrorKind::BrokenPipe,
        Some("ETIMEDOUT") => io::ErrorKind::TimedOut,
        _ => io::ErrorKind::Other,
    };
    let message = error
        .message()
        .or_else(|| error.unchecked_ref::<JsValue>().as_string())
        .unwrap_or_else(|| "the host call failed".to_owned());
    io::Error::new(kind, message)
}

/// A pending `setTimeout`, cleared when dropped so a sleep that is reset or
/// abandoned leaves nothing behind on the event loop.
struct Timer {
    handle: JsValue,
    fired: Rc<Cell<bool>>,
    waker: Rc<RefCell<Waker>>,
    _callback: Closure<dyn FnMut()>,
}

impl Timer {
    fn start(after: Duration, waker: Waker) -> Self {
        let fired = Rc::new(Cell::new(false));
        let waker = Rc::new(RefCell::new(waker));
        let callback = Closure::<dyn FnMut()>::new({
            let fired = Rc::clone(&fired);
            let waker = Rc::clone(&waker);
            move || {
                fired.set(true);
                waker.borrow().wake_by_ref();
            }
        });
        // Whole milliseconds rounded up, so the timer never fires before the
        // deadline it stands for.
        let millis = after.as_micros().div_ceil(1000) as f64;
        let handle = set_timeout(callback.as_ref().unchecked_ref(), millis);
        Timer {
            handle,
            fired,
            waker,
            _callback: callback,
        }
    }
}

impl Drop for Timer {
    fn drop(&mut self) {
        clear_timeout(&self.handle);
    }
}

/// `tokio::time::Sleep`, on the event loop's clock.
pub(crate) struct Sleep {
    deadline: Instant,
    timer: Option<Timer>,
}

/// A [`Sleep`] that ends `duration` from now. Nothing is scheduled until it is
/// first polled.
pub(crate) fn sleep(duration: Duration) -> Sleep {
    Sleep {
        deadline: Instant::now() + duration,
        timer: None,
    }
}

impl Sleep {
    pub(crate) fn reset(self: Pin<&mut Self>, deadline: Instant) {
        let this = self.get_mut();
        this.deadline = deadline;
        this.timer = None;
    }
}

impl Future for Sleep {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let this = self.get_mut();
        let now = Instant::now();
        if now >= this.deadline {
            this.timer = None;
            return Poll::Ready(());
        }
        match &this.timer {
            Some(timer) if !timer.fired.get() => {
                timer.waker.borrow_mut().clone_from(cx.waker());
            }
            // Not scheduled yet, or the host fired it early by its own clock.
            _ => this.timer = Some(Timer::start(this.deadline - now, cx.waker().clone())),
        }
        Poll::Pending
    }
}

/// What `tokio::time::timeout` reports when time runs out.
#[derive(Debug)]
pub(crate) struct Elapsed;

/// `tokio::time::timeout`: `future`'s output, unless `after` passes first.
pub(crate) async fn timeout<F: Future>(after: Duration, future: F) -> Result<F::Output, Elapsed> {
    match futures::future::select(pin!(future), sleep(after)).await {
        Either::Left((output, _)) => Ok(output),
        Either::Right(((), _)) => Err(Elapsed),
    }
}

/// The host name a connection's setup reports, as C++'s does: Node's
/// `os.hostname()`, or none where the host is not Node.
pub(crate) fn hostname() -> Option<String> {
    node::<Os>("node:os").ok()?.hostname().ok()
}

/// `getRandomValues` fills at most this much per call.
const RANDOM_CHUNK: usize = 65536;

/// From the host's `crypto.getRandomValues`.
///
/// fbsource builds getrandom 0.2 for wasm32 to call a `__getrandom_custom` the
/// module provides rather than reach for JavaScript itself, and rustls' ring
/// provider draws its keys and nonces through it, so this registers as that
/// function. A module with its own source of randomness cannot link this as
/// well.
fn fill_random(dest: &mut [u8]) -> Result<(), getrandom::Error> {
    for chunk in dest.chunks_mut(RANDOM_CHUNK) {
        let bytes = js_sys::Uint8Array::new_with_length(chunk.len() as u32);
        get_random_values(&bytes).map_err(|_| getrandom::Error::UNSUPPORTED)?;
        bytes.copy_to(chunk);
    }
    Ok(())
}

#[unsafe(no_mangle)]
unsafe extern "Rust" fn __getrandom_v03_custom(
    dest: *mut u8,
    len: usize,
) -> Result<(), getrandom::Error> {
    // SAFETY: getrandom passes a buffer of `len` bytes it holds for the call, maybe uninitialized
    let dest = unsafe {
        std::ptr::write_bytes(dest, 0, len);
        std::slice::from_raw_parts_mut(dest, len)
    };
    fill_random(dest)
}

/// mirrors getrandom 0.2's `Error::UNSUPPORTED`
const GETRANDOM_02_UNSUPPORTED: u32 = 1 << 31;

/// mirrors getrandom 0.2's `register_custom_getrandom!`, without the crate, which
/// fbsource keeps to its existing users
#[unsafe(no_mangle)]
unsafe extern "Rust" fn __getrandom_custom(dest: *mut u8, len: usize) -> u32 {
    // SAFETY: getrandom passes a buffer of `len` bytes it holds for the call
    match fill_random(unsafe { std::slice::from_raw_parts_mut(dest, len) }) {
        Ok(()) => 0,
        Err(_) => GETRANDOM_02_UNSUPPORTED,
    }
}

pub(crate) fn random_u64() -> u64 {
    let mut buf = [0; 8];
    if fill_random(&mut buf).is_err() {
        // Only ever a checksum's salt, which needs no more than this.
        return (js_sys::Math::random() * 2f64.powi(53)) as u64;
    }
    u64::from_le_bytes(buf)
}

/// `std::fs::read`, through Node's `fs.readFileSync`.
pub(crate) fn read_file(path: &str) -> io::Result<Vec<u8>> {
    node::<Fs>("node:fs")?
        .read_file_sync(path)
        .map(|bytes| bytes.to_vec())
        .map_err(|error| io_error(&error))
}

/// When `path` was last modified, if that can be told, and its length.
pub(crate) fn file_stamp(path: &str) -> Option<(Option<SystemTime>, u64)> {
    let stats = node::<Fs>("node:fs").ok()?.stat_sync(path).ok()?;
    let modified = Duration::try_from_secs_f64(stats.mtime_ms() / 1000.0)
        .ok()
        .and_then(|since| SystemTime::UNIX_EPOCH.checked_add(since));
    Some((modified, stats.size() as u64))
}

/// `std::env::var`, through Node's `process.env`.
pub(crate) fn env_var(name: &str) -> Option<String> {
    let get = |target: &JsValue, key: &str| js_sys::Reflect::get(target, &key.into()).ok();
    let process = get(&js_sys::global(), "process")?;
    let env = get(&process, "env")?;
    get(&env, name)?.as_string()
}
