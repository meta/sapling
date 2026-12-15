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
use fbthrift::MessageType;
use fbthrift::ProtocolID;

use crate::error::ProtocolError;

const BINARY_MAGIC: u8 = 0x80;
const COMPACT_MAGIC: u8 = 0x82;
const BINARY_VERSION_1: u32 = 0x8001_0000;
const BINARY_VERSION_MASK: u32 = 0xffff_0000;
const COMPACT_VERSION: u8 = 0x02; // fbthrift is version 2; Apache compact is version 1
const COMPACT_VERSION_MASK: u8 = 0x1f;
const COMPACT_TYPE_MASK: u8 = 0xe0;
const COMPACT_TYPE_SHIFT: u8 = 5;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Envelope {
    pub(crate) protocol: ProtocolID,
    pub(crate) message_type: MessageType,
    pub(crate) method_name: String,
    pub(crate) len: usize,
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

    fn u32(&mut self) -> Result<u32, ProtocolError> {
        let b = self.take(4)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn varint(&mut self) -> Result<u64, ProtocolError> {
        let mut value = 0u64;
        for shift in (0..64).step_by(7) {
            let byte = self.u8()?;
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Ok(value);
            }
        }
        Err(ProtocolError::BadEnvelope("varint too long".to_owned()))
    }
}

fn varint_len(mut value: u64) -> usize {
    let mut len = 1;
    while value >= 0x80 {
        value >>= 7;
        len += 1;
    }
    len
}

fn put_varint(out: &mut [u8], pos: &mut usize, mut value: u64) {
    while value >= 0x80 {
        out[*pos] = (value as u8) | 0x80;
        *pos += 1;
        value >>= 7;
    }
    out[*pos] = value as u8;
    *pos += 1;
}

pub(crate) fn parse(buf: &[u8]) -> Result<Envelope, ProtocolError> {
    let first = *buf.first().ok_or(ProtocolError::Truncated)?;
    let mut reader = Reader { buf, pos: 0 };
    let (protocol, message_type, method_name) = match first {
        BINARY_MAGIC => {
            let version_and_type = reader.u32()?;
            if version_and_type & BINARY_VERSION_MASK != BINARY_VERSION_1 {
                return Err(ProtocolError::BadEnvelope(format!(
                    "bad binary version {:#x}",
                    version_and_type & BINARY_VERSION_MASK
                )));
            }
            let message_type = message_type_from(version_and_type & !BINARY_VERSION_MASK)?;
            let name_len = reader.u32()? as usize;
            let name = method_name_from(reader.take(name_len)?)?;
            reader.u32()?;
            (ProtocolID::BinaryProtocol, message_type, name)
        }
        COMPACT_MAGIC => {
            reader.u8()?;
            let version_and_type = reader.u8()?;
            if version_and_type & COMPACT_VERSION_MASK != COMPACT_VERSION {
                return Err(ProtocolError::BadEnvelope(format!(
                    "bad compact version {:#x}",
                    version_and_type & COMPACT_VERSION_MASK
                )));
            }
            let message_type = message_type_from(u32::from(
                (version_and_type & COMPACT_TYPE_MASK) >> COMPACT_TYPE_SHIFT,
            ))?;
            reader.varint()?;
            let name_len = reader.varint()? as usize;
            let name = method_name_from(reader.take(name_len)?)?;
            (ProtocolID::CompactProtocol, message_type, name)
        }
        other => return Err(ProtocolError::UnknownEnvelopeProtocol(other)),
    };
    Ok(Envelope {
        protocol,
        message_type,
        method_name,
        len: reader.pos,
    })
}

fn message_type_from(raw: u32) -> Result<MessageType, ProtocolError> {
    MessageType::try_from(raw)
        .map_err(|_| ProtocolError::BadEnvelope(format!("bad message type {raw}")))
}

fn method_name_from(raw: &[u8]) -> Result<String, ProtocolError> {
    String::from_utf8(raw.to_vec())
        .map_err(|_| ProtocolError::BadEnvelope("method name is not utf-8".to_owned()))
}

pub(crate) fn encoded_len(protocol: ProtocolID, method_name: &str) -> usize {
    match protocol {
        ProtocolID::CompactProtocol => {
            2 + varint_len(0) + varint_len(method_name.len() as u64) + method_name.len()
        }
        _ => 4 + 4 + method_name.len() + 4,
    }
}

