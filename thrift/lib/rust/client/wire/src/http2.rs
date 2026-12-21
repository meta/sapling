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

use thiserror::Error;

use crate::Peek;
use crate::tap::Kind;

pub(crate) const PREFACE: &[u8; 24] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";
const LENGTH_PREFIX_LEN: usize = 3;
const FRAME_HEADER_LEN: usize = 6;
const PRIORITY_LEN: usize = 5;
const PROMISED_STREAM_LEN: usize = 4;
const END_HEADERS: u8 = 0x4;
const PADDED: u8 = 0x8;
const PRIORITY: u8 = 0x20;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub enum FrameError {
    #[error("frame truncated")]
    Truncated,
    #[error("another frame came before the header block's END_HEADERS")]
    UnendedHeaderBlock,
    #[error("CONTINUATION outside a header block")]
    StrayContinuation,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FrameView<'a> {
    pub(crate) kind: Kind,
    pub(crate) stream: u32,
    flags: u8,
    payload: &'a [u8],
}

pub(crate) fn peek(buf: &[u8]) -> Peek {
    match *buf {
        [high, middle, low, ..] => Peek::Need {
            prefix: LENGTH_PREFIX_LEN,
            total: (LENGTH_PREFIX_LEN
                + FRAME_HEADER_LEN
                + (usize::from(high) << 16 | usize::from(middle) << 8 | usize::from(low)))
                as u64,
        },
        _ => Peek::More,
    }
}

pub(crate) fn parse(body: &[u8]) -> Result<FrameView<'_>, FrameError> {
    let (&[kind, flags, stream @ ..], payload) = body
        .split_first_chunk::<FRAME_HEADER_LEN>()
        .ok_or(FrameError::Truncated)?;
    Ok(FrameView {
        kind: kind_of(kind),
        stream: u32::from_be_bytes(stream) & (u32::MAX >> 1),
        flags,
        payload,
    })
}

impl<'a> FrameView<'a> {
    pub(crate) fn ends_headers(self) -> bool {
        self.flags & END_HEADERS != 0
    }

    pub(crate) fn data(self) -> Result<&'a [u8], FrameError> {
        unpad(self.flags, self.payload)
    }

    pub(crate) fn fragment(self) -> Result<&'a [u8], FrameError> {
        let skip = match self.kind {
            Kind::Continuation => return Ok(self.payload),
            Kind::Headers if self.flags & PRIORITY != 0 => PRIORITY_LEN,
            Kind::PushPromise => PROMISED_STREAM_LEN,
            _ => 0,
        };
        unpad(self.flags, self.payload)?
            .get(skip..)
            .ok_or(FrameError::Truncated)
    }
}

fn unpad(flags: u8, payload: &[u8]) -> Result<&[u8], FrameError> {
    if flags & PADDED == 0 {
        return Ok(payload);
    }
    let (&padding, rest) = payload.split_first().ok_or(FrameError::Truncated)?;
    rest.len()
        .checked_sub(usize::from(padding))
        .map(|len| &rest[..len])
        .ok_or(FrameError::Truncated)
}

fn kind_of(code: u8) -> Kind {
    match code {
        0x0 => Kind::Data,
        0x1 => Kind::Headers,
        0x2 => Kind::Priority,
        0x3 => Kind::RstStream,
        0x4 => Kind::Settings,
        0x5 => Kind::PushPromise,
        0x6 => Kind::Ping,
        0x7 => Kind::GoAway,
        0x8 => Kind::WindowUpdate,
        0x9 => Kind::Continuation,
        other => Kind::Unknown(u16::from(other)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_reads_its_type_flags_and_stream_without_the_reserved_bit_after_its_length() {
        let frame = [0, 0, 3, 0x1, 0x5, 0x80, 0, 0, 3, b'a', b'b', b'c'];
        assert_eq!(peek(&frame[..2]), Peek::More);
        assert_eq!(
            peek(&frame),
            Peek::Need {
                prefix: 3,
                total: 12
            }
        );
        let body = &frame[LENGTH_PREFIX_LEN..];
        assert_eq!(
            parse(&body[..FRAME_HEADER_LEN - 1]),
            Err(FrameError::Truncated)
        );
        let view = parse(body).expect("a whole head");
        assert_eq!(
            (view.kind, view.stream, view.ends_headers(), view.fragment()),
            (Kind::Headers, 3, true, Ok(&b"abc"[..]))
        );
        assert_eq!(
            parse(&[0x10, 0, 0, 0, 0, 0]).map(|view| view.kind),
            Ok(Kind::Unknown(0x10))
        );
    }

    #[test]
    fn padding_past_the_payload_is_truncated() {
        assert_eq!(
            parse(&[0x0, PADDED, 0, 0, 0, 1, 2, b'x']).and_then(FrameView::data),
            Err(FrameError::Truncated)
        );
        assert_eq!(
            parse(&[0x0, PADDED, 0, 0, 0, 1, 1, b'x']).and_then(FrameView::data),
            Ok(&b""[..])
        );
    }
}
