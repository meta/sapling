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

//! The parts of a connection that do not depend on which protocol it speaks.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::future::Future;
use std::io;
use std::io::IoSlice;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Context;
use std::task::Poll;
use std::time::Duration;

use bytes::Buf;
use bytes::Bytes;
use bytes::BytesMut;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;
use tokio::sync::mpsc;

use crate::error::CloseCause;
use crate::error::SocketOp;
use crate::error::ThriftError;
use crate::error::TransportError;
use crate::health::Health;
use crate::io::FailedWrite;
use crate::io::Remote;
use crate::io::Stream;
use crate::runtime;
use crate::runtime::Instant;
use crate::runtime::Sleep;
use crate::tls::socket_error;
use crate::transport::fds::Fd;
use crate::transport::fds::FdsNotSent;
use crate::transport::fds::SendFds;

// The higher aarch64 cap is from testing. For some reason it's better.
// Claude suspects "kernel TCP autocorking" is a reason.
/// Three slices per rocket frame (header, metadata, data), so this batches
/// about twenty frames into one `writev`, or about thirty on aarch64.
#[cfg(target_arch = "aarch64")]
const MAX_WRITE_SLICES: usize = 96;
#[cfg(not(target_arch = "aarch64"))]
const MAX_WRITE_SLICES: usize = 64;

pub(crate) const READ_CHUNK: usize = 64 * 1024;

enum Chunk {
    Plain(Bytes),
    Unnumbered {
        tag: u32,
        fds: Arc<Vec<Fd>>,
        encode: Box<dyn FnOnce(i64) -> Bytes + Send>,
    },
    Numbered {
        tag: u32,
        fds: Arc<Vec<Fd>>,
        seq: i64,
        frame: Bytes,
    },
}

impl Chunk {
    fn bytes(&self) -> Option<&Bytes> {
        match self {
            Chunk::Plain(bytes) | Chunk::Numbered { frame: bytes, .. } => Some(bytes),
            Chunk::Unnumbered { .. } => None,
        }
    }
}

/// A queue of buffers making up whole frames, ready for a vectored write.
#[derive(Default)]
pub(crate) struct FrameQueue {
    chunks: VecDeque<Chunk>,
    len: usize,
}

impl FrameQueue {
    pub(crate) fn push(&mut self, chunk: Bytes) {
        if chunk.is_empty() {
            return;
        }
        self.len += chunk.len();
        self.chunks.push_back(Chunk::Plain(chunk));
    }

    /// Queue one contiguous frame that carries `fds`.
    ///
    /// Contiguous on purpose: the descriptors have to reach the peer with a
    /// write that ends exactly at the end of this frame, and one buffer is the
    /// simplest way to guarantee it. The copy that costs is paid only by
    /// requests that pass descriptors, which in every production caller means
    /// one small message carrying one descriptor.
    pub(crate) fn push_with_fds(
        &mut self,
        tag: u32,
        fds: Arc<Vec<Fd>>,
        encode: impl FnOnce(i64) -> Bytes + Send + 'static,
    ) {
        self.chunks.push_back(Chunk::Unnumbered {
            tag,
            fds,
            encode: Box::new(encode),
        });
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.chunks.is_empty()
    }

    pub(crate) fn front_chunks(&self) -> impl Iterator<Item = &Bytes> {
        self.chunks.iter().filter_map(Chunk::bytes)
    }

    fn pop_front(&mut self) {
        if let Some(chunk) = self.chunks.pop_front()
            && let Some(bytes) = chunk.bytes()
        {
            self.len -= bytes.len();
        }
    }

    pub(crate) fn advance(&mut self, mut n: usize) {
        self.len = self.len.saturating_sub(n);
        while n > 0 {
            match self.chunks.front_mut() {
                Some(Chunk::Plain(front) | Chunk::Numbered { frame: front, .. })
                    if front.len() <= n =>
                {
                    n -= front.len();
                    self.chunks.pop_front();
                }
                Some(Chunk::Plain(front)) => {
                    front.advance(n);
                    n = 0;
                }
                Some(front @ Chunk::Numbered { .. }) => {
                    // A partly written frame keeps its descriptors only until
                    // the first byte goes: the kernel attached them there, and
                    // re-sending them with the remainder would deliver two
                    // copies.
                    if let Chunk::Numbered { frame, .. } = front {
                        let mut rest = std::mem::take(frame);
                        rest.advance(n);
                        *front = Chunk::Plain(rest);
                    }
                    n = 0;
                }
                Some(Chunk::Unnumbered { .. }) | None => break,
            }
        }
    }
}

pub(crate) enum Wrote {
    Nothing,
    Bytes,
    Refused { tag: u32, error: io::Error },
}

/// The write half of a connection: what is queued, and whether the transport
/// underneath still owes a flush.
#[derive(Default)]
pub(crate) struct Writer {
    queue: FrameQueue,
    needs_flush: bool,
    failed: Option<FailedWrite>,
}

impl Writer {
    pub(crate) fn queue(&mut self) -> &mut FrameQueue {
        &mut self.queue
    }

