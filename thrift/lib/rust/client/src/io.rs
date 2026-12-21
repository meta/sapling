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
use std::net::SocketAddr;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
#[cfg(feature = "http")]
use std::sync::OnceLock;
use std::task::Context;
use std::task::Poll;
use std::time::Duration;

#[cfg(feature = "http")]
use bytes::BytesMut;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;
use tokio::io::ReadBuf;

use crate::error::CloseCause;
#[cfg(feature = "http")]
use crate::error::SocketOp;
use crate::error::ThriftError;
use crate::error::TransportError;
use crate::runtime;
use crate::runtime::Sleep;
use crate::runtime::TcpStream;
use crate::tls::TlsConfig;
#[cfg(feature = "http")]
use crate::tls::socket_error;

#[cfg(feature = "http")]
const READ_AHEAD: usize = 16 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Endpoint {
    Inet(SocketAddr),
    Unix(PathBuf),
}

impl std::fmt::Display for Endpoint {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Endpoint::Inet(address) => write!(formatter, "{address}"),
            Endpoint::Unix(path) => write!(formatter, "unix:{}", path.display()),
        }
    }
}

pub(crate) trait Io: AsyncRead + AsyncWrite + Send + Unpin {}

impl<T: AsyncRead + AsyncWrite + Send + Unpin> Io for T {}

pub(crate) enum Stream {
    /// Under the `wasm` feature a unix socket as well: Node's socket is the
    /// same object either way, and passes no file descriptors.
    Tcp(TcpStream),
    /// Boxed because a `TlsStream` carries rustls' whole connection state and
    /// is an order of magnitude larger than the other two.
    Tls(Box<tokio_rustls::client::TlsStream<TcpStream>>),
    #[cfg(unix)]
    Unix(FdSocket),
    /// An `AF_UNIX` socket on Windows, which passes no file descriptors.
    #[cfg(windows)]
    Unix(tokio_uds_compat::UnixStream),
    /// TLS over a unix socket. Descriptors ride the records that end their
    /// frame; see [`crate::transport::fds`].
    #[cfg(unix)]
    UnixTls(Box<tokio_rustls::client::TlsStream<FdSocket>>),
    /// TLS over an `AF_UNIX` socket on Windows, which passes no file
    /// descriptors.
    #[cfg(windows)]
    UnixTls(Box<tokio_rustls::client::TlsStream<UnixStream>>),
    Handed(Box<dyn Io>),
}

#[cfg(unix)]
type UnixStream = tokio::net::UnixStream;
#[cfg(windows)]
type UnixStream = tokio_uds_compat::UnixStream;

#[cfg(unix)]
const UNPAIRED: &str = "received file descriptors can no longer be paired with their replies";

#[cfg(unix)]
pub(crate) struct FdSocket {
    socket: tokio::net::UnixStream,
    received: Received,
    received_seq: Option<i64>,
    sent_seq: i64,
    /// TLS records taken out of rustls, written before anything it still
    /// holds. They end where the frame carrying `unsent_fds` does, and C++
    /// sends descriptors with the write that ends their frame
    /// (`RocketServerConnection.cpp:251-255`).
    unsent: bytes::Bytes,
    unsent_fds: Option<std::sync::Arc<Vec<crate::transport::fds::Fd>>>,
}

#[cfg(unix)]
enum Received {
    Kept(std::collections::VecDeque<crate::transport::fds::Ancillary>),
    Closed,
}

#[cfg(unix)]
impl FdSocket {
    pub(crate) fn new(socket: tokio::net::UnixStream) -> Self {
        FdSocket {
            socket,
            received: Received::Kept(std::collections::VecDeque::new()),
            received_seq: Some(0),
            sent_seq: 0,
            unsent: bytes::Bytes::new(),
            unsent_fds: None,
        }
    }

