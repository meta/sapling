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

use std::collections::VecDeque;
use std::pin::Pin;
use std::time::Duration;

use bytes::Bytes;
use bytes::BytesMut;
use fbthrift::ProtocolID;
use h2::Reason;
use h2::RecvStream;
use h2::SendStream;
use h2::client::ResponseFuture;
use http::HeaderMap;
use http::Response;
use http::StatusCode;
use rpc_metadata::StreamPayloadMetadata;
use tokio::sync::mpsc;
use tokio::sync::oneshot;

use crate::error::ChunkDeadline;
use crate::error::CorruptedStream;
use crate::error::ThriftError;
use crate::error::TransportError;
use crate::http::connection::failed;
use crate::http::framing;
use crate::http::framing::Frame;
use crate::http::framing::FrameType;
use crate::http::message;
use crate::io::Failure;
use crate::response::ResponseHandle;
use crate::rocket::connection::Replenish;
use crate::rocket::connection::StreamChunk;
use crate::rocket::connection::chunk_of;
use crate::rocket::metadata;
use crate::rocket::metadata::StreamClassified;
use crate::rpc_options::RpcOptions;
use crate::runtime;
use crate::runtime::Instant;
use crate::runtime::Sleep;

/// mirrors `kResponseEndTimeout`
const RESPONSE_END_TIMEOUT: Duration = Duration::from_secs(1);

pub(crate) struct StreamOpened {
    pub(crate) initial: Bytes,
    pub(crate) chunks: mpsc::UnboundedReceiver<Result<StreamChunk, ThriftError>>,
    pub(crate) control: mpsc::UnboundedSender<Control>,
}

#[derive(Clone, Copy)]
pub(crate) enum Control {
    Consumed(usize),
    Cancel,
}

pub(crate) struct Call {
    pub(crate) response: ResponseFuture,
    pub(crate) body: SendStream<Bytes>,
    pub(crate) failure: Failure,
    pub(crate) protocol: ProtocolID,
    pub(crate) timeout: Option<Duration>,
    pub(crate) options: RpcOptions,
    pub(crate) observe: Option<ResponseHandle>,
    pub(crate) open: oneshot::Sender<Result<StreamOpened, ThriftError>>,
}

struct Opening {
    open: oneshot::Sender<Result<StreamOpened, ThriftError>>,
    chunks: mpsc::UnboundedReceiver<Result<StreamChunk, ThriftError>>,
    control: mpsc::UnboundedSender<Control>,
}

enum Phase {
    Opening(Opening),
    Streaming,
    Closing,
    Ended,
}

