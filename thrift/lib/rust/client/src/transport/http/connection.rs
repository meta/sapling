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

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use bytes::BytesMut;
use fbthrift::ProtocolID;
use h2::SendStream;
use h2::client::ResponseFuture;
use h2::client::SendRequest;
use http::HeaderName;
use http::HeaderValue;
use http::Request;
use http::Uri;
use rpc_metadata::RpcKind;
use tokio::sync::mpsc;
use tokio::sync::oneshot;

use crate::error::CloseCause;
use crate::error::Http2Code;
use crate::error::Http2Error;
use crate::error::Http2Initiator;
use crate::error::ThriftError;
use crate::error::TransportError;
use crate::health::Health;
use crate::io::Remote;
use crate::protocol;
use crate::protocol::Fail;
use crate::response::ResponseHandle;
use crate::rpc_options::RpcOptions;
use crate::runtime;
use crate::runtime::Spawner;
use crate::stream::ChunkClock;
use crate::transport::header::metadata;
use crate::transport::http::framing;
use crate::transport::http::message;
use crate::transport::http::stream;
use crate::transport::http::stream::StreamOpened;
use crate::transport::http::watch::Failure;
use crate::transport::http::watch::Watched;

/// mirrors `kConnectionWindow`
const CONNECTION_WINDOW: u32 = 10 << 20;

pub(crate) struct ConnectionConfig {
    pub(crate) remote: Remote,
    pub(crate) connect_timeout: Option<Duration>,
    pub(crate) agent: String,
    pub(crate) uri: Uri,
}

pub(crate) struct UnaryRequest {
    pub(crate) payload: Bytes,
    pub(crate) protocol: ProtocolID,
    pub(crate) options: RpcOptions,
    pub(crate) default_timeout: Option<Duration>,
    pub(crate) observe: Option<ResponseHandle>,
    pub(crate) reply: oneshot::Sender<Result<Bytes, ThriftError>>,
}

impl UnaryRequest {
    fn timeout(&self) -> Option<Duration> {
        self.options.timeout.or(self.default_timeout)
    }
}

pub(crate) struct StreamRequest {
    pub(crate) payload: Bytes,
    pub(crate) protocol: ProtocolID,
    pub(crate) options: RpcOptions,
    pub(crate) default_timeout: Option<Duration>,
    pub(crate) clock: ChunkClock,
    pub(crate) observe: Option<ResponseHandle>,
    pub(crate) open: oneshot::Sender<Result<StreamOpened, ThriftError>>,
}

pub(crate) enum Command {
    Unary(UnaryRequest),
    Stream(StreamRequest),
}

#[derive(Clone)]
pub(crate) struct Connection {
    requests: mpsc::UnboundedSender<Command>,
    health: Health,
}

impl Connection {
    pub(crate) fn spawn(handle: &Spawner, config: Arc<ConnectionConfig>) -> Connection {
        let (requests, receiver) = mpsc::unbounded_channel();
        let health = Health::default();
        handle.spawn(drive(config, receiver, health.clone()));
        Connection { requests, health }
    }

    pub(crate) fn send(&self, command: Command) -> Result<(), ThriftError> {
        self.requests
            .send(command)
            .map_err(|_| ThriftError::Transport(TransportError::Closed(CloseCause::TaskExited)))
    }

    pub(crate) fn good(&self) -> bool {
        self.health.good()
    }
}

impl Fail for Command {
    fn fail(self, error: ThriftError) {
        match self {
            Command::Unary(request) => {
                let _ = request.reply.send(Err(error));
            }
            Command::Stream(request) => {
                let _ = request.open.send(Err(error));
            }
        }
    }
}

