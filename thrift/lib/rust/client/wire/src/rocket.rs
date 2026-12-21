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

//! Rocket frames, mirroring C++'s `rocket/framing`.

use std::fmt;

use bytes::BufMut;
use thiserror::Error;

use crate::Peek;

pub const LENGTH_PREFIX_LEN: usize = 3;
pub const MAX_FRAME_LEN: usize = 0x00ff_ffff;
pub const MAX_FRAGMENT_LEN: usize = MAX_FRAME_LEN - 512;
pub const MAX_CLIENT_STREAM_ID: u32 = (1u32 << 31) - 1;
/// The stream id and the type and flags every frame starts with.
pub const FRAME_HEADER_LEN: usize = 6;

const KEEPALIVE_INTERVAL_MS: u32 = (1u32 << 31) - 1;
const MAX_LIFETIME_MS: u32 = (1u32 << 31) - 1;

pub const METADATA_MIME_COMPACT: &str = "application/x-rocket-metadata+compact";
pub const PAYLOAD_MIME: &str = "application/x-rocket-payload";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub enum FrameError {
    #[error("frame truncated")]
    Truncated,
    #[error("unknown rocket frame type {0:#x}")]
    UnknownFrameType(u16),
    #[error("invalid rocket frame flags {0:#x}")]
    InvalidFlags(u16),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StreamId(pub u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameType {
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
    /// A code no C++ peer sends, kept by the lenient [`parse`].
    Unknown(u16),
}

impl FrameType {
    #[must_use]
    pub const fn code(self) -> u16 {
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
            FrameType::Unknown(code) => code,
        }
    }

    /// # Errors
    ///
    /// [`FrameError::UnknownFrameType`] for a code C++ does not know.
    pub fn from_code(code: u16) -> Result<Self, FrameError> {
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
            other => return Err(FrameError::UnknownFrameType(other)),
        })
    }

    fn of(code: u16) -> Self {
        FrameType::from_code(code).unwrap_or(FrameType::Unknown(code))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Flags(u16);

impl Flags {
    pub const NEXT: u16 = 1 << 5;
    pub const COMPLETE: u16 = 1 << 6;
    pub const FOLLOWS: u16 = 1 << 7;
    pub const METADATA: u16 = 1 << 8;
    pub const BITS: u16 = 10;
    pub const MASK: u16 = (1 << Flags::BITS) - 1;
    /// C++'s `Flags(uint16_t)` throws away anything with a bit set in the low
    /// five.
    pub const INVALID_MASK: u16 = (1 << 5) - 1;

    #[must_use]
    pub const fn empty() -> Self {
        Flags(0)
    }

    /// # Errors
    ///
    /// [`FrameError::InvalidFlags`] for a bit set in the low five.
    pub fn from_wire(bits: u16) -> Result<Self, FrameError> {
        if bits & Flags::INVALID_MASK != 0 {
            return Err(FrameError::InvalidFlags(bits));
        }
        Ok(Flags(bits))
    }

    #[must_use]
    pub fn bits(self) -> u16 {
        self.0
    }

    fn with(self, bit: u16, on: bool) -> Self {
        Flags(if on { self.0 | bit } else { self.0 & !bit })
    }

    #[must_use]
    pub fn next(self, on: bool) -> Self {
        self.with(Flags::NEXT, on)
    }
    #[must_use]
    pub fn complete(self, on: bool) -> Self {
        self.with(Flags::COMPLETE, on)
    }
    #[must_use]
    pub fn follows(self, on: bool) -> Self {
        self.with(Flags::FOLLOWS, on)
    }
    #[must_use]
    pub fn metadata(self, on: bool) -> Self {
        self.with(Flags::METADATA, on)
    }

    #[must_use]
    pub fn has_next(self) -> bool {
        self.0 & Flags::NEXT != 0
    }
    #[must_use]
    pub fn has_complete(self) -> bool {
        self.0 & Flags::COMPLETE != 0
    }
    #[must_use]
    pub fn has_follows(self) -> bool {
        self.0 & Flags::FOLLOWS != 0
    }
    #[must_use]
    pub fn has_metadata(self) -> bool {
        self.0 & Flags::METADATA != 0
    }
}

/// The code a rocket ERROR frame carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ErrorCode(pub u32);

impl ErrorCode {
    pub const INVALID_SETUP: ErrorCode = ErrorCode(0x0000_0001);
    pub const UNSUPPORTED_SETUP: ErrorCode = ErrorCode(0x0000_0002);
    pub const REJECTED_SETUP: ErrorCode = ErrorCode(0x0000_0003);
    pub const CONNECTION_ERROR: ErrorCode = ErrorCode(0x0000_0101);
    pub const CONNECTION_CLOSE: ErrorCode = ErrorCode(0x0000_0102);
    pub const APPLICATION_ERROR: ErrorCode = ErrorCode(0x0000_0201);
    pub const REJECTED: ErrorCode = ErrorCode(0x0000_0202);
    pub const CANCELED: ErrorCode = ErrorCode(0x0000_0203);
    pub const INVALID: ErrorCode = ErrorCode(0x0000_0204);

    #[must_use]
    pub fn name(self) -> &'static str {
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

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Where a frame's parts lie in its body, the bytes after the length prefix.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameView {
    pub stream: StreamId,
    pub frame_type: FrameType,
    pub flags: Flags,
    pub error_code: Option<ErrorCode>,
    pub request_n: Option<u32>,
    pub metadata_start: usize,
    pub metadata_end: usize,
    pub data_start: usize,
}

/// A SETUP frame's fields, which [`parse`] steps over to find its payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Setup<'a> {
    pub major_version: u16,
    pub minor_version: u16,
    pub keepalive_ms: u32,
    pub lifetime_ms: u32,
    pub resume_token: Option<&'a [u8]>,
    pub metadata_mime: &'a [u8],
    pub data_mime: &'a [u8],
}

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], FrameError> {
        let end = self.pos.checked_add(n).ok_or(FrameError::Truncated)?;
        if end > self.buf.len() {
            return Err(FrameError::Truncated);
        }
        let out = &self.buf[self.pos..end];
        self.pos = end;
        Ok(out)
    }

    fn u8(&mut self) -> Result<u8, FrameError> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, FrameError> {
        let b = self.take(2)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }

    fn u24(&mut self) -> Result<usize, FrameError> {
        let b = self.take(LENGTH_PREFIX_LEN)?;
        Ok(((b[0] as usize) << 16) | ((b[1] as usize) << 8) | b[2] as usize)
    }

    fn u32(&mut self) -> Result<u32, FrameError> {
        let b = self.take(4)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn setup(&mut self, flags: Flags) -> Result<Setup<'a>, FrameError> {
        let major_version = self.u16()?;
        let minor_version = self.u16()?;
        let keepalive_ms = self.u32()?;
        let lifetime_ms = self.u32()?;
        let resume_token = if flags.has_follows() {
            let len = self.u16()?;
            Some(self.take(usize::from(len))?)
        } else {
            None
        };
        let len = self.u8()?;
        let metadata_mime = self.take(usize::from(len))?;
        let len = self.u8()?;
        let data_mime = self.take(usize::from(len))?;
        Ok(Setup {
            major_version,
            minor_version,
            keepalive_ms,
            lifetime_ms,
            resume_token,
            metadata_mime,
            data_mime,
        })
    }
}

