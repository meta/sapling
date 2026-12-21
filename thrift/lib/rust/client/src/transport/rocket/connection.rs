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

use std::collections::HashMap;
use std::io;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::task::Context;
use std::task::Poll;
use std::time::Duration;

use bytes::Bytes;
use bytes::BytesMut;
use fbthrift::ApplicationException;
use fbthrift::ApplicationExceptionErrorCode;
use fbthrift::MessageType;
use fbthrift::ProtocolID;
use rpc_metadata::CompressionAlgorithm;
use rpc_metadata::DrainCompleteCode;
use rpc_metadata::FdMetadata;
use rpc_metadata::RequestRpcMetadata;
use rpc_metadata::ResponseRpcError;
use rpc_metadata::ResponseRpcErrorCategory;
use rpc_metadata::ResponseRpcErrorCode;
use rpc_metadata::ResponseRpcMetadata;
use rpc_metadata::ServerPushMetadata;
use rpc_metadata::StreamPayloadMetadata;
use rpc_metadata::StreamRpcError;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;
use tokio::sync::mpsc;
use tokio::sync::oneshot;

use crate::any_exception::AnyException;
use crate::checksum;
use crate::compress;
use crate::compress::Negotiated;
use crate::compress::ServerSupport;
use crate::envelope;
use crate::error::CloseCause;
use crate::error::CodingError;
use crate::error::ErrorFrame;
use crate::error::ThriftError;
use crate::error::TransportError;
use crate::health::Health;
use crate::io::Remote;
use crate::protocol;
use crate::protocol::Deadlines;
use crate::protocol::Fail;
use crate::protocol::FrameQueue;
use crate::protocol::READ_CHUNK;
use crate::protocol::Writer;
use crate::protocol::Wrote;
use crate::response::FdHandle;
use crate::response::ResponseHandle;
use crate::runtime::Instant;
use crate::runtime::Spawner;
use crate::stream::Arrived;
use crate::stream::ChunkClock;
use crate::stream::StreamChunk;
use crate::stream::chunk_of;
use crate::transport::fds::Fd;
use crate::transport::fds::SendFds;
use crate::transport::rocket::frame;
use crate::transport::rocket::frame::ErrorCode;
use crate::transport::rocket::frame::FrameType;
use crate::transport::rocket::frame::Payload;
use crate::transport::rocket::frame::StreamId;
use crate::transport::rocket::metadata;
use crate::transport::rocket::metadata::Classified;

/// A sink grants the peer exactly two sends and never more: the initial
/// response and the final one. `sendRequestSink` passes 1 and the shared
/// `sendRequestStreamChannel` adds "one extra credit for initial response"
/// (`RocketClient.cpp:1154,1196-1199`). A server refuses anything under 2
/// (`RocketServerFrameContext.cpp:106-112`).
const SINK_INITIAL_REQUEST_N: u32 = 2;
/// mirrors `ClientSinkBridge::ClientDeleter`
pub(crate) const NEVER_CALLED_SINK: &[u8] =
    b"apache::thrift::TApplicationException: never called sink object";
/// mirrors `FirstRequestProcessorSink::onFirstResponse`
const PROCESS_FIRST_RESPONSE_ERROR: &[u8] =
    b"apache::thrift::TApplicationException: process first response error";
/// mirrors `RocketClient::handleFirstResponse`
const MISSING_INITIAL_RESPONSE: &str = "Received payload frame but missing initial response";

pub(crate) struct ConnectionConfig {
    pub(crate) remote: Remote,
    pub(crate) connect_timeout: Option<Duration>,
    pub(crate) setup_payload: Bytes,
    pub(crate) metadata_mime: &'static str,
    pub(crate) metadata_binary: bool,
    pub(crate) unary_response_limit: Option<usize>,
}

pub(crate) enum RequestMetadata {
    Encoded(Bytes),
    WithFds {
        metadata: Box<RequestRpcMetadata>,
        fds: Arc<Vec<Fd>>,
    },
}

pub(crate) struct UnaryRequest {
    pub(crate) metadata: RequestMetadata,
    pub(crate) data: Bytes,
    pub(crate) method_name: String,
    pub(crate) protocol: ProtocolID,
    pub(crate) timeout: Option<Duration>,
    pub(crate) observe: Option<ResponseHandle>,
    pub(crate) receive_fds: Option<FdHandle>,
    pub(crate) reply: oneshot::Sender<Result<Bytes, ThriftError>>,
}

pub(crate) struct StreamRequest {
    pub(crate) metadata: RequestMetadata,
    pub(crate) data: Bytes,
    pub(crate) method_name: String,
    pub(crate) protocol: ProtocolID,
    pub(crate) first_response_timeout: Option<Duration>,
    pub(crate) chunk_buffer_size: i32,
    pub(crate) clock: ChunkClock,
    pub(crate) observe: Option<ResponseHandle>,
    pub(crate) receive_fds: Option<FdHandle>,
    pub(crate) open: oneshot::Sender<Result<StreamOpened, ThriftError>>,
}

pub(crate) struct StreamOpened {
    pub(crate) initial: Bytes,
    pub(crate) stream_id: u32,
    pub(crate) chunks: mpsc::UnboundedReceiver<Arrived>,
}

pub(crate) struct SinkRequest {
    pub(crate) metadata: RequestMetadata,
    pub(crate) data: Bytes,
    pub(crate) method_name: String,
    pub(crate) protocol: ProtocolID,
    pub(crate) first_response_timeout: Option<Duration>,
    /// Applied to each item as it goes out, the way C++ does it
    /// (`client/RocketSinkServerCallback.cpp:25-34`), and not to the empty
    /// completion payload.
    pub(crate) compression: Option<Negotiated>,
    pub(crate) observe: Option<ResponseHandle>,
    pub(crate) receive_fds: Option<FdHandle>,
    pub(crate) open: oneshot::Sender<Result<SinkOpened, ThriftError>>,
}

/// What the caller needs once the peer has answered a sink's opening frame.
pub(crate) struct SinkOpened {
    pub(crate) initial: Bytes,
    pub(crate) stream_id: u32,
    /// Every `REQUEST_N` the peer grants. A sink starts with **no** credit at all
    /// and may send nothing until the first of these lands.
    pub(crate) credits: mpsc::UnboundedReceiver<u32>,
    pub(crate) final_response: oneshot::Receiver<Result<SinkFinal, ThriftError>>,
}

/// The last thing a sink hears, classified the way a stream chunk is: the
/// payload carries no envelope, so `PayloadMetadata` is what tells a declared
/// exception from an ordinary result.
pub(crate) enum SinkFinal {
    /// Handed to the generated `SinkFinalReader`, which decodes a declared
    /// exception out of the same result struct as a success.
    Reply(Bytes),
    Exception(ApplicationException),
}

/// A bidirectional stream is a sink and a server stream sharing one stream id.
/// The opening frame is the same `REQUEST_CHANNEL` a sink sends; only
/// `RequestRpcMetadata.kind` tells the peer which it is
/// (`ThriftRocketServerHandler.cpp:664-676`).
pub(crate) struct BidiRequest {
    pub(crate) metadata: RequestMetadata,
    pub(crate) data: Bytes,
    pub(crate) method_name: String,
    pub(crate) protocol: ProtocolID,
    pub(crate) first_response_timeout: Option<Duration>,
    pub(crate) chunk_buffer_size: i32,
    pub(crate) compression: Option<Negotiated>,
    pub(crate) observe: Option<ResponseHandle>,
    pub(crate) receive_fds: Option<FdHandle>,
    pub(crate) open: oneshot::Sender<Result<BidiOpened, ThriftError>>,
}

pub(crate) struct BidiOpened {
    pub(crate) initial: Bytes,
    pub(crate) stream_id: u32,
    pub(crate) chunks: mpsc::UnboundedReceiver<Arrived>,
    pub(crate) credits: mpsc::UnboundedReceiver<u32>,
}

pub(crate) enum Command {
    Unary(UnaryRequest),
    Stream(StreamRequest),
    Sink(SinkRequest),
    Bidi(BidiRequest),
    MetadataPush(Bytes),
    // See `ClientBufferedStream.h:243-249` for how C++ replenishes credit
    RequestN {
        stream: u32,
        credits: u32,
    },
    Cancel(u32),
    /// One item on a sink's sending half. `declared_exception` marks the
    /// exception that ends it, which travels as a payload rather than as an
    /// ERROR frame.
    SinkNext {
        stream: u32,
        payload: Bytes,
        declared_exception: bool,
    },
    SinkComplete(u32),
    /// This side gave up on the sink. C++ sends an ERROR frame carrying the
    /// bare exception text; a CANCEL here would take the whole connection down.
    SinkError {
        stream: u32,
        encoded: Bytes,
    },
}

/// What the peer advertised in its `SetupResponse`, shared out of the driver
/// because the request that acts on it is built before it reaches one. C++ has
/// the same split: `RocketClientChannelBase.cpp:1114-1125` reads the flags off
/// the client and hands them to `makeRequestRpcMetadata`.
#[derive(Debug, Default)]
pub(crate) struct Advertised {
    zstd: AtomicBool,
    lz4: AtomicBool,
}

impl Advertised {
    fn store(&self, support: ServerSupport) {
        self.zstd.store(support.zstd, Ordering::Relaxed);
        self.lz4.store(support.lz4, Ordering::Relaxed);
    }

    pub(crate) fn load(&self) -> ServerSupport {
        ServerSupport {
            zstd: self.zstd.load(Ordering::Relaxed),
            lz4: self.lz4.load(Ordering::Relaxed),
        }
    }
}

/// A rocket connection driven by one task. Cloning shares that task.
#[derive(Clone)]
pub(crate) struct Connection {
    commands: mpsc::UnboundedSender<Command>,
    advertised: Arc<Advertised>,
    health: Health,
}

impl Connection {
    pub(crate) fn spawn(handle: &Spawner, config: Arc<ConnectionConfig>) -> Connection {
        let (commands, receiver) = mpsc::unbounded_channel();
        let advertised = Arc::new(Advertised::default());
        let health = Health::default();
        handle.spawn(drive(
            config,
            receiver,
            Arc::clone(&advertised),
            health.clone(),
        ));
        Connection {
            commands,
            advertised,
            health,
        }
    }

    pub(crate) fn send(&self, command: Command) -> Result<(), ThriftError> {
        self.commands
            .send(command)
            .map_err(|_| ThriftError::Transport(TransportError::Closed(CloseCause::TaskExited)))
    }

    pub(crate) fn server_support(&self) -> ServerSupport {
        self.advertised.load()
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
            Command::Sink(request) => {
                let _ = request.open.send(Err(error));
            }
            Command::MetadataPush(_)
            | Command::RequestN { .. }
            | Command::Cancel(_)
            | Command::SinkNext { .. }
            | Command::SinkComplete(_)
            | Command::SinkError { .. } => {}
            Command::Bidi(request) => {
                let _ = request.open.send(Err(error));
            }
        }
    }
}

