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

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use bon::Builder;

use crate::compress::CompressionConfig;
use crate::response::FdHandle;
use crate::response::ResponseHandle;

/// Mirror C++ behavior. See `ChecksumPayloadSerializerStrategy.h:104-108`,
///
/// Response carries a checksum only when asked because the server echos the
/// algorithm the request named, see `ThriftRequest.h:188-191`. The
/// `ServerOnlyCrc32` option does not because it's not implemented and not
/// validated. See `HandlerCallbackBase.cpp:114-138`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Checksum {
    #[default]
    None,
    /// only checked by a server built with `ChecksumPayloadSerializerStrategy`
    Crc32,
    /// only checked by a server built with `ChecksumPayloadSerializerStrategy`
    Xxh3_64,
    /// fills `RequestRpcMetadata.crc32c` which stock servers verify by default,
    /// see `ThriftRocketServerHandler.cpp:706-731`
    ServerOnlyCrc32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Priority {
    HighImportant = 0,
    High = 1,
    Important = 2,
    Normal = 3,
    BestEffort = 4,
}

/// C++'s `BufferOptions::chunkSize` (`ClientStreamBridge.h:32`).
const DEFAULT_CHUNK_BUFFER_SIZE: i32 = 100;

#[derive(Clone, Copy, Debug)]
pub(crate) struct MemoryBuffer {
    pub(crate) target_bytes: usize,
    pub(crate) max_chunks: i32,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum StreamBuffer {
    Chunks(i32),
    Memory {
        initial_chunks: i32,
        buffer: MemoryBuffer,
    },
}

#[derive(Builder, Clone, Debug)]
#[builder(state_mod(vis = "pub"))]
pub struct RpcOptions {
    #[builder(field)]
    pub(crate) write_headers: BTreeMap<String, String>,
    #[builder(required, default, with = |timeout: Duration| nonzero(timeout))]
    pub(crate) timeout: Option<Duration>,
    #[builder(required, default, with = |timeout: Duration| nonzero(timeout))]
    pub(crate) chunk_timeout: Option<Duration>,
    #[builder(required, default, with = |timeout: Duration| nonzero(timeout))]
    pub(crate) queue_timeout: Option<Duration>,
    /// Reaches a peer only inside `frameworkMetadata`; inert on a plain C++
    /// `RocketClientChannel` too.
    #[builder(required, default, with = |timeout: Duration| nonzero(timeout))]
    pub(crate) overall_timeout: Option<Duration>,
    /// Same as [`RpcOptionsBuilder::overall_timeout`].
    #[builder(required, default, with = |timeout: Duration| nonzero(timeout))]
    pub(crate) processing_timeout: Option<Duration>,
    pub(crate) client_only_timeouts: Option<bool>,
    pub(crate) checksum: Option<Checksum>,
    pub(crate) priority: Option<Priority>,
    #[builder(setters(vis = ""))]
    pub(crate) stream_buffer: Option<StreamBuffer>,
    #[builder(required, default, with = |timeout: Duration| nonzero(timeout))]
    pub(crate) first_chunk_timeout: Option<Duration>,
    /// How many chunks must be consumed before more credit is asked for. Zero
    /// means the C++ default, which is half the buffer rounded up
    /// (`ClientBufferedStream.h:705-716`); anything larger than the buffer is
    /// clamped to it.
    #[builder(required, default, with = |threshold: i32| Some(threshold.max(0)))]
    pub(crate) buffer_replenish_threshold: Option<i32>,
    /// Recorded for API parity. C++ does put it on the wire, but only inside
    /// `frameworkMetadata` and only when the CLF runtime is `SIDECAR` (see
    /// `clientHooks.cpp:59-80`). To send it, build a `ThriftFrameworkMetadata`
    /// and hand it to [`RpcOptionsBuilder::framework_metadata`].
    #[builder(into)]
    pub(crate) routing_key: Option<String>,
    /// Same as [`RpcOptionsBuilder::routing_key`].
    #[builder(into)]
    pub(crate) shard_id: Option<String>,
    /// `RpcOptions::getLoggingContext()` does have C++ callers all on the
    /// ServiceRouter-side (see `ThriftDispatcher.cpp:523`, `Logger.cpp:3197`).
    #[builder(into)]
    pub(crate) logging_context: Option<String>,
    /// Compress this request's arguments, and ask for a compressed response.
    /// Overrides the channel-wide [`compression`], which is only consulted
    /// when a request sets none, same precedence as `HeaderChannel.cpp:68-70`.
    ///
    /// Rocket only. C++ has no per-request equivalent, because there the caller
    /// holds the `THeader` a request is built from and sets it there.
    ///
    /// [`compression`]: crate::NativeChannelBuilder::compression
    #[cfg_attr(not(feature = "compression"), builder(skip))]
    pub(crate) compression: Option<CompressionConfig>,
    /// Send these open file descriptors along with the request.
    ///
    /// `RpcOptions::setFdsToSend`. Supported only on Rocket over unix socket.
    /// Descriptors are `SCM_RIGHTS` ancillary data. Unsupported transports will
    /// fail before anything is sent.
    ///
    /// A stream, sink, or bidirectional stream sends them with its opening
    /// request, as C++ does. A sink's items carry none, C++ has no way to
    /// attach any to one either.
    ///
    /// Supports up to 253 on Linux and Android matching Linux kernel's
    /// `SCM_MAX_FD`. Any more and the write is refused with
    /// [`CodingError::TooManyFds`] before sending.
    ///
    /// Anything else the kernel refuses, such as more than macOS's 254 or
    /// Linux's `ETOOMANYREFS`, fails just this call with
    /// [`TransportError::FdsRefused`], since none of it was sent. Over TLS the
    /// request is already sealed into records by then, so the connection
    /// closes instead.
    ///
    /// The descriptors are shared rather than moved so they can be copied. They
    /// are closed with the last holder so if you need them afterwards keep your
    /// own clone.
    ///
    /// [`CodingError::TooManyFds`]: crate::CodingError::TooManyFds
    /// [`TransportError::FdsRefused`]: crate::TransportError::FdsRefused
    #[builder(
        required,
        default,
        with = |fds: Vec<crate::transport::fds::Fd>| (!fds.is_empty()).then(|| Arc::new(fds))
    )]
    pub(crate) fds_to_send: Option<Arc<Vec<crate::transport::fds::Fd>>>,
    /// Ask for the descriptors the *reply* carries, to be left on this handle.
    ///
    /// Unasked-for descriptors are closed as the reply is processed. C++ makes
    /// the same distinction, but with codegen rather than an option: only a
    /// method annotated `@cpp.GenerateDeprecatedHeaderClientMethods` hands the
    /// caller a `THeader` to read `fds` off.
    ///
    /// Where no descriptor can arrive, on a header or HTTP channel or rocket
    /// over TCP, the handle stays empty.
    ///
    /// Over TLS, descriptors from a C++ server close the connection under every
    /// call on it: the server writes the frame that carries them to the socket
    /// beneath TLS, unencrypted (`FdSocket.cpp:98-115`). C++ clients get past
    /// this by negotiating `StopTLS`, which this client does not support.
    ///
    /// A stream, sink, or bidirectional stream leaves its first response's
    /// descriptors here as it opens. Each item a stream yields then replaces
    /// them with its own, so take them between items, on the task polling the
    /// stream: whatever is left untaken closes when the next item is yielded,
    /// and a combinator that pulls several items before handing one over
    /// leaves only the last one's. C++ hands a chunk's descriptors over with
    /// the chunk (`toAsyncGeneratorWithHeader`). Neither reads any off a sink's
    /// final response or a bidirectional stream's items, which C++ servers
    /// never send.
    pub(crate) receive_fds: Option<FdHandle>,
    /// `RequestRpcMetadata.clientId`, field 18
    #[builder(into)]
    pub(crate) client_id: Option<String>,
    /// `RequestRpcMetadata.serviceTraceMeta`, field 19
    #[builder(into)]
    pub(crate) service_trace_meta: Option<String>,
    /// `RequestRpcMetadata.tenantId`, field 24
    #[builder(into)]
    pub(crate) tenant_id: Option<String>,
    /// `RequestRpcMetadata.frameworkMetadata`, field 20: a compact-serialized
    /// `ThriftFrameworkMetadata`
    /// (`configerator/structs/thrift/ThriftFrameworkMetadata.thrift:84`, Rust
    /// binding `//configerator/structs/thrift:thrift_framework_metadata-rust`).
    ///
    /// C++ fills this from `makeFrameworkMetadata`, a `THRIFT_PLUGGABLE_FUNC`
    /// that a client with no C++ runtime cannot invoke. Rather than pretend to
    /// run the hook, this hands the field over: serialize the struct yourself and
    /// pass the bytes.
    ///
    /// It is the only route to the five `ServiceRouter` values the hook would
    /// otherwise carry: `routingKey`, `shardId`, `loggingContext`,
    /// `processingTimeout`, `overallTimeout`, fields 5 to 9. Which is why the
    /// same-named setters on [`RpcOptionsBuilder`] cannot send anything by themselves.
    ///
    /// Bytes rather than the struct, so the thrift dependency and the `Baggage`
    /// tail aren't linked into every client by default.
    pub(crate) framework_metadata: Option<Vec<u8>>,
    /// Leave the response's metadata on this handle.
    ///
    /// C++ has no equivalent call because the caller already holds the
    /// `THeader` the response is unpacked into. The Rust `Transport::call` hands
    /// back only the payload buffer, so an options object that outlives the
    /// call is the one place left to put it.
    #[builder(name = observe_response)]
    pub(crate) response: Option<ResponseHandle>,
    #[builder(default, setters(vis = ""))]
    _headers_closed: (),
}