    pub(crate) fn is_idle(&self) -> bool {
        self.queue.is_empty() && !self.needs_flush
    }

    pub(crate) fn poll_write<S: AsyncWrite + SendFds + Unpin>(
        &mut self,
        stream: &mut S,
        cx: &mut Context<'_>,
    ) -> Wrote {
        if self.failed.is_some() {
            return Wrote::Nothing;
        }
        match self.poll_write_queue(stream, cx) {
            Poll::Ready(Ok(wrote)) => wrote,
            Poll::Ready(Err(error)) => {
                self.failed = Some(FailedWrite::new(CloseCause::Socket {
                    op: SocketOp::Write,
                    error: socket_error(error),
                }));
                Wrote::Nothing
            }
            Poll::Pending => Wrote::Nothing,
        }
    }

    fn poll_write_queue<S: AsyncWrite + SendFds + Unpin>(
        &mut self,
        stream: &mut S,
        cx: &mut Context<'_>,
    ) -> Poll<io::Result<Wrote>> {
        if matches!(self.queue.chunks.front(), Some(Chunk::Unnumbered { .. }))
            && let Some(Chunk::Unnumbered { tag, fds, encode }) = self.queue.chunks.pop_front()
        {
            let Some(seq) = stream.claim_fd_seq(fds.len()) else {
                return Poll::Ready(Ok(Wrote::Refused {
                    tag,
                    error: io::Error::new(
                        io::ErrorKind::Unsupported,
                        "file descriptors can only be passed over a unix socket",
                    ),
                }));
            };
            let frame = encode(seq);
            self.queue.len += frame.len();
            self.queue.chunks.push_front(Chunk::Numbered {
                tag,
                fds,
                seq,
                frame,
            });
        }
        let written = match self.queue.chunks.front() {
            None => return Poll::Ready(Ok(Wrote::Nothing)),
            // A frame carrying descriptors is written on its own and not batched
            // with what follows, so the write ends where the frame does.
            Some(Chunk::Numbered {
                tag,
                fds,
                seq,
                frame,
            }) => match stream.poll_write_with_fds(cx, frame, fds) {
                Poll::Ready(Ok(written)) => written,
                Poll::Ready(Err(FdsNotSent::Refused(error))) => {
                    let (tag, seq) = (*tag, *seq);
                    stream.unclaim_fd_seq(seq);
                    self.queue.pop_front();
                    return Poll::Ready(Ok(Wrote::Refused { tag, error }));
                }
                Poll::Ready(Err(FdsNotSent::Failed(error))) => return Poll::Ready(Err(error)),
                Poll::Pending => return Poll::Pending,
            },
            Some(_) => {
                let vectored = stream.is_write_vectored();
                let mut slices = [IoSlice::new(&[]); MAX_WRITE_SLICES];
                let mut count = 0;
                for chunk in &self.queue.chunks {
                    // Stop before a frame with descriptors: it needs a write of
                    // its own, and the next pass will give it one.
                    let Chunk::Plain(bytes) = chunk else {
                        break;
                    };
                    if count == MAX_WRITE_SLICES || (!vectored && count == 1) {
                        break;
                    }
                    slices[count] = IoSlice::new(bytes);
                    count += 1;
                }
                let pinned = Pin::new(stream);
                let poll = if vectored {
                    pinned.poll_write_vectored(cx, &slices[..count])
                } else {
                    pinned.poll_write(cx, &slices[0])
                };
                match poll {
                    Poll::Ready(Ok(written)) => written,
                    Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                    Poll::Pending => return Poll::Pending,
                }
            }
        };
        if written == 0 {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "socket accepted no bytes",
            )));
        }
        self.queue.advance(written);
        self.needs_flush = true;
        Poll::Ready(Ok(Wrote::Bytes))
    }

    pub(crate) fn poll_flush<S: AsyncWrite + Unpin>(
        &mut self,
        stream: &mut S,
        cx: &mut Context<'_>,
    ) -> bool {
        if self.failed.is_some() || !self.needs_flush {
            return false;
        }
        match Pin::new(stream).poll_flush(cx) {
            Poll::Ready(Ok(())) => {
                self.needs_flush = false;
                true
            }
            Poll::Ready(Err(error)) => {
                self.failed = Some(FailedWrite::new(CloseCause::Socket {
                    op: SocketOp::Flush,
                    error: socket_error(error),
                }));
                false
            }
            Poll::Pending => false,
        }
    }

    pub(crate) fn poll_failure(&mut self, cx: &mut Context<'_>) -> Option<CloseCause> {
        match self.failed.as_mut()?.poll_reason(cx) {
            Poll::Ready(reason) => Some(reason),
            Poll::Pending => None,
        }
    }
}

