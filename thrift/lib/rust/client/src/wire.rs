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

use std::collections::VecDeque;
use std::io;
use std::io::IoSlice;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Context;
use std::task::Poll;

use bytes::Buf;
use bytes::Bytes;
use tokio::io::AsyncWrite;

use crate::fds::Fd;
use crate::io::FdsNotSent;
use crate::io::SendFds;

// The higher aarch64 cap is from testing. For some reason it's better.
// Claude suspects "kernel TCP autocorking" is a reason.
/// Three slices per rocket frame (header, metadata, data), so this batches
/// about twenty frames into one `writev`, or about thirty on aarch64.
#[cfg(target_arch = "aarch64")]
const MAX_WRITE_SLICES: usize = 96;
#[cfg(not(target_arch = "aarch64"))]
const MAX_WRITE_SLICES: usize = 64;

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
    ) -> Poll<io::Result<bool>> {
        if !self.needs_flush {
            return Poll::Ready(Ok(false));
        }
        match Pin::new(stream).poll_flush(cx) {
            Poll::Ready(Ok(())) => {
                self.needs_flush = false;
                Poll::Ready(Ok(true))
            }
            Poll::Ready(Err(error)) => Poll::Ready(Err(error)),
            Poll::Pending => Poll::Pending,
        }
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