async fn drive(
    config: Arc<ConnectionConfig>,
    mut commands: mpsc::UnboundedReceiver<Command>,
    advertised: Arc<Advertised>,
    health: Health,
) {
    let Some((stream, first)) = protocol::connect_on_first_request(
        &config.remote,
        config.connect_timeout,
        &mut commands,
        &health,
    )
    .await
    else {
        return;
    };

    let mut driver = Driver::new(stream, config, commands, advertised, health);
    driver.enqueue_setup();
    driver.on_command(first);
    driver.run().await;
}

/// Run a rocket connection on a socket that is already open and already
/// spoken on, which is how a header connection continues once the peer has
/// accepted `upgradeToRocket`. The SETUP frame still goes first: the peer hands
/// the socket to its rocket handler expecting a fresh rocket connection
/// (`Cpp2Connection.cpp:477-486`).
pub(crate) async fn drive_upgraded(
    config: Arc<ConnectionConfig>,
    stream: crate::io::Stream,
    commands: mpsc::UnboundedReceiver<Command>,
    advertised: Arc<Advertised>,
    health: Health,
) {
    let mut driver = Driver::new(stream, config, commands, advertised, health);
    driver.enqueue_setup();
    driver.run().await;
}

struct InFlight {
    method_name: String,
    protocol: ProtocolID,
    receive_fds: Option<FdHandle>,
    timeout: Option<Duration>,
    deadline: Option<Instant>,
    observe: Option<ResponseHandle>,
    partial: Option<Partial>,
    outcome: Outcome,
}

enum Outcome {
    Unary(oneshot::Sender<Result<Bytes, ThriftError>>),
    Stream(StreamState),
    Sink(SinkState),
    Bidi(BidiState),
}

impl Fail for InFlight {
    fn fail(self, error: ThriftError) {
        match self.outcome {
            Outcome::Unary(reply) => {
                let _ = reply.send(Err(error));
            }
            Outcome::Stream(mut state) => state.fail(error),
            Outcome::Sink(mut state) => state.fail(error),
            Outcome::Bidi(mut state) => state.fail(error),
        }
    }
}

/// Both halves of a bidirectional stream, which close independently. C++ frees
/// the stream only once the half that did *not* just end was already closed.
/// Every `needsFree = !state().isSinkOpen()` in `handleBiDiResponse` and every
/// `!alive` argument in `RocketBiDiServerCallback`.
struct BidiState {
    open: Option<oneshot::Sender<Result<BidiOpened, ThriftError>>>,
    /// Dropped, not merely flagged, when the receiving half ends
    chunks: Option<mpsc::UnboundedSender<Arrived>>,
    chunks_receiver: Option<mpsc::UnboundedReceiver<Arrived>>,
    credits: mpsc::UnboundedSender<u32>,
    credits_receiver: Option<mpsc::UnboundedReceiver<u32>>,
    sink_open: bool,
    compression: Option<Negotiated>,
}

impl BidiState {
    fn stream_open(&self) -> bool {
        self.chunks.is_some()
    }

    fn end_stream(&mut self) {
        self.chunks = None;
    }

    fn finished(&self) -> bool {
        !self.stream_open() && !self.sink_open
    }

    fn open_with(&mut self, stream_id: u32, initial: Bytes) {
        if let (Some(open), Some(chunks), Some(credits)) = (
            self.open.take(),
            self.chunks_receiver.take(),
            self.credits_receiver.take(),
        ) {
            let _ = open.send(Ok(BidiOpened {
                initial,
                stream_id,
                chunks,
                credits,
            }));
        }
    }

    fn fail(&mut self, error: ThriftError) {
        match self.open.take() {
            Some(open) => {
                let _ = open.send(Err(error));
            }
            None => {
                if let Some(chunks) = &self.chunks {
                    let _ = chunks.send(Err(error).into());
                }
            }
        }
        self.end_stream();
        self.sink_open = false;
    }

    fn end_with(&mut self, last: Result<StreamChunk, ThriftError>) {
        if let Some(chunks) = &self.chunks {
            let _ = chunks.send(last.into());
        }
        self.end_stream();
        self.sink_open = false;
    }
}

struct SinkState {
    open: Option<oneshot::Sender<Result<SinkOpened, ThriftError>>>,
    credits: mpsc::UnboundedSender<u32>,
    credits_receiver: Option<mpsc::UnboundedReceiver<u32>>,
    finish: Option<oneshot::Sender<Result<SinkFinal, ThriftError>>>,
    finish_receiver: Option<oneshot::Receiver<Result<SinkFinal, ThriftError>>>,
    compression: Option<Negotiated>,
}

impl SinkState {
    /// Opens the sink on an error frame that came before its first response,
    /// with `initial` carrying the exception. Nothing follows this so we handle
    /// this like an initial exception in `Driver::on_sink_payload`.
    fn open_with(&mut self, stream_id: u32, initial: Bytes) {
        if let (Some(open), Some(credits), Some(final_response)) = (
            self.open.take(),
            self.credits_receiver.take(),
            self.finish_receiver.take(),
        ) {
            let _ = open.send(Ok(SinkOpened {
                initial,
                stream_id,
                credits,
                final_response,
            }));
        }
        if let Some(finish) = self.finish.take() {
            let _ = finish.send(Ok(SinkFinal::Reply(Bytes::new())));
        }
    }

    /// An error frame on a sink past its first response. C++ treats any such
    /// frame that carries data as a compact `StreamRpcError`, whatever its code,
    /// and raises it from the sink as the `TApplicationException` it maps to
    /// (`client/RocketSinkServerCallback.cpp:81-93`, `decode_stream_exception`
    /// in `GeneratedCodeHelper.h`). That is how a server's chunk timeout
    /// arrives: `timeoutExpired()` raises CANCELED with a `StreamRpcError`,
    /// and `onFinalResponseError` re-sends it as `APPLICATION_ERROR`
    /// (`server/RocketSinkClientCallback.cpp:121-128,205-220`). So it goes to
    /// the caller as a typed exception, the way an exception in a final
    /// response payload does.
    fn fail_final(&mut self, code: ErrorCode, data: Bytes) {
        let Some(finish) = self.finish.take() else {
            return;
        };
        let parsed = if data.is_empty() {
            Err("the error frame carries no StreamRpcError".to_owned())
        } else {
            metadata::decode::<StreamRpcError>(data, false).map_err(|error| error.to_string())
        };
        let _ = finish.send(match parsed {
            Ok(error) => Ok(SinkFinal::Exception(metadata::classify_stream_error(
                &error,
            ))),
            Err(message) => Err(ThriftError::Server {
                code,
                message: format!("Error parsing sink error frame: {message}"),
            }),
        });
    }

    fn fail(&mut self, error: ThriftError) {
        match self.open.take() {
            Some(open) => {
                let _ = open.send(Err(error));
            }
            None => {
                if let Some(finish) = self.finish.take() {
                    let _ = finish.send(Err(error));
                }
            }
        }
    }
}

struct StreamState {
    open: Option<oneshot::Sender<Result<StreamOpened, ThriftError>>>,
    chunks: mpsc::UnboundedSender<Arrived>,
    receiver: Option<mpsc::UnboundedReceiver<Arrived>>,
    clock: ChunkClock,
}

impl StreamState {
    fn open_with(&mut self, stream_id: u32, initial: Bytes) {
        if let (Some(open), Some(chunks)) = (self.open.take(), self.receiver.take()) {
            let _ = open.send(Ok(StreamOpened {
                initial,
                stream_id,
                chunks,
            }));
        }
    }

    fn fail(&mut self, error: ThriftError) {
        match self.open.take() {
            Some(open) => {
                let _ = open.send(Err(error));
            }
            None => {
                let _ = self.chunks.send(Err(error).into());
            }
        }
    }
}

struct Partial {
    metadata: BytesMut,
    data: BytesMut,
    envelope_len: usize,
}

impl Partial {
    fn new(envelope_len: usize) -> Self {
        Partial {
            metadata: BytesMut::new(),
            data: BytesMut::zeroed(envelope_len),
            envelope_len,
        }
    }
}

struct Driver<S> {
    stream: S,
    config: Arc<ConnectionConfig>,
    advertised: Arc<Advertised>,
    commands: Option<mpsc::UnboundedReceiver<Command>>,
    read_buf: BytesMut,
    write: Writer,
    in_flight: HashMap<u32, InFlight>,
    deadlines: Deadlines,
    next_stream_id: u32,
    wrapped_stream_ids: bool,
    health: Health,
}

impl<S: AsyncRead + AsyncWrite + SendFds + Unpin> Driver<S> {
    fn new(
        stream: S,
        config: Arc<ConnectionConfig>,
        commands: mpsc::UnboundedReceiver<Command>,
        advertised: Arc<Advertised>,
        health: Health,
    ) -> Self {
        Driver {
            stream,
            config,
            advertised,
            commands: Some(commands),
            health,
            read_buf: BytesMut::with_capacity(READ_CHUNK),
            write: Writer::default(),
            in_flight: HashMap::new(),
            deadlines: Deadlines::default(),
            next_stream_id: 1,
            wrapped_stream_ids: false,
        }
    }

    fn enqueue_setup(&mut self) {
        frame::encode_setup(
            self.write.queue(),
            self.config.setup_payload.clone(),
            self.config.metadata_mime,
        );
    }

    fn make_stream_id(&mut self) -> u32 {
        loop {
            let id = self.next_stream_id;
            self.next_stream_id += 2;
            if id == frame::MAX_CLIENT_STREAM_ID {
                self.next_stream_id = 1;
                self.wrapped_stream_ids = true;
            }
            if !self.wrapped_stream_ids || !self.in_flight.contains_key(&id) {
                return id;
            }
        }
    }