pub(crate) fn poll_fill<S: AsyncRead + Unpin>(
    stream: &mut S,
    cx: &mut Context<'_>,
    read_buf: &mut BytesMut,
) -> Result<bool, CloseCause> {
    match tokio_util::io::poll_read_buf(Pin::new(stream), cx, read_buf) {
        Poll::Ready(Ok(0)) => Err(CloseCause::PeerClosed),
        Poll::Ready(Ok(_)) => Ok(true),
        Poll::Ready(Err(error)) => Err(CloseCause::Socket {
            op: SocketOp::Read,
            error: socket_error(error),
        }),
        Poll::Pending => Ok(false),
    }
}

pub(crate) struct Deadlines {
    heap: BinaryHeap<Reverse<(Instant, u32)>>,
    timer: Pin<Box<Sleep>>,
    timer_deadline: Option<Instant>,
}

impl Default for Deadlines {
    fn default() -> Self {
        Deadlines {
            heap: BinaryHeap::new(),
            timer: Box::pin(runtime::sleep(Duration::ZERO)),
            timer_deadline: None,
        }
    }
}

impl Deadlines {
    pub(crate) fn arm(&mut self, id: u32, timeout: Option<Duration>) -> Option<Instant> {
        let deadline = timeout.map(|timeout| Instant::now() + timeout);
        if let Some(deadline) = deadline {
            self.heap.push(Reverse((deadline, id)));
        }
        deadline
    }

    pub(crate) fn poll_expired(
        &mut self,
        cx: &mut Context<'_>,
        armed: impl Fn(u32) -> Option<Instant>,
    ) -> Option<u32> {
        while let Some(Reverse((deadline, id))) = self.heap.peek().copied() {
            if armed(id) == Some(deadline) {
                break;
            }
            self.heap.pop();
        }
        let Some(Reverse((deadline, id))) = self.heap.peek().copied() else {
            self.timer_deadline = None;
            return None;
        };
        if self.timer_deadline != Some(deadline) {
            self.timer.as_mut().reset(deadline);
            self.timer_deadline = Some(deadline);
        }
        if self.timer.as_mut().poll(cx).is_pending() {
            return None;
        }
        self.heap.pop();
        self.timer_deadline = None;
        Some(id)
    }
}

pub(crate) fn poll_next<C>(
    queue: &mut Option<mpsc::UnboundedReceiver<C>>,
    cx: &mut Context<'_>,
) -> Option<C> {
    let receiver = queue.as_mut()?;
    match receiver.poll_recv(cx) {
        Poll::Ready(Some(command)) => Some(command),
        Poll::Ready(None) => {
            *queue = None;
            None
        }
        Poll::Pending => None,
    }
}

pub(crate) trait Fail {
    fn fail(self, error: ThriftError);
}

pub(crate) fn close<R: Fail, C: Fail>(
    health: &Health,
    in_flight: &mut HashMap<u32, R>,
    queue: &mut Option<mpsc::UnboundedReceiver<C>>,
    cause: CloseCause,
) {
    health.spend();
    let error = ThriftError::Transport(TransportError::Closed(cause));
    for (_, request) in in_flight.drain() {
        request.fail(error.clone());
    }
    if let Some(mut queue) = queue.take() {
        queue.close();
        while let Ok(command) = queue.try_recv() {
            command.fail(error.clone());
        }
    }
}

pub(crate) async fn connect_on_first_request<C: Fail>(
    remote: &Remote,
    timeout: Option<Duration>,
    requests: &mut mpsc::UnboundedReceiver<C>,
    health: &Health,
) -> Option<(Stream, C)> {
    // Mirror C++ client's per-EventBase lazy `PooledRequestChannel` by
    // connecting on the first request and not at build time.
    let Some(first) = requests.recv().await else {
        health.spend();
        return None;
    };

    match crate::io::connect(remote, timeout).await {
        Ok(stream) => Some((stream, first)),
        Err(error) => {
            fail_everything(error, first, requests, health).await;
            None
        }
    }
}

pub(crate) async fn fail_everything<C: Fail>(
    error: ThriftError,
    first: C,
    requests: &mut mpsc::UnboundedReceiver<C>,
    health: &Health,
) {
    health.spend();
    first.fail(error.clone());
    while let Some(request) = requests.recv().await {
        request.fail(error.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_advance_walks_chunks() {
        let mut queue = FrameQueue::default();
        queue.push(Bytes::from_static(b"abc"));
        queue.push(Bytes::from_static(b"de"));
        assert_eq!(queue.len(), 5);
        queue.advance(4);
        assert_eq!(queue.len(), 1);
        let rest: Vec<u8> = queue.front_chunks().flat_map(|c| c.to_vec()).collect();
        assert_eq!(rest, b"e".to_vec());
    }

    #[test]
    fn empty_chunks_are_dropped() {
        let mut queue = FrameQueue::default();
        queue.push(Bytes::new());
        assert!(queue.is_empty());
        assert_eq!(queue.front_chunks().count(), 0);
    }

    #[test]
    fn advancing_past_the_end_empties_the_queue() {
        let mut queue = FrameQueue::default();
        queue.push(Bytes::from_static(b"abc"));
        queue.advance(99);
        assert!(queue.is_empty());
        assert_eq!(queue.front_chunks().count(), 0);
    }
}
