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
use std::convert::Infallible;
use std::ffi::CStr;
use std::io::Cursor;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use bytes::Bytes;
use bytes::BytesMut;
use fbthrift::BidiReply;
use fbthrift::ClientStreamElement;
use fbthrift::Framing;
use fbthrift::MessageType;
use fbthrift::NonthrowingFunctionError;
use fbthrift::ProtocolID;
use fbthrift::SinkReply;
use fbthrift::Transport;
use futures::FutureExt;
use futures::StreamExt;
use futures::future::BoxFuture;
use futures::stream::BoxStream;
use rpc_metadata::RpcKind;
use tokio::sync::mpsc;
use tokio::sync::oneshot;

use crate::compress;
use crate::compress::CompressionConfig;
use crate::compress::Negotiated;
use crate::envelope;
use crate::error::CloseCause;
use crate::error::CodingError;
use crate::error::RocketCall;
use crate::error::ThriftError;
use crate::error::TransportError;
use crate::header::connection::Connection as HeaderConnection;
use crate::header::connection::UnaryRequest as HeaderRequest;
#[cfg(feature = "http")]
use crate::http::connection::Command as HttpCommand;
#[cfg(feature = "http")]
use crate::http::connection::Connection as HttpConnection;
#[cfg(feature = "http")]
use crate::http::connection::StreamRequest as HttpStreamRequest;
#[cfg(feature = "http")]
use crate::http::connection::UnaryRequest as HttpRequest;
#[cfg(feature = "http")]
use crate::http::stream::Control as HttpControl;
#[cfg(feature = "http")]
use crate::http::stream::StreamOpened as HttpStreamOpened;
use crate::interaction::Interaction;
use crate::rocket::connection::BidiOpened;
use crate::rocket::connection::BidiRequest;
use crate::rocket::connection::Command;
use crate::rocket::connection::Connection;
use crate::rocket::connection::NEVER_CALLED_SINK;
use crate::rocket::connection::RequestMetadata;
use crate::rocket::connection::SinkFinal;
use crate::rocket::connection::SinkOpened;
use crate::rocket::connection::SinkRequest;
use crate::rocket::connection::StreamChunk;
use crate::rocket::connection::StreamOpened;
use crate::rocket::connection::StreamRequest;
use crate::rocket::connection::UnaryRequest;
use crate::rocket::metadata;
use crate::rocket::metadata::RequestSpec;
use crate::rpc_options::RpcOptions;
use crate::tls::ClientAuth;
use crate::tls::HandshakeHandle;
use crate::tls::HandshakeObservation;

#[derive(Clone)]
pub struct NativeChannel<I = Infallible, K: ChannelKind<I> = Plain> {
    inner: Arc<ChannelInner>,
    observed: K::Handle,
}

/// Whether a channel records who answers its handshakes: [`Plain`] or
/// [`Observed`].
pub trait ChannelKind<I> {
    /// What the channel keeps to report its handshakes with.
    type Handle: Clone + Send + Sync + 'static;
}

/// A channel from
/// [`NativeChannelBuilder::build_channel`](crate::NativeChannelBuilder::build_channel),
/// which records nothing of its handshakes.
#[derive(Clone, Copy, Debug)]
pub enum Plain {}

impl<I> ChannelKind<I> for Plain {
    type Handle = ();
}

/// A channel from
/// [`NativeChannelBuilder::build_channel_observing`](crate::NativeChannelBuilder::build_channel_observing),
/// which reports who answers its handshakes.
#[derive(Clone, Copy, Debug)]
pub enum Observed {}

impl<I: Clone + Send + 'static> ChannelKind<I> for Observed {
    type Handle = HandshakeHandle<I>;
}

/// The connections a channel dials and the protocol it speaks
pub(crate) enum Peer {
    Rocket(Vec<Connection>),
    Header(Vec<HeaderConnection>),
    #[cfg(feature = "http")]
    Http(Vec<HttpConnection>),
}

impl Peer {
    fn len(&self) -> usize {
        match self {
            Peer::Rocket(connections) => connections.len(),
            Peer::Header(connections) => connections.len(),
            #[cfg(feature = "http")]
            Peer::Http(connections) => connections.len(),
        }
    }

    fn good(&self) -> bool {
        match self {
            Peer::Rocket(connections) => connections.iter().all(Connection::good),
            Peer::Header(connections) => connections.iter().all(HeaderConnection::good),
            #[cfg(feature = "http")]
            Peer::Http(connections) => connections.iter().all(HttpConnection::good),
        }
    }

    fn lacking(&self) -> Option<&'static str> {
        match self {
            Peer::Rocket(_) => None,
            Peer::Header(_) => Some("header"),
            #[cfg(feature = "http")]
            Peer::Http(_) => Some("HTTP"),
        }
    }
}

pub(crate) struct ChannelInner {
    pub(crate) peer: Peer,
    pub(crate) cursor: AtomicUsize,
    pub(crate) protocol: ProtocolID,
    pub(crate) metadata_binary: bool,
    pub(crate) recv_timeout: Option<Duration>,
    pub(crate) persistent_headers: BTreeMap<String, String>,
    pub(crate) compression: Option<CompressionConfig>,
    pub(crate) defaults: RpcOptions,
    pub(crate) interaction: Option<Interaction>,
}

