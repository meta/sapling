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

//! `THeader` frames, mirroring C++'s `THeader.cpp`. Request/reply have the same
//! layout.

use std::collections::BTreeMap;

use bytes::BufMut;
use thiserror::Error;

use crate::Peek;

pub const MAGIC: u16 = 0x0fff;
/// `THeader.h:57-61`. C++ *assigns* the flags word rather than or-ing into it
/// (`HeaderClientChannel.cpp:231`), so every request carries exactly this.
pub const FLAG_SUPPORT_OUT_OF_ORDER: u16 = 0x0001;
/// The only thing that marks a request oneway on this transport: there is no
/// RPC-kind field (`HeaderServerChannel.h:107-109`).
pub const ONEWAY_SEQ_ID: u32 = u32::MAX;

pub const LENGTH_PREFIX_LEN: usize = 4;
/// magic(2) + flags(2) + sequence id(4) + header size(2). The header-size field
/// counts only what follows this, which is why it is added back on read
/// (`THeader.cpp:462,467`).
pub const COMMON_HEADER_LEN: usize = 10;
/// `THeader::MAX_FRAME_SIZE`. Past this the length no longer fits the field and
/// the frame is written with the 12-byte big prefix instead
/// (`THeader.cpp:905-925`).
pub const MAX_FRAME_LEN: usize = 0x3fff_ffff;
pub const BIG_FRAME_MAGIC: u32 = 0x4249_4746;
pub const BIG_FRAME_PREFIX_LEN: usize = 12;
/// C++ doesn't check, it writes the truncated count (`THeader.cpp:907`) and
/// desyncronizes the connection. Here we refuse the request if it exceeds. Same
/// as nativeclient's `MAX_ACCEPTED_FRAME_LEN` on the reading side.
pub const MAX_HEADER_BLOCK_LEN: usize = u16::MAX as usize * 4;

pub const INFO_KEYVALUE: u32 = 1;
pub const INFO_PKEYVALUE: u32 = 2;
/// `infoIdType::END`. Anything at or above it stops the read
/// (`THeader.cpp:504-507`).
pub const INFO_END: u32 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub enum FrameError {
    #[error("frame truncated")]
    Truncated,
    #[error("not a header frame: magic {magic:#06x}")]
    NotHeader { magic: u16 },
    #[error("header size is larger than frame")]
    HeaderPastFrame,
    #[error("varint too long")]
    VarintTooLong,
    #[error("the headers are {len} bytes past the {max} a THeader frame can declare")]
    HeaderBlockTooLarge { len: usize, max: usize },
}

/// The length a frame starts with, which is all C++ reads of it until the whole
/// frame has arrived (`THeader::removeHeader`). Every four bytes are a length,
/// so this never answers [`Peek::NotThis`].
#[must_use]
pub fn frame_len(buf: &[u8]) -> Peek {
    if buf.len() < LENGTH_PREFIX_LEN {
        return Peek::More;
    }
    let first = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]);
    if first != BIG_FRAME_MAGIC {
        return Peek::Need {
            prefix: LENGTH_PREFIX_LEN,
            total: LENGTH_PREFIX_LEN as u64 + u64::from(first),
        };
    }
    if buf.len() < BIG_FRAME_PREFIX_LEN {
        return Peek::More;
    }
    let len = u64::from_be_bytes([
        buf[4], buf[5], buf[6], buf[7], buf[8], buf[9], buf[10], buf[11],
    ]);
    Peek::Need {
        prefix: BIG_FRAME_PREFIX_LEN,
        total: (BIG_FRAME_PREFIX_LEN as u64).saturating_add(len),
    }
}

/// [`frame_len`], and [`Peek::NotThis`] once the two bytes after the length are
/// in and are not [`MAGIC`].
#[must_use]
pub fn peek(buf: &[u8]) -> Peek {
    match frame_len(buf) {
        Peek::Need { prefix, total } => match buf.get(prefix..prefix + 2) {
            Some(&[high, low]) if u16::from_be_bytes([high, low]) != MAGIC => Peek::NotThis,
            _ => Peek::Need { prefix, total },
        },
        other => other,
    }
}