fn put_u24(out: &mut impl BufMut, value: usize) {
    out.put_u8(((value >> 16) & 0xff) as u8);
    out.put_u8(((value >> 8) & 0xff) as u8);
    out.put_u8((value & 0xff) as u8);
}

/// Every three bytes are a length, so a rocket stream never answers
/// [`Peek::NotThis`].
#[must_use]
pub fn peek(buf: &[u8]) -> Peek {
    if buf.len() < LENGTH_PREFIX_LEN {
        return Peek::More;
    }
    let len = (u64::from(buf[0]) << 16) | (u64::from(buf[1]) << 8) | u64::from(buf[2]);
    Peek::Need {
        prefix: LENGTH_PREFIX_LEN,
        total: LENGTH_PREFIX_LEN as u64 + len,
    }
}

/// Reads a frame of either direction, keeping what a client would refuse: an
/// unknown type, low flag bits, a SETUP's payload, and metadata cut short by the
/// end of the body, which ends the metadata there.
///
/// # Errors
///
/// [`FrameError::Truncated`] when the body ends inside a fixed field.
pub fn parse(body: &[u8]) -> Result<FrameView, FrameError> {
    let mut reader = Reader { buf: body, pos: 0 };
    let stream = StreamId(reader.u32()?);
    let type_and_flags = reader.u16()?;
    let frame_type = FrameType::of(type_and_flags >> Flags::BITS);
    let flags = Flags(type_and_flags & Flags::MASK);
    let (error_code, request_n) = fixed_fields(&mut reader, frame_type, flags)?;
    let (metadata_start, metadata_end) = match frame_type {
        FrameType::MetadataPush => (reader.pos, body.len()),
        FrameType::RequestN | FrameType::Cancel => (reader.pos, reader.pos),
        _ if flags.has_metadata() => {
            let len = reader.u24()?;
            let start = reader.pos;
            let end = start.saturating_add(len).min(body.len());
            reader.pos = end;
            (start, end)
        }
        _ => (reader.pos, reader.pos),
    };
    Ok(FrameView {
        stream,
        frame_type,
        flags,
        error_code,
        request_n,
        metadata_start,
        metadata_end,
        data_start: match frame_type {
            FrameType::MetadataPush => body.len(),
            _ => reader.pos,
        },
    })
}

