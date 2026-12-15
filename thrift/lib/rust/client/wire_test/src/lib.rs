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

//! Drives the real client against a scripted rocket peer, so the frames it puts
//! on the wire and the frames it accepts are both asserted without needing a
//! C++ server. Compatibility with real C++ Thrift is proved separately by the
//! end-to-end test.

use std::ffi::CStr;
use std::io::Cursor;
use std::net::SocketAddr;
use std::time::Duration;

use bytes::Buf;
use bytes::BufMut;
use bytes::Bytes;
use bytes::BytesMut;
use fbthrift::ApplicationException;
use fbthrift::ApplicationExceptionErrorCode;
use fbthrift::ClientStreamElement;
use fbthrift::Deserialize;
use fbthrift::MessageType;
use fbthrift::ProtocolReader;
use fbthrift::ProtocolWriter;
use fbthrift::Transport;
use fbthrift::compact_protocol::CompactProtocol;
use futures::StreamExt;
use futures::stream::BoxStream;
use nativeclient::Check;
use nativeclient::ClientCertificate;
use nativeclient::NativeChannel;
use nativeclient::NativeChannelBuilder;
use nativeclient::Observed;
use nativeclient::RpcOptions;
use nativeclient::ThriftErrorExt;
use nativeclient::Tls;
use rpc_metadata::Checksum;
use rpc_metadata::ChecksumAlgorithm;
use rpc_metadata::ClientPushMetadata;
use rpc_metadata::CodecConfig;
use rpc_metadata::CompressionAlgorithm;
use rpc_metadata::DrainCompleteCode;
use rpc_metadata::DrainCompletePush;
use rpc_metadata::PayloadAnyExceptionMetadata;
use rpc_metadata::PayloadAppUnknownExceptionMetdata;
use rpc_metadata::PayloadDeclaredExceptionMetadata;
use rpc_metadata::PayloadExceptionMetadata;
use rpc_metadata::PayloadExceptionMetadataBase;
use rpc_metadata::PayloadMetadata;
use rpc_metadata::PayloadResponseMetadata;
use rpc_metadata::ProtocolId;
use rpc_metadata::RequestRpcMetadata;
use rpc_metadata::RequestSetupMetadata;
use rpc_metadata::ResponseRpcError;
use rpc_metadata::ResponseRpcErrorCode;
use rpc_metadata::ResponseRpcMetadata;
use rpc_metadata::RpcKind;
use rpc_metadata::ServerPushMetadata;
use rpc_metadata::SetupResponse;
use rpc_metadata::StreamPayloadMetadata;
use rpc_metadata::StreamRpcError;
use rpc_metadata::StreamRpcErrorCode;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;

const FLAG_NEXT: u16 = 1 << 5;
const FLAG_COMPLETE: u16 = 1 << 6;
const FLAG_FOLLOWS: u16 = 1 << 7;
const FLAG_METADATA: u16 = 1 << 8;
const TYPE_SETUP: u8 = 0x01;
const TYPE_REQUEST_RESPONSE: u8 = 0x04;
const TYPE_PAYLOAD: u8 = 0x0a;
const TYPE_ERROR: u8 = 0x0b;
const TYPE_REQUEST_STREAM: u8 = 0x06;
const TYPE_REQUEST_CHANNEL: u8 = 0x07;
const TYPE_REQUEST_N: u8 = 0x08;
const TYPE_CANCEL: u8 = 0x09;
const TYPE_METADATA_PUSH: u8 = 0x0c;
const ROCKET_PROTOCOL_KEY: u32 = 0xf09f_9a80;
const MAX_FRAGMENT: usize = 0xff_ffff - 512;

struct Frame {
    stream: u32,
    #[expect(clippy::struct_field_names, reason = "what RSocket calls it")]
    frame_type: u8,
    flags: u16,
    request_n: Option<u32>,
    metadata: Bytes,
    data: Bytes,
}

async fn read_frame<S: AsyncReadExt + Unpin>(socket: &mut S) -> Frame {
    let mut prefix = [0u8; 3];
    socket.read_exact(&mut prefix).await.expect("frame length");
    let len = ((prefix[0] as usize) << 16) | ((prefix[1] as usize) << 8) | prefix[2] as usize;
    let mut body = vec![0u8; len];
    socket.read_exact(&mut body).await.expect("frame body");
    let mut body = Bytes::from(body);

    let stream = body.get_u32();
    let type_and_flags = body.get_u16();
    let frame_type = (type_and_flags >> 10) as u8;
    let flags = type_and_flags & 0x03ff;
    if frame_type == TYPE_SETUP {
        body.advance(4 + 4 + 4);
        let mime_len = body.get_u8() as usize;
        body.advance(mime_len);
        let mime_len = body.get_u8() as usize;
        body.advance(mime_len);
    }
    let request_n = if matches!(
        frame_type,
        TYPE_REQUEST_STREAM | TYPE_REQUEST_CHANNEL | TYPE_REQUEST_N
    ) {
        Some(body.get_u32())
    } else {
        None
    };
    let metadata = if frame_type == TYPE_METADATA_PUSH {
        body.split_to(body.len())
    } else if flags & FLAG_METADATA != 0 {
        let a = body.get_u8() as usize;
        let b = body.get_u8() as usize;
        let c = body.get_u8() as usize;
        body.split_to((a << 16) | (b << 8) | c)
    } else {
        Bytes::new()
    };
    Frame {
        stream,
        frame_type,
        flags,
        request_n,
        metadata,
        data: body,
    }
}

fn frame_bytes(stream: u32, frame_type: u8, mut flags: u16, metadata: &[u8], data: &[u8]) -> Bytes {
    if !metadata.is_empty() {
        flags |= FLAG_METADATA;
    }
    let body_len =
        6 + if metadata.is_empty() {
            0
        } else {
            3 + metadata.len()
        } + data.len();
    let mut out = BytesMut::with_capacity(3 + body_len);
    out.put_u8(((body_len >> 16) & 0xff) as u8);
    out.put_u8(((body_len >> 8) & 0xff) as u8);
    out.put_u8((body_len & 0xff) as u8);
    out.put_u32(stream);
    out.put_u16((u16::from(frame_type) << 10) | flags);
    if !metadata.is_empty() {
        out.put_u8(((metadata.len() >> 16) & 0xff) as u8);
        out.put_u8(((metadata.len() >> 8) & 0xff) as u8);
        out.put_u8((metadata.len() & 0xff) as u8);
        out.put_slice(metadata);
    }
    out.put_slice(data);
    out.freeze()
}

fn reply_metadata() -> Bytes {
    fbthrift::compact_protocol::serialize(&ResponseRpcMetadata {
        payloadMetadata: Some(PayloadMetadata::responseMetadata(PayloadResponseMetadata {
            ..Default::default()
        })),
        ..Default::default()
    })
}

fn request_message(method: &str, body: &str) -> Bytes {
    fbthrift::serialize!(CompactProtocol<Bytes>, |p: &mut _| {
        p.write_message_begin(method, MessageType::Call, 0);
        p.write_struct_begin("args");
        p.write_field_begin("value", fbthrift::TType::String, 1);
        p.write_string(body);
        p.write_field_end();
        p.write_field_stop();
        p.write_struct_end();
        p.write_message_end();
    })
}

fn strip_envelope(message: &Bytes) -> Bytes {
    let mut de =
        fbthrift::compact_protocol::CompactProtocolDeserializer::new(Cursor::new(message.clone()));
    de.read_message_begin(|_| ()).expect("message begin");
    let consumed =
        <CompactProtocol<Bytes> as fbthrift::Protocol>::into_buffer(de).position() as usize;
    message.slice(consumed..)
}

struct DecodedReply {
    message_type: MessageType,
    method_name: String,
    body: Bytes,
}

fn decode_reply(response: Cursor<Bytes>) -> DecodedReply {
    let bytes = response.into_inner();
    let mut de =
        fbthrift::compact_protocol::CompactProtocolDeserializer::new(Cursor::new(bytes.clone()));
    let (method_name, message_type, _) = de
        .read_message_begin(|name| String::from_utf8_lossy(name).into_owned())
        .expect("message begin");
    let consumed =
        <CompactProtocol<Bytes> as fbthrift::Protocol>::into_buffer(de).position() as usize;
    DecodedReply {
        message_type,
        method_name,
        body: bytes.slice(consumed..),
    }
}

async fn listener() -> (TcpListener, SocketAddr) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("local addr");
    (listener, address)
}

fn channel(address: SocketAddr, pool: bool) -> NativeChannel {
    NativeChannelBuilder::from_sock_addr(address)
        .plaintext()
        .channel_pool(pool)
        .recv_timeout(Duration::from_secs(5))
        .executor(nativeclient::Executor::Handle(
            tokio::runtime::Handle::current(),
        ))
        .build_channel()
        .expect("channel")
}

async fn expect_setup<S: AsyncReadExt + Unpin>(socket: &mut S) -> RequestSetupMetadata {
    let setup = read_frame(socket).await;
    assert_eq!(setup.frame_type, TYPE_SETUP);
    assert_eq!(setup.stream, 0);
    assert!(setup.data.is_empty(), "SETUP carries no data section");
    let key = u32::from_be_bytes(setup.metadata[..4].try_into().expect("key"));
    assert_eq!(key, ROCKET_PROTOCOL_KEY);
    fbthrift::compact_protocol::deserialize(&setup.metadata[4..]).expect("setup metadata")
}

#[fbinit::test]
async fn setup_frame_matches_what_the_cpp_server_expects() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let setup = expect_setup(&mut socket).await;
        let request = read_frame(&mut socket).await;
        let metadata: RequestRpcMetadata =
            fbthrift::compact_protocol::deserialize(&request.metadata).expect("metadata");
        socket
            .write_all(&frame_bytes(
                request.stream,
                TYPE_PAYLOAD,
                FLAG_NEXT | FLAG_COMPLETE,
                &reply_metadata(),
                b"",
            ))
            .await
            .expect("reply");
        (setup, request.frame_type, request.flags, metadata)
    });

    let channel = channel(address, false);
    channel
        .call(
            c"Svc",
            c"Svc.echo",
            request_message("echo", "hi"),
            RpcOptions::builder()
                .timeout(Duration::from_millis(1234))
                .build(),
        )
        .await
        .expect("call");

    let (setup, frame_type, flags, metadata) = server.await.expect("server");
    assert_eq!(setup.minVersion, Some(8));
    assert_eq!(setup.maxVersion, Some(10));
    assert_eq!(setup.interfaceKind, None);
    assert!(
        setup
            .clientMetadata
            .and_then(|client| client.agent)
            .is_some(),
        "client agent is advertised"
    );

    assert_eq!(frame_type, TYPE_REQUEST_RESPONSE);
    assert_eq!(flags & FLAG_METADATA, FLAG_METADATA);
    assert_eq!(flags & FLAG_FOLLOWS, 0);
    assert_eq!(metadata.protocol, Some(ProtocolId::COMPACT));
    assert_eq!(metadata.name.as_deref(), Some("echo"));
    assert_eq!(metadata.kind, Some(RpcKind::SINGLE_REQUEST_SINGLE_RESPONSE));
    assert_eq!(metadata.clientTimeoutMs, Some(1234));
}

#[fbinit::test]
async fn request_data_is_the_envelope_stripped_args() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        expect_setup(&mut socket).await;
        let request = read_frame(&mut socket).await;
        socket
            .write_all(&frame_bytes(
                request.stream,
                TYPE_PAYLOAD,
                FLAG_NEXT | FLAG_COMPLETE,
                &reply_metadata(),
                &request.data,
            ))
            .await
            .expect("reply");
        request.data
    });

    let message = request_message("echo", "payload");
    let channel = channel(address, false);
    let response = channel
        .call(c"Svc", c"Svc.echo", message.clone(), RpcOptions::default())
        .await
        .expect("call");

    let sent = server.await.expect("server");
    let envelope_len = message.len() - sent.len();
    assert!(envelope_len > 0, "an envelope was stripped");
    assert_eq!(sent, message.slice(envelope_len..));

    let reply = decode_reply(response);
    assert_eq!(reply.message_type, MessageType::Reply);
    assert_eq!(reply.method_name, "echo");
    assert_eq!(reply.body, sent);
}

#[fbinit::test]
async fn oversized_request_is_fragmented_and_reassembles() {
    let big = "x".repeat(MAX_FRAGMENT + 4096);
    let (listener, address) = listener().await;
    let expected = big.clone();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        expect_setup(&mut socket).await;

        let mut frames = 0;
        let mut data = BytesMut::new();
        let mut metadata = BytesMut::new();
        let mut stream;
        loop {
            let frame = read_frame(&mut socket).await;
            frames += 1;
            stream = frame.stream;
            if frames == 1 {
                assert_eq!(frame.frame_type, TYPE_REQUEST_RESPONSE);
                assert_ne!(frame.flags & FLAG_FOLLOWS, 0, "first fragment has FOLLOWS");
            } else {
                assert_eq!(frame.frame_type, TYPE_PAYLOAD);
                assert_ne!(frame.flags & FLAG_NEXT, 0, "fragments carry NEXT");
                assert_eq!(frame.flags & FLAG_COMPLETE, 0, "requests never COMPLETE");
            }
            let follows = frame.flags & FLAG_FOLLOWS != 0;
            metadata.put_slice(&frame.metadata);
            data.put_slice(&frame.data);
            if !follows {
                break;
            }
        }
        let metadata: RequestRpcMetadata =
            fbthrift::compact_protocol::deserialize(&metadata[..]).expect("metadata");
        socket
            .write_all(&frame_bytes(
                stream,
                TYPE_PAYLOAD,
                FLAG_NEXT | FLAG_COMPLETE,
                &reply_metadata(),
                b"",
            ))
            .await
            .expect("reply");
        (frames, metadata, data.freeze())
    });

    let message = request_message("echo", &big);
    let channel = channel(address, false);
    channel
        .call(c"Svc", c"Svc.echo", message.clone(), RpcOptions::default())
        .await
        .expect("call");

    let (frames, metadata, data) = server.await.expect("server");
    assert!(frames >= 2, "payload was fragmented, got {frames} frames");
    assert_eq!(metadata.name.as_deref(), Some("echo"));
    assert_eq!(
        data,
        strip_envelope(&message),
        "the fragments reassemble to exactly the envelope-stripped args"
    );
    assert!(
        data.windows(expected.len())
            .any(|w| w == expected.as_bytes()),
        "the whole argument arrived"
    );
}

#[fbinit::test]
async fn fragmented_response_reassembles() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        expect_setup(&mut socket).await;
        let request = read_frame(&mut socket).await;
        let metadata = reply_metadata();
        socket
            .write_all(&frame_bytes(
                request.stream,
                TYPE_PAYLOAD,
                FLAG_NEXT | FLAG_FOLLOWS,
                &metadata,
                b"first",
            ))
            .await
            .expect("first fragment");
        socket
            .write_all(&frame_bytes(
                request.stream,
                TYPE_PAYLOAD,
                FLAG_NEXT | FLAG_FOLLOWS,
                b"",
                b"-second",
            ))
            .await
            .expect("second fragment");
        socket
            .write_all(&frame_bytes(
                request.stream,
                TYPE_PAYLOAD,
                FLAG_NEXT | FLAG_COMPLETE,
                b"",
                b"-third",
            ))
            .await
            .expect("last fragment");
    });

    let channel = channel(address, false);
    let response = channel
        .call(
            c"Svc",
            c"Svc.echo",
            request_message("echo", "hi"),
            RpcOptions::default(),
        )
        .await
        .expect("call");
    server.await.expect("server");

    let reply = decode_reply(response);
    assert_eq!(reply.message_type, MessageType::Reply);
    assert_eq!(reply.body, Bytes::from_static(b"first-second-third"));
}

async fn reply_with_exception_metadata(metadata: PayloadExceptionMetadataBase) -> DecodedReply {
    let (listener, address) = listener().await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        expect_setup(&mut socket).await;
        let request = read_frame(&mut socket).await;
        let response = fbthrift::compact_protocol::serialize(&ResponseRpcMetadata {
            payloadMetadata: Some(PayloadMetadata::exceptionMetadata(metadata)),
            ..Default::default()
        });
        socket
            .write_all(&frame_bytes(
                request.stream,
                TYPE_PAYLOAD,
                FLAG_NEXT | FLAG_COMPLETE,
                &response,
                b"serialized-exception",
            ))
            .await
            .expect("reply");
    });

    let channel = channel(address, false);
    let response = channel
        .call(
            c"Svc",
            c"Svc.boom",
            request_message("boom", ""),
            RpcOptions::default(),
        )
        .await
        .expect("call");
    server.await.expect("server");
    decode_reply(response)
}

#[fbinit::test]
async fn declared_exception_arrives_as_a_reply() {
    let reply = reply_with_exception_metadata(PayloadExceptionMetadataBase {
        name_utf8: Some("MyException".to_owned()),
        what_utf8: Some("declared".to_owned()),
        metadata: Some(PayloadExceptionMetadata::declaredException(
            PayloadDeclaredExceptionMetadata {
                ..Default::default()
            },
        )),
        ..Default::default()
    })
    .await;
    assert_eq!(reply.message_type, MessageType::Reply);
    assert_eq!(reply.body, Bytes::from_static(b"serialized-exception"));
}

#[fbinit::test]
async fn undeclared_exception_arrives_as_an_application_exception() {
    let reply = reply_with_exception_metadata(PayloadExceptionMetadataBase {
        what_utf8: Some("handler blew up".to_owned()),
        metadata: Some(PayloadExceptionMetadata::appUnknownException(
            PayloadAppUnknownExceptionMetdata::default(),
        )),
        ..Default::default()
    })
    .await;
    assert_eq!(reply.message_type, MessageType::Exception);
    let mut de = fbthrift::compact_protocol::CompactProtocolDeserializer::new(Cursor::new(
        reply.body.clone(),
    ));
    let exception = ApplicationException::rs_thrift_read(&mut de).expect("exception");
    assert_eq!(exception.message, "handler blew up");
    assert_eq!(exception.type_, ApplicationExceptionErrorCode::Unknown);
}

