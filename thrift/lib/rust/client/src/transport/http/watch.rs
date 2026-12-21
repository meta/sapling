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

use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::OnceLock;
use std::task::Context;
use std::task::Poll;

use bytes::BytesMut;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;
use tokio::io::ReadBuf;

use crate::error::CloseCause;
use crate::error::SocketOp;
use crate::io::FailedWrite;
use crate::io::Stream;
use crate::tls::socket_error;

const READ_AHEAD: usize = 16 * 1024;

#[derive(Clone, Default)]
pub(crate) struct Failure(Arc<OnceLock<CloseCause>>);

impl Failure {
    pub(crate) fn kept(&self) -> Option<CloseCause> {
        self.0.get().cloned()
    }

    fn keep(&self, cause: CloseCause) -> io::Error {
        let told = io::Error::other(cause.to_string());
        let _ = self.0.set(cause);
        told
    }
}

pub(crate) struct Watched {
    stream: Stream,
    failure: Failure,
    failed_write: Option<FailedWrite>,
    read_ahead: BytesMut,
}

impl Watched {
    pub(crate) fn new(stream: Stream, failure: Failure) -> Self {
        Watched {
            stream,
            failure,
            failed_write: None,
            read_ahead: BytesMut::new(),
        }
    }

    fn poll_writing<T>(
        &mut self,
        cx: &mut Context<'_>,
        op: SocketOp,
        write: impl FnOnce(Pin<&mut Stream>, &mut Context<'_>) -> Poll<io::Result<T>>,
    ) -> Poll<io::Result<T>> {
        let failed = match self.failed_write.take() {
            Some(failed) => failed,
            None => match write(Pin::new(&mut self.stream), cx) {
                Poll::Ready(Err(error)) => FailedWrite::new(CloseCause::Socket {
                    op,
                    error: socket_error(error),
                }),
                written => return written,
            },
        };
        let failed = self.failed_write.insert(failed);
        loop {
            self.read_ahead.reserve(READ_AHEAD);
            match tokio_util::io::poll_read_buf(
                Pin::new(&mut self.stream),
                cx,
                &mut self.read_ahead,
            ) {
                Poll::Ready(Ok(0)) | Poll::Pending => break,
                Poll::Ready(Ok(_)) => {}
                Poll::Ready(Err(error)) => {
                    return Poll::Ready(Err(self.failure.keep(CloseCause::Socket {
                        op: SocketOp::Read,
                        error: socket_error(error),
                    })));
                }
            }
        }
        failed
            .poll_reason(cx)
            .map(|reason| Err(self.failure.keep(reason)))
    }
}

impl AsyncRead for Watched {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.read_ahead.is_empty() {
            return Pin::new(&mut this.stream)
                .poll_read(cx, buf)
                .map_err(|error| {
                    this.failure.keep(CloseCause::Socket {
                        op: SocketOp::Read,
                        error: socket_error(error),
                    })
                });
        }
        let ahead = this
            .read_ahead
            .split_to(this.read_ahead.len().min(buf.remaining()));
        buf.put_slice(&ahead);
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for Watched {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.get_mut()
            .poll_writing(cx, SocketOp::Write, |stream, cx| stream.poll_write(cx, buf))
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        self.get_mut()
            .poll_writing(cx, SocketOp::Write, |stream, cx| {
                stream.poll_write_vectored(cx, bufs)
            })
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.get_mut()
            .poll_writing(cx, SocketOp::Flush, AsyncWrite::poll_flush)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().stream).poll_shutdown(cx)
    }
}