fn write_into(out: &mut [u8], protocol: ProtocolID, message_type: MessageType, method_name: &str) {
    let mut pos = 0;
    if protocol == ProtocolID::CompactProtocol {
        out[pos] = COMPACT_MAGIC;
        pos += 1;
        out[pos] = COMPACT_VERSION | ((message_type as u8) << COMPACT_TYPE_SHIFT);
        pos += 1;
        put_varint(out, &mut pos, 0);
        put_varint(out, &mut pos, method_name.len() as u64);
        out[pos..pos + method_name.len()].copy_from_slice(method_name.as_bytes());
    } else {
        let version = BINARY_VERSION_1 | (message_type as u32);
        out[pos..pos + 4].copy_from_slice(&version.to_be_bytes());
        pos += 4;
        out[pos..pos + 4].copy_from_slice(&(method_name.len() as u32).to_be_bytes());
        pos += 4;
        out[pos..pos + method_name.len()].copy_from_slice(method_name.as_bytes());
        pos += method_name.len();
        out[pos..pos + 4].copy_from_slice(&0u32.to_be_bytes());
    }
}

/// Put a message envelope in front of `body`, reusing the bytes `body` has
/// already consumed when there are enough of them.
///
/// `consumed` is how many bytes of `body`'s allocation sit before the payload
/// and are no longer needed. These are the rocket frame header and metadata
/// section. C++ uses `folly::IOBuf` headroom in `RpcTypes.cpp:addEnvelope` to
/// avoid paying a copy for every response.
pub(crate) fn prepend(
    mut body: BytesMut,
    consumed: usize,
    protocol: ProtocolID,
    message_type: MessageType,
    method_name: &str,
) -> Bytes {
    let envelope_len = encoded_len(protocol, method_name);
    if consumed >= envelope_len {
        let start = consumed - envelope_len;
        write_into(
            &mut body[start..consumed],
            protocol,
            message_type,
            method_name,
        );
        let _ = body.split_to(start);
        return body.freeze();
    }

    let payload = &body[consumed..];
    let mut out = BytesMut::with_capacity(envelope_len + payload.len());
    out.resize(envelope_len, 0);
    write_into(&mut out, protocol, message_type, method_name);
    out.put_slice(payload);
    out.freeze()
}

pub(crate) fn wrap(
    payload: &[u8],
    protocol: ProtocolID,
    message_type: MessageType,
    method_name: &str,
) -> Bytes {
    let envelope_len = encoded_len(protocol, method_name);
    let mut out = BytesMut::with_capacity(envelope_len + payload.len());
    out.resize(envelope_len, 0);
    write_into(&mut out, protocol, message_type, method_name);
    out.put_slice(payload);
    out.freeze()
}

/// Read back an `ApplicationException` the generated code serialized on its
/// own, with no envelope in front of it. That is how a sink item's undeclared
/// exception arrives: `SerializeExn::write_result` writes the bare struct and
/// returns before it reaches `write_struct_begin`.
///
/// A payload that will not decode still has to become an exception, because
/// the caller raised one and is owed one back; the bytes are simply not
/// readable, so that is reported in place of the message they should have held.
pub(crate) fn decode_application_exception(
    protocol: ProtocolID,
    payload: Bytes,
) -> fbthrift::ApplicationException {
    use fbthrift::Deserialize;

    let cursor = std::io::Cursor::new(payload);
    let decoded = match protocol {
        ProtocolID::CompactProtocol => fbthrift::ApplicationException::rs_thrift_read(
            &mut fbthrift::compact_protocol::CompactProtocolDeserializer::new(cursor),
        ),
        _ => fbthrift::ApplicationException::rs_thrift_read(
            &mut fbthrift::binary_protocol::BinaryProtocolDeserializer::new(cursor),
        ),
    };
    decoded.unwrap_or_else(|error| {
        fbthrift::ApplicationException::new(
            fbthrift::ApplicationExceptionErrorCode::Unknown,
            format!("could not read the exception the sink raised: {error:#}"),
        )
    })
}