/// Reads a frame body's fields in order.
pub struct Cursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    #[must_use]
    pub fn new(buf: &'a [u8], pos: usize) -> Self {
        Cursor { buf, pos }
    }

    #[must_use]
    pub fn pos(&self) -> usize {
        self.pos
    }

    /// # Errors
    ///
    /// [`FrameError::Truncated`] past the end.
    pub fn take(&mut self, n: usize) -> Result<&'a [u8], FrameError> {
        let end = self.pos.checked_add(n).ok_or(FrameError::Truncated)?;
        if end > self.buf.len() {
            return Err(FrameError::Truncated);
        }
        let out = &self.buf[self.pos..end];
        self.pos = end;
        Ok(out)
    }

    /// # Errors
    ///
    /// [`FrameError::Truncated`] past the end.
    pub fn u8(&mut self) -> Result<u8, FrameError> {
        Ok(self.take(1)?[0])
    }

    /// # Errors
    ///
    /// [`FrameError::Truncated`] past the end.
    pub fn u16(&mut self) -> Result<u16, FrameError> {
        let b = self.take(2)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }

    /// # Errors
    ///
    /// [`FrameError::Truncated`] past the end.
    pub fn u32(&mut self) -> Result<u32, FrameError> {
        let b = self.take(4)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    /// Unsigned LEB128, not zigzag (`VarintUtils-inl.h:94-107`).
    ///
    /// # Errors
    ///
    /// [`FrameError::Truncated`] past the end, [`FrameError::VarintTooLong`]
    /// past five bytes.
    pub fn varint(&mut self) -> Result<u32, FrameError> {
        let mut value = 0u32;
        for shift in (0..32).step_by(7) {
            let byte = self.u8()?;
            value |= u32::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Ok(value);
            }
        }
        Err(FrameError::VarintTooLong)
    }

    /// A header string: a varint length, then that many bytes.
    ///
    /// # Errors
    ///
    /// As [`Self::varint`] and [`Self::take`].
    pub fn string(&mut self) -> Result<&'a [u8], FrameError> {
        let len = self.varint()? as usize;
        self.take(len)
    }
}

/// The fixed fields a frame body starts with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameHead {
    pub flags: u16,
    pub seq_id: u32,
    /// Where the header block ends and the payload starts.
    pub header_end: usize,
}

impl FrameHead {
    /// # Errors
    ///
    /// [`FrameError::Truncated`] under the fixed fields,
    /// [`FrameError::NotHeader`] without the magic, and
    /// [`FrameError::HeaderPastFrame`] when the header block runs past the body.
    pub fn read(body: &[u8]) -> Result<Self, FrameError> {
        if body.len() < COMMON_HEADER_LEN {
            return Err(FrameError::Truncated);
        }
        let mut cursor = Cursor::new(body, 0);
        let magic = cursor.u16()?;
        if magic != MAGIC {
            return Err(FrameError::NotHeader { magic });
        }
        let flags = cursor.u16()?;
        let seq_id = cursor.u32()?;
        let header_end = COMMON_HEADER_LEN + 4 * cursor.u16()? as usize;
        if header_end > body.len() {
            return Err(FrameError::HeaderPastFrame);
        }
        Ok(FrameHead {
            flags,
            seq_id,
            header_end,
        })
    }

    /// The header block, bounded so a bad count cannot walk into the payload.
    /// C++ bounds its reads against the whole buffer instead
    /// (`THeader.cpp:418-424`) and will happily read payload bytes as a header
    /// value; there is nothing to gain from copying that.
    #[must_use]
    pub fn block<'a>(&self, body: &'a [u8]) -> Cursor<'a> {
        Cursor::new(
            body.get(..self.header_end).unwrap_or(body),
            COMMON_HEADER_LEN,
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InfoKind {
    KeyValue,
    /// Kept by the reader for the life of the connection (`THeader.cpp`
    /// `removeHeader`'s `persistentReadHeaders`).
    PersistentKeyValue,
}

/// One header, its key and value as the bytes the peer sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Info<'a> {
    pub kind: InfoKind,
    pub key: &'a [u8],
    pub value: &'a [u8],
}

/// A frame body, read without judging its strings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FrameView<'a> {
    pub head: FrameHead,
    pub protocol: u32,
    /// `TTransform` ids, innermost first: the order a reader undoes them in.
    pub transforms: Vec<u32>,
    pub headers: Vec<Info<'a>>,
}