    fn on_command(&mut self, command: Command) {
        match command {
            Command::Unary(request) => {
                let stream = self.make_stream_id();
                let queued = self.enqueue_request(
                    stream,
                    request.metadata,
                    request.data,
                    move |out, payload| {
                        frame::encode_request_response(out, StreamId(stream), payload);
                    },
                );
                if let Err(error) = queued {
                    let _ = request.reply.send(Err(error));
                    return;
                }
                let deadline = self.deadlines.arm(stream, request.timeout);
                self.in_flight.insert(
                    stream,
                    InFlight {
                        method_name: request.method_name,
                        protocol: request.protocol,
                        receive_fds: request.receive_fds,
                        timeout: request.timeout,
                        deadline,
                        observe: request.observe,
                        partial: None,
                        outcome: Outcome::Unary(request.reply),
                    },
                );
            }
            Command::Stream(request) => {
                let stream = self.make_stream_id();
                // "One extra credit for initial response"
                // (`RocketClient.cpp:1196-1199`), saturating rather than
                // wrapping at the top of the range.
                let initial_request_n = request.chunk_buffer_size.saturating_add(1).max(1) as u32;
                let queued = self.enqueue_request(
                    stream,
                    request.metadata,
                    request.data,
                    move |out, payload| {
                        frame::encode_request_stream(
                            out,
                            StreamId(stream),
                            initial_request_n,
                            payload,
                        );
                    },
                );
                if let Err(error) = queued {
                    let _ = request.open.send(Err(error));
                    return;
                }
                let deadline = self.deadlines.arm(stream, request.first_response_timeout);
                let (chunks, receiver) = mpsc::unbounded_channel();
                self.in_flight.insert(
                    stream,
                    InFlight {
                        method_name: request.method_name,
                        protocol: request.protocol,
                        receive_fds: request.receive_fds,
                        timeout: request.first_response_timeout,
                        deadline,
                        observe: request.observe,
                        partial: None,
                        outcome: Outcome::Stream(StreamState {
                            open: Some(request.open),
                            chunks,
                            receiver: Some(receiver),
                            clock: request.clock,
                        }),
                    },
                );
            }
            Command::Sink(request) => {
                let stream = self.make_stream_id();
                let queued = self.enqueue_request(
                    stream,
                    request.metadata,
                    request.data,
                    move |out, payload| {
                        frame::encode_request_channel(
                            out,
                            StreamId(stream),
                            SINK_INITIAL_REQUEST_N,
                            payload,
                        );
                    },
                );
                if let Err(error) = queued {
                    let _ = request.open.send(Err(error));
                    return;
                }
                let deadline = self.deadlines.arm(stream, request.first_response_timeout);
                let (credits, credits_receiver) = mpsc::unbounded_channel();
                let (finish, finish_receiver) = oneshot::channel();
                self.in_flight.insert(
                    stream,
                    InFlight {
                        method_name: request.method_name,
                        protocol: request.protocol,
                        receive_fds: request.receive_fds,
                        timeout: request.first_response_timeout,
                        deadline,
                        observe: request.observe,
                        partial: None,
                        outcome: Outcome::Sink(SinkState {
                            open: Some(request.open),
                            credits,
                            credits_receiver: Some(credits_receiver),
                            finish: Some(finish),
                            finish_receiver: Some(finish_receiver),
                            compression: request.compression,
                        }),
                    },
                );
            }
            Command::Bidi(request) => {
                let stream = self.make_stream_id();
                // The receiving half's credit, plus the extra one that pays
                // for the initial response, the same arithmetic a server
                // stream uses. A sink's fixed 2 is the degenerate case of it.
                let initial_request_n = request.chunk_buffer_size.saturating_add(1).max(1) as u32;
                let queued = self.enqueue_request(
                    stream,
                    request.metadata,
                    request.data,
                    move |out, payload| {
                        frame::encode_request_channel(
                            out,
                            StreamId(stream),
                            initial_request_n,
                            payload,
                        );
                    },
                );
                if let Err(error) = queued {
                    let _ = request.open.send(Err(error));
                    return;
                }
                let deadline = self.deadlines.arm(stream, request.first_response_timeout);
                let (chunks, chunks_receiver) = mpsc::unbounded_channel();
                let (credits, credits_receiver) = mpsc::unbounded_channel();
                self.in_flight.insert(
                    stream,
                    InFlight {
                        method_name: request.method_name,
                        protocol: request.protocol,
                        receive_fds: request.receive_fds,
                        timeout: request.first_response_timeout,
                        deadline,
                        observe: request.observe,
                        partial: None,
                        outcome: Outcome::Bidi(BidiState {
                            open: Some(request.open),
                            chunks: Some(chunks),
                            chunks_receiver: Some(chunks_receiver),
                            credits,
                            credits_receiver: Some(credits_receiver),
                            sink_open: true,
                            compression: request.compression,
                        }),
                    },
                );
            }
            Command::MetadataPush(metadata) => {
                frame::encode_metadata_push(self.write.queue(), metadata);
            }
            Command::RequestN { stream, credits } => self.on_request_n(stream, credits),
            Command::Cancel(stream) => self.on_cancel(stream),
            Command::SinkNext {
                stream,
                payload,
                declared_exception,
            } => self.on_sink_next(stream, payload, declared_exception),
            Command::SinkComplete(stream) => self.on_sink_complete(stream),
            Command::SinkError { stream, encoded } => {
                if self.on_sink_closed(stream) {
                    frame::encode_error(
                        self.write.queue(),
                        StreamId(stream),
                        ErrorCode::APPLICATION_ERROR,
                        encoded,
                    );
                }
            }
        }
    }

    fn enqueue_request(
        &mut self,
        stream: u32,
        metadata: RequestMetadata,
        data: Bytes,
        encode: impl FnOnce(&mut FrameQueue, Payload) + Send + 'static,
    ) -> Result<(), ThriftError> {
        match metadata {
            RequestMetadata::Encoded(metadata) => {
                encode(self.write.queue(), Payload::new(metadata, data));
            }
            // A transport that cannot carry descriptors gets no number at
            // all, and the request is refused here. C++ instead sends it with
            // the poison value (`FdSocket.cpp:117-132`) -- but only in a
            // release build, because the `LOG(DFATAL)` above that line aborts a
            // debug one, so shipping the poisoned request is a fallback rather
            // than the intent. Measured against a real server, what it
            // actually buys is a closed connection, taking every unrelated
            // request on it down too. One failed call says the same thing and
            // costs nobody else.
            RequestMetadata::WithFds { .. } if !self.stream.passes_fds() => {
                return Err(CodingError::FdsNeedUnixSocket.into());
            }
            RequestMetadata::WithFds { metadata, fds } => {
                self.enqueue_with_fds(stream, metadata, fds, move |out, metadata| {
                    encode(out, Payload::new(metadata, data));
                });
            }
        }
        Ok(())
    }

    fn enqueue_with_fds(
        &mut self,
        stream: u32,
        mut metadata: Box<RequestRpcMetadata>,
        fds: Arc<Vec<Fd>>,
        encode: impl FnOnce(&mut FrameQueue, Bytes) + Send + 'static,
    ) {
        let binary = self.config.metadata_binary;
        let count = i32::try_from(fds.len()).unwrap_or(i32::MAX);
        self.write.queue().push_with_fds(stream, fds, move |seq| {
            metadata.fdMetadata = Some(Box::new(FdMetadata {
                fdSeqNum: Some(seq),
                numFds: Some(count),
                ..Default::default()
            }));
            frame::contiguous(|out| encode(out, metadata::encode(&metadata, binary)))
        });
    }

    fn refuse(&mut self, stream: u32, error: io::Error) {
        let Some(request) = self.in_flight.remove(&stream) else {
            return;
        };
        let error = ThriftError::Transport(TransportError::FdsRefused(Arc::new(error)));
        request.fail(error);
    }

    fn on_cancel(&mut self, stream: u32) {
        let Some(request) = self.in_flight.get_mut(&stream) else {
            return;
        };
        match &mut request.outcome {
            // C++'s cancel of an ended half lands in a closed queue (`ClientStreamBridge.cpp:58-61`)
            Outcome::Bidi(state) if !state.stream_open() => return,
            Outcome::Bidi(state) => {
                state.end_stream();
                if state.finished() {
                    self.in_flight.remove(&stream);
                }
            }
            _ => {
                self.in_flight.remove(&stream);
            }
        }
        frame::encode_cancel(self.write.queue(), StreamId(stream));
    }

    fn on_sink_closed(&mut self, stream: u32) -> bool {
        let Some(request) = self.in_flight.get_mut(&stream) else {
            return false;
        };
        match &mut request.outcome {
            Outcome::Bidi(state) => {
                state.sink_open = false;
                if state.finished() {
                    self.in_flight.remove(&stream);
                }
            }
            // A sink has no other half, so an ending frees it outright A plain
            // completion is the exception. The final response is still owed
            // and `on_sink_complete` puts the entry back.
            _ => {
                self.in_flight.remove(&stream);
            }
        }
        true
    }

    /// The sending half finished cleanly. A sink keeps its entry, because the
    /// final response is still owed (that is C++'s
    /// `sendComplete(streamId, /*freeChannel=*/false)`. A bidi one keeps it
    /// only while the receiving half is still live.
    fn on_sink_complete(&mut self, stream: u32) {
        let Some(request) = self.in_flight.get_mut(&stream) else {
            return;
        };
        if let Outcome::Bidi(state) = &mut request.outcome {
            state.sink_open = false;
            if state.finished() {
                self.in_flight.remove(&stream);
            }
        }
        frame::encode_sink_complete(self.write.queue(), StreamId(stream));
    }

    fn on_sink_next(&mut self, stream: u32, payload: Bytes, declared_exception: bool) {
        let Some(request) = self.in_flight.get(&stream) else {
            return;
        };
        let compression = match &request.outcome {
            Outcome::Sink(state) => state.compression.as_ref(),
            Outcome::Bidi(state) => state.compression.as_ref(),
            _ => return,
        }
        .and_then(|negotiated| negotiated.for_len(payload.len()));
        let payload = match compression {
            Some(algorithm) => match compress::compress(algorithm, payload) {
                Ok(compressed) => compressed,
                Err(error) => {
                    if let Some(mut request) = self.in_flight.remove(&stream) {
                        match &mut request.outcome {
                            Outcome::Sink(state) => state.fail(error),
                            Outcome::Bidi(state) => state.fail(error),
                            _ => {}
                        }
                    }
                    return;
                }
            },
            None => payload,
        };
        let metadata = metadata::sink_item_metadata(compression, declared_exception);
        frame::encode_sink_payload(
            self.write.queue(),
            StreamId(stream),
            declared_exception,
            Payload::new(
                metadata::encode(&metadata, self.config.metadata_binary),
                payload,
            ),
        );
        if declared_exception {
            self.on_sink_closed(stream);
        }
    }

    fn on_request_n(&mut self, stream: u32, credits: u32) {
        let Some(request) = self.in_flight.get_mut(&stream) else {
            return;
        };
        let rearm = match &mut request.outcome {
            Outcome::Stream(state) => {
                // C++ starts the chunk timer again only when the server had no
                // credit left (`RocketStreamServerCallbackWithChunkTimeout.cpp:37-44`)
                let dry = !state.clock.has_credit();
                state.clock.granted(credits);
                dry.then(|| state.clock.armed())
            }
            Outcome::Bidi(_) => None,
            _ => return,
        };
        frame::encode_request_n(self.write.queue(), StreamId(stream), credits);
        if let Some(timeout) = rearm {
            let deadline = self.deadlines.arm(stream, timeout);
            if let Some(request) = self.in_flight.get_mut(&stream) {
                request.deadline = deadline;
            }
        }
    }

    async fn run(mut self) {
        std::future::poll_fn(|cx| self.poll_drive(cx)).await;
        self.health.spend();
    }

    fn poll_drive(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        loop {
            let mut progress = false;

            // Drain every queued request before touching the socket.
            while let Some(command) = protocol::poll_next(&mut self.commands, cx) {
                self.on_command(command);
                progress = true;
            }

            if self.poll_deadlines(cx) {
                progress = true;
            }

            match self.write.poll_write(&mut self.stream, cx) {
                Wrote::Bytes => progress = true,
                Wrote::Refused { tag, error } => {
                    self.refuse(tag, error);
                    progress = true;
                }
                Wrote::Nothing => {}
            }
            progress |= self.write.poll_flush(&mut self.stream, cx);

            match self.poll_read(cx) {
                Ok(read) => progress |= read,
                Err(error) => {
                    self.close(error);
                    return Poll::Ready(());
                }
            }

            if let Some(reason) = self.write.poll_failure(cx) {
                self.close(reason);
                return Poll::Ready(());
            }

            if self.commands.is_none() && self.in_flight.is_empty() && self.write.is_idle() {
                return Poll::Ready(());
            }
            if !progress {
                return Poll::Pending;
            }
        }
    }