async fn drive(
    config: Arc<ConnectionConfig>,
    mut requests: mpsc::UnboundedReceiver<Command>,
    health: Health,
) {
    let Some((mut stream, first)) = protocol::connect_on_first_request(
        &config.remote,
        config.connect_timeout,
        &mut requests,
        &health,
    )
    .await
    else {
        return;
    };
    stream.close_received_fds();

    let failure = Failure::default();
    let stream = Watched::new(stream, failure.clone());
    let (sender, connection) = match h2::client::Builder::new()
        .initial_connection_window_size(CONNECTION_WINDOW)
        .handshake(stream)
        .await
    {
        Ok(pair) => pair,
        Err(error) => {
            return protocol::fail_everything(
                ThriftError::Transport(match failure.kept() {
                    Some(cause) => TransportError::Closed(cause),
                    None => TransportError::ConnectFailed {
                        peer: config.remote.to_string(),
                        error: Arc::new(if error.is_io() {
                            error.into_io().expect("is_io means into_io is Some")
                        } else {
                            std::io::Error::other(http2_error(&error))
                        }),
                    },
                }),
                first,
                &mut requests,
                &health,
            )
            .await;
        }
    };
    runtime::spawn({
        let health = health.clone();
        async move {
            let _ = connection.await;
            health.spend();
        }
    });

    let mut sender = sender;
    let mut queued = Some(first);
    loop {
        let request = match queued.take() {
            Some(request) => request,
            None => match requests.recv().await {
                Some(request) => request,
                None => break,
            },
        };
        sender = match sender.ready().await {
            Ok(ready) => ready,
            Err(error) => {
                return protocol::fail_everything(
                    failed(&error, &failure),
                    request,
                    &mut requests,
                    &health,
                )
                .await;
            }
        };
        dispatch(&mut sender, &config, &failure, request);
    }
    health.spend();
}

fn dispatch(
    sender: &mut SendRequest<Bytes>,
    config: &Arc<ConnectionConfig>,
    failure: &Failure,
    command: Command,
) {
    match command {
        Command::Unary(request) => dispatch_unary(sender, config, failure, request),
        Command::Stream(request) => dispatch_stream(sender, config, failure, request),
    }
}

fn send(
    sender: &mut SendRequest<Bytes>,
    failure: &Failure,
    request: Request<()>,
    payload: Bytes,
) -> Result<(ResponseFuture, SendStream<Bytes>), ThriftError> {
    let (response, mut body) = sender
        .send_request(request, false)
        .map_err(|error| failed(&error, failure))?;
    body.send_data(payload, true)
        .map_err(|error| failed(&error, failure))?;
    Ok((response, body))
}

fn dispatch_unary(
    sender: &mut SendRequest<Bytes>,
    config: &Arc<ConnectionConfig>,
    failure: &Failure,
    request: UnaryRequest,
) {
    let waited = request.timeout();
    let UnaryRequest {
        payload,
        protocol,
        options,
        observe,
        reply,
        default_timeout: _,
    } = request;

    let built = message::request(
        &config.uri,
        protocol,
        &config.agent,
        &metadata::request_headers(&options),
    )
    .and_then(|built| send(sender, failure, built, payload))
    .map(|(response, _)| response);

    let response = match built {
        Ok(response) => response,
        Err(error) => {
            let _ = reply.send(Err(error));
            return;
        }
    };

    let failure = failure.clone();
    runtime::spawn(async move {
        let answer = match waited {
            Some(waited) => {
                match runtime::timeout(waited, exchange(response, observe, &failure)).await {
                    Ok(answer) => answer,
                    Err(_) => Err(ThriftError::Transport(TransportError::Timeout(waited))),
                }
            }
            None => exchange(response, observe, &failure).await,
        };
        let _ = reply.send(answer);
    });
}

fn dispatch_stream(
    sender: &mut SendRequest<Bytes>,
    config: &Arc<ConnectionConfig>,
    failure: &Failure,
    request: StreamRequest,
) {
    let StreamRequest {
        payload,
        protocol,
        options,
        default_timeout,
        clock,
        observe,
        open,
    } = request;

    let sent = message::request(
        &config.uri,
        protocol,
        &config.agent,
        &metadata::request_headers(&options),
    )
    .and_then(|mut built| {
        built.headers_mut().insert(
            HeaderName::from_static(framing::RPCKIND_HEADER),
            HeaderValue::from(RpcKind::SINGLE_REQUEST_STREAMING_RESPONSE.0),
        );
        send(sender, failure, built, payload)
    });

    match sent {
        Ok((response, body)) => {
            runtime::spawn(stream::receive(stream::Call {
                response,
                body,
                failure: failure.clone(),
                protocol,
                timeout: options.timeout.or(default_timeout),
                clock,
                observe,
                open,
            }));
        }
        Err(error) => {
            let _ = open.send(Err(error));
        }
    }
}