/// Compress the arguments, once the metadata that announces it has been built.
/// The checksum in there covers the payload before compression, see
/// (`ChecksumPayloadSerializerStrategy.h:104-108`).
fn compress_data(compression: Option<&Negotiated>, data: Bytes) -> Result<Bytes, ThriftError> {
    match compression.and_then(|it| it.algorithm) {
        Some(algorithm) => compress::compress(algorithm, data),
        None => Ok(data),
    }
}

impl<I> NativeChannel<I> {
    pub(crate) fn new(inner: ChannelInner) -> Self {
        NativeChannel {
            inner: Arc::new(inner),
            observed: (),
        }
    }

    pub(crate) fn observed(self, handshake: HandshakeHandle<I>) -> NativeChannel<I, Observed>
    where
        I: Clone + Send + 'static,
    {
        NativeChannel {
            inner: self.inner,
            observed: handshake,
        }
    }
}

impl<I, K: ChannelKind<I>> NativeChannel<I, K> {
    #[must_use]
    pub fn protocol_id(&self) -> ProtocolID {
        self.inner.protocol
    }

    /// Whether every connection this channel holds can still carry a request,
    /// which is what C++ answers through `ClientChannel::good()`.
    ///
    /// True for a channel that has not dialled yet: these connect on their
    /// first request. All of the pool rather than any of it, because a channel
    /// that can serve only some of what it is asked is not one to keep.
    ///
    /// Racy by nature, and so is the C++ it mirrors: the answer describes the
    /// moment it was asked, and the connection can die before the next request
    /// reaches it.
    #[must_use]
    pub fn good(&self) -> bool {
        self.inner.peer.good()
    }
}

impl<I: Clone + Send + 'static> NativeChannel<I, Observed> {
    /// What the most recent TLS handshake on this channel reported. `None`
    /// until a handshake has finished.
    #[must_use]
    pub fn handshake(&self) -> Option<HandshakeObservation<I>> {
        self.observed.observation()
    }

    /// The identities carried by the peer's certificate.
    ///
    /// `Some` holding an empty list is a different answer from `None`: the peer
    /// presented a certificate that named nobody. Unaffected by
    /// [`TlsBuilder::peer_identity`], so a channel that
    /// declined to pin its peer still learns who answered.
    ///
    /// [`TlsBuilder::peer_identity`]: crate::TlsBuilder::peer_identity
    #[must_use]
    pub fn peer_identities(&self) -> Option<Vec<I>> {
        self.handshake()?.identities
    }

    /// The subject off the certificate the peer presented, rendered
    /// `CN=...,O=...`.
    ///
    /// Recorded for any leaf that verified, so a peer whose certificate came
    /// from a public CA is `Some` here and an empty list in
    /// [`Self::peer_identities`]: those carry a DNS name and no ACL identity.
    #[must_use]
    pub fn peer_subject(&self) -> Option<String> {
        self.handshake()?.subject
    }

    /// Whether the server asked this channel's most recent handshake for a
    /// client certificate.
    #[must_use]
    pub fn client_auth(&self) -> ClientAuth {
        self.handshake()
            .map_or(ClientAuth::Unobserved, |handshake| handshake.client_auth)
    }

    /// Whether a TLS handshake on this channel has ever finished. See
    /// [`HandshakeObservation::completed`].
    #[must_use]
    pub fn handshook(&self) -> bool {
        self.handshake()
            .is_some_and(|handshake| handshake.completed)
    }

    /// This channel as a plain one, and the handle its handshakes go on
    /// reporting to, for a caller that holds the two apart.
    #[must_use]
    pub fn into_plain(self) -> (NativeChannel<I>, HandshakeHandle<I>) {
        (
            NativeChannel {
                inner: self.inner,
                observed: (),
            },
            self.observed,
        )
    }
}

impl ChannelInner {
    fn index(&self) -> usize {
        let len = self.peer.len();
        if len == 1 {
            return 0;
        }
        self.cursor.fetch_add(1, Ordering::Relaxed) % len
    }

    fn pick(&self) -> &Connection {
        let Peer::Rocket(connections) = &self.peer else {
            unreachable!("only a rocket channel reaches this")
        };
        &connections[self.index()]
    }

    /// Persistent headers lose to per-request ones, because C++ merges them
    /// with `insert`, which does not overwrite (`HeaderChannel.cpp:63-67`).
    fn with_defaults(&self, options: RpcOptions) -> RpcOptions {
        let mut options = options.or(&self.defaults);
        for (key, value) in &self.persistent_headers {
            options
                .write_headers
                .entry(key.clone())
                .or_insert_with(|| value.clone());
        }
        options
    }

    fn call_envelope(request: &Bytes) -> Result<crate::envelope::Envelope, ThriftError> {
        let parsed = envelope::parse(request)?;
        if parsed.message_type != MessageType::Call {
            return Err(CodingError::NotACall(parsed.message_type).into());
        }
        Ok(parsed)
    }

    fn unary(
        &self,
        request: Bytes,
        options: RpcOptions,
    ) -> Result<oneshot::Receiver<Result<Bytes, ThriftError>>, ThriftError> {
        match &self.peer {
            Peer::Rocket(_) => self.rocket_unary(&request, options),
            Peer::Header(connections) => {
                self.header_unary(&connections[self.index()], request, options)
            }
            #[cfg(feature = "http")]
            Peer::Http(connections) => {
                self.http_unary(&connections[self.index()], request, options)
            }
        }
    }