/// A reply carrying `PayloadExceptionMetadata::anyException`, the way a C++
/// server (rocket protocol 10 and up) sends an exception it was handed in the
/// `anyext`/`anyex` headers: a `SemiAnyStruct` in place of the payload,
/// serialized with the request's protocol.
async fn reply_with_any_exception(
    payload: Vec<u8>,
    compressed: bool,
    proxied: bool,
) -> (DecodedReply, Option<nativeclient::ResponseObservation>) {
    let (listener, address) = listener().await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        expect_setup(&mut socket).await;
        let request = read_frame(&mut socket).await;
        let metadata = fbthrift::compact_protocol::serialize(&ResponseRpcMetadata {
            payloadMetadata: Some(PayloadMetadata::exceptionMetadata(
                PayloadExceptionMetadataBase {
                    name_utf8: Some(FORWARDED_URI.to_owned()),
                    what_utf8: Some("forwarded by the proxy".to_owned()),
                    metadata: Some(PayloadExceptionMetadata::anyException(
                        PayloadAnyExceptionMetadata::default(),
                    )),
                    ..Default::default()
                },
            )),
            compression: compressed.then_some(CompressionAlgorithm::ZSTD),
            proxiedPayloadMetadata: proxied.then(Default::default),
            ..Default::default()
        });
        let payload = if compressed {
            zstd::stream::encode_all(&payload[..], 3).expect("compress")
        } else {
            payload
        };
        socket
            .write_all(&frame_bytes(
                request.stream,
                TYPE_PAYLOAD,
                FLAG_NEXT | FLAG_COMPLETE,
                &metadata,
                &payload,
            ))
            .await
            .expect("reply");
    });

    let response = nativeclient::ResponseHandle::default();
    let options = RpcOptions::builder()
        .observe_response(response.clone())
        .build();
    let channel = channel(address, false);
    let reply = channel
        .call(c"Svc", c"Svc.boom", request_message("boom", ""), options)
        .await
        .expect("call");
    server.await.expect("server");
    (decode_reply(reply), response.observation())
}

const FORWARDED_URI: &str = "facebook.com/thrift/test/Forwarded";

fn forwarded_any(data: &[u8]) -> Vec<u8> {
    // The protocol is left unset, which is what a C++ server does when the
    // request was compact: the data is compact too.
    fbthrift::compact_protocol::serialize(&any_rep::SemiAnyStruct {
        r#type: type_rep::TypeStruct {
            name: standard::TypeName::exceptionType(standard::TypeUri::uri(
                FORWARDED_URI.to_owned(),
            )),
            ..Default::default()
        },
        data: data.to_vec(),
        ..Default::default()
    })
    .to_vec()
}

fn application_exception(reply: &DecodedReply) -> ApplicationException {
    assert_eq!(reply.message_type, MessageType::Exception);
    let mut de = fbthrift::compact_protocol::CompactProtocolDeserializer::new(Cursor::new(
        reply.body.clone(),
    ));
    ApplicationException::rs_thrift_read(&mut de).expect("exception")
}

#[fbinit::test]
async fn an_any_exception_is_decoded_for_the_caller() {
    // Big and repetitive enough to be worth compressing, which is how C++
    // found out it was decoding the `SemiAnyStruct` before decompressing it.
    let data = b"the forwarded exception, compact-serialized".repeat(64);
    for (compressed, proxied) in [(false, false), (true, false), (false, true)] {
        let (reply, observation) =
            reply_with_any_exception(forwarded_any(&data), compressed, proxied).await;
        let exception = application_exception(&reply);
        assert_eq!(
            exception.message, "forwarded by the proxy",
            "the call fails with the message, as it does in C++"
        );
        assert_eq!(exception.type_, ApplicationExceptionErrorCode::Unknown);

        let observation = observation.expect("a reply arrived");
        let any = observation
            .any_exception()
            .unwrap_or_else(|| panic!("compressed={compressed} proxied={proxied}: no Any"));
        assert_eq!(any.type_uri(), Some(FORWARDED_URI));
        assert_eq!(
            any.any().protocol,
            type_rep::ProtocolUnion::standard(standard::StandardProtocol::Compact),
            "an unset protocol is the request's own"
        );
        assert_eq!(any.any().data, data);
        assert_eq!(any.proxied(), proxied);
    }
}

#[fbinit::test]
async fn an_unreadable_any_exception_fails_the_call_as_cpp_does() {
    let (reply, observation) =
        reply_with_any_exception(b"\xff\xff\xff not an any".to_vec(), false, false).await;
    let exception = application_exception(&reply);
    assert!(
        exception
            .message
            .starts_with("anyException deserialization failure: "),
        "{}",
        exception.message
    );
    assert_eq!(
        observation.and_then(|o| o.any_exception().cloned()),
        None,
        "there is no exception to read"
    );
}

#[fbinit::test]
async fn error_frame_becomes_a_typed_application_exception() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        expect_setup(&mut socket).await;
        let request = read_frame(&mut socket).await;
        let error = fbthrift::compact_protocol::serialize(&ResponseRpcError {
            code: Some(ResponseRpcErrorCode::OVERLOAD),
            what_utf8: Some("too busy".to_owned()),
            ..Default::default()
        });
        let mut data = BytesMut::new();
        data.put_u32(0x0000_0202);
        data.put_slice(&error);
        socket
            .write_all(&frame_bytes(request.stream, TYPE_ERROR, 0, b"", &data))
            .await
            .expect("error frame");
    });

    let channel = channel(address, false);
    let response = channel
        .call(
            c"Svc",
            c"Svc.echo",
            request_message("echo", ""),
            RpcOptions::default(),
        )
        .await
        .expect("call");
    server.await.expect("server");

    let reply = decode_reply(response);
    assert_eq!(reply.message_type, MessageType::Exception);
    let mut de =
        fbthrift::compact_protocol::CompactProtocolDeserializer::new(Cursor::new(reply.body));
    let exception = ApplicationException::rs_thrift_read(&mut de).expect("exception");
    assert_eq!(exception.type_, ApplicationExceptionErrorCode::Loadshedding);
    assert_eq!(exception.message, "too busy");
}

async fn shed_the_first_request(listener: tokio::net::TcpListener) -> Frame {
    let (mut socket, _) = listener.accept().await.expect("accept");
    expect_setup(&mut socket).await;
    let request = read_frame(&mut socket).await;
    let error = fbthrift::compact_protocol::serialize(&ResponseRpcError {
        code: Some(ResponseRpcErrorCode::OVERLOAD),
        what_utf8: Some("too busy".to_owned()),
        ..Default::default()
    });
    let mut data = BytesMut::new();
    data.put_u32(0x0000_0202);
    data.put_slice(&error);
    socket
        .write_all(&frame_bytes(request.stream, TYPE_ERROR, 0, b"", &data))
        .await
        .expect("error frame");
    let closing = read_frame(&mut socket).await;
    assert_eq!(closing.stream, request.stream);
    closing
}

fn assert_canceled(closing: Frame) {
    assert_eq!(closing.frame_type, TYPE_ERROR);
    let mut data = closing.data;
    assert_eq!(data.get_u32(), 0x0000_0203, "CANCELED");
    assert!(data.is_empty(), "with no data, as C++ sends it");
}

fn assert_shed(initial: Cursor<Bytes>) {
    let reply = decode_reply(initial);
    assert_eq!(reply.message_type, MessageType::Exception);
    let mut de =
        fbthrift::compact_protocol::CompactProtocolDeserializer::new(Cursor::new(reply.body));
    let exception = ApplicationException::rs_thrift_read(&mut de).expect("exception");
    assert_eq!(exception.type_, ApplicationExceptionErrorCode::Loadshedding);
    assert_eq!(exception.message, "too busy");
}

#[fbinit::test]
async fn a_stream_shed_before_it_opens_raises_a_typed_exception() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(shed_the_first_request(listener));

    let (initial, mut chunks) = channel(address, false)
        .call_stream(
            c"Svc",
            c"Svc.count",
            request_message("count", ""),
            RpcOptions::default(),
        )
        .await
        .expect("the exception comes as the initial response");
    assert_shed(initial);
    assert!(chunks.next().await.is_none(), "and the stream just ends");
    drop(chunks);
    assert_eq!(server.await.expect("server").frame_type, TYPE_CANCEL);
}

#[fbinit::test]
async fn a_sink_shed_before_it_opens_raises_a_typed_exception() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(shed_the_first_request(listener));

    let channel = channel(address, false);
    let reply = channel
        .call_sink(
            c"Svc",
            c"Svc.collect",
            request_message("collect", ""),
            RpcOptions::default(),
        )
        .await
        .expect("the exception comes as the initial response");
    assert_shed(reply.initial_response);
    drop(reply.sink_processor);
    drop(channel);
    assert_canceled(server.await.expect("server"));
}

#[fbinit::test]
async fn a_bidi_stream_shed_before_it_opens_raises_a_typed_exception() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(shed_the_first_request(listener));

    let channel = channel(address, false);
    let mut reply = channel
        .call_bidirectional(
            c"Svc",
            c"Svc.exchange",
            request_message("exchange", ""),
            RpcOptions::default(),
        )
        .await
        .expect("the exception comes as the initial response");
    assert_shed(reply.initial_response);
    assert!(
        reply.stream.next().await.is_none(),
        "and the stream just ends"
    );
    drop(reply.stream);
    drop(reply.sink_processor);
    drop(channel);
    assert_canceled(server.await.expect("server"));
}

async fn open_with_undecodable_metadata(listener: tokio::net::TcpListener) -> Frame {
    let (mut socket, _) = listener.accept().await.expect("accept");
    expect_setup(&mut socket).await;
    let request = read_frame(&mut socket).await;
    socket
        .write_all(&frame_bytes(
            request.stream,
            TYPE_PAYLOAD,
            FLAG_NEXT,
            b"\x1f",
            b"",
        ))
        .await
        .expect("first response");
    let closing = read_frame(&mut socket).await;
    assert_eq!(closing.stream, request.stream);
    closing
}

#[fbinit::test]
async fn a_stream_whose_first_response_does_not_decode_is_canceled() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(open_with_undecodable_metadata(listener));

    let opened = channel(address, false)
        .call_stream(
            c"Svc",
            c"Svc.count",
            request_message("count", ""),
            RpcOptions::default(),
        )
        .await;
    assert!(opened.is_err(), "the call fails");
    assert_eq!(server.await.expect("server").frame_type, TYPE_CANCEL);
}

#[fbinit::test]
async fn a_sink_whose_first_response_does_not_decode_is_canceled() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(open_with_undecodable_metadata(listener));

    let opened = channel(address, false)
        .call_sink(
            c"Svc",
            c"Svc.collect",
            request_message("collect", ""),
            RpcOptions::default(),
        )
        .await;
    assert!(opened.is_err(), "the call fails");
    assert_canceled(server.await.expect("server"));
}

#[fbinit::test]
async fn a_bidi_stream_whose_first_response_does_not_decode_is_canceled() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(open_with_undecodable_metadata(listener));

    let opened = channel(address, false)
        .call_bidirectional(
            c"Svc",
            c"Svc.exchange",
            request_message("exchange", ""),
            RpcOptions::default(),
        )
        .await;
    assert!(opened.is_err(), "the call fails");
    assert_canceled(server.await.expect("server"));
}

async fn open_with_invalid_payload_metadata(
    listener: tokio::net::TcpListener,
    frames: usize,
) -> Vec<Frame> {
    let (mut socket, _) = listener.accept().await.expect("accept");
    expect_setup(&mut socket).await;
    let request = read_frame(&mut socket).await;
    let metadata = fbthrift::compact_protocol::serialize(&ResponseRpcMetadata {
        payloadMetadata: Some(PayloadMetadata::default()),
        ..Default::default()
    });
    socket
        .write_all(&frame_bytes(
            request.stream,
            TYPE_PAYLOAD,
            FLAG_NEXT,
            &metadata,
            b"",
        ))
        .await
        .expect("first response");
    let mut closing = Vec::with_capacity(frames);
    for _ in 0..frames {
        let frame = read_frame(&mut socket).await;
        assert_eq!(frame.stream, request.stream);
        closing.push(frame);
    }
    closing
}

fn assert_invalid_payload_metadata(initial: Cursor<Bytes>) {
    let exception = application_exception(&decode_reply(initial));
    assert_eq!(exception.type_, ApplicationExceptionErrorCode::Unknown);
    assert_eq!(exception.message, "Invalid payload metadata type");
}

fn assert_process_first_response_error(closing: Frame) {
    assert_eq!(closing.frame_type, TYPE_ERROR);
    let mut data = closing.data;
    assert_eq!(data.get_u32(), 0x0000_0201, "APPLICATION_ERROR");
    assert_eq!(
        data,
        &b"apache::thrift::TApplicationException: process first response error"[..]
    );
}

#[fbinit::test]
async fn a_stream_whose_first_response_is_rejected_is_canceled() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(open_with_invalid_payload_metadata(listener, 1));

    let (initial, mut chunks) = channel(address, false)
        .call_stream(
            c"Svc",
            c"Svc.count",
            request_message("count", ""),
            RpcOptions::default(),
        )
        .await
        .expect("the exception comes as the initial response");
    assert_invalid_payload_metadata(initial);
    assert!(chunks.next().await.is_none(), "and the stream just ends");
    let mut closing = server.await.expect("server").into_iter();
    assert_eq!(closing.next().expect("a CANCEL").frame_type, TYPE_CANCEL);
}

#[fbinit::test]
async fn a_sink_whose_first_response_is_rejected_is_failed() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(open_with_invalid_payload_metadata(listener, 1));

    let channel = channel(address, false);
    let reply = channel
        .call_sink(
            c"Svc",
            c"Svc.collect",
            request_message("collect", ""),
            RpcOptions::default(),
        )
        .await
        .expect("the exception comes as the initial response");
    assert_invalid_payload_metadata(reply.initial_response);
    drop(reply.sink_processor);
    let mut closing = server.await.expect("server").into_iter();
    assert_process_first_response_error(closing.next().expect("an ERROR"));
}

#[fbinit::test]
async fn a_bidi_stream_whose_first_response_is_rejected_is_ended() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(open_with_invalid_payload_metadata(listener, 2));

    let channel = channel(address, false);
    let reply = channel
        .call_bidirectional(
            c"Svc",
            c"Svc.exchange",
            request_message("exchange", ""),
            RpcOptions::default(),
        )
        .await
        .expect("the exception comes as the initial response");
    assert_invalid_payload_metadata(reply.initial_response);
    drop(reply.stream);
    drop(reply.sink_processor);
    let mut closing = server.await.expect("server").into_iter();
    assert_eq!(closing.next().expect("a CANCEL").frame_type, TYPE_CANCEL);
    assert_process_first_response_error(closing.next().expect("then an ERROR"));
}

async fn open_with_mismatched_checksum(listener: tokio::net::TcpListener) -> Frame {
    let (mut socket, _) = listener.accept().await.expect("accept");
    expect_setup(&mut socket).await;
    let request = read_frame(&mut socket).await;
    let metadata = fbthrift::compact_protocol::serialize(&ResponseRpcMetadata {
        payloadMetadata: Some(PayloadMetadata::responseMetadata(
            PayloadResponseMetadata::default(),
        )),
        checksum: Some(Checksum {
            algorithm: ChecksumAlgorithm::XXH3_64,
            checksum: 1,
            salt: 0,
            ..Default::default()
        }),
        ..Default::default()
    });
    socket
        .write_all(&frame_bytes(
            request.stream,
            TYPE_PAYLOAD,
            FLAG_NEXT,
            &metadata,
            b"",
        ))
        .await
        .expect("first response");
    let closing = tokio::time::timeout(std::time::Duration::from_secs(5), read_frame(&mut socket))
        .await
        .expect("the client answers at once");
    assert_eq!(closing.stream, request.stream);
    closing
}

fn assert_checksum_mismatch(initial: Cursor<Bytes>) {
    let exception = application_exception(&decode_reply(initial));
    assert_eq!(
        exception.type_,
        ApplicationExceptionErrorCode::ChecksumMismatch
    );
    assert_eq!(exception.message, "Checksum mismatch");
}

#[fbinit::test]
async fn a_stream_whose_first_response_fails_its_checksum_is_canceled() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(open_with_mismatched_checksum(listener));

    let (initial, chunks) = channel(address, false)
        .call_stream(
            c"Svc",
            c"Svc.count",
            request_message("count", ""),
            RpcOptions::default(),
        )
        .await
        .expect("the exception comes as the initial response");
    assert_checksum_mismatch(initial);
    assert_eq!(server.await.expect("server").frame_type, TYPE_CANCEL);
    drop(chunks);
}

#[fbinit::test]
async fn a_sink_whose_first_response_fails_its_checksum_is_canceled() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(open_with_mismatched_checksum(listener));

    let channel = channel(address, false);
    let reply = channel
        .call_sink(
            c"Svc",
            c"Svc.collect",
            request_message("collect", ""),
            RpcOptions::default(),
        )
        .await
        .expect("the exception comes as the initial response");
    assert_checksum_mismatch(reply.initial_response);
    assert_canceled(server.await.expect("server"));
    drop(reply.sink_processor);
}

#[fbinit::test]
async fn a_bidi_stream_whose_first_response_fails_its_checksum_is_canceled() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(open_with_mismatched_checksum(listener));

    let channel = channel(address, false);
    let reply = channel
        .call_bidirectional(
            c"Svc",
            c"Svc.exchange",
            request_message("exchange", ""),
            RpcOptions::default(),
        )
        .await
        .expect("the exception comes as the initial response");
    assert_checksum_mismatch(reply.initial_response);
    assert_canceled(server.await.expect("server"));
    drop(reply.stream);
    drop(reply.sink_processor);
}

async fn open_without_next(listener: tokio::net::TcpListener, requests: usize) -> bool {
    let (mut socket, _) = listener.accept().await.expect("accept");
    expect_setup(&mut socket).await;
    let mut opening = None;
    for _ in 0..requests {
        let request = read_frame(&mut socket).await;
        if request.frame_type != TYPE_REQUEST_RESPONSE {
            opening = Some(request.stream);
        }
    }
    socket
        .write_all(&frame_bytes(
            opening.expect("a streaming request"),
            TYPE_PAYLOAD,
            FLAG_COMPLETE,
            &reply_metadata(),
            b"",
        ))
        .await
        .expect("first response");
    let closed = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        socket.read(&mut [0u8; 64]),
    )
    .await;
    matches!(closed, Ok(Ok(0)))
}

fn assert_missing_initial_response(error: impl std::fmt::Display) {
    assert!(
        format!("{error:#}").contains("missing initial response"),
        "unexpected error: {error:#}"
    );
}

#[fbinit::test]
async fn a_stream_opened_without_next_closes_the_connection() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(open_without_next(listener, 2));

    let channel = channel(address, false);
    let unary = channel.call(
        c"Svc",
        c"Svc.echo",
        request_message("echo", ""),
        RpcOptions::default(),
    );
    let stream = channel.call_stream(
        c"Svc",
        c"Svc.count",
        request_message("count", ""),
        RpcOptions::default(),
    );
    let (unary, stream) = futures::join!(unary, stream);
    assert_missing_initial_response(stream.err().expect("the stream fails"));
    let error = unary.expect_err("and so does every other call on the connection");
    assert!(
        format!("{error:#}").contains("Streaming contract violation"),
        "unexpected error: {error:#}"
    );
    assert!(
        server.await.expect("server"),
        "the connection closes with nothing more sent"
    );
}

