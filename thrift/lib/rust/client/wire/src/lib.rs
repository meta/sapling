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

//! Rocket and `THeader` frames, mirroring C++. Views and offsets over `&[u8]`
//! one way, writes into [`bytes::BufMut`] the other.
//!
//! Reading is lenient and reads either direction. The checks C++'s client
//! makes on what it reads are functions of their own (`parse_strict`,
//! [`rocket::FrameType::from_code`], [`rocket::Flags::from_wire`]).

#![deny(warnings)]

pub mod header;
pub mod hpack;
pub mod http2;
pub mod rocket;
pub mod tap;

use bytes::Buf;
use bytes::BytesMut;

/// What the front of a buffer says about the frame it starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Peek {
    /// Too few bytes to tell.
    More,
    /// A frame of `total` bytes in all, its body after a `prefix`-byte length.
    /// It is all there once the buffer holds `total` bytes.
    Need { prefix: usize, total: u64 },
    /// These bytes cannot start a frame of this protocol.
    NotThis,
}

/// The front of a read buffer, for a transport that frames its own bytes.
pub enum Framed {
    /// A whole frame, its length prefix taken off.
    Body(BytesMut),
    /// The frame is still arriving.
    Partial,
    /// The length claims more than this client takes.
    Oversized(u64),
}

/// Takes the whole frame at the front of `buf` off it, reading its length with
/// `peek`. A frame over `max_len` is not waited for.
pub fn next_frame(buf: &mut BytesMut, peek: fn(&[u8]) -> Peek, max_len: u64) -> Framed {
    let Peek::Need { prefix, total } = peek(buf) else {
        return Framed::Partial;
    };
    let len = total - prefix as u64;
    if len > max_len {
        return Framed::Oversized(len);
    }
    match usize::try_from(total) {
        Ok(total) if buf.len() >= total => {
            let mut body = buf.split_to(total);
            body.advance(prefix);
            Framed::Body(body)
        }
        _ => Framed::Partial,
    }
}

/// The bytes still to come of the frame at the front of `buf`: `None` until its
/// length is in, and for a frame [`next_frame`] would not wait for.
pub fn still_wanted(buf: &[u8], peek: fn(&[u8]) -> Peek, max_len: u64) -> Option<usize> {
    let Peek::Need { prefix, total } = peek(buf) else {
        return None;
    };
    if total - prefix as u64 > max_len {
        return None;
    }
    usize::try_from(total)
        .ok()
        .map(|total| total.saturating_sub(buf.len()))
}