    fn header_unary(
        &self,
        connection: &HeaderConnection,
        request: Bytes,
        options: RpcOptions,
    ) -> Result<oneshot::Receiver<Result<Bytes, ThriftError>>, ThriftError> {
        let parsed = Self::call_envelope(&request)?;
        let mut options = self.with_defaults(options);
        // Folded in here rather than read where the request is built, because
        // the two transports build it in two different places and both are
        // downstream of this. `HeaderChannel.cpp:68-70` fills the channel's
        // default in the same way, only when the request set none.
        if options.compression.is_none() {
            options.compression.clone_from(&self.compression);
        }

        let (reply, receiver) = oneshot::channel();
        connection.send(HeaderRequest {
            payload: request,
            envelope_len: parsed.len,
            method_name: parsed.method_name,
            protocol: self.protocol,
            observe: options.response.clone(),
            options,
            default_timeout: self.recv_timeout,
            reply,
        })?;
        Ok(receiver)
    }

    #[cfg(feature = "http")]
    fn http_unary(
        &self,
        connection: &HttpConnection,
        request: Bytes,
        options: RpcOptions,
    ) -> Result<oneshot::Receiver<Result<Bytes, ThriftError>>, ThriftError> {
        Self::call_envelope(&request)?;
        let options = self.with_defaults(options);

        let (reply, receiver) = oneshot::channel();
        connection.send(HttpCommand::Unary(HttpRequest {
            payload: request,
            protocol: self.protocol,
            observe: options.response.clone(),
            options,
            default_timeout: self.recv_timeout,
            reply,
        }))?;
        Ok(receiver)
    }

    #[cfg(feature = "http")]
    fn http_stream(
        &self,
        connection: &HttpConnection,
        request: &Bytes,
        options: RpcOptions,
    ) -> Result<oneshot::Receiver<Result<HttpStreamOpened, ThriftError>>, ThriftError> {
        Self::call_envelope(request)?;
        let options = self.with_defaults(options);

        let (open, receiver) = oneshot::channel();
        connection.send(HttpCommand::Stream(HttpStreamRequest {
            payload: request.clone(),
            protocol: self.protocol,
            observe: options.response.clone(),
            options,
            default_timeout: self.recv_timeout,
            open,
        }))?;
        Ok(receiver)
    }

    /// Interaction's first request must be enqueued while the name is still
    /// held, so build request+hand it to the connection directly. See
    /// [`Interaction::dispatch`].
    fn rocket_unary(
        &self,
        request: &Bytes,
        options: RpcOptions,
    ) -> Result<oneshot::Receiver<Result<Bytes, ThriftError>>, ThriftError> {
        let parsed = Self::call_envelope(request)?;
        let mut options = self.with_defaults(options);
        // Picked before the request is built rather than as it is sent, because
        // what the peer advertised decides which codec goes out.
        let connection = self.pick().clone();
        let data = request.slice(parsed.len..);
        let compression = self.negotiate(&options, &connection, data.len());
        let fds = options.fds_to_send.take();
        let send = move |interaction_id, interaction_create| {
            let request_metadata = metadata::make_request_metadata(RequestSpec {
                method_name: &parsed.method_name,
                protocol: self.protocol,
                kind: RpcKind::SINGLE_REQUEST_SINGLE_RESPONSE,
                options: &options,
                data: &data,
                default_timeout: self.recv_timeout,
                interaction_id,
                interaction_create,
                compression: compression.clone(),
            })?;

            let (reply, receiver) = oneshot::channel();
            let command = Command::Unary(UnaryRequest {
                metadata: match fds {
                    None => RequestMetadata::Encoded(metadata::encode(
                        &request_metadata,
                        self.metadata_binary,
                    )),
                    Some(fds) => RequestMetadata::WithFds {
                        metadata: Box::new(request_metadata),
                        fds,
                    },
                },
                data: compress_data(compression.as_ref(), data.clone())?,
                method_name: parsed.method_name.clone(),
                protocol: self.protocol,
                timeout: options.timeout.or(self.recv_timeout),
                observe: options.response.clone(),
                receive_fds: options.receive_fds.clone(),
                reply,
            });
            connection.send(command)?;
            Ok(receiver)
        };

        match &self.interaction {
            Some(interaction) => interaction.dispatch(send),
            None => send(None, None),
        }
    }

    /// The request's own config, or the channel's (`HeaderChannel.cpp:68-70`),
    /// resolved against what the peer said it can decode.
    fn negotiate(
        &self,
        options: &RpcOptions,
        connection: &Connection,
        payload_len: usize,
    ) -> Option<Negotiated> {
        let config = options.compression.as_ref().or(self.compression.as_ref())?;
        Some(compress::negotiate(
            config,
            connection.server_support(),
            payload_len,
        ))
    }