    fn poll_send_unsent(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        use bytes::Buf;

        while !self.unsent.is_empty() {
            let unsent = self.unsent.clone();
            let written = match self.unsent_fds.clone() {
                Some(fds) => std::task::ready!(self.poll_send_with_fds(cx, &unsent, &fds))
                    .map_err(FdsNotSent::into_error)?,
                None => std::task::ready!(Pin::new(&mut self.socket).poll_write(cx, &unsent))?,
            };
            if written == 0 {
                return Poll::Ready(Err(io::ErrorKind::WriteZero.into()));
            }
            self.unsent_fds = None;
            self.unsent.advance(written);
        }
        Poll::Ready(Ok(()))
    }

    fn poll_send_with_fds(
        &mut self,
        cx: &mut Context<'_>,
        buf: &[u8],
        fds: &[crate::transport::fds::Fd],
    ) -> Poll<Result<usize, FdsNotSent>> {
        use std::os::fd::AsFd;
        use std::os::fd::AsRawFd;

        let raw = self.socket.as_raw_fd();
        let borrowed: Vec<_> = fds.iter().map(AsFd::as_fd).collect();
        loop {
            std::task::ready!(self.socket.poll_write_ready(cx)).map_err(FdsNotSent::Failed)?;
            let attempt = self.socket.try_io(tokio::io::Interest::WRITABLE, || {
                crate::transport::fds::send_with_fds(raw, buf, &borrowed)
            });
            match attempt {
                Ok(written) => return Poll::Ready(Ok(written)),
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) => {}
                Err(error) => return Poll::Ready(Err(FdsNotSent::of(error))),
            }
        }
    }

    pub(crate) fn claim_send_seq(&mut self, count: usize) -> i64 {
        let seq = self.sent_seq;
        self.sent_seq = crate::transport::fds::advance_seq(seq, count);
        seq
    }

    fn unclaim_send_seq(&mut self, seq: i64) {
        self.sent_seq = seq;
    }

    pub(crate) fn take_received(
        &mut self,
        expected_count: usize,
        expected_seq: i64,
    ) -> Result<Vec<crate::transport::fds::Fd>, String> {
        use crate::transport::fds::Ancillary;

        let Received::Kept(received) = &mut self.received else {
            return Ok(Vec::new());
        };
        let Some(mut seq) = self.received_seq else {
            return Err(UNPAIRED.to_owned());
        };
        // Drop anything received before this sequence number. No one waited for
        // it, so no one gets it. C++ may have an off-by-one bug here, I haven't
        // investigated `RocketClient.cpp:456-461` too closely.
        while seq < expected_seq
            && let Some(older) = received.pop_front()
        {
            let Ancillary::Whole(fds) = older else {
                self.received_seq = None;
                return Err(format!(
                    "the file descriptors numbered {seq} were truncated and no reply \
                     claimed them, so the ones after them can't be numbered"
                ));
            };
            seq = crate::transport::fds::advance_seq(seq, fds.len());
        }
        self.received_seq = Some(seq);
        let batch = if seq == expected_seq {
            received.pop_front()
        } else {
            None
        };
        let Some(batch) = batch else {
            return Err(match received.front() {
                Some(_) => format!(
                    "a reply claimed {expected_count} file descriptors with sequence \
                     number {expected_seq}, but the next to arrive are numbered {seq}"
                ),
                None => format!(
                    "a reply claimed {expected_count} file descriptors with sequence \
                     number {expected_seq}, but none had arrived"
                ),
            });
        };
        self.received_seq = Some(crate::transport::fds::advance_seq(
            expected_seq,
            expected_count,
        ));
        match batch {
            Ancillary::Whole(fds) if fds.len() == expected_count => Ok(fds),
            Ancillary::Whole(fds) => Err(format!(
                "got {} file descriptors with sequence number {seq}, but expected \
                 {expected_count}",
                fds.len()
            )),
            Ancillary::Truncated => Err(format!(
                "the kernel dropped some of the {expected_count} file descriptors \
                 numbered {expected_seq}"
            )),
        }
    }
}