    fn poll_deadlines(&mut self, cx: &mut Context<'_>) -> bool {
        let Some(stream) = self.deadlines.poll_expired(cx, |stream| {
            self.in_flight
                .get(&stream)
                .and_then(|request| request.deadline)
        }) else {
            return false;
        };
        if let Some(request) = self.in_flight.remove(&stream) {
            let waited = request.timeout.unwrap_or_default();
            match request.outcome {
                // C++ only cancels streams. A timed-out request-response is
                // untracked locally, `RequestContextQueue::abortSentRequest`
                Outcome::Unary(reply) => {
                    let _ =
                        reply.send(Err(ThriftError::Transport(TransportError::Timeout(waited))));
                }
                Outcome::Stream(mut state) => {
                    // A stream is canceled. See
                    // `RocketStreamServerCallbackWithChunkTimeout` raises the
                    // chunk timeout and then calls `onStreamCancel()`. Before
                    // the first response C++ raises a bare `TIMED_OUT`, as for
                    // every kind (`RocketClient::FirstResponseTimeout`), and
                    // cancels just the same (`RocketStreamServerCallback.cpp:41-44`).
                    let error = if state.open.is_some() {
                        TransportError::Timeout(waited)
                    } else {
                        state.clock.expired()
                    };
                    state.fail(ThriftError::Transport(error));
                    frame::encode_cancel(self.write.queue(), StreamId(stream));
                }
                // Only the first response is ever on a clock, and the peer is
                // told with an ERROR frame: a CANCEL on a sink stream is fatal
                // at the server (`client/RocketSinkServerCallback.cpp:71-75`
                // sends `CANCELED` for the same situation).
                Outcome::Sink(mut state) => {
                    state.fail(ThriftError::Transport(TransportError::Timeout(waited)));
                    frame::encode_error(
                        self.write.queue(),
                        StreamId(stream),
                        ErrorCode::CANCELED,
                        Bytes::new(),
                    );
                }
                Outcome::Bidi(mut state) => {
                    state.fail(ThriftError::Transport(TransportError::Timeout(waited)));
                    frame::encode_error(
                        self.write.queue(),
                        StreamId(stream),
                        ErrorCode::CANCELED,
                        Bytes::new(),
                    );
                }
            }
        }
        true
    }

    fn reserve_read_space(&mut self) {
        let wanted = nativeclient_wire::still_wanted(
            &self.read_buf,
            nativeclient_wire::rocket::peek,
            u64::MAX,
        )
        .unwrap_or(READ_CHUNK);
        if self.read_buf.capacity() - self.read_buf.len() < wanted {
            // Growing at all is worth a whole chunk, so a run of small frames
            // does not reallocate for each one.
            self.read_buf.reserve(wanted.max(READ_CHUNK));
        }
    }

    fn poll_read(&mut self, cx: &mut Context<'_>) -> Result<bool, CloseCause> {
        self.reserve_read_space();
        if !protocol::poll_fill(&mut self.stream, cx, &mut self.read_buf)? {
            return Ok(false);
        }

        while let nativeclient_wire::Framed::Body(body) = nativeclient_wire::next_frame(
            &mut self.read_buf,
            nativeclient_wire::rocket::peek,
            u64::MAX,
        ) {
            self.on_frame(body)?;
        }
        Ok(true)
    }

    fn on_frame(&mut self, body: BytesMut) -> Result<(), CloseCause> {
        let view = frame::parse(&body).map_err(|error| CloseCause::Frame(error.to_string()))?;
        match view.frame_type {
            FrameType::Payload => self.on_payload(body, view).map_err(CloseCause::Frame),
            FrameType::Error => self.on_error_frame(body, view),
            FrameType::KeepAlive => {
                if view.flags.has_follows() {
                    frame::encode_keepalive(self.write.queue(), false);
                }
                Ok(())
            }
            FrameType::MetadataPush => {
                self.on_metadata_push(body.freeze().slice(view.metadata_start..view.metadata_end))
            }
            // Credit for the sending half of a sink. A REQUEST_N on a plain
            // stream is a contract violation in C++
            // (`RocketClient.cpp:812-829`), but one that only logs, so an
            // unknown stream is dropped here rather than closing anything.
            FrameType::RequestN => {
                if let Some(request) = self.in_flight.get(&view.stream.0)
                    && let Some(n) = view.request_n
                {
                    match &request.outcome {
                        Outcome::Sink(state) => {
                            let _ = state.credits.send(n);
                        }
                        Outcome::Bidi(state) if state.sink_open => {
                            let _ = state.credits.send(n);
                        }
                        _ => {}
                    }
                }
                Ok(())
            }
            // CANCEL only reaches a client that opened a channel.
            _ => Ok(()),
        }
    }

    /// `RocketClient.cpp:230-291`. Compact whatever the SETUP negotiated: C++
    /// hardcodes `unpack(..., /*useBinary=*/false)` for this one frame.
    fn on_metadata_push(&mut self, metadata: Bytes) -> Result<(), CloseCause> {
        if metadata.is_empty() {
            return Ok(());
        }
        // A push it cannot read closes the connection rather than being
        // skipped, because the peer is evidently not the one it thinks.
        let Ok(push) = metadata::decode::<ServerPushMetadata>(metadata, false) else {
            return Err(CloseCause::Frame(
                "Failed to deserialize metadata push frame".to_owned(),
            ));
        };
        match push {
            ServerPushMetadata::setupResponse(response) => {
                self.advertised.store(ServerSupport {
                    zstd: response.zstdSupported.unwrap_or(false),
                    lz4: response.lz4Supported.unwrap_or(false),
                });
                Ok(())
            }
            // The server has stopped taking work. Only this one code is acted
            // on, and it is a load-shed rather than a polite drain, so C++
            // closes and hands every in-flight request an OVERLOAD rejection.
            ServerPushMetadata::drainCompletePush(drain)
                if drain.drainCompleteCode
                    == Some(DrainCompleteCode::EXCEEDED_INGRESS_MEM_LIMIT) =>
            {
                Err(ingress_limit_rejection())
            }
            // `streamHeadersPush` has no caller-visible home here, and an arm
            // this build has never heard of is ignored on purpose: that is what
            // makes the union extensible.
            _ => Ok(()),
        }
    }

    fn on_payload(&mut self, body: BytesMut, view: frame::FrameView) -> Result<(), String> {
        let stream = view.stream.0;
        if let Some(limit) = self.config.unary_response_limit
            && let Some(request) = self.in_flight.get(&stream)
            && matches!(request.outcome, Outcome::Unary(_))
        {
            let existing = request.partial.as_ref().map_or(0, |partial| {
                partial
                    .metadata
                    .len()
                    .saturating_add(partial.data.len() - partial.envelope_len)
            });
            let metadata = view.metadata_end - view.metadata_start;
            let existing_metadata = request
                .partial
                .as_ref()
                .map_or(0, |partial| partial.metadata.len());
            let incoming = metadata.saturating_add(body.len() - view.data_start);
            if existing_metadata
                .checked_add(metadata)
                .is_none_or(|total| total > 64 * 1024)
                || existing
                    .checked_add(incoming)
                    .is_none_or(|total| total > limit)
            {
                if let Some(request) = self.in_flight.remove(&stream)
                    && let Outcome::Unary(reply) = request.outcome
                {
                    let _ = reply.send(Err(ThriftError::Protocol(
                        "unary Rocket reply exceeds byte limit".into(),
                    )));
                }
            }
        }
        if view.flags.has_follows() {
            if let Some(request) = self.in_flight.get_mut(&stream) {
                let envelope_len = envelope::encoded_len(request.protocol, &request.method_name);
                let partial = request
                    .partial
                    .get_or_insert_with(|| Partial::new(envelope_len));
                partial
                    .metadata
                    .extend_from_slice(&body[view.metadata_start..view.metadata_end]);
                let fragment = &body[view.data_start..];
                // FOLLOWS says another fragment is coming, so the payload is
                // at least two of these. Asking for only this one leaves the
                // buffer exactly full, and the next fragment then reallocates
                // and copies everything assembled so far.
                partial.data.reserve(fragment.len() * 2);
                partial.data.extend_from_slice(fragment);
            }
            return Ok(());
        }

        let Some(mut request) = self.in_flight.remove(&stream) else {
            return Ok(());
        };
        let opening = match &request.outcome {
            Outcome::Unary(_) => false,
            Outcome::Stream(state) => state.open.is_some(),
            Outcome::Sink(state) => state.open.is_some(),
            Outcome::Bidi(state) => state.open.is_some(),
        };
        // A first response without NEXT is no first response at all. C++
        // fails the call and closes the connection (`RocketClient.cpp:525-532`),
        // which drops the frame `onInitialError` queued (`:1652-1653`).
        if opening && !view.flags.has_next() {
            let error = ThriftError::Transport(TransportError::StreamingContractViolation(
                MISSING_INITIAL_RESPONSE.to_owned(),
            ));
            match request.outcome {
                Outcome::Unary(_) => {}
                Outcome::Stream(mut state) => state.fail(error),
                Outcome::Sink(mut state) => state.fail(error),
                Outcome::Bidi(mut state) => state.fail(error),
            }
            return Err(format!(
                "Streaming contract violation: {MISSING_INITIAL_RESPONSE}. Closing the connection."
            ));
        }
        let binary = self.config.metadata_binary;
        let is_chunk = matches!(
            &request.outcome,
            Outcome::Stream(state) if state.open.is_none()
        );
        let (assembled, metadata_bytes) = if let Some(mut partial) = request.partial.take() {
            partial
                .metadata
                .extend_from_slice(&body[view.metadata_start..view.metadata_end]);
            let fragment = &body[view.data_start..];
            partial.data.reserve(fragment.len());
            partial.data.extend_from_slice(fragment);
            let offset = partial.envelope_len;
            let metadata = partial.metadata.freeze();
            (
                Assembled {
                    buffer: partial.data,
                    offset,
                },
                metadata,
            )
        } else {
            let metadata = Bytes::copy_from_slice(&body[view.metadata_start..view.metadata_end]);
            (
                Assembled {
                    buffer: body,
                    offset: view.data_start,
                },
                metadata,
            )
        };

        match request.outcome {
            Outcome::Unary(_) => {
                let outcome = decode_response(metadata_bytes, binary).and_then(|response| {
                    if self.config.unary_response_limit.is_some()
                        && response
                            .compression
                            .is_some_and(|algorithm| algorithm != CompressionAlgorithm::NONE)
                    {
                        return Err(ThriftError::Protocol(
                            "compressed unary reply is not allowed on a limited Rocket channel"
                                .into(),
                        ));
                    }
                    self.claim_reply_fds(&request, &response)?;
                    Ok(build_reply(&request, &response, assembled).into_bytes())
                });
                if let Outcome::Unary(reply) = request.outcome {
                    let _ = reply.send(outcome);
                }
            }
            Outcome::Stream(_) => self.on_stream_payload(
                stream,
                request,
                view.flags,
                is_chunk,
                metadata_bytes,
                assembled,
            ),
            Outcome::Sink(_) => {
                self.on_sink_payload(stream, request, view.flags, metadata_bytes, assembled);
            }
            Outcome::Bidi(_) => {
                self.on_bidi_payload(stream, request, view.flags, metadata_bytes, assembled);
            }
        }
        Ok(())
    }