    fn stream(&self, request: &Bytes, options: RpcOptions) -> Result<StreamOpening, ThriftError> {
        #[cfg(feature = "http")]
        if let Peer::Http(connections) = &self.peer {
            return self
                .http_stream(&connections[self.index()], request, options)
                .map(StreamOpening::Http);
        }
        // TODO(kehn): making this a compile-time error would require changing
        // `fbthrift::Transport` and the generated clients
        if let Some(transport) = self.peer.lacking() {
            return Err(CodingError::NeedsRocket {
                transport,
                call: RocketCall::Stream,
            }
            .into());
        }
        let parsed = Self::call_envelope(request)?;
        let options = self.with_defaults(options);

        let connection = self.pick().clone();
        let data = request.slice(parsed.len..);
        let compression = self.negotiate(&options, &connection, data.len());
        let send = |interaction_id, interaction_create| {
            let request_metadata = metadata::make_request_metadata(RequestSpec {
                method_name: &parsed.method_name,
                protocol: self.protocol,
                kind: RpcKind::SINGLE_REQUEST_STREAMING_RESPONSE,
                options: &options,
                data: &data,
                default_timeout: self.recv_timeout,
                interaction_id,
                interaction_create,
                compression: compression.clone(),
            })?;

            let (open, receiver) = oneshot::channel();
            connection.send(Command::Stream(StreamRequest {
                metadata: metadata::encode(&request_metadata, self.metadata_binary),
                data: compress_data(compression.as_ref(), data.clone())?,
                method_name: parsed.method_name.clone(),
                protocol: self.protocol,
                first_response_timeout: options.timeout.or(self.recv_timeout),
                chunk_timeout: options.chunk_timeout,
                first_chunk_timeout: options.first_chunk_timeout,
                chunk_buffer_size: options.chunk_buffer_size(),
                replenish_threshold: options.replenish_threshold(),
                memory_buffer: options.memory_buffer(),
                observe: options.response.clone(),
                open,
            }))?;
            Ok((connection.clone(), receiver))
        };

        let opening: Result<_, ThriftError> = match &self.interaction {
            Some(interaction) => interaction.dispatch(send),
            None => send(None, None),
        };
        Ok(StreamOpening::Rocket(opening?.into()))
    }

    fn bidi(
        &self,
        request: &Bytes,
        options: RpcOptions,
    ) -> Result<
        (
            Connection,
            oneshot::Receiver<Result<BidiOpened, ThriftError>>,
        ),
        ThriftError,
    > {
        // TODO(kehn): making this a compile-time error would require changing
        // `fbthrift::Transport` and the generated clients
        if let Some(transport) = self.peer.lacking() {
            return Err(CodingError::NeedsRocket {
                transport,
                call: RocketCall::BidirectionalStream,
            }
            .into());
        }
        let parsed = Self::call_envelope(request)?;
        let options = self.with_defaults(options);

        let connection = self.pick().clone();
        let data = request.slice(parsed.len..);
        let compression = self.negotiate(&options, &connection, data.len());
        let send = |interaction_id, interaction_create| {
            let request_metadata = metadata::make_request_metadata(RequestSpec {
                method_name: &parsed.method_name,
                protocol: self.protocol,
                kind: RpcKind::BIDIRECTIONAL_STREAM,
                options: &options,
                data: &data,
                default_timeout: self.recv_timeout,
                interaction_id,
                interaction_create,
                compression: compression.clone(),
            })?;

            let (open, receiver) = oneshot::channel();
            connection.send(Command::Bidi(BidiRequest {
                metadata: metadata::encode(&request_metadata, self.metadata_binary),
                data: compress_data(compression.as_ref(), data.clone())?,
                method_name: parsed.method_name.clone(),
                protocol: self.protocol,
                first_response_timeout: options.timeout.or(self.recv_timeout),
                chunk_buffer_size: options.chunk_buffer_size(),
                replenish_threshold: options.replenish_threshold(),
                memory_buffer: options.memory_buffer(),
                compression: compression.clone(),
                observe: options.response.clone(),
                open,
            }))?;
            Ok((connection.clone(), receiver))
        };

        match &self.interaction {
            Some(interaction) => interaction.dispatch(send),
            None => send(None, None),
        }
    }

    fn sink(
        &self,
        request: &Bytes,
        options: RpcOptions,
    ) -> Result<
        (
            Connection,
            oneshot::Receiver<Result<SinkOpened, ThriftError>>,
        ),
        ThriftError,
    > {
        // TODO(kehn): making this a compile-time error would require changing
        // `fbthrift::Transport` and the generated clients
        if let Some(transport) = self.peer.lacking() {
            return Err(CodingError::NeedsRocket {
                transport,
                call: RocketCall::Sink,
            }
            .into());
        }
        let parsed = Self::call_envelope(request)?;
        let options = self.with_defaults(options);

        let connection = self.pick().clone();
        let data = request.slice(parsed.len..);
        let compression = self.negotiate(&options, &connection, data.len());
        let send = |interaction_id, interaction_create| {
            let request_metadata = metadata::make_request_metadata(RequestSpec {
                method_name: &parsed.method_name,
                protocol: self.protocol,
                kind: RpcKind::SINK,
                options: &options,
                data: &data,
                default_timeout: self.recv_timeout,
                interaction_id,
                interaction_create,
                compression: compression.clone(),
            })?;

            let (open, receiver) = oneshot::channel();
            connection.send(Command::Sink(SinkRequest {
                metadata: metadata::encode(&request_metadata, self.metadata_binary),
                data: compress_data(compression.as_ref(), data.clone())?,
                method_name: parsed.method_name.clone(),
                protocol: self.protocol,
                first_response_timeout: options.timeout.or(self.recv_timeout),
                compression: compression.clone(),
                observe: options.response.clone(),
                open,
            }))?;
            Ok((connection.clone(), receiver))
        };

        match &self.interaction {
            Some(interaction) => interaction.dispatch(send),
            None => send(None, None),
        }
    }
}

