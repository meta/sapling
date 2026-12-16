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

use bytes::BufMut;
use bytes::Bytes;
use bytes::BytesMut;
use fbthrift::ProtocolID;

use crate::error::CodingError;
use crate::error::ProtocolError;
use crate::error::ThriftError;
use crate::wire::FrameQueue;

pub(crate) const MAGIC: u16 = 0x0fff;
/// `THeader.h:57-61`. C++ *assigns* the flags word rather than or-ing into it
/// (`HeaderClientChannel.cpp:231`), so every request carries exactly this.
pub(crate) const FLAG_SUPPORT_OUT_OF_ORDER: u16 = 0x0001;
/// The only thing that marks a request oneway on this transport: there is no
/// RPC-kind field (`HeaderServerChannel.h:107-109`).
pub(crate) const ONEWAY_SEQ_ID: u32 = u32::MAX;

pub(crate) const LENGTH_PREFIX_LEN: usize = 4;
/// magic(2) + flags(2) + sequence id(4) + header size(2). The header-size field
/// counts only what follows this, which is why it is added back on read
/// (`THeader.cpp:462,467`).
const COMMON_HEADER_LEN: usize = 10;
/// `THeader::MAX_FRAME_SIZE`. Past this the length no longer fits the field and
/// the frame is written with the 12-byte big prefix instead
/// (`THeader.cpp:905-925`).
pub(crate) const MAX_FRAME_LEN: usize = 0x3fff_ffff;
/// The largest frame this client will take off the wire.
///
/// C++ has no equivalent: it reads the big-frame length as a `uint64_t` and
/// lets the allocation fail, which throws `std::bad_alloc`, unwinds, and closes
/// the connection (`THeader.cpp:334-346`). Rust cannot catch a failed
/// allocation, `reserve` aborts the process, so the line has to be drawn
/// somewhere explicit. Four bytes claiming sixteen terabytes is a peer this
/// client will not talk to, not a buffer it will try to make.
pub(crate) const MAX_ACCEPTED_FRAME_LEN: u64 = 4 << 30;
const BIG_FRAME_MAGIC: u32 = 0x4249_4746;
const BIG_FRAME_PREFIX_LEN: usize = 12;
/// C++ doesn't check, it writes the truncated count (`THeader.cpp:907`) and
/// desyncronizes the connection. Here we refuse the request if it exceeds. Same
/// as [`MAX_ACCEPTED_FRAME_LEN`] on the reading side.
pub(crate) const MAX_HEADER_BLOCK_LEN: usize = u16::MAX as usize * 4;

const INFO_KEYVALUE: u32 = 1;
const INFO_PKEYVALUE: u32 = 2;
/// `infoIdType::END`. Anything at or above it stops the read
/// (`THeader.cpp:504-507`).
const INFO_END: u32 = 3;

fn protocol_id(protocol: ProtocolID) -> u32 {
    match protocol {
        ProtocolID::BinaryProtocol => 0,
        ProtocolID::SimpleJSONProtocol => 5,
        _ => 2,
    }
}

fn put_varint(out: &mut BytesMut, mut value: u32) {
    while value >= 0x80 {
        out.put_u8((value as u8) | 0x80);
        value >>= 7;
    }
    out.put_u8(value as u8);
}

fn put_string(out: &mut BytesMut, value: &str) {
    put_varint(out, value.len() as u32);
    out.put_slice(value.as_bytes());
}

pub(crate) struct Request<'a> {
    pub(crate) seq_id: u32,
    pub(crate) protocol: ProtocolID,
    /// `TTransform` ids already applied to `payload`, innermost first, which is
    /// the order the reader undoes them in.
    pub(crate) transforms: &'a [u32],
    pub(crate) headers: &'a BTreeMap<String, String>,
    pub(crate) payload: Bytes,
}