pub(crate) fn encode_application_exception(
    protocol: ProtocolID,
    exception: &fbthrift::ApplicationException,
) -> Bytes {
    use fbthrift::Serialize;

    match protocol {
        ProtocolID::CompactProtocol => {
            fbthrift::serialize!(fbthrift::CompactProtocol<Bytes>, |p: &mut _| {
                exception.rs_thrift_write(p);
            })
        }
        _ => fbthrift::serialize!(fbthrift::BinaryProtocol<Bytes>, |p: &mut _| {
            exception.rs_thrift_write(p);
        }),
    }
}

/// `T_EXCEPTION` message a generated client expects when the transport turns a
/// response into a `TApplicationException`.
pub(crate) fn exception_message(
    protocol: ProtocolID,
    method_name: &str,
    exception: &fbthrift::ApplicationException,
) -> Bytes {
    use fbthrift::ProtocolWriter as _;
    use fbthrift::Serialize;

    match protocol {
        ProtocolID::CompactProtocol => {
            fbthrift::serialize!(fbthrift::CompactProtocol<Bytes>, |p: &mut _| {
                p.write_message_begin(method_name, MessageType::Exception, 0);
                exception.rs_thrift_write(p);
                p.write_message_end();
            })
        }
        _ => fbthrift::serialize!(fbthrift::BinaryProtocol<Bytes>, |p: &mut _| {
            p.write_message_begin(method_name, MessageType::Exception, 0);
            exception.rs_thrift_write(p);
            p.write_message_end();
        }),
    }
}

#[cfg(test)]
mod tests {
    use fbthrift::ApplicationException;
    use fbthrift::ApplicationExceptionErrorCode;
    use fbthrift::BinaryProtocol;
    use fbthrift::CompactProtocol;
    use fbthrift::Deserialize;
    use fbthrift::ProtocolWriter;

    use super::*;

    fn binary_message(name: &str, ty: MessageType, body: &[u8]) -> Bytes {
        let mut out = BytesMut::from(
            &fbthrift::serialize!(BinaryProtocol, |p: &mut _| p
                .write_message_begin(name, ty, 0))[..],
        );
        out.put_slice(body);
        out.freeze()
    }

    fn compact_message(name: &str, ty: MessageType, body: &[u8]) -> Bytes {
        let mut out = BytesMut::from(
            &fbthrift::serialize!(CompactProtocol, |p: &mut _| p
                .write_message_begin(name, ty, 0))[..],
        );
        out.put_slice(body);
        out.freeze()
    }

    #[test]
    fn parses_binary_envelope_written_by_fbthrift() {
        let msg = binary_message("MyService.doThing", MessageType::Call, b"args");
        let envelope = parse(&msg).expect("parse");
        assert_eq!(envelope.protocol, ProtocolID::BinaryProtocol);
        assert_eq!(envelope.message_type, MessageType::Call);
        assert_eq!(envelope.method_name, "MyService.doThing");
        assert_eq!(&msg[envelope.len..], b"args");
    }

    #[test]
    fn parses_compact_envelope_written_by_fbthrift() {
        let msg = compact_message("MyService.doThing", MessageType::Call, b"args");
        let envelope = parse(&msg).expect("parse");
        assert_eq!(envelope.protocol, ProtocolID::CompactProtocol);
        assert_eq!(envelope.message_type, MessageType::Call);
        assert_eq!(envelope.method_name, "MyService.doThing");
        assert_eq!(&msg[envelope.len..], b"args");
    }

    #[test]
    fn encoded_len_matches_fbthrift_for_both_protocols() {
        for name in ["a", "MyService.doThing", &"x".repeat(200)] {
            let binary = fbthrift::serialize!(BinaryProtocol, |p: &mut _| p.write_message_begin(
                name,
                MessageType::Reply,
                0
            ));
            assert_eq!(
                encoded_len(ProtocolID::BinaryProtocol, name),
                binary.len(),
                "binary {name}"
            );
            let compact = fbthrift::serialize!(CompactProtocol, |p: &mut _| p.write_message_begin(
                name,
                MessageType::Reply,
                0
            ));
            assert_eq!(
                encoded_len(ProtocolID::CompactProtocol, name),
                compact.len(),
                "compact {name}"
            );
        }
    }