#[derive(Clone, Copy)]
enum Answer {
    Frames,
    Single(StatusCode),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Timer {
    FirstResponse(Duration),
    Chunk,
    ResponseEnd,
}

#[derive(Clone, Copy)]
enum Ending {
    Reset,
    Graceful,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Progress {
    Item,
    Other,
}

/// mirrors `HTTPStreamCallbackImpl`
struct Receiver {
    request: Option<SendStream<Bytes>>,
    body: Option<RecvStream>,
    failure: Failure,
    protocol: ProtocolID,
    observe: Option<ResponseHandle>,
    phase: Phase,
    answer: Option<Answer>,
    headers: HeaderMap,
    buffer: BytesMut,
    pending: VecDeque<Frame>,
    chunks: Option<mpsc::UnboundedSender<Result<StreamChunk, ThriftError>>>,
    control: Option<mpsc::UnboundedReceiver<Control>>,
    credits: i64,
    replenish: Replenish,
    chunk_timeout: Option<Duration>,
    first_chunk_timeout: Option<Duration>,
    next: ChunkDeadline,
    timer: Pin<Box<Sleep>>,
    armed: Option<Timer>,
}

pub(crate) async fn receive(call: Call) {
    let Call {
        response,
        body,
        failure,
        protocol,
        timeout,
        options,
        observe,
        open,
    } = call;
    let (chunks, chunks_receiver) = mpsc::unbounded_channel();
    let (controller, control) = mpsc::unbounded_channel();
    let mut receiver = Receiver {
        request: Some(body),
        body: None,
        failure,
        protocol,
        observe,
        phase: Phase::Opening(Opening {
            open,
            chunks: chunks_receiver,
            control: controller,
        }),
        answer: None,
        headers: HeaderMap::new(),
        buffer: BytesMut::new(),
        pending: VecDeque::new(),
        chunks: Some(chunks),
        control: Some(control),
        credits: i64::from(options.chunk_buffer_size().max(0)),
        replenish: Replenish::new(
            options.chunk_buffer_size(),
            options.replenish_threshold(),
            options.memory_buffer(),
        ),
        chunk_timeout: options.chunk_timeout,
        first_chunk_timeout: options.first_chunk_timeout.or(options.chunk_timeout),
        next: ChunkDeadline::FirstChunk,
        timer: Box::pin(runtime::sleep(Duration::ZERO)),
        armed: None,
    };
    if let Some(waited) = timeout {
        receiver.arm(Timer::FirstResponse(waited), waited);
    }
    let response = tokio::select! {
        response = response => response,
        () = &mut receiver.timer, if receiver.armed.is_some() => return receiver.on_timer(),
    };
    receiver.on_response(response);
    receiver.run().await;
}

async fn next_data(body: &mut Option<RecvStream>) -> Option<Result<Bytes, h2::Error>> {
    match body {
        Some(body) => body.data().await,
        None => std::future::pending().await,
    }
}

async fn next_control(control: &mut Option<mpsc::UnboundedReceiver<Control>>) -> Option<Control> {
    match control {
        Some(control) => control.recv().await,
        None => std::future::pending().await,
    }
}

/// `corrupted`
fn corrupted(error: CorruptedStream) -> ThriftError {
    ThriftError::Transport(TransportError::CorruptedStream(error))
}

/// C++ reads a frame's metadata with no checksum check, which only its Rocket
/// unpack makes (`HTTPStreamFraming.cpp:113-120`)
fn unverified(mut metadata: StreamPayloadMetadata) -> StreamPayloadMetadata {
    metadata.checksum = None;
    metadata
}

/// An ERROR frame is `EncodedStreamError`, whose metadata C++ requires to name
/// an exception (`GeneratedCodeHelper.h:1634-1641`)
fn stream_error(
    metadata: StreamPayloadMetadata,
    payload: Bytes,
    protocol: ProtocolID,
) -> Result<StreamChunk, ThriftError> {
    match metadata::classify_stream(&metadata) {
        StreamClassified::Reply => Err(ThriftError::Protocol(
            "stream ERROR frame without exception metadata".to_owned(),
        )),
        StreamClassified::DeclaredException | StreamClassified::ApplicationException => {
            Ok(chunk_of(&unverified(metadata), payload, protocol))
        }
    }
}

impl Receiver {
    async fn run(mut self) {
        while !matches!(self.phase, Phase::Ended) || self.request.is_some() {
            tokio::select! {
                data = next_data(&mut self.body), if self.reading() => self.on_data(data),
                control = next_control(&mut self.control), if self.control.is_some() => {
                    self.on_control(control);
                }
                () = &mut self.timer, if self.armed.is_some() => self.on_timer(),
                else => break,
            }
        }
    }

    /// `updateIngress` (`HTTPStreamCallback.cpp:256-268`)
    fn reading(&self) -> bool {
        self.body.is_some() && (matches!(self.phase, Phase::Ended) || self.pending.is_empty())
    }

    fn arm(&mut self, timer: Timer, after: Duration) {
        self.timer.as_mut().reset(Instant::now() + after);
        self.armed = Some(timer);
    }

    fn on_response(&mut self, response: Result<Response<RecvStream>, h2::Error>) {
        match response {
            Ok(response) => {
                let (parts, body) = response.into_parts();
                self.answer = Some(
                    if parts.status.is_success() && framing::streams(&parts.headers) {
                        Answer::Frames
                    } else {
                        Answer::Single(parts.status)
                    },
                );
                self.headers = parts.headers;
                self.body = Some(body);
            }
            Err(error) => self.on_error(&error),
        }
    }

    fn on_data(&mut self, data: Option<Result<Bytes, h2::Error>>) {
        let data = match data {
            Some(Ok(data)) => data,
            Some(Err(error)) => return self.on_error(&error),
            None => return self.on_eom(),
        };
        if let Some(body) = &mut self.body
            && let Err(error) = body.flow_control().release_capacity(data.len())
        {
            return self.on_error(&error);
        }
        if !matches!(self.phase, Phase::Ended) {
            self.buffer.extend_from_slice(&data);
            if matches!(self.answer, Some(Answer::Frames)) {
                self.read_frames();
            }
        }
    }

    /// `onEOM`
    fn on_eom(&mut self) {
        self.closed();
        if matches!(self.phase, Phase::Closing | Phase::Ended) {
            return;
        }
        match self.answer {
            Some(Answer::Single(status)) => self.on_single_response(status),
            Some(Answer::Frames) => self.fail(
                ThriftError::Transport(TransportError::StreamEndedEarly),
                Ending::Graceful,
            ),
            None => {}
        }
    }