macro_rules! delegate {
    ($self:ident, $inner:ident, $body:expr) => {
        match $self.get_mut() {
            Stream::Tcp($inner) => {
                let $inner = Pin::new($inner);
                $body
            }
            Stream::Tls($inner) => {
                let $inner = Pin::new($inner.as_mut());
                $body
            }
            #[cfg(unix)]
            Stream::Unix($inner) => {
                let $inner = Pin::new(&mut $inner.socket);
                $body
            }
            #[cfg(windows)]
            Stream::Unix($inner) => {
                let $inner = Pin::new($inner);
                $body
            }
            #[cfg(any(unix, windows))]
            Stream::UnixTls($inner) => {
                let $inner = Pin::new($inner.as_mut());
                $body
            }
            Stream::Handed($inner) => {
                let $inner = Pin::new($inner.as_mut());
                $body
            }
        }
    };
}

#[cfg(unix)]
impl AsyncRead for FdSocket {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        use std::os::fd::AsRawFd;

        let this = self.get_mut();
        let raw = this.socket.as_raw_fd();
        loop {
            if this.received_seq.is_none() {
                return Poll::Ready(Err(io::Error::new(io::ErrorKind::InvalidData, UNPAIRED)));
            }
            std::task::ready!(this.socket.poll_read_ready(cx))?;
            // `try_io` is what clears tokio's readiness on `WouldBlock`; doing
            // the syscall outside it would spin.
            let mut control = crate::transport::fds::Control::new();
            let attempt = this.socket.try_io(tokio::io::Interest::READABLE, || {
                // SAFETY: `recvmsg` only writes into the buffer, so no byte
                // the `ReadBuf` already holds as initialized is unmade by it.
                crate::transport::fds::recv_with_fds(
                    raw,
                    unsafe { buf.unfilled_mut() },
                    control.as_mut(),
                )
            });
            match attempt {
                Ok((read, ancillary)) => {
                    if !matches!(&ancillary, crate::transport::fds::Ancillary::Whole(fds) if fds.is_empty())
                        && let Received::Kept(received) = &mut this.received
                    {
                        received.push_back(ancillary);
                    }
                    // SAFETY: `recvmsg` wrote `read` bytes into the unfilled
                    // region, so exactly that many are now initialized.
                    unsafe { buf.assume_init(read) };
                    buf.advance(read);
                    return Poll::Ready(Ok(()));
                }
                #[cfg(target_vendor = "apple")]
                Err(error) if error.raw_os_error() == Some(libc::EMFILE) => {
                    if let Received::Kept(received) = &mut this.received {
                        received.push_back(crate::transport::fds::Ancillary::Truncated);
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => return Poll::Ready(Err(error)),
            }
        }
    }
}

#[cfg(unix)]
impl AsyncWrite for FdSocket {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        std::task::ready!(this.poll_send_unsent(cx))?;
        Pin::new(&mut this.socket).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        std::task::ready!(this.poll_send_unsent(cx))?;
        Pin::new(&mut this.socket).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.socket.is_write_vectored()
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        std::task::ready!(this.poll_send_unsent(cx))?;
        Pin::new(&mut this.socket).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        std::task::ready!(this.poll_send_unsent(cx))?;
        Pin::new(&mut this.socket).poll_shutdown(cx)
    }
}

impl AsyncRead for Stream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Stream::Tcp(inner) => Pin::new(inner).poll_read(cx, buf),
            Stream::Tls(inner) => Pin::new(inner.as_mut()).poll_read(cx, buf),
            #[cfg(unix)]
            Stream::Unix(inner) => Pin::new(inner).poll_read(cx, buf),
            #[cfg(windows)]
            Stream::Unix(inner) => Pin::new(inner).poll_read(cx, buf),
            #[cfg(any(unix, windows))]
            Stream::UnixTls(inner) => Pin::new(inner.as_mut()).poll_read(cx, buf),
            Stream::Handed(inner) => Pin::new(inner.as_mut()).poll_read(cx, buf),
        }
    }
}