impl Default for RpcOptions {
    fn default() -> Self {
        RpcOptions::builder().build()
    }
}

impl<S: rpc_options_builder::State> RpcOptionsBuilder<S>
where
    S::HeadersClosed: rpc_options_builder::IsUnset,
{
    /// Adds a header to send with the request, replacing an earlier value
    /// for `key`, as C++ `RpcOptions::setWriteHeader` does
    /// (`RpcOptions.cpp:194-199`).
    pub fn write_header(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.write_headers.insert(key.into(), value.into());
        self
    }

    /// [`write_header`](Self::write_header) for each of `headers`.
    pub fn write_headers(
        mut self,
        headers: impl IntoIterator<Item = (impl Into<String>, impl Into<String>)>,
    ) -> Self {
        self.write_headers.extend(
            headers
                .into_iter()
                .map(|(key, value)| (key.into(), value.into())),
        );
        self
    }

    /// Makes the headers final, so that a helper handing out a builder decides
    /// what it carries: neither method above can be called after this.
    pub fn close_headers(self) -> RpcOptionsBuilder<rpc_options_builder::SetHeadersClosed<S>> {
        self.headers_closed(())
    }
}

impl<S: rpc_options_builder::State> RpcOptionsBuilder<S> {
    /// This is the `RSocket` `initialRequestN` on the `REQUEST_STREAM`, plus one.
    /// C++ adds "one extra credit for initial response" (see
    /// `RocketClient.cpp:1196-1199`).
    pub fn chunk_buffer_size(
        self,
        size: i32,
    ) -> RpcOptionsBuilder<rpc_options_builder::SetStreamBuffer<S>>
    where
        S::StreamBuffer: rpc_options_builder::IsUnset,
    {
        self.stream_buffer(StreamBuffer::Chunks(size.max(0)))
    }