#[fbinit::test]
async fn a_sink_opened_without_next_closes_the_connection() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(open_without_next(listener, 1));

    let channel = channel(address, false);
    let opened = channel
        .call_sink(
            c"Svc",
            c"Svc.collect",
            request_message("collect", ""),
            RpcOptions::default(),
        )
        .await;
    assert_missing_initial_response(opened.err().expect("the sink fails"));
    assert!(
        server.await.expect("server"),
        "the connection closes with nothing more sent"
    );
}

#[fbinit::test]
async fn a_bidi_stream_opened_without_next_closes_the_connection() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(open_without_next(listener, 1));

    let channel = channel(address, false);
    let opened = channel
        .call_bidirectional(
            c"Svc",
            c"Svc.exchange",
            request_message("exchange", ""),
            RpcOptions::default(),
        )
        .await;
    assert_missing_initial_response(opened.err().expect("the bidi stream fails"));
    assert!(
        server.await.expect("server"),
        "the connection closes with nothing more sent"
    );
}

#[fbinit::test]
async fn unexpected_error_code_ends_the_call_with_an_application_exception() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        expect_setup(&mut socket).await;
        let request = read_frame(&mut socket).await;
        let mut data = BytesMut::new();
        data.put_u32(0x0000_0201);
        socket
            .write_all(&frame_bytes(request.stream, TYPE_ERROR, 0, b"", &data))
            .await
            .expect("error frame");
    });

    let channel = channel(address, false);
    let response = channel
        .call(
            c"Svc",
            c"Svc.echo",
            request_message("echo", ""),
            RpcOptions::default(),
        )
        .await
        .expect("the server answered, if not the way it should have");
    server.await.expect("server");
    let exception = application_exception(&decode_reply(response));
    assert_eq!(
        exception.message, "Unexpected error frame type: 513",
        "APPLICATION_ERROR is not a reply, and C++ raises a TApplicationException that says so \
         (`decodeResponseError`) rather than failing the call like a dropped connection"
    );
    assert_eq!(exception.type_, ApplicationExceptionErrorCode::Unknown);
}

#[fbinit::test]
async fn an_unexpected_error_code_opens_a_bidi_stream_with_an_application_exception() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        expect_setup(&mut socket).await;
        let request = read_frame(&mut socket).await;
        let mut data = BytesMut::new();
        data.put_u32(0x0000_0201);
        socket
            .write_all(&frame_bytes(request.stream, TYPE_ERROR, 0, b"", &data))
            .await
            .expect("error frame");
        let _ = socket.read(&mut [0u8; 64]).await;
    });

    let channel = channel(address, false);
    let reply = channel
        .call_bidirectional(
            c"Svc",
            c"Svc.exchange",
            request_message("exchange", ""),
            RpcOptions::default(),
        )
        .await
        .expect("the server answered, if not the way it should have");
    let exception = application_exception(&decode_reply(reply.initial_response));
    assert_eq!(
        exception.message, "Unexpected error frame type: 513",
        "C++ makes the same exception of this frame for a bidi stream as for any other call \
         (`FirstRequestProcessorBiDi::onFirstResponseError`)"
    );
    assert_eq!(exception.type_, ApplicationExceptionErrorCode::Unknown);
    drop(reply.sink_processor);
    drop(reply.stream);
    drop(channel);
    server.await.expect("server");
}

#[fbinit::test]
async fn concurrent_calls_are_demultiplexed() {
    const CALLS: usize = 64;
    let (listener, address) = listener().await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        expect_setup(&mut socket).await;
        let mut pending = Vec::new();
        for _ in 0..CALLS {
            let request = read_frame(&mut socket).await;
            pending.push((request.stream, request.data));
        }
        // Answer in reverse order because responses don't arrive in request
        // order.
        for (stream, data) in pending.into_iter().rev() {
            socket
                .write_all(&frame_bytes(
                    stream,
                    TYPE_PAYLOAD,
                    FLAG_NEXT | FLAG_COMPLETE,
                    &reply_metadata(),
                    &data,
                ))
                .await
                .expect("reply");
        }
    });

    let channel = channel(address, false);
    let calls = (0..CALLS).map(|index| {
        let message = request_message("echo", &format!("call-{index}"));
        let expected = message.slice(0..);
        let future = channel.call(c"Svc", c"Svc.echo", message, RpcOptions::default());
        async move { (expected, future.await.expect("call")) }
    });
    let results = futures::future::join_all(calls).await;
    server.await.expect("server");

    for (sent, response) in results {
        let reply = decode_reply(response);
        assert!(
            sent.ends_with(&reply.body),
            "each reply carries its own request's payload"
        );
    }
}

#[fbinit::test]
async fn timeout_fails_only_the_slow_call() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        expect_setup(&mut socket).await;
        // Leave the first request unanswered; the client must time it out and
        // keep the connection usable. C++ sends no CANCEL for a timed-out
        // request-response, so the next frame must be the second request.
        let slow = read_frame(&mut socket).await;
        assert_eq!(slow.frame_type, TYPE_REQUEST_RESPONSE);
        let next = read_frame(&mut socket).await;
        assert_eq!(
            next.frame_type, TYPE_REQUEST_RESPONSE,
            "a unary timeout must not put a CANCEL frame on the wire"
        );
        socket
            .write_all(&frame_bytes(
                next.stream,
                TYPE_PAYLOAD,
                FLAG_NEXT | FLAG_COMPLETE,
                &reply_metadata(),
                b"late",
            ))
            .await
            .expect("reply");
    });

    let channel = channel(address, false);
    let options = RpcOptions::builder()
        .timeout(Duration::from_millis(150))
        .build();
    let error = channel
        .call(
            c"Svc",
            c"Svc.slow",
            request_message("slow", ""),
            options.clone(),
        )
        .await
        .expect_err("must time out");
    assert_eq!(error.to_string(), "TTransportException: Timed out");

    let response = channel
        .call(
            c"Svc",
            c"Svc.echo",
            request_message("echo", ""),
            RpcOptions::default(),
        )
        .await
        .expect("channel still works");
    server.await.expect("server");
    assert_eq!(decode_reply(response).body, Bytes::from_static(b"late"));
}

#[fbinit::test]
async fn peer_hangup_fails_in_flight_calls() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        expect_setup(&mut socket).await;
        read_frame(&mut socket).await;
        socket.shutdown().await.expect("shutdown");
    });

    let channel = channel(address, false);
    let error = channel
        .call(
            c"Svc",
            c"Svc.echo",
            request_message("echo", ""),
            RpcOptions::default(),
        )
        .await
        .expect_err("hangup fails the call");
    server.await.expect("server");
    assert!(
        error.to_string().contains("closed the connection"),
        "got {error}"
    );
    assert!(!channel.good());
}

#[fbinit::test]
async fn connect_failure_reports_the_peer() {
    let (listener, address) = listener().await;
    drop(listener);

    let channel = channel(address, false);
    let error = channel
        .call(
            c"Svc",
            c"Svc.echo",
            request_message("echo", ""),
            RpcOptions::default(),
        )
        .await
        .expect_err("nothing is listening");
    assert!(
        error.to_string().contains(&address.to_string()),
        "got {error}"
    );
    assert!(!channel.good());
}

#[fbinit::test]
async fn a_serving_peer_leaves_the_channel_good() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        expect_setup(&mut socket).await;
        let request = read_frame(&mut socket).await;
        socket
            .write_all(&frame_bytes(
                request.stream,
                TYPE_PAYLOAD,
                FLAG_NEXT | FLAG_COMPLETE,
                &reply_metadata(),
                b"hi",
            ))
            .await
            .expect("reply");
        socket
    });

    let channel = channel(address, false);
    assert!(channel.good());
    let response = channel
        .call(
            c"Svc",
            c"Svc.echo",
            request_message("echo", ""),
            RpcOptions::default(),
        )
        .await
        .expect("call");
    let _socket = server.await.expect("server");
    assert_eq!(decode_reply(response).body, Bytes::from_static(b"hi"));
    assert!(channel.good());
}

async fn hangs_up_once_then_serves(listener: TcpListener) -> tokio::net::TcpStream {
    let (mut socket, _) = listener.accept().await.expect("first accept");
    expect_setup(&mut socket).await;
    read_frame(&mut socket).await;
    socket.shutdown().await.expect("shutdown");

    let (mut socket, _) = listener.accept().await.expect("second accept");
    expect_setup(&mut socket).await;
    let request = read_frame(&mut socket).await;
    socket
        .write_all(&frame_bytes(
            request.stream,
            TYPE_PAYLOAD,
            FLAG_NEXT | FLAG_COMPLETE,
            &reply_metadata(),
            b"served",
        ))
        .await
        .expect("reply");
    socket
}

fn reconnecting(address: SocketAddr) -> nativeclient::ReconnectingChannel<NativeChannel> {
    let handle = tokio::runtime::Handle::current();
    nativeclient::ReconnectingChannel::new(move || {
        Ok(NativeChannelBuilder::from_sock_addr(address)
            .plaintext()
            .channel_pool(false)
            .recv_timeout(Duration::from_secs(5))
            .executor(nativeclient::Executor::Handle(handle.clone()))
            .build_channel()?)
    })
    .expect("the first channel builds")
}

#[fbinit::test]
async fn a_reconnecting_channel_dials_again_after_a_hangup() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(hangs_up_once_then_serves(listener));
    let channel = reconnecting(address);

    // The check is lazy, so the request already on the wire when the peer went
    // away still fails. Only the one after it gets the new connection.
    let error = channel
        .call(
            c"Svc",
            c"Svc.echo",
            request_message("echo", ""),
            RpcOptions::default(),
        )
        .await
        .expect_err("hangup fails the call in flight");
    assert!(
        error.to_string().contains("closed the connection"),
        "got {error}"
    );

    let response = channel
        .call(
            c"Svc",
            c"Svc.echo",
            request_message("echo", ""),
            RpcOptions::default(),
        )
        .await
        .expect("the second call reconnects");
    let _socket = server.await.expect("server");
    assert_eq!(decode_reply(response).body, Bytes::from_static(b"served"));
}

#[fbinit::test]
async fn retrying_over_reconnecting_survives_a_hangup() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(hangs_up_once_then_serves(listener));
    let channel = nativeclient::RetryingChannel::new(reconnecting(address), 1);

    let response = channel
        .call(
            c"Svc",
            c"Svc.echo",
            request_message("echo", ""),
            RpcOptions::default(),
        )
        .await
        .expect("the retry reconnects and answers");
    let _socket = server.await.expect("server");
    assert_eq!(decode_reply(response).body, Bytes::from_static(b"served"));
}

#[fbinit::test]
async fn write_headers_reach_the_server() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        expect_setup(&mut socket).await;
        let request = read_frame(&mut socket).await;
        let metadata: RequestRpcMetadata =
            fbthrift::compact_protocol::deserialize(&request.metadata).expect("metadata");
        socket
            .write_all(&frame_bytes(
                request.stream,
                TYPE_PAYLOAD,
                FLAG_NEXT | FLAG_COMPLETE,
                &reply_metadata(),
                b"",
            ))
            .await
            .expect("reply");
        metadata
    });

    let channel = NativeChannelBuilder::from_sock_addr(address)
        .plaintext()
        .channel_pool(false)
        .persistent_header("persistent", "replaced")
        .persistent_headers([("persistent", "yes"), ("overridden", "from-channel")])
        .persistent_header("load", "channel-metric")
        .executor(nativeclient::Executor::Handle(
            tokio::runtime::Handle::current(),
        ))
        .build_channel()
        .expect("channel");

    let options = RpcOptions::builder()
        .write_headers([("per_request", "here"), ("overridden", "from-request")])
        .build();
    channel
        .call(c"Svc", c"Svc.echo", request_message("echo", ""), options)
        .await
        .expect("call");

    let metadata = server.await.expect("server");
    let other = metadata.otherMetadata.expect("other metadata");
    assert_eq!(other.get("persistent").map(String::as_str), Some("yes"));
    assert_eq!(other.get("per_request").map(String::as_str), Some("here"));
    assert_eq!(
        other.get("overridden").map(String::as_str),
        Some("from-request"),
        "a per-request header beats a persistent one, as in HeaderChannel::preprocessHeader"
    );
    assert_eq!(
        metadata.loadMetric.as_deref(),
        Some("channel-metric"),
        "the load header is lifted out of otherMetadata"
    );
    assert!(!other.contains_key("load"));
}

#[fbinit::test]
async fn a_channel_s_rpc_options_fill_what_a_request_leaves_unset() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        expect_setup(&mut socket).await;
        let request = read_frame(&mut socket).await;
        let metadata: RequestRpcMetadata =
            fbthrift::compact_protocol::deserialize(&request.metadata).expect("metadata");
        socket
            .write_all(&frame_bytes(
                request.stream,
                TYPE_PAYLOAD,
                FLAG_NEXT | FLAG_COMPLETE,
                &reply_metadata(),
                b"",
            ))
            .await
            .expect("reply");
        metadata
    });

    let channel = NativeChannelBuilder::from_sock_addr(address)
        .plaintext()
        .channel_pool(false)
        .rpc_options(
            RpcOptions::builder()
                .client_id("from-channel")
                .tenant_id("tenant")
                .write_header("shared", "from-channel"),
        )
        .executor(nativeclient::Executor::Handle(
            tokio::runtime::Handle::current(),
        ))
        .build_channel()
        .expect("channel");

    let options = RpcOptions::builder().client_id("from-request").build();
    channel
        .call(c"Svc", c"Svc.echo", request_message("echo", ""), options)
        .await
        .expect("call");

    let metadata = server.await.expect("server");
    assert_eq!(metadata.clientId.as_deref(), Some("from-request"));
    assert_eq!(metadata.tenantId.as_deref(), Some("tenant"));
    assert_eq!(
        metadata
            .otherMetadata
            .expect("other metadata")
            .get("shared")
            .map(String::as_str),
        Some("from-channel")
    );
}

#[fbinit::test]
async fn compressed_response_is_decompressed() {
    let plain = b"a compressible response".repeat(64);
    let expected = plain.clone();
    let (listener, address) = listener().await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        expect_setup(&mut socket).await;
        let request = read_frame(&mut socket).await;
        let metadata = fbthrift::compact_protocol::serialize(&ResponseRpcMetadata {
            payloadMetadata: Some(PayloadMetadata::responseMetadata(PayloadResponseMetadata {
                ..Default::default()
            })),
            compression: Some(rpc_metadata::CompressionAlgorithm::ZSTD),
            ..Default::default()
        });
        let compressed = zstd::stream::encode_all(&plain[..], 3).expect("compress");
        socket
            .write_all(&frame_bytes(
                request.stream,
                TYPE_PAYLOAD,
                FLAG_NEXT | FLAG_COMPLETE,
                &metadata,
                &compressed,
            ))
            .await
            .expect("reply");
    });

    let channel = channel(address, false);
    let response = channel
        .call(
            c"Svc",
            c"Svc.echo",
            request_message("echo", ""),
            RpcOptions::default(),
        )
        .await
        .expect("call");
    server.await.expect("server");
    assert_eq!(decode_reply(response).body, Bytes::from(expected));
}

/// A `METADATA_PUSH` carrying whatever the server wants to say about itself.
fn server_push(push: &ServerPushMetadata) -> Bytes {
    let metadata = fbthrift::compact_protocol::serialize(push);
    let body_len = 6 + metadata.len();
    let mut out = BytesMut::with_capacity(3 + body_len);
    out.put_u8(((body_len >> 16) & 0xff) as u8);
    out.put_u8(((body_len >> 8) & 0xff) as u8);
    out.put_u8((body_len & 0xff) as u8);
    out.put_u32(0);
    out.put_u16((u16::from(TYPE_METADATA_PUSH) << 10) | FLAG_METADATA);
    out.put_slice(&metadata);
    out.freeze()
}

fn setup_response(zstd: bool, lz4: bool) -> Bytes {
    server_push(&ServerPushMetadata::setupResponse(SetupResponse {
        version: Some(10),
        zstdSupported: Some(zstd),
        lz4Supported: Some(lz4),
        ..Default::default()
    }))
}

async fn exchange_one<S: AsyncReadExt + AsyncWriteExt + Unpin>(
    socket: &mut S,
) -> (RequestRpcMetadata, Bytes) {
    let request = read_frame(socket).await;
    let metadata: RequestRpcMetadata =
        fbthrift::compact_protocol::deserialize(&request.metadata).expect("metadata");
    socket
        .write_all(&frame_bytes(
            request.stream,
            TYPE_PAYLOAD,
            FLAG_NEXT | FLAG_COMPLETE,
            &reply_metadata(),
            b"",
        ))
        .await
        .expect("reply");
    (metadata, request.data)
}

fn compressing_channel(address: SocketAddr, codec: nativeclient::Codec) -> NativeChannel {
    NativeChannelBuilder::from_sock_addr(address)
        .plaintext()
        .channel_pool(false)
        .recv_timeout(Duration::from_secs(5))
        .compression(
            nativeclient::CompressionConfig::builder()
                .codec(codec)
                .build(),
        )
        .executor(nativeclient::Executor::Handle(
            tokio::runtime::Handle::current(),
        ))
        .build_channel()
        .expect("channel")
}

#[fbinit::test]
async fn a_configured_channel_compresses_its_arguments() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        expect_setup(&mut socket).await;
        exchange_one(&mut socket).await
    });

    let body = "compress me".repeat(64);
    let message = request_message("echo", &body);
    let channel = compressing_channel(
        address,
        nativeclient::Codec::Zstd(nativeclient::CompressionLevel::Default),
    );
    channel
        .call(c"Svc", c"Svc.echo", message.clone(), RpcOptions::default())
        .await
        .expect("call");

    let (metadata, data) = server.await.expect("server");
    assert_eq!(metadata.compression, Some(CompressionAlgorithm::ZSTD));
    let plain = strip_envelope(&message);
    assert!(data.len() < plain.len(), "arguments were not compressed");
    assert_eq!(
        Bytes::from(zstd::stream::decode_all(data.as_ref()).expect("decompress")),
        plain
    );

    let config = metadata.compressionConfig.expect("compressionConfig");
    assert!(
        matches!(config.codecConfig, Some(CodecConfig::zstdConfig(_))),
        "the response is asked for in the same codec"
    );
}

