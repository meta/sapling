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

use std::io::Cursor;

use bytes::Buf;
use bytes::Bytes;
use bytes::BytesMut;
use fbthrift::Deserialize;
use fbthrift::compact_protocol::CompactProtocol;
use fbthrift::compact_protocol::CompactProtocolDeserializer;
use http::HeaderMap;
use rpc_metadata::HeadersPayloadContent;
use rpc_metadata::StreamPayloadMetadata;
use rpc_metadata::StreamRpcError;

use crate::error::CorruptedStream;
use crate::error::ThriftError;

/// mirrors `kHeader`
const STREAM_HEADER: &str = "thrift-stream";
/// mirrors `kVersion`
const STREAM_VERSION: &[u8] = b"1";
/// mirrors `HTTP_HEADER_RPCKIND`
pub(crate) const RPCKIND_HEADER: &str = "rpckind";

const LENGTH_LEN: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FrameType {
    FirstResponse,
    Payload,
    Complete,
    Error,
    RpcError,
    Headers,
    Unknown(u8),
}

impl From<u8> for FrameType {
    fn from(byte: u8) -> Self {
        match byte {
            1 => FrameType::FirstResponse,
            2 => FrameType::Payload,
            3 => FrameType::Complete,
            4 => FrameType::Error,
            5 => FrameType::RpcError,
            6 => FrameType::Headers,
            other => FrameType::Unknown(other),
        }
    }
}

impl FrameType {
    /// `isTerminal`
    pub(crate) fn terminal(self) -> bool {
        matches!(
            self,
            FrameType::Complete | FrameType::Error | FrameType::RpcError
        )
    }
}

pub(crate) struct Frame {
    pub(crate) kind: FrameType,
    pub(crate) body: Bytes,
}

/// `getSingleOrEmpty` takes a repeated header for none (`HTTPStreamCallback.cpp:93-95`)
pub(crate) fn streams(headers: &HeaderMap) -> bool {
    let mut values = headers.get_all(STREAM_HEADER).iter();
    matches!(
        (values.next(), values.next()),
        (Some(value), None) if value.as_bytes() == STREAM_VERSION
    )
}

/// `popFrame`
pub(crate) fn pop_frame(buffer: &mut BytesMut) -> Result<Option<Frame>, CorruptedStream> {
    let Some(mut prefix) = buffer.get(..LENGTH_LEN) else {
        return Ok(None);
    };
    let length = prefix.get_u32() as usize;
    if length == 0 {
        return Err(CorruptedStream::EmptyFrame);
    }
    if buffer.len() - LENGTH_LEN < length {
        return Ok(None);
    }
    buffer.advance(LENGTH_LEN);
    let kind = FrameType::from(buffer.get_u8());
    Ok(Some(Frame {
        kind,
        body: buffer.split_to(length - 1).freeze(),
    }))
}

/// `decodePayload`
pub(crate) fn decode_payload(body: Bytes) -> Result<(StreamPayloadMetadata, Bytes), ThriftError> {
    decode_front(body)
}

/// `decodeHeaders`
pub(crate) fn decode_headers(body: Bytes) -> Result<HeadersPayloadContent, ThriftError> {
    decode_front(body).map(|(headers, _)| headers)
}

/// `GeneratedCodeHelper.h:1675-1679`
pub(crate) fn decode_rpc_error(body: Bytes) -> Result<StreamRpcError, ThriftError> {
    decode_front(body).map(|(error, _)| error)
}

/// C++ reads a compact struct up to its stop field and never checks what follows
/// (`HTTPStreamFraming.cpp:109-120`)
fn decode_front<T>(body: Bytes) -> Result<(T, Bytes), ThriftError>
where
    T: Deserialize<CompactProtocolDeserializer<Cursor<Bytes>>>,
{
    let mut de = CompactProtocolDeserializer::new(Cursor::new(body));
    let value = T::rs_thrift_read(&mut de)
        .map_err(|error| ThriftError::Protocol(format!("bad compact stream frame: {error:#}")))?;
    let rest = <CompactProtocol<Bytes> as fbthrift::Protocol>::into_buffer(de);
    let consumed = rest.position() as usize;
    Ok((value, rest.into_inner().slice(consumed..)))
}