    /// Throttle the peer by how many bytes of stream chunks are in hand rather
    /// than by how many chunks: it is kept roughly `target_bytes` ahead,
    /// starting with `initial_chunks` of credit and never running more than
    /// `max_chunks` ahead. Takes the place of [`Self::chunk_buffer_size`]:
    /// setting both is a mistake C++ `CHECK`s on, and here does not compile.
    ///
    /// The sizes are measured locally, from chunks as they arrive, because
    /// nothing on the wire reports them. `StreamPayloadMetadata` has no size
    /// field, and C++ measures locally for the same reason
    /// (`ClientBufferedStream.h:369-530`).
    ///
    /// # Panics
    /// If `target_bytes` is zero, or `initial_chunks` is outside
    /// `0..=max_chunks`.
    pub fn memory_buffer_size(
        self,
        target_bytes: usize,
        initial_chunks: i32,
        max_chunks: i32,
    ) -> RpcOptionsBuilder<rpc_options_builder::SetStreamBuffer<S>>
    where
        S::StreamBuffer: rpc_options_builder::IsUnset,
    {
        assert!(
            target_bytes > 0,
            "memory_buffer_size needs a target above zero"
        );
        assert!(
            (0..=max_chunks).contains(&initial_chunks),
            "memory_buffer_size needs 0 <= initial_chunks <= max_chunks"
        );
        self.stream_buffer(StreamBuffer::Memory {
            initial_chunks,
            buffer: MemoryBuffer {
                target_bytes,
                max_chunks,
            },
        })
    }
}

impl RpcOptions {
    fn stream_buffer(&self) -> StreamBuffer {
        self.stream_buffer
            .unwrap_or(StreamBuffer::Chunks(DEFAULT_CHUNK_BUFFER_SIZE))
    }

    pub(crate) fn chunk_buffer_size(&self) -> i32 {
        match self.stream_buffer() {
            StreamBuffer::Chunks(size) => size,
            StreamBuffer::Memory { initial_chunks, .. } => initial_chunks,
        }
    }

    pub(crate) fn memory_buffer(&self) -> Option<MemoryBuffer> {
        match self.stream_buffer() {
            StreamBuffer::Chunks(_) => None,
            StreamBuffer::Memory { buffer, .. } => Some(buffer),
        }
    }

    pub(crate) fn replenish_threshold(&self) -> i32 {
        let size = self.chunk_buffer_size();
        match self.buffer_replenish_threshold.unwrap_or(0) {
            0 => size - size / 2,
            threshold => threshold.min(size),
        }
    }