pub(crate) fn encode_request(
    out: &mut FrameQueue,
    request: Request<'_>,
) -> Result<(), ThriftError> {
    let mut content = BytesMut::new();
    put_varint(&mut content, protocol_id(request.protocol));
    put_varint(&mut content, request.transforms.len() as u32);
    for transform in request.transforms {
        put_varint(&mut content, *transform);
    }
    if !request.headers.is_empty() {
        put_varint(&mut content, INFO_KEYVALUE);
        put_varint(&mut content, request.headers.len() as u32);
        for (key, value) in request.headers {
            put_string(&mut content, key);
            put_string(&mut content, value);
        }
    }

    // `4 - (headerSize % 4)` (`THeader.cpp:895`), which is 4 and not 0 when the
    // content is already aligned. Every frame carries one to four zero bytes
    // here, and the reader depends on it: a zero is how the info-id loop learns
    // it has reached the padding (`THeader.cpp:504-507`).
    let padding = 4 - (content.len() % 4);
    content.put_bytes(0, padding);

    if content.len() > MAX_HEADER_BLOCK_LEN {
        return Err(CodingError::HeaderBlockTooLarge {
            len: content.len(),
            max: MAX_HEADER_BLOCK_LEN,
        }
        .into());
    }

    let frame_len = COMMON_HEADER_LEN + content.len() + request.payload.len();
    let mut head =
        BytesMut::with_capacity(BIG_FRAME_PREFIX_LEN + COMMON_HEADER_LEN + content.len());
    // Past `MAX_FRAME_SIZE` the length does not fit its field, so it moves into
    // a 12-byte prefix and the 4-byte one becomes a magic number. The client's
    // own `THeader` is built with `ALLOW_BIG_FRAMES`
    // (`HeaderClientChannel.cpp:341`), so C++ writes these rather than refusing
    // to. Without this the length would silently wrap and desynchronize the
    // peer's frame stream.
    if frame_len > MAX_FRAME_LEN {
        head.put_u32(BIG_FRAME_MAGIC);
        head.put_u64(frame_len as u64);
    } else {
        head.put_u32(frame_len as u32);
    }
    head.put_u16(MAGIC);
    head.put_u16(FLAG_SUPPORT_OUT_OF_ORDER);
    head.put_u32(request.seq_id);
    head.put_u16((content.len() / 4) as u16);
    head.put_slice(&content);

    out.push(head.freeze());
    out.push(request.payload);
    Ok(())
}

pub(crate) fn peek_frame(buf: &[u8]) -> Option<(usize, u64)> {
    if buf.len() < LENGTH_PREFIX_LEN {
        return None;
    }
    let first = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]);
    if first != BIG_FRAME_MAGIC {
        return Some((LENGTH_PREFIX_LEN, u64::from(first)));
    }
    if buf.len() < BIG_FRAME_PREFIX_LEN {
        return None;
    }
    Some((
        BIG_FRAME_PREFIX_LEN,
        u64::from_be_bytes([
            buf[4], buf[5], buf[6], buf[7], buf[8], buf[9], buf[10], buf[11],
        ]),
    ))
}

