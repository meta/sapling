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
use std::collections::HashMap;
use std::sync::Arc;
use std::task::Context;
use std::task::Poll;
use std::time::Duration;

use bytes::Bytes;
use bytes::BytesMut;
use fbthrift::ProtocolID;
use rpc_metadata::RpcKind;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;
use tokio::sync::mpsc;
use tokio::sync::oneshot;

use crate::compress;
use crate::error::CloseCause;
use crate::error::CodingError;
use crate::error::ThriftError;
use crate::error::TransportError;
use crate::health::Health;
use crate::io::Remote;
use crate::protocol;
use crate::protocol::Deadlines;
use crate::protocol::Fail;
use crate::protocol::READ_CHUNK;
use crate::protocol::Writer;
use crate::protocol::Wrote;
use crate::response::ResponseHandle;
use crate::rpc_options::RpcOptions;
use crate::runtime;
use crate::runtime::Instant;
use crate::runtime::Spawner;
use crate::transport::fds::SendFds;
use crate::transport::header::frame;
use crate::transport::header::metadata;
use crate::transport::header::upgrade;
use crate::transport::rocket;
use crate::transport::rocket::connection::Advertised;
use crate::transport::rocket::connection::Command as RocketCommand;
use crate::transport::rocket::connection::ConnectionConfig as RocketConfig;
use crate::transport::rocket::connection::UnaryRequest as RocketUnaryRequest;
use crate::transport::rocket::metadata::Request as RocketRequest;

pub(crate) struct ConnectionConfig {
    pub(crate) remote: Remote,
    pub(crate) connect_timeout: Option<Duration>,
    pub(crate) client_metadata: String,
    pub(crate) rocket_upgrade: bool,
    pub(crate) rocket: Arc<RocketConfig>,
}

pub(crate) struct UnaryRequest {
    pub(crate) payload: Bytes,
    pub(crate) envelope_len: usize,
    pub(crate) method_name: String,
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

impl Fail for UnaryRequest {
    fn fail(self, error: ThriftError) {
        let _ = self.reply.send(Err(error));
    }
}

#[derive(Clone)]
pub(crate) struct Connection {
    requests: mpsc::UnboundedSender<UnaryRequest>,
    health: Health,
}

impl Connection {
    pub(crate) fn spawn(handle: &Spawner, config: Arc<ConnectionConfig>) -> Connection {
        let (requests, receiver) = mpsc::unbounded_channel();
        let health = Health::default();
        handle.spawn(drive(config, receiver, health.clone()));
        Connection { requests, health }
    }

    pub(crate) fn send(&self, request: UnaryRequest) -> Result<(), ThriftError> {
        self.requests
            .send(request)
            .map_err(|_| ThriftError::Transport(TransportError::Closed(CloseCause::TaskExited)))
    }