/// Feed the caller's items to the peer, then wait for the final response.
///
/// Credit runs the opposite way from a server stream. A sink opens with none at
/// all, the peer's `REQUEST_N` frames are the only source, and the caller's
/// generator is not even polled while there is none to spend, which is what
/// keeps it from running ahead of the peer (`ClientSinkBridge.cpp:93-133`).
async fn drive_sink(
    connection: Connection,
    stream_id: u32,
    protocol: ProtocolID,
    mut items: BoxStream<'static, ClientStreamElement<Bytes>>,
    mut opened: SinkOpened,
) -> Result<Cursor<Bytes>, NonthrowingFunctionError> {
    let mut credit: u64 = 0;
    // The item is taken before the credit to send it is, which is the one place
    // this departs from `ClientSinkBridge`. C++ waits for credit *first* and so
    // deadlocks whenever a generator ends exactly as the last credit is spent:
    // it blocks waiting for a grant the peer will never send, having consumed
    // everything it was offered, and never asks the generator the one more
    // question that would have told it to send COMPLETE. Reversing the two
    // costs one item of buffering. The generator runs at most one ahead, and
    // only while credit is out, and cannot hang.
    while let Some(item) = items.next().await {
        while credit == 0 {
            tokio::select! {
                granted = opened.credits.recv() => match granted {
                    Some(n) => credit += u64::from(n),
                    None => return finish(opened.final_response).await,
                },
                // The peer answered early, which ends the sink where it
                // stands: C++ returns that response and never asks the
                // generator for another item.
                early = &mut opened.final_response => return delivered(early),
            }
        }

        match item {
            ClientStreamElement::Reply(payload) => {
                send_item(&connection, stream_id, payload, false)?;
                credit -= 1;
            }
            // A declared exception ends the whole RPC where it stands. Both
            // ends free the stream on the spot -- `sendSinkError` passes
            // `freeChannel=true`, and the server does
            // `freeStream(streamId, true)` and returns
            // (`server/RocketSinkClientCallback.cpp:349-359`) -- so there is no
            // final response coming and C++'s own sink loop does not wait for
            // one either: it returns an empty `folly::Try` on the spot
            // (`ClientSinkBridge.cpp:160-168`).
            //
            // `bareclient` *does* wait, and hangs forever. Verified against a
            // real server: the same call through `bareclient` never returns.
            // An empty `Try` has no Rust equivalent -- the contract is
            // `Result<FramingDecoded, _>` -- so this ends the call with the
            // reason rather than a response that is never coming. The caller
            // loses nothing by it: the exception it is told about is the one it
            // just raised.
            ClientStreamElement::DeclaredEx(payload) => {
                send_item(&connection, stream_id, payload, true)?;
                return Err(NonthrowingFunctionError::ThriftError(anyhow::anyhow!(
                    "the sink ended with the declared exception it raised, and \
                     the peer sends no final response after one"
                )));
            }
            // An undeclared one goes as an ERROR frame, after which the peer
            // says nothing more. The caller raised it, so the caller gets it
            // back rather than a response that will never come.
            ClientStreamElement::ApplicationEx(payload) => {
                // The encoded exception goes on the wire untouched, because
                // that is what the peer decodes; it is read back here only to
                // hand the caller a typed error rather than a raw buffer.
                let exception = envelope::decode_application_exception(protocol, payload.clone());
                let _ = connection.send(Command::SinkError {
                    stream: stream_id,
                    encoded: payload,
                });
                return Err(NonthrowingFunctionError::ApplicationException(exception));
            }
        }
    }

    connection
        .send(Command::SinkComplete(stream_id))
        .map_err(|error| NonthrowingFunctionError::ThriftError(error.into()))?;
    finish(opened.final_response).await
}

/// A sink the caller drops without ever calling. C++'s
/// `ClientSinkBridge::ClientDeleter` cancels it with
/// `TApplicationException(INTERRUPTION, "never called sink object")`, which
/// reaches the peer as an `APPLICATION_ERROR` frame carrying the exception's
/// `exception_wrapper::what()` (`ClientSinkBridge.cpp:31-38`,
/// `RocketSinkServerCallback::onSinkError`). The server's consumer then ends
/// rather than waiting on payloads that will never come, until the connection
/// closes.
struct UnusedSink {
    connection: Option<Connection>,
    stream_id: u32,
}

impl UnusedSink {
    fn used(mut self) -> Connection {
        self.connection.take().expect("a sink is driven once")
    }
}

impl Drop for UnusedSink {
    fn drop(&mut self) {
        if let Some(connection) = self.connection.take() {
            // A stream the connection has already let go of, because the call
            // opened with an exception, sends nothing.
            let _ = connection.send(Command::SinkError {
                stream: self.stream_id,
                encoded: Bytes::from_static(NEVER_CALLED_SINK),
            });
        }
    }
}