    /// `RocketClient::handleBiDiResponse` (`RocketClient.cpp:719-782`). The
    /// receiving half behaves exactly as a server stream's; what differs is
    /// that its ending does not necessarily end the request, because the
    /// sending half may still be open.
    fn on_bidi_payload(
        &mut self,
        stream: u32,
        mut request: InFlight,
        flags: frame::Flags,
        metadata_bytes: Bytes,
        assembled: Assembled,
    ) {
        let binary = self.config.metadata_binary;
        let protocol = request.protocol;
        let opening = match &mut request.outcome {
            Outcome::Bidi(state) => state.open.take().map(|open| {
                let taken = "the receivers leave with the initial response, once";
                (
                    open,
                    state.chunks_receiver.take().expect(taken),
                    state.credits_receiver.take().expect(taken),
                )
            }),
            _ => return,
        };
        if let Some((open, chunks, credits)) = opening {
            let initial = decode_response(metadata_bytes, binary).and_then(|response| {
                self.claim_reply_fds(&request, &response)?;
                Ok(build_reply(&request, &response, assembled))
            });
            let rejected = matches!(initial, Ok(Initial::Rejected(_)));
            let unpacked = matches!(initial, Ok(Initial::Accepted(_) | Initial::Rejected(_)));
            let opened = initial.map(|initial| BidiOpened {
                initial: initial.into_bytes(),
                stream_id: stream,
                chunks,
                credits,
            });
            let delivered = open.send(opened).is_ok();
            if !unpacked {
                // C++ answers a first response it can't unpack as it answers
                // an error frame in its place (`RocketClient.cpp:538-542`).
                frame::encode_error(
                    self.write.queue(),
                    StreamId(stream),
                    ErrorCode::CANCELED,
                    Bytes::new(),
                );
                return;
            }
            // One it rejects ends the stream half, then fails the sending one
            // (`RocketClientChannelBase.cpp:710-716`).
            if rejected {
                frame::encode_cancel(self.write.queue(), StreamId(stream));
                frame::encode_error(
                    self.write.queue(),
                    StreamId(stream),
                    ErrorCode::APPLICATION_ERROR,
                    Bytes::from_static(PROCESS_FIRST_RESPONSE_ERROR),
                );
                return;
            }
            // The caller gave up. C++ drops the response and its bridges end
            // both halves, the stream first (`FutureRequest.h:462`,
            // `RequestCallback.h:40-43`).
            if !delivered {
                if !flags.has_complete() {
                    frame::encode_cancel(self.write.queue(), StreamId(stream));
                }
                frame::encode_error(
                    self.write.queue(),
                    StreamId(stream),
                    ErrorCode::APPLICATION_ERROR,
                    Bytes::from_static(NEVER_CALLED_SINK),
                );
                return;
            }
            if let Outcome::Bidi(state) = &mut request.outcome {
                if flags.has_complete() {
                    // The receiving half was empty. The sending half is untouched
                    // by that, so the request lives on unless it too is done.
                    state.end_stream();
                    if state.finished() {
                        return;
                    }
                }
            }
            request.deadline = None;
            self.in_flight.insert(stream, request);
            return;
        }

        let Outcome::Bidi(state) = &mut request.outcome else {
            return;
        };
        if flags.has_next() {
            let chunk = decode_chunk_metadata(metadata_bytes, binary).map(|response| {
                chunk_of(
                    &response,
                    assembled.buffer.freeze().slice(assembled.offset..),
                    protocol,
                )
            });
            // Any exception ends the receiving half, as it does on a plain
            // stream, and a payload with COMPLETE is its last.
            let ends = !matches!(chunk, Ok(StreamChunk::Reply(_))) || flags.has_complete();
            if let Some(chunks) = &state.chunks {
                let _ = chunks.send(chunk.into());
            }
            if ends {
                state.end_stream();
            }
        } else if flags.has_complete() {
            state.end_stream();
        } else {
            state.fail(ThriftError::Transport(
                TransportError::StreamingContractViolation(
                    "Received stream payload frame with both next and complete flags not set"
                        .to_owned(),
                ),
            ));
        }
        if !state.finished() {
            self.in_flight.insert(stream, request);
        }
    }

    fn claim_reply_fds(
        &mut self,
        request: &InFlight,
        response: &ResponseRpcMetadata,
    ) -> Result<(), ThriftError> {
        let fds = self.claim_fds(response.fdMetadata.as_deref())?;
        if !fds.is_empty()
            && let Some(handle) = &request.receive_fds
        {
            handle.record(fds);
        }
        Ok(())
    }

    fn claim_fds(&mut self, fd_metadata: Option<&FdMetadata>) -> Result<Vec<Fd>, ThriftError> {
        let Some(fd_metadata) = fd_metadata else {
            return Ok(Vec::new());
        };
        let count = usize::try_from(fd_metadata.numFds.unwrap_or(0)).unwrap_or(0);
        if count == 0 {
            return Ok(Vec::new());
        }
        let seq = fd_metadata
            .fdSeqNum
            .unwrap_or(crate::transport::fds::NO_SEQ_NUM);
        self.stream
            .take_received_fds(count, seq)
            .map_err(ThriftError::Protocol)
    }

    /// `RocketClient::handleSinkResponse` (`RocketClient.cpp:666-717`). A sink
    /// hears exactly two payloads: the initial response, and the final one.
    ///
    /// The order of the checks below is copied from C++. An exception is looked
    /// for *before* the COMPLETE flag, so a final response carrying
    /// `exceptionMetadata` with NEXT alone is an error rather than the contract
    /// violation the flag check would otherwise call it.
    fn on_sink_payload(
        &mut self,
        stream: u32,
        mut request: InFlight,
        flags: frame::Flags,
        metadata_bytes: Bytes,
        assembled: Assembled,
    ) {
        let binary = self.config.metadata_binary;
        // Emptied before anything reads the request as a whole, so the borrow
        // of the state is over by the time `build_reply` needs one.
        let opening = match &mut request.outcome {
            Outcome::Sink(state) => state.open.take().map(|open| {
                let taken = "the receivers leave with the initial response, once";
                (
                    open,
                    state.credits_receiver.take().expect(taken),
                    state.finish_receiver.take().expect(taken),
                )
            }),
            _ => return,
        };
        if let Some((open, credits, final_response)) = opening {
            let initial = decode_response(metadata_bytes, binary).and_then(|response| {
                self.claim_reply_fds(&request, &response)?;
                Ok(build_reply(&request, &response, assembled))
            });
            let rejected = matches!(initial, Ok(Initial::Rejected(_)));
            let unpacked = matches!(initial, Ok(Initial::Accepted(_) | Initial::Rejected(_)));
            let opened = initial.map(|initial| SinkOpened {
                initial: initial.into_bytes(),
                stream_id: stream,
                credits,
                final_response,
            });
            let delivered = open.send(opened).is_ok();
            // C++ fails the sink of a first response it rejects
            // (`RocketClientChannelBase.cpp:610-616`).
            if rejected {
                frame::encode_error(
                    self.write.queue(),
                    StreamId(stream),
                    ErrorCode::APPLICATION_ERROR,
                    Bytes::from_static(PROCESS_FIRST_RESPONSE_ERROR),
                );
                return;
            }
            // COMPLETE on the initial response means the peer is finished
            // before the sink ever sent anything -- an initial exception does
            // this -- and C++ answers it with an empty final response rather
            // than leaving the caller waiting
            // (`RocketClient.cpp:562-565`).
            if unpacked && flags.has_complete() {
                if let Outcome::Sink(state) = &mut request.outcome
                    && let Some(finish) = state.finish.take()
                {
                    let _ = finish.send(Ok(SinkFinal::Reply(Bytes::new())));
                }
                return;
            }
            if unpacked {
                // The caller gave up. C++ drops the response and its bridge
                // aborts the sink (`FutureRequest.h:462`,
                // `ClientSinkBridge.cpp:31-38`).
                if !delivered {
                    frame::encode_error(
                        self.write.queue(),
                        StreamId(stream),
                        ErrorCode::APPLICATION_ERROR,
                        Bytes::from_static(NEVER_CALLED_SINK),
                    );
                    return;
                }
                // No deadline from here on. C++ arms none either: a sink's
                // final response waits on the caller's own generator, which
                // has no bound the client could pick.
                request.deadline = None;
                self.in_flight.insert(stream, request);
            } else {
                // C++ answers a first response it can't unpack as it answers
                // an error frame in its place (`RocketClient.cpp:538-542`).
                frame::encode_error(
                    self.write.queue(),
                    StreamId(stream),
                    ErrorCode::CANCELED,
                    Bytes::new(),
                );
            }
            return;
        }

        let Outcome::Sink(state) = &mut request.outcome else {
            return;
        };
        let Some(finish) = state.finish.take() else {
            return;
        };
        let outcome = if flags.has_next() {
            decode_chunk_metadata(metadata_bytes, binary).and_then(|response| {
                let compression = response
                    .compression
                    .filter(|algorithm| *algorithm != CompressionAlgorithm::NONE);
                // C++ checks it while unpacking, as it does a chunk's (`RocketClient.cpp:700-704`)
                if let (None, Some(sent)) = (compression, &response.checksum)
                    && let Some(exception) =
                        checksum::verify(sent, &assembled.buffer[assembled.offset..])
                {
                    return Ok(SinkFinal::Exception(exception));
                }
                match metadata::classify_stream(&response) {
                    metadata::StreamClassified::DeclaredException => {
                        Ok(sink_body(&response, assembled)
                            .map_or_else(SinkFinal::Exception, SinkFinal::Reply))
                    }
                    metadata::StreamClassified::ApplicationException => {
                        Ok(SinkFinal::Exception(ApplicationException::new(
                            ApplicationExceptionErrorCode::Unknown,
                            metadata::stream_exception_message(&response),
                        )))
                    }
                    metadata::StreamClassified::Reply if flags.has_complete() => {
                        Ok(sink_body(&response, assembled)
                            .map_or_else(SinkFinal::Exception, SinkFinal::Reply))
                    }
                    metadata::StreamClassified::Reply => Err(ThriftError::Transport(
                        TransportError::StreamingContractViolation(
                            sink_contract_violation(flags).to_owned(),
                        ),
                    )),
                }
            })
        } else {
            Err(ThriftError::Transport(
                TransportError::StreamingContractViolation(
                    sink_contract_violation(flags).to_owned(),
                ),
            ))
        };
        let _ = finish.send(outcome);
    }