/// Reads a frame as C++'s client does: an unknown type, low flag bits and
/// metadata past the end of the body are refused, and a SETUP, which no peer
/// sends a client, carries nothing.
///
/// # Errors
///
/// [`FrameError::Truncated`], [`FrameError::UnknownFrameType`] or
/// [`FrameError::InvalidFlags`], checked in that order after the header.
pub fn parse_strict(body: &[u8]) -> Result<FrameView, FrameError> {
    let mut reader = Reader { buf: body, pos: 0 };
    let stream = StreamId(reader.u32()?);
    let type_and_flags = reader.u16()?;
    let frame_type = FrameType::from_code(type_and_flags >> Flags::BITS)?;
    let flags = Flags::from_wire(type_and_flags & Flags::MASK)?;
    let (error_code, request_n) = match frame_type {
        FrameType::Setup => (None, None),
        _ => fixed_fields(&mut reader, frame_type, flags)?,
    };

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

fn fixed_fields(
    reader: &mut Reader<'_>,
    frame_type: FrameType,
    flags: Flags,
) -> Result<(Option<ErrorCode>, Option<u32>), FrameError> {
    Ok(match frame_type {
        FrameType::Error => (Some(ErrorCode(reader.u32()?)), None),
        FrameType::RequestN | FrameType::RequestStream | FrameType::RequestChannel => {
            (None, Some(reader.u32()?))
        }
        FrameType::KeepAlive => {
            reader.take(8)?;
            (None, None)
        }
        FrameType::Ext => {
            reader.u32()?;
            (None, None)
        }
        FrameType::Setup => {
            reader.setup(flags)?;
            (None, None)
        }
        _ => (None, None),
    })
}

/// A SETUP frame's fields.
///
/// # Errors
///
/// [`FrameError::Truncated`] when the body ends inside them.
pub fn setup(body: &[u8]) -> Result<Setup<'_>, FrameError> {
    let mut reader = Reader { buf: body, pos: 0 };
    reader.u32()?;
    let flags = Flags(reader.u16()? & Flags::MASK);
    reader.setup(flags)
}

fn put_header(
    out: &mut impl BufMut,
    frame_len: usize,
    stream: StreamId,
    frame_type: FrameType,
    flags: Flags,
) {
    put_u24(out, frame_len);
    out.put_u32(stream.0);
    out.put_u16((frame_type.code() << Flags::BITS) | flags.0);
}