/// # Errors
///
/// As [`FrameHead::read`], and [`FrameError::Truncated`] or
/// [`FrameError::VarintTooLong`] in the header block.
pub fn parse(body: &[u8]) -> Result<FrameView<'_>, FrameError> {
    let head = FrameHead::read(body)?;
    let mut block = head.block(body);
    let protocol = block.varint()?;
    let mut transforms = Vec::new();
    for _ in 0..block.varint()? {
        transforms.push(block.varint()?);
    }
    let mut headers = Vec::new();
    while let Some(kind) = info_kind(&mut block)? {
        for _ in 0..block.varint()? {
            headers.push(Info {
                kind,
                key: block.string()?,
                value: block.string()?,
            });
        }
    }
    Ok(FrameView {
        head,
        protocol,
        transforms,
        headers,
    })
}

/// The next info block's kind, or `None` where the reader stops: at the
/// padding, a zero, and at any id the peer invented, which is unrecoverable
/// because an info block carries no length. C++ abandons the rest of the
/// header block in both cases rather than failing (`THeader.cpp:504-507`).
///
/// # Errors
///
/// As [`Cursor::varint`].
pub fn info_kind(block: &mut Cursor<'_>) -> Result<Option<InfoKind>, FrameError> {
    if block.pos >= block.buf.len() {
        return Ok(None);
    }
    Ok(match block.varint()? {
        INFO_KEYVALUE => Some(InfoKind::KeyValue),
        INFO_PKEYVALUE => Some(InfoKind::PersistentKeyValue),
        _ => None,
    })
}

/// What a frame's head says, written by [`put_head`].
#[derive(Clone, Copy, Debug)]
pub struct HeadSpec<'a> {
    pub flags: u16,
    pub seq_id: u32,
    pub protocol: u32,
    /// `TTransform` ids already applied to the payload, innermost first.
    pub transforms: &'a [u32],
    pub headers: &'a BTreeMap<String, String>,
    pub payload_len: usize,
}

fn varint_len(mut value: u32) -> usize {
    let mut len = 1;
    while value >= 0x80 {
        value >>= 7;
        len += 1;
    }
    len
}

pub fn put_varint(out: &mut impl BufMut, mut value: u32) {
    while value >= 0x80 {
        out.put_u8((value as u8) | 0x80);
        value >>= 7;
    }
    out.put_u8(value as u8);
}

pub fn put_string(out: &mut impl BufMut, value: &[u8]) {
    put_varint(out, value.len() as u32);
    out.put_slice(value);
}

fn string_len(value: &[u8]) -> usize {
    varint_len(value.len() as u32) + value.len()
}

