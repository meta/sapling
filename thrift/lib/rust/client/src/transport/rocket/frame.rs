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

use bytes::BufMut;
use bytes::Bytes;
use bytes::BytesMut;
pub(crate) use nativeclient_wire::rocket::ErrorCode;
pub(crate) use nativeclient_wire::rocket::Flags;
pub(crate) use nativeclient_wire::rocket::FrameType;
pub(crate) use nativeclient_wire::rocket::FrameView;
pub(crate) use nativeclient_wire::rocket::LENGTH_PREFIX_LEN;
pub(crate) use nativeclient_wire::rocket::MAX_CLIENT_STREAM_ID;
pub(crate) use nativeclient_wire::rocket::MAX_FRAGMENT_LEN;
pub(crate) use nativeclient_wire::rocket::METADATA_MIME_COMPACT;
use nativeclient_wire::rocket::PayloadHead;
pub(crate) use nativeclient_wire::rocket::StreamId;

use crate::error::ProtocolError;
use crate::protocol::FrameQueue;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Payload {
    pub(crate) metadata: Bytes,
    pub(crate) data: Bytes,
}

impl Payload {
    pub(crate) fn new(metadata: Bytes, data: Bytes) -> Self {
        Payload { metadata, data }
    }
}

pub(crate) fn parse(body: &[u8]) -> Result<FrameView, ProtocolError> {
    Ok(nativeclient_wire::rocket::parse_strict(body)?)
}

#[cfg(test)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Frame {
    Payload {
        stream: StreamId,
        frame_type: FrameType,
        flags: Flags,
        payload: Payload,
    },
    Error {
        stream: StreamId,
        code: ErrorCode,
        data: Bytes,
    },
    RequestN {
        stream: StreamId,
        n: u32,
    },
    Cancel {
        stream: StreamId,
    },
    KeepAlive {
        respond: bool,
        data: Bytes,
    },
    MetadataPush {
        metadata: Bytes,
    },
    Ignored {
        stream: StreamId,
        frame_type: FrameType,
    },
}

#[cfg(test)]
pub(crate) fn decode(body: &Bytes) -> Result<Frame, ProtocolError> {
    let view = parse(body)?;
    let metadata = body.slice(view.metadata_start..view.metadata_end);
    let data = body.slice(view.data_start..);
    Ok(match view.frame_type {
        FrameType::Payload
        | FrameType::RequestResponse
        | FrameType::RequestFnf
        | FrameType::RequestStream
        | FrameType::RequestChannel => Frame::Payload {
            stream: view.stream,
            frame_type: view.frame_type,
            flags: view.flags,
            payload: Payload { metadata, data },
        },
        FrameType::Error => Frame::Error {
            stream: view.stream,
            code: view.error_code.unwrap_or(ErrorCode(0)),
            data,
        },
        FrameType::RequestN => Frame::RequestN {
            stream: view.stream,
            n: view.request_n.unwrap_or(0),
        },
        FrameType::Cancel => Frame::Cancel {
            stream: view.stream,
        },
        FrameType::KeepAlive => Frame::KeepAlive {
            respond: view.flags.has_follows(),
            data,
        },
        FrameType::MetadataPush => Frame::MetadataPush { metadata },
        frame_type => Frame::Ignored {
            stream: view.stream,
            frame_type,
        },
    })
}

fn push_payload_frame(
    out: &mut FrameQueue,
    stream: StreamId,
    ty: FrameType,
    flags: Flags,
    // REQUEST_STREAM credit
    initial_request_n: Option<u32>,
    payload: Payload,
) {
    let mut buf = BytesMut::with_capacity(LENGTH_PREFIX_LEN + 6 + 4 + LENGTH_PREFIX_LEN);
    nativeclient_wire::rocket::put_payload_head(
        &mut buf,
        &PayloadHead {
            stream,
            frame_type: ty,
            flags,
            initial_request_n,
            metadata_len: payload.metadata.len(),
            data_len: payload.data.len(),
        },
    );
    out.push(buf.freeze());
    out.push(payload.metadata);
    out.push(payload.data);
}

