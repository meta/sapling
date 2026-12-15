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

//! A TCP or unix socket connection opened by Node's `net` module, read and
//! written as tokio's `AsyncRead` and `AsyncWrite`.
//!
//! Node pushes what arrives as `data` events and takes every write whole,
//! saying through `write`'s return value when it would rather be sent nothing
//! more until `drain`. The socket's listeners record all of that in [`State`],
//! and the reads and writes here take it from there, so a driver polls this
//! the way it polls a tokio socket.

use std::cell::RefCell;
use std::io;
use std::net::SocketAddr;
use std::path::Path;
use std::pin::Pin;
use std::rc::Rc;
use std::task::Context;
use std::task::Poll;
use std::task::Waker;

use bytes::Buf;
use bytes::BytesMut;
use js_sys::Uint8Array;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;
use tokio::io::ReadBuf;
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;

use super::io_error;
use super::node;

/// Past this much received and not yet read, the socket is paused until the
/// reader has taken all of it.
const PAUSE_AT: usize = 1024 * 1024;

#[wasm_bindgen]
extern "C" {
    /// `node:net`
    type Net;

    #[wasm_bindgen(method, catch, js_name = createConnection)]
    fn create_connection(this: &Net, port: u16, host: &str) -> Result<Socket, JsValue>;

    #[wasm_bindgen(method, catch, js_name = createConnection)]
    fn create_connection_to_path(this: &Net, path: &str) -> Result<Socket, JsValue>;

    /// `net.Socket`
    #[derive(Clone)]
    type Socket;

    #[wasm_bindgen(method)]
    fn on(this: &Socket, event: &str, listener: &js_sys::Function);

    #[wasm_bindgen(method, js_name = removeListener)]
    fn remove_listener(this: &Socket, event: &str, listener: &js_sys::Function);

    #[wasm_bindgen(method)]
    fn write(this: &Socket, chunk: &Uint8Array) -> bool;

    #[wasm_bindgen(method)]
    fn end(this: &Socket);

    #[wasm_bindgen(method, js_name = destroySoon)]
    fn destroy_soon(this: &Socket);

    #[wasm_bindgen(method)]
    fn unref(this: &Socket);

    #[wasm_bindgen(method)]
    fn pause(this: &Socket);

    #[wasm_bindgen(method)]
    fn resume(this: &Socket);

    #[wasm_bindgen(method, js_name = setNoDelay)]
    fn set_no_delay(this: &Socket, no_delay: bool);
}

thread_local! {
    /// Listens for `error` on a socket being torn down: Node throws an `error`
    /// that finds no listener, and one may still be on its way.
    static IGNORE: Closure<dyn FnMut(JsValue)> = Closure::new(|_: JsValue| {});
}

/// What a socket's `error` event said, kept to be told to every later read and
/// write the way a failed tokio socket keeps failing.
#[derive(Clone, Debug)]
struct Failure {
    kind: io::ErrorKind,
    message: String,
}

impl Failure {
    fn of(error: &JsValue) -> Self {
        let error = io_error(error);
        Failure {
            kind: error.kind(),
            message: error.to_string(),
        }
    }

    fn to_error(&self) -> io::Error {
        io::Error::new(self.kind, self.message.clone())
    }
}

#[derive(Default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "one flag per thing the socket reports, as it reports them"
)]
struct State {
    connected: bool,
    received: BytesMut,
    paused: bool,
    /// The peer sent its FIN, or the socket closed.
    ended: bool,
    failed: Option<Failure>,
    /// Node has more queued than it wants; nothing more until `drain`.
    full: bool,
    reader: Option<Waker>,
    writer: Option<Waker>,
}

pub(crate) struct TcpStream {
    socket: Socket,
    state: Rc<RefCell<State>>,
    listeners: Vec<(&'static str, Closure<dyn FnMut(JsValue)>)>,
}

impl TcpStream {
    pub(crate) async fn connect(address: &SocketAddr) -> io::Result<TcpStream> {
        let socket = node::<Net>("node:net")?
            .create_connection(address.port(), &address.ip().to_string())
            .map_err(|error| io_error(&error))?;
        TcpStream::connected(socket).await
    }