    pub(crate) fn good(&self) -> bool {
        self.health.good()
    }
}

async fn drive(
    config: Arc<ConnectionConfig>,
    mut requests: mpsc::UnboundedReceiver<UnaryRequest>,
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

    let upgraded = if config.rocket_upgrade {
        let waited = upgrade_timeout(first.timeout());
        match upgrade::offer(&mut stream, first.protocol, waited).await {
            Ok(accepted) => accepted,
            // A transport error leaves it unknowable which protocol the peer
            // speaks, so C++ fails everything and closes rather than guessing
            // (`HeaderClientChannel.cpp:670-681`).
            Err(error) => {
                return protocol::fail_everything(error, first, &mut requests, &health).await;
            }
        }
    } else {
        false
    };

    if upgraded {
        return drive_rocket(config, stream, first, requests, health).await;
    }
    // A refused offer still spent sequence id 1, so the first real request is 2
    // exactly as it would be through C++.
    let spent = u32::from(config.rocket_upgrade);
    let mut driver = Driver::new(stream, &config, requests, spent, health);
    driver.on_request(first);
    driver.run().await;
}

/// `max(THRIFT_FLAG(raw_client_rocket_upgrade_timeout_ms), first request's
/// timeout, channel timeout)` (`HeaderClientChannel.cpp:645-651`). The channel
/// timeout is already folded into the request's.
pub(crate) fn upgrade_timeout(request: Option<Duration>) -> Duration {
    const DEFAULT: Duration = Duration::from_millis(2000);
    request.unwrap_or(DEFAULT).max(DEFAULT)
}

async fn drive_rocket(
    config: Arc<ConnectionConfig>,
    stream: crate::io::Stream,
    first: UnaryRequest,
    mut requests: mpsc::UnboundedReceiver<UnaryRequest>,
    health: Health,
) {
    let (commands, receiver) = mpsc::unbounded_channel();
    let advertised = Arc::new(Advertised::default());
    let pump = Arc::clone(&advertised);
    runtime::spawn(async move {
        for request in std::iter::once(first) {
            if !forward(&commands, &pump, request) {
                return;
            }
        }
        while let Some(request) = requests.recv().await {
            if !forward(&commands, &pump, request) {
                return;
            }
        }
    });
    rocket::connection::drive_upgraded(
        Arc::clone(&config.rocket),
        stream,
        receiver,
        advertised,
        health,
    )
    .await;
}

fn forward(
    commands: &mpsc::UnboundedSender<RocketCommand>,
    advertised: &Advertised,
    request: UnaryRequest,
) -> bool {
    let timeout = request.timeout();
    let rocket_request = RocketRequest {
        method_name: request.method_name,
        protocol: request.protocol,
        kind: RpcKind::SINGLE_REQUEST_SINGLE_RESPONSE,
        options: request.options,
        data: request.payload.slice(request.envelope_len..),
        default_timeout: request.default_timeout,
        server: advertised.load(),
        metadata_binary: false,
    };
    let (metadata, data) = match rocket_request.build(None, None) {
        Ok(built) => built,
        Err(error) => {
            let _ = request.reply.send(Err(error));
            return true;
        }
    };
    commands
        .send(RocketCommand::Unary(RocketUnaryRequest {
            metadata,
            data,
            method_name: rocket_request.method_name,
            protocol: request.protocol,
            timeout,
            observe: request.observe,
            // A header connection dials over a unix socket as readily as a
            // TCP one, but descriptor passing needs a rocket
            // `RequestRpcMetadata` field to name the batch, which THeader has
            // no equivalent of, and an upgraded connection has already spent
            // its first request by the time this is reached.
            receive_fds: None,
            reply: request.reply,
        }))
        .is_ok()
}

/// Compress the whole message and name the transform that did it, for a request
/// that asked.
///
/// There is no negotiation to consult: `THeader` has no SETUP frame and so no
/// `SetupResponse`, which leaves the peer's abilities unknown and the codec the
/// caller named (bar a custom one, which becomes zstd) is what goes out.  The
/// size limit is honoured all the same, even though C++'s own `THeader` transform
/// has no notion of one, because the caller set it on this config and nothing
/// here should quietly widen it.
fn transform_request(request: &UnaryRequest) -> Result<(Vec<u32>, Bytes), ThriftError> {
    let Some(config) = &request.options.compression else {
        return Ok((Vec::new(), request.payload.clone()));
    };
    let negotiated = compress::negotiate(
        config,
        compress::ServerSupport::default(),
        request.payload.len(),
    );
    let Some(algorithm) = negotiated.algorithm else {
        return Ok((Vec::new(), request.payload.clone()));
    };
    let Some(transform) = metadata::algorithm_transform(algorithm) else {
        return Err(CodingError::NoHeaderTransform(algorithm).into());
    };
    Ok((
        vec![transform],
        compress::compress(algorithm, request.payload.clone())?,
    ))
}

struct InFlight {
    timeout: Option<Duration>,
    deadline: Option<Instant>,
    observe: Option<ResponseHandle>,
    reply: oneshot::Sender<Result<Bytes, ThriftError>>,
}

impl Fail for InFlight {
    fn fail(self, error: ThriftError) {
        let _ = self.reply.send(Err(error));
    }
}

struct Driver<S> {
    stream: S,
    requests: Option<mpsc::UnboundedReceiver<UnaryRequest>>,
    read_buf: BytesMut,
    write: Writer,
    in_flight: HashMap<u32, InFlight>,
    deadlines: Deadlines,
    next_seq_id: u32,
    client_metadata: Option<String>,
    /// Every PKEYVALUE header the peer has ever sent on this connection. See
    /// [`frame::Reply::persistent`].
    persistent_headers: BTreeMap<String, String>,
    health: Health,
}

impl<S: AsyncRead + AsyncWrite + SendFds + Unpin> Driver<S> {
    fn new(
        stream: S,
        config: &ConnectionConfig,
        requests: mpsc::UnboundedReceiver<UnaryRequest>,
        spent_seq_ids: u32,
        health: Health,
    ) -> Self {
        Driver {
            client_metadata: Some(config.client_metadata.clone()),
            stream,
            requests: Some(requests),
            health,
            read_buf: BytesMut::with_capacity(READ_CHUNK),
            write: Writer::default(),
            in_flight: HashMap::new(),
            deadlines: Deadlines::default(),
            next_seq_id: spent_seq_ids,
            persistent_headers: BTreeMap::new(),
        }
    }

