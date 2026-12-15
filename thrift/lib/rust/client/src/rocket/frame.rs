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

use crate::error::ProtocolError;
use crate::wire::FrameQueue;

pub(crate) const LENGTH_PREFIX_LEN: usize = 3;
pub(crate) const MAX_FRAME_LEN: usize = 0x00ff_ffff;
pub(crate) const MAX_FRAGMENT_LEN: usize = MAX_FRAME_LEN - 512;
pub(crate) const MAX_CLIENT_STREAM_ID: u32 = (1u32 << 31) - 1;

const KEEPALIVE_INTERVAL_MS: u32 = (1u32 << 31) - 1;
const MAX_LIFETIME_MS: u32 = (1u32 << 31) - 1;

pub(crate) const METADATA_MIME_COMPACT: &str = "application/x-rocket-metadata+compact";
pub(crate) const PAYLOAD_MIME: &str = "application/x-rocket-payload";

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct StreamId(pub(crate) u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FrameType {
    Setup,
    KeepAlive,
    RequestResponse,
    RequestFnf,
    RequestStream,
    RequestChannel,
    RequestN,
    Cancel,
    Payload,
    Error,
    MetadataPush,
    Ext,
}

impl FrameType {
    const fn code(self) -> u16 {
        match self {
            FrameType::Setup => 0x01,
            FrameType::KeepAlive => 0x03,
            FrameType::RequestResponse => 0x04,
            FrameType::RequestFnf => 0x05,
            FrameType::RequestStream => 0x06,
            FrameType::RequestChannel => 0x07,
            FrameType::RequestN => 0x08,
            FrameType::Cancel => 0x09,
            FrameType::Payload => 0x0A,
            FrameType::Error => 0x0B,
            FrameType::MetadataPush => 0x0C,
            FrameType::Ext => 0x3F,
        }
    }

    fn from_code(code: u16) -> Result<Self, ProtocolError> {
        Ok(match code {
            0x01 => FrameType::Setup,
            0x03 => FrameType::KeepAlive,
            0x04 => FrameType::RequestResponse,
            0x05 => FrameType::RequestFnf,
            0x06 => FrameType::RequestStream,
            0x07 => FrameType::RequestChannel,
            0x08 => FrameType::RequestN,
            0x09 => FrameType::Cancel,
            0x0A => FrameType::Payload,
            0x0B => FrameType::Error,
            0x0C => FrameType::MetadataPush,
            0x3F => FrameType::Ext,
            other => return Err(ProtocolError::UnknownFrameType(other)),
        })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Flags(u16);

impl Flags {
    const NEXT: u16 = 1 << 5;
    const COMPLETE: u16 = 1 << 6;
    const FOLLOWS: u16 = 1 << 7;
    const METADATA: u16 = 1 << 8;
    const BITS: u16 = 10;
    const MASK: u16 = (1 << Flags::BITS) - 1;
    /// C++'s `Flags(uint16_t)` throws away anything with a bit set in the low
    /// five.
    const INVALID_MASK: u16 = (1 << 5) - 1;

    pub(crate) const fn empty() -> Self {
        Flags(0)
    }

    fn from_wire(bits: u16) -> Result<Self, ProtocolError> {
        if bits & Flags::INVALID_MASK != 0 {
            return Err(ProtocolError::InvalidFlags(bits));
        }
        Ok(Flags(bits))
    }

    fn with(self, bit: u16, on: bool) -> Self {
        Flags(if on { self.0 | bit } else { self.0 & !bit })
    }

    pub(crate) fn next(self, on: bool) -> Self {
        self.with(Flags::NEXT, on)
    }
    pub(crate) fn complete(self, on: bool) -> Self {
        self.with(Flags::COMPLETE, on)
    }
    pub(crate) fn follows(self, on: bool) -> Self {
        self.with(Flags::FOLLOWS, on)
    }
    fn metadata(self, on: bool) -> Self {
        self.with(Flags::METADATA, on)
    }

    pub(crate) fn has_next(self) -> bool {
        self.0 & Flags::NEXT != 0
    }
    pub(crate) fn has_complete(self) -> bool {
        self.0 & Flags::COMPLETE != 0
    }
    pub(crate) fn has_follows(self) -> bool {
        self.0 & Flags::FOLLOWS != 0
    }
    pub(crate) fn has_metadata(self) -> bool {
        self.0 & Flags::METADATA != 0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ErrorCode(pub(crate) u32);

impl ErrorCode {
    pub(crate) const INVALID_SETUP: ErrorCode = ErrorCode(0x0000_0001);
    pub(crate) const UNSUPPORTED_SETUP: ErrorCode = ErrorCode(0x0000_0002);
    pub(crate) const REJECTED_SETUP: ErrorCode = ErrorCode(0x0000_0003);
    pub(crate) const CONNECTION_ERROR: ErrorCode = ErrorCode(0x0000_0101);
    pub(crate) const CONNECTION_CLOSE: ErrorCode = ErrorCode(0x0000_0102);
    pub(crate) const APPLICATION_ERROR: ErrorCode = ErrorCode(0x0000_0201);
    pub(crate) const REJECTED: ErrorCode = ErrorCode(0x0000_0202);
    pub(crate) const CANCELED: ErrorCode = ErrorCode(0x0000_0203);
    pub(crate) const INVALID: ErrorCode = ErrorCode(0x0000_0204);

    pub(crate) fn name(self) -> &'static str {
        match self {
            ErrorCode::INVALID_SETUP => "INVALID_SETUP",
            ErrorCode::UNSUPPORTED_SETUP => "UNSUPPORTED_SETUP",
            ErrorCode::REJECTED_SETUP => "REJECTED_SETUP",
            ErrorCode::CONNECTION_ERROR => "CONNECTION_ERROR",
            ErrorCode::CONNECTION_CLOSE => "CONNECTION_CLOSE",
            ErrorCode::APPLICATION_ERROR => "APPLICATION_ERROR",
            ErrorCode::REJECTED => "REJECTED",
            ErrorCode::CANCELED => "CANCELED",
            ErrorCode::INVALID => "INVALID",
            _ => "UNKNOWN",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Payload {
    pub(crate) metadata: Bytes,
    pub(crate) data: Bytes,
}

impl Payload {
    pub(crate) fn new(metadata: Bytes, data: Bytes) -> Self {
        Payload { metadata, data }
    }

    fn has_metadata(&self) -> bool {
        !self.metadata.is_empty()
    }

    fn wire_len(&self) -> usize {
        self.metadata.len()
            + self.data.len()
            + if self.has_metadata() {
                LENGTH_PREFIX_LEN
            } else {
                0
            }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FrameView {
    pub(crate) stream: StreamId,
    pub(crate) frame_type: FrameType,
    pub(crate) flags: Flags,
    pub(crate) error_code: Option<ErrorCode>,
    pub(crate) request_n: Option<u32>,
    pub(crate) metadata_start: usize,
    pub(crate) metadata_end: usize,
    pub(crate) data_start: usize,
}

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], ProtocolError> {
        let end = self.pos.checked_add(n).ok_or(ProtocolError::Truncated)?;
        if end > self.buf.len() {
            return Err(ProtocolError::Truncated);
        }
        let out = &self.buf[self.pos..end];
        self.pos = end;
        Ok(out)
    }

    fn u16(&mut self) -> Result<u16, ProtocolError> {
        let b = self.take(2)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }

    fn u24(&mut self) -> Result<usize, ProtocolError> {
        let b = self.take(LENGTH_PREFIX_LEN)?;
        Ok(((b[0] as usize) << 16) | ((b[1] as usize) << 8) | b[2] as usize)
    }

    fn u32(&mut self) -> Result<u32, ProtocolError> {
        let b = self.take(4)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }
}

fn put_u24(out: &mut BytesMut, value: usize) {
    out.put_u8(((value >> 16) & 0xff) as u8);
    out.put_u8(((value >> 8) & 0xff) as u8);
    out.put_u8((value & 0xff) as u8);
}

pub(crate) fn peek_frame_len(buf: &[u8]) -> Option<usize> {
    if buf.len() < LENGTH_PREFIX_LEN {
        return None;
    }
    Some(((buf[0] as usize) << 16) | ((buf[1] as usize) << 8) | buf[2] as usize)
}

pub(crate) fn parse(body: &[u8]) -> Result<FrameView, ProtocolError> {
    let mut reader = Reader { buf: body, pos: 0 };
    let stream = StreamId(reader.u32()?);
    let type_and_flags = reader.u16()?;
    let frame_type = FrameType::from_code(type_and_flags >> Flags::BITS)?;
    let flags = Flags::from_wire(type_and_flags & Flags::MASK)?;

    let mut error_code = None;
    let mut request_n = None;
    match frame_type {
        FrameType::Error => error_code = Some(ErrorCode(reader.u32()?)),
        FrameType::RequestN | FrameType::RequestStream | FrameType::RequestChannel => {
            request_n = Some(reader.u32()?);
        }
        FrameType::KeepAlive => {
            reader.take(8)?;
        }
        FrameType::Ext => {
            reader.u32()?;
        }
        _ => {}
    }

    // A peer that wrongly sends SETUP to a client would make the parser read a
    // metadata length out of the version and MIME fields.
    let carries_payload = !matches!(
        frame_type,
        FrameType::RequestN | FrameType::Cancel | FrameType::MetadataPush | FrameType::Setup
    );
    let (metadata_start, metadata_end) = if frame_type == FrameType::MetadataPush {
        (reader.pos, body.len())
    } else if carries_payload && flags.has_metadata() {
        let len = reader.u24()?;
        let start = reader.pos;
        reader.take(len)?;
        (start, start + len)
    } else {
        (reader.pos, reader.pos)
    };

    Ok(FrameView {
        stream,
        frame_type,
        flags,
        error_code,
        request_n,
        metadata_start,
        metadata_end,
        data_start: if frame_type == FrameType::MetadataPush {
            body.len()
        } else {
            reader.pos
        },
    })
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

fn header(capacity: usize) -> BytesMut {
    BytesMut::with_capacity(capacity)
}

fn put_frame_header(
    out: &mut BytesMut,
    frame_len: usize,
    stream: StreamId,
    ty: FrameType,
    f: Flags,
) {
    put_u24(out, frame_len);
    out.put_u32(stream.0);
    out.put_u16((ty.code() << Flags::BITS) | f.0);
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
    const HEADER_LEN: usize = 6;
    let credit_len = if initial_request_n.is_some() { 4 } else { 0 };
    let frame_len = HEADER_LEN + credit_len + payload.wire_len();
    let flags = flags.metadata(payload.has_metadata());

    let mut buf = header(LENGTH_PREFIX_LEN + HEADER_LEN + credit_len + LENGTH_PREFIX_LEN);
    put_frame_header(&mut buf, frame_len, stream, ty, flags);
    if let Some(n) = initial_request_n {
        buf.put_u32(n);
    }
    if payload.has_metadata() {
        put_u24(&mut buf, payload.metadata.len());
    }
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
    let header_len = 20 + metadata_mime.len() + PAYLOAD_MIME.len();
    let payload = Payload::new(metadata, Bytes::new());
    let frame_len = header_len + payload.wire_len();

    let mut buf = header(LENGTH_PREFIX_LEN + header_len + LENGTH_PREFIX_LEN);
    put_frame_header(
        &mut buf,
        frame_len,
        StreamId(0),
        FrameType::Setup,
        Flags::empty().metadata(payload.has_metadata()),
    );
    buf.put_u16(1);
    buf.put_u16(0);
    buf.put_u32(KEEPALIVE_INTERVAL_MS);
    buf.put_u32(MAX_LIFETIME_MS);
    buf.put_u8(metadata_mime.len() as u8);
    buf.put_slice(metadata_mime.as_bytes());
    buf.put_u8(PAYLOAD_MIME.len() as u8);
    buf.put_slice(PAYLOAD_MIME.as_bytes());
    if payload.has_metadata() {
        put_u24(&mut buf, payload.metadata.len());
    }
    out.push(buf.freeze());
    out.push(payload.metadata);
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

pub(crate) fn encode_request_response_with_fds(
    out: &mut FrameQueue,
    stream: StreamId,
    payload: Payload,
    fds: std::sync::Arc<Vec<crate::fds::Fd>>,
) {
    let mut framed = FrameQueue::default();
    encode_request_response(&mut framed, stream, payload);
    let mut whole = BytesMut::with_capacity(framed.len());
    for chunk in framed.front_chunks() {
        whole.put_slice(chunk);
    }
    out.push_with_fds(whole.freeze(), fds);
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
    const HEADER_LEN: usize = 6 + 4;
    let frame_len = HEADER_LEN + data.len();
    let mut buf = header(LENGTH_PREFIX_LEN + HEADER_LEN);
    put_frame_header(
        &mut buf,
        frame_len,
        stream,
        FrameType::Error,
        Flags::empty(),
    );
    buf.put_u32(code.0);
    out.push(buf.freeze());
    out.push(data);
}

pub(crate) fn encode_request_n(out: &mut FrameQueue, stream: StreamId, n: u32) {
    let mut buf = header(LENGTH_PREFIX_LEN + 10);
    put_frame_header(&mut buf, 10, stream, FrameType::RequestN, Flags::empty());
    buf.put_u32(n);
    out.push(buf.freeze());
}

pub(crate) fn encode_cancel(out: &mut FrameQueue, stream: StreamId) {
    let mut buf = header(LENGTH_PREFIX_LEN + 6);
    put_frame_header(&mut buf, 6, stream, FrameType::Cancel, Flags::empty());
    out.push(buf.freeze());
}

/// `METADATA_PUSH` carries metadata with no length prefix in front. Only bounded
/// by the frame length (`Frames.cpp:563-586`, header size 6), so it does not
/// use `Payload`.
pub(crate) fn encode_metadata_push(out: &mut FrameQueue, metadata: Bytes) {
    let frame_len = 6 + metadata.len();
    let mut buf = header(LENGTH_PREFIX_LEN + 6);
    put_frame_header(
        &mut buf,
        frame_len,
        StreamId(0),
        FrameType::MetadataPush,
        Flags::empty().metadata(true),
    );
    out.push(buf.freeze());
    out.push(metadata);
}

pub(crate) fn encode_keepalive(out: &mut FrameQueue, respond: bool) {
    let mut buf = header(LENGTH_PREFIX_LEN + 14);
    put_frame_header(
        &mut buf,
        14,
        StreamId(0),
        FrameType::KeepAlive,
        Flags::empty().follows(respond),
    );
    buf.put_u64(0);
    out.push(buf.freeze());
}

#[cfg(test)]
mod tests {
    use bytes::Buf;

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
            let len = peek_frame_len(&buf).expect("length prefix");
            buf.advance(LENGTH_PREFIX_LEN);
            assert!(
                buf.len() >= len,
                "frame claims {len} but {} left",
                buf.len()
            );
            frames.push(buf.split_to(len));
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
    fn error_frame_decodes() {
        let mut buf = BytesMut::new();
        buf.put_u32(11);
        buf.put_u16(0x0Bu16 << 10);
        buf.put_u32(ErrorCode::REJECTED.0);
        buf.put_slice(b"nope");
        match decode(&buf.freeze()).expect("decode") {
            Frame::Error { stream, code, data } => {
                assert_eq!(stream, StreamId(11));
                assert_eq!(code, ErrorCode::REJECTED);
                assert_eq!(data, Bytes::from_static(b"nope"));
            }
            other => panic!("expected error, got {other:?}"),
        }
    }

    #[test]
    fn low_flag_bits_are_rejected() {
        let mut buf = BytesMut::new();
        buf.put_u32(1);
        buf.put_u16((0x0Au16 << 10) | 0x01);
        assert!(matches!(
            decode(&buf.freeze()),
            Err(ProtocolError::InvalidFlags(1))
        ));
    }

    #[test]
    fn unknown_frame_type_is_rejected() {
        let mut buf = BytesMut::new();
        buf.put_u32(1);
        buf.put_u16(0x02u16 << 10);
        assert!(matches!(
            decode(&buf.freeze()),
            Err(ProtocolError::UnknownFrameType(2))
        ));
    }

    #[test]
    fn truncated_frame_is_rejected() {
        let mut buf = BytesMut::new();
        buf.put_u32(1);
        buf.put_u16(0x0Au16 << 10 | Flags::METADATA);
        buf.put_u8(0);
        assert!(matches!(
            decode(&buf.freeze()),
            Err(ProtocolError::Truncated)
        ));
    }

    #[test]
    fn metadata_flag_with_zero_length_reads_as_absent() {
        let mut buf = BytesMut::new();
        buf.put_u32(1);
        buf.put_u16(0x0Au16 << 10 | Flags::METADATA | Flags::NEXT);
        put_u24(&mut buf, 0);
        buf.put_slice(b"body");
        match decode(&buf.freeze()).expect("decode") {
            Frame::Payload { payload, .. } => {
                assert!(payload.metadata.is_empty());
                assert_eq!(payload.data, Bytes::from_static(b"body"));
            }
            other => panic!("expected payload, got {other:?}"),
        }
    }

    #[test]
    fn setup_frame_layout() {
        let mut queue = FrameQueue::default();
        encode_setup(&mut queue, Bytes::from_static(b"MD"), METADATA_MIME_COMPACT);
        let frames = split_frames(drain(&mut queue).freeze());
        assert_eq!(frames.len(), 1);

        let mut body = frames[0].clone();
        assert_eq!(body.get_u32(), 0);
        let type_and_flags = body.get_u16();
        assert_eq!(type_and_flags >> 10, 0x01);
        assert_eq!(type_and_flags & Flags::MASK, Flags::METADATA);
        assert_eq!(body.get_u16(), 1);
        assert_eq!(body.get_u16(), 0);
        assert_eq!(body.get_u32(), KEEPALIVE_INTERVAL_MS);
        assert_eq!(body.get_u32(), MAX_LIFETIME_MS);
        let mime_len = body.get_u8() as usize;
        assert_eq!(
            &body.split_to(mime_len)[..],
            METADATA_MIME_COMPACT.as_bytes()
        );
        let mime_len = body.get_u8() as usize;
        assert_eq!(&body.split_to(mime_len)[..], PAYLOAD_MIME.as_bytes());
        assert_eq!(peek_frame_len(&body).expect("md len"), 2);
        body.advance(LENGTH_PREFIX_LEN);
        assert_eq!(&body[..], b"MD");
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

    #[test]
    fn payload_parser_rejects_metadata_past_the_frame_before_accounting() {
        let mut body = BytesMut::new();
        body.put_u32(1);
        body.put_u16((0x0Au16 << 10) | Flags::METADATA | Flags::FOLLOWS);
        put_u24(&mut body, 4);
        body.extend_from_slice(b"meta");
        let view = parse(&body).expect("metadata-only payload");
        assert_eq!(view.metadata_end - view.metadata_start, 4);
        assert_eq!(view.data_start, body.len());
        for end in 0..body.len() {
            assert!(
                parse(&body[..end]).is_err(),
                "truncated metadata accepted at {end}"
            );
        }
        for claimed in [5usize, 0xff_ffff] {
            body[6] = (claimed >> 16) as u8;
            body[7] = (claimed >> 8) as u8;
            body[8] = claimed as u8;
            assert!(matches!(parse(&body), Err(ProtocolError::Truncated)));
        }
    }
}