    /// `onError`. After the stream's last frame its outcome is decided: the
    /// frames still waiting for credits are delivered as the client reads
    /// (`HTTPStreamCallback.cpp:132-134`).
    fn on_error(&mut self, error: &h2::Error) {
        let error = failed(error, &self.failure);
        self.closed();
        if !matches!(self.phase, Phase::Closing) {
            self.fail(error, Ending::Graceful);
        }
    }

    fn on_timer(&mut self) {
        match self.armed.take() {
            Some(Timer::FirstResponse(waited)) => self.fail(
                ThriftError::Transport(TransportError::Timeout(waited)),
                Ending::Reset,
            ),
            Some(Timer::Chunk) => self.on_chunk_timeout(),
            Some(Timer::ResponseEnd) => self.reset(),
            None => {}
        }
    }

    fn on_control(&mut self, control: Option<Control>) {
        match control {
            Some(Control::Consumed(bytes)) => {
                if let Some(credits) = self.replenish.consumed(bytes) {
                    self.credits += i64::from(credits);
                    self.deliver();
                }
            }
            Some(Control::Cancel) => self.cancel(),
            None => {
                self.control = None;
                self.cancel();
            }
        }
    }

    /// `onStreamCancel`, which C++'s bridge never calls once the stream has
    /// ended (`ClientStreamBridge.cpp:125-129`)
    fn cancel(&mut self) {
        if !matches!(self.phase, Phase::Ended) {
            self.end(Ending::Reset);
        }
    }

    /// `readFrames`
    fn read_frames(&mut self) {
        loop {
            let frame = match framing::pop_frame(&mut self.buffer) {
                Ok(Some(frame)) => frame,
                Ok(None) => break,
                Err(error) => return self.fail(corrupted(error), Ending::Reset),
            };
            match self.phase {
                Phase::Opening(_) if frame.kind == FrameType::FirstResponse => {
                    if !self.deliver_first_response(frame.body) {
                        return;
                    }
                }
                Phase::Opening(_) => {
                    return self.fail(corrupted(CorruptedStream::NoFirstResponse), Ending::Reset);
                }
                Phase::Streaming if frame.kind != FrameType::FirstResponse => {
                    if frame.kind.terminal() {
                        self.phase = Phase::Closing;
                    }
                    self.pending.push_back(frame);
                }
                Phase::Streaming | Phase::Closing | Phase::Ended => {
                    return self.fail(corrupted(CorruptedStream::UnexpectedFrame), Ending::Reset);
                }
            }
        }
        self.deliver();
    }

    /// `deliverFirstResponse`
    fn deliver_first_response(&mut self, initial: Bytes) -> bool {
        let opening = match std::mem::replace(&mut self.phase, Phase::Streaming) {
            Phase::Opening(opening) => opening,
            other => {
                self.phase = other;
                return false;
            }
        };
        self.armed = None;
        if let Some(observe) = &self.observe {
            observe.record_headers(message::read_headers(&self.headers));
        }
        let opened = StreamOpened {
            initial,
            chunks: opening.chunks,
            control: opening.control,
        };
        // The caller gave up. C++ drops the response and its bridge cancels the
        // stream (`FutureRequest.h:462`, `ClientStreamBridge.cpp:36-39`).
        if opening.open.send(Ok(opened)).is_err() {
            self.end(Ending::Reset);
            return false;
        }
        // A stream with no buffer takes its one chunk as it opens, as Rocket
        // does; C++ asks for it once the caller reads
        // (`ClientBufferedStream.h:256-259`).
        if self.replenish.unbuffered() {
            self.credits += 1;
        }
        self.update_chunk_timeout(Progress::Other);
        true
    }

    /// `onSingleResponse`
    fn on_single_response(&mut self, status: StatusCode) {
        match message::reply(status, self.buffer.split().freeze()) {
            Ok(initial) => {
                if self.deliver_first_response(initial) {
                    self.end(Ending::Graceful);
                }
            }
            Err(error) => self.fail(error, Ending::Graceful),
        }
    }

    /// `deliver`
    fn deliver(&mut self) {
        while !matches!(self.phase, Phase::Ended)
            && self
                .pending
                .front()
                .is_some_and(|frame| frame.kind != FrameType::Payload || self.credits > 0)
        {
            if let Some(frame) = self.pending.pop_front() {
                self.dispatch(frame);
            }
        }
        self.update_chunk_timeout(Progress::Other);
    }