#[fbinit::test]
async fn zlib_becomes_zstd_once_the_peer_advertises_it() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        expect_setup(&mut socket).await;
        let request = read_frame(&mut socket).await;
        let before: RequestRpcMetadata =
            fbthrift::compact_protocol::deserialize(&request.metadata).expect("metadata");
        socket
            .write_all(&setup_response(true, false))
            .await
            .expect("setup response");
        socket
            .write_all(&frame_bytes(
                request.stream,
                TYPE_PAYLOAD,
                FLAG_NEXT | FLAG_COMPLETE,
                &reply_metadata(),
                b"",
            ))
            .await
            .expect("reply");
        let (after, data) = exchange_one(&mut socket).await;
        (before, after, data)
    });

    let body = "compress me".repeat(64);
    let channel = compressing_channel(
        address,
        nativeclient::Codec::Zlib(nativeclient::CompressionLevel::Default),
    );
    let call = |message| {
        channel
            .clone()
            .call(c"Svc", c"Svc.echo", message, RpcOptions::default())
    };
    call(request_message("echo", &body)).await.expect("first");
    // The advertisement rides its own frame, so the second request has to be
    // sequenced after the first reply for the answer to have been seen.
    call(request_message("echo", &body)).await.expect("second");

    let (before, after, data) = server.await.expect("server");
    assert_eq!(
        before.compression,
        Some(CompressionAlgorithm::ZLIB),
        "nothing had been advertised yet"
    );
    assert_eq!(after.compression, Some(CompressionAlgorithm::ZSTD));
    assert!(
        zstd::stream::decode_all(data.as_ref()).is_ok(),
        "the body follows the upgraded codec, not the requested one"
    );
}

#[fbinit::test]
async fn lz4_is_sent_to_a_peer_that_did_not_advertise_it() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        expect_setup(&mut socket).await;
        socket
            .write_all(&setup_response(true, false))
            .await
            .expect("setup response");
        exchange_one(&mut socket).await
    });

    let body = "compress me".repeat(64);
    let message = request_message("echo", &body);
    let channel = compressing_channel(
        address,
        nativeclient::Codec::Lz4(nativeclient::CompressionLevel::More),
    );
    channel
        .call(c"Svc", c"Svc.echo", message, RpcOptions::default())
        .await
        .expect("call");

    let (metadata, _) = server.await.expect("server");
    assert_eq!(metadata.compression, Some(CompressionAlgorithm::LZ4_MORE));
}

#[fbinit::test]
async fn a_small_payload_still_asks_for_a_compressed_response() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        expect_setup(&mut socket).await;
        exchange_one(&mut socket).await
    });

    let message = request_message("echo", "tiny");
    let plain = strip_envelope(&message);
    let channel = NativeChannelBuilder::from_sock_addr(address)
        .plaintext()
        .channel_pool(false)
        .compression(
            nativeclient::CompressionConfig::builder()
                .codec(nativeclient::Codec::Zstd(
                    nativeclient::CompressionLevel::Default,
                ))
                .size_limit(1 << 20)
                .build(),
        )
        .executor(nativeclient::Executor::Handle(
            tokio::runtime::Handle::current(),
        ))
        .build_channel()
        .expect("channel");
    channel
        .call(c"Svc", c"Svc.echo", message, RpcOptions::default())
        .await
        .expect("call");

    let (metadata, data) = server.await.expect("server");
    assert_eq!(metadata.compression, None, "below the limit");
    assert_eq!(data, plain);
    assert!(metadata.compressionConfig.is_some());
}

/// A metadata push the client cannot read is fatal rather than skippable: C++
/// closes with `CORRUPTED_DATA` rather than carry on against a peer it evidently
/// disagrees with.
#[fbinit::test]
async fn an_unreadable_metadata_push_closes_the_connection() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        expect_setup(&mut socket).await;
        let request = read_frame(&mut socket).await;
        let junk = [0xffu8; 8];
        let body_len = 6 + junk.len();
        let mut out = BytesMut::new();
        out.put_u8(0);
        out.put_u8(0);
        out.put_u8(body_len as u8);
        out.put_u32(0);
        out.put_u16((u16::from(TYPE_METADATA_PUSH) << 10) | FLAG_METADATA);
        out.put_slice(&junk);
        socket.write_all(&out).await.expect("push");
        request.stream
    });

    let channel = channel(address, false);
    let error = channel
        .call(
            c"Svc",
            c"Svc.echo",
            request_message("echo", ""),
            RpcOptions::default(),
        )
        .await
        .expect_err("the connection should have gone");
    server.await.expect("server");
    assert!(
        format!("{error:#}").contains("metadata push"),
        "unexpected error: {error:#}"
    );
}

#[fbinit::test]
async fn an_ingress_limit_drain_rejects_the_connection() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        expect_setup(&mut socket).await;
        read_frame(&mut socket).await;
        socket
            .write_all(&server_push(&ServerPushMetadata::drainCompletePush(
                DrainCompletePush {
                    drainCompleteCode: Some(DrainCompleteCode::EXCEEDED_INGRESS_MEM_LIMIT),
                    ..Default::default()
                },
            )))
            .await
            .expect("drain");
    });

    let channel = channel(address, false);
    let error = channel
        .call(
            c"Svc",
            c"Svc.echo",
            request_message("echo", ""),
            RpcOptions::default(),
        )
        .await
        .expect_err("the connection should have gone");
    server.await.expect("server");
    let message = format!("{error:#}");
    assert!(message.contains("REJECTED"), "unexpected error: {message}");
    assert!(
        message.contains("ingress memory limit"),
        "unexpected error: {message}"
    );
}

#[fbinit::test]
async fn an_uncoded_drain_is_ignored() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        expect_setup(&mut socket).await;
        socket
            .write_all(&server_push(&ServerPushMetadata::drainCompletePush(
                DrainCompletePush::default(),
            )))
            .await
            .expect("drain");
        exchange_one(&mut socket).await
    });

    let channel = channel(address, false);
    channel
        .call(
            c"Svc",
            c"Svc.echo",
            request_message("echo", ""),
            RpcOptions::default(),
        )
        .await
        .expect("call");
    server.await.expect("server");
}

#[fbinit::test]
async fn a_compressed_stream_chunk_is_decompressed() {
    let chunk = b"a compressible chunk".repeat(64);
    let expected = chunk.clone();
    let (listener, address) = listener().await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let request = answer_initial(&mut socket).await;
        let metadata = fbthrift::compact_protocol::serialize(&StreamPayloadMetadata {
            payloadMetadata: Some(PayloadMetadata::responseMetadata(PayloadResponseMetadata {
                ..Default::default()
            })),
            compression: Some(CompressionAlgorithm::ZSTD),
            ..Default::default()
        });
        let compressed = zstd::stream::encode_all(&chunk[..], 3).expect("compress");
        socket
            .write_all(&frame_bytes(
                request.stream,
                TYPE_PAYLOAD,
                FLAG_NEXT | FLAG_COMPLETE,
                &metadata,
                &compressed,
            ))
            .await
            .expect("chunk");
    });

    let channel = channel(address, false);
    let (_, mut chunks) = channel
        .call_stream(
            c"Svc",
            c"Svc.count",
            request_message("count", ""),
            RpcOptions::default(),
        )
        .await
        .expect("stream");
    let first = chunks.next().await.expect("chunk").expect("ok");
    server.await.expect("server");
    assert_eq!(
        first.into_payload().into_inner(),
        Bytes::from(expected),
        "the chunk arrives decompressed"
    );
}

async fn stays_quiet<S: AsyncReadExt + Unpin>(socket: &mut S, millis: u64) -> bool {
    let mut byte = [0u8; 1];
    match tokio::time::timeout(
        std::time::Duration::from_millis(millis),
        socket.read(&mut byte),
    )
    .await
    {
        Err(_) | Ok(Ok(0) | Err(_)) => true,
        Ok(Ok(_)) => false,
    }
}

fn sink_payload_metadata(exception: bool) -> Bytes {
    fbthrift::compact_protocol::serialize(&StreamPayloadMetadata {
        payloadMetadata: Some(if exception {
            PayloadMetadata::exceptionMetadata(PayloadExceptionMetadataBase {
                metadata: Some(PayloadExceptionMetadata::declaredException(
                    PayloadDeclaredExceptionMetadata::default(),
                )),
                ..Default::default()
            })
        } else {
            PayloadMetadata::responseMetadata(PayloadResponseMetadata::default())
        }),
        ..Default::default()
    })
}

async fn open_sink<S: AsyncReadExt + AsyncWriteExt + Unpin>(socket: &mut S) -> Frame {
    expect_setup(socket).await;
    let request = read_frame(socket).await;
    socket
        .write_all(&frame_bytes(
            request.stream,
            TYPE_PAYLOAD,
            FLAG_NEXT,
            &reply_metadata(),
            b"",
        ))
        .await
        .expect("initial response");
    request
}

fn grant(stream: u32, n: u32) -> Bytes {
    let mut out = BytesMut::with_capacity(3 + 10);
    out.put_u8(0);
    out.put_u8(0);
    out.put_u8(10);
    out.put_u32(stream);
    out.put_u16(u16::from(TYPE_REQUEST_N) << 10);
    out.put_u32(n);
    out.freeze()
}

fn start_sink(
    address: SocketAddr,
    items: Vec<ClientStreamElement<Bytes>>,
) -> tokio::task::JoinHandle<Result<Cursor<Bytes>, fbthrift::NonthrowingFunctionError>> {
    let channel = channel(address, false);
    tokio::spawn(async move {
        let reply = channel
            .call_sink(
                c"Svc",
                c"Svc.collect",
                request_message("collect", "go"),
                RpcOptions::default(),
            )
            .await
            .expect("sink");
        (reply.sink_processor)(futures::stream::iter(items).boxed()).await
    })
}

#[fbinit::test]
async fn a_sink_opens_a_channel_with_two_credits() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        expect_setup(&mut socket).await;
        let request = read_frame(&mut socket).await;
        let metadata: RequestRpcMetadata =
            fbthrift::compact_protocol::deserialize(&request.metadata).expect("metadata");
        socket
            .write_all(&frame_bytes(
                request.stream,
                TYPE_PAYLOAD,
                FLAG_NEXT,
                &reply_metadata(),
                b"",
            ))
            .await
            .expect("initial response");
        // An empty sink still says so, and a real server waits for it before
        // producing its final response.
        let complete = read_frame(&mut socket).await;
        socket
            .write_all(&frame_bytes(
                request.stream,
                TYPE_PAYLOAD,
                FLAG_NEXT | FLAG_COMPLETE,
                &sink_payload_metadata(false),
                b"done",
            ))
            .await
            .expect("final response");
        (request, metadata, complete)
    });

    let sink = start_sink(address, Vec::new());
    let final_response = sink.await.expect("join").expect("final response");
    let (request, metadata, complete) = server.await.expect("server");

    assert_eq!(request.frame_type, TYPE_REQUEST_CHANNEL);
    assert_eq!(request.request_n, Some(2));
    assert_eq!(metadata.kind, Some(RpcKind::SINK));
    assert_eq!(complete.flags & FLAG_COMPLETE, FLAG_COMPLETE);
    assert_eq!(final_response.into_inner(), Bytes::from_static(b"done"));
}

#[fbinit::test]
async fn a_sink_sends_nothing_until_it_is_granted_credit() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let request = open_sink(&mut socket).await;

        // Nothing may arrive yet: an item before the grant is credit the
        // client was never given.
        assert!(
            stays_quiet(&mut socket, 150).await,
            "an item went out before any credit did"
        );

        socket
            .write_all(&grant(request.stream, 2))
            .await
            .expect("grant");
        let first = read_frame(&mut socket).await;
        let second = read_frame(&mut socket).await;
        // Two items were granted and two were sent, so a third can only come
        // after another grant.
        assert!(
            stays_quiet(&mut socket, 150).await,
            "a third item went out on two credits"
        );

        socket
            .write_all(&grant(request.stream, 1))
            .await
            .expect("grant");
        let third = read_frame(&mut socket).await;
        let complete = read_frame(&mut socket).await;
        socket
            .write_all(&frame_bytes(
                request.stream,
                TYPE_PAYLOAD,
                FLAG_NEXT | FLAG_COMPLETE,
                &sink_payload_metadata(false),
                b"done",
            ))
            .await
            .expect("final response");
        (first, second, third, complete)
    });

    let items = (0..3)
        .map(|index| ClientStreamElement::Reply(Bytes::from(format!("item-{index}"))))
        .collect();
    let sink = start_sink(address, items);
    sink.await.expect("join").expect("final response");
    let (first, second, third, complete) = server.await.expect("server");

    for (index, item) in [&first, &second, &third].into_iter().enumerate() {
        assert_eq!(item.frame_type, TYPE_PAYLOAD, "item {index}");
        assert_eq!(item.flags & FLAG_NEXT, FLAG_NEXT, "item {index}");
        assert_eq!(item.flags & FLAG_COMPLETE, 0, "item {index}");
        assert_eq!(item.data, Bytes::from(format!("item-{index}")));
        let metadata: StreamPayloadMetadata =
            fbthrift::compact_protocol::deserialize(&item.metadata).expect("item metadata");
        assert!(matches!(
            metadata.payloadMetadata,
            Some(PayloadMetadata::responseMetadata(_))
        ));
    }

    // The end of the sending half is an empty payload with COMPLETE alone: not
    // a CANCEL, which on a sink stream is fatal at the server.
    assert_eq!(complete.frame_type, TYPE_PAYLOAD);
    assert_eq!(complete.flags & FLAG_COMPLETE, FLAG_COMPLETE);
    assert_eq!(complete.flags & FLAG_NEXT, 0);
    assert_eq!(complete.flags & FLAG_METADATA, 0);
    assert!(complete.data.is_empty());
}

#[fbinit::test]
async fn an_undeclared_sink_exception_is_an_error_frame() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let request = open_sink(&mut socket).await;
        socket
            .write_all(&grant(request.stream, 4))
            .await
            .expect("grant");
        read_frame(&mut socket).await
    });

    let exception = ApplicationException::new(
        ApplicationExceptionErrorCode::InternalError,
        "the sink gave up".to_owned(),
    );
    let sink = start_sink(
        address,
        vec![ClientStreamElement::ApplicationEx(
            fbthrift::compact_protocol::serialize(&exception),
        )],
    );
    let Err(error) = sink.await.expect("join") else {
        panic!("the sink should have failed");
    };
    assert!(
        format!("{error:#}").contains("the sink gave up"),
        "unexpected error: {error:#}"
    );

    let frame = server.await.expect("server");
    assert_eq!(frame.frame_type, TYPE_ERROR);
    let mut data = frame.data;
    assert_eq!(data.get_u32(), 0x0000_0201, "APPLICATION_ERROR");
    let decoded: ApplicationException =
        fbthrift::compact_protocol::deserialize(&data).expect("the data is the encoded exception");
    assert_eq!(decoded.message, "the sink gave up");
    assert_eq!(
        decoded.type_,
        ApplicationExceptionErrorCode::InternalError,
        "the type survives, which a plain-text message would have lost"
    );
}

#[fbinit::test]
async fn a_declared_sink_exception_is_a_completing_payload() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let request = open_sink(&mut socket).await;
        socket
            .write_all(&grant(request.stream, 4))
            .await
            .expect("grant");
        read_frame(&mut socket).await
    });

    let sink = start_sink(
        address,
        vec![ClientStreamElement::DeclaredEx(Bytes::from_static(
            b"encoded",
        ))],
    );
    let outcome = sink.await.expect("join");
    assert!(outcome.is_err(), "no final response follows a sink error");

    let frame = server.await.expect("server");
    assert_eq!(frame.frame_type, TYPE_PAYLOAD);
    assert_eq!(frame.flags & FLAG_NEXT, FLAG_NEXT);
    assert_eq!(frame.flags & FLAG_COMPLETE, FLAG_COMPLETE);
    assert_eq!(frame.data, Bytes::from_static(b"encoded"));
    let metadata: StreamPayloadMetadata =
        fbthrift::compact_protocol::deserialize(&frame.metadata).expect("metadata");
    assert!(matches!(
        metadata.payloadMetadata,
        Some(PayloadMetadata::exceptionMetadata(_))
    ));
}

#[fbinit::test]
async fn an_early_final_response_ends_the_sink() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let request = open_sink(&mut socket).await;
        socket
            .write_all(&frame_bytes(
                request.stream,
                TYPE_PAYLOAD,
                FLAG_NEXT | FLAG_COMPLETE,
                &sink_payload_metadata(false),
                b"early",
            ))
            .await
            .expect("final response");
        // Nothing may follow: the sink had no credit and now has no reason to
        // ask its caller for anything.
        stays_quiet(&mut socket, 150).await
    });

    let items = (0..8)
        .map(|index| ClientStreamElement::Reply(Bytes::from(format!("item-{index}"))))
        .collect();
    let sink = start_sink(address, items);
    let final_response = sink.await.expect("join").expect("final response");
    assert_eq!(final_response.into_inner(), Bytes::from_static(b"early"));
    assert!(server.await.expect("server"), "the sink kept sending");
}

#[fbinit::test]
async fn a_declared_final_exception_comes_back_as_a_payload() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let request = open_sink(&mut socket).await;
        read_frame(&mut socket).await;
        socket
            .write_all(&frame_bytes(
                request.stream,
                TYPE_PAYLOAD,
                FLAG_NEXT | FLAG_COMPLETE,
                &sink_payload_metadata(true),
                b"declared",
            ))
            .await
            .expect("final response");
    });

    let sink = start_sink(address, Vec::new());
    let final_response = sink.await.expect("join").expect("final response");
    server.await.expect("server");
    assert_eq!(final_response.into_inner(), Bytes::from_static(b"declared"));
}

#[fbinit::test]
async fn an_unused_sink_is_aborted() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let request = open_sink(&mut socket).await;
        let frame =
            tokio::time::timeout(std::time::Duration::from_secs(5), read_frame(&mut socket))
                .await
                .expect("the client should have ended the sink");
        (request.stream, frame)
    });

    let channel = channel(address, false);
    let reply = channel
        .call_sink(
            c"Svc",
            c"Svc.collect",
            request_message("collect", "go"),
            RpcOptions::default(),
        )
        .await
        .expect("sink");
    drop(reply);

    let (stream, frame) = server.await.expect("server");
    assert_eq!(frame.stream, stream);
    assert_eq!(frame.frame_type, TYPE_ERROR);
    let mut data = frame.data;
    assert_eq!(data.get_u32(), 0x0000_0201, "APPLICATION_ERROR");
    assert_eq!(
        data,
        Bytes::from_static(b"apache::thrift::TApplicationException: never called sink object")
    );
}