    /// `++sendSeqId_`, skipping the oneway id but not zero
    /// (`HeaderClientChannel.cpp:296-302`), so the first request on a
    /// connection carries 1. There is no check for an id still in flight; C++
    /// has none either, so a connection that wraps 2^32 requests can collide
    /// exactly as C++ would.
    fn make_seq_id(&mut self) -> u32 {
        self.next_seq_id = self.next_seq_id.wrapping_add(1);
        if self.next_seq_id == frame::ONEWAY_SEQ_ID {
            self.next_seq_id = self.next_seq_id.wrapping_add(1);
        }
        self.next_seq_id
    }

    fn on_request(&mut self, request: UnaryRequest) {
        let seq_id = self.make_seq_id();
        let timeout = request.timeout();
        let mut headers = metadata::request_headers(&request.options);
        if let Some(client_metadata) = self.client_metadata.take() {
            headers.insert(metadata::CLIENT_METADATA_HEADER.to_owned(), client_metadata);
        }
        let (transforms, payload) = match transform_request(&request) {
            Ok(transformed) => transformed,
            Err(error) => {
                let _ = request.reply.send(Err(error));
                return;
            }
        };
        if let Err(error) = frame::encode_request(
            self.write.queue(),
            frame::Request {
                seq_id,
                protocol: request.protocol,
                transforms: &transforms,
                headers: &headers,
                payload,
            },
        ) {
            let _ = request.reply.send(Err(error));
            return;
        }
        let deadline = self.deadlines.arm(seq_id, timeout);
        self.in_flight.insert(
            seq_id,
            InFlight {
                timeout,
                deadline,
                observe: request.observe,
                reply: request.reply,
            },
        );
    }

    async fn run(mut self) {
        std::future::poll_fn(|cx| self.poll_drive(cx)).await;
        self.health.spend();
    }