    fn on_stream_payload(
        &mut self,
        stream: u32,
        mut request: InFlight,
        flags: frame::Flags,
        is_chunk: bool,
        metadata_bytes: Bytes,
        assembled: Assembled,
    ) {
        let binary = self.config.metadata_binary;
        let protocol = request.protocol;
        let keep_open = if let Outcome::Stream(state) = &mut request.outcome {
            if let Some(open) = state.open.take() {
                let receiver = state
                    .receiver
                    .take()
                    .expect("the receiver leaves with the initial response, once");
                let initial = decode_response(metadata_bytes, binary).and_then(|response| {
                    self.claim_reply_fds(&request, &response)?;
                    Ok(build_reply(&request, &response, assembled))
                });
                let rejected = matches!(initial, Ok(Initial::Rejected(_)));
                let unpacked = matches!(initial, Ok(Initial::Accepted(_) | Initial::Rejected(_)));
                let opened = initial.map(|initial| StreamOpened {
                    initial: initial.into_bytes(),
                    stream_id: stream,
                    chunks: receiver,
                });
                let delivered = open.send(opened).is_ok();
                // C++ answers a first response it can't unpack as it answers
                // an error frame in its place (`RocketClient.cpp:538-542`),
                // and cancels one it rejects (`RocketClientChannelBase.cpp:526-529`).
                if !unpacked || rejected {
                    frame::encode_cancel(self.write.queue(), StreamId(stream));
                    return;
                }
                let stays_open = unpacked && !flags.has_complete();
                // The caller gave up. C++ drops the response and its bridge
                // cancels the stream (`FutureRequest.h:462`,
                // `ClientStreamBridge.cpp:36-39`).
                if stays_open && !delivered {
                    frame::encode_cancel(self.write.queue(), StreamId(stream));
                    return;
                }
                stays_open
            } else {
                debug_assert!(is_chunk);
                if flags.has_next() {
                    state.clock.item();
                    let (chunk, fds) =
                        match decode_chunk_metadata(metadata_bytes, binary).and_then(|response| {
                            let fds = self.claim_fds(response.fdMetadata.as_deref())?;
                            let data = assembled.buffer.freeze().slice(assembled.offset..);
                            Ok((chunk_of(&response, data, protocol), fds))
                        }) {
                            Ok((chunk, fds)) => (Ok(chunk), fds),
                            Err(error) => (Err(error), Vec::new()),
                        };
                    let ends = !matches!(chunk, Ok(StreamChunk::Reply(_)));
                    let _ = state.chunks.send(Arrived { chunk, fds });
                    !ends && !flags.has_complete()
                } else {
                    // COMPLETE on its own ends the stream with no final
                    // chunk; neither flag is the contract violation C++
                    // logs and frees the stream on
                    // (`RocketClient.cpp:659-663`).
                    false
                }
            }
        } else {
            false
        };

        if !keep_open {
            return;
        }
        let deadline = match &request.outcome {
            Outcome::Stream(state) => state.clock.armed(),
            Outcome::Unary(_) | Outcome::Sink(_) | Outcome::Bidi(_) => None,
        };
        request.deadline = self.deadlines.arm(stream, deadline);
        self.in_flight.insert(stream, request);
    }

    fn on_error_frame(&mut self, body: BytesMut, view: frame::FrameView) -> Result<(), CloseCause> {
        let code = view.error_code.unwrap_or(ErrorCode(0));
        let data = body.freeze().slice(view.data_start..);
        if let Some(limit) = self.config.unary_response_limit
            && data.len() > limit.min(64 * 1024)
        {
            if view.stream.0 == 0 {
                return Err(CloseCause::Frame(
                    "connection Rocket error exceeds byte limit".into(),
                ));
            }
            if self
                .in_flight
                .get(&view.stream.0)
                .is_some_and(|request| matches!(request.outcome, Outcome::Unary(_)))
            {
                if let Some(request) = self.in_flight.remove(&view.stream.0)
                    && let Outcome::Unary(reply) = request.outcome
                {
                    let _ = reply.send(Err(ThriftError::Protocol(
                        "unary Rocket error exceeds byte limit".into(),
                    )));
                }
                return Ok(());
            }
        }
        if view.stream.0 == 0 {
            return Err(CloseCause::ErrorFrame {
                message: describe_rpc_error(&data),
                frame: ErrorFrame { code, data },
            });
        }
        let Some(request) = self.in_flight.remove(&view.stream.0) else {
            return Ok(());
        };
        let opening = match &request.outcome {
            Outcome::Unary(_) => true,
            Outcome::Stream(state) => state.open.is_some(),
            Outcome::Sink(state) => state.open.is_some(),
            Outcome::Bidi(state) => state.open.is_some(),
        };
        if opening && let Some(observe) = &request.observe {
            observe.record_error_frame(ErrorFrame {
                code,
                data: data.clone(),
            });
        }
        let answered = matches!(
            code,
            ErrorCode::CANCELED | ErrorCode::INVALID | ErrorCode::REJECTED
        );
        let exception = if answered {
            // Compact whatever the SETUP negotiated. C++ decodes the error
            // payload with `unpack(..., /*useBinary=*/false)`.
            match metadata::decode::<ResponseRpcError>(data.clone(), false) {
                Ok(error) => metadata::classify_error(&error),
                Err(error) => ApplicationException::new(
                    ApplicationExceptionErrorCode::Unknown,
                    format!("Error parsing error frame: {error}"),
                ),
            }
        } else {
            // This is a frame the server should not have sent. C++ still
            // returns a `TApplicationException` here rather than dropping the
            // connection. See `decodeResponseError`
            // (`async/RocketClientChannelBase.cpp`), and
            // `decodeErrorAsResponse`
            // (`fast_thrift/thrift/client/util/ErrorDecoding.h`).
            //
            // We do this because some servers answer a missing method with
            // `APPLICATION_ERROR`.
            ApplicationException::new(
                ApplicationExceptionErrorCode::Unknown,
                format!("Unexpected error frame type: {}", code.0),
            )
        };
        let protocol = request.protocol;
        let method_name = request.method_name.clone();
        let stream = view.stream.0;
        let exception_reply = |exception: ApplicationException| {
            envelope::exception_message(protocol, &method_name, &exception)
        };
        match request.outcome {
            Outcome::Unary(reply) => {
                let _ = reply.send(Ok(exception_reply(exception)));
            }
            // Before its first response, a stream's or a sink's error frame
            // carries the same `ResponseRpcError` a request-response's does, and
            // C++ makes the same T_EXCEPTION first response of it
            // (`decodeResponseError` runs for stream and sink first responses
            // too). So the call opens with that exception for its initial
            // response, which the generated code raises before it reads a chunk
            // or polls the sink, and the caller gets the typed exception a
            // request-response caller would.
            Outcome::Stream(mut state) if state.open.is_some() => {
                state.open_with(stream, exception_reply(exception));
                // C++ answers the frame with a CANCEL
                // (`client/RocketStreamServerCallback.cpp:41-44`).
                frame::encode_cancel(self.write.queue(), StreamId(stream));
            }
            // After it, the frame carries a `StreamRpcError` instead: a
            // different struct with different field ids, so reading one as the
            // other yields an empty one rather than failing. C++ reads one out
            // of any error frame that carries data, whatever its code
            // (`client/RocketStreamServerCallback.cpp:60-73`), which matters
            // because a server sends a credit timeout as APPLICATION_ERROR
            // (`server/RocketStreamClientCallback.cpp:238-251`).
            Outcome::Stream(state) => {
                let _ = state.chunks.send(
                    stream_error(code, data)
                        .map(|exception| StreamChunk::application(protocol, &exception))
                        .into(),
                );
            }
            Outcome::Sink(mut state) if state.open.is_some() => {
                state.open_with(stream, exception_reply(exception));
                // A CANCEL is fatal on a sink, so C++ answers with CANCELED
                // (`client/RocketSinkServerCallback.cpp:71-75`).
                frame::encode_error(
                    self.write.queue(),
                    StreamId(stream),
                    ErrorCode::CANCELED,
                    Bytes::new(),
                );
            }
            // After it, an error frame is the sink's final response. See
            // [`SinkState::fail_final`].
            Outcome::Sink(mut state) => state.fail_final(code, data),
            Outcome::Bidi(mut state) if state.open.is_some() => {
                state.open_with(stream, exception_reply(exception));
                // C++ answers a bidi stream the same way
                // (`client/RocketBiDiServerCallback.cpp:77-82`).
                frame::encode_error(
                    self.write.queue(),
                    StreamId(stream),
                    ErrorCode::CANCELED,
                    Bytes::new(),
                );
            }
            Outcome::Bidi(mut state) => state.end_with(
                stream_error(code, data)
                    .map(|exception| StreamChunk::application(protocol, &exception)),
            ),
        }
        Ok(())
    }

    fn close(&mut self, cause: CloseCause) {
        protocol::close(&self.health, &mut self.in_flight, &mut self.commands, cause);
    }
}

struct Assembled {
    buffer: BytesMut,
    offset: usize,
}

fn decode_response(
    metadata_bytes: Bytes,
    binary: bool,
) -> Result<ResponseRpcMetadata, ThriftError> {
    if metadata_bytes.is_empty() {
        return Ok(ResponseRpcMetadata::default());
    }
    metadata::decode(metadata_bytes, binary)
}

fn decode_chunk_metadata(
    metadata_bytes: Bytes,
    binary: bool,
) -> Result<StreamPayloadMetadata, ThriftError> {
    if metadata_bytes.is_empty() {
        return Ok(StreamPayloadMetadata::default());
    }
    metadata::decode(metadata_bytes, binary)
}

/// A first response as the caller gets it. C++ fails the call over the last
/// two instead of opening it, which ends a stream, sink or bidi call on the
/// wire.
enum Initial {
    Accepted(Bytes),
    /// `processFirstResponse` fails the call with it
    Rejected(Bytes),
    /// unpacking fails the call with it, as with a first response that doesn't
    /// decode (`ChecksumPayloadSerializerStrategy.h:300-327`)
    Corrupt(Bytes),
}

impl Initial {
    fn into_bytes(self) -> Bytes {
        match self {
            Initial::Accepted(bytes) | Initial::Rejected(bytes) | Initial::Corrupt(bytes) => bytes,
        }
    }
}