#[fbinit::test]
async fn a_sink_given_up_before_its_response_is_aborted() {
    let (listener, address) = listener().await;
    let (gave_up, given_up) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        expect_setup(&mut socket).await;
        let request = read_frame(&mut socket).await;
        given_up.await.expect("the client gives up");
        socket
            .write_all(&frame_bytes(
                request.stream,
                TYPE_PAYLOAD,
                FLAG_NEXT,
                &reply_metadata(),
                b"",
            ))
            .await
            .expect("initial response");
        let frame =
            tokio::time::timeout(std::time::Duration::from_secs(5), read_frame(&mut socket))
                .await
                .expect("the client should have ended the sink");
        let closed = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            socket.read(&mut [0u8; 64]),
        )
        .await;
        (request.stream, frame, closed)
    });

    let channel = channel(address, false);
    drop(channel.call_sink(
        c"Svc",
        c"Svc.collect",
        request_message("collect", "go"),
        RpcOptions::default(),
    ));
    drop(channel);
    gave_up.send(()).expect("server");

    let (stream, frame, closed) = server.await.expect("server");
    assert_eq!(frame.stream, stream);
    assert_eq!(frame.frame_type, TYPE_ERROR);
    let mut data = frame.data;
    assert_eq!(data.get_u32(), 0x0000_0201, "APPLICATION_ERROR");
    assert_eq!(
        data,
        Bytes::from_static(b"apache::thrift::TApplicationException: never called sink object")
    );
    assert!(
        matches!(closed, Ok(Ok(0))),
        "the connection closes once nothing is in flight, got {closed:?}"
    );
}

#[fbinit::test]
async fn a_sink_chunk_timeout_is_a_typed_timeout() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let request = open_sink(&mut socket).await;
        let mut data = BytesMut::new();
        data.put_u32(0x0000_0201);
        data.put_slice(&fbthrift::compact_protocol::serialize(&StreamRpcError {
            code: Some(StreamRpcErrorCode::CHUNK_TIMEOUT),
            name_utf8: Some("CHUNK_TIMEOUT".to_owned()),
            what_utf8: Some("Sink chunk timeout".to_owned()),
            ..Default::default()
        }));
        socket
            .write_all(&frame_bytes(request.stream, TYPE_ERROR, 0, &[], &data))
            .await
            .expect("chunk timeout");
        // Stay connected until the client hangs up, as a server would.
        let _ = socket.read(&mut [0u8; 64]).await;
    });

    let sink = start_sink(address, Vec::new());
    let result = sink.await.expect("join");
    let Err(fbthrift::NonthrowingFunctionError::ApplicationException(exception)) = result else {
        panic!("expected the sink to fail with an application exception, got {result:?}");
    };
    server.await.expect("server");
    assert_eq!(exception.type_, ApplicationExceptionErrorCode::Timeout);
    assert_eq!(exception.message, "Sink chunk timeout");
}

/// fixed 2.
#[fbinit::test]
async fn a_bidi_stream_opens_a_channel_with_its_own_credit() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        expect_setup(&mut socket).await;
        let request = read_frame(&mut socket).await;
        let metadata: RequestRpcMetadata =
            fbthrift::compact_protocol::deserialize(&request.metadata).expect("metadata");
        socket
            .write_all(&frame_bytes(
                request.stream,
                TYPE_PAYLOAD,
                FLAG_NEXT,
                &reply_metadata(),
                b"",
            ))
            .await
            .expect("initial response");
        // Both halves are ended so the client can finish: the stream half by
        // a bare COMPLETE, the sink half by the client's own.
        socket
            .write_all(&frame_bytes(
                request.stream,
                TYPE_PAYLOAD,
                FLAG_COMPLETE,
                b"",
                b"",
            ))
            .await
            .expect("stream complete");
        let complete = read_frame(&mut socket).await;
        (request, metadata, complete)
    });

    let channel = channel(address, false);
    let options = RpcOptions::builder().chunk_buffer_size(8).build();
    let reply = channel
        .call_bidirectional(
            c"Svc",
            c"Svc.exchange",
            request_message("exchange", "go"),
            options,
        )
        .await
        .expect("bidi");
    let chunks: Vec<_> = reply.stream.collect().await;
    assert!(chunks.is_empty(), "the stream half was ended empty");
    (reply.sink_processor)(futures::stream::empty().boxed())
        .await
        .expect("the sink half finishes");

    let (request, metadata, complete) = server.await.expect("server");
    assert_eq!(request.frame_type, TYPE_REQUEST_CHANNEL);
    assert_eq!(
        request.request_n,
        Some(9),
        "the buffer of 8, plus one for the initial response"
    );
    assert_eq!(metadata.kind, Some(RpcKind::BIDIRECTIONAL_STREAM));
    assert_eq!(complete.flags & FLAG_COMPLETE, FLAG_COMPLETE);
    assert_eq!(complete.flags & FLAG_NEXT, 0);
}

#[fbinit::test]
async fn a_bidi_stream_keeps_sending_after_its_stream_half_ends() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        expect_setup(&mut socket).await;
        let request = read_frame(&mut socket).await;
        socket
            .write_all(&frame_bytes(
                request.stream,
                TYPE_PAYLOAD,
                FLAG_NEXT,
                &reply_metadata(),
                b"",
            ))
            .await
            .expect("initial response");
        // End the receiving half straight away, then grant sink credit and
        // expect the sending half to run regardless.
        socket
            .write_all(&frame_bytes(
                request.stream,
                TYPE_PAYLOAD,
                FLAG_COMPLETE,
                b"",
                b"",
            ))
            .await
            .expect("stream complete");
        socket
            .write_all(&grant(request.stream, 2))
            .await
            .expect("grant");
        let first = read_frame(&mut socket).await;
        let second = read_frame(&mut socket).await;
        let complete = read_frame(&mut socket).await;
        (first, second, complete)
    });

    let channel = channel(address, false);
    let reply = channel
        .call_bidirectional(
            c"Svc",
            c"Svc.exchange",
            request_message("exchange", "go"),
            RpcOptions::default(),
        )
        .await
        .expect("bidi");
    let chunks: Vec<_> = reply.stream.collect().await;
    assert!(chunks.is_empty());
    let items = vec![
        ClientStreamElement::Reply(Bytes::from_static(b"one")),
        ClientStreamElement::Reply(Bytes::from_static(b"two")),
    ];
    (reply.sink_processor)(futures::stream::iter(items).boxed())
        .await
        .expect("the sending half outlives the receiving one");

    let (first, second, complete) = server.await.expect("server");
    assert_eq!(first.data, Bytes::from_static(b"one"));
    assert_eq!(second.data, Bytes::from_static(b"two"));
    assert_eq!(complete.flags & FLAG_COMPLETE, FLAG_COMPLETE);
}

#[fbinit::test]
async fn a_bidi_sending_half_reports_the_declared_exception_it_raised() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let request = answer_initial(&mut socket).await;
        socket
            .write_all(&grant(request.stream, 2))
            .await
            .expect("grant");
        let thrown = read_frame(&mut socket).await;
        // The sending half is done, but the receiving half is not: a chunk
        // still lands after the exception went the other way.
        socket
            .write_all(&stream_chunk(request.stream, "after", true))
            .await
            .expect("chunk");
        thrown
    });

    let channel = channel(address, false);
    let reply = channel
        .call_bidirectional(
            c"Svc",
            c"Svc.exchange",
            request_message("exchange", "go"),
            RpcOptions::default(),
        )
        .await
        .expect("bidi");
    let items = vec![ClientStreamElement::DeclaredEx(Bytes::from_static(b"nope"))];
    let sink = (reply.sink_processor)(futures::stream::iter(items).boxed());
    let (sent, chunks) = futures::future::join(sink, reply.stream.collect::<Vec<_>>()).await;

    assert!(
        sent.is_err(),
        "the sending half tells its driver that it threw"
    );
    assert_eq!(chunks.len(), 1, "the receiving half carried on regardless");

    let thrown = server.await.expect("server");
    assert_eq!(thrown.data, Bytes::from_static(b"nope"));
    assert_eq!(thrown.flags & FLAG_NEXT, FLAG_NEXT);
    assert_eq!(thrown.flags & FLAG_COMPLETE, FLAG_COMPLETE);
}

#[fbinit::test]
async fn a_refused_bidi_stream_aborts_its_unused_sending_half() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        expect_setup(&mut socket).await;
        let request = read_frame(&mut socket).await;
        socket
            .write_all(&frame_bytes(
                request.stream,
                TYPE_PAYLOAD,
                FLAG_NEXT | FLAG_COMPLETE,
                &reply_metadata(),
                b"",
            ))
            .await
            .expect("initial response");
        let frame =
            tokio::time::timeout(std::time::Duration::from_secs(5), read_frame(&mut socket))
                .await
                .expect("the client should have ended its sending half");
        let closed = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            socket.read(&mut [0u8; 64]),
        )
        .await;
        (request.stream, frame, closed)
    });

    let channel = channel(address, false);
    let reply = channel
        .call_bidirectional(
            c"Svc",
            c"Svc.exchange",
            request_message("exchange", "go"),
            RpcOptions::default(),
        )
        .await
        .expect("bidi");
    drop(reply);
    drop(channel);

    let (stream, frame, closed) = server.await.expect("server");
    assert_eq!(frame.stream, stream);
    assert_eq!(
        frame.frame_type, TYPE_ERROR,
        "a stream half that already ended is not canceled"
    );
    let mut data = frame.data;
    assert_eq!(data.get_u32(), 0x0000_0201, "APPLICATION_ERROR");
    assert_eq!(
        data,
        Bytes::from_static(b"apache::thrift::TApplicationException: never called sink object")
    );
    assert!(
        matches!(closed, Ok(Ok(0))),
        "the connection closes once nothing is in flight, got {closed:?}"
    );
}

#[fbinit::test]
async fn a_bidi_stream_given_up_before_its_response_ends_both_halves() {
    let (listener, address) = listener().await;
    let (gave_up, given_up) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        expect_setup(&mut socket).await;
        let request = read_frame(&mut socket).await;
        given_up.await.expect("the client gives up");
        socket
            .write_all(&frame_bytes(
                request.stream,
                TYPE_PAYLOAD,
                FLAG_NEXT,
                &reply_metadata(),
                b"",
            ))
            .await
            .expect("initial response");
        let mut frames = Vec::new();
        for _ in 0..2 {
            frames.push(
                tokio::time::timeout(std::time::Duration::from_secs(5), read_frame(&mut socket))
                    .await
                    .expect("the client should have ended both halves"),
            );
        }
        let closed = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            socket.read(&mut [0u8; 64]),
        )
        .await;
        (request.stream, frames, closed)
    });

    let channel = channel(address, false);
    drop(channel.call_bidirectional(
        c"Svc",
        c"Svc.exchange",
        request_message("exchange", "go"),
        RpcOptions::default(),
    ));
    drop(channel);
    gave_up.send(()).expect("server");

    let (stream, frames, closed) = server.await.expect("server");
    assert!(frames.iter().all(|frame| frame.stream == stream));
    assert_eq!(frames[0].frame_type, TYPE_CANCEL, "the stream half first");
    assert_eq!(frames[1].frame_type, TYPE_ERROR);
    let mut data = frames[1].data.clone();
    assert_eq!(data.get_u32(), 0x0000_0201, "APPLICATION_ERROR");
    assert_eq!(
        data,
        Bytes::from_static(b"apache::thrift::TApplicationException: never called sink object")
    );
    assert!(
        matches!(closed, Ok(Ok(0))),
        "the connection closes once nothing is in flight, got {closed:?}"
    );
}

fn stream_chunk(stream: u32, body: &str, complete: bool) -> Bytes {
    let metadata = fbthrift::compact_protocol::serialize(&StreamPayloadMetadata {
        payloadMetadata: Some(PayloadMetadata::responseMetadata(PayloadResponseMetadata {
            ..Default::default()
        })),
        ..Default::default()
    });
    frame_bytes(
        stream,
        TYPE_PAYLOAD,
        FLAG_NEXT | if complete { FLAG_COMPLETE } else { 0 },
        &metadata,
        &strip_envelope(&request_message("chunk", body)),
    )
}

async fn answer_initial<S: AsyncReadExt + AsyncWriteExt + Unpin>(socket: &mut S) -> Frame {
    expect_setup(socket).await;
    let request = read_frame(socket).await;
    socket
        .write_all(&frame_bytes(
            request.stream,
            TYPE_PAYLOAD,
            FLAG_NEXT,
            &reply_metadata(),
            b"",
        ))
        .await
        .expect("initial response");
    request
}

fn open_stream(
    address: SocketAddr,
    options: RpcOptions,
) -> impl std::future::Future<
    Output = anyhow::Result<(
        Cursor<Bytes>,
        BoxStream<'static, anyhow::Result<ClientStreamElement<Cursor<Bytes>>>>,
    )>,
> {
    channel(address, false).call_stream(
        c"Svc",
        c"Svc.count",
        request_message("count", "go"),
        options,
    )
}

#[fbinit::test]
async fn a_stream_asks_for_one_more_credit_than_its_buffer() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        answer_initial(&mut socket).await
    });

    let options = RpcOptions::builder().chunk_buffer_size(7).build();
    let (_initial, chunks) = open_stream(address, options).await.expect("stream");
    drop(chunks);

    let request = server.await.expect("server");
    assert_eq!(request.frame_type, TYPE_REQUEST_STREAM);
    // "One extra credit for initial response" (`RocketClient.cpp:1196-1199`).
    assert_eq!(request.request_n, Some(8));
    let metadata: RequestRpcMetadata =
        fbthrift::compact_protocol::deserialize(&request.metadata[..]).expect("metadata");
    assert_eq!(
        metadata.kind,
        Some(RpcKind::SINGLE_REQUEST_STREAMING_RESPONSE)
    );
}

#[fbinit::test]
async fn a_default_stream_asks_for_a_hundred_and_one() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        answer_initial(&mut socket).await
    });

    let (_initial, chunks) = open_stream(address, RpcOptions::default())
        .await
        .expect("stream");
    drop(chunks);
    // `BufferOptions::chunkSize` defaults to 100 (`ClientStreamBridge.h:32`).
    assert_eq!(server.await.expect("server").request_n, Some(101));
}

/// Credit is replenished on consumption, not arrival, and only once the caller
/// is `chunkSize - threshold` behind (`ClientBufferedStream.h:243-249`). With a
/// buffer of 4 the default threshold is 2, so every second chunk the caller is
/// done with asks for two more, when the caller comes back for the next one.
#[fbinit::test]
async fn credits_are_replenished_as_the_caller_consumes() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let request = answer_initial(&mut socket).await;
        for index in 0..4 {
            socket
                .write_all(&stream_chunk(
                    request.stream,
                    &format!("chunk-{index}"),
                    false,
                ))
                .await
                .expect("chunk");
        }
        let mut credits = Vec::new();
        while credits.len() < 2 {
            let frame = read_frame(&mut socket).await;
            if frame.frame_type == TYPE_REQUEST_N {
                credits.push(frame.request_n.expect("REQUEST_N carries a count"));
                socket
                    .write_all(&stream_chunk(request.stream, "chunk-4", false))
                    .await
                    .expect("chunk");
            }
        }
        (request.request_n, credits)
    });

    let options = RpcOptions::builder().chunk_buffer_size(4).build();
    let (_initial, mut chunks) = open_stream(address, options).await.expect("stream");
    for _ in 0..5 {
        chunks.next().await.expect("a chunk").expect("a chunk");
    }

    let (initial_n, credits) = server.await.expect("server");
    assert_eq!(initial_n, Some(5));
    assert_eq!(credits, vec![2, 2], "two consumed, two asked for, twice");
    drop(chunks);
}

#[fbinit::test]
async fn no_credit_is_asked_for_while_the_caller_holds_its_chunk() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let request = answer_initial(&mut socket).await;
        socket
            .write_all(&stream_chunk(request.stream, "first", false))
            .await
            .expect("chunk");
        let quiet_while_held = stays_quiet(&mut socket, 200).await;
        let credit = read_frame(&mut socket).await;
        socket
            .write_all(&stream_chunk(request.stream, "second", true))
            .await
            .expect("chunk");
        (quiet_while_held, credit.frame_type, credit.request_n)
    });

    let options = RpcOptions::builder().chunk_buffer_size(1).build();
    let (_initial, mut chunks) = open_stream(address, options).await.expect("stream");
    chunks.next().await.expect("a chunk").expect("a chunk");
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    chunks.next().await.expect("a chunk").expect("a chunk");

    let (quiet_while_held, frame_type, credit) = server.await.expect("server");
    assert!(
        quiet_while_held,
        "C++ asks for more only when the caller comes back for the next chunk"
    );
    assert_eq!(frame_type, TYPE_REQUEST_N);
    assert_eq!(credit, Some(1));
}

#[fbinit::test]
async fn a_byte_sized_stream_asks_for_no_more_than_its_chunk_ceiling() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let request = answer_initial(&mut socket).await;
        socket
            .write_all(&stream_chunk(request.stream, "chunk", false))
            .await
            .expect("chunk");
        let credit = loop {
            let frame = read_frame(&mut socket).await;
            if frame.frame_type == TYPE_REQUEST_N {
                break frame.request_n.expect("REQUEST_N carries a count");
            }
        };
        socket
            .write_all(&stream_chunk(request.stream, "last", true))
            .await
            .expect("chunk");
        (request.request_n, credit)
    });

    let options = RpcOptions::builder()
        .memory_buffer_size(1 << 20, 1, 64)
        .build();
    let (_initial, mut chunks) = open_stream(address, options).await.expect("stream");
    chunks.next().await.expect("a chunk").expect("a chunk");
    chunks.next().await.expect("a chunk").expect("a chunk");

    let (initial_n, credit) = server.await.expect("server");
    assert_eq!(initial_n, Some(2), "one chunk of credit plus the response");
    assert_eq!(credit, 64);
    drop(chunks);
}

#[fbinit::test]
async fn a_byte_sized_stream_takes_one_chunk_even_when_given_none() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let request = answer_initial(&mut socket).await;
        let credit = loop {
            let frame = read_frame(&mut socket).await;
            if frame.frame_type == TYPE_REQUEST_N {
                break frame.request_n.expect("REQUEST_N carries a count");
            }
        };
        (request.request_n, credit)
    });

    let options = RpcOptions::builder()
        .memory_buffer_size(1 << 20, 0, 64)
        .build();
    let (_initial, chunks) = open_stream(address, options).await.expect("stream");

    let (initial_n, credit) = server.await.expect("server");
    assert_eq!(initial_n, Some(1), "the initial response and nothing more");
    assert_eq!(credit, 1);
    drop(chunks);
}