    /// `dispatch`
    fn dispatch(&mut self, frame: Frame) {
        match frame.kind {
            FrameType::Payload => match framing::decode_payload(frame.body) {
                Ok((metadata, payload)) => {
                    let chunk = Ok(chunk_of(&unverified(metadata), payload, self.protocol));
                    self.credits -= 1;
                    self.next = ChunkDeadline::Chunk;
                    self.update_chunk_timeout(Progress::Item);
                    self.replenish.arrived(&chunk);
                    self.send(chunk);
                }
                Err(error) => self.fail(error, Ending::Reset),
            },
            FrameType::Complete => self.end(Ending::Graceful),
            FrameType::Error => match framing::decode_payload(frame.body) {
                Ok((metadata, payload)) => {
                    let chunk = stream_error(metadata, payload, self.protocol);
                    self.end_with(chunk);
                }
                Err(error) => self.fail(error, Ending::Reset),
            },
            FrameType::RpcError => {
                let chunk = framing::decode_rpc_error(frame.body).map(|error| {
                    StreamChunk::application(
                        self.protocol,
                        &metadata::classify_stream_error(&error),
                    )
                });
                self.end_with(chunk);
            }
            FrameType::Headers => {
                if let Err(error) = framing::decode_headers(frame.body) {
                    self.fail(error, Ending::Reset);
                }
            }
            FrameType::FirstResponse | FrameType::Unknown(_) => {
                self.fail(corrupted(CorruptedStream::UnknownFrame), Ending::Reset);
            }
        }
    }

    fn send(&mut self, chunk: Result<StreamChunk, ThriftError>) {
        if self
            .chunks
            .as_ref()
            .is_none_or(|chunks| chunks.send(chunk).is_err())
        {
            self.cancel();
        }
    }

    fn end_with(&mut self, chunk: Result<StreamChunk, ThriftError>) {
        let chunks = self.chunks.take();
        self.end(Ending::Graceful);
        if let Some(chunks) = chunks {
            let _ = chunks.send(chunk);
        }
    }

    fn chunk_deadline(&self) -> Option<Duration> {
        match self.next {
            ChunkDeadline::FirstChunk => self.first_chunk_timeout,
            ChunkDeadline::Chunk => self.chunk_timeout,
        }
    }

    /// `updateChunkTimeout`
    fn update_chunk_timeout(&mut self, progress: Progress) {
        let open = matches!(self.phase, Phase::Streaming | Phase::Closing);
        match self.chunk_deadline() {
            Some(timeout) if open && self.credits > 0 => {
                if progress == Progress::Item || self.armed != Some(Timer::Chunk) {
                    self.arm(Timer::Chunk, timeout);
                }
            }
            _ => {
                if self.armed == Some(Timer::Chunk) {
                    self.armed = None;
                }
            }
        }
    }

    /// `onChunkTimeout`
    fn on_chunk_timeout(&mut self) {
        let deadline = if self.next == ChunkDeadline::FirstChunk
            && self.first_chunk_timeout != self.chunk_timeout
        {
            ChunkDeadline::FirstChunk
        } else {
            ChunkDeadline::Chunk
        };
        let after = self.chunk_deadline().unwrap_or_default();
        self.fail(
            ThriftError::Transport(TransportError::StreamTimeout { deadline, after }),
            Ending::Reset,
        );
    }

    /// `fail`
    fn fail(&mut self, error: ThriftError, ending: Ending) {
        let chunks = self.chunks.take();
        match std::mem::replace(&mut self.phase, Phase::Ended) {
            Phase::Ended => {}
            Phase::Opening(opening) => {
                self.end(ending);
                let _ = opening.open.send(Err(error));
            }
            Phase::Streaming | Phase::Closing => {
                self.end(ending);
                if let Some(chunks) = chunks {
                    let _ = chunks.send(Err(error));
                }
            }
        }
    }

    /// `end`
    fn end(&mut self, ending: Ending) {
        self.phase = Phase::Ended;
        self.pending.clear();
        self.chunks = None;
        self.armed = None;
        if self.request.is_none() {
            return;
        }
        match ending {
            Ending::Reset => self.reset(),
            Ending::Graceful => self.arm(Timer::ResponseEnd, RESPONSE_END_TIMEOUT),
        }
    }

    fn reset(&mut self) {
        if let Some(mut request) = self.request.take() {
            request.send_reset(Reason::CANCEL);
        }
        self.body = None;
    }

    fn closed(&mut self) {
        self.request = None;
        self.body = None;
    }
}
