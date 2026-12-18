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

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::task::Context;
use std::task::Poll;
use std::time::Duration;

use bytes::Buf;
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
use crate::error::ChunkDeadline;
use crate::error::CloseCause;
use crate::error::CodingError;
use crate::error::SocketOp;
use crate::error::ThriftError;
use crate::error::TransportError;
use crate::fds::Fd;
use crate::health::Health;
use crate::io::FailedWrite;
use crate::io::Remote;
use crate::io::SendFds;
use crate::response::FdHandle;
use crate::response::ResponseHandle;
use crate::rocket::frame;
use crate::rocket::frame::ErrorCode;
use crate::rocket::frame::FrameType;
use crate::rocket::frame::Payload;
use crate::rocket::frame::StreamId;
use crate::rocket::metadata;
use crate::rocket::metadata::Classified;
use crate::rpc_options::MemoryBuffer;
use crate::runtime;
use crate::runtime::Instant;
use crate::runtime::Sleep;
use crate::runtime::Spawner;
use crate::tls::socket_error;
use crate::wire::Writer;

const READ_CHUNK: usize = 64 * 1024;
// See `ClientBufferedStream.h:722`. enough bytes consumed replenishes credit
const REQUEST_CREDIT_PAYLOAD_SIZE: usize = 16384;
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
    pub(crate) metadata: Bytes,
    pub(crate) data: Bytes,
    pub(crate) method_name: String,
    pub(crate) protocol: ProtocolID,
    pub(crate) first_response_timeout: Option<Duration>,
    pub(crate) chunk_timeout: Option<Duration>,
    pub(crate) first_chunk_timeout: Option<Duration>,
    pub(crate) chunk_buffer_size: i32,
    pub(crate) replenish_threshold: i32,
    pub(crate) memory_buffer: Option<MemoryBuffer>,
    pub(crate) observe: Option<ResponseHandle>,
    pub(crate) open: oneshot::Sender<Result<StreamOpened, ThriftError>>,
}

pub(crate) enum StreamChunk {
    Reply(Bytes),
    DeclaredEx(Bytes),
    ApplicationEx(Bytes),
}

impl StreamChunk {
    pub(crate) fn application(protocol: ProtocolID, exception: &ApplicationException) -> Self {
        StreamChunk::ApplicationEx(envelope::encode_application_exception(protocol, exception))
    }
}

pub(crate) struct StreamOpened {
    pub(crate) initial: Bytes,
    pub(crate) stream_id: u32,
    pub(crate) chunks: mpsc::UnboundedReceiver<Result<StreamChunk, ThriftError>>,
}

pub(crate) struct SinkRequest {
    pub(crate) metadata: Bytes,
    pub(crate) data: Bytes,
    pub(crate) method_name: String,
    pub(crate) protocol: ProtocolID,
    pub(crate) first_response_timeout: Option<Duration>,
    /// Applied to each item as it goes out, the way C++ does it
    /// (`client/RocketSinkServerCallback.cpp:25-34`), and not to the empty
    /// completion payload.
    pub(crate) compression: Option<Negotiated>,
    pub(crate) observe: Option<ResponseHandle>,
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
    pub(crate) metadata: Bytes,
    pub(crate) data: Bytes,
    pub(crate) method_name: String,
    pub(crate) protocol: ProtocolID,
    pub(crate) first_response_timeout: Option<Duration>,
    pub(crate) chunk_buffer_size: i32,
    pub(crate) replenish_threshold: i32,
    pub(crate) memory_buffer: Option<MemoryBuffer>,
    pub(crate) compression: Option<Negotiated>,
    pub(crate) observe: Option<ResponseHandle>,
    pub(crate) open: oneshot::Sender<Result<BidiOpened, ThriftError>>,
}

pub(crate) struct BidiOpened {
    pub(crate) initial: Bytes,
    pub(crate) stream_id: u32,
    pub(crate) chunks: mpsc::UnboundedReceiver<Result<StreamChunk, ThriftError>>,
    pub(crate) credits: mpsc::UnboundedReceiver<u32>,
}

