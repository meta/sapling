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
use std::task::Context;
use std::task::Poll;
use std::time::Duration;

use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;
use tokio::io::ReadBuf;

use crate::error::CloseCause;
use crate::error::ThriftError;
use crate::error::TransportError;
use crate::runtime;
use crate::runtime::Sleep;
use crate::runtime::TcpStream;
use crate::tls::TlsConfig;
#[cfg(unix)]
use crate::transport::fds::FdSocket;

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

#[cfg(not(feature = "wasm"))]
pub(crate) trait Io: AsyncRead + AsyncWrite + Send + Unpin {}

#[cfg(not(feature = "wasm"))]
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Io for T {}

#[cfg(feature = "wasm")]
pub(crate) trait Io: AsyncRead + AsyncWrite + Unpin {}

#[cfg(feature = "wasm")]
impl<T: AsyncRead + AsyncWrite + Unpin> Io for T {}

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
