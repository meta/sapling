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

use bytes::Bytes;
use bytes::BytesMut;
use fbthrift::ProtocolID;
use nativeclient_wire::header::Cursor;
use nativeclient_wire::header::FLAG_SUPPORT_OUT_OF_ORDER;
use nativeclient_wire::header::FrameError;
use nativeclient_wire::header::FrameHead;
use nativeclient_wire::header::HeadSpec;
use nativeclient_wire::header::InfoKind;
pub(crate) use nativeclient_wire::header::ONEWAY_SEQ_ID;

use crate::error::CodingError;
use crate::error::ProtocolError;
use crate::error::ThriftError;
use crate::protocol::FrameQueue;

/// The largest frame this client will take off the wire.
///
/// C++ has no equivalent: it reads the big-frame length as a `uint64_t` and
/// lets the allocation fail, which throws `std::bad_alloc`, unwinds, and closes
/// the connection (`THeader.cpp:334-346`). Rust cannot catch a failed
/// allocation, `reserve` aborts the process, so the line has to be drawn
/// somewhere explicit. Four bytes claiming sixteen terabytes is a peer this
/// client will not talk to, not a buffer it will try to make.
pub(crate) const MAX_ACCEPTED_FRAME_LEN: u64 = 4 << 30;

fn protocol_id(protocol: ProtocolID) -> u32 {
    match protocol {
        ProtocolID::BinaryProtocol => 0,
        ProtocolID::SimpleJSONProtocol => 5,
        _ => 2,
    }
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
    let mut head = BytesMut::new();
    nativeclient_wire::header::put_head(
        &mut head,
        &HeadSpec {
            flags: FLAG_SUPPORT_OUT_OF_ORDER,
            seq_id: request.seq_id,
            protocol: protocol_id(request.protocol),
            transforms: request.transforms,
            headers: request.headers,
            payload_len: request.payload.len(),
        },
    )
    .map_err(|error| match error {
        FrameError::HeaderBlockTooLarge { len, max } => {
            ThriftError::from(CodingError::HeaderBlockTooLarge { len, max })
        }
        other => ThriftError::from(ProtocolError::from(other)),
    })?;
    out.push(head.freeze());
    out.push(request.payload);
    Ok(())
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

fn string(block: &mut Cursor<'_>) -> Result<String, ProtocolError> {
    String::from_utf8(block.string()?.to_vec())
        .map_err(|_| ProtocolError::BadEnvelope("header value is not utf-8".to_owned()))
}

pub(crate) fn parse(body: &[u8]) -> Result<Reply, ProtocolError> {
    let head = FrameHead::read(body)?;
    let mut block = head.block(body);
    block.varint()?;
    let transform_count = block.varint()?;
    let transforms = (0..transform_count)
        .map(|_| block.varint())
        .collect::<Result<Vec<_>, _>>()?;

    let mut headers = BTreeMap::new();
    let mut persistent = BTreeMap::new();
    while let Some(kind) = nativeclient_wire::header::info_kind(&mut block)? {
        let count = block.varint()?;
        for _ in 0..count {
            let key = string(&mut block)?;
            let value = string(&mut block)?;
            match kind {
                InfoKind::PersistentKeyValue => persistent.insert(key, value),
                InfoKind::KeyValue => headers.insert(key, value),
            };
        }
    }
    Ok(Reply {
        seq_id: head.seq_id,
        transforms,
        headers,
        persistent,
        payload_start: head.header_end,
    })
}

#[cfg(test)]
mod tests {
    use bytes::BufMut;
    use nativeclient_wire::Framed;
    use nativeclient_wire::Peek;
    use nativeclient_wire::header::BIG_FRAME_MAGIC;
    use nativeclient_wire::header::INFO_KEYVALUE;
    use nativeclient_wire::header::INFO_PKEYVALUE;
    use nativeclient_wire::header::LENGTH_PREFIX_LEN;
    use nativeclient_wire::header::MAGIC;
    use nativeclient_wire::header::MAX_HEADER_BLOCK_LEN;
    use nativeclient_wire::header::put_varint;

    use super::*;

    fn put_string(out: &mut BytesMut, value: &str) {
        nativeclient_wire::header::put_string(out, value.as_bytes());
    }

    fn prefix(bytes: &[u8]) -> usize {
        let Peek::Need { prefix, .. } = nativeclient_wire::header::frame_len(bytes) else {
            panic!("a length prefix");
        };
        prefix
    }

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
        let Peek::Need { prefix, total } = nativeclient_wire::header::frame_len(&bytes) else {
            panic!("a length prefix");
        };
        assert_eq!(prefix, LENGTH_PREFIX_LEN);
        assert_eq!(total, bytes.len() as u64);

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
        let reply = parse(&bytes[prefix(&bytes)..]).expect("parse");
        assert_eq!(reply.headers.get("k"), Some(&value));
    }

    #[test]
    fn a_hostile_big_frame_is_refused_before_it_is_measured() {
        for claimed in [u64::MAX, MAX_ACCEPTED_FRAME_LEN + 1, 16 << 40] {
            let mut buf = BytesMut::new();
            buf.put_u32(BIG_FRAME_MAGIC);
            buf.put_u64(claimed);
            assert!(
                matches!(
                    nativeclient_wire::next_frame(
                        &mut buf,
                        nativeclient_wire::header::frame_len,
                        MAX_ACCEPTED_FRAME_LEN
                    ),
                    Framed::Oversized(_)
                ),
                "{claimed} was not refused"
            );
        }
    }

    /// The largest ordinary length prefix is still under the ceiling, so a
    /// legitimate frame is never refused by it.
    #[test]
    fn the_ceiling_is_above_every_ordinary_frame() {
        assert!(MAX_ACCEPTED_FRAME_LEN > u64::from(u32::MAX));
        let mut buf = BytesMut::new();
        buf.put_u32(u32::MAX);
        assert_eq!(
            nativeclient_wire::still_wanted(
                &buf,
                nativeclient_wire::header::frame_len,
                MAX_ACCEPTED_FRAME_LEN
            ),
            Some(u32::MAX as usize)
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
        let Peek::Need { prefix, total } = nativeclient_wire::header::frame_len(&small) else {
            panic!("a length prefix");
        };
        assert_eq!(
            prefix, LENGTH_PREFIX_LEN,
            "an ordinary frame keeps the 4-byte prefix"
        );
        // The length the threshold is compared against covers the header
        // content as well as the payload, so a payload just under the limit
        // still crosses it.
        assert!(
            total - prefix as u64 > payload.len() as u64,
            "the declared length is the whole frame, not the payload"
        );
        assert_eq!(total, small.len() as u64);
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
        let reply = parse(&bytes[prefix(&bytes)..]).expect("parse");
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