// C++ can't lose a response the caller dropped unread: destroying it runs its
// bridge's deleter, which ends the stream (`ClientStreamBridge.cpp:36-39`,
// `ClientSinkBridge.cpp:31-38`).
struct Opening<T: Abandon> {
    connection: Connection,
    receiver: oneshot::Receiver<Result<T, ThriftError>>,
}

impl<T: Abandon> From<(Connection, oneshot::Receiver<Result<T, ThriftError>>)> for Opening<T> {
    fn from(
        (connection, receiver): (Connection, oneshot::Receiver<Result<T, ThriftError>>),
    ) -> Self {
        Opening {
            connection,
            receiver,
        }
    }
}

impl<T: Abandon> Opening<T> {
    async fn opened(mut self) -> Result<(Connection, T), ThriftError> {
        let opened = (&mut self.receiver).await.map_err(|_| {
            ThriftError::Transport(TransportError::Closed(CloseCause::NoResponse))
        })??;
        Ok((self.connection.clone(), opened))
    }
}

impl<T: Abandon> Drop for Opening<T> {
    fn drop(&mut self) {
        // A response sent before the close is ended here. One sent after it
        // fails to send, and the connection ends it itself.
        self.receiver.close();
        if let Ok(Ok(opened)) = self.receiver.try_recv() {
            opened.abandon(&self.connection);
        }
    }
}

trait Abandon {
    fn abandon(self, connection: &Connection);
}

impl Abandon for StreamOpened {
    fn abandon(self, connection: &Connection) {
        let _ = connection.send(Command::Cancel(self.stream_id));
    }
}

impl Abandon for SinkOpened {
    fn abandon(self, connection: &Connection) {
        drop(UnusedSink {
            connection: Some(connection.clone()),
            stream_id: self.stream_id,
        });
    }
}

impl Abandon for BidiOpened {
    // The stream half first, as in C++ (`RequestCallback.h:40-43`)
    fn abandon(self, connection: &Connection) {
        let _ = connection.send(Command::Cancel(self.stream_id));
        drop(UnusedSink {
            connection: Some(connection.clone()),
            stream_id: self.stream_id,
        });
    }
}

async fn drive_bidi_sink(
    connection: Connection,
    stream_id: u32,
    protocol: ProtocolID,
    mut items: BoxStream<'static, ClientStreamElement<Bytes>>,
    mut credits: mpsc::UnboundedReceiver<u32>,
) -> Result<Cursor<Bytes>, NonthrowingFunctionError> {
    let done = || Ok(Cursor::new(Bytes::new()));
    let mut credit: u64 = 0;
    // Item first, then the credit to send it, for the reason spelled out in
    // [`drive_sink`].
    while let Some(item) = items.next().await {
        while credit == 0 {
            match credits.recv().await {
                Some(granted) => credit += u64::from(granted),
                // The driver dropped the stream, so there is nowhere left to
                // send to and no error to report
                None => return done(),
            }
        }
        match item {
            ClientStreamElement::Reply(payload) => {
                send_item(&connection, stream_id, payload, false)?;
                credit -= 1;
            }
            // The generator raising a declared exception ends the sending half.
            // Mirrors C++'s `SinkThrew` which the sink coroutine reports
            // whatever the peer does next (`ClientSinkBridge.cpp:139-147`). The
            // receiving half is untouched and goes on delivering chunks which
            // is why the two halves close independently.
            ClientStreamElement::DeclaredEx(payload) => {
                send_item(&connection, stream_id, payload, true)?;
                return Err(NonthrowingFunctionError::ThriftError(anyhow::anyhow!(
                    "the sending half ended with the declared exception it raised"
                )));
            }
            ClientStreamElement::ApplicationEx(payload) => {
                let exception = envelope::decode_application_exception(protocol, payload.clone());
                let _ = connection.send(Command::SinkError {
                    stream: stream_id,
                    encoded: payload,
                });
                return Err(NonthrowingFunctionError::ApplicationException(exception));
            }
        }
    }

    connection
        .send(Command::SinkComplete(stream_id))
        .map_err(|error| NonthrowingFunctionError::ThriftError(error.into()))?;
    done()
}

fn send_item(
    connection: &Connection,
    stream: u32,
    payload: Bytes,
    declared_exception: bool,
) -> Result<(), NonthrowingFunctionError> {
    connection
        .send(Command::SinkNext {
            stream,
            payload,
            declared_exception,
        })
        .map_err(|error| NonthrowingFunctionError::ThriftError(error.into()))
}

async fn finish(
    final_response: oneshot::Receiver<Result<SinkFinal, ThriftError>>,
) -> Result<Cursor<Bytes>, NonthrowingFunctionError> {
    delivered(final_response.await)
}

fn delivered(
    received: Result<Result<SinkFinal, ThriftError>, oneshot::error::RecvError>,
) -> Result<Cursor<Bytes>, NonthrowingFunctionError> {
    match received {
        Ok(Ok(SinkFinal::Reply(payload))) => Ok(Cursor::new(payload)),
        Ok(Ok(SinkFinal::Exception(exception))) => {
            Err(NonthrowingFunctionError::ApplicationException(exception))
        }
        Ok(Err(error)) => Err(NonthrowingFunctionError::ThriftError(error.into())),
        Err(_) => Err(NonthrowingFunctionError::ThriftError(
            ThriftError::Transport(TransportError::Closed(CloseCause::NoFinalResponse)).into(),
        )),
    }
}