#[fbinit::test]
async fn a_zero_buffer_asks_for_its_first_chunk_once_the_stream_opens() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        expect_setup(&mut socket).await;
        let request = read_frame(&mut socket).await;
        let quiet_until_answered = stays_quiet(&mut socket, 200).await;
        socket
            .write_all(&frame_bytes(
                request.stream,
                TYPE_PAYLOAD,
                FLAG_NEXT,
                &reply_metadata(),
                b"",
            ))
            .await
            .expect("initial response");
        let credit = read_frame(&mut socket).await;
        socket
            .write_all(&stream_chunk(request.stream, "first", false))
            .await
            .expect("chunk");
        let _ = socket.read(&mut [0u8; 64]).await;
        (
            request.request_n,
            quiet_until_answered,
            credit.frame_type,
            credit.request_n,
        )
    });

    let options = RpcOptions::builder().chunk_buffer_size(0).build();
    let (_initial, mut chunks) = open_stream(address, options).await.expect("stream");
    chunks.next().await.expect("a chunk").expect("a chunk");
    drop(chunks);

    let (initial_n, quiet_until_answered, frame_type, credit) = server.await.expect("server");
    assert_eq!(initial_n, Some(1), "the initial response and nothing more");
    assert!(
        quiet_until_answered,
        "a C++ server closes the connection over a REQUEST_N before the first response"
    );
    assert_eq!(frame_type, TYPE_REQUEST_N);
    assert_eq!(credit, Some(1));
}

#[fbinit::test]
async fn dropping_a_live_stream_cancels_it() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let request = answer_initial(&mut socket).await;
        socket
            .write_all(&stream_chunk(request.stream, "only", false))
            .await
            .expect("chunk");
        read_frame(&mut socket).await
    });

    let (_initial, mut chunks) = open_stream(address, RpcOptions::default())
        .await
        .expect("stream");
    chunks.next().await.expect("a chunk").expect("a chunk");
    drop(chunks);

    // The one place C++ does send a CANCEL (`RocketClient.cpp:1373-1388`): a
    // stream the caller walked away from. Six-byte header, nothing after it.
    let cancel = server.await.expect("server");
    assert_eq!(cancel.frame_type, TYPE_CANCEL);
    assert!(cancel.metadata.is_empty());
    assert!(cancel.data.is_empty());
}

#[fbinit::test]
async fn a_stream_that_finished_is_not_cancelled() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let request = answer_initial(&mut socket).await;
        socket
            .write_all(&stream_chunk(request.stream, "last", true))
            .await
            .expect("final chunk");
        // Whatever comes next: a CANCEL would be sitting in front of the unary
        // call the test makes afterwards.
        read_frame(&mut socket).await
    });

    let channel = channel(address, false);
    let (_initial, mut chunks) = channel
        .call_stream(
            c"Svc",
            c"Svc.count",
            request_message("count", "go"),
            RpcOptions::default(),
        )
        .await
        .expect("stream");
    chunks.next().await.expect("a chunk").expect("a chunk");
    assert!(chunks.next().await.is_none(), "COMPLETE ends the stream");
    drop(chunks);

    let follow_up = tokio::spawn(async move {
        let _ = channel
            .call(
                c"Svc",
                c"Svc.echo",
                request_message("echo", "after"),
                RpcOptions::default(),
            )
            .await;
    });
    let next = server.await.expect("server");
    assert_eq!(next.frame_type, TYPE_REQUEST_RESPONSE);
    follow_up.abort();
}

#[fbinit::test]
async fn a_stream_given_up_before_its_response_is_cancelled() {
    let (listener, address) = listener().await;
    let (gave_up, given_up) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        expect_setup(&mut socket).await;
        let request = read_frame(&mut socket).await;
        given_up.await.expect("the client gives up");
        socket
            .write_all(&frame_bytes(
                request.stream,
                TYPE_PAYLOAD,
                FLAG_NEXT,
                &reply_metadata(),
                b"",
            ))
            .await
            .expect("initial response");
        let frame =
            tokio::time::timeout(std::time::Duration::from_secs(5), read_frame(&mut socket))
                .await
                .expect("the client should have canceled the stream");
        let closed = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            socket.read(&mut [0u8; 64]),
        )
        .await;
        (request.stream, frame, closed)
    });

    let channel = channel(address, false);
    drop(channel.call_stream(
        c"Svc",
        c"Svc.count",
        request_message("count", "go"),
        RpcOptions::default(),
    ));
    drop(channel);
    gave_up.send(()).expect("server");

    let (stream, frame, closed) = server.await.expect("server");
    assert_eq!(frame.stream, stream);
    assert_eq!(frame.frame_type, TYPE_CANCEL);
    assert!(
        matches!(closed, Ok(Ok(0))),
        "the connection closes once nothing is in flight, got {closed:?}"
    );
}

async fn ends_after_an_unread_response(
    listener: TcpListener,
    frames: usize,
) -> (
    u32,
    Vec<Frame>,
    Result<std::io::Result<usize>, tokio::time::error::Elapsed>,
) {
    let (mut socket, _) = listener.accept().await.expect("accept");
    let request = answer_initial(&mut socket).await;
    let mut read = Vec::new();
    for _ in 0..frames {
        read.push(
            tokio::time::timeout(std::time::Duration::from_secs(5), read_frame(&mut socket))
                .await
                .expect("the client should have ended the call"),
        );
    }
    let closed = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        socket.read(&mut [0u8; 64]),
    )
    .await;
    (request.stream, read, closed)
}

#[fbinit::test]
async fn a_stream_dropped_with_its_response_unread_is_cancelled() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(ends_after_an_unread_response(listener, 1));

    let channel = channel(address, false);
    let call = channel.call_stream(
        c"Svc",
        c"Svc.count",
        request_message("count", "go"),
        RpcOptions::default(),
    );
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    drop(call);
    drop(channel);

    let (stream, frames, closed) = server.await.expect("server");
    assert_eq!(frames[0].stream, stream);
    assert_eq!(frames[0].frame_type, TYPE_CANCEL);
    assert!(
        matches!(closed, Ok(Ok(0))),
        "the connection closes once nothing is in flight, got {closed:?}"
    );
}

#[fbinit::test]
async fn a_sink_dropped_with_its_response_unread_is_aborted() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(ends_after_an_unread_response(listener, 1));

    let channel = channel(address, false);
    let call = channel.call_sink(
        c"Svc",
        c"Svc.collect",
        request_message("collect", "go"),
        RpcOptions::default(),
    );
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    drop(call);
    drop(channel);

    let (stream, frames, closed) = server.await.expect("server");
    assert_eq!(frames[0].stream, stream);
    assert_eq!(frames[0].frame_type, TYPE_ERROR);
    let mut data = frames[0].data.clone();
    assert_eq!(data.get_u32(), 0x0000_0201, "APPLICATION_ERROR");
    assert_eq!(
        data,
        Bytes::from_static(b"apache::thrift::TApplicationException: never called sink object")
    );
    assert!(
        matches!(closed, Ok(Ok(0))),
        "the connection closes once nothing is in flight, got {closed:?}"
    );
}

#[fbinit::test]
async fn a_bidi_stream_dropped_with_its_response_unread_ends_both_halves() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(ends_after_an_unread_response(listener, 2));

    let channel = channel(address, false);
    let call = channel.call_bidirectional(
        c"Svc",
        c"Svc.exchange",
        request_message("exchange", "go"),
        RpcOptions::default(),
    );
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    drop(call);
    drop(channel);

    let (stream, frames, closed) = server.await.expect("server");
    assert!(frames.iter().all(|frame| frame.stream == stream));
    assert_eq!(frames[0].frame_type, TYPE_CANCEL, "the stream half first");
    assert_eq!(frames[1].frame_type, TYPE_ERROR);
    let mut data = frames[1].data.clone();
    assert_eq!(data.get_u32(), 0x0000_0201, "APPLICATION_ERROR");
    assert_eq!(
        data,
        Bytes::from_static(b"apache::thrift::TApplicationException: never called sink object")
    );
    assert!(
        matches!(closed, Ok(Ok(0))),
        "the connection closes once nothing is in flight, got {closed:?}"
    );
}

fn stream_application_exception(
    item: Option<anyhow::Result<ClientStreamElement<Cursor<Bytes>>>>,
) -> ApplicationException {
    match item {
        Some(Ok(ClientStreamElement::ApplicationEx(payload))) => {
            let mut de = fbthrift::compact_protocol::CompactProtocolDeserializer::new(payload);
            ApplicationException::rs_thrift_read(&mut de).expect("exception")
        }
        other => panic!("expected an application exception, got {other:?}"),
    }
}

fn mismatched_chunk_checksum() -> Bytes {
    fbthrift::compact_protocol::serialize(&StreamPayloadMetadata {
        payloadMetadata: Some(PayloadMetadata::responseMetadata(
            PayloadResponseMetadata::default(),
        )),
        checksum: Some(Checksum {
            algorithm: ChecksumAlgorithm::XXH3_64,
            checksum: 1,
            salt: 0,
            ..Default::default()
        }),
        ..Default::default()
    })
}

fn assert_chunk_checksum_mismatch(exception: &ApplicationException) {
    assert_eq!(
        exception.type_,
        ApplicationExceptionErrorCode::ChecksumMismatch
    );
    assert_eq!(exception.message, "Checksum mismatch");
}

#[fbinit::test]
async fn a_chunk_that_fails_its_checksum_ends_the_stream() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let request = answer_initial(&mut socket).await;
        socket
            .write_all(&frame_bytes(
                request.stream,
                TYPE_PAYLOAD,
                FLAG_NEXT,
                &mismatched_chunk_checksum(),
                b"a chunk",
            ))
            .await
            .expect("chunk");
        stays_quiet(&mut socket, 200).await
    });

    let channel = channel(address, false);
    let (_, mut chunks) = channel
        .call_stream(
            c"Svc",
            c"Svc.count",
            request_message("count", ""),
            RpcOptions::default(),
        )
        .await
        .expect("stream");
    assert_chunk_checksum_mismatch(&stream_application_exception(chunks.next().await));
    assert!(chunks.next().await.is_none(), "and the stream ends");
    assert!(server.await.expect("server"), "with nothing sent back");
}

#[fbinit::test]
async fn a_chunk_that_fails_its_checksum_ends_a_bidi_receiving_half() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let request = answer_initial(&mut socket).await;
        socket
            .write_all(&frame_bytes(
                request.stream,
                TYPE_PAYLOAD,
                FLAG_NEXT,
                &mismatched_chunk_checksum(),
                b"a chunk",
            ))
            .await
            .expect("chunk");
        stays_quiet(&mut socket, 200).await
    });

    let channel = channel(address, false);
    let mut reply = channel
        .call_bidirectional(
            c"Svc",
            c"Svc.exchange",
            request_message("exchange", ""),
            RpcOptions::default(),
        )
        .await
        .expect("bidi");
    assert_chunk_checksum_mismatch(&stream_application_exception(reply.stream.next().await));
    assert!(
        reply.stream.next().await.is_none(),
        "and the receiving half ends"
    );
    assert!(server.await.expect("server"), "with nothing sent back");
}

#[fbinit::test]
async fn a_final_response_that_fails_its_checksum_fails_the_sink() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let request = open_sink(&mut socket).await;
        socket
            .write_all(&frame_bytes(
                request.stream,
                TYPE_PAYLOAD,
                FLAG_NEXT | FLAG_COMPLETE,
                &mismatched_chunk_checksum(),
                b"done",
            ))
            .await
            .expect("final response");
        stays_quiet(&mut socket, 200).await
    });

    let sink = start_sink(
        address,
        vec![ClientStreamElement::Reply(Bytes::from_static(b"item"))],
    );
    let Err(fbthrift::NonthrowingFunctionError::ApplicationException(exception)) =
        sink.await.expect("join")
    else {
        panic!("the sink should fail");
    };
    assert_chunk_checksum_mismatch(&exception);
    assert!(server.await.expect("server"), "with nothing sent back");
}

#[fbinit::test]
async fn a_stream_error_frame_is_a_typed_application_exception() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let request = answer_initial(&mut socket).await;
        let mut data = BytesMut::new();
        data.put_u32(0x0000_0203);
        data.put_slice(&fbthrift::compact_protocol::serialize(&StreamRpcError {
            code: Some(StreamRpcErrorCode::SERVER_CLOSING_CONNECTION),
            name_utf8: Some("SERVER_CLOSING_CONNECTION".to_owned()),
            what_utf8: Some("Server closing connection, cancelling stream".to_owned()),
            ..Default::default()
        }));
        socket
            .write_all(&frame_bytes(request.stream, TYPE_ERROR, 0, &[], &data))
            .await
            .expect("error frame");
        let _ = socket.read(&mut [0u8; 64]).await;
    });

    let (_initial, mut chunks) = open_stream(address, RpcOptions::default())
        .await
        .expect("stream");
    let exception = stream_application_exception(chunks.next().await);
    assert_eq!(exception.type_, ApplicationExceptionErrorCode::Interruption);
    assert_eq!(
        exception.message,
        "Server closing connection, cancelling stream"
    );
    assert!(chunks.next().await.is_none(), "the error ends the stream");
    drop(chunks);
    server.await.expect("server");
}

#[fbinit::test]
async fn a_credit_timeout_sent_as_an_application_error_is_a_typed_timeout() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let request = answer_initial(&mut socket).await;
        let mut data = BytesMut::new();
        data.put_u32(0x0000_0201);
        data.put_slice(&fbthrift::compact_protocol::serialize(&StreamRpcError {
            code: Some(StreamRpcErrorCode::CREDIT_TIMEOUT),
            name_utf8: Some("CREDIT_TIMEOUT".to_owned()),
            what_utf8: Some("Stream credit timeout: chunksInMemory=0".to_owned()),
            ..Default::default()
        }));
        socket
            .write_all(&frame_bytes(request.stream, TYPE_ERROR, 0, &[], &data))
            .await
            .expect("error frame");
        let _ = socket.read(&mut [0u8; 64]).await;
    });

    let (_initial, mut chunks) = open_stream(address, RpcOptions::default())
        .await
        .expect("stream");
    let exception = stream_application_exception(chunks.next().await);
    assert_eq!(exception.type_, ApplicationExceptionErrorCode::Timeout);
    assert_eq!(exception.message, "Stream credit timeout: chunksInMemory=0");
    drop(chunks);
    server.await.expect("server");
}

async fn interaction_frames(name: &'static CStr) -> Vec<Frame> {
    let (listener, address) = listener().await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        expect_setup(&mut socket).await;
        let mut frames = Vec::new();
        for _ in 0..2 {
            let request = read_frame(&mut socket).await;
            socket
                .write_all(&frame_bytes(
                    request.stream,
                    TYPE_PAYLOAD,
                    FLAG_NEXT | FLAG_COMPLETE,
                    &reply_metadata(),
                    &request.data,
                ))
                .await
                .expect("reply");
            frames.push(request);
        }
        frames.push(read_frame(&mut socket).await);
        frames
    });

    let channel = channel(address, false);
    let interaction = channel.create_interaction(name).expect("interaction");
    for _ in 0..2 {
        interaction
            .call(
                c"Svc",
                c"Svc.echo",
                request_message("echo", "payload"),
                RpcOptions::default(),
            )
            .await
            .expect("call");
    }
    drop(interaction);
    server.await.expect("server")
}

#[fbinit::test]
async fn an_interaction_names_itself_once_then_sends_the_bare_id() {
    let frames = interaction_frames(c"Counter").await;

    let first: RequestRpcMetadata =
        fbthrift::compact_protocol::deserialize(&frames[0].metadata[..]).expect("first metadata");
    let create = first.interactionCreate.expect("the first request creates");
    assert_eq!(create.interactionName, "Counter");
    assert!(create.interactionId > 0, "ids are positive");
    assert_eq!(
        first.interactionId, None,
        "interactionId and interactionCreate are mutually exclusive"
    );

    let second: RequestRpcMetadata =
        fbthrift::compact_protocol::deserialize(&frames[1].metadata[..]).expect("second metadata");
    assert_eq!(second.interactionId, Some(create.interactionId));
    assert_eq!(
        second.interactionCreate, None,
        "the name travels exactly once"
    );

    let terminate = &frames[2];
    assert_eq!(terminate.frame_type, TYPE_METADATA_PUSH);
    assert_eq!(terminate.stream, 0);
    assert!(terminate.data.is_empty(), "METADATA_PUSH carries no data");
    // Compact whatever the channel negotiated: `RocketClient.cpp:1862-1866`
    // reaches past the negotiated metadata protocol for `packCompact`.
    let push: ClientPushMetadata =
        fbthrift::compact_protocol::deserialize(&terminate.metadata[..]).expect("push metadata");
    match push {
        ClientPushMetadata::interactionTerminate(terminate) => {
            assert_eq!(terminate.interactionId, create.interactionId);
        }
        other => panic!("expected an interactionTerminate, got {other:?}"),
    }
}

#[fbinit::test]
async fn two_interactions_on_one_channel_get_different_ids() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        expect_setup(&mut socket).await;
        let mut creates = Vec::new();
        for _ in 0..2 {
            let request = read_frame(&mut socket).await;
            socket
                .write_all(&frame_bytes(
                    request.stream,
                    TYPE_PAYLOAD,
                    FLAG_NEXT | FLAG_COMPLETE,
                    &reply_metadata(),
                    &request.data,
                ))
                .await
                .expect("reply");
            let metadata: RequestRpcMetadata =
                fbthrift::compact_protocol::deserialize(&request.metadata[..]).expect("metadata");
            creates.push(metadata.interactionCreate.expect("create"));
        }
        let mut terminated = Vec::new();
        for _ in 0..2 {
            let frame = read_frame(&mut socket).await;
            assert_eq!(frame.frame_type, TYPE_METADATA_PUSH);
            let push: ClientPushMetadata =
                fbthrift::compact_protocol::deserialize(&frame.metadata[..]).expect("push");
            match push {
                ClientPushMetadata::interactionTerminate(terminate) => {
                    terminated.push(terminate.interactionId);
                }
                other => panic!("expected an interactionTerminate, got {other:?}"),
            }
        }
        (creates, terminated)
    });

    let channel = channel(address, false);
    let mut interactions = Vec::new();
    for _ in 0..2 {
        let interaction = channel.create_interaction(c"Counter").expect("interaction");
        interaction
            .call(
                c"Svc",
                c"Svc.echo",
                request_message("echo", "payload"),
                RpcOptions::default(),
            )
            .await
            .expect("call");
        interactions.push(interaction);
    }
    drop(interactions);

    let (creates, mut terminated) = server.await.expect("server");
    assert_ne!(creates[0].interactionId, creates[1].interactionId);
    terminated.sort_unstable();
    let mut created = vec![creates[0].interactionId, creates[1].interactionId];
    created.sort_unstable();
    assert_eq!(
        terminated, created,
        "each interaction terminates its own id"
    );
}