    /// A unix socket at `path`, which Node opens through the same `net` module.
    pub(crate) async fn connect_path(path: &Path) -> io::Result<TcpStream> {
        let path = path.to_str().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("Node can't open the non-UTF-8 path {}", path.display()),
            )
        })?;
        let socket = node::<Net>("node:net")?
            .create_connection_to_path(path)
            .map_err(|error| io_error(&error))?;
        TcpStream::connected(socket).await
    }

    async fn connected(socket: Socket) -> io::Result<TcpStream> {
        let stream = TcpStream::attach(socket);
        std::future::poll_fn(|cx| stream.poll_connected(cx)).await?;
        Ok(stream)
    }

    #[expect(
        clippy::unnecessary_wraps,
        reason = "the signature of tokio's `TcpStream::set_nodelay`"
    )]
    pub(crate) fn set_nodelay(&self, nodelay: bool) -> io::Result<()> {
        self.socket.set_no_delay(nodelay);
        Ok(())
    }

    fn attach(socket: Socket) -> Self {
        let mut stream = TcpStream {
            socket,
            state: Rc::default(),
            listeners: Vec::with_capacity(6),
        };
        stream.listen("connect", |state, _| state.connected = true);
        let socket = stream.socket.clone();
        stream.listen("data", move |state, chunk| {
            // A `Buffer`, which is a `Uint8Array`, copied out of JavaScript's
            // memory exactly once.
            let chunk = chunk.unchecked_ref::<Uint8Array>();
            let start = state.received.len();
            state.received.resize(start + chunk.length() as usize, 0);
            chunk.copy_to(&mut state.received[start..]);
            if !state.paused && state.received.len() >= PAUSE_AT {
                state.paused = true;
                socket.pause();
            }
        });
        stream.listen("end", |state, _| state.ended = true);
        stream.listen("close", |state, _| state.ended = true);
        stream.listen("error", |state, error| {
            state.failed.get_or_insert_with(|| Failure::of(&error));
        });
        stream.listen("drain", |state, _| state.full = false);
        stream
    }

    /// Runs `change` on every `event`, then wakes both sides: whichever was
    /// waiting finds out for itself whether this was its news.
    fn listen(
        &mut self,
        event: &'static str,
        mut change: impl FnMut(&mut State, JsValue) + 'static,
    ) {
        let state = Rc::clone(&self.state);
        let listener = Closure::<dyn FnMut(JsValue)>::new(move |value| {
            let wakers = {
                let mut state = state.borrow_mut();
                change(&mut state, value);
                [state.reader.take(), state.writer.take()]
            };
            for waker in wakers.into_iter().flatten() {
                waker.wake();
            }
        });
        self.socket.on(event, listener.as_ref().unchecked_ref());
        self.listeners.push((event, listener));
    }

    fn poll_connected(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let mut state = self.state.borrow_mut();
        if let Some(failure) = &state.failed {
            return Poll::Ready(Err(failure.to_error()));
        }
        if state.connected {
            return Poll::Ready(Ok(()));
        }
        if state.ended {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "the socket closed before it connected",
            )));
        }
        state.writer = Some(cx.waker().clone());
        Poll::Pending
    }
}

impl AsyncRead for TcpStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let mut state = this.state.borrow_mut();
        if state.received.is_empty() {
            if let Some(failure) = &state.failed {
                return Poll::Ready(Err(failure.to_error()));
            }
            if !state.ended {
                state.reader = Some(cx.waker().clone());
                return Poll::Pending;
            }
            // Nothing put in `buf`: the end of the stream.
            return Poll::Ready(Ok(()));
        }
        let n = buf.remaining().min(state.received.len());
        buf.put_slice(&state.received[..n]);
        state.received.advance(n);
        if state.paused && state.received.is_empty() {
            state.paused = false;
            drop(state);
            this.socket.resume();
        }
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for TcpStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.poll_write_vectored(cx, &[io::IoSlice::new(buf)])
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        {
            let mut state = this.state.borrow_mut();
            if let Some(failure) = &state.failed {
                return Poll::Ready(Err(failure.to_error()));
            }
            if state.full {
                state.writer = Some(cx.waker().clone());
                return Poll::Pending;
            }
        }
        let len = bufs.iter().map(|buf| buf.len()).sum::<usize>();
        if len == 0 {
            return Poll::Ready(Ok(0));
        }
        // Copied into one buffer of JavaScript's own, both because one call
        // into JavaScript costs more than the copy and because Node holds on to
        // what it is given until it is sent, which a view of the module's
        // memory would not survive.
        let chunk = Uint8Array::new_with_length(len as u32);
        let mut at = 0;
        for buf in bufs {
            let end = at + buf.len() as u32;
            chunk.subarray(at, end).copy_from(buf);
            at = end;
        }
        if !this.socket.write(&chunk) {
            this.state.borrow_mut().full = true;
        }
        Poll::Ready(Ok(len))
    }

    fn is_write_vectored(&self) -> bool {
        true
    }

    /// Node sends what it is given as soon as it can, so there is nothing held
    /// back to push.
    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.socket.end();
        Poll::Ready(Ok(()))
    }
}

impl Drop for TcpStream {
    fn drop(&mut self) {
        // Off before the closures behind them are freed, since JavaScript
        // calling a freed closure throws.
        for (event, listener) in &self.listeners {
            self.socket
                .remove_listener(event, listener.as_ref().unchecked_ref());
        }
        IGNORE.with(|ignore| self.socket.on("error", ignore.as_ref().unchecked_ref()));
        // Closed the way a dropped tokio socket is: what was already written
        // still goes, but nothing keeps the process alive for it.
        self.socket.destroy_soon();
        self.socket.unref();
    }
}
