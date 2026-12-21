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

use std::collections::HashSet;
use std::fmt;

use bytes::BytesMut;
use fbthrift::compact_protocol::DeserializeSlice;
use rpc_metadata::ClientPushMetadata;
use rpc_metadata::RequestRpcMetadata;
use rpc_metadata::RequestSetupMetadata;
use rpc_metadata::ResponseRpcMetadata;
use rpc_metadata::ServerPushMetadata;
use rpc_metadata::StreamPayloadMetadata;
use thiserror::Error;

use crate::Framed;
use crate::Peek;
use crate::header;
use crate::hpack;
use crate::http2;
use crate::next_frame;
use crate::rocket;

const ROCKET_PROTOCOL_KEY: [u8; 4] =
    (rpc_metadata::consts::kRocketProtocolKey as u32).to_be_bytes();

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Sent,
    Received,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protocol {
    Rocket,
    Header,
    Http2,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Message,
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
    Data,
    Headers,
    Priority,
    RstStream,
    Settings,
    PushPromise,
    Ping,
    GoAway,
    WindowUpdate,
    Continuation,
    Unknown(u16),
    Truncated,
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Kind::Message => "MESSAGE",
            Kind::Setup => "SETUP",
            Kind::KeepAlive => "KEEPALIVE",
            Kind::RequestResponse => "REQUEST_RESPONSE",
            Kind::RequestFnf => "REQUEST_FNF",
            Kind::RequestStream => "REQUEST_STREAM",
            Kind::RequestChannel => "REQUEST_CHANNEL",
            Kind::RequestN => "REQUEST_N",
            Kind::Cancel => "CANCEL",
            Kind::Payload => "PAYLOAD",
            Kind::Error => "ERROR",
            Kind::MetadataPush => "METADATA_PUSH",
            Kind::Ext => "EXT",
            Kind::Data => "DATA",
            Kind::Headers => "HEADERS",
            Kind::Priority => "PRIORITY",
            Kind::RstStream => "RST_STREAM",
            Kind::Settings => "SETTINGS",
            Kind::PushPromise => "PUSH_PROMISE",
            Kind::Ping => "PING",
            Kind::GoAway => "GOAWAY",
            Kind::WindowUpdate => "WINDOW_UPDATE",
            Kind::Continuation => "CONTINUATION",
            Kind::Unknown(code) => return write!(f, "UNKNOWN({code:#x})"),
            Kind::Truncated => "TRUNCATED",
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum DecodeError {
    #[error(transparent)]
    Rocket(#[from] rocket::FrameError),
    #[error(transparent)]
    Header(#[from] header::FrameError),
    #[error(transparent)]
    Http2(#[from] http2::FrameError),
    #[error(transparent)]
    Hpack(#[from] hpack::Error),
    #[error("rocket metadata: {0}")]
    Metadata(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame<'a> {
    pub direction: Direction,
    pub protocol: Protocol,
    pub stream: u32,
    pub kind: Kind,
    pub headers: Result<Vec<(String, String)>, DecodeError>,
    pub payload: &'a [u8],
    pub body: &'a [u8],
}

pub trait ProtocolTap {
    fn frame(&mut self, frame: Frame<'_>);
}

impl<F: FnMut(Frame<'_>)> ProtocolTap for F {
    fn frame(&mut self, frame: Frame<'_>) {
        self(frame);
    }
}

pub struct Cutter<T> {
    sent: Side,
    received: Side,
    awaiting_first_response: HashSet<u32>,
    tap: T,
}

struct Side {
    protocol: Protocol,
    preface_left: usize,
    pending: BytesMut,
    hpack: hpack::Decoder,
    header_block: Vec<BytesMut>,
}

impl Side {
    fn decode_header_block(&mut self) -> Result<Vec<(String, String)>, DecodeError> {
        let fragments = self
            .header_block
            .iter()
            .map(|body| http2::parse(body)?.fragment())
            .collect::<Result<Vec<_>, _>>()?;
        Ok(self.hpack.decode(&fragments.concat())?)
    }
}

#[derive(Clone, Copy)]
enum Metadata {
    Absent,
    Setup,
    Request,
    FirstResponse,
    StreamPayload,
    ClientPush,
    ServerPush,
}

impl<T: ProtocolTap> Cutter<T> {
    pub fn new(protocol: Protocol, tap: T) -> Self {
        let side = |preface_left| Side {
            protocol,
            preface_left,
            pending: BytesMut::new(),
            hpack: hpack::Decoder::default(),
            header_block: Vec::new(),
        };
        Cutter {
            sent: side(match protocol {
                Protocol::Http2 => http2::PREFACE.len(),
                _ => 0,
            }),
            received: side(0),
            awaiting_first_response: HashSet::new(),
            tap,
        }
    }

    pub fn feed(&mut self, direction: Direction, bytes: &[u8]) {
        let side = self.side(direction);
        let preface = side.preface_left.min(bytes.len());
        side.preface_left -= preface;
        side.pending.extend_from_slice(&bytes[preface..]);
        loop {
            let side = self.side(direction);
            if side.protocol == Protocol::Header && header::peek(&side.pending) == Peek::NotThis {
                side.protocol = Protocol::Rocket;
            }
            let protocol = side.protocol;
            let peek = match protocol {
                Protocol::Rocket => rocket::peek,
                Protocol::Header => header::frame_len,
                Protocol::Http2 => http2::peek,
            };
            let Framed::Body(body) = next_frame(&mut side.pending, peek, u64::MAX) else {
                return;
            };
            match protocol {
                Protocol::Rocket => self.rocket(direction, &body),
                Protocol::Header => self.header(direction, &body),
                Protocol::Http2 => self.http2(direction, body),
            }
        }
    }

    fn side(&mut self, direction: Direction) -> &mut Side {
        match direction {
            Direction::Sent => &mut self.sent,
            Direction::Received => &mut self.received,
        }
    }

    fn rocket(&mut self, direction: Direction, body: &[u8]) {
        let frame = match rocket::parse(body) {
            Ok(view) => {
                let kind = rocket_kind(view.frame_type);
                Frame {
                    direction,
                    protocol: Protocol::Rocket,
                    stream: view.stream.0,
                    kind,
                    headers: rocket_headers(
                        self.metadata(direction, kind, view.stream.0),
                        &body[view.metadata_start..view.metadata_end],
                    ),
                    payload: &body[view.data_start..],
                    body,
                }
            }
            Err(error) => truncated(direction, Protocol::Rocket, body, error.into()),
        };
        self.tap.frame(frame);
    }

    fn metadata(&mut self, direction: Direction, kind: Kind, stream: u32) -> Metadata {
        match (kind, direction) {
            (Kind::Setup, _) => Metadata::Setup,
            (Kind::RequestFnf, _) => Metadata::Request,
            (Kind::RequestResponse | Kind::RequestStream | Kind::RequestChannel, _) => {
                self.awaiting_first_response.insert(stream);
                Metadata::Request
            }
            (Kind::Payload, Direction::Received)
                if self.awaiting_first_response.remove(&stream) =>
            {
                Metadata::FirstResponse
            }
            (Kind::Payload, _) => Metadata::StreamPayload,
            (Kind::MetadataPush, Direction::Sent) => Metadata::ClientPush,
            (Kind::MetadataPush, Direction::Received) => Metadata::ServerPush,
            (Kind::Error | Kind::Cancel, _) => {
                self.awaiting_first_response.remove(&stream);
                Metadata::Absent
            }
            _ => Metadata::Absent,
        }
    }

    fn header(&mut self, direction: Direction, body: &[u8]) {
        let frame = match header::FrameHead::read(body) {
            Ok(head) => Frame {
                direction,
                protocol: Protocol::Header,
                stream: head.seq_id,
                kind: Kind::Message,
                headers: header::parse(body)
                    .map(|view| {
                        view.headers
                            .iter()
                            .map(|info| (lossy(info.key), lossy(info.value)))
                            .collect()
                    })
                    .map_err(DecodeError::from),
                payload: &body[head.header_end..],
                body,
            },
            Err(error) => truncated(direction, Protocol::Header, body, error.into()),
        };
        self.tap.frame(frame);
    }

    fn http2(&mut self, direction: Direction, body: BytesMut) {
        let (kind, ends_headers) = http2::parse(&body).map_or((Kind::Truncated, false), |view| {
            (view.kind, view.ends_headers())
        });
        let side = self.side(direction);
        let continues = kind == Kind::Continuation && !side.header_block.is_empty();
        if !continues && !side.header_block.is_empty() {
            self.release_header_block(direction, Err(http2::FrameError::UnendedHeaderBlock.into()));
        }
        if continues || matches!(kind, Kind::Headers | Kind::PushPromise) {
            let side = self.side(direction);
            side.header_block.push(body);
            if ends_headers {
                let headers = side.decode_header_block();
                self.release_header_block(direction, headers);
            }
            return;
        }
        let headers = match kind {
            Kind::Continuation => Err(http2::FrameError::StrayContinuation.into()),
            _ => Ok(Vec::new()),
        };
        self.emit_http2(direction, &body, headers);
    }

    fn release_header_block(
        &mut self,
        direction: Direction,
        mut headers: Result<Vec<(String, String)>, DecodeError>,
    ) {
        for body in std::mem::take(&mut self.side(direction).header_block) {
            self.emit_http2(
                direction,
                &body,
                std::mem::replace(&mut headers, Ok(Vec::new())),
            );
        }
    }

    fn emit_http2(
        &mut self,
        direction: Direction,
        body: &[u8],
        headers: Result<Vec<(String, String)>, DecodeError>,
    ) {
        let frame = match http2::parse(body) {
            Ok(view) => {
                let (payload, headers) = match (view.kind, view.data()) {
                    (Kind::Data, Ok(data)) => (data, headers),
                    (Kind::Data, Err(error)) => (&[][..], Err(error.into())),
                    _ => (&[][..], headers),
                };
                Frame {
                    direction,
                    protocol: Protocol::Http2,
                    stream: view.stream,
                    kind: view.kind,
                    headers,
                    payload,
                    body,
                }
            }
            Err(error) => truncated(direction, Protocol::Http2, body, error.into()),
        };
        self.tap.frame(frame);
    }
}

fn truncated(
    direction: Direction,
    protocol: Protocol,
    body: &[u8],
    error: DecodeError,
) -> Frame<'_> {
    Frame {
        direction,
        protocol,
        stream: 0,
        kind: Kind::Truncated,
        headers: Err(error),
        payload: &[],
        body,
    }
}

fn rocket_kind(frame_type: rocket::FrameType) -> Kind {
    match frame_type {
        rocket::FrameType::Setup => Kind::Setup,
        rocket::FrameType::KeepAlive => Kind::KeepAlive,
        rocket::FrameType::RequestResponse => Kind::RequestResponse,
        rocket::FrameType::RequestFnf => Kind::RequestFnf,
        rocket::FrameType::RequestStream => Kind::RequestStream,
        rocket::FrameType::RequestChannel => Kind::RequestChannel,
        rocket::FrameType::RequestN => Kind::RequestN,
        rocket::FrameType::Cancel => Kind::Cancel,
        rocket::FrameType::Payload => Kind::Payload,
        rocket::FrameType::Error => Kind::Error,
        rocket::FrameType::MetadataPush => Kind::MetadataPush,
        rocket::FrameType::Ext => Kind::Ext,
        rocket::FrameType::Unknown(code) => Kind::Unknown(code),
    }
}

fn rocket_headers(metadata: Metadata, bytes: &[u8]) -> Result<Vec<(String, String)>, DecodeError> {
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    let other = match metadata {
        Metadata::Absent => None,
        Metadata::Setup => compact::<RequestSetupMetadata>(
            bytes
                .strip_prefix(ROCKET_PROTOCOL_KEY.as_slice())
                .unwrap_or(bytes),
        )?
        .clientMetadata
        .and_then(|client| client.otherMetadata),
        Metadata::Request => compact::<RequestRpcMetadata>(bytes)?.otherMetadata,
        Metadata::FirstResponse => compact::<ResponseRpcMetadata>(bytes)?.otherMetadata,
        Metadata::StreamPayload => compact::<StreamPayloadMetadata>(bytes)?.otherMetadata,
        Metadata::ClientPush => match compact::<ClientPushMetadata>(bytes)? {
            ClientPushMetadata::streamHeadersPush(push) => push
                .headersPayloadContent
                .and_then(|content| content.otherMetadata),
            ClientPushMetadata::transportMetadataPush(push) => push.transportMetadata,
            _ => None,
        },
        Metadata::ServerPush => match compact::<ServerPushMetadata>(bytes)? {
            ServerPushMetadata::streamHeadersPush(push) => push
                .headersPayloadContent
                .and_then(|content| content.otherMetadata),
            _ => None,
        },
    };
    Ok(other.into_iter().flatten().collect())
}

fn compact<M: DeserializeSlice>(metadata: &[u8]) -> Result<M, DecodeError> {
    fbthrift::compact_protocol::deserialize(metadata)
        .map_err(|error| DecodeError::Metadata(format!("{error:#}")))
}

fn lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use bytes::BufMut;
    use bytes::Bytes;
    use rpc_metadata::ClientMetadata;
    use rpc_metadata::SetupResponse;

    use super::*;
    use crate::rocket::Flags;
    use crate::rocket::FrameType;
    use crate::rocket::PayloadHead;
    use crate::rocket::StreamId;

    const DATA: u8 = 0x0;
    const HEADERS: u8 = 0x1;
    const SETTINGS: u8 = 0x4;
    const CONTINUATION: u8 = 0x9;
    const END_STREAM: u8 = 0x1;
    const END_HEADERS: u8 = 0x4;
    const PADDED: u8 = 0x8;
    const PRIORITY: u8 = 0x20;

    struct Seen {
        direction: Direction,
        protocol: Protocol,
        stream: u32,
        kind: Kind,
        headers: Result<Vec<(String, String)>, DecodeError>,
        payload: Vec<u8>,
        body: Vec<u8>,
    }

    type Facts = (
        Direction,
        Protocol,
        u32,
        Kind,
        Result<Vec<(String, String)>, DecodeError>,
    );

    fn cut<'a>(
        protocol: Protocol,
        pieces: impl IntoIterator<Item = (Direction, &'a [u8])>,
    ) -> Vec<Seen> {
        let mut seen = Vec::new();
        let mut cutter = Cutter::new(protocol, |frame: Frame<'_>| {
            seen.push(Seen {
                direction: frame.direction,
                protocol: frame.protocol,
                stream: frame.stream,
                kind: frame.kind,
                headers: frame.headers,
                payload: frame.payload.to_vec(),
                body: frame.body.to_vec(),
            });
        });
        for (direction, piece) in pieces {
            cutter.feed(direction, piece);
        }
        seen
    }

    fn facts(seen: &[Seen]) -> Vec<Facts> {
        seen.iter()
            .map(|frame| {
                (
                    frame.direction,
                    frame.protocol,
                    frame.stream,
                    frame.kind,
                    frame.headers.clone(),
                )
            })
            .collect()
    }

    fn payloads(seen: &[Seen]) -> Vec<&[u8]> {
        seen.iter().map(|frame| frame.payload.as_slice()).collect()
    }

    fn bodies(seen: &[Seen]) -> Vec<&[u8]> {
        seen.iter().map(|frame| frame.body.as_slice()).collect()
    }

    fn owned(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect()
    }

    fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        owned(pairs).into_iter().collect()
    }

    fn header_frame(seq_id: u32, info: &[(&str, &str)], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        header::put_head(
            &mut out,
            &header::HeadSpec {
                flags: header::FLAG_SUPPORT_OUT_OF_ORDER,
                seq_id,
                protocol: 2,
                transforms: &[],
                headers: &map(info),
                payload_len: payload.len(),
            },
        )
        .expect("the fixtures fit");
        out.extend_from_slice(payload);
        out
    }

    fn rocket_frame(stream: u32, frame_type: FrameType, metadata: &[u8], data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        rocket::put_payload_head(
            &mut out,
            &PayloadHead {
                stream: StreamId(stream),
                frame_type,
                flags: Flags::empty().next(true),
                initial_request_n: (frame_type == FrameType::RequestStream).then_some(1),
                metadata_len: metadata.len(),
                data_len: data.len(),
            },
        );
        out.extend_from_slice(metadata);
        out.extend_from_slice(data);
        out
    }

    fn request(pairs: &[(&str, &str)]) -> Bytes {
        fbthrift::compact_protocol::serialize(&RequestRpcMetadata {
            otherMetadata: Some(map(pairs)),
            ..Default::default()
        })
    }

    fn response(pairs: &[(&str, &str)]) -> Bytes {
        fbthrift::compact_protocol::serialize(&ResponseRpcMetadata {
            otherMetadata: Some(map(pairs)),
            ..Default::default()
        })
    }

    fn http2_frame(frame_type: u8, flags: u8, stream: u32, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.put_uint(payload.len() as u64, 3);
        out.put_u8(frame_type);
        out.put_u8(flags);
        out.put_u32(stream);
        out.put_slice(payload);
        out
    }

    #[test]
    fn a_rocket_payload_s_metadata_is_read_as_what_its_stream_was_sent() {
        let setup_metadata = [
            ROCKET_PROTOCOL_KEY.as_slice(),
            &fbthrift::compact_protocol::serialize(&RequestSetupMetadata {
                clientMetadata: Some(ClientMetadata {
                    otherMetadata: Some(map(&[("setup", "header")])),
                    ..Default::default()
                }),
                ..Default::default()
            }),
        ]
        .concat();
        let mut setup = Vec::new();
        rocket::put_setup_head(
            &mut setup,
            setup_metadata.len(),
            rocket::METADATA_MIME_COMPACT,
        );
        setup.extend_from_slice(&setup_metadata);
        let open = rocket_frame(
            1,
            FrameType::RequestStream,
            &request(&[("request", "stream")]),
            b"stream args",
        );
        let call = rocket_frame(
            3,
            FrameType::RequestResponse,
            &request(&[("request", "call")]),
            b"call args",
        );
        let push = fbthrift::compact_protocol::serialize(ServerPushMetadata::setupResponse(
            SetupResponse::default(),
        ));
        let mut pushed = Vec::new();
        rocket::put_metadata_push_head(&mut pushed, push.len());
        pushed.extend_from_slice(&push);
        let first = rocket_frame(
            1,
            FrameType::Payload,
            &response(&[("first", "response")]),
            b"first",
        );
        let reply = rocket_frame(
            3,
            FrameType::Payload,
            &response(&[("call", "reply")]),
            b"reply",
        );
        let chunk = rocket_frame(
            1,
            FrameType::Payload,
            &fbthrift::compact_protocol::serialize(&StreamPayloadMetadata {
                otherMetadata: Some(map(&[("stream", "chunk")])),
                ..Default::default()
            }),
            b"chunk",
        );

        let sent = [setup.as_slice(), &open, &call].concat();
        let received = [pushed.as_slice(), &first, &reply, &chunk].concat();
        let seen = cut(
            Protocol::Rocket,
            sent.chunks(5)
                .map(|piece| (Direction::Sent, piece))
                .chain([(Direction::Received, received.as_slice())]),
        );
        assert_eq!(
            facts(&seen),
            [
                (
                    Direction::Sent,
                    Protocol::Rocket,
                    0,
                    Kind::Setup,
                    Ok(owned(&[("setup", "header")]))
                ),
                (
                    Direction::Sent,
                    Protocol::Rocket,
                    1,
                    Kind::RequestStream,
                    Ok(owned(&[("request", "stream")]))
                ),
                (
                    Direction::Sent,
                    Protocol::Rocket,
                    3,
                    Kind::RequestResponse,
                    Ok(owned(&[("request", "call")]))
                ),
                (
                    Direction::Received,
                    Protocol::Rocket,
                    0,
                    Kind::MetadataPush,
                    Ok(Vec::new())
                ),
                (
                    Direction::Received,
                    Protocol::Rocket,
                    1,
                    Kind::Payload,
                    Ok(owned(&[("first", "response")]))
                ),
                (
                    Direction::Received,
                    Protocol::Rocket,
                    3,
                    Kind::Payload,
                    Ok(owned(&[("call", "reply")]))
                ),
                (
                    Direction::Received,
                    Protocol::Rocket,
                    1,
                    Kind::Payload,
                    Ok(owned(&[("stream", "chunk")]))
                ),
            ]
        );
        assert_eq!(
            payloads(&seen),
            [
                &b""[..],
                b"stream args",
                b"call args",
                b"",
                b"first",
                b"reply",
                b"chunk"
            ]
        );
        assert_eq!(
            bodies(&seen),
            [&setup, &open, &call, &pushed, &first, &reply, &chunk]
                .map(|frame| &frame[rocket::LENGTH_PREFIX_LEN..])
        );
    }

    #[test]
    fn a_header_direction_reads_rocket_from_its_first_frame_without_the_theader_magic() {
        let offer = header_frame(7, &[("upgrade", "offer")], b"upgradeToRocket");
        let mut setup = Vec::new();
        rocket::put_setup_head(&mut setup, 0, rocket::METADATA_MIME_COMPACT);
        let call = rocket_frame(
            1,
            FrameType::RequestResponse,
            &request(&[("after", "upgrade")]),
            b"call",
        );
        let accepted = header_frame(7, &[("upgrade", "accepted")], b"accepted");
        let reply = rocket_frame(
            1,
            FrameType::Payload,
            &response(&[("reply", "header")]),
            b"reply",
        );

        let sent = [offer.as_slice(), &setup, &call].concat();
        let received = [accepted.as_slice(), &reply].concat();
        let seen = cut(
            Protocol::Header,
            sent.chunks(5)
                .map(|piece| (Direction::Sent, piece))
                .chain([(Direction::Received, received.as_slice())]),
        );
        assert_eq!(
            facts(&seen),
            [
                (
                    Direction::Sent,
                    Protocol::Header,
                    7,
                    Kind::Message,
                    Ok(owned(&[("upgrade", "offer")]))
                ),
                (
                    Direction::Sent,
                    Protocol::Rocket,
                    0,
                    Kind::Setup,
                    Ok(Vec::new())
                ),
                (
                    Direction::Sent,
                    Protocol::Rocket,
                    1,
                    Kind::RequestResponse,
                    Ok(owned(&[("after", "upgrade")]))
                ),
                (
                    Direction::Received,
                    Protocol::Header,
                    7,
                    Kind::Message,
                    Ok(owned(&[("upgrade", "accepted")]))
                ),
                (
                    Direction::Received,
                    Protocol::Rocket,
                    1,
                    Kind::Payload,
                    Ok(owned(&[("reply", "header")]))
                ),
            ]
        );
        assert_eq!(
            payloads(&seen),
            [&b"upgradeToRocket"[..], b"", b"call", b"accepted", b"reply"]
        );
        assert_eq!(
            bodies(&seen),
            [
                &offer[header::LENGTH_PREFIX_LEN..],
                &setup[rocket::LENGTH_PREFIX_LEN..],
                &call[rocket::LENGTH_PREFIX_LEN..],
                &accepted[header::LENGTH_PREFIX_LEN..],
                &reply[rocket::LENGTH_PREFIX_LEN..],
            ]
        );
    }

    #[test]
    fn an_http2_header_block_is_joined_across_its_continuations_and_decoded_per_direction() {
        let request = [
            0x82, 0x86, 0x84, 0x41, 0x8c, 0xf1, 0xe3, 0xc2, 0xe5, 0xf2, 0x3a, 0x6b, 0xa0, 0xab,
            0x90, 0xf4, 0xff,
        ];
        let settings = http2_frame(SETTINGS, 0, 0, &[0, 0x4, 0, 0, 0xff, 0xff]);
        let headers_frame = http2_frame(
            HEADERS,
            PADDED | PRIORITY,
            1,
            &[&[3, 0, 0, 0, 0, 15], &request[..5], &[0, 0, 0]].concat(),
        );
        let middle = http2_frame(CONTINUATION, 0, 1, &request[5..11]);
        let last = http2_frame(CONTINUATION, END_HEADERS, 1, &request[11..]);
        let data = http2_frame(DATA, PADDED | END_STREAM, 1, b"\x02call\0\0");
        let again = http2_frame(
            HEADERS,
            END_HEADERS | END_STREAM,
            3,
            &[
                0x82, 0x86, 0x84, 0xbe, 0x58, 0x86, 0xa8, 0xeb, 0x10, 0x64, 0x9c, 0xbf,
            ],
        );
        let ack = http2_frame(SETTINGS, 0x1, 0, &[]);
        let status = http2_frame(
            HEADERS,
            END_HEADERS,
            1,
            &[
                0x88, 0x40, 0x03, b't', b'a', b'p', 0x04, b's', b'e', b'e', b'n',
            ],
        );
        let reply = http2_frame(DATA, END_STREAM, 1, b"reply");

        let sent = [
            http2::PREFACE.as_slice(),
            &settings,
            &headers_frame,
            &middle,
            &last,
            &data,
        ]
        .concat();
        let received = [ack.as_slice(), &status, &reply].concat();
        let seen = cut(
            Protocol::Http2,
            sent.chunks(5).map(|piece| (Direction::Sent, piece)).chain([
                (Direction::Received, received.as_slice()),
                (Direction::Sent, again.as_slice()),
            ]),
        );
        let authority = [
            (":method", "GET"),
            (":scheme", "http"),
            (":path", "/"),
            (":authority", "www.example.com"),
        ];
        assert_eq!(
            facts(&seen),
            [
                (
                    Direction::Sent,
                    Protocol::Http2,
                    0,
                    Kind::Settings,
                    Ok(Vec::new())
                ),
                (
                    Direction::Sent,
                    Protocol::Http2,
                    1,
                    Kind::Headers,
                    Ok(owned(&authority))
                ),
                (
                    Direction::Sent,
                    Protocol::Http2,
                    1,
                    Kind::Continuation,
                    Ok(Vec::new())
                ),
                (
                    Direction::Sent,
                    Protocol::Http2,
                    1,
                    Kind::Continuation,
                    Ok(Vec::new())
                ),
                (
                    Direction::Sent,
                    Protocol::Http2,
                    1,
                    Kind::Data,
                    Ok(Vec::new())
                ),
                (
                    Direction::Received,
                    Protocol::Http2,
                    0,
                    Kind::Settings,
                    Ok(Vec::new())
                ),
                (
                    Direction::Received,
                    Protocol::Http2,
                    1,
                    Kind::Headers,
                    Ok(owned(&[(":status", "200"), ("tap", "seen")]))
                ),
                (
                    Direction::Received,
                    Protocol::Http2,
                    1,
                    Kind::Data,
                    Ok(Vec::new())
                ),
                (
                    Direction::Sent,
                    Protocol::Http2,
                    3,
                    Kind::Headers,
                    Ok(owned(
                        &[authority.as_slice(), &[("cache-control", "no-cache")]].concat()
                    ))
                ),
            ]
        );
        assert_eq!(
            payloads(&seen),
            [&b""[..], b"", b"", b"", b"call", b"", b"", b"reply", b""]
        );
        assert_eq!(
            bodies(&seen),
            [
                &settings,
                &headers_frame,
                &middle,
                &last,
                &data,
                &ack,
                &status,
                &reply,
                &again
            ]
            .map(|frame| &frame[3..])
        );
    }

    #[test]
    fn a_frame_whose_headers_do_not_decode_still_reaches_the_tap_and_says_why() {
        let undecodable = rocket_frame(1, FrameType::RequestResponse, &[0x15], b"call");
        let short = [0, 0, 2, 0, 0];
        let mut cancel = Vec::new();
        rocket::put_cancel(&mut cancel, StreamId(1));
        let seen = cut(
            Protocol::Rocket,
            [(
                Direction::Sent,
                [undecodable.as_slice(), &short, &cancel]
                    .concat()
                    .as_slice(),
            )],
        );
        assert_eq!(
            seen.iter()
                .map(|frame| (frame.stream, frame.kind, frame.payload.as_slice()))
                .collect::<Vec<_>>(),
            [
                (1, Kind::RequestResponse, &b"call"[..]),
                (0, Kind::Truncated, b""),
                (1, Kind::Cancel, b"")
            ]
        );
        assert!(
            matches!(seen[0].headers, Err(DecodeError::Metadata(_))),
            "{:?}",
            seen[0].headers
        );
        assert_eq!(
            seen[1].headers,
            Err(DecodeError::Rocket(rocket::FrameError::Truncated))
        );
        assert_eq!(seen[2].headers, Ok(Vec::new()));

        let unknown_index = http2_frame(HEADERS, END_HEADERS, 1, &[0xbe]);
        let stray = http2_frame(CONTINUATION, END_HEADERS, 1, &[0x82]);
        let unended = http2_frame(HEADERS, 0, 3, &[0x82]);
        let overpadded = http2_frame(DATA, PADDED, 3, &[9, b'x']);
        let seen = cut(
            Protocol::Http2,
            [(
                Direction::Received,
                [unknown_index.as_slice(), &stray, &unended, &overpadded]
                    .concat()
                    .as_slice(),
            )],
        );
        assert_eq!(
            facts(&seen),
            [
                (
                    Direction::Received,
                    Protocol::Http2,
                    1,
                    Kind::Headers,
                    Err(DecodeError::Hpack(hpack::Error::Index(62)))
                ),
                (
                    Direction::Received,
                    Protocol::Http2,
                    1,
                    Kind::Continuation,
                    Err(DecodeError::Http2(http2::FrameError::StrayContinuation))
                ),
                (
                    Direction::Received,
                    Protocol::Http2,
                    3,
                    Kind::Headers,
                    Err(DecodeError::Http2(http2::FrameError::UnendedHeaderBlock))
                ),
                (
                    Direction::Received,
                    Protocol::Http2,
                    3,
                    Kind::Data,
                    Err(DecodeError::Http2(http2::FrameError::Truncated))
                ),
            ]
        );
    }

    #[test]
    fn a_frame_type_prints_as_its_protocol_names_it() {
        let rocket_names: Vec<_> = (0x1..=0xc)
            .chain([0x3f])
            .map(|code| {
                rocket_kind(FrameType::from_code(code).unwrap_or(FrameType::Unknown(code)))
                    .to_string()
            })
            .collect();
        assert_eq!(
            rocket_names,
            [
                "SETUP",
                "UNKNOWN(0x2)",
                "KEEPALIVE",
                "REQUEST_RESPONSE",
                "REQUEST_FNF",
                "REQUEST_STREAM",
                "REQUEST_CHANNEL",
                "REQUEST_N",
                "CANCEL",
                "PAYLOAD",
                "ERROR",
                "METADATA_PUSH",
                "EXT",
            ]
        );
        let http2_names: Vec<_> = (0x0..=0x9)
            .map(|code| {
                http2::parse(&[code, 0, 0, 0, 0, 0])
                    .expect("a whole head")
                    .kind
                    .to_string()
            })
            .collect();
        assert_eq!(
            http2_names,
            [
                "DATA",
                "HEADERS",
                "PRIORITY",
                "RST_STREAM",
                "SETTINGS",
                "PUSH_PROMISE",
                "PING",
                "GOAWAY",
                "WINDOW_UPDATE",
                "CONTINUATION",
            ]
        );
    }
}