/// A payload-carrying frame up to its metadata, whose `metadata_len` and then
/// `data_len` bytes the caller writes after it. Empty metadata is left out,
/// flag and length both.
#[derive(Clone, Copy, Debug)]
pub struct PayloadHead {
    pub stream: StreamId,
    pub frame_type: FrameType,
    pub flags: Flags,
    /// The credit `REQUEST_STREAM` and `REQUEST_CHANNEL` open with.
    pub initial_request_n: Option<u32>,
    pub metadata_len: usize,
    pub data_len: usize,
}

pub fn put_payload_head(out: &mut impl BufMut, head: &PayloadHead) {
    let credit_len = if head.initial_request_n.is_some() {
        4
    } else {
        0
    };
    let has_metadata = head.metadata_len != 0;
    let metadata_wire_len = if has_metadata {
        LENGTH_PREFIX_LEN + head.metadata_len
    } else {
        0
    };
    let frame_len = FRAME_HEADER_LEN + credit_len + metadata_wire_len + head.data_len;
    put_header(
        out,
        frame_len,
        head.stream,
        head.frame_type,
        head.flags.metadata(has_metadata),
    );
    if let Some(n) = head.initial_request_n {
        out.put_u32(n);
    }
    if has_metadata {
        put_u24(out, head.metadata_len);
    }
}

/// A client's SETUP up to its metadata, `metadata_len` bytes the caller writes
/// after it.
pub fn put_setup_head(out: &mut impl BufMut, metadata_len: usize, metadata_mime: &str) {
    let header_len = 20 + metadata_mime.len() + PAYLOAD_MIME.len();
    let has_metadata = metadata_len != 0;
    let metadata_wire_len = if has_metadata {
        LENGTH_PREFIX_LEN + metadata_len
    } else {
        0
    };
    put_header(
        out,
        header_len + metadata_wire_len,
        StreamId(0),
        FrameType::Setup,
        Flags::empty().metadata(has_metadata),
    );
    out.put_u16(1);
    out.put_u16(0);
    out.put_u32(KEEPALIVE_INTERVAL_MS);
    out.put_u32(MAX_LIFETIME_MS);
    out.put_u8(metadata_mime.len() as u8);
    out.put_slice(metadata_mime.as_bytes());
    out.put_u8(PAYLOAD_MIME.len() as u8);
    out.put_slice(PAYLOAD_MIME.as_bytes());
    if has_metadata {
        put_u24(out, metadata_len);
    }
}

/// An ERROR frame up to its data, `data_len` bytes the caller writes after it.
pub fn put_error_head(out: &mut impl BufMut, stream: StreamId, code: ErrorCode, data_len: usize) {
    put_header(
        out,
        FRAME_HEADER_LEN + 4 + data_len,
        stream,
        FrameType::Error,
        Flags::empty(),
    );
    out.put_u32(code.0);
}

pub fn put_request_n(out: &mut impl BufMut, stream: StreamId, n: u32) {
    put_header(
        out,
        FRAME_HEADER_LEN + 4,
        stream,
        FrameType::RequestN,
        Flags::empty(),
    );
    out.put_u32(n);
}

pub fn put_cancel(out: &mut impl BufMut, stream: StreamId) {
    put_header(
        out,
        FRAME_HEADER_LEN,
        stream,
        FrameType::Cancel,
        Flags::empty(),
    );
}

/// `METADATA_PUSH` up to its metadata, `metadata_len` bytes the caller writes
/// after it. The metadata has no length of its own: the frame's bounds it
/// (`Frames.cpp:563-586`).
pub fn put_metadata_push_head(out: &mut impl BufMut, metadata_len: usize) {
    put_header(
        out,
        FRAME_HEADER_LEN + metadata_len,
        StreamId(0),
        FrameType::MetadataPush,
        Flags::empty().metadata(true),
    );
}