/// Split payload like C++. Chunks of at most `MAX_FRAGMENT_LEN` bytes
/// taken from metadata-then-data as one contiguous run with the metadata
/// sections from the leading fragment filled first
fn fragment(payload: Payload) -> Vec<Payload> {
    let mut metadata = payload.metadata;
    let mut data = payload.data;
    let mut out = Vec::new();
    loop {
        let metadata_len = std::cmp::min(metadata.len(), MAX_FRAGMENT_LEN);
        let metadata_chunk = metadata.split_to(metadata_len);
        let data_len = std::cmp::min(data.len(), MAX_FRAGMENT_LEN - metadata_len);
        let data_chunk = data.split_to(data_len);
        out.push(Payload::new(metadata_chunk, data_chunk));
        if metadata.is_empty() && data.is_empty() {
            return out;
        }
    }
}

fn push_maybe_fragmented(
    out: &mut FrameQueue,
    stream: StreamId,
    ty: FrameType,
    flags: Flags,
    initial_request_n: Option<u32>,
    payload: Payload,
    continuation_flags: Flags,
) {
    if payload.metadata.len() + payload.data.len() <= MAX_FRAGMENT_LEN {
        push_payload_frame(out, stream, ty, flags, initial_request_n, payload);
        return;
    }
    let complete = continuation_flags.has_complete();
    let fragments = fragment(payload);
    let last = fragments.len() - 1;
    for (index, fragment) in fragments.into_iter().enumerate() {
        let follows = index != last;
        if index == 0 {
            push_payload_frame(
                out,
                stream,
                ty,
                flags.follows(follows),
                initial_request_n,
                fragment,
            );
        } else {
            push_payload_frame(
                out,
                stream,
                FrameType::Payload,
                continuation_flags
                    .follows(follows)
                    .complete(!follows && complete),
                None,
                fragment,
            );
        }
    }
}

pub(crate) fn encode_setup(out: &mut FrameQueue, metadata: Bytes, metadata_mime: &str) {
    let mut buf = BytesMut::with_capacity(
        LENGTH_PREFIX_LEN
            + 20
            + metadata_mime.len()
            + nativeclient_wire::rocket::PAYLOAD_MIME.len()
            + LENGTH_PREFIX_LEN,
    );
    nativeclient_wire::rocket::put_setup_head(&mut buf, metadata.len(), metadata_mime);
    out.push(buf.freeze());
    out.push(metadata);
}

pub(crate) fn encode_request_response(out: &mut FrameQueue, stream: StreamId, payload: Payload) {
    push_maybe_fragmented(
        out,
        stream,
        FrameType::RequestResponse,
        Flags::empty(),
        None,
        payload,
        Flags::empty().next(true),
    );
}

pub(crate) fn encode_request_stream(
    out: &mut FrameQueue,
    stream: StreamId,
    initial_request_n: u32,
    payload: Payload,
) {
    push_maybe_fragmented(
        out,
        stream,
        FrameType::RequestStream,
        Flags::empty(),
        Some(initial_request_n),
        payload,
        Flags::empty().next(true),
    );
}

pub(crate) fn contiguous(encode: impl FnOnce(&mut FrameQueue)) -> Bytes {
    let mut framed = FrameQueue::default();
    encode(&mut framed);
    let mut whole = BytesMut::with_capacity(framed.len());
    for chunk in framed.front_chunks() {
        whole.put_slice(chunk);
    }
    whole.freeze()
}

/// A sink and a bidirectional stream open the same way: only
/// `RequestRpcMetadata.kind` tells the peer which it is
/// (`ThriftRocketServerHandler.cpp:664-676`).
///
/// `initial_request_n` counts what the *server* may send. A sink's is 2 and
/// nothing else: the peer answers exactly twice, once with the initial response
/// and once with the final one, and a server refuses anything smaller outright
/// (`RocketServerFrameContext.cpp:106-112`). The credit that lets this side send
/// runs the other way and arrives in `REQUEST_N` frames.
pub(crate) fn encode_request_channel(
    out: &mut FrameQueue,
    stream: StreamId,
    initial_request_n: u32,
    payload: Payload,
) {
    push_maybe_fragmented(
        out,
        stream,
        FrameType::RequestChannel,
        Flags::empty(),
        Some(initial_request_n),
        payload,
        Flags::empty().next(true),
    );
}

/// One item on the sink half of a channel. `complete` turns it into the
/// declared-exception ending, which is a payload rather than an ERROR frame
/// (`RocketClient.cpp:1455-1463`, `sendSinkError`).
pub(crate) fn encode_sink_payload(
    out: &mut FrameQueue,
    stream: StreamId,
    complete: bool,
    payload: Payload,
) {
    push_maybe_fragmented(
        out,
        stream,
        FrameType::Payload,
        Flags::empty().next(true).complete(complete),
        None,
        payload,
        Flags::empty().next(true).complete(complete),
    );
}