async fn exchange(
    response: ResponseFuture,
    observe: Option<ResponseHandle>,
    failure: &Failure,
) -> Result<Bytes, ThriftError> {
    let (parts, mut body) = response
        .await
        .map_err(|error| failed(&error, failure))?
        .into_parts();

    let mut collected = BytesMut::new();
    while let Some(chunk) = body.data().await {
        let chunk = chunk.map_err(|error| failed(&error, failure))?;
        body.flow_control()
            .release_capacity(chunk.len())
            .map_err(|error| failed(&error, failure))?;
        collected.extend_from_slice(&chunk);
    }

    let answer = message::reply(parts.status, collected.freeze())?;
    // C++ builds `THeader` on success and a failed request has none at all, see
    // `HTTPClientChannel.cpp:274-284`
    if let Some(observe) = &observe {
        observe.record_headers(message::read_headers(&parts.headers));
    }
    Ok(answer)
}

pub(crate) fn failed(error: &h2::Error, failure: &Failure) -> ThriftError {
    ThriftError::Transport(match failure.kept() {
        Some(cause) if error.is_io() => TransportError::Closed(cause),
        _ => TransportError::Http2(http2_error(error)),
    })
}

fn http2_error(error: &h2::Error) -> Http2Error {
    let by = if error.is_remote() {
        Http2Initiator::Remote
    } else if error.is_library() {
        Http2Initiator::Library
    } else {
        Http2Initiator::User
    };
    match error
        .reason()
        .map(|reason| Http2Code::from(u32::from(reason)))
    {
        Some(code) if error.is_reset() => Http2Error::Reset { code, by },
        Some(code) if error.is_go_away() => Http2Error::GoAway { code, by },
        Some(code) => Http2Error::Protocol(code),
        None => match error.get_io() {
            Some(io) => Http2Error::Io(Arc::new(std::io::Error::new(io.kind(), io.to_string()))),
            None => Http2Error::User(error.to_string()),
        },
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::fd::AsFd;
    use std::os::fd::AsRawFd;

    use tokio::io::AsyncReadExt;

    use super::*;

    const EMPTY_SETTINGS: [u8; 9] = [0, 0, 0, 0x4, 0, 0, 0, 0, 0];

    #[tokio::test]
    async fn an_http_channel_closes_the_descriptors_its_peer_sends() {
        let directory =
            tempfile::tempdir_in("/tmp").expect("a directory short enough for a socket");
        let path = directory.path().join("peer.sock");
        let listener = tokio::net::UnixListener::bind(&path).expect("a listener");
        let connection = Connection::spawn(
            &tokio::runtime::Handle::current(),
            Arc::new(ConnectionConfig {
                remote: Remote::Plaintext(crate::io::Endpoint::Unix(path)),
                connect_timeout: None,
                agent: String::new(),
                uri: Uri::from_static("http://peer/"),
            }),
        );
        let (reply, _answer) = oneshot::channel();
        connection
            .send(Command::Unary(UnaryRequest {
                payload: Bytes::from_static(b"request"),
                protocol: ProtocolID::CompactProtocol,
                options: RpcOptions::default(),
                default_timeout: None,
                observe: None,
                reply,
            }))
            .expect("the driver runs");

        let (peer, _) = listener.accept().await.expect("the channel dials");
        let (mut watched, sent) = tokio::net::UnixStream::pair().expect("a pair to watch for EOF");
        crate::transport::fds::send_with_fds(peer.as_raw_fd(), &EMPTY_SETTINGS, &[sent.as_fd()])
            .expect("the peer's SETTINGS and a descriptor");
        drop(sent);

        let read = tokio::time::timeout(Duration::from_secs(10), watched.read(&mut [0u8; 1]))
            .await
            .expect("the channel closes the descriptor its peer sent")
            .expect("the read");
        assert_eq!(read, 0);
        assert!(connection.good(), "the channel stays open");
    }
}