fn build_reply(request: &InFlight, response: &ResponseRpcMetadata, payload: Assembled) -> Initial {
    if let Some(observe) = &request.observe {
        observe.record(response);
    }

    let compression = response
        .compression
        .filter(|algorithm| *algorithm != CompressionAlgorithm::NONE);

    // See `ChecksumPayloadSerializerStrategy.h:286-292`
    if let (None, Some(sent)) = (compression, &response.checksum) {
        if let Some(exception) = checksum::verify(sent, &payload.buffer[payload.offset..]) {
            return Initial::Corrupt(envelope::exception_message(
                request.protocol,
                &request.method_name,
                &exception,
            ));
        }
    }

    // An exception sent inside an `Any` still fails the call with its message,
    // below, but the `Any` is decoded first so the caller can read the
    // exception off the observation. It has to be decompressed first: C++,
    // which decodes it on the IO thread, now decompresses it there too rather
    // than read it truncated (`RocketClientChannelBase.cpp:393-402`).
    if let Some(proxied) = metadata::any_exception(response) {
        let raw = &payload.buffer[payload.offset..];
        let decompressed;
        let raw = match compression {
            Some(algorithm) => {
                match compress::decompress(algorithm, Bytes::copy_from_slice(raw)) {
                    Ok(bytes) => decompressed = bytes,
                    Err(exception) => {
                        return Initial::Corrupt(envelope::exception_message(
                            request.protocol,
                            &request.method_name,
                            &exception,
                        ));
                    }
                }
                &decompressed[..]
            }
            None => raw,
        };
        match AnyException::decode(raw, request.protocol, proxied) {
            Ok(any_exception) => {
                if let Some(observe) = &request.observe {
                    observe.record_any_exception(any_exception);
                }
            }
            // C++ fails the call with this in place of the exception's own
            // message (`RocketClientChannelBase.cpp:317-321`).
            Err(message) => {
                return Initial::Rejected(envelope::exception_message(
                    request.protocol,
                    &request.method_name,
                    &ApplicationException::new(ApplicationExceptionErrorCode::Unknown, message),
                ));
            }
        }
    }

    match metadata::classify(response) {
        Classified::Reply => {}
        Classified::Exception(exception) => {
            return Initial::Accepted(envelope::exception_message(
                request.protocol,
                &request.method_name,
                &exception,
            ));
        }
        Classified::Rejected(exception) => {
            return Initial::Rejected(envelope::exception_message(
                request.protocol,
                &request.method_name,
                &exception,
            ));
        }
    }

    match compression {
        None => Initial::Accepted(envelope::prepend(
            payload.buffer,
            payload.offset,
            request.protocol,
            MessageType::Reply,
            &request.method_name,
        )),
        Some(algorithm) => {
            let raw = payload.buffer.freeze().slice(payload.offset..);
            // C++ decompresses while it unpacks, so a failure is an unpack failure
            // (`DefaultPayloadSerializerStrategy.h:50-61`).
            match compress::decompress(algorithm, raw) {
                Ok(body) => Initial::Accepted(envelope::wrap(
                    &body,
                    request.protocol,
                    MessageType::Reply,
                    &request.method_name,
                )),
                Err(exception) => Initial::Corrupt(envelope::exception_message(
                    request.protocol,
                    &request.method_name,
                    &exception,
                )),
            }
        }
    }
}

fn stream_error(code: ErrorCode, data: Bytes) -> Result<ApplicationException, ThriftError> {
    let parsed = if data.is_empty() {
        Err("the error frame carries no StreamRpcError".to_owned())
    } else {
        metadata::decode::<StreamRpcError>(data, false).map_err(|error| error.to_string())
    };
    parsed
        .map(|error| metadata::classify_stream_error(&error))
        .map_err(|message| ThriftError::Server {
            code,
            message: format!("Error parsing stream error frame: {message}"),
        })
}

fn sink_contract_violation(flags: frame::Flags) -> &'static str {
    match (flags.has_next(), flags.has_complete()) {
        (true, false) => "Received sink payload frame with next flag set but complete flag not set",
        (false, true) => "Received sink payload frame with complete flag set but next flag not set",
        _ => "Received sink payload frame with both next and complete flags not set",
    }
}

fn sink_body(
    response: &StreamPayloadMetadata,
    payload: Assembled,
) -> Result<Bytes, ApplicationException> {
    let raw = payload.buffer.freeze().slice(payload.offset..);
    match response
        .compression
        .filter(|algorithm| *algorithm != CompressionAlgorithm::NONE)
    {
        Some(algorithm) => compress::decompress(algorithm, raw),
        None => Ok(raw),
    }
}

/// mirrors `RocketClient::handleFrameImpl` (`RocketClient.cpp:278-291`)
fn ingress_limit_rejection() -> CloseCause {
    const WHAT: &str = "Exceeded ingress memory limit";
    CloseCause::ErrorFrame {
        frame: ErrorFrame {
            code: ErrorCode::REJECTED,
            data: metadata::encode(
                &ResponseRpcError {
                    name_utf8: Some("OVERLOAD".to_owned()),
                    what_utf8: Some(WHAT.to_owned()),
                    code: Some(ResponseRpcErrorCode::OVERLOAD),
                    category: Some(ResponseRpcErrorCategory::LOADSHEDDING),
                    ..Default::default()
                },
                false,
            ),
        },
        message: WHAT.to_owned(),
    }
}