#[fbinit::test]
async fn an_unused_interaction_sends_nothing() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        expect_setup(&mut socket).await;
        let request = read_frame(&mut socket).await;
        socket
            .write_all(&frame_bytes(
                request.stream,
                TYPE_PAYLOAD,
                FLAG_NEXT | FLAG_COMPLETE,
                &reply_metadata(),
                &request.data,
            ))
            .await
            .expect("reply");
        request
    });

    let channel = channel(address, false);
    drop(channel.create_interaction(c"Counter").expect("interaction"));
    // The next frame the peer sees has to be this call, not a terminate for an
    // interaction it was never told about.
    channel
        .call(
            c"Svc",
            c"Svc.echo",
            request_message("echo", "payload"),
            RpcOptions::default(),
        )
        .await
        .expect("call");

    let request = server.await.expect("server");
    let metadata: RequestRpcMetadata =
        fbthrift::compact_protocol::deserialize(&request.metadata[..]).expect("metadata");
    assert_eq!(request.frame_type, TYPE_REQUEST_RESPONSE);
    assert_eq!(metadata.interactionCreate, None);
    assert_eq!(metadata.interactionId, None);
}

/// See `Crc32cDetail.cpp:246,286`, `folly::crc32c` runs with no complement.
fn folly_crc32c(start: u32, data: &[u8]) -> u32 {
    !crc32c::crc32c_append(!start, data)
}

fn checksum_of(algorithm: ChecksumAlgorithm, data: &[u8], salt: i64) -> i64 {
    match algorithm {
        ChecksumAlgorithm::CRC32 => i64::from(folly_crc32c(salt as u32, data)),
        ChecksumAlgorithm::XXH3_64 => {
            xxhash_rust::xxh3::xxh3_64_with_seed(data, salt as u64) as i64
        }
        other => panic!("no checksum defined for {other:?}"),
    }
}

fn reply_metadata_with(checksum: Checksum, compression: Option<CompressionAlgorithm>) -> Bytes {
    fbthrift::compact_protocol::serialize(&ResponseRpcMetadata {
        payloadMetadata: Some(PayloadMetadata::responseMetadata(PayloadResponseMetadata {
            ..Default::default()
        })),
        checksum: Some(checksum),
        compression,
        ..Default::default()
    })
}

async fn exchange_with_reply_checksum(
    requested: nativeclient::Checksum,
    reply: impl FnOnce(&Bytes) -> (Checksum, Option<CompressionAlgorithm>, Bytes) + Send + 'static,
) -> (RequestRpcMetadata, Bytes, DecodedReply) {
    let (listener, address) = listener().await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        expect_setup(&mut socket).await;
        let request = read_frame(&mut socket).await;
        let (checksum, compression, data) = reply(&request.data);
        socket
            .write_all(&frame_bytes(
                request.stream,
                TYPE_PAYLOAD,
                FLAG_NEXT | FLAG_COMPLETE,
                &reply_metadata_with(checksum, compression),
                &data,
            ))
            .await
            .expect("reply");
        request
    });

    let options = RpcOptions::builder().checksum(requested).build();
    let channel = channel(address, false);
    let response = channel
        .call(
            c"Svc",
            c"Svc.echo",
            request_message("echo", "payload"),
            options,
        )
        .await
        .expect("call");
    let request = server.await.expect("server");
    let metadata: RequestRpcMetadata =
        fbthrift::compact_protocol::deserialize(&request.metadata[..]).expect("request metadata");
    (metadata, request.data, decode_reply(response))
}

fn passthrough(data: &Bytes) -> (Checksum, Option<CompressionAlgorithm>, Bytes) {
    (
        Checksum {
            algorithm: ChecksumAlgorithm::NONE,
            ..Default::default()
        },
        None,
        data.clone(),
    )
}

#[fbinit::test]
async fn a_requested_checksum_covers_the_data_section_alone() {
    for (requested, algorithm) in [
        (nativeclient::Checksum::Crc32, ChecksumAlgorithm::CRC32),
        (nativeclient::Checksum::Xxh3_64, ChecksumAlgorithm::XXH3_64),
    ] {
        let (metadata, data, _) = exchange_with_reply_checksum(requested, passthrough).await;
        let sent = metadata.checksum.clone().expect("a checksum was requested");
        assert_eq!(sent.algorithm, algorithm);
        assert_eq!(sent.checksum, checksum_of(algorithm, &data, sent.salt));
        assert_ne!(
            sent.checksum,
            checksum_of(
                algorithm,
                &metadata.name.clone().unwrap_or_default().into_bytes(),
                sent.salt
            ),
            "the checksum should be over the payload, not anything else"
        );
        assert_eq!(
            metadata.crc32c, None,
            "the struct and the scalar field are alternatives"
        );
    }
}

#[fbinit::test]
async fn the_server_only_algorithm_uses_the_scalar_field() {
    let (metadata, data, _) =
        exchange_with_reply_checksum(nativeclient::Checksum::ServerOnlyCrc32, passthrough).await;
    assert_eq!(metadata.checksum, None);
    assert_eq!(metadata.crc32c, Some(folly_crc32c(u32::MAX, &data) as i32));
}

#[fbinit::test]
async fn a_correct_reply_checksum_passes() {
    let (_, _, reply) = exchange_with_reply_checksum(nativeclient::Checksum::Xxh3_64, |data| {
        (
            Checksum {
                algorithm: ChecksumAlgorithm::XXH3_64,
                checksum: checksum_of(ChecksumAlgorithm::XXH3_64, data, 99),
                salt: 99,
                ..Default::default()
            },
            None,
            data.clone(),
        )
    })
    .await;
    assert_eq!(reply.message_type, MessageType::Reply);
}

#[fbinit::test]
async fn a_wrong_reply_checksum_is_a_checksum_mismatch() {
    let (_, _, reply) = exchange_with_reply_checksum(nativeclient::Checksum::Crc32, |data| {
        (
            Checksum {
                algorithm: ChecksumAlgorithm::CRC32,
                checksum: checksum_of(ChecksumAlgorithm::CRC32, data, 7) ^ 1,
                salt: 7,
                ..Default::default()
            },
            None,
            data.clone(),
        )
    })
    .await;
    assert_eq!(reply.message_type, MessageType::Exception);
    let mut de = fbthrift::compact_protocol::CompactProtocolDeserializer::new(Cursor::new(
        reply.body.clone(),
    ));
    let exception = ApplicationException::rs_thrift_read(&mut de).expect("exception");
    assert_eq!(
        exception.type_,
        ApplicationExceptionErrorCode::ChecksumMismatch
    );
    assert_eq!(exception.message, "Checksum mismatch");
}

#[fbinit::test]
async fn a_zeroed_reply_checksum_passes() {
    let (_, _, reply) =
        exchange_with_reply_checksum(nativeclient::Checksum::Crc32, passthrough).await;
    assert_eq!(reply.message_type, MessageType::Reply);
}

/// C++ skips validation outright when the reply arrived compressed, rather than
/// validating what it decompressed (`ChecksumPayloadSerializerStrategy.h:286-292`)
#[fbinit::test]
async fn a_compressed_reply_is_not_validated() {
    let (_, _, reply) = exchange_with_reply_checksum(nativeclient::Checksum::Crc32, |data| {
        (
            Checksum {
                algorithm: ChecksumAlgorithm::CRC32,
                checksum: 0x0bad_0bad,
                salt: 1,
                ..Default::default()
            },
            Some(CompressionAlgorithm::ZSTD),
            Bytes::from(zstd::stream::encode_all(&data[..], 3).expect("compress")),
        )
    })
    .await;
    assert_eq!(reply.message_type, MessageType::Reply);
}

#[fbinit::test]
async fn pooled_channel_opens_one_connection_per_slot() {
    const CALLS: usize = 4;
    let (listener, address) = listener().await;
    let server = tokio::spawn(async move {
        let mut sockets = Vec::new();
        for _ in 0..CALLS {
            let (mut socket, _) = listener.accept().await.expect("accept");
            expect_setup(&mut socket).await;
            let request = read_frame(&mut socket).await;
            socket
                .write_all(&frame_bytes(
                    request.stream,
                    TYPE_PAYLOAD,
                    FLAG_NEXT | FLAG_COMPLETE,
                    &reply_metadata(),
                    b"",
                ))
                .await
                .expect("reply");
            // Each connection saw stream id 1, because each has its own driver.
            assert_eq!(request.stream, 1);
            sockets.push(socket);
        }
        sockets.len()
    });

    let channel = channel(address, true);
    for _ in 0..CALLS {
        channel
            .call(
                c"Svc",
                c"Svc.echo",
                request_message("echo", ""),
                RpcOptions::default(),
            )
            .await
            .expect("call");
    }
    assert_eq!(server.await.expect("server"), CALLS);
}

#[fbinit::test]
async fn stream_ids_are_odd_and_increase_by_two() {
    const CALLS: usize = 5;
    let (listener, address) = listener().await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        expect_setup(&mut socket).await;
        let mut ids = Vec::new();
        for _ in 0..CALLS {
            let request = read_frame(&mut socket).await;
            ids.push(request.stream);
            socket
                .write_all(&frame_bytes(
                    request.stream,
                    TYPE_PAYLOAD,
                    FLAG_NEXT | FLAG_COMPLETE,
                    &reply_metadata(),
                    b"",
                ))
                .await
                .expect("reply");
        }
        ids
    });

    let channel = channel(address, false);
    for _ in 0..CALLS {
        channel
            .call(
                c"Svc",
                c"Svc.echo",
                request_message("echo", ""),
                RpcOptions::default(),
            )
            .await
            .expect("call");
    }
    assert_eq!(server.await.expect("server"), vec![1, 3, 5, 7, 9]);
}

#[fbinit::test]
async fn binary_protocol_channel_sends_binary() {
    let (listener, address) = listener().await;
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        expect_setup(&mut socket).await;
        let request = read_frame(&mut socket).await;
        let metadata: RequestRpcMetadata =
            fbthrift::compact_protocol::deserialize(&request.metadata).expect("metadata");
        socket
            .write_all(&frame_bytes(
                request.stream,
                TYPE_PAYLOAD,
                FLAG_NEXT | FLAG_COMPLETE,
                &reply_metadata(),
                b"body",
            ))
            .await
            .expect("reply");
        metadata
    });

    let channel = NativeChannelBuilder::from_sock_addr(address)
        .plaintext()
        .channel_pool(false)
        .protocol(nativeclient::WireProtocol::Binary)
        .executor(nativeclient::Executor::Handle(
            tokio::runtime::Handle::current(),
        ))
        .build_channel()
        .expect("channel");

    let message = fbthrift::serialize!(fbthrift::BinaryProtocol<Bytes>, |p: &mut _| {
        p.write_message_begin("echo", MessageType::Call, 0);
        p.write_struct_begin("args");
        p.write_field_stop();
        p.write_struct_end();
        p.write_message_end();
    });
    let response = channel
        .call(c"Svc", c"Svc.echo", message, RpcOptions::default())
        .await
        .expect("call");

    let metadata = server.await.expect("server");
    assert_eq!(
        metadata.protocol,
        Some(ProtocolId::BINARY),
        "the channel protocol, not the envelope, decides the wire protocol"
    );

    let bytes = response.into_inner();
    let mut de =
        fbthrift::binary_protocol::BinaryProtocolDeserializer::new(Cursor::new(bytes.clone()));
    let ((), message_type, _) = de.read_message_begin(|_| ()).expect("message begin");
    assert_eq!(message_type, MessageType::Reply);
    let consumed = <fbthrift::BinaryProtocol<Bytes> as fbthrift::Protocol>::into_buffer(de)
        .position() as usize;
    assert_eq!(bytes.slice(consumed..), Bytes::from_static(b"body"));
}

// --- TLS ---

fn identity(name: &str) -> String {
    format!("spiffe://example.org/{name}")
}

struct Authority {
    pem: String,
    issuer: rcgen::Issuer<'static, rcgen::KeyPair>,
}

fn authority() -> Authority {
    let mut params = rcgen::CertificateParams::default();
    params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    // TODO: update in 2029
    params.not_after = rcgen::date_time_ymd(2030, 1, 1);
    let key = rcgen::KeyPair::generate().expect("ca key");
    let pem = params.self_signed(&key).expect("ca cert").pem();
    Authority {
        pem,
        issuer: rcgen::Issuer::new(params, key),
    }
}

fn leaf(authority: &Authority, uri: &str, common_name: &str) -> (String, String) {
    let mut params = rcgen::CertificateParams::new(vec!["localhost".to_owned()]).expect("params");
    params
        .subject_alt_names
        .push(rcgen::SanType::URI(uri.try_into().expect("ia5 uri")));
    let mut name = rcgen::DistinguishedName::new();
    name.push(rcgen::DnType::CommonName, common_name);
    params.distinguished_name = name;
    params.not_after = rcgen::date_time_ymd(2030, 1, 1);
    let key = rcgen::KeyPair::generate().expect("leaf key");
    let cert = params
        .signed_by(&key, &authority.issuer)
        .expect("leaf cert");
    (cert.pem(), key.serialize_pem())
}

fn write(directory: &std::path::Path, name: &str, contents: &str) -> String {
    let path = directory.join(name);
    std::fs::write(&path, contents).expect("write pem");
    path.to_str().expect("utf8 path").to_owned()
}

struct Pki {
    authority: Authority,
    _directory: tempfile::TempDir,
    ca_path: String,
    client_cert_path: String,
    client_key_path: String,
    server_certs: Vec<rustls::pki_types::CertificateDer<'static>>,
    server_key: rustls::pki_types::PrivateKeyDer<'static>,
    roots: std::sync::Arc<rustls::RootCertStore>,
}

fn pki() -> Pki {
    let authority = authority();
    let (server_cert, server_key) = leaf(
        &authority,
        &identity("wire_test_server"),
        "wire_test_server",
    );
    let (client_cert, client_key) = leaf(
        &authority,
        &identity("wire_test_client"),
        "wire_test_client",
    );
    let directory = tempfile::TempDir::new().expect("temp dir");

    let mut roots = rustls::RootCertStore::empty();
    roots.add_parsable_certificates(
        rustls_pemfile::certs(&mut authority.pem.as_bytes())
            .collect::<Result<Vec<_>, _>>()
            .expect("ca der"),
    );

    Pki {
        ca_path: write(directory.path(), "ca.pem", &authority.pem),
        client_cert_path: write(directory.path(), "client.pem", &client_cert),
        client_key_path: write(directory.path(), "client.key", &client_key),
        server_certs: rustls_pemfile::certs(&mut server_cert.as_bytes())
            .collect::<Result<Vec<_>, _>>()
            .expect("server der"),
        server_key: rustls_pemfile::private_key(&mut server_key.as_bytes())
            .expect("server key")
            .expect("a server key"),
        roots: std::sync::Arc::new(roots),
        authority,
        _directory: directory,
    }
}

impl Pki {
    fn leaf(
        &self,
        uri: &str,
        common_name: &str,
    ) -> (
        Vec<rustls::pki_types::CertificateDer<'static>>,
        rustls::pki_types::PrivateKeyDer<'static>,
    ) {
        let (cert, key) = leaf(&self.authority, uri, common_name);
        (
            rustls_pemfile::certs(&mut cert.as_bytes())
                .collect::<Result<Vec<_>, _>>()
                .expect("leaf der"),
            rustls_pemfile::private_key(&mut key.as_bytes())
                .expect("leaf key")
                .expect("a leaf key"),
        )
    }
}

#[derive(Debug)]
struct Presents(std::sync::Arc<rustls::sign::CertifiedKey>);

impl rustls::server::ResolvesServerCert for Presents {
    fn resolve(
        &self,
        _client_hello: rustls::server::ClientHello<'_>,
    ) -> Option<std::sync::Arc<rustls::sign::CertifiedKey>> {
        Some(std::sync::Arc::clone(&self.0))
    }
}

fn presenting(
    listener: TcpListener,
    chain: Vec<rustls::pki_types::CertificateDer<'static>>,
    key: rustls::pki_types::PrivateKeyDer<'static>,
) -> tokio::task::JoinHandle<()> {
    let provider = std::sync::Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let signer = provider
        .key_provider
        .load_private_key(key)
        .expect("a signing key");
    let mut config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("aws-lc-rs supports rustls' default protocol versions")
        .with_no_client_auth()
        .with_cert_resolver(std::sync::Arc::new(Presents(std::sync::Arc::new(
            rustls::sign::CertifiedKey::new(chain, signer),
        ))));
    config.alpn_protocols = vec![b"rs".to_vec()];
    let acceptor = tokio_rustls::TlsAcceptor::from(std::sync::Arc::new(config));
    tokio::spawn(async move {
        let (socket, _) = listener.accept().await.expect("accept");
        let _ = acceptor.accept(socket).await;
    })
}

fn tls_peer(listener: TcpListener, pki: &Pki) -> tokio::task::JoinHandle<()> {
    let provider = std::sync::Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
        pki.roots.clone(),
        provider.clone(),
    )
    .build()
    .expect("client verifier");
    let mut config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("aws-lc-rs supports rustls' default protocol versions")
        .with_client_cert_verifier(verifier)
        .with_single_cert(pki.server_certs.clone(), pki.server_key.clone_key())
        .expect("server cert");
    config.alpn_protocols = vec![b"rs".to_vec()];
    let acceptor = tokio_rustls::TlsAcceptor::from(std::sync::Arc::new(config));

    tokio::spawn(async move {
        let (socket, _) = listener.accept().await.expect("accept");
        let mut tls = acceptor.accept(socket).await.expect("server handshake");
        assert_eq!(
            tls.get_ref().1.alpn_protocol(),
            Some(&b"rs"[..]),
            "rocket requires the rs ALPN"
        );
        assert!(
            !tls.get_ref()
                .1
                .peer_certificates()
                .expect("the client sent a certificate")
                .is_empty(),
            "the handshake was mutual"
        );

        expect_setup(&mut tls).await;
        let request = read_frame(&mut tls).await;
        assert_eq!(request.frame_type, TYPE_REQUEST_RESPONSE);
        tls.write_all(&frame_bytes(
            request.stream,
            TYPE_PAYLOAD,
            FLAG_NEXT | FLAG_COMPLETE,
            &reply_metadata(),
            b"body",
        ))
        .await
        .expect("reply");
        tls.flush().await.expect("flush");
    })
}

#[derive(Debug)]
struct SanUris;

impl nativeclient::PeerIdentityReader<String> for SanUris {
    fn peer_identities(
        &self,
        leaf: &rustls::pki_types::CertificateDer<'_>,
    ) -> anyhow::Result<Vec<String>> {
        let (_, certificate) = x509_parser::parse_x509_certificate(leaf)
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        Ok(certificate
            .subject_alternative_name()?
            .into_iter()
            .flat_map(|names| names.value.general_names.iter())
            .filter_map(|name| match name {
                x509_parser::extensions::GeneralName::URI(uri) => Some((*uri).to_owned()),
                _ => None,
            })
            .collect())
    }
}