#[derive(Debug)]
pub(crate) enum FdsNotSent {
    Refused(io::Error),
    Failed(io::Error),
}

impl FdsNotSent {
    fn of(error: io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::NotConnected => FdsNotSent::Failed(error),
            _ => FdsNotSent::Refused(error),
        }
    }

    #[cfg(unix)]
    fn into_error(self) -> io::Error {
        match self {
            FdsNotSent::Refused(error) | FdsNotSent::Failed(error) => error,
        }
    }
}

impl Stream {
    pub(crate) fn close_received_fds(&mut self) {
        match self {
            #[cfg(unix)]
            Stream::Unix(inner) => inner.received = Received::Closed,
            #[cfg(unix)]
            Stream::UnixTls(inner) => inner.get_mut().0.received = Received::Closed,
            _ => {}
        }
    }
}

pub(crate) trait SendFds {
    fn poll_write_with_fds(
        &mut self,
        cx: &mut Context<'_>,
        buf: &[u8],
        fds: &std::sync::Arc<Vec<crate::transport::fds::Fd>>,
    ) -> Poll<Result<usize, FdsNotSent>>;

    fn passes_fds(&self) -> bool;

    fn claim_fd_seq(&mut self, count: usize) -> Option<i64>;

    fn unclaim_fd_seq(&mut self, seq: i64);

    fn take_received_fds(
        &mut self,
        expected_count: usize,
        expected_seq: i64,
    ) -> Result<Vec<crate::transport::fds::Fd>, String>;
}

impl SendFds for Stream {
    fn poll_write_with_fds(
        &mut self,
        cx: &mut Context<'_>,
        buf: &[u8],
        fds: &std::sync::Arc<Vec<crate::transport::fds::Fd>>,
    ) -> Poll<Result<usize, FdsNotSent>> {
        #[cfg(not(unix))]
        let _ = (&cx, buf, fds);
        match self {
            #[cfg(unix)]
            Stream::Unix(inner) => inner.poll_send_with_fds(cx, buf, fds),
            #[cfg(unix)]
            Stream::UnixTls(inner) => {
                poll_seal_with_fds(inner, cx, buf, fds).map_err(FdsNotSent::Failed)
            }
            _ => Poll::Ready(Err(FdsNotSent::of(io::Error::new(
                io::ErrorKind::Unsupported,
                "file descriptors can only be passed over a unix socket",
            )))),
        }
    }

    #[cfg(unix)]
    fn passes_fds(&self) -> bool {
        matches!(self, Stream::Unix(_) | Stream::UnixTls(_))
    }

    #[cfg(not(unix))]
    fn passes_fds(&self) -> bool {
        false
    }

    fn claim_fd_seq(&mut self, count: usize) -> Option<i64> {
        #[cfg(not(unix))]
        let _ = count;
        match self {
            #[cfg(unix)]
            Stream::Unix(inner) => Some(inner.claim_send_seq(count)),
            #[cfg(unix)]
            Stream::UnixTls(inner) => Some(inner.get_mut().0.claim_send_seq(count)),
            _ => None,
        }
    }

    fn unclaim_fd_seq(&mut self, seq: i64) {
        #[cfg(not(unix))]
        let _ = seq;
        match self {
            #[cfg(unix)]
            Stream::Unix(inner) => inner.unclaim_send_seq(seq),
            #[cfg(unix)]
            Stream::UnixTls(inner) => inner.get_mut().0.unclaim_send_seq(seq),
            _ => {}
        }
    }

    fn take_received_fds(
        &mut self,
        expected_count: usize,
        expected_seq: i64,
    ) -> Result<Vec<crate::transport::fds::Fd>, String> {
        #[cfg(not(unix))]
        let _ = (expected_count, expected_seq);
        match self {
            #[cfg(unix)]
            Stream::Unix(inner) => inner.take_received(expected_count, expected_seq),
            #[cfg(unix)]
            Stream::UnixTls(inner) => inner
                .get_mut()
                .0
                .take_received(expected_count, expected_seq),
            _ => Err(
                "a reply carried file descriptors over a transport that cannot have \
                 sent any"
                    .to_owned(),
            ),
        }
    }
}