enum StreamOpening {
    Rocket(Opening<StreamOpened>),
    #[cfg(feature = "http")]
    Http(oneshot::Receiver<Result<HttpStreamOpened, ThriftError>>),
}

impl StreamOpening {
    async fn opened(self, channel: Arc<ChannelInner>) -> Result<(Bytes, ChunkStream), ThriftError> {
        let (initial, chunks, control) = match self {
            StreamOpening::Rocket(opening) => {
                let (connection, opened) = opening.opened().await?;
                (
                    opened.initial,
                    opened.chunks,
                    StreamControl::Rocket {
                        connection,
                        stream_id: opened.stream_id,
                    },
                )
            }
            #[cfg(feature = "http")]
            StreamOpening::Http(receiver) => {
                let opened = receiver.await.map_err(|_| {
                    ThriftError::Transport(TransportError::Closed(CloseCause::NoResponse))
                })??;
                (
                    opened.initial,
                    opened.chunks,
                    StreamControl::Http(opened.control),
                )
            }
        };
        Ok((
            initial,
            ChunkStream {
                chunks,
                control,
                live: true,
                taken: None,
                _channel: channel,
            },
        ))
    }
}

enum StreamControl {
    Rocket {
        connection: Connection,
        stream_id: u32,
    },
    #[cfg(feature = "http")]
    Http(mpsc::UnboundedSender<HttpControl>),
}