struct BySanUri;

impl nativeclient::ChannelDefaults for BySanUri {
    type Identity = String;
    type Ca = nativeclient::CallerCa;

    fn identity_reader() -> Option<std::sync::Arc<dyn nativeclient::PeerIdentityReader<String>>> {
        Some(std::sync::Arc::new(SanUris))
    }

    fn tls(_: &nativeclient::Transport) -> nativeclient::TlsDefaults {
        nativeclient::TlsDefaults::default()
    }
}

fn tls_channel(
    address: SocketAddr,
    pki: &Pki,
    expected: Vec<String>,
    enforce: bool,
) -> Result<NativeChannel<String, Observed>, nativeclient::ThriftError> {
    nativeclient::ChannelBuilder::<BySanUri>::from_sock_addr(address)
        .channel_pool(false)
        .recv_timeout(Duration::from_secs(5))
        .tls(
            Tls::builder()
                .certificate_paths(nativeclient::CertificatePaths {
                    cert_path: pki.client_cert_path.clone(),
                    key_path: pki.client_key_path.clone(),
                    ca_path: pki.ca_path.clone(),
                })
                .expected_identities(expected)
                .peer_identity(if enforce {
                    Check::Enforce
                } else {
                    Check::Observe
                }),
        )
        .executor(nativeclient::Executor::Handle(
            tokio::runtime::Handle::current(),
        ))
        .build_channel_observing()
}

#[fbinit::test]
async fn tls_round_trip_pins_the_peer_by_identity() {
    let pki = pki();
    let (listener, address) = listener().await;
    let server = tls_peer(listener, &pki);

    let channel =
        tls_channel(address, &pki, vec![identity("wire_test_server")], true).expect("channel");
    let response = channel
        .call(
            c"Svc",
            c"Svc.echo",
            request_message("echo", ""),
            RpcOptions::default(),
        )
        .await
        .expect("a reply over TLS");
    assert_eq!(decode_reply(response).body, Bytes::from_static(b"body"));

    let handshake = channel.handshake().expect("a finished handshake");
    assert!(handshake.completed);
    assert_eq!(
        handshake.identities,
        Some(vec![identity("wire_test_server")]),
        "the observed peer is the one the server certificate names"
    );
    assert_eq!(handshake.alpn.as_deref(), Some(&b"rs"[..]));
    assert_eq!(
        handshake.client_auth,
        nativeclient::ClientAuth::Sent,
        "the server asked for a client certificate and got one"
    );
    assert_eq!(handshake.subject.as_deref(), Some("CN=wire_test_server"));
    server.await.expect("server");
}

#[fbinit::test]
async fn a_server_that_wants_no_client_certificate_says_so() {
    let pki = pki();
    let (listener, address) = listener().await;

    let mut config = rustls::ServerConfig::builder_with_provider(std::sync::Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .expect("aws-lc-rs supports rustls' default protocol versions")
    .with_no_client_auth()
    .with_single_cert(pki.server_certs.clone(), pki.server_key.clone_key())
    .expect("server cert");
    config.alpn_protocols = vec![b"rs".to_vec()];
    let acceptor = tokio_rustls::TlsAcceptor::from(std::sync::Arc::new(config));
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.expect("accept");
        let mut tls = acceptor.accept(socket).await.expect("server handshake");
        expect_setup(&mut tls).await;
        let request = read_frame(&mut tls).await;
        tls.write_all(&frame_bytes(
            request.stream,
            TYPE_PAYLOAD,
            FLAG_NEXT | FLAG_COMPLETE,
            &reply_metadata(),
            b"body",
        ))
        .await
        .expect("reply");
        tls.flush().await.expect("flush");
    });

    let channel = tls_channel(address, &pki, Vec::new(), true).expect("channel");
    channel
        .call(
            c"Svc",
            c"Svc.echo",
            request_message("echo", ""),
            RpcOptions::default(),
        )
        .await
        .expect("a reply");
    assert_eq!(
        channel.handshake().expect("handshake").client_auth,
        nativeclient::ClientAuth::NotRequested,
        "no CertificateRequest arrived, so the resolver never ran"
    );
    server.await.expect("server");
}

#[fbinit::test]
async fn a_certified_key_is_presented_and_the_certificate_paths_go_unread() {
    let pki = pki();
    let (listener, address) = listener().await;
    let server = tls_peer(listener, &pki);

    let read = |path: &str| std::fs::read(path).expect("a pem the pki wrote");
    let key = rustls::sign::CertifiedKey::from_der(
        rustls_pemfile::certs(&mut read(&pki.client_cert_path).as_slice())
            .collect::<Result<Vec<_>, _>>()
            .expect("client der"),
        rustls_pemfile::private_key(&mut read(&pki.client_key_path).as_slice())
            .expect("client key")
            .expect("a client key"),
        &rustls::crypto::aws_lc_rs::default_provider(),
    )
    .expect("a certified key");
    let channel = nativeclient::ChannelBuilder::<BySanUri>::from_sock_addr(address)
        .channel_pool(false)
        .recv_timeout(Duration::from_secs(5))
        .tls(
            Tls::builder()
                .certificate_paths(nativeclient::CertificatePaths {
                    cert_path: "/nonexistent/client.pem".to_owned(),
                    key_path: "/nonexistent/client.key".to_owned(),
                    ca_path: pki.ca_path.clone(),
                })
                .client_certificate(ClientCertificate::Key(std::sync::Arc::new(key)))
                .expected_identities(vec![identity("wire_test_server")]),
        )
        .executor(nativeclient::Executor::Handle(
            tokio::runtime::Handle::current(),
        ))
        .build_channel_observing()
        .expect("a channel whose certificate paths name nothing");
    channel
        .call(
            c"Svc",
            c"Svc.echo",
            request_message("echo", ""),
            RpcOptions::default(),
        )
        .await
        .expect("a reply over TLS");
    assert_eq!(
        channel.handshake().expect("handshake").client_auth,
        nativeclient::ClientAuth::Sent,
        "the server asked and got the certified key's certificate, which it verified"
    );
    server.await.expect("server");
}

#[fbinit::test]
async fn a_peer_that_is_not_the_expected_one_is_refused() {
    let pki = pki();
    let (listener, address) = listener().await;
    let _server = tls_peer(listener, &pki);

    let channel =
        tls_channel(address, &pki, vec![identity("somebody_else")], true).expect("channel");
    let error = channel
        .call(
            c"Svc",
            c"Svc.echo",
            request_message("echo", ""),
            RpcOptions::default(),
        )
        .await
        .expect_err("the peer is not who the channel pinned");
    assert!(
        error.to_string().contains("wire_test_server"),
        "the failure names who answered, got {error}"
    );
}

#[derive(Debug)]
struct ExactCertificate;

impl nativeclient::PeerIdentityReader<rustls::pki_types::CertificateDer<'static>>
    for ExactCertificate
{
    fn peer_identities(
        &self,
        leaf: &rustls::pki_types::CertificateDer<'_>,
    ) -> anyhow::Result<Vec<rustls::pki_types::CertificateDer<'static>>> {
        Ok(vec![leaf.clone().into_owned()])
    }
}

struct ByCertificate;

impl nativeclient::ChannelDefaults for ByCertificate {
    type Identity = rustls::pki_types::CertificateDer<'static>;
    type Ca = nativeclient::CallerCa;

    fn identity_reader()
    -> Option<std::sync::Arc<dyn nativeclient::PeerIdentityReader<Self::Identity>>> {
        None
    }

    fn tls(_: &nativeclient::Transport) -> nativeclient::TlsDefaults {
        nativeclient::TlsDefaults::default()
    }
}

fn exact_certificate_channel(
    address: SocketAddr,
    pki: &Pki,
    expected: rustls::pki_types::CertificateDer<'static>,
) -> NativeChannel<rustls::pki_types::CertificateDer<'static>, Observed> {
    nativeclient::ChannelBuilder::<ByCertificate>::from_sock_addr(address)
        .tls(
            Tls::builder()
                .identity_reader(std::sync::Arc::new(ExactCertificate))
                .certificate_paths(nativeclient::CertificatePaths {
                    cert_path: pki.client_cert_path.clone(),
                    key_path: pki.client_key_path.clone(),
                    ca_path: pki.ca_path.clone(),
                })
                .expected_identities([expected]),
        )
        .channel_pool(false)
        .recv_timeout(Duration::from_secs(5))
        .executor(nativeclient::Executor::Handle(
            tokio::runtime::Handle::current(),
        ))
        .build_channel_observing()
        .expect("channel")
}

#[fbinit::test]
async fn a_plugged_in_reader_pins_and_names_the_peer() {
    let pki = pki();
    let (listener, address) = listener().await;
    let server = tls_peer(listener, &pki);
    let leaf = pki.server_certs[0].clone();

    let channel = exact_certificate_channel(address, &pki, leaf.clone());
    channel
        .call(
            c"Svc",
            c"Svc.echo",
            request_message("echo", ""),
            RpcOptions::default(),
        )
        .await
        .expect("the peer presents the pinned certificate");
    assert_eq!(channel.peer_identities(), Some(vec![leaf]));
    server.await.expect("server");
}

#[fbinit::test]
async fn a_plugged_in_reader_refuses_a_peer_it_was_not_pinned_to() {
    let pki = pki();
    let (listener, address) = listener().await;
    let _server = tls_peer(listener, &pki);

    let channel = exact_certificate_channel(
        address,
        &pki,
        rustls::pki_types::CertificateDer::from(b"some other certificate".to_vec()),
    );
    channel
        .call(
            c"Svc",
            c"Svc.echo",
            request_message("echo", ""),
            RpcOptions::default(),
        )
        .await
        .expect_err("the peer does not present the pinned certificate");
}

#[fbinit::test]
async fn enforcement_off_still_requires_a_certificate_the_ca_vouches_for() {
    let pki = pki();
    let (listener, address) = listener().await;
    let server = tls_peer(listener, &pki);

    let channel =
        tls_channel(address, &pki, vec![identity("somebody_else")], false).expect("channel");
    let response = channel
        .call(
            c"Svc",
            c"Svc.echo",
            request_message("echo", ""),
            RpcOptions::default(),
        )
        .await
        .expect("an unpinned peer is still accepted");
    assert_eq!(decode_reply(response).body, Bytes::from_static(b"body"));
    assert_eq!(
        channel.peer_identities(),
        Some(vec![identity("wire_test_server")]),
        "not enforcing still observes"
    );
    server.await.expect("server");
}

#[fbinit::test]
async fn a_failed_handshake_leaves_the_peer_last_proven() {
    let pki = pki();
    let channel = |address: SocketAddr, enforce: bool| {
        nativeclient::ChannelBuilder::<BySanUri>::from_sock_addr(address)
            .channel_pool(false)
            .recv_timeout(Duration::from_secs(5))
            .tls(
                Tls::builder()
                    .certificate_paths(nativeclient::CertificatePaths {
                        cert_path: pki.client_cert_path.clone(),
                        key_path: pki.client_key_path.clone(),
                        ca_path: pki.ca_path.clone(),
                    })
                    .expected_identities([identity("wire_test_server")])
                    .peer_identity(if enforce {
                        Check::Enforce
                    } else {
                        Check::Observe
                    }),
            )
            .executor(nativeclient::Executor::Handle(
                tokio::runtime::Handle::current(),
            ))
            .build_channel_observing()
            .expect("channel")
    };
    let proven = Some(vec![identity("wire_test_server")]);

    let (genuine, address) = listener().await;
    let server = tls_peer(genuine, &pki);
    let pinned = channel(address, true);
    pinned
        .call(
            c"Svc",
            c"Svc.echo",
            request_message("echo", ""),
            RpcOptions::default(),
        )
        .await
        .expect("the pinned peer answers");
    server.await.expect("server");
    assert_eq!(pinned.peer_identities(), proven);

    let (impostor_chain, impostor_key) = pki.leaf(&identity("impostor"), "impostor");

    let (impostor, address) = listener().await;
    let _impostor = presenting(impostor, impostor_chain.clone(), impostor_key);
    let refused = channel(address, true);
    refused
        .call(
            c"Svc",
            c"Svc.echo",
            request_message("echo", ""),
            RpcOptions::default(),
        )
        .await
        .expect_err("the pin refuses the impostor");
    assert_eq!(
        refused.peer_identities(),
        None,
        "a peer the pin refused is not the one observed"
    );

    let (keyless, address) = listener().await;
    let _keyless = presenting(keyless, impostor_chain, pki.server_key.clone_key());
    let unproven = channel(address, false);
    unproven
        .call(
            c"Svc",
            c"Svc.echo",
            request_message("echo", ""),
            RpcOptions::default(),
        )
        .await
        .expect_err("a certificate without its key proves nothing");
    assert_eq!(
        unproven.peer_identities(),
        None,
        "nor is a peer that never proved it holds the certificate's key"
    );
}

#[fbinit::test]
async fn a_certificate_from_an_unknown_ca_is_refused() {
    let ours = pki();
    let stranger = pki();
    let (listener, address) = listener().await;
    let _server = tls_peer(listener, &stranger);

    let channel = tls_channel(address, &ours, Vec::new(), true).expect("channel");
    channel
        .call(
            c"Svc",
            c"Svc.echo",
            request_message("echo", ""),
            RpcOptions::default(),
        )
        .await
        .expect_err("a certificate the configured CA never signed");
}

#[cfg(not(windows))]
async fn refused_mid_request(
    ours: &Pki,
    forged: &nativeclient::CertificatePaths,
    transport: nativeclient::Transport,
    rocket_upgrade: bool,
) -> anyhow::Error {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let address = listener.local_addr().expect("local addr");
    let provider = std::sync::Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
        ours.roots.clone(),
        provider.clone(),
    )
    .build()
    .expect("client verifier");
    let config = std::sync::Arc::new(
        rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("aws-lc-rs supports rustls' default protocol versions")
            .with_client_cert_verifier(verifier)
            .with_single_cert(ours.server_certs.clone(), ours.server_key.clone_key())
            .expect("server cert"),
    );
    let server = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().expect("accept");
        let mut tls = rustls::ServerConnection::new(config).expect("a server connection");
        while tls.is_handshaking() {
            if tls.complete_io(&mut socket).is_err() {
                return;
            }
        }
        panic!("the server took a client certificate its CA never signed");
    });

    let error = NativeChannelBuilder::from_sock_addr(address)
        .transport(transport)
        .rocket_upgrade(rocket_upgrade)
        .channel_pool(false)
        .conn_timeout(Duration::from_secs(5))
        .recv_timeout(Duration::from_secs(5))
        .tls(Tls::builder().certificate_paths(forged.clone()))
        .executor(nativeclient::Executor::Handle(
            tokio::runtime::Handle::current(),
        ))
        .build_channel()
        .expect("channel")
        .call(
            c"Svc",
            c"Svc.echo",
            request_message("echo", &"x".repeat(1 << 20)),
            RpcOptions::default(),
        )
        .await
        .expect_err("the server refused the client certificate");
    server.join().expect("server");
    error
}

// Windows drops what arrived before a reset, the alert with it.
#[cfg(not(windows))]
#[fbinit::test]
async fn a_refused_client_certificate_fails_with_the_alert_even_mid_request() {
    let ours = pki();
    let directory = tempfile::TempDir::new().expect("temp dir");
    let key = rcgen::KeyPair::generate().expect("forged key");
    let mut params = rcgen::CertificateParams::new(vec!["localhost".to_owned()]).expect("params");
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, "wire_test_forger");
    let forged = nativeclient::CertificatePaths {
        cert_path: write(
            directory.path(),
            "forged.pem",
            &params.self_signed(&key).expect("forged cert").pem(),
        ),
        key_path: write(directory.path(), "forged.key", &key.serialize_pem()),
        ca_path: ours.ca_path.clone(),
    };
    for (transport, rocket_upgrade) in [
        (nativeclient::Transport::Rocket, false),
        (nativeclient::Transport::Header, false),
        (nativeclient::Transport::Header, true),
        (
            nativeclient::Transport::Http {
                host: "localhost".to_owned(),
                url: "/".to_owned(),
            },
            false,
        ),
    ] {
        let named = format!("{transport:?}, upgrade {rocket_upgrade}");
        let refused = refused_mid_request(&ours, &forged, transport, rocket_upgrade).await;
        assert!(
            matches!(
                refused.thrift_error(),
                Some(nativeclient::ThriftError::Transport(
                    nativeclient::TransportError::Closed(nativeclient::CloseCause::Socket {
                        op: nativeclient::SocketOp::Read,
                        error: nativeclient::SocketError::Tls(
                            nativeclient::TlsError::AlertReceived(
                                nativeclient::TlsAlert::UnknownCA
                            )
                        ),
                    })
                ))
            ),
            "{named}: the server said why before the request finished writing: {refused}"
        );
    }
}

#[fbinit::test]
async fn a_peer_that_never_answers_the_handshake_is_a_connect_timeout() {
    let pki = pki();
    let (_listener, address) = listener().await;

    let error = tls_channel(address, &pki, Vec::new(), true)
        .expect("channel")
        .call(
            c"Svc",
            c"Svc.echo",
            request_message("echo", ""),
            RpcOptions::default(),
        )
        .await
        .expect_err("nothing ever answers the ClientHello");
    assert!(
        matches!(
            error.thrift_error(),
            Some(nativeclient::ThriftError::Transport(
                nativeclient::TransportError::ConnectTimeout { .. }
            ))
        ),
        "got {error}"
    );
}

#[fbinit::test]
async fn every_call_waiting_on_a_refused_connect_is_told_it_was_refused() {
    let (listener, address) = listener().await;
    drop(listener);

    let channel = NativeChannelBuilder::from_sock_addr(address)
        .plaintext()
        .channel_pool(false)
        .conn_timeout(Duration::from_secs(30))
        .executor(nativeclient::Executor::Handle(
            tokio::runtime::Handle::current(),
        ))
        .build_channel()
        .expect("channel");
    let call = || {
        channel.call(
            c"Svc",
            c"Svc.echo",
            request_message("echo", ""),
            RpcOptions::default(),
        )
    };
    let (first, second) = futures::join!(call(), call());
    for error in [first, second].map(|result| result.expect_err("nothing listens")) {
        assert!(
            matches!(
                error.thrift_error(),
                Some(nativeclient::ThriftError::Transport(
                    nativeclient::TransportError::ConnectRefused { error, .. }
                ))
                    if error.kind() == std::io::ErrorKind::ConnectionRefused
            ),
            "got {error}"
        );
    }
}