/// The empty payload that says the sink half is finished. Not a CANCEL: a
/// CANCEL on a sink stream is a fatal `INVALID` at the server
/// (`server/RocketSinkClientCallback.cpp:419-437`).
pub(crate) fn encode_sink_complete(out: &mut FrameQueue, stream: StreamId) {
    push_payload_frame(
        out,
        stream,
        FrameType::Payload,
        Flags::empty().complete(true),
        None,
        Payload::default(),
    );
}

/// How this side aborts a sink.
///
/// The data section is the *encoded* exception, not its text. The peer wraps
/// whatever is here in an `EncodedError` and hands it straight to the
/// generated decoder (`ServerSinkBridge.cpp:76-79`), so a message in plain
/// text arrives as undecodable bytes and the handler never learns what went
/// wrong. C++'s own `RocketException(code, ew.what())`
/// (`client/RocketSinkServerCallback.cpp:52-56`) is the arm for an exception
/// that was never encoded in the first place; everything the Rust generated
/// code raises arrives here already serialized.
pub(crate) fn encode_error(out: &mut FrameQueue, stream: StreamId, code: ErrorCode, data: Bytes) {
    let mut buf = BytesMut::with_capacity(LENGTH_PREFIX_LEN + 6 + 4);
    nativeclient_wire::rocket::put_error_head(&mut buf, stream, code, data.len());
    out.push(buf.freeze());
    out.push(data);
}

pub(crate) fn encode_request_n(out: &mut FrameQueue, stream: StreamId, n: u32) {
    let mut buf = BytesMut::with_capacity(LENGTH_PREFIX_LEN + 10);
    nativeclient_wire::rocket::put_request_n(&mut buf, stream, n);
    out.push(buf.freeze());
}

pub(crate) fn encode_cancel(out: &mut FrameQueue, stream: StreamId) {
    let mut buf = BytesMut::with_capacity(LENGTH_PREFIX_LEN + 6);
    nativeclient_wire::rocket::put_cancel(&mut buf, stream);
    out.push(buf.freeze());
}

/// `METADATA_PUSH` carries metadata with no length prefix in front. Only bounded
/// by the frame length (`Frames.cpp:563-586`, header size 6), so it does not
/// use `Payload`.
pub(crate) fn encode_metadata_push(out: &mut FrameQueue, metadata: Bytes) {
    let mut buf = BytesMut::with_capacity(LENGTH_PREFIX_LEN + 6);
    nativeclient_wire::rocket::put_metadata_push_head(&mut buf, metadata.len());
    out.push(buf.freeze());
    out.push(metadata);
}