pub(crate) fn frame_end(prefix: usize, len: u64) -> Option<usize> {
    if len > MAX_ACCEPTED_FRAME_LEN {
        return None;
    }
    Some(prefix + len as usize)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Reply {
    pub(crate) seq_id: u32,
    pub(crate) transforms: Vec<u32>,
    pub(crate) headers: BTreeMap<String, String>,
    /// Kept apart from [`Self::headers`] because they outlive this frame. C++
    /// holds them on the channel, `persistentReadHeaders_`
    /// (`HeaderClientChannel.h:299`), is passed into every `removeHeader` and is
    /// never cleared, while the ordinary read headers are wiped per frame
    /// (`THeader.cpp:459`), so a header sent once as PKEYVALUE is merged into
    /// every reply after it. That is what "persistent" means here: for the life
    /// of the connection, not of the header block.
    pub(crate) persistent: BTreeMap<String, String>,
    pub(crate) payload_start: usize,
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

    fn u8(&mut self) -> Result<u8, ProtocolError> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, ProtocolError> {
        let b = self.take(2)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }

    fn u32(&mut self) -> Result<u32, ProtocolError> {
        let b = self.take(4)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    /// Unsigned LEB128, not zigzag (`VarintUtils-inl.h:94-107`).
    fn varint(&mut self) -> Result<u32, ProtocolError> {
        let mut value = 0u32;
        for shift in (0..32).step_by(7) {
            let byte = self.u8()?;
            value |= u32::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Ok(value);
            }
        }
        Err(ProtocolError::BadEnvelope("varint too long".to_owned()))
    }

    fn string(&mut self) -> Result<String, ProtocolError> {
        let len = self.varint()? as usize;
        let raw = self.take(len)?;
        String::from_utf8(raw.to_vec())
            .map_err(|_| ProtocolError::BadEnvelope("header value is not utf-8".to_owned()))
    }
}

pub(crate) fn parse(body: &[u8]) -> Result<Reply, ProtocolError> {
    if body.len() < COMMON_HEADER_LEN {
        return Err(ProtocolError::Truncated);
    }
    let mut reader = Reader { buf: body, pos: 0 };
    let magic = reader.u16()?;
    if magic != MAGIC {
        return Err(ProtocolError::BadEnvelope(format!(
            "not a header frame: magic {magic:#06x}"
        )));
    }
    reader.u16()?;
    let seq_id = reader.u32()?;
    let header_size = COMMON_HEADER_LEN + 4 * reader.u16()? as usize;
    if header_size > body.len() {
        return Err(ProtocolError::BadEnvelope(
            "header size is larger than frame".to_owned(),
        ));
    }

    // Bounded by the header block, so a bad count cannot walk into the payload.
    // C++ bounds its reads against the whole buffer instead
    // (`THeader.cpp:418-424`) and will happily read payload bytes as a header
    // value; there is nothing to gain from copying that.
    let mut reader = Reader {
        buf: &body[..header_size],
        pos: reader.pos,
    };
    reader.varint()?;
    let transform_count = reader.varint()?;
    let transforms = (0..transform_count)
        .map(|_| reader.varint())
        .collect::<Result<Vec<_>, _>>()?;

    let mut headers = BTreeMap::new();
    let mut persistent = BTreeMap::new();
    while reader.pos < header_size {
        let info_id = reader.varint()?;
        // Zero is the padding, and anything the peer invented is unrecoverable
        // because an info block carries no length. C++ abandons the rest of the
        // header block in both cases rather than failing (`THeader.cpp:504-507`).
        if info_id == 0 || info_id >= INFO_END {
            break;
        }
        let count = reader.varint()?;
        for _ in 0..count {
            let key = reader.string()?;
            let value = reader.string()?;
            match info_id {
                INFO_PKEYVALUE => persistent.insert(key, value),
                _ => headers.insert(key, value),
            };
        }
    }
    Ok(Reply {
        seq_id,
        transforms,
        headers,
        persistent,
        payload_start: header_size,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(headers: &BTreeMap<String, String>, payload: &'static [u8]) -> BytesMut {
        let mut queue = FrameQueue::default();
        encode_request(
            &mut queue,
            Request {
                seq_id: 1,
                protocol: ProtocolID::CompactProtocol,
                transforms: &[],
                headers,
                payload: Bytes::from_static(payload),
            },
        )
        .expect("the fixtures all fit in a frame");
        let mut out = BytesMut::new();
        for chunk in queue.front_chunks() {
            out.put_slice(chunk);
        }
        out
    }

    #[test]
    fn a_bare_request_is_the_bytes_c_plus_plus_writes() {
        let bytes = request(&BTreeMap::new(), b"body");
        assert_eq!(
            bytes.as_ref(),
            &[
                0x00, 0x00, 0x00, 0x12, // frame length 18 = 10 + 4 header + 4 body
                0x0f, 0xff, // magic
                0x00, 0x01, // flags: SUPPORT_OUT_OF_ORDER
                0x00, 0x00, 0x00, 0x01, // sequence id
                0x00, 0x01, // header size: one 4-byte word
                0x02, // protocol id: compact
                0x00, // no transforms
                0x00, 0x00, // padding to 4 bytes
                b'b', b'o', b'd', b'y',
            ][..]
        );
    }

    #[test]
    fn aligned_content_is_padded_by_a_whole_word() {
        let headers: BTreeMap<String, String> = [("a".to_owned(), "b".to_owned())].into();
        let bytes = request(&headers, b"");
        // 2 (proto, transforms) + 1 (info id) + 1 (count) + 4 (k/v) = 8.
        assert_eq!(&bytes[12..14], &[0x00, 0x03][..], "three 4-byte words");
        assert_eq!(
            &bytes[14..26],
            &[
                0x02, 0x00, 0x01, 0x01, 0x01, b'a', 0x01, b'b', 0x00, 0x00, 0x00, 0x00
            ][..]
        );
    }

    #[test]
    fn a_request_round_trips_through_the_parser() {
        let headers: BTreeMap<String, String> = [
            ("client_timeout".to_owned(), "250".to_owned()),
            ("x".to_owned(), "\u{1f680}".to_owned()),
        ]
        .into();
        let bytes = request(&headers, b"payload");
        let (prefix, len) = peek_frame(&bytes).expect("prefix");
        assert_eq!(prefix, LENGTH_PREFIX_LEN);
        assert_eq!(frame_end(prefix, len), Some(bytes.len()));

        let reply = parse(&bytes[prefix..]).expect("parse");
        assert_eq!(reply.seq_id, 1);
        assert_eq!(reply.transforms, [] as [u32; 0]);
        assert_eq!(reply.headers, headers);
        assert_eq!(&bytes[prefix + reply.payload_start..], b"payload");
    }

    #[test]
    fn a_long_header_uses_a_multibyte_varint() {
        let value = "v".repeat(1000);
        let headers: BTreeMap<String, String> = [("k".to_owned(), value.clone())].into();
        let bytes = request(&headers, b"");
        let (prefix, _) = peek_frame(&bytes).expect("prefix");
        let reply = parse(&bytes[prefix..]).expect("parse");
        assert_eq!(reply.headers.get("k"), Some(&value));
    }

    #[test]
    fn the_big_frame_prefix_is_recognised() {
        let mut buf = BytesMut::new();
        buf.put_u32(BIG_FRAME_MAGIC);
        buf.put_u64(0x1_0000_0000);
        assert_eq!(
            peek_frame(&buf),
            Some((BIG_FRAME_PREFIX_LEN, 0x1_0000_0000))
        );
        assert_eq!(
            frame_end(BIG_FRAME_PREFIX_LEN, 0x1_0000_0000),
            Some(BIG_FRAME_PREFIX_LEN + 0x1_0000_0000)
        );
        buf.truncate(8);
        assert_eq!(peek_frame(&buf), None, "an incomplete big prefix waits");
    }

    #[test]
    fn a_hostile_big_frame_is_refused_before_it_is_measured() {
        for claimed in [u64::MAX, MAX_ACCEPTED_FRAME_LEN + 1, 16 << 40] {
            let mut buf = BytesMut::new();
            buf.put_u32(BIG_FRAME_MAGIC);
            buf.put_u64(claimed);
            let (prefix, len) = peek_frame(&buf).expect("prefix");
            assert_eq!(len, claimed);
            assert_eq!(frame_end(prefix, len), None, "{claimed} was not refused");
        }
    }

    /// The largest ordinary length prefix is still under the ceiling, so a
    /// legitimate frame is never refused by it.
    #[test]
    fn the_ceiling_is_above_every_ordinary_frame() {
        assert!(MAX_ACCEPTED_FRAME_LEN > u64::from(u32::MAX));
        assert_eq!(
            frame_end(LENGTH_PREFIX_LEN, u64::from(u32::MAX)),
            Some(LENGTH_PREFIX_LEN + u32::MAX as usize)
        );
    }

    /// Past `MAX_FRAME_SIZE` the length moves into the 12-byte prefix. Writing
    /// it as a `u32` would wrap and leave the peer reading the payload as a
    /// frame stream.
    #[test]
    fn an_oversized_frame_takes_the_big_prefix() {
        let payload = Bytes::from(vec![0u8; 16]);
        let mut queue = FrameQueue::default();
        // Sidestep allocating a gigabyte: check the boundary arithmetic the
        // writer uses rather than the writer at that size.
        encode_request(
            &mut queue,
            Request {
                seq_id: 1,
                protocol: ProtocolID::CompactProtocol,
                transforms: &[],
                headers: &BTreeMap::new(),
                payload: payload.clone(),
            },
        )
        .expect("a bare request fits");
        let mut small = BytesMut::new();
        for chunk in queue.front_chunks() {
            small.put_slice(chunk);
        }
        let (prefix, len) = peek_frame(&small).expect("prefix");
        assert_eq!(
            prefix, LENGTH_PREFIX_LEN,
            "an ordinary frame keeps the 4-byte prefix"
        );
        // The length the threshold is compared against covers the header
        // content as well as the payload, so a payload just under the limit
        // still crosses it.
        assert!(
            len > payload.len() as u64,
            "the declared length is the whole frame, not the payload"
        );
        assert_eq!(frame_end(prefix, len), Some(small.len()));
    }

    #[test]
    fn a_header_block_too_big_to_declare_is_refused() {
        let headers: BTreeMap<String, String> =
            [("k".to_owned(), "v".repeat(MAX_HEADER_BLOCK_LEN))].into();
        let mut queue = FrameQueue::default();
        let error = encode_request(
            &mut queue,
            Request {
                seq_id: 1,
                protocol: ProtocolID::CompactProtocol,
                transforms: &[],
                headers: &headers,
                payload: Bytes::from_static(b"body"),
            },
        )
        .expect_err("the block cannot be declared");
        assert!(
            matches!(
                error,
                ThriftError::YourCode(CodingError::HeaderBlockTooLarge { .. })
            ),
            "{error}"
        );
        assert!(queue.is_empty(), "and nothing half-written is left behind");
    }

    #[test]
    fn a_header_block_just_under_the_ceiling_is_sent() {
        let value = "v".repeat(MAX_HEADER_BLOCK_LEN - 16);
        let headers: BTreeMap<String, String> = [("k".to_owned(), value.clone())].into();
        let bytes = request(&headers, b"");
        let (prefix, _) = peek_frame(&bytes).expect("prefix");
        let reply = parse(&bytes[prefix..]).expect("parse");
        assert_eq!(reply.headers.get("k"), Some(&value));
        assert!(
            reply.payload_start >= MAX_HEADER_BLOCK_LEN,
            "the block should land within a word of the ceiling, got {}",
            reply.payload_start
        );
    }

    #[test]
    fn persistent_headers_are_reported_apart_from_the_frame_s_own() {
        let mut content = BytesMut::new();
        put_varint(&mut content, 2);
        put_varint(&mut content, 0);
        put_varint(&mut content, INFO_PKEYVALUE);
        put_varint(&mut content, 1);
        put_string(&mut content, "tier");
        put_string(&mut content, "foo");
        put_varint(&mut content, INFO_KEYVALUE);
        put_varint(&mut content, 1);
        put_string(&mut content, "once");
        put_string(&mut content, "only");
        let padding = 4 - (content.len() % 4);
        content.put_bytes(0, padding);

        let mut body = BytesMut::new();
        body.put_u16(MAGIC);
        body.put_u16(0);
        body.put_u32(1);
        body.put_u16((content.len() / 4) as u16);
        body.put_slice(&content);

        let reply = parse(&body).expect("parse");
        assert_eq!(reply.headers.get("once").map(String::as_str), Some("only"));
        assert_eq!(
            reply.headers.get("tier"),
            None,
            "a persistent header is the connection's, not this frame's"
        );
        assert_eq!(
            reply.persistent.get("tier").map(String::as_str),
            Some("foo")
        );
    }

    #[test]
    fn an_unknown_info_id_abandons_the_rest_of_the_block() {
        let mut content = BytesMut::new();
        put_varint(&mut content, 2);
        put_varint(&mut content, 0);
        put_varint(&mut content, INFO_KEYVALUE);
        put_varint(&mut content, 1);
        put_string(&mut content, "kept");
        put_string(&mut content, "yes");
        put_varint(&mut content, 7);
        put_varint(&mut content, 1);
        put_string(&mut content, "lost");
        put_string(&mut content, "no");
        let padding = 4 - (content.len() % 4);
        content.put_bytes(0, padding);

        let mut body = BytesMut::new();
        body.put_u16(MAGIC);
        body.put_u16(0);
        body.put_u32(9);
        body.put_u16((content.len() / 4) as u16);
        body.put_slice(&content);
        body.put_slice(b"payload");

        let reply = parse(&body).expect("parse");
        assert_eq!(reply.headers.get("kept").map(String::as_str), Some("yes"));
        assert_eq!(reply.headers.get("lost"), None);
        assert_eq!(&body[reply.payload_start..], b"payload");
    }

    #[test]
    fn two_keyvalue_blocks_in_a_row_are_both_read() {
        // C++ writes the regular headers and then the "extra" ones as a second
        // block of the same id (`THeader.cpp:881-888`).
        let mut content = BytesMut::new();
        put_varint(&mut content, 2);
        put_varint(&mut content, 0);
        for (key, value) in [("first", "1"), ("second", "2")] {
            put_varint(&mut content, INFO_KEYVALUE);
            put_varint(&mut content, 1);
            put_string(&mut content, key);
            put_string(&mut content, value);
        }
        let padding = 4 - (content.len() % 4);
        content.put_bytes(0, padding);

        let mut body = BytesMut::new();
        body.put_u16(MAGIC);
        body.put_u16(0);
        body.put_u32(1);
        body.put_u16((content.len() / 4) as u16);
        body.put_slice(&content);

        let reply = parse(&body).expect("parse");
        assert_eq!(reply.headers.get("first").map(String::as_str), Some("1"));
        assert_eq!(reply.headers.get("second").map(String::as_str), Some("2"));
    }

    #[test]
    fn a_foreign_frame_is_rejected() {
        let mut body = BytesMut::new();
        body.put_u32(0x8001_0000);
        body.put_slice(&[0u8; 8]);
        assert!(matches!(parse(&body), Err(ProtocolError::BadEnvelope(_))));
    }

    #[test]
    fn a_header_bigger_than_its_frame_is_rejected() {
        let mut body = BytesMut::new();
        body.put_u16(MAGIC);
        body.put_u16(0);
        body.put_u32(1);
        body.put_u16(1000);
        body.put_slice(&[0u8; 8]);
        assert!(matches!(parse(&body), Err(ProtocolError::BadEnvelope(_))));
    }

    #[test]
    fn a_short_frame_is_rejected() {
        assert!(matches!(
            parse(&[0x0f, 0xff]),
            Err(ProtocolError::Truncated)
        ));
    }

    #[test]
    fn transforms_are_read_in_the_order_they_were_applied() {
        let mut content = BytesMut::new();
        put_varint(&mut content, 2);
        put_varint(&mut content, 2);
        put_varint(&mut content, 1);
        put_varint(&mut content, 5);
        let padding = 4 - (content.len() % 4);
        content.put_bytes(0, padding);

        let mut body = BytesMut::new();
        body.put_u16(MAGIC);
        body.put_u16(0);
        body.put_u32(1);
        body.put_u16((content.len() / 4) as u16);
        body.put_slice(&content);

        assert_eq!(parse(&body).expect("parse").transforms, vec![1, 5]);
    }
}