#[cfg(unix)]
fn poll_seal_with_fds(
    inner: &mut tokio_rustls::client::TlsStream<FdSocket>,
    cx: &mut Context<'_>,
    buf: &[u8],
    fds: &std::sync::Arc<Vec<crate::transport::fds::Fd>>,
) -> Poll<io::Result<usize>> {
    let (socket, connection) = inner.get_mut();
    std::task::ready!(socket.poll_send_unsent(cx))?;
    let mut records = Vec::new();
    while connection.wants_write() {
        connection.write_tls(&mut records)?;
    }
    let accepted = io::Write::write(&mut connection.writer(), buf)?;
    while connection.wants_write() {
        connection.write_tls(&mut records)?;
    }
    socket.unsent = records.into();
    socket.unsent_fds = Some(std::sync::Arc::clone(fds));
    if let Poll::Ready(Err(error)) = socket.poll_send_unsent(cx) {
        return Poll::Ready(Err(error));
    }
    Poll::Ready(Ok(accepted))
}

impl AsyncWrite for Stream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        delegate!(self, inner, inner.poll_write(cx, buf))
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        delegate!(self, inner, inner.poll_write_vectored(cx, bufs))
    }

    fn is_write_vectored(&self) -> bool {
        match self {
            Stream::Tcp(inner) => inner.is_write_vectored(),
            // `SslStream` has to feed each buffer through the record layer, so
            // it takes the default `poll_write_vectored` which writes only the
            // first slice. Returning `false` here prevents the driver from
            // building an unnecessary iovec array.
            Stream::Tls(_) => false,
            #[cfg(any(unix, windows))]
            Stream::UnixTls(_) => false,
            #[cfg(unix)]
            Stream::Unix(inner) => inner.socket.is_write_vectored(),
            #[cfg(windows)]
            Stream::Unix(inner) => inner.is_write_vectored(),
            Stream::Handed(inner) => inner.is_write_vectored(),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        delegate!(self, inner, inner.poll_flush(cx))
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        delegate!(self, inner, inner.poll_shutdown(cx))
    }
}

#[derive(Clone)]
pub(crate) enum Remote {
    Plaintext(Endpoint),
    Tls(Arc<TlsConfig>),
    Handed(Arc<Mutex<Option<Box<dyn Io>>>>),
}

impl std::fmt::Display for Remote {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Remote::Plaintext(endpoint) => write!(formatter, "{endpoint}"),
            Remote::Tls(config) => write!(formatter, "{}", config.endpoint()),
            Remote::Handed(_) => formatter.write_str("the caller's stream"),
        }
    }
}

pub(crate) async fn connect(
    remote: &Remote,
    timeout: Option<Duration>,
) -> Result<Stream, ThriftError> {
    let attempt = match remote {
        Remote::Plaintext(endpoint) => dial(endpoint, None),
        Remote::Tls(config) => dial(config.endpoint(), Some(config)),
        Remote::Handed(handed) => {
            return handed
                .lock()
                .ok()
                .and_then(|mut held| held.take())
                .map(Stream::Handed)
                .ok_or_else(|| {
                    ThriftError::Transport(TransportError::ConnectFailed {
                        peer: remote.to_string(),
                        error: Arc::new(io::Error::other("an earlier connection took it")),
                    })
                });
        }
    };
    match timeout {
        // The handshake is inside the timeout: a peer that completes the TCP
        // connect and then stalls has not connected.
        Some(timeout) => runtime::timeout(timeout, attempt).await.map_err(|_| {
            ThriftError::Transport(TransportError::ConnectTimeout {
                peer: remote.to_string(),
                after: timeout,
            })
        })?,
        None => attempt.await,
    }
}