    fn poll_drive(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        loop {
            let mut progress = false;

            while let Some(request) = protocol::poll_next(&mut self.requests, cx) {
                self.on_request(request);
                progress = true;
            }

            if self.poll_deadlines(cx) {
                progress = true;
            }

            match self.write.poll_write(&mut self.stream, cx) {
                Wrote::Bytes | Wrote::Refused { .. } => progress = true,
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

            if self.requests.is_none() && self.in_flight.is_empty() && self.write.is_idle() {
                return Poll::Ready(());
            }
            if !progress {
                return Poll::Pending;
            }
        }
    }

    fn poll_deadlines(&mut self, cx: &mut Context<'_>) -> bool {
        let Some(seq_id) = self.deadlines.poll_expired(cx, |seq_id| {
            self.in_flight
                .get(&seq_id)
                .and_then(|request| request.deadline)
        }) else {
            return false;
        };
        if let Some(request) = self.in_flight.remove(&seq_id) {
            let waited = request.timeout.unwrap_or_default();
            let _ = request
                .reply
                .send(Err(ThriftError::Transport(TransportError::Timeout(waited))));
        }
        true
    }

    fn reserve_read_space(&mut self) {
        const RESERVE_CAP: usize = 64 * 1024 * 1024;
        let wanted = nativeclient_wire::still_wanted(
            &self.read_buf,
            nativeclient_wire::header::frame_len,
            frame::MAX_ACCEPTED_FRAME_LEN,
        )
        .unwrap_or(0)
        .clamp(READ_CHUNK, RESERVE_CAP);
        if self.read_buf.capacity() - self.read_buf.len() < wanted {
            self.read_buf.reserve(wanted);
        }
    }

    fn poll_read(&mut self, cx: &mut Context<'_>) -> Result<bool, CloseCause> {
        self.reserve_read_space();
        if !protocol::poll_fill(&mut self.stream, cx, &mut self.read_buf)? {
            return Ok(false);
        }

        loop {
            match nativeclient_wire::next_frame(
                &mut self.read_buf,
                nativeclient_wire::header::frame_len,
                frame::MAX_ACCEPTED_FRAME_LEN,
            ) {
                nativeclient_wire::Framed::Body(body) => {
                    self.on_frame(body).map_err(CloseCause::Frame)?;
                }
                nativeclient_wire::Framed::Partial => return Ok(true),
                nativeclient_wire::Framed::Oversized(len) => {
                    return Err(CloseCause::Frame(format!(
                        "the peer announced a {len} byte frame, past the {} this \
                         client will buffer",
                        frame::MAX_ACCEPTED_FRAME_LEN
                    )));
                }
            }
        }
    }

    fn on_frame(&mut self, body: BytesMut) -> Result<(), String> {
        let mut reply = frame::parse(&body).map_err(|error| error.to_string())?;
        // Persistent headers belong to the connection, not to the frame that
        // carried them, and they are merged into every reply from here on.
        self.persistent_headers.extend(reply.persistent);
        merge_persistent(&mut reply.headers, &self.persistent_headers);
        // C++ drops a reply whose sequence id names no outstanding request,
        // without logging above VLOG(5) and without failing the connection
        // (`HeaderClientChannel.cpp:384-394`). The request it was meant for is
        // left to time out.
        let Some(request) = self.in_flight.remove(&reply.seq_id) else {
            return Ok(());
        };
        if let Some(observe) = &request.observe {
            observe.record_headers(reply.headers);
        }

        // The payload is already a complete reply envelope, so unlike rocket
        // there is nothing to classify and nothing to prepend: whatever the
        // server decided T_REPLY or T_EXCEPTION is what the generated client
        // reads.
        let payload = body.freeze().slice(reply.payload_start..);
        let _ = request.reply.send(untransform(&reply.transforms, payload));
        Ok(())
    }

    fn close(&mut self, cause: CloseCause) {
        protocol::close(&self.health, &mut self.in_flight, &mut self.requests, cause);
    }
}

fn merge_persistent(headers: &mut BTreeMap<String, String>, persistent: &BTreeMap<String, String>) {
    for (key, value) in persistent {
        headers.entry(key.clone()).or_insert_with(|| value.clone());
    }
}

/// Undo the transforms in reverse, because the writer applied them forward
/// (`THeader.cpp:554-565,574-595`).
fn untransform(transforms: &[u32], payload: Bytes) -> Result<Bytes, ThriftError> {
    let mut payload = payload;
    for transform in transforms.iter().rev() {
        let algorithm = metadata::transform_algorithm(*transform).ok_or_else(|| {
            ThriftError::Protocol(format!("Unknown TTransform enum value: {transform}"))
        })?;
        payload = compress::decompress(algorithm, payload)
            .map_err(|exception| ThriftError::Protocol(exception.message))?;
    }
    Ok(payload)
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "zlib")]
    use std::io::Write;

    use super::*;

    #[cfg(feature = "zlib")]
    fn zlib(payload: &[u8]) -> Bytes {
        let mut encoder =
            flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(payload).expect("write");
        Bytes::from(encoder.finish().expect("finish"))
    }

    fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn a_persistent_header_survives_the_frame_that_carried_it() {
        let persistent = map(&[("tier", "foo"), ("shared", "persistent")]);
        let mut later = map(&[("shared", "regular")]);
        merge_persistent(&mut later, &persistent);
        assert_eq!(
            later.get("tier").map(String::as_str),
            Some("foo"),
            "a reply carrying no headers of its own still gets the persistent ones"
        );
        assert_eq!(
            later.get("shared").map(String::as_str),
            Some("regular"),
            "and loses to a header the reply named itself"
        );
    }

    #[test]
    fn an_untransformed_payload_passes_through() {
        let payload = Bytes::from_static(b"plain");
        assert_eq!(untransform(&[], payload.clone()).expect("plain"), payload);
    }

    #[cfg(feature = "zlib")]
    #[test]
    fn a_zlib_transform_is_undone() {
        assert_eq!(
            untransform(&[1], zlib(b"compressed")).expect("zlib"),
            Bytes::from_static(b"compressed")
        );
    }

    #[test]
    fn a_deprecated_transform_is_named_in_the_error() {
        let error = untransform(&[3], Bytes::from_static(b"x")).expect_err("snappy");
        assert!(
            error
                .to_string()
                .contains("Unknown TTransform enum value: 3"),
            "{error}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_raw_header_channel_closes_the_descriptors_its_peer_sends() {
        use std::os::fd::AsFd;
        use std::os::fd::AsRawFd;

        use tokio::io::AsyncReadExt;

        let directory =
            tempfile::tempdir_in("/tmp").expect("a directory short enough for a socket");
        let path = directory.path().join("peer.sock");
        let listener = tokio::net::UnixListener::bind(&path).expect("a listener");
        let remote = Remote::Plaintext(crate::io::Endpoint::Unix(path));
        let connection = Connection::spawn(
            &tokio::runtime::Handle::current(),
            Arc::new(ConnectionConfig {
                remote: remote.clone(),
                connect_timeout: None,
                client_metadata: String::new(),
                rocket_upgrade: false,
                rocket: Arc::new(RocketConfig {
                    remote,
                    connect_timeout: None,
                    setup_payload: Bytes::new(),
                    metadata_mime: rocket::frame::METADATA_MIME_COMPACT,
                    metadata_binary: false,
                    unary_response_limit: None,
                }),
            }),
        );
        let (reply, answer) = oneshot::channel();
        connection
            .send(UnaryRequest {
                payload: Bytes::from_static(b"request"),
                envelope_len: 0,
                method_name: "call".to_owned(),
                protocol: ProtocolID::CompactProtocol,
                options: RpcOptions::default(),
                default_timeout: None,
                observe: None,
                reply,
            })
            .expect("the driver runs");

        let (mut peer, _) = listener.accept().await.expect("the channel dials");
        let len = peer.read_u32().await.expect("the request's length");
        let mut request = vec![0; len as usize];
        peer.read_exact(&mut request).await.expect("the request");
        let mut queue = protocol::FrameQueue::default();
        frame::encode_request(
            &mut queue,
            frame::Request {
                seq_id: frame::parse(&request).expect("a header frame").seq_id,
                protocol: ProtocolID::CompactProtocol,
                transforms: &[],
                headers: &BTreeMap::new(),
                payload: Bytes::from_static(b"reply"),
            },
        )
        .expect("the reply fits a frame");
        let framed: Vec<u8> = queue.front_chunks().flatten().copied().collect();
        let (mut watched, sent) = tokio::net::UnixStream::pair().expect("a pair to watch for EOF");
        let written =
            crate::transport::fds::send_with_fds(peer.as_raw_fd(), &framed, &[sent.as_fd()])
                .expect("the reply and its descriptor");
        assert_eq!(written, framed.len(), "the reply goes in one write");
        drop(sent);

        assert_eq!(
            answer.await.expect("an answer").expect("the reply"),
            Bytes::from_static(b"reply")
        );
        let read = tokio::time::timeout(Duration::from_secs(10), watched.read(&mut [0u8; 1]))
            .await
            .expect("the channel closes the descriptor its peer sent")
            .expect("the read");
        assert_eq!(read, 0);
        assert!(connection.good(), "the channel stays open");
    }
}