fn describe_rpc_error(data: &Bytes) -> String {
    match metadata::decode::<ResponseRpcError>(data.clone(), false) {
        Ok(error) => error.what_utf8.unwrap_or_default(),
        Err(_) => String::from_utf8_lossy(data).into_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl SendFds for tokio::io::DuplexStream {
        fn poll_write_with_fds(
            &mut self,
            _context: &mut std::task::Context<'_>,
            _buffer: &[u8],
            _fds: &Arc<Vec<crate::transport::fds::Fd>>,
        ) -> std::task::Poll<Result<usize, crate::transport::fds::FdsNotSent>> {
            std::task::Poll::Ready(Err(crate::transport::fds::FdsNotSent::Refused(
                std::io::Error::new(
                    std::io::ErrorKind::Unsupported,
                    "test stream has no descriptor transport",
                ),
            )))
        }
        fn passes_fds(&self) -> bool {
            false
        }
        fn claim_fd_seq(&mut self, _count: usize) -> Option<i64> {
            None
        }
        fn unclaim_fd_seq(&mut self, _seq: i64) {}
        fn take_received_fds(
            &mut self,
            _count: usize,
            _sequence: i64,
        ) -> Result<Vec<crate::transport::fds::Fd>, String> {
            Err("test stream has no descriptors".into())
        }
    }

    #[cfg(unix)]
    struct Peer {
        socket: tokio::net::UnixStream,
        read: BytesMut,
        batches: std::collections::VecDeque<Vec<Fd>>,
    }

    #[cfg(unix)]
    struct Request {
        stream: u32,
        metadata: RequestRpcMetadata,
        fds: Vec<Fd>,
    }

    #[cfg(unix)]
    impl Peer {
        async fn frame(&mut self) -> (frame::FrameView, BytesMut) {
            use std::os::fd::AsRawFd;

            loop {
                if let nativeclient_wire::Framed::Body(body) = nativeclient_wire::next_frame(
                    &mut self.read,
                    nativeclient_wire::rocket::peek,
                    u64::MAX,
                ) {
                    let view = frame::parse(&body).expect("the client writes frames");
                    return (view, body);
                }
                self.socket.readable().await.expect("the socket polls");
                let mut buf = vec![0u8; READ_CHUNK];
                // SAFETY: `buf` is initialized, so viewing it as possibly
                // uninitialized hides nothing `recv_with_fds` could rely on.
                let uninit = unsafe {
                    &mut *(std::ptr::from_mut(&mut buf[..]) as *mut [std::mem::MaybeUninit<u8>])
                };
                let raw = self.socket.as_raw_fd();
                match self.socket.try_io(tokio::io::Interest::READABLE, || {
                    crate::transport::fds::recv_with_fds(
                        raw,
                        uninit,
                        crate::transport::fds::Control::new().as_mut(),
                    )
                }) {
                    Ok((0, _)) => panic!("the client hung up"),
                    Ok((read, crate::transport::fds::Ancillary::Whole(fds))) => {
                        self.read.extend_from_slice(&buf[..read]);
                        if !fds.is_empty() {
                            self.batches.push_back(fds);
                        }
                    }
                    Ok((_, crate::transport::fds::Ancillary::Truncated)) => {
                        panic!("the peer has room for every descriptor")
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                    Err(error) => panic!("the peer's read failed: {error}"),
                }
            }
        }

        async fn request(&mut self) -> Request {
            loop {
                let (view, body) = self.frame().await;
                if view.frame_type == FrameType::Setup {
                    continue;
                }
                let metadata: RequestRpcMetadata = metadata::decode(
                    Bytes::copy_from_slice(&body[view.metadata_start..view.metadata_end]),
                    false,
                )
                .expect("the request's metadata");
                let fds = match metadata.fdMetadata.as_ref().and_then(|fds| fds.numFds) {
                    Some(count) if count > 0 => {
                        self.batches.pop_front().expect("the request's descriptors")
                    }
                    _ => Vec::new(),
                };
                return Request {
                    stream: view.stream.0,
                    metadata,
                    fds,
                };
            }
        }

        async fn reply(&mut self, stream: u32, fds: &[Fd], fd_metadata: Option<FdMetadata>) {
            use std::os::fd::AsFd;
            use std::os::fd::AsRawFd;

            use tokio::io::AsyncWriteExt;

            let metadata = metadata::encode(
                &ResponseRpcMetadata {
                    fdMetadata: fd_metadata.map(Box::new),
                    ..Default::default()
                },
                false,
            );
            let reply = frame::contiguous(|out| {
                frame::encode_sink_payload(
                    out,
                    StreamId(stream),
                    true,
                    Payload::new(metadata, Bytes::from_static(&[0])),
                );
            });
            if fds.is_empty() {
                self.socket.write_all(&reply).await.expect("the reply");
                return;
            }
            let borrowed: Vec<_> = fds.iter().map(AsFd::as_fd).collect();
            let raw = self.socket.as_raw_fd();
            loop {
                self.socket.writable().await.expect("the socket polls");
                match self.socket.try_io(tokio::io::Interest::WRITABLE, || {
                    crate::transport::fds::send_with_fds(raw, &reply, &borrowed)
                }) {
                    Ok(written) => {
                        assert_eq!(written, reply.len(), "the reply goes in one write");
                        return;
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                    Err(error) => panic!("the reply's descriptors: {error}"),
                }
            }
        }
    }

    #[cfg(unix)]
    fn unix_driver() -> (mpsc::UnboundedSender<Command>, Peer) {
        let (client, server) = tokio::net::UnixStream::pair().expect("a socket pair");
        let (commands, receiver) = mpsc::unbounded_channel();
        let config = Arc::new(ConnectionConfig {
            remote: Remote::Plaintext(crate::io::Endpoint::Unix("unused".into())),
            connect_timeout: None,
            setup_payload: Bytes::new(),
            metadata_mime: frame::METADATA_MIME_COMPACT,
            metadata_binary: false,
            unary_response_limit: None,
        });
        let mut driver = Driver::new(
            crate::io::Stream::Unix(crate::transport::fds::FdSocket::new(client)),
            config,
            receiver,
            Arc::new(Advertised::default()),
            Health::default(),
        );
        driver.enqueue_setup();
        tokio::spawn(driver.run());
        (
            commands,
            Peer {
                socket: server,
                read: BytesMut::new(),
                batches: std::collections::VecDeque::new(),
            },
        )
    }

    #[cfg(unix)]
    fn call(
        commands: &mpsc::UnboundedSender<Command>,
        fds: Vec<Fd>,
        receive_fds: Option<FdHandle>,
        timeout: Option<Duration>,
    ) -> oneshot::Receiver<Result<Bytes, ThriftError>> {
        let (reply, receiver) = oneshot::channel();
        let request = RequestRpcMetadata::default();
        commands
            .send(Command::Unary(UnaryRequest {
                metadata: if fds.is_empty() {
                    RequestMetadata::Encoded(metadata::encode(&request, false))
                } else {
                    RequestMetadata::WithFds {
                        metadata: Box::new(request),
                        fds: Arc::new(fds),
                    }
                },
                data: Bytes::from_static(&[0]),
                method_name: "call".to_owned(),
                protocol: ProtocolID::CompactProtocol,
                timeout,
                observe: None,
                receive_fds,
                reply,
            }))
            .map_err(|_| "the driver stopped")
            .expect("the driver runs");
        receiver
    }

    #[cfg(unix)]
    fn copies(count: usize) -> Vec<Fd> {
        use std::os::fd::AsFd;

        let (spare, _) = std::os::unix::net::UnixStream::pair().expect("a spare socket");
        (0..count)
            .map(|_| spare.as_fd().try_clone_to_owned().expect("a copy"))
            .collect()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_refused_batch_fails_only_its_call_and_gives_back_its_number() {
        let (commands, mut peer) = unix_driver();
        let beside = call(&commands, Vec::new(), None, None);
        let refused = call(
            &commands,
            copies(crate::transport::fds::MAX_FDS_RECEIVED + 1),
            None,
            None,
        );
        let error = refused
            .await
            .expect("an answer")
            .expect_err("more descriptors than the kernel passes at once");
        assert!(
            matches!(
                &error,
                ThriftError::Transport(TransportError::FdsRefused(refusal))
                    if refusal.raw_os_error() == Some(libc::EINVAL)
            ),
            "{error:?}"
        );

        let request = peer.request().await;
        peer.reply(request.stream, &[], None).await;
        beside
            .await
            .expect("an answer")
            .expect("the call beside the refused one");

        let next = call(&commands, copies(1), None, None);
        let request = peer.request().await;
        assert_eq!(
            request.metadata.fdMetadata.and_then(|fds| fds.fdSeqNum),
            Some(0),
            "the refused batch gave its number back"
        );
        assert_eq!(request.fds.len(), 1);
        peer.reply(request.stream, &[], None).await;
        next.await
            .expect("an answer")
            .expect("the next call with descriptors");
    }

    #[cfg(unix)]
    fn holding(contents: &str) -> Fd {
        use std::io::Write;

        let (reader, mut writer) = std::io::pipe().expect("a pipe");
        writer.write_all(contents.as_bytes()).expect("the contents");
        reader.into()
    }

    #[cfg(unix)]
    fn contents(fds: Vec<Fd>) -> Vec<String> {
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
    async fn a_late_reply_s_descriptors_leave_the_next_reply_its_own() {
        let (commands, mut peer) = unix_driver();
        let late = call(
            &commands,
            Vec::new(),
            Some(FdHandle::default()),
            Some(Duration::from_millis(50)),
        );
        let request = peer.request().await;
        let error = late
            .await
            .expect("an answer")
            .expect_err("the call times out");
        assert!(
            matches!(error, ThriftError::Transport(TransportError::Timeout(_))),
            "{error:?}"
        );
        peer.reply(
            request.stream,
            &[holding("late")],
            Some(FdMetadata {
                fdSeqNum: Some(0),
                numFds: Some(1),
                ..Default::default()
            }),
        )
        .await;

        let handle = FdHandle::default();
        let next = call(&commands, Vec::new(), Some(handle.clone()), None);
        let request = peer.request().await;
        peer.reply(
            request.stream,
            &[holding("own")],
            Some(FdMetadata {
                fdSeqNum: Some(1),
                numFds: Some(1),
                ..Default::default()
            }),
        )
        .await;
        next.await
            .expect("an answer")
            .expect("the reply after the late one");
        assert_eq!(contents(handle.take()), ["own"]);
    }

    #[cfg(unix)]
    fn in_own_process(test: impl std::future::Future<Output = ()>) {
        const CHILD: &str = "NATIVECLIENT_TEST_IN_OWN_PROCESS";

        if std::env::var_os(CHILD).is_some() {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("a runtime")
                .block_on(test);
            return;
        }
        let name = std::thread::current()
            .name()
            .expect("libtest names a test's thread after the test")
            .to_owned();
        let child = std::process::Command::new(std::env::current_exe().expect("the test binary"))
            .args([&name, "--exact"])
            .env(CHILD, "1")
            .output()
            .expect("the test in its own process");
        assert!(
            child.status.success(),
            "{}{}",
            String::from_utf8_lossy(&child.stdout),
            String::from_utf8_lossy(&child.stderr)
        );
    }

    #[cfg(unix)]
    fn leave_room_for_two() {
        use std::os::fd::AsRawFd;

        let (reader, writer) = std::io::pipe().expect("a pipe");
        let last = reader.as_raw_fd().max(writer.as_raw_fd());
        drop((reader, writer));
        let limit = libc::rlim_t::try_from(last + 1).expect("descriptors are never negative");
        let limit = libc::rlimit {
            rlim_cur: limit,
            rlim_max: limit,
        };
        // SAFETY: `setrlimit` only reads the limit it is given.
        let set = unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raw const limit) };
        assert_eq!(set, 0, "{}", io::Error::last_os_error());
    }

    #[cfg(unix)]
    fn claims(seq: i64, count: i32) -> FdMetadata {
        FdMetadata {
            fdSeqNum: Some(seq),
            numFds: Some(count),
            ..Default::default()
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_truncated_batch_fails_only_the_reply_that_claims_it() {
        in_own_process(async {
            let (commands, mut peer) = unix_driver();
            let (batch, own) = (copies(3), holding("own"));
            let truncated = call(&commands, Vec::new(), Some(FdHandle::default()), None);
            let request = peer.request().await;
            leave_room_for_two();
            peer.reply(request.stream, &batch, Some(claims(0, 3))).await;
            let error = truncated
                .await
                .expect("an answer")
                .expect_err("three descriptors where there was room for two");
            assert!(matches!(error, ThriftError::Protocol(_)), "{error:?}");

            let handle = FdHandle::default();
            let next = call(&commands, Vec::new(), Some(handle.clone()), None);
            let request = peer.request().await;
            peer.reply(request.stream, &[own], Some(claims(3, 1))).await;
            next.await
                .expect("an answer")
                .expect("the reply after the truncated one");
            assert_eq!(contents(handle.take()), ["own"]);
        });
    }

    #[cfg(unix)]
    #[test]
    fn a_truncated_batch_no_reply_claims_closes_the_connection() {
        in_own_process(async {
            use tokio::io::AsyncReadExt;

            let (commands, mut peer) = unix_driver();
            let (batch, next_batch) = (copies(3), copies(1));
            let late = call(
                &commands,
                Vec::new(),
                Some(FdHandle::default()),
                Some(Duration::from_millis(50)),
            );
            let request = peer.request().await;
            late.await
                .expect("an answer")
                .expect_err("the call times out");
            leave_room_for_two();
            peer.reply(request.stream, &batch, Some(claims(0, 3))).await;

            let next = call(&commands, Vec::new(), Some(FdHandle::default()), None);
            let request = peer.request().await;
            peer.reply(request.stream, &next_batch, Some(claims(3, 1)))
                .await;
            let error = next
                .await
                .expect("an answer")
                .expect_err("nothing says where its batch starts");
            assert!(matches!(error, ThriftError::Protocol(_)), "{error:?}");
            let read =
                tokio::time::timeout(Duration::from_secs(10), peer.socket.read(&mut [0u8; 1]))
                    .await
                    .expect("the client closes its end")
                    .expect("the read");
            assert_eq!(read, 0);
        });
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn sink_and_bidi_first_responses_leave_their_descriptors() {
        let (commands, mut peer) = unix_driver();
        let sink_fds = FdHandle::default();
        let (open, sink) = oneshot::channel();
        commands
            .send(Command::Sink(SinkRequest {
                metadata: RequestMetadata::Encoded(metadata::encode(
                    &RequestRpcMetadata::default(),
                    false,
                )),
                data: Bytes::from_static(&[0]),
                method_name: "sink".to_owned(),
                protocol: ProtocolID::CompactProtocol,
                first_response_timeout: None,
                compression: None,
                observe: None,
                receive_fds: Some(sink_fds.clone()),
                open,
            }))
            .map_err(|_| "the driver stopped")
            .expect("the driver runs");
        let request = peer.request().await;
        peer.reply(request.stream, &[holding("sink")], Some(claims(0, 1)))
            .await;
        sink.await.expect("an answer").expect("the sink opens");
        assert_eq!(contents(sink_fds.take()), ["sink"]);

        let bidi_fds = FdHandle::default();
        let (open, bidi) = oneshot::channel();
        commands
            .send(Command::Bidi(BidiRequest {
                metadata: RequestMetadata::Encoded(metadata::encode(
                    &RequestRpcMetadata::default(),
                    false,
                )),
                data: Bytes::from_static(&[0]),
                method_name: "bidi".to_owned(),
                protocol: ProtocolID::CompactProtocol,
                first_response_timeout: None,
                chunk_buffer_size: 1,
                compression: None,
                observe: None,
                receive_fds: Some(bidi_fds.clone()),
                open,
            }))
            .map_err(|_| "the driver stopped")
            .expect("the driver runs");
        let request = peer.request().await;
        peer.reply(request.stream, &[holding("bidi")], Some(claims(1, 1)))
            .await;
        bidi.await
            .expect("an answer")
            .expect("the bidi stream opens");
        assert_eq!(contents(bidi_fds.take()), ["bidi"]);
    }

    #[tokio::test]
    async fn metadata_only_first_fragment_preserves_the_allocated_envelope_prefix() {
        let (socket, _peer) = tokio::io::duplex(64);
        let (_commands, command_rx) = mpsc::unbounded_channel();
        let config = Arc::new(ConnectionConfig {
            remote: Remote::Plaintext(crate::io::Endpoint::Inet(
                "127.0.0.1:1".parse().expect("an address"),
            )),
            connect_timeout: None,
            setup_payload: Bytes::new(),
            metadata_mime: frame::METADATA_MIME_COMPACT,
            metadata_binary: false,
            unary_response_limit: Some(1024),
        });
        let mut driver = Driver::new(
            socket,
            config,
            command_rx,
            Arc::new(Advertised::default()),
            Health::default(),
        );
        let (reply, mut reply_rx) = oneshot::channel();
        driver.in_flight.insert(
            1,
            InFlight {
                method_name: "get".into(),
                protocol: ProtocolID::CompactProtocol,
                receive_fds: None,
                timeout: None,
                deadline: None,
                observe: None,
                partial: None,
                outcome: Outcome::Unary(reply),
            },
        );
        let first = BytesMut::from(&[0, 0, 0, 1, 0x29, 0x80, 0, 0, 1, 0][..]);
        let view = frame::parse(&first).unwrap();
        assert_eq!(first.len() - view.data_start, 0);
        driver.on_frame(first).unwrap();
        let partial = driver.in_flight[&1].partial.as_ref().unwrap();
        assert!(partial.envelope_len > 0);
        assert_eq!(partial.data.len(), partial.envelope_len);
        assert_eq!(partial.metadata.len(), 1);
        let final_data = [8, 0, 2, b'o', b'k', 0];
        let mut last = BytesMut::from(&[0, 0, 0, 1, 0x28, 0x60][..]);
        last.extend_from_slice(&final_data);
        driver.on_frame(last).unwrap();
        assert!(!driver.in_flight.contains_key(&1));
        let assembled = reply_rx.try_recv().unwrap().unwrap();
        assert!(assembled.ends_with(&final_data));
    }
}