pub fn put_keepalive(out: &mut impl BufMut, respond: bool) {
    put_header(
        out,
        FRAME_HEADER_LEN + 8,
        StreamId(0),
        FrameType::KeepAlive,
        Flags::empty().follows(respond),
    );
    out.put_u64(0);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frames(mut buf: &[u8]) -> Vec<&[u8]> {
        let mut out = Vec::new();
        while !buf.is_empty() {
            let Peek::Need { prefix, total } = peek(buf) else {
                panic!("a length prefix");
            };
            let total = usize::try_from(total).expect("a small frame");
            assert!(buf.len() >= total, "frame claims {total} of {}", buf.len());
            out.push(&buf[prefix..total]);
            buf = &buf[total..];
        }
        out
    }

    fn payload_frame(head: &PayloadHead, metadata: &[u8], data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        put_payload_head(&mut out, head);
        out.extend_from_slice(metadata);
        out.extend_from_slice(data);
        out
    }

    #[test]
    fn request_response_wire_bytes() {
        let bytes = payload_frame(
            &PayloadHead {
                stream: StreamId(1),
                frame_type: FrameType::RequestResponse,
                flags: Flags::empty(),
                initial_request_n: None,
                metadata_len: 2,
                data_len: 3,
            },
            b"md",
            b"dat",
        );
        assert_eq!(
            bytes,
            [
                0x00, 0x00, 0x0e, // frame length 14 = 6 header + 3 md len + 2 md + 3 data
                0x00, 0x00, 0x00, 0x01, // stream 1
                0x11, 0x00, // type 4 << 10 | METADATA(1<<8)
                0x00, 0x00, 0x02, // metadata length 2
                b'm', b'd', b'd', b'a', b't',
            ]
        );
        let view = parse_strict(frames(&bytes)[0]).expect("parse");
        assert_eq!(view.frame_type, FrameType::RequestResponse);
        assert_eq!((view.metadata_start, view.metadata_end), (9, 11));
        assert_eq!(view.data_start, 11);
    }

    #[test]
    fn no_metadata_omits_length_and_flag() {
        let bytes = payload_frame(
            &PayloadHead {
                stream: StreamId(3),
                frame_type: FrameType::RequestResponse,
                flags: Flags::empty(),
                initial_request_n: None,
                metadata_len: 0,
                data_len: 1,
            },
            b"",
            b"x",
        );
        assert_eq!(
            bytes,
            [0x00, 0x00, 0x07, 0x00, 0x00, 0x00, 0x03, 0x10, 0x00, b'x']
        );
    }

    #[test]
    fn error_frame_parses() {
        let mut buf = Vec::new();
        put_error_head(&mut buf, StreamId(11), ErrorCode::REJECTED, 4);
        buf.extend_from_slice(b"nope");
        let body = frames(&buf)[0];
        let view = parse_strict(body).expect("parse");
        assert_eq!(view.stream, StreamId(11));
        assert_eq!(view.error_code, Some(ErrorCode::REJECTED));
        assert_eq!(&body[view.data_start..], b"nope");
    }

    #[test]
    fn low_flag_bits_are_rejected_strictly_and_kept_leniently() {
        let mut buf = Vec::new();
        buf.put_u32(1);
        buf.put_u16((0x0Au16 << 10) | 0x01);
        assert_eq!(parse_strict(&buf), Err(FrameError::InvalidFlags(1)));
        assert_eq!(parse(&buf).expect("lenient").flags.bits(), 0x01);
    }

    #[test]
    fn unknown_frame_type_is_rejected_strictly_and_kept_leniently() {
        let mut buf = Vec::new();
        buf.put_u32(1);
        buf.put_u16(0x02u16 << 10);
        assert_eq!(parse_strict(&buf), Err(FrameError::UnknownFrameType(2)));
        assert_eq!(
            parse(&buf).expect("lenient").frame_type,
            FrameType::Unknown(2)
        );
    }

    #[test]
    fn truncated_frame_is_rejected() {
        let mut buf = Vec::new();
        buf.put_u32(1);
        buf.put_u16(0x0Au16 << 10 | Flags::METADATA);
        buf.put_u8(0);
        assert_eq!(parse_strict(&buf), Err(FrameError::Truncated));
        assert_eq!(parse(&buf), Err(FrameError::Truncated));
    }

    #[test]
    fn metadata_flag_with_zero_length_reads_as_absent() {
        let mut buf = Vec::new();
        buf.put_u32(1);
        buf.put_u16(0x0Au16 << 10 | Flags::METADATA | Flags::NEXT);
        put_u24(&mut buf, 0);
        buf.put_slice(b"body");
        let view = parse_strict(&buf).expect("parse");
        assert_eq!(view.metadata_start, view.metadata_end);
        assert_eq!(&buf[view.data_start..], b"body");
    }

    #[test]
    fn metadata_past_the_frame_is_refused_strictly_and_cut_leniently() {
        let mut body = Vec::new();
        body.put_u32(1);
        body.put_u16((0x0Au16 << 10) | Flags::METADATA | Flags::FOLLOWS);
        put_u24(&mut body, 4);
        body.extend_from_slice(b"meta");
        let view = parse_strict(&body).expect("metadata-only payload");
        assert_eq!(view.metadata_end - view.metadata_start, 4);
        assert_eq!(view.data_start, body.len());
        for end in 0..body.len() {
            assert!(
                parse_strict(&body[..end]).is_err(),
                "truncated metadata accepted at {end}"
            );
        }
        let cut = parse(&body[..11]).expect("a cut frame");
        assert_eq!((cut.metadata_start, cut.metadata_end), (9, 11));
        for claimed in [5usize, 0xff_ffff] {
            body[6] = (claimed >> 16) as u8;
            body[7] = (claimed >> 8) as u8;
            body[8] = claimed as u8;
            assert_eq!(parse_strict(&body), Err(FrameError::Truncated));
        }
    }

    #[test]
    fn setup_frame_layout() {
        let mut buf = Vec::new();
        put_setup_head(&mut buf, 2, METADATA_MIME_COMPACT);
        buf.extend_from_slice(b"MD");
        let body = frames(&buf)[0];

        let fields = setup(body).expect("setup fields");
        assert_eq!((fields.major_version, fields.minor_version), (1, 0));
        assert_eq!(fields.keepalive_ms, KEEPALIVE_INTERVAL_MS);
        assert_eq!(fields.lifetime_ms, MAX_LIFETIME_MS);
        assert_eq!(fields.resume_token, None);
        assert_eq!(fields.metadata_mime, METADATA_MIME_COMPACT.as_bytes());
        assert_eq!(fields.data_mime, PAYLOAD_MIME.as_bytes());

        let view = parse(body).expect("lenient");
        assert_eq!(view.frame_type, FrameType::Setup);
        assert_eq!(&body[view.metadata_start..view.metadata_end], b"MD");

        let strict = parse_strict(body).expect("strict");
        assert_eq!(strict.metadata_start, strict.metadata_end);
        assert_eq!(strict.data_start, FRAME_HEADER_LEN);
    }

    #[test]
    fn keepalive_round_trip() {
        let mut buf = Vec::new();
        put_keepalive(&mut buf, true);
        let body = frames(&buf)[0];
        let view = parse_strict(body).expect("keepalive");
        assert_eq!(view.frame_type, FrameType::KeepAlive);
        assert!(view.flags.has_follows());
        assert_eq!(view.data_start, body.len());
    }

    #[test]
    fn a_request_stream_carries_its_credit() {
        let bytes = payload_frame(
            &PayloadHead {
                stream: StreamId(5),
                frame_type: FrameType::RequestStream,
                flags: Flags::empty(),
                initial_request_n: Some(9),
                metadata_len: 1,
                data_len: 1,
            },
            b"m",
            b"d",
        );
        let body = frames(&bytes)[0];
        let view = parse(body).expect("both directions");
        assert_eq!(view.request_n, Some(9));
        assert_eq!(&body[view.metadata_start..view.metadata_end], b"m");
        assert_eq!(&body[view.data_start..], b"d");
    }

    #[test]
    fn a_short_buffer_needs_more() {
        assert_eq!(peek(&[0, 0]), Peek::More);
        assert_eq!(
            peek(&[0, 1, 0]),
            Peek::Need {
                prefix: 3,
                total: 259
            }
        );
    }
}