impl StreamControl {
    fn consumed(&self, bytes: usize) {
        match self {
            StreamControl::Rocket {
                connection,
                stream_id,
            } => {
                let _ = connection.send(Command::Consumed {
                    stream: *stream_id,
                    bytes,
                });
            }
            #[cfg(feature = "http")]
            StreamControl::Http(control) => {
                let _ = control.send(HttpControl::Consumed(bytes));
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
struct ChunkStream {
    chunks: mpsc::UnboundedReceiver<Result<StreamChunk, ThriftError>>,
    control: StreamControl,
    live: bool,
    taken: Option<usize>,
    _channel: Arc<ChannelInner>,
}

impl futures::Stream for ChunkStream {
    type Item = anyhow::Result<ClientStreamElement<Cursor<Bytes>>>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        // C++ counts a chunk as consumed and asks for more credit only
        // after the caller asks for the next one. `updateCredits()` runs after
        // the `co_yield` (`ClientBufferedStream.h:362-364`).
        if let Some(bytes) = self.taken.take() {
            self.control.consumed(bytes);
        }
        let next = std::task::ready!(self.chunks.poll_recv(cx));
        let Some(next) = next else {
            self.live = false;
            return std::task::Poll::Ready(None);
        };
        let (element, bytes) = match next {
            Ok(StreamChunk::Reply(payload)) => {
                let bytes = payload.len();
                (ClientStreamElement::Reply(Cursor::new(payload)), bytes)
            }
            Ok(StreamChunk::DeclaredEx(payload)) => {
                let bytes = payload.len();
                (ClientStreamElement::DeclaredEx(Cursor::new(payload)), bytes)
            }
            Ok(StreamChunk::ApplicationEx(payload)) => {
                self.live = false;
                return std::task::Poll::Ready(Some(Ok(ClientStreamElement::ApplicationEx(
                    Cursor::new(payload),
                ))));
            }
            Err(error) => {
                self.live = false;
                return std::task::Poll::Ready(Some(Err(error.into())));
            }
        };
        self.taken = Some(bytes);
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

impl<I, K: ChannelKind<I>> Framing for NativeChannel<I, K> {
    type EncBuf = BytesMut;
    type DecBuf = Cursor<Bytes>;

    fn enc_with_capacity(capacity: usize) -> Self::EncBuf {
        BytesMut::with_capacity(capacity)
    }
}

impl<I: 'static, K: ChannelKind<I> + 'static> Transport for NativeChannel<I, K> {
    type RpcOptions = RpcOptions;

    fn call(
        &self,
        _service_name: &'static CStr,
        _fn_name: &'static CStr,
        request: Bytes,
        rpc_options: Self::RpcOptions,
    ) -> BoxFuture<'static, anyhow::Result<Cursor<Bytes>>> {
        // Interactions are kept alive for the duration of the call
        let inner = Arc::clone(&self.inner);
        let prepared = inner.unary(request, rpc_options);
        async move {
            let receiver = prepared?;
            let response = receiver.await.map_err(|_| {
                ThriftError::Transport(TransportError::Closed(CloseCause::NoResponse))
            })??;
            drop(inner);
            Ok(Cursor::new(response))
        }
        .boxed()
    }

    fn call_stream(
        &self,
        _service_name: &'static CStr,
        _fn_name: &'static CStr,
        request: Bytes,
        rpc_options: Self::RpcOptions,
    ) -> BoxFuture<
        'static,
        anyhow::Result<(
            Cursor<Bytes>,
            BoxStream<'static, anyhow::Result<ClientStreamElement<Cursor<Bytes>>>>,
        )>,
    > {
        let inner = Arc::clone(&self.inner);
        let prepared = inner.stream(&request, rpc_options);
        async move {
            // Any interaction has to outlive the stream
            let (initial, chunks) = prepared?.opened(inner).await?;
            Ok((
                Cursor::new(initial),
                Box::pin(chunks) as BoxStream<'static, _>,
            ))
        }
        .boxed()
    }

    /// The caller sends and the peer answers once at each end: an initial
    /// response before the first item goes out, and a final one after the last.
    ///
    /// The returned processor is a `FnOnce` because that is what the trait
    /// asks for, and it is also the truth: a sink's stream id is spent by the
    /// one run.
    fn call_sink(
        &self,
        _service_name: &'static CStr,
        _fn_name: &'static CStr,
        request: Bytes,
        rpc_options: Self::RpcOptions,
    ) -> BoxFuture<'static, anyhow::Result<SinkReply<Self>>> {
        let inner = Arc::clone(&self.inner);
        let protocol = inner.protocol;
        let prepared = inner.sink(&request, rpc_options).map(Opening::from);
        async move {
            let (connection, opened) = prepared?.opened().await?;
            let initial = Cursor::new(opened.initial.clone());
            let stream_id = opened.stream_id;
            let unused = UnusedSink {
                connection: Some(connection),
                stream_id,
            };
            let sink_processor = move |items: BoxStream<'static, ClientStreamElement<Bytes>>| {
                async move {
                    let connection = unused.used();
                    let result = drive_sink(connection, stream_id, protocol, items, opened).await;
                    // The interaction, if there is one, outlives the sink for
                    // the same reason it outlives a stream: its id is what the
                    // peer routed these frames by.
                    drop(inner);
                    result
                }
                .boxed()
            };
            Ok(SinkReply {
                initial_response: initial,
                sink_processor: Box::new(sink_processor),
            })
        }
        .boxed()
    }

    /// Both halves at once, over one stream id. Only the metadata's `kind`
    /// tells the peer this apart from a sink; the opening frame is the same.
    ///
    /// The two halves close independently, and there is no final response.
    fn call_bidirectional(
        &self,
        _service_name: &'static CStr,
        _fn_name: &'static CStr,
        request: Bytes,
        rpc_options: Self::RpcOptions,
    ) -> BoxFuture<'static, anyhow::Result<BidiReply<Self>>> {
        let inner = Arc::clone(&self.inner);
        let protocol = inner.protocol;
        let prepared = inner.bidi(&request, rpc_options).map(Opening::from);
        async move {
            let (connection, opened) = prepared?.opened().await?;
            let initial = Cursor::new(opened.initial);
            let stream_id = opened.stream_id;
            let credits = opened.credits;
            let chunks = ChunkStream {
                chunks: opened.chunks,
                control: StreamControl::Rocket {
                    connection: connection.clone(),
                    stream_id,
                },
                live: true,
                taken: None,
                _channel: Arc::clone(&inner),
            };
            // C++'s sending half is a `ClientSinkBridge` too (`ClientBiDiBridge.h:187`)
            let unused = UnusedSink {
                connection: Some(connection),
                stream_id,
            };
            let sink_processor = move |items: BoxStream<'static, ClientStreamElement<Bytes>>| {
                async move {
                    let connection = unused.used();
                    let result =
                        drive_bidi_sink(connection, stream_id, protocol, items, credits).await;
                    drop(inner);
                    result
                }
                .boxed()
            };
            Ok(BidiReply {
                initial_response: initial,
                stream: Box::pin(chunks) as BoxStream<'static, _>,
                sink_processor: Box::new(sink_processor),
            })
        }
        .boxed()
    }

    /// Robot analysis says: An interaction is a second channel over the same
    /// connection, carrying the id that ties its requests together. C++ keeps
    /// one channel and hangs the state off `RpcOptions`; the Rust `Transport`
    /// contract asks for a new transport instead, which is a better fit for
    /// `Drop`-driven termination.
    ///
    /// Pinned to one connection because `InteractionCreate.interactionId` is
    /// documented as unique *per-connection*.
    fn create_interaction(&self, name: &'static CStr) -> Result<Self, anyhow::Error> {
        // TODO(kehn): making this a compile-time error would require changing
        // `fbthrift::Transport` and the generated clients
        if let Some(transport) = self.inner.peer.lacking() {
            return Err(ThriftError::YourCode(CodingError::NeedsRocket {
                transport,
                call: RocketCall::Interaction,
            })
            .into());
        }
        let name = name
            .to_str()
            .map_err(CodingError::InteractionName)
            .map_err(ThriftError::YourCode)?;
        let connection = self.inner.pick().clone();
        Ok(NativeChannel {
            inner: Arc::new(ChannelInner {
                peer: Peer::Rocket(vec![connection.clone()]),
                cursor: AtomicUsize::new(0),
                protocol: self.inner.protocol,
                metadata_binary: self.inner.metadata_binary,
                recv_timeout: self.inner.recv_timeout,
                persistent_headers: self.inner.persistent_headers.clone(),
                compression: self.inner.compression.clone(),
                defaults: self.inner.defaults.clone(),
                interaction: Some(Interaction::new(name, connection)),
            }),
            observed: self.observed.clone(),
        })
    }
}