async fn dial(endpoint: &Endpoint, tls: Option<&TlsConfig>) -> Result<Stream, ThriftError> {
    let failed = |error: io::Error| {
        TransportError::connecting(
            endpoint.to_string(),
            error,
            matches!(endpoint, Endpoint::Unix(_)),
        )
    };
    match endpoint {
        Endpoint::Inet(address) => {
            let socket = TcpStream::connect(address).await.map_err(failed)?;
            socket.set_nodelay(true).map_err(failed)?;
            match tls {
                Some(config) => Ok(Stream::Tls(Box::new(config.handshake(socket).await?))),
                None => Ok(Stream::Tcp(socket)),
            }
        }
        #[cfg(unix)]
        Endpoint::Unix(path) => {
            let socket = FdSocket::new(UnixStream::connect(path).await.map_err(failed)?);
            match tls {
                Some(config) => Ok(Stream::UnixTls(Box::new(config.handshake(socket).await?))),
                None => Ok(Stream::Unix(socket)),
            }
        }
        #[cfg(windows)]
        Endpoint::Unix(path) => {
            // `tokio-uds-compat` requires a blocking call; timeouts end the wait, not the connect.
            let path = path.clone();
            let runtime = tokio::runtime::Handle::current();
            let socket = tokio::task::spawn_blocking(move || {
                runtime.block_on(tokio_uds_compat::UnixStream::connect(path))
            })
            .await
            .map_err(|error| failed(io::Error::other(error)))?
            .map_err(failed)?;
            match tls {
                Some(config) => Ok(Stream::UnixTls(Box::new(config.handshake(socket).await?))),
                None => Ok(Stream::Unix(socket)),
            }
        }
        #[cfg(feature = "wasm")]
        Endpoint::Unix(path) => {
            let socket = TcpStream::connect_path(path).await.map_err(failed)?;
            match tls {
                Some(config) => Ok(Stream::Tls(Box::new(config.handshake(socket).await?))),
                None => Ok(Stream::Tcp(socket)),
            }
        }
        #[cfg(not(any(unix, windows, feature = "wasm")))]
        Endpoint::Unix(_) => Err(failed(io::Error::new(
            io::ErrorKind::Unsupported,
            "unix domain sockets are not available on this platform",
        ))),
    }
}

pub(crate) struct FailedWrite {
    reason: CloseCause,
    grace: Pin<Box<Sleep>>,
}

impl FailedWrite {
    pub(crate) fn new(reason: CloseCause) -> Self {
        FailedWrite {
            reason,
            grace: Box::pin(runtime::sleep(Duration::ZERO)),
        }
    }

    pub(crate) fn poll_reason(&mut self, cx: &mut Context<'_>) -> Poll<CloseCause> {
        self.grace.as_mut().poll(cx).map(|()| self.reason.clone())
    }
}

#[cfg(feature = "http")]
#[derive(Clone, Default)]
pub(crate) struct Failure(Arc<OnceLock<CloseCause>>);

#[cfg(feature = "http")]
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

#[cfg(feature = "http")]
pub(crate) struct Watched {
    stream: Stream,
    failure: Failure,
    failed_write: Option<FailedWrite>,
    read_ahead: BytesMut,
}

#[cfg(feature = "http")]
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

#[cfg(feature = "http")]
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