    #[test]
    fn prepend_matches_fbthrift_bytes_in_place() {
        let name = "Svc.method";
        for protocol in [ProtocolID::BinaryProtocol, ProtocolID::CompactProtocol] {
            let mut frame = BytesMut::new();
            frame.put_slice(&[0xAA; 64]);
            frame.put_slice(b"response-body");
            let out = prepend(frame, 64, protocol, MessageType::Reply, name);

            let envelope = parse(&out).expect("parse");
            assert_eq!(envelope.protocol, protocol);
            assert_eq!(envelope.message_type, MessageType::Reply);
            assert_eq!(envelope.method_name, name);
            assert_eq!(&out[envelope.len..], b"response-body");
        }
    }

    #[test]
    fn prepend_falls_back_when_there_is_no_room() {
        let name = "Svc.method";
        let mut frame = BytesMut::new();
        frame.put_slice(&[0xAA; 2]);
        frame.put_slice(b"response-body");
        let out = prepend(
            frame,
            2,
            ProtocolID::BinaryProtocol,
            MessageType::Reply,
            name,
        );

        let expected = binary_message(name, MessageType::Reply, b"response-body");
        assert_eq!(out, expected);
    }

    #[test]
    fn prepend_is_byte_identical_to_fbthrift() {
        let name = "Svc.method";
        for (protocol, build) in [
            (
                ProtocolID::BinaryProtocol,
                binary_message as fn(&str, MessageType, &[u8]) -> Bytes,
            ),
            (ProtocolID::CompactProtocol, compact_message),
        ] {
            for message_type in [MessageType::Reply, MessageType::Exception] {
                let mut frame = BytesMut::new();
                frame.put_slice(&[0u8; 64]);
                frame.put_slice(b"body");
                assert_eq!(
                    prepend(frame, 64, protocol, message_type, name),
                    build(name, message_type, b"body"),
                    "{protocol:?} {message_type:?}"
                );
            }
        }
    }

    #[test]
    fn rejects_unknown_protocol_byte() {
        assert_eq!(
            parse(&[0x01, 0x02]),
            Err(ProtocolError::UnknownEnvelopeProtocol(0x01))
        );
    }

    #[test]
    fn rejects_truncated_envelope() {
        assert_eq!(parse(&[BINARY_MAGIC, 0x01]), Err(ProtocolError::Truncated));
        assert_eq!(parse(&[]), Err(ProtocolError::Truncated));
    }

    #[test]
    fn exception_message_round_trips_through_the_client_reader() {
        for protocol in [ProtocolID::BinaryProtocol, ProtocolID::CompactProtocol] {
            let exception = ApplicationException::new(
                ApplicationExceptionErrorCode::Loadshedding,
                "too busy".to_owned(),
            );
            let message = exception_message(protocol, "Svc.method", &exception);
            let envelope = parse(&message).expect("parse");
            assert_eq!(envelope.message_type, MessageType::Exception);
            assert_eq!(envelope.protocol, protocol);

            let body = message.slice(envelope.len..);
            let decoded = if protocol == ProtocolID::CompactProtocol {
                let mut de = fbthrift::compact_protocol::CompactProtocolDeserializer::new(
                    std::io::Cursor::new(body),
                );
                ApplicationException::rs_thrift_read(&mut de).expect("read")
            } else {
                let mut de = fbthrift::binary_protocol::BinaryProtocolDeserializer::new(
                    std::io::Cursor::new(body),
                );
                ApplicationException::rs_thrift_read(&mut de).expect("read")
            };
            assert_eq!(decoded, exception);
        }
    }

    #[test]
    fn wrap_and_prepend_agree() {
        let name = "Svc.method";
        let mut frame = BytesMut::new();
        frame.put_slice(&[0u8; 64]);
        frame.put_slice(b"body");
        assert_eq!(
            prepend(
                frame,
                64,
                ProtocolID::CompactProtocol,
                MessageType::Reply,
                name
            ),
            wrap(
                b"body",
                ProtocolID::CompactProtocol,
                MessageType::Reply,
                name
            )
        );
    }

    #[test]
    fn round_trips_long_method_names_through_compact_varints() {
        let name = "S.".to_owned() + &"m".repeat(1000);
        let mut frame = BytesMut::new();
        frame.put_slice(&[0u8; 2048]);
        frame.put_slice(b"body");
        let out = prepend(
            frame,
            2048,
            ProtocolID::CompactProtocol,
            MessageType::Reply,
            &name,
        );
        let envelope = parse(&out).expect("parse");
        assert_eq!(envelope.method_name, name);
        assert_eq!(&out[envelope.len..], b"body");
    }
}
