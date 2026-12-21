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
use std::io::Cursor;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use fbthrift::ApplicationException;
use fbthrift::ApplicationExceptionErrorCode;
use fbthrift::ClientStreamElement;
use fbthrift::ProtocolID;
use rpc_metadata::CompressionAlgorithm;
use rpc_metadata::StreamPayloadMetadata;
use tokio::sync::mpsc;

use crate::channel::ChannelInner;
use crate::checksum;
use crate::compress;
use crate::envelope;
use crate::error::ChunkDeadline;
use crate::error::ThriftError;
use crate::error::TransportError;
use crate::response::FdHandle;
use crate::rpc_options::MemoryBuffer;
use crate::transport::fds::Fd;
#[cfg(feature = "http")]
use crate::transport::http::stream::Control as HttpControl;
use crate::transport::rocket::connection::Command;
use crate::transport::rocket::connection::Connection;
use crate::transport::rocket::metadata;

// See `ClientBufferedStream.h:722`. enough bytes consumed replenishes credit
const REQUEST_CREDIT_PAYLOAD_SIZE: usize = 16384;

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

pub(crate) struct Arrived {
    pub(crate) chunk: Result<StreamChunk, ThriftError>,
    pub(crate) fds: Vec<Fd>,
}

impl From<Result<StreamChunk, ThriftError>> for Arrived {
    fn from(chunk: Result<StreamChunk, ThriftError>) -> Self {
        Arrived {
            chunk,
            fds: Vec::new(),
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

    fn unbuffered(&self) -> bool {
        self.chunk_buffer_size == 0
    }

    fn arrived(&mut self, chunk: &Result<StreamChunk, ThriftError>) {
        if let Some(memory) = &mut self.memory {
            memory.arrived(chunk_bytes(chunk));
        }
    }

    fn consumed(&mut self, bytes: usize) -> Option<u32> {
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

/// mirrors the chunk timer of `RocketStreamServerCallbackWithChunkTimeout` and
/// `HTTPStreamCallbackImpl`, which runs only while the server holds credit
pub(crate) struct ChunkClock {
    credits: i64,
    chunk_timeout: Option<Duration>,
    first_chunk_timeout: Option<Duration>,
    first_chunk_received: bool,
}

impl ChunkClock {
    pub(crate) fn new(
        chunk_buffer_size: i32,
        chunk_timeout: Option<Duration>,
        first_chunk_timeout: Option<Duration>,
    ) -> Self {
        ChunkClock {
            credits: i64::from(chunk_buffer_size.max(0)),
            chunk_timeout,
            // C++ takes the chunk timeout for a first chunk with none of its
            // own, before it compares the two
            // (`RocketStreamServerCallbackWithChunkTimeout.h:46-49`)
            first_chunk_timeout: first_chunk_timeout.or(chunk_timeout),
            first_chunk_received: false,
        }
    }

    pub(crate) fn has_credit(&self) -> bool {
        self.credits > 0
    }

    /// `onStreamRequestN`
    pub(crate) fn granted(&mut self, credits: u32) {
        self.credits += i64::from(credits);
    }

    /// `onStreamPayload`
    pub(crate) fn item(&mut self) {
        self.first_chunk_received = true;
        self.credits -= 1;
    }

    /// `activeTimeout`
    fn active_timeout(&self) -> Option<Duration> {
        if self.first_chunk_received {
            self.chunk_timeout
        } else {
            self.first_chunk_timeout
        }
    }

    pub(crate) fn armed(&self) -> Option<Duration> {
        self.active_timeout().filter(|_| self.has_credit())
    }

    /// `RocketStreamServerCallbackWithChunkTimeout::timeoutExpired` names the
    /// two deadlines apart only when they actually differ.
    pub(crate) fn expired(&self) -> TransportError {
        let deadline =
            if !self.first_chunk_received && self.first_chunk_timeout != self.chunk_timeout {
                ChunkDeadline::FirstChunk
            } else {
                ChunkDeadline::Chunk
            };
        TransportError::StreamTimeout {
            deadline,
            after: self.active_timeout().unwrap_or_default(),
        }
    }
}

pub(crate) enum StreamControl {
    Rocket {
        connection: Connection,
        stream_id: u32,
    },
    #[cfg(feature = "http")]
    Http(mpsc::UnboundedSender<HttpControl>),
}

impl StreamControl {
    /// `StreamServerCallback::onStreamRequestN`
    fn request_n(&self, credits: u32) {
        match self {
            StreamControl::Rocket {
                connection,
                stream_id,
            } => {
                let _ = connection.send(Command::RequestN {
                    stream: *stream_id,
                    credits,
                });
            }
            #[cfg(feature = "http")]
            StreamControl::Http(control) => {
                let _ = control.send(HttpControl::RequestN(credits));
            }
        }
    }

    fn cancel(&self) {
        match self {
            StreamControl::Rocket {
                connection,
                stream_id,
            } => {
                let _ = connection.send(Command::Cancel(*stream_id));
            }
            #[cfg(feature = "http")]
            StreamControl::Http(control) => {
                let _ = control.send(HttpControl::Cancel);
            }
        }
    }
}

// See C++ `ClientBufferedStream.h:243-249`
pub(crate) struct ChunkStream {
    chunks: mpsc::UnboundedReceiver<Arrived>,
    queue: VecDeque<Arrived>,
    fds: Option<FdHandle>,
    control: StreamControl,
    replenish: Replenish,
    started: bool,
    live: bool,
    taken: Option<usize>,
    _channel: Arc<ChannelInner>,
}

impl ChunkStream {
    pub(crate) fn new(
        chunks: mpsc::UnboundedReceiver<Arrived>,
        control: StreamControl,
        replenish: Replenish,
        channel: Arc<ChannelInner>,
    ) -> Self {
        ChunkStream {
            chunks,
            queue: VecDeque::new(),
            fds: None,
            control,
            replenish,
            started: false,
            live: true,
            taken: None,
            _channel: channel,
        }
    }

    pub(crate) fn receiving_fds(mut self, fds: Option<FdHandle>) -> Self {
        self.fds = fds;
        self
    }
}

impl futures::Stream for ChunkStream {
    type Item = anyhow::Result<ClientStreamElement<Cursor<Bytes>>>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        let this = &mut *self;
        // C++ asks for an unbuffered stream's first chunk once the caller
        // starts reading (`ClientBufferedStream.h:256-259,414-415`), so after
        // the first response: a server closes the connection over a REQUEST_N
        // that comes before it (`server/RocketStreamClientCallback.cpp:325-334`)
        if !this.started {
            this.started = true;
            if this.replenish.unbuffered() {
                this.control.request_n(1);
            }
        }
        // C++ counts a chunk as consumed and asks for more credit only
        // after the caller asks for the next one. `updateCredits()` runs after
        // the `co_yield` (`ClientBufferedStream.h:362-364`).
        if let Some(bytes) = this.taken.take()
            && let Some(credits) = this.replenish.consumed(bytes)
        {
            this.control.request_n(credits);
        }
        let next = if let Some(next) = this.queue.pop_front() {
            next
        } else {
            let Some(next) = std::task::ready!(this.chunks.poll_recv(cx)) else {
                this.live = false;
                return std::task::Poll::Ready(None);
            };
            // C++ takes every chunk that has arrived once it runs dry, and
            // counts them as buffered then (`ClientBufferedStream.h:505-521`)
            while let Ok(queued) = this.chunks.try_recv() {
                this.queue.push_back(queued);
            }
            this.replenish.arrived(&next.chunk);
            for queued in &this.queue {
                this.replenish.arrived(&queued.chunk);
            }
            next
        };
        let Arrived { chunk, fds } = next;
        if let Some(handle) = &this.fds {
            handle.record(fds);
        }
        let (element, bytes) = match chunk {
            Ok(StreamChunk::Reply(payload)) => {
                let bytes = payload.len();
                (ClientStreamElement::Reply(Cursor::new(payload)), bytes)
            }
            Ok(StreamChunk::DeclaredEx(payload)) => {
                let bytes = payload.len();
                (ClientStreamElement::DeclaredEx(Cursor::new(payload)), bytes)
            }
            Ok(StreamChunk::ApplicationEx(payload)) => {
                this.live = false;
                return std::task::Poll::Ready(Some(Ok(ClientStreamElement::ApplicationEx(
                    Cursor::new(payload),
                ))));
            }
            Err(error) => {
                this.live = false;
                return std::task::Poll::Ready(Some(Err(error.into())));
            }
        };
        this.taken = Some(bytes);
        std::task::Poll::Ready(Some(Ok(element)))
    }
}

impl Drop for ChunkStream {
    fn drop(&mut self) {
        if self.live {
            // A stream the caller walked away from is canceled, see
            // `RocketClient.cpp:1373-1388`
            self.control.cancel();
        }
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
}