#[cfg(feature = "http")]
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoints_display_distinguishably() {
        assert_eq!(
            Endpoint::Inet("127.0.0.1:80".parse().expect("addr")).to_string(),
            "127.0.0.1:80"
        );
        assert_eq!(
            Endpoint::Unix(PathBuf::from("/tmp/s")).to_string(),
            "unix:/tmp/s"
        );
    }

    #[cfg(unix)]
    fn pipe_holding(contents: &str) -> crate::transport::fds::Fd {
        use std::io::Write;

        let (reader, mut writer) = std::io::pipe().expect("a pipe");
        writer.write_all(contents.as_bytes()).expect("the contents");
        reader.into()
    }

    #[cfg(unix)]
    fn read_all(fds: Vec<crate::transport::fds::Fd>) -> Vec<String> {
        use std::io::Read;

        fds.into_iter()
            .map(|fd| {
                let mut contents = String::new();
                std::fs::File::from(fd)
                    .read_to_string(&mut contents)
                    .expect("a pipe's contents");
                contents
            })
            .collect()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn tls_descriptors_ride_the_records_that_end_their_frame() {
        use std::io::Read;
        use std::os::fd::AsRawFd;
        use std::sync::Arc;

        use rcgen::BasicConstraints;
        use rcgen::CertificateParams;
        use rcgen::CertifiedIssuer;
        use rcgen::IsCa;
        use rcgen::KeyPair;
        use rustls::pki_types::PrivatePkcs8KeyDer;
        use rustls::pki_types::ServerName;

        let mut params = CertificateParams::default();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let root = CertifiedIssuer::self_signed(params, KeyPair::generate().expect("a root key"))
            .expect("the root signs itself");
        let key = KeyPair::generate().expect("a leaf key");
        let leaf = CertificateParams::new(["peer.test".to_owned()])
            .expect("a DNS SAN")
            .signed_by(&key, &root)
            .expect("the root signs the leaf");
        let provider = crate::tls::crypto_provider();
        let mut roots = rustls::RootCertStore::empty();
        roots
            .add(root.der().clone())
            .expect("the root is a trust anchor");
        let connector = tokio_rustls::TlsConnector::from(Arc::new(
            rustls::ClientConfig::builder_with_provider(Arc::clone(&provider))
                .with_safe_default_protocol_versions()
                .expect("the provider supports rustls' default protocol versions")
                .with_root_certificates(roots)
                .with_no_client_auth(),
        ));
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(
            rustls::ServerConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .expect("the provider supports rustls' default protocol versions")
                .with_no_client_auth()
                .with_single_cert(
                    vec![leaf.der().clone()],
                    PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
                )
                .expect("the leaf and its key match"),
        ));

        let (client, server) = tokio::net::UnixStream::pair().expect("a socket pair");
        let send_buffer: libc::c_int = 4096;
        // SAFETY: `send_buffer` outlives the call and its size is passed with it.
        let shrunk = unsafe {
            libc::setsockopt(
                client.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_SNDBUF,
                (&raw const send_buffer).cast(),
                std::mem::size_of_val(&send_buffer) as libc::socklen_t,
            )
        };
        assert_eq!(shrunk, 0, "{}", io::Error::last_os_error());
        let name = ServerName::try_from("peer.test").expect("a server name");
        let (client, server) = tokio::join!(
            connector.connect(name, FdSocket::new(client)),
            acceptor.accept(server)
        );
        let mut stream = Stream::UnixTls(Box::new(client.expect("the client handshakes")));
        let (server, mut session) = server.expect("the server handshakes").into_inner();

        let prefix = vec![b'p'; 1 << 20];
        let first = vec![b'1'; 100];
        let second = vec![b'2'; 100];
        let one = Arc::new(vec![pipe_holding("one")]);
        let two = Arc::new(vec![pipe_holding("two")]);

        let mut cx = Context::from_waker(std::task::Waker::noop());
        let mut accepted = 0;
        while let Poll::Ready(written) =
            Pin::new(&mut stream).poll_write(&mut cx, &prefix[accepted..])
        {
            accepted += written.expect("the prefix is written");
        }
        assert!(
            matches!(
                stream.poll_write_with_fds(&mut cx, &first, &one),
                Poll::Ready(Ok(written)) if written == first.len()
            ),
            "rustls takes the first frame behind the records it still holds"
        );
        assert!(
            stream
                .poll_write_with_fds(&mut cx, &second, &two)
                .is_pending(),
            "the second frame waits until the first frame's records are out"
        );

        let expected = accepted + first.len() + second.len();
        let reader = tokio::spawn(async move {
            let mut control = crate::transport::fds::Control::new();
            let mut buf = vec![0u8; 64 * 1024];
            let mut plaintext = Vec::new();
            let mut batches = Vec::new();
            while plaintext.len() < expected {
                server.readable().await.expect("the socket polls");
                // SAFETY: `buf` is initialized, so viewing it as possibly
                // uninitialized hides nothing `recv_with_fds` could rely on.
                let uninit = unsafe {
                    &mut *(std::ptr::from_mut(&mut buf[..]) as *mut [std::mem::MaybeUninit<u8>])
                };
                let (read, fds) = match server.try_io(tokio::io::Interest::READABLE, || {
                    crate::transport::fds::recv_with_fds(
                        server.as_raw_fd(),
                        uninit,
                        control.as_mut(),
                    )
                }) {
                    Ok((read, crate::transport::fds::Ancillary::Whole(fds))) => (read, fds),
                    Ok((_, crate::transport::fds::Ancillary::Truncated)) => {
                        panic!("room for every descriptor")
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
                    Err(error) => panic!("the server's read failed: {error}"),
                };
                assert_ne!(read, 0, "the client hung up early");
                if !fds.is_empty() {
                    batches.push((plaintext.len(), fds));
                }
                let mut records = &buf[..read];
                while !records.is_empty() {
                    session.read_tls(&mut records).expect("the records buffer");
                    session.process_new_packets().expect("the records decrypt");
                    let mut chunk = [0u8; 16 * 1024];
                    loop {
                        match session.reader().read(&mut chunk) {
                            Ok(0) => panic!("the client closed the session early"),
                            Ok(count) => plaintext.extend_from_slice(&chunk[..count]),
                            Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                            Err(error) => panic!("the plaintext reads: {error}"),
                        }
                    }
                }
            }
            (plaintext, batches)
        });

        let written = std::future::poll_fn(|cx| stream.poll_write_with_fds(cx, &second, &two))
            .await
            .expect("the second frame is written");
        assert_eq!(written, second.len());
        std::future::poll_fn(|cx| Pin::new(&mut stream).poll_flush(cx))
            .await
            .expect("everything is flushed");
        let (plaintext, batches) = reader.await.expect("the server's reader");

        assert!(
            plaintext == [&prefix[..accepted], &first[..], &second[..]].concat(),
            "the server reads every byte in order"
        );
        let [(before_one, one), (before_two, two)] =
            <[_; 2]>::try_from(batches).expect("one batch per frame, each in its own read");
        assert!(before_one < accepted + first.len(), "{before_one}");
        assert!(before_two < expected, "{before_two}");
        assert_eq!(read_all(one), ["one"]);
        assert_eq!(read_all(two), ["two"]);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn a_unix_endpoint_dials_an_af_unix_socket_on_windows() {
        use tokio::io::AsyncReadExt;
        use tokio::io::AsyncWriteExt;

        let path =
            std::env::temp_dir().join(format!("nativeclient-io-test-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let listener = tokio_uds_compat::UnixListener::bind(&path).expect("bind");
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut ping = [0; 4];
            socket.read_exact(&mut ping).await.expect("read the ping");
            socket.write_all(b"pong").await.expect("write the pong");
            ping
        });

        let exchange = async {
            let mut stream = connect(
                &Endpoint::Unix(path.clone()),
                Some(Duration::from_secs(30)),
                None,
            )
            .await
            .expect("dial the AF_UNIX socket");
            stream.write_all(b"ping").await.expect("write the ping");
            let mut pong = [0; 4];
            stream.read_exact(&mut pong).await.expect("read the pong");
            pong
        };
        let pong = tokio::time::timeout(Duration::from_secs(60), exchange)
            .await
            .expect("the ping and pong take under a minute");

        assert_eq!(&server.await.expect("the listener's task"), b"ping");
        assert_eq!(&pong, b"pong", "the listener's reply comes back");
        let _ = std::fs::remove_file(&path);
    }
}