    #[must_use]
    pub fn write_headers(&self) -> &BTreeMap<String, String> {
        &self.write_headers
    }

    pub(crate) fn or(mut self, defaults: &RpcOptions) -> RpcOptions {
        for (key, value) in &defaults.write_headers {
            self.write_headers
                .entry(key.clone())
                .or_insert_with(|| value.clone());
        }
        RpcOptions {
            write_headers: self.write_headers,
            timeout: self.timeout.or(defaults.timeout),
            chunk_timeout: self.chunk_timeout.or(defaults.chunk_timeout),
            queue_timeout: self.queue_timeout.or(defaults.queue_timeout),
            overall_timeout: self.overall_timeout.or(defaults.overall_timeout),
            processing_timeout: self.processing_timeout.or(defaults.processing_timeout),
            client_only_timeouts: self.client_only_timeouts.or(defaults.client_only_timeouts),
            checksum: self.checksum.or(defaults.checksum),
            priority: self.priority.or(defaults.priority),
            stream_buffer: self.stream_buffer.or(defaults.stream_buffer),
            first_chunk_timeout: self.first_chunk_timeout.or(defaults.first_chunk_timeout),
            buffer_replenish_threshold: self
                .buffer_replenish_threshold
                .or(defaults.buffer_replenish_threshold),
            routing_key: self.routing_key.or_else(|| defaults.routing_key.clone()),
            shard_id: self.shard_id.or_else(|| defaults.shard_id.clone()),
            logging_context: self
                .logging_context
                .or_else(|| defaults.logging_context.clone()),
            compression: self.compression.or_else(|| defaults.compression.clone()),
            fds_to_send: self.fds_to_send,
            receive_fds: self.receive_fds,
            client_id: self.client_id.or_else(|| defaults.client_id.clone()),
            service_trace_meta: self
                .service_trace_meta
                .or_else(|| defaults.service_trace_meta.clone()),
            tenant_id: self.tenant_id.or_else(|| defaults.tenant_id.clone()),
            framework_metadata: self
                .framework_metadata
                .or_else(|| defaults.framework_metadata.clone()),
            response: self.response,
            _headers_closed: (),
        }
    }
}

fn nonzero(timeout: Duration) -> Option<Duration> {
    (!timeout.is_zero()).then_some(timeout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headers_add_up_and_a_repeated_key_replaces() {
        let options = RpcOptions::builder()
            .write_header("a", "1")
            .write_headers([("a", "2"), ("b", "2")])
            .write_header("b", "3")
            .build();
        assert_eq!(
            options.write_headers,
            BTreeMap::from([
                ("a".to_owned(), "2".to_owned()),
                ("b".to_owned(), "3".to_owned()),
            ])
        );
    }

    #[test]
    fn zero_timeout_means_unset() {
        let options = RpcOptions::builder().timeout(Duration::ZERO).build();
        assert_eq!(options.timeout, None);
        let options = RpcOptions::builder()
            .timeout(Duration::from_millis(250))
            .build();
        assert_eq!(options.timeout, Some(Duration::from_millis(250)));
    }

    #[test]
    fn a_negative_chunk_buffer_is_no_buffer() {
        let options = RpcOptions::builder().chunk_buffer_size(-5).build();
        assert_eq!(options.chunk_buffer_size(), 0);
        assert_eq!(
            options.replenish_threshold(),
            0,
            "a buffer of nothing asks for nothing back"
        );
    }

    #[test]
    fn a_request_keeps_what_it_set_and_takes_the_rest_from_the_channel() {
        let channel = RpcOptions::builder()
            .client_id("channel")
            .tenant_id("tenant")
            .checksum(Checksum::Crc32)
            .write_headers([("shared", "channel"), ("channel-only", "1")])
            .build();
        let merged = RpcOptions::builder()
            .client_id("request")
            .checksum(Checksum::None)
            .write_header("shared", "request")
            .build()
            .or(&channel);
        assert_eq!(merged.client_id.as_deref(), Some("request"));
        assert_eq!(merged.tenant_id.as_deref(), Some("tenant"));
        assert_eq!(
            merged.checksum,
            Some(Checksum::None),
            "a request that asked for the default still asked"
        );
        assert_eq!(
            merged.write_headers,
            BTreeMap::from([
                ("channel-only".to_owned(), "1".to_owned()),
                ("shared".to_owned(), "request".to_owned()),
            ])
        );
    }

    #[test]
    fn write_headers_are_ordered_and_deduplicated() {
        let options = RpcOptions::builder()
            .write_headers([("b", "2"), ("a", "1"), ("a", "3")])
            .build();
        assert_eq!(
            options
                .write_headers()
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect::<Vec<_>>(),
            vec![("a", "3"), ("b", "2")]
        );
    }
}