/// A frame up to its payload, `payload_len` bytes the caller writes after it.
/// Nothing is written when it fails.
///
/// # Errors
///
/// [`FrameError::HeaderBlockTooLarge`] for headers past what the frame can
/// declare.
pub fn put_head(out: &mut impl BufMut, spec: &HeadSpec<'_>) -> Result<(), FrameError> {
    let mut content_len = varint_len(spec.protocol)
        + varint_len(spec.transforms.len() as u32)
        + spec
            .transforms
            .iter()
            .map(|transform| varint_len(*transform))
            .sum::<usize>();
    if !spec.headers.is_empty() {
        content_len += varint_len(INFO_KEYVALUE)
            + varint_len(spec.headers.len() as u32)
            + spec
                .headers
                .iter()
                .map(|(key, value)| string_len(key.as_bytes()) + string_len(value.as_bytes()))
                .sum::<usize>();
    }

    // `4 - (headerSize % 4)` (`THeader.cpp:895`), which is 4 and not 0 when the
    // content is already aligned. Every frame carries one to four zero bytes
    // here, and the reader depends on it: a zero is how the info-id loop learns
    // it has reached the padding (`THeader.cpp:504-507`).
    let padding = 4 - (content_len % 4);
    content_len += padding;

    if content_len > MAX_HEADER_BLOCK_LEN {
        return Err(FrameError::HeaderBlockTooLarge {
            len: content_len,
            max: MAX_HEADER_BLOCK_LEN,
        });
    }

    let frame_len = COMMON_HEADER_LEN + content_len + spec.payload_len;
    // Past `MAX_FRAME_SIZE` the length does not fit its field, so it moves into
    // a 12-byte prefix and the 4-byte one becomes a magic number. The client's
    // own `THeader` is built with `ALLOW_BIG_FRAMES`
    // (`HeaderClientChannel.cpp:341`), so C++ writes these rather than refusing
    // to. Without this the length would silently wrap and desynchronize the
    // peer's frame stream.
    if frame_len > MAX_FRAME_LEN {
        out.put_u32(BIG_FRAME_MAGIC);
        out.put_u64(frame_len as u64);
    } else {
        out.put_u32(frame_len as u32);
    }
    out.put_u16(MAGIC);
    out.put_u16(spec.flags);
    out.put_u32(spec.seq_id);
    out.put_u16((content_len / 4) as u16);
    put_varint(out, spec.protocol);
    put_varint(out, spec.transforms.len() as u32);
    for transform in spec.transforms {
        put_varint(out, *transform);
    }
    if !spec.headers.is_empty() {
        put_varint(out, INFO_KEYVALUE);
        put_varint(out, spec.headers.len() as u32);
        for (key, value) in spec.headers {
            put_string(out, key.as_bytes());
            put_string(out, value.as_bytes());
        }
    }
    out.put_bytes(0, padding);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(headers: &BTreeMap<String, String>, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        put_head(
            &mut out,
            &HeadSpec {
                flags: FLAG_SUPPORT_OUT_OF_ORDER,
                seq_id: 1,
                protocol: 2,
                transforms: &[],
                headers,
                payload_len: payload.len(),
            },
        )
        .expect("the fixtures fit");
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn a_bare_frame_is_the_bytes_c_plus_plus_writes() {
        assert_eq!(
            frame(&BTreeMap::new(), b"body"),
            [
                0x00, 0x00, 0x00, 0x12, // frame length 18 = 10 + 4 header + 4 body
                0x0f, 0xff, // magic
                0x00, 0x01, // flags: SUPPORT_OUT_OF_ORDER
                0x00, 0x00, 0x00, 0x01, // sequence id
                0x00, 0x01, // header size: one 4-byte word
                0x02, // protocol id: compact
                0x00, // no transforms
                0x00, 0x00, // padding to 4 bytes
                b'b', b'o', b'd', b'y',
            ]
        );
    }

    #[test]
    fn a_frame_reads_back_leniently() {
        let headers: BTreeMap<String, String> = [("k".to_owned(), "v".to_owned())].into();
        let bytes = frame(&headers, b"payload");
        let Peek::Need { prefix, total } = peek(&bytes) else {
            panic!("a header frame");
        };
        assert_eq!(total, bytes.len() as u64);
        let body = &bytes[prefix..];
        let view = parse(body).expect("parse");
        assert_eq!(view.head.seq_id, 1);
        assert_eq!(view.protocol, 2);
        assert_eq!(
            view.headers,
            [Info {
                kind: InfoKind::KeyValue,
                key: b"k",
                value: b"v"
            }]
        );
        assert_eq!(&body[view.head.header_end..], b"payload");
    }

    #[test]
    fn a_string_that_is_not_utf8_is_kept() {
        let mut block = Vec::new();
        put_varint(&mut block, 2);
        put_varint(&mut block, 0);
        put_varint(&mut block, INFO_PKEYVALUE);
        put_varint(&mut block, 1);
        put_string(&mut block, b"\xff");
        put_string(&mut block, b"\xfe");
        block.put_bytes(0, 4 - block.len() % 4);
        let mut body = Vec::new();
        body.put_u16(MAGIC);
        body.put_u16(0);
        body.put_u32(7);
        body.put_u16((block.len() / 4) as u16);
        body.extend_from_slice(&block);
        assert_eq!(
            parse(&body).expect("parse").headers,
            [Info {
                kind: InfoKind::PersistentKeyValue,
                key: b"\xff",
                value: b"\xfe"
            }]
        );
    }

    #[test]
    fn another_protocol_is_not_this_once_the_magic_is_in() {
        let mut framed_binary = Vec::new();
        framed_binary.put_u32(12);
        assert_eq!(
            peek(&framed_binary),
            Peek::Need {
                prefix: 4,
                total: 16
            }
        );
        framed_binary.put_u32(0x8001_0001);
        assert_eq!(peek(&framed_binary), Peek::NotThis);
        assert_eq!(
            frame_len(&framed_binary),
            Peek::Need {
                prefix: 4,
                total: 16
            }
        );
    }

    #[test]
    fn the_big_frame_prefix_waits_for_its_length() {
        let mut buf = Vec::new();
        buf.put_u32(BIG_FRAME_MAGIC);
        assert_eq!(frame_len(&buf), Peek::More);
        buf.put_u64(u64::MAX);
        assert_eq!(
            frame_len(&buf),
            Peek::Need {
                prefix: BIG_FRAME_PREFIX_LEN,
                total: u64::MAX
            }
        );
    }
}