pub(crate) enum Command {
    Unary(UnaryRequest),
    Stream(StreamRequest),
    Sink(SinkRequest),
    Bidi(BidiRequest),
    MetadataPush(Bytes),
    // See `ClientBufferedStream.h:243-249` for how C++ replenishes credit
    Consumed {
        stream: u32,
        bytes: usize,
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

fn fail_command(command: Command, error: ThriftError) {
    match command {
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
        | Command::Consumed { .. }
        | Command::Cancel(_)
        | Command::SinkNext { .. }
        | Command::SinkComplete(_)
        | Command::SinkError { .. } => {}
        Command::Bidi(request) => {
            let _ = request.open.send(Err(error));
        }
    }
}

async fn drive(
    config: Arc<ConnectionConfig>,
    mut commands: mpsc::UnboundedReceiver<Command>,
    advertised: Arc<Advertised>,
    health: Health,
) {
    // Mirror C++ client's per-EventBase lazy `PooledRequestChannel` by
    // connecting on the first request and not at build time.
    let Some(first) = commands.recv().await else {
        health.spend();
        return;
    };

    let stream = match crate::io::connect(&config.remote, config.connect_timeout).await {
        Ok(stream) => stream,
        Err(error) => {
            health.spend();
            fail_command(first, error.clone());
            while let Some(command) = commands.recv().await {
                fail_command(command, error.clone());
            }
            return;
        }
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

/// Both halves of a bidirectional stream, which close independently. C++ frees
/// the stream only once the half that did *not* just end was already closed.
/// Every `needsFree = !state().isSinkOpen()` in `handleBiDiResponse` and every
/// `!alive` argument in `RocketBiDiServerCallback`.
struct BidiState {
    open: Option<oneshot::Sender<Result<BidiOpened, ThriftError>>>,
    /// Dropped, not merely flagged, when the receiving half ends
    chunks: Option<mpsc::UnboundedSender<Result<StreamChunk, ThriftError>>>,
    chunks_receiver: Option<mpsc::UnboundedReceiver<Result<StreamChunk, ThriftError>>>,
    credits: mpsc::UnboundedSender<u32>,
    credits_receiver: Option<mpsc::UnboundedReceiver<u32>>,
    replenish: Replenish,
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
                    let _ = chunks.send(Err(error));
                }
            }
        }
        self.end_stream();
        self.sink_open = false;
    }

