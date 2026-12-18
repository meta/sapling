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
use crate::header::metadata;
use crate::health::Health;
use crate::http::framing;
use crate::http::message;
use crate::http::stream;
use crate::http::stream::StreamOpened;
use crate::io::Failure;
use crate::io::Remote;
use crate::io::Watched;
use crate::response::ResponseHandle;
use crate::rpc_options::RpcOptions;
use crate::runtime;
use crate::runtime::Spawner;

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

fn fail_command(command: Command, error: ThriftError) {
    match command {
        Command::Unary(request) => {
            let _ = request.reply.send(Err(error));
        }
        Command::Stream(request) => {
            let _ = request.open.send(Err(error));
        }
    }
}

async fn fail_everything(
    error: ThriftError,
    first: Command,
    mut requests: mpsc::UnboundedReceiver<Command>,
    health: Health,
) {
    health.spend();
    fail_command(first, error.clone());
    while let Some(command) = requests.recv().await {
        fail_command(command, error.clone());
    }
}

async fn drive(
    config: Arc<ConnectionConfig>,
    mut requests: mpsc::UnboundedReceiver<Command>,
    health: Health,
) {
    let Some(first) = requests.recv().await else {
        health.spend();
        return;
    };

    let stream = match crate::io::connect(&config.remote, config.connect_timeout).await {
        Ok(stream) => stream,
        Err(error) => return fail_everything(error, first, requests, health).await,
    };

    let failure = Failure::default();
    let stream = Watched::new(stream, failure.clone());
    let (sender, connection) = match h2::client::Builder::new()
        .initial_connection_window_size(CONNECTION_WINDOW)
        .handshake(stream)
        .await
    {
        Ok(pair) => pair,
        Err(error) => {
            return fail_everything(
                ThriftError::Transport(match failure.kept() {
                    Some(cause) => TransportError::Closed(cause),
                    None => TransportError::ConnectFailed {
                        peer: config.remote.endpoint().to_string(),
                        error: Arc::new(if error.is_io() {
                            error.into_io().expect("is_io means into_io is Some")
                        } else {
                            std::io::Error::other(http2_error(&error))
                        }),
                    },
                }),
                first,
                requests,
                health,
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
                return fail_everything(failed(&error, &failure), request, requests, health).await;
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
                options,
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