pub(crate) fn encode_keepalive(out: &mut FrameQueue, respond: bool) {
    let mut buf = BytesMut::with_capacity(LENGTH_PREFIX_LEN + 14);
    nativeclient_wire::rocket::put_keepalive(&mut buf, respond);
    out.push(buf.freeze());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drain(queue: &mut FrameQueue) -> BytesMut {
        let mut out = BytesMut::new();
        for chunk in queue.front_chunks() {
            out.put_slice(chunk);
        }
        let len = queue.len();
        queue.advance(len);
        out
    }

    fn split_frames(mut buf: Bytes) -> Vec<Bytes> {
        let mut frames = Vec::new();
        while !buf.is_empty() {
            let nativeclient_wire::Peek::Need { prefix, total } =
                nativeclient_wire::rocket::peek(&buf)
            else {
                panic!("length prefix");
            };
            let total = usize::try_from(total).expect("a small frame");
            assert!(
                buf.len() >= total,
                "frame claims {total} but {} left",
                buf.len()
            );
            frames.push(buf.split_to(total).split_off(prefix));
        }
        frames
    }

    #[test]
    fn request_response_round_trip() {
        let mut queue = FrameQueue::default();
        encode_request_response(
            &mut queue,
            StreamId(7),
            Payload::new(Bytes::from_static(b"meta"), Bytes::from_static(b"payload")),
        );
        let bytes = drain(&mut queue).freeze();
        let frames = split_frames(bytes);
        assert_eq!(frames.len(), 1);

        let frame = decode(&frames[0]).expect("decode");
        match frame {
            Frame::Payload {
                stream,
                frame_type,
                flags,
                payload,
            } => {
                assert_eq!(stream, StreamId(7));
                assert_eq!(frame_type, FrameType::RequestResponse);
                assert!(flags.has_metadata());
                assert!(!flags.has_follows());
                assert_eq!(payload.metadata, Bytes::from_static(b"meta"));
                assert_eq!(payload.data, Bytes::from_static(b"payload"));
            }
            other => panic!("expected payload frame, got {other:?}"),
        }
    }

    #[test]
    fn request_response_wire_bytes() {
        let mut queue = FrameQueue::default();
        encode_request_response(
            &mut queue,
            StreamId(1),
            Payload::new(Bytes::from_static(b"md"), Bytes::from_static(b"dat")),
        );
        let bytes = drain(&mut queue).freeze();
        assert_eq!(
            bytes.as_ref(),
            &[
                0x00, 0x00, 0x0e, // frame length 14 = 6 header + 3 md len + 2 md + 3 data
                0x00, 0x00, 0x00, 0x01, // stream 1
                0x11, 0x00, // type 4 << 10 | METADATA(1<<8)
                0x00, 0x00, 0x02, // metadata length 2
                b'm', b'd', b'd', b'a', b't',
            ][..]
        );
    }

    #[test]
    fn no_metadata_omits_length_and_flag() {
        let mut queue = FrameQueue::default();
        encode_request_response(
            &mut queue,
            StreamId(3),
            Payload::new(Bytes::new(), Bytes::from_static(b"x")),
        );
        let bytes = drain(&mut queue).freeze();
        assert_eq!(
            bytes.as_ref(),
            &[0x00, 0x00, 0x07, 0x00, 0x00, 0x00, 0x03, 0x10, 0x00, b'x'][..]
        );
    }

    #[test]
    fn oversized_payload_fragments() {
        let data = Bytes::from(vec![0u8; MAX_FRAGMENT_LEN + 100]);
        let mut queue = FrameQueue::default();
        encode_request_response(
            &mut queue,
            StreamId(9),
            Payload::new(Bytes::from_static(b"m"), data),
        );
        let frames = split_frames(drain(&mut queue).freeze());
        assert_eq!(frames.len(), 2);

        let first = decode(&frames[0]).expect("first");
        match first {
            Frame::Payload {
                frame_type,
                flags,
                payload,
                ..
            } => {
                assert_eq!(frame_type, FrameType::RequestResponse);
                assert!(flags.has_follows());
                assert!(flags.has_metadata());
                assert_eq!(payload.metadata.len(), 1);
                assert_eq!(
                    payload.metadata.len() + payload.data.len(),
                    MAX_FRAGMENT_LEN
                );
            }
            other => panic!("expected payload, got {other:?}"),
        }

        let second = decode(&frames[1]).expect("second");
        match second {
            Frame::Payload {
                frame_type,
                flags,
                payload,
                ..
            } => {
                assert_eq!(frame_type, FrameType::Payload);
                assert!(!flags.has_follows());
                assert!(flags.has_next());
                assert!(!flags.has_complete());
                assert!(payload.metadata.is_empty());
                assert_eq!(payload.data.len(), 101);
            }
            other => panic!("expected payload, got {other:?}"),
        }
    }

    #[test]
    fn fragmentation_splits_metadata_before_data() {
        let metadata = Bytes::from(vec![1u8; MAX_FRAGMENT_LEN + 10]);
        let fragments = fragment(Payload::new(metadata, Bytes::from_static(b"tail")));
        assert_eq!(fragments.len(), 2);
        assert_eq!(fragments[0].metadata.len(), MAX_FRAGMENT_LEN);
        assert!(fragments[0].data.is_empty());
        assert_eq!(fragments[1].metadata.len(), 10);
        assert_eq!(fragments[1].data, Bytes::from_static(b"tail"));
    }

    #[test]
    fn keepalive_round_trip() {
        let mut queue = FrameQueue::default();
        encode_keepalive(&mut queue, true);
        let frames = split_frames(drain(&mut queue).freeze());
        assert_eq!(
            decode(&frames[0]).expect("keepalive"),
            Frame::KeepAlive {
                respond: true,
                data: Bytes::new()
            }
        );
    }
}