    fn end_with(&mut self, last: Result<StreamChunk, ThriftError>) {
        if let Some(chunks) = &self.chunks {
            let _ = chunks.send(last);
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
                code: code.name(),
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

/// How many recent chunk sizes the estimate averages over. Copied from
/// `ClientBufferedStream.h:386`.
const ESTIMATION_WINDOW: usize = 128;

/// The memory-sized credit policy of `ClientBufferedStream.h:369-530`, which
/// keeps roughly `target` bytes of chunks outstanding rather than a fixed
/// number of them. Present only when the caller asked for it with
/// [`crate::RpcOptionsBuilder::memory_buffer_size`]; otherwise the chunk-count
/// fields on the state itself governs credit.
///
/// Chunk sizes are measured here rather than reported by the peer, because
/// `StreamPayloadMetadata` carries no size. C++ measures locally too, with
/// `computeChainDataLength`.
struct MemoryCredits {
    target: usize,
    max_chunks: i32,
    outstanding: i32,
    /// Bytes of arrived chunks the caller has not taken yet, C++'s
    /// `bufferMemSize`.
    buffered: usize,
    window: [usize; ESTIMATION_WINDOW],
    window_sum: usize,
    received: usize,
    max_payload: usize,
}

impl MemoryCredits {
    fn new(buffer: MemoryBuffer, initial_chunks: i32) -> Self {
        MemoryCredits {
            target: buffer.target_bytes,
            max_chunks: buffer.max_chunks,
            // A zero buffer becomes one credit, asked for once the stream opens
            // (`ClientBufferedStream.h:376-379`); the caller of this puts that
            // extra credit on the wire.
            outstanding: initial_chunks.max(1),
            buffered: 0,
            window: [0; ESTIMATION_WINDOW],
            window_sum: 0,
            received: 0,
            max_payload: 0,
        }
    }

    fn arrived(&mut self, bytes: usize) {
        self.buffered += bytes;
    }

    /// The credit to ask for now the caller has taken a chunk of `bytes`, which
    /// is C++'s `updateCredits` with the dequeue bookkeeping in front of it.
    fn consumed(&mut self, bytes: usize) -> Option<u32> {
        if bytes > 0 {
            let slot = self.received % ESTIMATION_WINDOW;
            self.window_sum -= self.window[slot];
            self.window[slot] = bytes;
            self.window_sum += bytes;
            self.received += 1;
            self.max_payload = self.max_payload.max(bytes);
            self.buffered = self.buffered.saturating_sub(bytes);
        }
        self.outstanding -= 1;
        // Until the window has filled, the largest chunk seen stands in for the
        // average, which errs towards asking for less.
        let estimate = if self.received < ESTIMATION_WINDOW {
            self.max_payload
        } else {
            self.window_sum.div_ceil(ESTIMATION_WINDOW)
        }
        .max(1);
        let held = self.buffered + self.outstanding.max(0) as usize * estimate;
        let available = self.target.saturating_sub(held);
        if available < REQUEST_CREDIT_PAYLOAD_SIZE && available < self.target / 2 {
            return None;
        }
        let remaining = (self.max_chunks - self.outstanding).max(0);
        let wanted = available.div_ceil(estimate).min(i32::MAX as usize) as i32;
        let request = remaining.min(wanted);
        self.outstanding += request;
        // C++ sends this REQUEST_N even when it is zero, which is what happens
        // once `maxChunks` credits are already outstanding
        // (`ClientBufferedStream.h:418-424`). Zero asks the peer for nothing,
        // so it is dropped here rather than put on the wire.
        (request > 0).then_some(request as u32)
    }
}

pub(crate) struct Replenish {
    chunk_buffer_size: i32,
    threshold: i32,
    credit: i32,
    payload_bytes: usize,
    memory: Option<MemoryCredits>,
}

impl Replenish {
    pub(crate) fn new(
        chunk_buffer_size: i32,
        replenish_threshold: i32,
        memory_buffer: Option<MemoryBuffer>,
    ) -> Self {
        Replenish {
            chunk_buffer_size,
            threshold: replenish_threshold,
            credit: chunk_buffer_size,
            payload_bytes: 0,
            memory: memory_buffer.map(|buffer| MemoryCredits::new(buffer, chunk_buffer_size)),
        }
    }

    pub(crate) fn unbuffered(&self) -> bool {
        self.chunk_buffer_size == 0
    }

    pub(crate) fn arrived(&mut self, chunk: &Result<StreamChunk, ThriftError>) {
        if let Some(memory) = &mut self.memory {
            memory.arrived(chunk_bytes(chunk));
        }
    }

    pub(crate) fn consumed(&mut self, bytes: usize) -> Option<u32> {
        if let Some(memory) = &mut self.memory {
            return memory.consumed(bytes);
        }
        self.credit -= 1;
        self.payload_bytes += bytes;
        let below_threshold = self.credit <= self.chunk_buffer_size - self.threshold;
        if below_threshold || self.payload_bytes >= REQUEST_CREDIT_PAYLOAD_SIZE {
            let replenish = self.chunk_buffer_size - self.credit;
            self.credit = self.chunk_buffer_size;
            self.payload_bytes = 0;
            if replenish > 0 {
                return Some(replenish as u32);
            }
        }
        None
    }
}

struct StreamState {
    open: Option<oneshot::Sender<Result<StreamOpened, ThriftError>>>,
    chunks: mpsc::UnboundedSender<Result<StreamChunk, ThriftError>>,
    receiver: Option<mpsc::UnboundedReceiver<Result<StreamChunk, ThriftError>>>,
    replenish: Replenish,
    chunk_timeout: Option<Duration>,
    first_chunk_timeout: Option<Duration>,
    first_chunk_seen: bool,
    credits: i64,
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

    fn next_deadline(&self) -> Option<Duration> {
        if self.first_chunk_seen {
            self.chunk_timeout
        } else {
            self.first_chunk_timeout
        }
    }

    fn fail(&mut self, error: ThriftError) {
        match self.open.take() {
            Some(open) => {
                let _ = open.send(Err(error));
            }
            None => {
                let _ = self.chunks.send(Err(error));
            }
        }
    }

    /// `RocketStreamServerCallbackWithChunkTimeout::timeoutExpired` names the
    /// two deadlines apart only when they actually differ.
    fn missed_deadline(&self) -> ChunkDeadline {
        if !self.first_chunk_seen && self.first_chunk_timeout != self.chunk_timeout {
            ChunkDeadline::FirstChunk
        } else {
            ChunkDeadline::Chunk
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
    deadlines: BinaryHeap<Reverse<(Instant, u32)>>,
    timer: Pin<Box<Sleep>>,
    timer_deadline: Option<Instant>,
    next_stream_id: u32,
    wrapped_stream_ids: bool,
    health: Health,
    failed_write: Option<FailedWrite>,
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
            deadlines: BinaryHeap::new(),
            timer: Box::pin(runtime::sleep(Duration::ZERO)),
            timer_deadline: None,
            next_stream_id: 1,
            wrapped_stream_ids: false,
            failed_write: None,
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

    fn arm(&mut self, stream: u32, timeout: Option<Duration>) -> Option<Instant> {
        let deadline = timeout.map(|timeout| Instant::now() + timeout);
        if let Some(deadline) = deadline {
            self.deadlines.push(Reverse((deadline, stream)));
        }
        deadline
    }

    fn on_command(&mut self, command: Command) {
        match command {
            Command::Unary(request) => {
                let stream = self.make_stream_id();
                let binary = self.config.metadata_binary;
                match request.metadata {
                    RequestMetadata::Encoded(metadata) => frame::encode_request_response(
                        self.write.queue(),
                        StreamId(stream),
                        Payload::new(metadata, request.data),
                    ),
                    RequestMetadata::WithFds { mut metadata, fds } => {
                        // The number is claimed here, one step before the frame
                        // is queued, so it matches the order the writes go out
                        // in. Claiming it in the channel would let two callers
                        // allocate in one order and enqueue in another.
                        //
                        // A transport that cannot carry descriptors gets no
                        // number at all, and the request is refused here.
                        // C++ instead sends it with the poison value
                        // (`FdSocket.cpp:117-132`) -- but only in a release
                        // build, because the `LOG(DFATAL)` above that line
                        // aborts a debug one, so shipping the poisoned request
                        // is a fallback rather than the intent. Measured
                        // against a real server, what it actually buys is a
                        // closed connection, taking every unrelated request on
                        // it down too. One failed call says the same thing and
                        // costs nobody else.
                        let Some(seq) = self.stream.claim_fd_seq(fds.len()) else {
                            let _ = request
                                .reply
                                .send(Err(CodingError::FdsNeedUnixSocket.into()));
                            return;
                        };
                        metadata.fdMetadata = Some(Box::new(FdMetadata {
                            fdSeqNum: Some(seq),
                            numFds: Some(i32::try_from(fds.len()).unwrap_or(i32::MAX)),
                            ..Default::default()
                        }));
                        frame::encode_request_response_with_fds(
                            self.write.queue(),
                            StreamId(stream),
                            Payload::new(metadata::encode(&metadata, binary), request.data),
                            fds,
                        );
                    }
                }
                let deadline = self.arm(stream, request.timeout);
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
                frame::encode_request_stream(
                    self.write.queue(),
                    StreamId(stream),
                    initial_request_n,
                    Payload::new(request.metadata, request.data),
                );
                let deadline = self.arm(stream, request.first_response_timeout);
                let (chunks, receiver) = mpsc::unbounded_channel();
                self.in_flight.insert(
                    stream,
                    InFlight {
                        method_name: request.method_name,
                        protocol: request.protocol,
                        receive_fds: None,
                        timeout: request.first_response_timeout,
                        deadline,
                        observe: request.observe,
                        partial: None,
                        outcome: Outcome::Stream(StreamState {
                            open: Some(request.open),
                            chunks,
                            receiver: Some(receiver),
                            replenish: Replenish::new(
                                request.chunk_buffer_size,
                                request.replenish_threshold,
                                request.memory_buffer,
                            ),
                            chunk_timeout: request.chunk_timeout,
                            // C++ takes the chunk timeout for a first chunk with
                            // none of its own, before it compares the two
                            // (`RocketStreamServerCallbackWithChunkTimeout.h:46-49`)
                            first_chunk_timeout: request
                                .first_chunk_timeout
                                .or(request.chunk_timeout),
                            first_chunk_seen: false,
                            credits: i64::from(request.chunk_buffer_size.max(0)),
                        }),
                    },
                );
            }
            Command::Sink(request) => {
                let stream = self.make_stream_id();
                frame::encode_request_channel(
                    self.write.queue(),
                    StreamId(stream),
                    SINK_INITIAL_REQUEST_N,
                    Payload::new(request.metadata, request.data),
                );
                let deadline = self.arm(stream, request.first_response_timeout);
                let (credits, credits_receiver) = mpsc::unbounded_channel();
                let (finish, finish_receiver) = oneshot::channel();
                self.in_flight.insert(
                    stream,
                    InFlight {
                        method_name: request.method_name,
                        protocol: request.protocol,
                        receive_fds: None,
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
                frame::encode_request_channel(
                    self.write.queue(),
                    StreamId(stream),
                    initial_request_n,
                    Payload::new(request.metadata, request.data),
                );
                let deadline = self.arm(stream, request.first_response_timeout);
                let (chunks, chunks_receiver) = mpsc::unbounded_channel();
                let (credits, credits_receiver) = mpsc::unbounded_channel();
                self.in_flight.insert(
                    stream,
                    InFlight {
                        method_name: request.method_name,
                        protocol: request.protocol,
                        receive_fds: None,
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
                            replenish: Replenish::new(
                                request.chunk_buffer_size,
                                request.replenish_threshold,
                                request.memory_buffer,
                            ),
                            sink_open: true,
                            compression: request.compression,
                        }),
                    },
                );
            }
            Command::MetadataPush(metadata) => {
                frame::encode_metadata_push(self.write.queue(), metadata);
            }
            Command::Consumed { stream, bytes } => self.on_consumed(stream, bytes),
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

    // See `ClientBufferedStream.h:243-249`
    fn on_consumed(&mut self, stream: u32, bytes: usize) {
        let Some(request) = self.in_flight.get_mut(&stream) else {
            return;
        };
        let replenish = match &mut request.outcome {
            Outcome::Stream(state) => &mut state.replenish,
            Outcome::Bidi(state) => &mut state.replenish,
            _ => return,
        };
        let Some(credits) = replenish.consumed(bytes) else {
            return;
        };
        frame::encode_request_n(self.write.queue(), StreamId(stream), credits);
        let Outcome::Stream(state) = &mut request.outcome else {
            return;
        };
        // C++ starts the chunk timer again only when the server had no credit
        // left (`RocketStreamServerCallbackWithChunkTimeout.cpp:37-44`)
        let dry = state.credits == 0;
        state.credits += i64::from(credits);
        if dry {
            let timeout = state.next_deadline();
            let deadline = self.arm(stream, timeout);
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
            while let Some(command) = self.poll_next_command(cx) {
                self.on_command(command);
                progress = true;
            }

            if self.poll_deadlines(cx) {
                progress = true;
            }

            if self.failed_write.is_none() {
                match self.write.poll_write(&mut self.stream, cx) {
                    Poll::Ready(Ok(wrote)) => progress |= wrote,
                    Poll::Ready(Err(error)) => {
                        self.failed_write = Some(FailedWrite::new(CloseCause::Socket {
                            op: SocketOp::Write,
                            error: socket_error(error),
                        }));
                    }
                    Poll::Pending => {}
                }
            }

            if self.failed_write.is_none() {
                match self.write.poll_flush(&mut self.stream, cx) {
                    Poll::Ready(Ok(flushed)) => progress |= flushed,
                    Poll::Ready(Err(error)) => {
                        self.failed_write = Some(FailedWrite::new(CloseCause::Socket {
                            op: SocketOp::Flush,
                            error: socket_error(error),
                        }));
                    }
                    Poll::Pending => {}
                }
            }

            match self.poll_read(cx) {
                Poll::Ready(Ok(read)) => progress |= read,
                Poll::Ready(Err(error)) => {
                    self.close(error);
                    return Poll::Ready(());
                }
                Poll::Pending => {}
            }

            if let Some(Poll::Ready(reason)) = self
                .failed_write
                .as_mut()
                .map(|failed| failed.poll_reason(cx))
            {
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

    fn poll_next_command(&mut self, cx: &mut Context<'_>) -> Option<Command> {
        let commands = self.commands.as_mut()?;
        match commands.poll_recv(cx) {
            Poll::Ready(Some(command)) => Some(command),
            Poll::Ready(None) => {
                self.commands = None;
                None
            }
            Poll::Pending => None,
        }
    }

    fn poll_deadlines(&mut self, cx: &mut Context<'_>) -> bool {
        while let Some(Reverse((deadline, stream))) = self.deadlines.peek().copied() {
            match self.in_flight.get(&stream) {
                Some(request) if request.deadline == Some(deadline) => break,
                _ => {
                    self.deadlines.pop();
                }
            }
        }
        let Some(Reverse((deadline, stream))) = self.deadlines.peek().copied() else {
            self.timer_deadline = None;
            return false;
        };
        if self.timer_deadline != Some(deadline) {
            self.timer.as_mut().reset(deadline);
            self.timer_deadline = Some(deadline);
        }
        if self.timer.as_mut().poll(cx).is_pending() {
            return false;
        }
        self.deadlines.pop();
        self.timer_deadline = None;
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
                        TransportError::StreamTimeout {
                            deadline: state.missed_deadline(),
                            after: state.next_deadline().unwrap_or(waited),
                        }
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
        let wanted = match frame::peek_frame_len(&self.read_buf) {
            Some(len) => (frame::LENGTH_PREFIX_LEN + len).saturating_sub(self.read_buf.len()),
            None => READ_CHUNK,
        };
        if self.read_buf.capacity() - self.read_buf.len() < wanted {
            // Growing at all is worth a whole chunk, so a run of small frames
            // does not reallocate for each one.
            self.read_buf.reserve(wanted.max(READ_CHUNK));
        }
    }

    fn poll_read(&mut self, cx: &mut Context<'_>) -> Poll<Result<bool, CloseCause>> {
        self.reserve_read_space();
        match tokio_util::io::poll_read_buf(Pin::new(&mut self.stream), cx, &mut self.read_buf) {
            Poll::Ready(Ok(0)) => {
                return Poll::Ready(Err(CloseCause::PeerClosed));
            }
            Poll::Ready(Ok(_)) => {}
            Poll::Ready(Err(error)) => {
                return Poll::Ready(Err(CloseCause::Socket {
                    op: SocketOp::Read,
                    error: socket_error(error),
                }));
            }
            Poll::Pending => return Poll::Ready(Ok(false)),
        }

        while let Some(len) = frame::peek_frame_len(&self.read_buf) {
            if self.read_buf.len() < frame::LENGTH_PREFIX_LEN + len {
                break;
            }
            let mut body = self.read_buf.split_to(frame::LENGTH_PREFIX_LEN + len);
            body.advance(frame::LENGTH_PREFIX_LEN);
            if let Err(error) = self.on_frame(body) {
                return Poll::Ready(Err(CloseCause::Frame(error)));
            }
        }
        Poll::Ready(Ok(true))
    }

    fn on_frame(&mut self, body: BytesMut) -> Result<(), String> {
        let view = frame::parse(&body).map_err(|error| error.to_string())?;
        match view.frame_type {
            FrameType::Payload => self.on_payload(body, view),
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
    fn on_metadata_push(&mut self, metadata: Bytes) -> Result<(), String> {
        if metadata.is_empty() {
            return Ok(());
        }
        // A push it cannot read closes the connection rather than being
        // skipped, because the peer is evidently not the one it thinks.
        let Ok(push) = metadata::decode::<ServerPushMetadata>(metadata, false) else {
            return Err("Failed to deserialize metadata push frame".to_owned());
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
                Err(format!(
                    "connection rejected with {}: Exceeded ingress memory limit",
                    ErrorCode::REJECTED.name()
                ))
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
            let initial = decode_response(metadata_bytes, binary)
                .map(|response| build_reply(&request, &response, assembled));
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
                } else if state.replenish.unbuffered() {
                    frame::encode_request_n(self.write.queue(), StreamId(stream), 1);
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
            state.replenish.arrived(&chunk);
            if let Some(chunks) = &state.chunks {
                let _ = chunks.send(chunk);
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
        let Some(fd_metadata) = &response.fdMetadata else {
            return Ok(());
        };
        let count = usize::try_from(fd_metadata.numFds.unwrap_or(0)).unwrap_or(0);
        if count == 0 {
            return Ok(());
        }
        let seq = fd_metadata.fdSeqNum.unwrap_or(crate::fds::NO_SEQ_NUM);
        let fds = self
            .stream
            .take_received_fds(count, seq)
            .map_err(ThriftError::Protocol)?;
        if let Some(handle) = &request.receive_fds {
            handle.record(fds);
        }
        Ok(())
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
            let initial = decode_response(metadata_bytes, binary)
                .map(|response| build_reply(&request, &response, assembled));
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
                let no_buffer = state.replenish.unbuffered();
                if no_buffer {
                    state.credits += 1;
                }
                let initial = decode_response(metadata_bytes, binary)
                    .map(|response| build_reply(&request, &response, assembled));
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
                // A stream with no chunks to start still needs one or
                // nothing would ever arrive. C++ asks for that starting
                // chunk when the caller starts reading, *after* the first
                // response. A server closes the connection over a REQUEST_N
                // that comes before it
                // (`ClientBufferedStream.h:233-236,376-379`,
                // `server/RocketStreamClientCallback.cpp:325-334`).
                if stays_open && no_buffer {
                    frame::encode_request_n(self.write.queue(), StreamId(stream), 1);
                }
                stays_open
            } else {
                debug_assert!(is_chunk);
                if flags.has_next() {
                    state.first_chunk_seen = true;
                    state.credits -= 1;
                    let chunk = decode_chunk_metadata(metadata_bytes, binary).map(|response| {
                        chunk_of(
                            &response,
                            assembled.buffer.freeze().slice(assembled.offset..),
                            protocol,
                        )
                    });
                    let ends = !matches!(chunk, Ok(StreamChunk::Reply(_)));
                    state.replenish.arrived(&chunk);
                    let _ = state.chunks.send(chunk);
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
        // C++ runs the chunk timer only while the server holds credit
        // (`RocketStreamServerCallbackWithChunkTimeout.cpp:46-65`)
        let deadline = match &request.outcome {
            Outcome::Stream(state) if state.credits > 0 => state.next_deadline(),
            Outcome::Stream(_) | Outcome::Unary(_) | Outcome::Sink(_) | Outcome::Bidi(_) => None,
        };
        request.deadline = self.arm(stream, deadline);
        self.in_flight.insert(stream, request);
    }

    fn on_error_frame(&mut self, body: BytesMut, view: frame::FrameView) -> Result<(), String> {
        let code = view.error_code.unwrap_or(ErrorCode(0));
        let data = body.freeze().slice(view.data_start..);
        if let Some(limit) = self.config.unary_response_limit
            && data.len() > limit.min(64 * 1024)
        {
            if view.stream.0 == 0 {
                return Err("connection Rocket error exceeds byte limit".into());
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
            return Err(format!(
                "connection rejected with {}: {}",
                code.name(),
                describe_rpc_error(&data)
            ));
        }
        let Some(request) = self.in_flight.remove(&view.stream.0) else {
            return Ok(());
        };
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
                        .map(|exception| StreamChunk::application(protocol, &exception)),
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
        self.health.spend();
        let error = ThriftError::Transport(TransportError::Closed(cause));
        for (_, request) in self.in_flight.drain() {
            match request.outcome {
                Outcome::Unary(reply) => {
                    let _ = reply.send(Err(error.clone()));
                }
                Outcome::Stream(mut state) => state.fail(error.clone()),
                Outcome::Sink(mut state) => state.fail(error.clone()),
                Outcome::Bidi(mut state) => state.fail(error.clone()),
            }
        }
        if let Some(mut commands) = self.commands.take() {
            commands.close();
            while let Ok(command) = commands.try_recv() {
                fail_command(command, error.clone());
            }
        }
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

fn chunk_bytes(chunk: &Result<StreamChunk, ThriftError>) -> usize {
    match chunk {
        Ok(StreamChunk::Reply(payload) | StreamChunk::DeclaredEx(payload)) => payload.len(),
        Ok(StreamChunk::ApplicationEx(_)) | Err(_) => 0,
    }
}

pub(crate) fn chunk_of(
    response: &StreamPayloadMetadata,
    payload: Bytes,
    protocol: ProtocolID,
) -> StreamChunk {
    let compression = response
        .compression
        .filter(|algorithm| *algorithm != CompressionAlgorithm::NONE);
    // C++ checks a chunk's checksum while unpacking it, as it does a first
    // response's, and a mismatch ends the stream (`RocketClient.cpp:620-625`).
    if let (None, Some(sent)) = (compression, &response.checksum)
        && let Some(exception) = checksum::verify(sent, &payload)
    {
        return StreamChunk::application(protocol, &exception);
    }
    let body = |chunk: fn(Bytes) -> StreamChunk| match compression {
        Some(algorithm) => compress::decompress(algorithm, payload).map_or_else(
            |exception| StreamChunk::application(protocol, &exception),
            chunk,
        ),
        None => chunk(payload),
    };
    match metadata::classify_stream(response) {
        metadata::StreamClassified::Reply => body(StreamChunk::Reply),
        // A declared exception is serialized into the payload as the matching
        // arm of the method's stream-error union, so it travels as an element
        // the generated client can decode.
        metadata::StreamClassified::DeclaredException => body(StreamChunk::DeclaredEx),
        // C++ raises an undeclared one as a `TApplicationException` of type
        // UNKNOWN carrying `what_utf8` (`GeneratedCodeHelper.h:1566-1568`).
        metadata::StreamClassified::ApplicationException => StreamChunk::application(
            protocol,
            &ApplicationException::new(
                ApplicationExceptionErrorCode::Unknown,
                metadata::stream_exception_message(response),
            ),
        ),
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
            code: code.name(),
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

fn describe_rpc_error(data: &Bytes) -> String {
    match metadata::decode::<ResponseRpcError>(data.clone(), false) {
        Ok(error) => error.what_utf8.unwrap_or_default(),
        Err(_) => String::from_utf8_lossy(data).into_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(target_bytes: usize, max_chunks: i32, initial_chunks: i32) -> MemoryCredits {
        MemoryCredits::new(
            MemoryBuffer {
                target_bytes,
                max_chunks,
            },
            initial_chunks,
        )
    }

    fn drain(credits: &mut MemoryCredits, chunk: usize, rounds: usize) -> (usize, u64) {
        let mut peak = 0;
        let mut granted = 0;
        for _ in 0..rounds {
            credits.arrived(chunk);
            granted += u64::from(credits.consumed(chunk).unwrap_or(0));
            peak = peak.max(credits.buffered + credits.outstanding.max(0) as usize * chunk);
        }
        (peak, granted)
    }

    #[test]
    fn the_credit_outstanding_is_worth_about_the_target() {
        let mut credits = policy(100_000, i32::MAX, 1);
        let (peak, granted) = drain(&mut credits, 1000, 500);
        assert_eq!(peak, 100_000, "a hundred chunks of a thousand bytes");
        assert!(granted >= 499, "the peer ran short of credit: {granted}");
    }

    #[test]
    fn bigger_chunks_earn_less_credit() {
        let mut credits = policy(100_000, i32::MAX, 1);
        drain(&mut credits, 1000, 10);
        let small = credits.outstanding;

        let mut credits = policy(100_000, i32::MAX, 1);
        drain(&mut credits, 10_000, 10);
        assert!(
            credits.outstanding * 10 <= small,
            "ten times the chunk earned {} against {small}",
            credits.outstanding
        );
    }

    #[test]
    fn the_chunk_ceiling_caps_the_credit() {
        let mut credits = policy(1 << 30, 4, 4);
        credits.arrived(10);
        assert_eq!(credits.consumed(10), Some(1));
        assert_eq!(credits.outstanding, 4);
    }

    #[test]
    fn a_target_smaller_than_a_credits_worth_still_replenishes() {
        let mut credits = policy(1000, 100, 1);
        let (_, granted) = drain(&mut credits, 100, 100);
        assert!(granted >= 99, "the peer ran short of credit: {granted}");
    }

    #[test]
    fn an_early_outlier_stops_counting_once_the_window_fills() {
        let mut credits = policy(1 << 20, i32::MAX, 1);
        credits.arrived(100_000);
        let after_outlier = credits.consumed(100_000).expect("credit");
        drain(&mut credits, 1000, ESTIMATION_WINDOW * 2);
        credits.arrived(1000);
        let settled = credits.consumed(1000).unwrap_or(0) + credits.outstanding.max(0) as u32;
        assert!(
            u64::from(settled) > u64::from(after_outlier) * 10,
            "{settled} credit outstanding against {after_outlier} while the outlier counted"
        );
    }

    impl SendFds for tokio::io::DuplexStream {
        fn poll_write_with_fds(
            &mut self,
            _context: &mut std::task::Context<'_>,
            _buffer: &[u8],
            _fds: &Arc<Vec<crate::fds::Fd>>,
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::task::Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "test stream has no descriptor transport",
            )))
        }
        fn claim_fd_seq(&mut self, _count: usize) -> Option<i64> {
            None
        }
        fn take_received_fds(
            &mut self,
            _count: usize,
            _sequence: i64,
        ) -> Result<Vec<crate::fds::Fd>, String> {
            Err("test stream has no descriptors".into())
        }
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
