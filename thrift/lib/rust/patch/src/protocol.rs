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

//! Thrift Compact and Binary protocol codecs for [`ProtocolObject`] and [`ProtocolValue`].

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use crate::PatchError;
use crate::value::OrderedF32;
use crate::value::OrderedF64;
use crate::value::ProtocolList;
use crate::value::ProtocolMap;
use crate::value::ProtocolObject;
use crate::value::ProtocolSet;
use crate::value::ProtocolValue;
use crate::value::TType;

/// Maximum nesting depth allowed when decoding Thrift structures/containers.
const MAX_DECODE_DEPTH: usize = 128;

/// Maximum initial element pre-allocation for untrusted wire containers to prevent
/// multiplicative memory amplification on nested hostile inputs.
const MAX_PREALLOC_ELEMENTS: usize = 1024;

/// Wire protocol supported by SafePatch envelopes and serialized apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Protocol {
    /// Thrift Compact Protocol (v2, big-endian float/double).
    Compact,
    /// Thrift Binary Protocol.
    Binary,
}

/// Encodes a [`ProtocolObject`] using Compact Protocol.
pub fn encode_compact_object(obj: &ProtocolObject) -> Vec<u8> {
    let mut out = Vec::with_capacity(64);
    write_compact_object(obj, &mut out);
    out
}

/// Decodes a [`ProtocolObject`] from Compact Protocol bytes, rejecting trailing data.
pub fn decode_compact_object(bytes: &[u8]) -> Result<ProtocolObject, PatchError> {
    let mut cursor = Cursor::new(bytes);
    let obj = read_compact_object(&mut cursor, 0)?;
    if !cursor.is_at_end() {
        return Err(PatchError::TrailingData {
            remaining: cursor.remaining(),
        });
    }
    Ok(obj)
}

/// Encodes a [`ProtocolObject`] using Binary Protocol.
pub fn encode_binary_object(obj: &ProtocolObject) -> Vec<u8> {
    let mut out = Vec::with_capacity(64);
    write_binary_object(obj, &mut out);
    out
}

/// Decodes a [`ProtocolObject`] from Binary Protocol bytes, rejecting trailing data.
pub fn decode_binary_object(bytes: &[u8]) -> Result<ProtocolObject, PatchError> {
    let mut cursor = Cursor::new(bytes);
    let obj = read_binary_object(&mut cursor, 0)?;
    if !cursor.is_at_end() {
        return Err(PatchError::TrailingData {
            remaining: cursor.remaining(),
        });
    }
    Ok(obj)
}

/// Encodes a [`ProtocolObject`] in the requested [`Protocol`].
pub fn encode_object(protocol: Protocol, obj: &ProtocolObject) -> Vec<u8> {
    match protocol {
        Protocol::Compact => encode_compact_object(obj),
        Protocol::Binary => encode_binary_object(obj),
    }
}

/// Decodes a [`ProtocolObject`] in the requested [`Protocol`], rejecting trailing data.
pub fn decode_object(protocol: Protocol, bytes: &[u8]) -> Result<ProtocolObject, PatchError> {
    match protocol {
        Protocol::Compact => decode_compact_object(bytes),
        Protocol::Binary => decode_binary_object(bytes),
    }
}

/// Encodes a single standalone [`ProtocolValue`] in Compact Protocol (used for Any payloads).
pub fn encode_compact_value(value: &ProtocolValue) -> Vec<u8> {
    let mut out = Vec::with_capacity(32);
    write_compact_value(value, &mut out);
    out
}

/// Decodes a standalone [`ProtocolValue`] of known `ttype` from Compact Protocol bytes.
pub fn decode_compact_value(ttype: TType, bytes: &[u8]) -> Result<ProtocolValue, PatchError> {
    let mut cursor = Cursor::new(bytes);
    let val = read_compact_value(&mut cursor, ttype, 0)?;
    if !cursor.is_at_end() {
        return Err(PatchError::TrailingData {
            remaining: cursor.remaining(),
        });
    }
    Ok(val)
}

/// Encodes a single standalone [`ProtocolValue`] in Binary Protocol.
pub fn encode_binary_value(value: &ProtocolValue) -> Vec<u8> {
    let mut out = Vec::with_capacity(32);
    write_binary_value(value, &mut out);
    out
}

/// Decodes a standalone [`ProtocolValue`] of known `ttype` from Binary Protocol bytes.
pub fn decode_binary_value(ttype: TType, bytes: &[u8]) -> Result<ProtocolValue, PatchError> {
    let mut cursor = Cursor::new(bytes);
    let val = read_binary_value(&mut cursor, ttype, 0)?;
    if !cursor.is_at_end() {
        return Err(PatchError::TrailingData {
            remaining: cursor.remaining(),
        });
    }
    Ok(val)
}

// ---------------------------------------------------------------------------
// Public Direct Streaming Compact Writer & Reader
// ---------------------------------------------------------------------------

/// Direct zero-intermediate-allocation Thrift Compact Protocol v2 writer.
#[derive(Debug, Default)]
pub struct CompactWriter {
    buf: Vec<u8>,
    last_field_id: i16,
}

impl CompactWriter {
    /// Creates a writer with default initial capacity.
    #[inline]
    pub fn new() -> Self {
        Self::with_capacity(64)
    }

    /// Creates a writer pre-allocated for `capacity` bytes.
    #[inline]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            buf: Vec::with_capacity(capacity),
            last_field_id: 0,
        }
    }

    /// Creates a writer appending into an existing byte buffer (preserving its capacity).
    #[inline]
    pub fn from_vec(buf: Vec<u8>) -> Self {
        Self {
            buf,
            last_field_id: 0,
        }
    }

    /// Returns the number of bytes currently buffered.
    #[inline]
    pub fn len(&self) -> usize {
        self.buf.len()
    }

    /// Returns `true` if no bytes have been written.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// Returns the current last-written field ID in the active struct frame.
    #[inline]
    pub fn last_field_id(&self) -> i16 {
        self.last_field_id
    }

    /// Updates the active struct frame's last-written field ID (used when borrowing
    /// raw untouched field runs directly from an input slice).
    #[inline]
    pub fn set_last_field_id(&mut self, field_id: i16) {
        self.last_field_id = field_id;
    }

    /// Returns the buffered bytes as a slice.
    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        &self.buf
    }

    /// Consumes the writer and returns the encoded Compact bytes.
    #[inline]
    pub fn into_bytes(self) -> Vec<u8> {
        self.buf
    }

    /// Begins a Thrift struct, returning the saved outer `last_field_id`.
    #[inline]
    pub fn begin_struct(&mut self) -> i16 {
        let saved = self.last_field_id;
        self.last_field_id = 0;
        saved
    }

    /// Ends a Thrift struct by emitting `CT_STOP` and restoring `saved_last_field_id`.
    #[inline]
    pub fn end_struct(&mut self, saved_last_field_id: i16) {
        self.buf.push(CT_STOP);
        self.last_field_id = saved_last_field_id;
    }

    /// Writes a struct field header for a non-bool value of type `ttype`.
    #[inline]
    pub fn write_field_header(&mut self, field_id: i16, ttype: TType) {
        write_compact_field_header(
            &mut self.last_field_id,
            field_id,
            ttype_to_compact(ttype),
            &mut self.buf,
        );
    }

    /// Writes a struct `bool` field (value folded directly into the compact header byte).
    #[inline]
    pub fn write_bool_field(&mut self, field_id: i16, value: bool) {
        let ctype = if value { CT_BOOL_TRUE } else { CT_BOOL_FALSE };
        write_compact_field_header(&mut self.last_field_id, field_id, ctype, &mut self.buf);
    }

    /// Writes a standalone/container `bool` value.
    #[inline]
    pub fn write_bool(&mut self, value: bool) {
        self.buf
            .push(if value { CT_BOOL_TRUE } else { CT_BOOL_FALSE });
    }

    /// Writes a signed 8-bit integer.
    #[inline]
    pub fn write_byte(&mut self, value: i8) {
        self.buf.push(value as u8);
    }

    /// Writes a zigzag-encoded `i16`.
    #[inline]
    pub fn write_i16(&mut self, value: i16) {
        write_zigzag_i64(i64::from(value), &mut self.buf);
    }

    /// Writes a zigzag-encoded `i32`.
    #[inline]
    pub fn write_i32(&mut self, value: i32) {
        write_zigzag_i64(i64::from(value), &mut self.buf);
    }

    /// Writes a zigzag-encoded `i64`.
    #[inline]
    pub fn write_i64(&mut self, value: i64) {
        write_zigzag_i64(value, &mut self.buf);
    }

    /// Writes a big-endian IEEE-754 `f32`.
    #[inline]
    pub fn write_f32(&mut self, value: f32) {
        self.buf.extend_from_slice(&value.to_bits().to_be_bytes());
    }

    /// Writes a big-endian IEEE-754 `f64`.
    #[inline]
    pub fn write_f64(&mut self, value: f64) {
        self.buf.extend_from_slice(&value.to_bits().to_be_bytes());
    }

    /// Writes a length-prefixed binary byte slice.
    #[inline]
    pub fn write_binary(&mut self, bytes: &[u8]) {
        write_varint_u64(bytes.len() as u64, &mut self.buf);
        self.buf.extend_from_slice(bytes);
    }

    /// Writes a length-prefixed binary payload concatenated from multiple slices without
    /// allocating an intermediate buffer.
    #[inline]
    pub fn write_binary_parts(&mut self, parts: &[&[u8]]) {
        let total: usize = parts.iter().map(|p| p.len()).sum();
        write_varint_u64(total as u64, &mut self.buf);
        for part in parts {
            self.buf.extend_from_slice(part);
        }
    }

    /// Writes a length-prefixed UTF-8 string slice.
    #[inline]
    pub fn write_str(&mut self, s: &str) {
        self.write_binary(s.as_bytes());
    }

    /// Writes a Compact list or set header (`elem_type`, `len`).
    #[inline]
    pub fn write_sequence_header(&mut self, elem_type: TType, len: usize) {
        write_compact_sequence_header(elem_type, len, &mut self.buf);
    }

    /// Writes a Compact map header (`key_type`, `value_type`, `len`).
    #[inline]
    pub fn write_map_header(&mut self, key_type: TType, value_type: TType, len: usize) {
        if len == 0 {
            self.buf.push(0);
        } else {
            write_varint_u64(len as u64, &mut self.buf);
            self.buf
                .push((ttype_to_compact(key_type) << 4) | ttype_to_compact(value_type));
        }
    }

    /// Appends pre-encoded Compact bytes verbatim.
    #[inline]
    pub fn write_raw_bytes(&mut self, raw: &[u8]) {
        self.buf.extend_from_slice(raw);
    }

    /// Encodes a schema-less [`ProtocolObject`].
    #[inline]
    pub fn write_protocol_object(&mut self, obj: &ProtocolObject) {
        write_compact_object(obj, &mut self.buf);
    }

    /// Encodes a schema-less [`ProtocolValue`].
    #[inline]
    pub fn write_protocol_value(&mut self, val: &ProtocolValue) {
        write_compact_value(val, &mut self.buf);
    }
}

/// Direct zero-intermediate-allocation Thrift Compact Protocol v2 reader.
pub struct CompactReader<'a> {
    cursor: Cursor<'a>,
    last_field_id: i16,
    depth: usize,
}

impl<'a> CompactReader<'a> {
    /// Creates a reader positioned at the start of `bytes`.
    #[inline]
    pub fn new(bytes: &'a [u8]) -> Self {
        Self {
            cursor: Cursor::new(bytes),
            last_field_id: 0,
            depth: 0,
        }
    }

    /// Returns `true` if all input bytes have been consumed.
    #[inline]
    pub fn is_at_end(&self) -> bool {
        self.cursor.is_at_end()
    }

    /// Returns the current byte offset within the input slice.
    #[inline]
    pub fn position(&self) -> usize {
        self.cursor.pos
    }

    /// Returns the underlying input byte slice.
    #[inline]
    pub fn input_bytes(&self) -> &'a [u8] {
        self.cursor.bytes
    }

    /// Returns the last field ID decoded in the active struct frame.
    #[inline]
    pub fn last_field_id(&self) -> i16 {
        self.last_field_id
    }

    /// Zero-allocation pre-scan checking whether a Compact-encoded struct contains `target_id`.
    #[inline]
    pub fn struct_has_field(bytes: &[u8], target_id: i16) -> Result<bool, PatchError> {
        compact_struct_has_field(bytes, target_id)
    }

    /// Returns an error if any trailing bytes remain unread.
    #[inline(always)]
    pub fn ensure_eof(&self) -> Result<(), PatchError> {
        if !self.cursor.is_at_end() {
            return Err(err_trailing_data(self.cursor.remaining()));
        }
        Ok(())
    }

    /// Begins reading a Thrift struct, checking depth limit and returning saved `last_field_id`.
    #[inline(always)]
    pub fn begin_struct(&mut self) -> Result<i16, PatchError> {
        if self.depth >= MAX_DECODE_DEPTH {
            return Err(err_nesting_limit());
        }
        self.depth += 1;
        let saved = self.last_field_id;
        self.last_field_id = 0;
        Ok(saved)
    }

    /// Ends reading a Thrift struct, restoring `saved_last_field_id`.
    #[inline(always)]
    pub fn end_struct(&mut self, saved_last_field_id: i16) {
        self.depth = self.depth.saturating_sub(1);
        self.last_field_id = saved_last_field_id;
    }

    /// Reads the next struct field header, returning `Ok(None)` at `CT_STOP`,
    /// or `Ok(Some((field_id, ttype, bool_val)))`.
    #[inline(always)]
    pub fn read_field_begin(&mut self) -> Result<Option<(i16, TType, Option<bool>)>, PatchError> {
        let Some(&header) = self.cursor.bytes.get(self.cursor.pos) else {
            return Err(err_unexpected_eof(1));
        };
        self.cursor.pos += 1;
        if header == CT_STOP {
            return Ok(None);
        }
        let ctype = header & 0x0f;
        if ctype == CT_STOP {
            return Err(err_invalid_wire_type(0));
        }
        let delta = (header >> 4) & 0x0f;
        let field_id = if delta != 0 {
            let Some(next_id) = self.last_field_id.checked_add(i16::from(delta)) else {
                return Err(err_malformed("compact field id delta overflow"));
            };
            next_id
        } else {
            self.read_field_id_absolute()?
        };
        self.last_field_id = field_id;
        match ctype {
            CT_BOOL_TRUE => Ok(Some((field_id, TType::Bool, Some(true)))),
            CT_BOOL_FALSE => Ok(Some((field_id, TType::Bool, Some(false)))),
            other => match compact_to_ttype_fast(other) {
                Ok(tt) => Ok(Some((field_id, tt, None))),
                Err(e) => Err(e.into_patch_error()),
            },
        }
    }

    #[cold]
    #[inline(never)]
    fn read_field_id_absolute(&mut self) -> Result<i16, PatchError> {
        self.cursor
            .read_zigzag_i16_fast()
            .map_err(WireErr::into_patch_error)
    }

    /// Reads a standalone/container `bool` value.
    #[inline]
    pub fn read_bool(&mut self) -> Result<bool, PatchError> {
        Ok(self.cursor.read_u8()? == CT_BOOL_TRUE)
    }

    /// Reads a signed 8-bit integer.
    #[inline]
    pub fn read_byte(&mut self) -> Result<i8, PatchError> {
        Ok(self.cursor.read_u8()? as i8)
    }

    /// Reads a zigzag-encoded `i16`.
    #[inline]
    pub fn read_i16(&mut self) -> Result<i16, PatchError> {
        self.cursor
            .read_zigzag_i16_fast()
            .map_err(WireErr::into_patch_error)
    }

    /// Reads a zigzag-encoded `i32`.
    #[inline]
    pub fn read_i32(&mut self) -> Result<i32, PatchError> {
        self.cursor
            .read_zigzag_i32_fast()
            .map_err(WireErr::into_patch_error)
    }

    /// Reads a zigzag-encoded `i64`.
    #[inline]
    pub fn read_i64(&mut self) -> Result<i64, PatchError> {
        self.cursor
            .read_zigzag_i64_fast()
            .map_err(WireErr::into_patch_error)
    }

    /// Reads a big-endian IEEE-754 `f32`.
    #[inline]
    pub fn read_f32(&mut self) -> Result<f32, PatchError> {
        self.cursor.read_be_f32()
    }

    /// Reads a big-endian IEEE-754 `f64`.
    #[inline]
    pub fn read_f64(&mut self) -> Result<f64, PatchError> {
        self.cursor.read_be_f64()
    }

    /// Reads a length-prefixed binary byte slice directly from the input buffer.
    #[inline]
    pub fn read_binary_slice(&mut self) -> Result<&'a [u8], PatchError> {
        let len = usize::try_from(
            self.cursor
                .read_varint_u32_fast()
                .map_err(WireErr::into_patch_error)?,
        )
        .map_err(|_| err_malformed("binary length exceeds platform usize"))?;
        self.cursor
            .read_exact_fast(len)
            .map_err(WireErr::into_patch_error)
    }

    /// Reads a length-prefixed UTF-8 string slice directly from the input buffer.
    #[inline]
    pub fn read_str_slice(&mut self) -> Result<&'a str, PatchError> {
        let bytes = self.read_binary_slice()?;
        std::str::from_utf8(bytes).map_err(err_invalid_utf8)
    }

    /// Reads a list or set header, returning `(elem_type, len)`.
    #[inline]
    pub fn read_sequence_header(&mut self) -> Result<(TType, usize), PatchError> {
        let (elem_type, len) = read_compact_sequence_header(&mut self.cursor)?;
        if len > self.cursor.remaining() {
            return Err(err_unexpected_eof(len));
        }
        Ok((elem_type, len))
    }

    /// Reads a map header, returning `(key_type, value_type, len)`.
    #[inline]
    pub fn read_map_header(&mut self) -> Result<(TType, TType, usize), PatchError> {
        let len = usize::try_from(self.cursor.read_varint_u32()?)
            .map_err(|_| err_malformed("map length exceeds platform usize"))?;
        if len == 0 {
            return Ok((TType::Binary, TType::Binary, 0));
        }
        let kv_types = self.cursor.read_u8()?;
        let key_type = compact_to_ttype((kv_types >> 4) & 0x0f)?;
        let value_type = compact_to_ttype(kv_types & 0x0f)?;
        if key_type == TType::Stop || value_type == TType::Stop {
            return Err(err_invalid_wire_type(0));
        }
        if len > self.cursor.remaining() {
            return Err(err_unexpected_eof(len));
        }
        Ok((key_type, value_type, len))
    }

    /// Skips one wire value of type `ttype`.
    #[inline]
    pub fn skip_value(&mut self, ttype: TType) -> Result<(), PatchError> {
        skip_compact_value(&mut self.cursor, ttype, self.depth)
    }

    /// Scans one wire value of type `ttype` and returns its raw uncopied byte slice.
    #[inline]
    pub fn read_raw_value_slice(&mut self, ttype: TType) -> Result<&'a [u8], PatchError> {
        let start = self.cursor.pos;
        skip_compact_value(&mut self.cursor, ttype, self.depth)?;
        Ok(&self.cursor.bytes[start..self.cursor.pos])
    }

    /// Scans one nested struct and returns its raw Compact byte slice (including `CT_STOP`).
    #[inline]
    pub fn read_raw_struct_slice(&mut self) -> Result<&'a [u8], PatchError> {
        let start = self.cursor.pos;
        skip_compact_object(&mut self.cursor, self.depth)?;
        Ok(&self.cursor.bytes[start..self.cursor.pos])
    }

    /// Decodes a schema-less [`ProtocolObject`].
    #[inline]
    pub fn read_protocol_object(&mut self) -> Result<ProtocolObject, PatchError> {
        read_compact_object(&mut self.cursor, self.depth)
    }

    /// Decodes a schema-less [`ProtocolValue`].
    #[inline]
    pub fn read_protocol_value(&mut self, ttype: TType) -> Result<ProtocolValue, PatchError> {
        read_compact_value(&mut self.cursor, ttype, self.depth)
    }
}

/// Bitset tracking seen ensured fields without heap allocation for up to 64 ensured fields.
struct SeenEnsured {
    bits: u64,
    overflow: Vec<bool>,
}

impl SeenEnsured {
    #[inline]
    fn new(len: usize) -> Self {
        if len <= 64 {
            Self {
                bits: 0,
                overflow: Vec::new(),
            }
        } else {
            Self {
                bits: 0,
                overflow: vec![false; len],
            }
        }
    }

    #[inline]
    fn mark(&mut self, idx: usize) {
        if self.overflow.is_empty() {
            self.bits |= 1_u64 << idx;
        } else if let Some(slot) = self.overflow.get_mut(idx) {
            *slot = true;
        }
    }

    #[inline]
    fn is_marked(&self, idx: usize) -> bool {
        if self.overflow.is_empty() {
            (self.bits & (1_u64 << idx)) != 0
        } else {
            self.overflow.get(idx).copied().unwrap_or(false)
        }
    }
}

// ---------------------------------------------------------------------------
// Cursor
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
enum WireErr {
    UnexpectedEof(usize),
    InvalidWireType(u8),
    Malformed(&'static str),
}

impl WireErr {
    #[cold]
    #[inline(never)]
    fn into_patch_error(self) -> PatchError {
        match self {
            Self::UnexpectedEof(needed) => PatchError::UnexpectedEof { needed },
            Self::InvalidWireType(tag) => PatchError::InvalidWireType { tag },
            Self::Malformed(detail) => PatchError::MalformedWireData {
                detail: detail.to_owned(),
            },
        }
    }
}

impl From<WireErr> for PatchError {
    #[inline]
    fn from(err: WireErr) -> Self {
        err.into_patch_error()
    }
}

struct Cursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

#[cold]
#[inline(never)]
fn err_trailing_data(remaining: usize) -> PatchError {
    PatchError::TrailingData { remaining }
}

#[cold]
#[inline(never)]
fn err_nesting_limit() -> PatchError {
    PatchError::NestingLimitExceeded {
        limit: MAX_DECODE_DEPTH,
    }
}

#[cold]
#[inline(never)]
fn err_unexpected_eof(needed: usize) -> PatchError {
    PatchError::UnexpectedEof { needed }
}

#[cold]
#[inline(never)]
fn err_malformed(detail: &'static str) -> PatchError {
    PatchError::MalformedWireData {
        detail: detail.to_owned(),
    }
}

#[cold]
#[inline(never)]
fn err_invalid_wire_type(tag: u8) -> PatchError {
    PatchError::InvalidWireType { tag }
}

#[cold]
#[inline(never)]
fn err_invalid_utf8(err: std::str::Utf8Error) -> PatchError {
    PatchError::InvalidUtf8 {
        detail: err.to_string(),
    }
}

/// Zero-copy chunked Compact Protocol output produced by streaming patch application.
///
/// Untouched fields (including arbitrarily large unknown fields) are referenced directly
/// as slices of the original input buffer without copying, while modified field headers
/// and values live in a single compact owned staging buffer — providing `IOBuf`-chain
/// zero-copy semantics in safe Rust.
#[derive(Debug, Clone)]
pub struct CompactPatchOutput<'a> {
    input: &'a [u8],
    owned: Vec<u8>,
    chunks: Vec<CompactChunkSpan>,
    total_len: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CompactChunkSpan {
    Borrowed(usize, usize),
    Owned(usize, usize),
}

impl<'a> CompactPatchOutput<'a> {
    /// Creates a new chunked output referencing `input`, backed by an owned staging buffer.
    #[inline]
    pub fn new(input: &'a [u8], owned_capacity: usize) -> Self {
        Self {
            input,
            owned: Vec::with_capacity(owned_capacity),
            chunks: Vec::with_capacity(8),
            total_len: 0,
        }
    }

    /// Creates a chunked output wrapping a single owned byte vector.
    #[inline]
    pub fn from_owned(owned: Vec<u8>) -> Self {
        let len = owned.len();
        let chunks = if len == 0 {
            Vec::new()
        } else {
            vec![CompactChunkSpan::Owned(0, len)]
        };
        Self {
            input: &[],
            owned,
            chunks,
            total_len: len,
        }
    }

    /// Creates a chunked output borrowing the entire `input` slice verbatim (zero allocations).
    #[inline]
    pub fn from_borrowed(input: &'a [u8]) -> Self {
        let len = input.len();
        let chunks = if len == 0 {
            Vec::new()
        } else {
            vec![CompactChunkSpan::Borrowed(0, len)]
        };
        Self {
            input,
            owned: Vec::new(),
            chunks,
            total_len: len,
        }
    }

    /// Appends a borrowed range `[start..end)` of `input`, coalescing adjacent ranges.
    #[inline]
    pub fn push_borrowed(&mut self, start: usize, end: usize) {
        if start == end {
            return;
        }
        self.total_len += end - start;
        if let Some(CompactChunkSpan::Borrowed(_, prev_end)) = self.chunks.last_mut()
            && *prev_end == start
        {
            *prev_end = end;
            return;
        }
        self.chunks.push(CompactChunkSpan::Borrowed(start, end));
    }

    /// Appends `bytes` into the owned staging buffer, coalescing adjacent owned spans.
    #[inline]
    pub fn push_owned_bytes(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let start = self.owned.len();
        self.owned.extend_from_slice(bytes);
        let end = self.owned.len();
        self.push_owned_range(start, end);
    }

    /// Records a range `[start..end)` already written into `owned`, coalescing adjacent spans.
    #[inline]
    pub fn push_owned_range(&mut self, start: usize, end: usize) {
        if start == end {
            return;
        }
        self.total_len += end - start;
        if let Some(CompactChunkSpan::Owned(_, prev_end)) = self.chunks.last_mut()
            && *prev_end == start
        {
            *prev_end = end;
            return;
        }
        self.chunks.push(CompactChunkSpan::Owned(start, end));
    }

    /// Replaces the owned staging buffer after a writer has appended directly into it.
    #[inline]
    pub fn set_owned_buf(&mut self, owned: Vec<u8>) {
        self.owned = owned;
    }

    /// Takes the owned staging buffer for direct writing via [`CompactWriter::from_vec`].
    #[inline]
    pub fn take_owned_buf(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.owned)
    }

    /// Returns the total encoded length in bytes across all chunks.
    #[inline]
    pub fn total_len(&self) -> usize {
        self.total_len
    }

    /// Returns `true` if total encoded length is zero.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.total_len == 0
    }

    /// Returns the number of coalesced chunks.
    #[inline]
    pub fn chunk_count(&self) -> usize {
        self.chunks.len()
    }

    /// Iterates over the output chunks as contiguous byte slices in wire order.
    #[inline]
    pub fn slices(&self) -> impl Iterator<Item = &[u8]> {
        self.chunks.iter().map(|&span| match span {
            CompactChunkSpan::Borrowed(s, e) => &self.input[s..e],
            CompactChunkSpan::Owned(s, e) => &self.owned[s..e],
        })
    }

    /// Returns [`std::io::IoSlice`] views suitable for vectored I/O (`write_vectored`).
    pub fn io_slices(&self) -> Vec<std::io::IoSlice<'_>> {
        self.slices().map(std::io::IoSlice::new).collect()
    }

    /// Writes all chunks in order to `out` without allocating an intermediate flat buffer.
    pub fn write_to<W: std::io::Write>(&self, out: &mut W) -> std::io::Result<()> {
        for slice in self.slices() {
            out.write_all(slice)?;
        }
        Ok(())
    }

    /// Materializes the chunk chain into a single flat `Vec<u8>`.
    pub fn to_vec(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.total_len);
        for slice in self.slices() {
            out.extend_from_slice(slice);
        }
        out
    }
}

impl<'a> Cursor<'a> {
    #[inline]
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    #[inline]
    fn is_at_end(&self) -> bool {
        self.pos == self.bytes.len()
    }

    #[inline]
    fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.pos)
    }

    #[inline(always)]
    fn read_u8_fast(&mut self) -> Result<u8, WireErr> {
        let Some(&byte) = self.bytes.get(self.pos) else {
            return Err(WireErr::UnexpectedEof(1));
        };
        self.pos += 1;
        Ok(byte)
    }

    #[inline(always)]
    fn read_exact_fast(&mut self, len: usize) -> Result<&'a [u8], WireErr> {
        let Some(end) = self.pos.checked_add(len) else {
            return Err(WireErr::UnexpectedEof(len));
        };
        if end > self.bytes.len() {
            return Err(WireErr::UnexpectedEof(len));
        }
        let slice = &self.bytes[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    #[inline(always)]
    fn read_varint_u64_fast(&mut self) -> Result<u64, WireErr> {
        let first = self.read_u8_fast()?;
        if first < 0x80 {
            return Ok(u64::from(first));
        }
        self.read_varint_u64_fast_slow(first)
    }

    #[cold]
    #[inline(never)]
    fn read_varint_u64_fast_slow(&mut self, first: u8) -> Result<u64, WireErr> {
        let mut result = u64::from(first & 0x7f);
        let mut shift: u32 = 7;
        for _ in 1..10 {
            let byte = self.read_u8_fast()?;
            result |= u64::from(byte & 0x7f) << shift;
            if (byte & 0x80) == 0 {
                return Ok(result);
            }
            shift += 7;
        }
        Err(WireErr::Malformed("varint exceeded 10 bytes"))
    }

    #[inline(always)]
    fn read_varint_u32_fast(&mut self) -> Result<u32, WireErr> {
        let v = self.read_varint_u64_fast()?;
        u32::try_from(v).map_err(|_| WireErr::Malformed("varint exceeded u32 range"))
    }

    #[inline(always)]
    fn read_zigzag_i16_fast(&mut self) -> Result<i16, WireErr> {
        let v = self.read_varint_u32_fast()?;
        let signed = ((v >> 1) as i32) ^ -((v & 1) as i32);
        i16::try_from(signed).map_err(|_| WireErr::Malformed("zigzag i16 out of range"))
    }

    #[inline(always)]
    fn read_zigzag_i32_fast(&mut self) -> Result<i32, WireErr> {
        let v = self.read_varint_u32_fast()?;
        Ok(((v >> 1) as i32) ^ -((v & 1) as i32))
    }

    #[inline(always)]
    fn read_zigzag_i64_fast(&mut self) -> Result<i64, WireErr> {
        let v = self.read_varint_u64_fast()?;
        Ok(((v >> 1) as i64) ^ -((v & 1) as i64))
    }

    #[inline]
    fn read_u8(&mut self) -> Result<u8, PatchError> {
        self.read_u8_fast().map_err(WireErr::into_patch_error)
    }

    #[inline]
    fn read_exact(&mut self, len: usize) -> Result<&'a [u8], PatchError> {
        self.read_exact_fast(len).map_err(WireErr::into_patch_error)
    }

    #[inline]
    fn read_varint_u64(&mut self) -> Result<u64, PatchError> {
        self.read_varint_u64_fast()
            .map_err(WireErr::into_patch_error)
    }

    #[cold]
    fn read_varint_u64_slow(&mut self, first: u8) -> Result<u64, PatchError> {
        let mut result = u64::from(first & 0x7f);
        let mut shift: u32 = 7;
        for _ in 1..10 {
            let byte = self.read_u8()?;
            result |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Ok(result);
            }
            shift += 7;
        }
        Err(err_malformed("varint exceeds 10 bytes"))
    }

    #[inline]
    fn read_varint_u32(&mut self) -> Result<u32, PatchError> {
        let first = self.read_u8()?;
        if first < 0x80 {
            return Ok(u32::from(first));
        }
        let val = self.read_varint_u64_slow(first)?;
        u32::try_from(val).map_err(|_| err_malformed("u32 varint out of range"))
    }

    #[inline]
    fn read_zigzag_i16(&mut self) -> Result<i16, PatchError> {
        let raw = self.read_varint_u64()?;
        let decoded = unzigzag_u64(raw);
        i16::try_from(decoded).map_err(|_| err_malformed("i16 zigzag varint out of range"))
    }

    #[inline]
    fn read_zigzag_i32(&mut self) -> Result<i32, PatchError> {
        let raw = self.read_varint_u64()?;
        let decoded = unzigzag_u64(raw);
        i32::try_from(decoded).map_err(|_| err_malformed("i32 zigzag varint out of range"))
    }

    #[inline]
    fn read_zigzag_i64(&mut self) -> Result<i64, PatchError> {
        let raw = self.read_varint_u64()?;
        Ok(unzigzag_u64(raw))
    }

    #[inline]
    fn read_be_i16(&mut self) -> Result<i16, PatchError> {
        let b = self.read_exact(2)?;
        Ok(i16::from_be_bytes([b[0], b[1]]))
    }

    #[inline]
    fn read_be_i32(&mut self) -> Result<i32, PatchError> {
        let b = self.read_exact(4)?;
        Ok(i32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    #[inline]
    fn read_be_i64(&mut self) -> Result<i64, PatchError> {
        let b = self.read_exact(8)?;
        Ok(i64::from_be_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    #[inline]
    fn read_be_f32(&mut self) -> Result<f32, PatchError> {
        let b = self.read_exact(4)?;
        Ok(f32::from_bits(u32::from_be_bytes([b[0], b[1], b[2], b[3]])))
    }

    #[inline]
    fn read_be_f64(&mut self) -> Result<f64, PatchError> {
        let b = self.read_exact(8)?;
        Ok(f64::from_bits(u64::from_be_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ])))
    }
}

#[inline]
fn zigzag_i64(n: i64) -> u64 {
    ((n << 1) ^ (n >> 63)) as u64
}

#[inline]
fn unzigzag_u64(n: u64) -> i64 {
    ((n >> 1) as i64) ^ -((n & 1) as i64)
}

#[inline]
fn write_varint_u64(val: u64, out: &mut Vec<u8>) {
    if val < 0x80 {
        out.push(val as u8);
        return;
    }
    write_varint_u64_slow(val, out);
}

#[cold]
fn write_varint_u64_slow(mut val: u64, out: &mut Vec<u8>) {
    loop {
        if val & !0x7f == 0 {
            out.push(val as u8);
            return;
        }
        out.push(((val & 0x7f) as u8) | 0x80);
        val >>= 7;
    }
}

#[inline]
fn write_zigzag_i64(val: i64, out: &mut Vec<u8>) {
    write_varint_u64(zigzag_i64(val), out);
}

// ---------------------------------------------------------------------------
// Compact Protocol
// ---------------------------------------------------------------------------

const CT_STOP: u8 = 0;
const CT_BOOL_TRUE: u8 = 1;
const CT_BOOL_FALSE: u8 = 2;
const CT_BYTE: u8 = 3;
const CT_I16: u8 = 4;
const CT_I32: u8 = 5;
const CT_I64: u8 = 6;
const CT_DOUBLE: u8 = 7;
const CT_BINARY: u8 = 8;
const CT_LIST: u8 = 9;
const CT_SET: u8 = 10;
const CT_MAP: u8 = 11;
const CT_STRUCT: u8 = 12;
const CT_FLOAT: u8 = 13;

#[inline]
fn ttype_to_compact(ttype: TType) -> u8 {
    match ttype {
        TType::Stop => CT_STOP,
        TType::Bool => CT_BOOL_TRUE,
        TType::Byte => CT_BYTE,
        TType::I16 => CT_I16,
        TType::I32 => CT_I32,
        TType::I64 => CT_I64,
        TType::Double => CT_DOUBLE,
        TType::Binary => CT_BINARY,
        TType::List => CT_LIST,
        TType::Set => CT_SET,
        TType::Map => CT_MAP,
        TType::Struct => CT_STRUCT,
        TType::Float => CT_FLOAT,
    }
}

#[inline]
fn compact_to_ttype_fast(tag: u8) -> Result<TType, WireErr> {
    match tag {
        CT_STOP => Ok(TType::Stop),
        CT_BOOL_TRUE | CT_BOOL_FALSE => Ok(TType::Bool),
        CT_BYTE => Ok(TType::Byte),
        CT_I16 => Ok(TType::I16),
        CT_I32 => Ok(TType::I32),
        CT_I64 => Ok(TType::I64),
        CT_DOUBLE => Ok(TType::Double),
        CT_BINARY => Ok(TType::Binary),
        CT_LIST => Ok(TType::List),
        CT_SET => Ok(TType::Set),
        CT_MAP => Ok(TType::Map),
        CT_STRUCT => Ok(TType::Struct),
        CT_FLOAT => Ok(TType::Float),
        other => Err(WireErr::InvalidWireType(other)),
    }
}

#[inline]
fn compact_to_ttype(tag: u8) -> Result<TType, PatchError> {
    compact_to_ttype_fast(tag).map_err(WireErr::into_patch_error)
}

#[inline]
fn write_compact_field_header(
    last_field_id: &mut i16,
    field_id: i16,
    ctype: u8,
    out: &mut Vec<u8>,
) {
    let delta = i32::from(field_id) - i32::from(*last_field_id);
    *last_field_id = field_id;
    if (1..=15).contains(&delta) {
        out.push(((delta as u8) << 4) | ctype);
    } else {
        out.push(ctype);
        write_zigzag_i64(i64::from(field_id), out);
    }
}

fn write_compact_object(obj: &ProtocolObject, out: &mut Vec<u8>) {
    let mut last_field_id: i16 = 0;
    for (&field_id, val) in &obj.fields {
        match val {
            ProtocolValue::Bool(b) => {
                let ctype = if *b { CT_BOOL_TRUE } else { CT_BOOL_FALSE };
                write_compact_field_header(&mut last_field_id, field_id, ctype, out);
            }
            other => {
                write_compact_field_header(
                    &mut last_field_id,
                    field_id,
                    ttype_to_compact(other.ttype()),
                    out,
                );
                write_compact_value(other, out);
            }
        }
    }
    out.push(CT_STOP);
}

fn write_compact_sequence_header(elem_type: TType, len: usize, out: &mut Vec<u8>) {
    let ctype = ttype_to_compact(elem_type);
    if len < 15 {
        out.push(((len as u8) << 4) | ctype);
    } else {
        out.push(0xF0 | ctype);
        write_varint_u64(len as u64, out);
    }
}

fn write_compact_value(val: &ProtocolValue, out: &mut Vec<u8>) {
    match val {
        ProtocolValue::Bool(b) => {
            out.push(if *b { CT_BOOL_TRUE } else { CT_BOOL_FALSE });
        }
        ProtocolValue::Byte(v) => out.push(*v as u8),
        ProtocolValue::I16(v) => write_zigzag_i64(i64::from(*v), out),
        ProtocolValue::I32(v) => write_zigzag_i64(i64::from(*v), out),
        ProtocolValue::I64(v) => write_zigzag_i64(*v, out),
        ProtocolValue::Float(OrderedF32(v)) => out.extend_from_slice(&v.to_bits().to_be_bytes()),
        ProtocolValue::Double(OrderedF64(v)) => out.extend_from_slice(&v.to_bits().to_be_bytes()),
        ProtocolValue::Binary(bytes) => {
            write_varint_u64(bytes.len() as u64, out);
            out.extend_from_slice(bytes);
        }
        ProtocolValue::List(list) => {
            write_compact_sequence_header(list.elem_type, list.elements.len(), out);
            for elem in &list.elements {
                write_compact_value(elem, out);
            }
        }
        ProtocolValue::Set(set) => {
            write_compact_sequence_header(set.elem_type, set.elements.len(), out);
            for elem in &set.elements {
                write_compact_value(elem, out);
            }
        }
        ProtocolValue::Map(map) => {
            if map.entries.is_empty() {
                out.push(0);
            } else {
                write_varint_u64(map.entries.len() as u64, out);
                let kt = ttype_to_compact(map.key_type);
                let vt = ttype_to_compact(map.value_type);
                out.push((kt << 4) | vt);
                for (k, v) in &map.entries {
                    write_compact_value(k, out);
                    write_compact_value(v, out);
                }
            }
        }
        ProtocolValue::Object(obj) => write_compact_object(obj, out),
    }
}

fn read_compact_object(
    cursor: &mut Cursor<'_>,
    depth: usize,
) -> Result<ProtocolObject, PatchError> {
    if depth >= MAX_DECODE_DEPTH {
        return Err(PatchError::NestingLimitExceeded {
            limit: MAX_DECODE_DEPTH,
        });
    }
    let mut fields = BTreeMap::new();
    let mut last_field_id: i16 = 0;
    loop {
        let header = cursor.read_u8()?;
        if header == CT_STOP {
            break;
        }
        let ctype = header & 0x0f;
        if ctype == CT_STOP {
            return Err(err_invalid_wire_type(0));
        }
        let delta = (header >> 4) & 0x0f;
        let field_id = if delta == 0 {
            cursor.read_zigzag_i16()?
        } else {
            last_field_id.checked_add(i16::from(delta)).ok_or_else(|| {
                PatchError::MalformedWireData {
                    detail: "compact field id delta overflow".to_owned(),
                }
            })?
        };
        last_field_id = field_id;

        let val = match ctype {
            CT_BOOL_TRUE => ProtocolValue::Bool(true),
            CT_BOOL_FALSE => ProtocolValue::Bool(false),
            other => {
                let ttype = compact_to_ttype(other)?;
                read_compact_value(cursor, ttype, depth + 1)?
            }
        };
        fields.insert(field_id, val);
    }
    Ok(ProtocolObject { fields })
}

fn read_compact_sequence_header(cursor: &mut Cursor<'_>) -> Result<(TType, usize), PatchError> {
    let header = cursor.read_u8()?;
    let elem_type = compact_to_ttype(header & 0x0f)?;
    if elem_type == TType::Stop {
        return Err(PatchError::InvalidWireType { tag: 0 });
    }
    let small_len = (header >> 4) & 0x0f;
    let len = if small_len < 15 {
        usize::from(small_len)
    } else {
        usize::try_from(cursor.read_varint_u32()?).map_err(|_| PatchError::MalformedWireData {
            detail: "container length exceeds platform usize".to_owned(),
        })?
    };
    Ok((elem_type, len))
}

fn read_compact_value(
    cursor: &mut Cursor<'_>,
    ttype: TType,
    depth: usize,
) -> Result<ProtocolValue, PatchError> {
    if depth >= MAX_DECODE_DEPTH {
        return Err(PatchError::NestingLimitExceeded {
            limit: MAX_DECODE_DEPTH,
        });
    }
    match ttype {
        TType::Bool => {
            let b = cursor.read_u8()?;
            Ok(ProtocolValue::Bool(b == CT_BOOL_TRUE))
        }
        TType::Byte => Ok(ProtocolValue::Byte(cursor.read_u8()? as i8)),
        TType::I16 => Ok(ProtocolValue::I16(cursor.read_zigzag_i16()?)),
        TType::I32 => Ok(ProtocolValue::I32(cursor.read_zigzag_i32()?)),
        TType::I64 => Ok(ProtocolValue::I64(cursor.read_zigzag_i64()?)),
        TType::Float => Ok(ProtocolValue::Float(OrderedF32(cursor.read_be_f32()?))),
        TType::Double => Ok(ProtocolValue::Double(OrderedF64(cursor.read_be_f64()?))),
        TType::Binary => {
            let len = usize::try_from(cursor.read_varint_u32()?).map_err(|_| {
                PatchError::MalformedWireData {
                    detail: "binary length exceeds platform usize".to_owned(),
                }
            })?;
            let slice = cursor.read_exact(len)?;
            Ok(ProtocolValue::Binary(slice.to_vec()))
        }
        TType::List => {
            let (elem_type, len) = read_compact_sequence_header(cursor)?;
            if len > cursor.remaining() {
                return Err(PatchError::UnexpectedEof { needed: len });
            }
            let mut elements = Vec::with_capacity(len.min(MAX_PREALLOC_ELEMENTS));
            for _ in 0..len {
                elements.push(read_compact_value(cursor, elem_type, depth + 1)?);
            }
            Ok(ProtocolValue::List(ProtocolList {
                elem_type,
                elements,
            }))
        }
        TType::Set => {
            let (elem_type, len) = read_compact_sequence_header(cursor)?;
            if len > cursor.remaining() {
                return Err(PatchError::UnexpectedEof { needed: len });
            }
            let mut elements = BTreeSet::new();
            for _ in 0..len {
                elements.insert(read_compact_value(cursor, elem_type, depth + 1)?);
            }
            Ok(ProtocolValue::Set(ProtocolSet {
                elem_type,
                elements,
            }))
        }
        TType::Map => {
            let len = usize::try_from(cursor.read_varint_u32()?).map_err(|_| {
                PatchError::MalformedWireData {
                    detail: "map length exceeds platform usize".to_owned(),
                }
            })?;
            if len == 0 {
                return Ok(ProtocolValue::Map(ProtocolMap::new(
                    TType::Binary,
                    TType::Binary,
                )));
            }
            let kv_types = cursor.read_u8()?;
            let key_type = compact_to_ttype((kv_types >> 4) & 0x0f)?;
            let value_type = compact_to_ttype(kv_types & 0x0f)?;
            if key_type == TType::Stop || value_type == TType::Stop {
                return Err(PatchError::InvalidWireType { tag: 0 });
            }
            if len > cursor.remaining() {
                return Err(PatchError::UnexpectedEof { needed: len });
            }
            let mut entries = BTreeMap::new();
            for _ in 0..len {
                let k = read_compact_value(cursor, key_type, depth + 1)?;
                let v = read_compact_value(cursor, value_type, depth + 1)?;
                entries.insert(k, v);
            }
            Ok(ProtocolValue::Map(ProtocolMap {
                key_type,
                value_type,
                entries,
            }))
        }
        TType::Struct => Ok(ProtocolValue::Object(read_compact_object(
            cursor,
            depth + 1,
        )?)),
        TType::Stop => Err(PatchError::InvalidWireType { tag: 0 }),
    }
}

/// Zero-allocation pre-scan checking whether a Compact-encoded struct contains `target_id`.
fn compact_struct_has_field(bytes: &[u8], target_id: i16) -> Result<bool, PatchError> {
    let mut cursor = Cursor::new(bytes);
    let mut last_id: i16 = 0;
    loop {
        let header = cursor.read_u8()?;
        if header == CT_STOP {
            return Ok(false);
        }
        let ctype = header & 0x0f;
        if ctype == CT_STOP {
            return Err(err_invalid_wire_type(0));
        }
        let delta = (header >> 4) & 0x0f;
        let field_id = if delta == 0 {
            cursor.read_zigzag_i16()?
        } else {
            last_id
                .checked_add(i16::from(delta))
                .ok_or_else(|| err_malformed("compact field id delta overflow"))?
        };
        last_id = field_id;
        if field_id == target_id {
            return Ok(true);
        }
        if !matches!(ctype, CT_BOOL_TRUE | CT_BOOL_FALSE) {
            let ttype = compact_to_ttype(ctype)?;
            skip_compact_value(&mut cursor, ttype, 1)?;
        }
    }
}

/// Applies a structured patch directly to Compact-encoded struct bytes by copying
/// untouched fields (including large unknown fields) as raw slices without decoding them.
#[expect(clippy::too_many_arguments, reason = "streaming struct patch context")]
pub(crate) fn apply_compact_struct_streaming(
    bytes: &[u8],
    is_union: bool,
    assign: Option<&ProtocolObject>,
    clear: bool,
    remove: &crate::SmallFieldSet,
    ensure: &crate::SmallFieldMap<ProtocolValue>,
    patch_prior: &crate::SmallFieldMap<crate::DynamicPatch>,
    patch_after: &crate::SmallFieldMap<crate::DynamicPatch>,
) -> Result<Vec<u8>, PatchError> {
    let mut cursor = Cursor::new(bytes);

    if let Some(assigned) = assign {
        skip_compact_object(&mut cursor, 0)?;
        if !cursor.is_at_end() {
            return Err(PatchError::TrailingData {
                remaining: cursor.remaining(),
            });
        }
        return Ok(encode_compact_object(assigned));
    }

    if clear {
        skip_compact_object(&mut cursor, 0)?;
        if !cursor.is_at_end() {
            return Err(PatchError::TrailingData {
                remaining: cursor.remaining(),
            });
        }
        let mut out_obj = ProtocolObject::new();
        for (id, default_val) in ensure.iter() {
            let mut val = default_val.clone();
            if let Some(sub) = patch_after.get(id) {
                sub.apply(&mut val)?;
            }
            out_obj.insert(id, val);
        }
        return Ok(encode_compact_object(&out_obj));
    }

    let mut out = Vec::with_capacity(bytes.len() + 32);
    let mut in_last_id: i16 = 0;
    let mut out_last_id: i16 = 0;
    let mut seen_ensured = SeenEnsured::new(ensure.len());
    let union_switch_to = if is_union
        && let Some(uid) = ensure.first_key()
        && (remove.contains(uid) || !compact_struct_has_field(bytes, uid)?)
    {
        Some(uid)
    } else {
        None
    };

    loop {
        let header = cursor.read_u8()?;
        if header == CT_STOP {
            break;
        }
        let ctype = header & 0x0f;
        if ctype == CT_STOP {
            return Err(err_invalid_wire_type(0));
        }
        let delta = (header >> 4) & 0x0f;
        let field_id = if delta == 0 {
            cursor.read_zigzag_i16()?
        } else {
            in_last_id.checked_add(i16::from(delta)).ok_or_else(|| {
                PatchError::MalformedWireData {
                    detail: "compact field id delta overflow".to_owned(),
                }
            })?
        };
        in_last_id = field_id;

        let switching_union_arm = union_switch_to.is_some_and(|uid| uid != field_id);
        let removed = remove.contains(field_id) || switching_union_arm;
        let prior_patch = patch_prior.get(field_id);
        let after_patch = patch_after.get(field_id);
        if !removed && !ensure.is_empty() {
            for (idx, (eid, _)) in ensure.iter().enumerate() {
                if eid == field_id {
                    seen_ensured.mark(idx);
                    break;
                }
            }
        }

        if removed {
            if !matches!(ctype, CT_BOOL_TRUE | CT_BOOL_FALSE) {
                let ttype = compact_to_ttype(ctype)?;
                skip_compact_value(&mut cursor, ttype, 1)?;
            }
            continue;
        }

        if prior_patch.is_none() && after_patch.is_none() {
            // Fast zero-copy raw slice forward!
            if matches!(ctype, CT_BOOL_TRUE | CT_BOOL_FALSE) {
                write_compact_field_header(&mut out_last_id, field_id, ctype, &mut out);
            } else {
                let ttype = compact_to_ttype(ctype)?;
                let val_start = cursor.pos;
                skip_compact_value(&mut cursor, ttype, 1)?;
                let raw_slice = &bytes[val_start..cursor.pos];
                write_compact_field_header(&mut out_last_id, field_id, ctype, &mut out);
                out.extend_from_slice(raw_slice);
            }
            continue;
        }

        let mut val = match ctype {
            CT_BOOL_TRUE => ProtocolValue::Bool(true),
            CT_BOOL_FALSE => ProtocolValue::Bool(false),
            other => {
                let ttype = compact_to_ttype(other)?;
                read_compact_value(&mut cursor, ttype, 1)?
            }
        };
        if let Some(sub) = prior_patch {
            sub.apply(&mut val)?;
        }
        if let Some(sub) = after_patch {
            sub.apply(&mut val)?;
        }
        write_compact_field(&mut out_last_id, field_id, &val, &mut out);
    }

    if !cursor.is_at_end() {
        return Err(PatchError::TrailingData {
            remaining: cursor.remaining(),
        });
    }

    for (idx, (id, default_val)) in ensure.iter().enumerate() {
        if !seen_ensured.is_marked(idx) {
            let mut val = default_val.clone();
            if let Some(sub) = patch_after.get(id) {
                sub.apply(&mut val)?;
            }
            write_compact_field(&mut out_last_id, id, &val, &mut out);
        }
    }
    out.push(CT_STOP);
    Ok(out)
}

fn write_compact_field(last_id: &mut i16, field_id: i16, val: &ProtocolValue, out: &mut Vec<u8>) {
    match val {
        ProtocolValue::Bool(b) => {
            let ctype = if *b { CT_BOOL_TRUE } else { CT_BOOL_FALSE };
            write_compact_field_header(last_id, field_id, ctype, out);
        }
        other => {
            write_compact_field_header(last_id, field_id, ttype_to_compact(other.ttype()), out);
            write_compact_value(other, out);
        }
    }
}

fn skip_compact_object(cursor: &mut Cursor<'_>, depth: usize) -> Result<(), PatchError> {
    if depth >= MAX_DECODE_DEPTH {
        return Err(PatchError::NestingLimitExceeded {
            limit: MAX_DECODE_DEPTH,
        });
    }
    loop {
        let header = cursor.read_u8()?;
        if header == CT_STOP {
            return Ok(());
        }
        let ctype = header & 0x0f;
        if ctype == CT_STOP {
            return Err(err_invalid_wire_type(0));
        }
        let delta = (header >> 4) & 0x0f;
        if delta == 0 {
            let _ = cursor.read_zigzag_i16()?;
        }
        if !matches!(ctype, CT_BOOL_TRUE | CT_BOOL_FALSE) {
            let ttype = compact_to_ttype(ctype)?;
            skip_compact_value(cursor, ttype, depth + 1)?;
        }
    }
}

fn skip_compact_value(
    cursor: &mut Cursor<'_>,
    ttype: TType,
    depth: usize,
) -> Result<(), PatchError> {
    if depth >= MAX_DECODE_DEPTH {
        return Err(PatchError::NestingLimitExceeded {
            limit: MAX_DECODE_DEPTH,
        });
    }
    match ttype {
        TType::Bool | TType::Byte => {
            let _ = cursor.read_u8()?;
        }
        TType::I16 => {
            let _ = cursor.read_zigzag_i16()?;
        }
        TType::I32 => {
            let _ = cursor.read_zigzag_i32()?;
        }
        TType::I64 => {
            let _ = cursor.read_zigzag_i64()?;
        }
        TType::Float => {
            let _ = cursor.read_exact(4)?;
        }
        TType::Double => {
            let _ = cursor.read_exact(8)?;
        }
        TType::Binary => {
            let len = usize::try_from(cursor.read_varint_u32()?).map_err(|_| {
                PatchError::MalformedWireData {
                    detail: "binary length exceeds platform usize".to_owned(),
                }
            })?;
            let _ = cursor.read_exact(len)?;
        }
        TType::List | TType::Set => {
            let (elem_type, len) = read_compact_sequence_header(cursor)?;
            for _ in 0..len {
                skip_compact_value(cursor, elem_type, depth + 1)?;
            }
        }
        TType::Map => {
            let len = usize::try_from(cursor.read_varint_u32()?).map_err(|_| {
                PatchError::MalformedWireData {
                    detail: "map length exceeds platform usize".to_owned(),
                }
            })?;
            if len > 0 {
                let kv_types = cursor.read_u8()?;
                let key_type = compact_to_ttype((kv_types >> 4) & 0x0f)?;
                let value_type = compact_to_ttype(kv_types & 0x0f)?;
                if key_type == TType::Stop || value_type == TType::Stop {
                    return Err(PatchError::InvalidWireType { tag: 0 });
                }
                for _ in 0..len {
                    skip_compact_value(cursor, key_type, depth + 1)?;
                    skip_compact_value(cursor, value_type, depth + 1)?;
                }
            }
        }
        TType::Struct => skip_compact_object(cursor, depth + 1)?,
        TType::Stop => return Err(PatchError::InvalidWireType { tag: 0 }),
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Binary Protocol
// ---------------------------------------------------------------------------

fn write_binary_object(obj: &ProtocolObject, out: &mut Vec<u8>) {
    for (&field_id, val) in &obj.fields {
        out.push(val.ttype() as u8);
        out.extend_from_slice(&field_id.to_be_bytes());
        write_binary_value(val, out);
    }
    out.push(TType::Stop as u8);
}

fn write_binary_value(val: &ProtocolValue, out: &mut Vec<u8>) {
    match val {
        ProtocolValue::Bool(b) => out.push(u8::from(*b)),
        ProtocolValue::Byte(v) => out.push(*v as u8),
        ProtocolValue::I16(v) => out.extend_from_slice(&v.to_be_bytes()),
        ProtocolValue::I32(v) => out.extend_from_slice(&v.to_be_bytes()),
        ProtocolValue::I64(v) => out.extend_from_slice(&v.to_be_bytes()),
        ProtocolValue::Float(OrderedF32(v)) => out.extend_from_slice(&v.to_bits().to_be_bytes()),
        ProtocolValue::Double(OrderedF64(v)) => out.extend_from_slice(&v.to_bits().to_be_bytes()),
        ProtocolValue::Binary(bytes) => {
            out.extend_from_slice(&(bytes.len() as i32).to_be_bytes());
            out.extend_from_slice(bytes);
        }
        ProtocolValue::List(list) => {
            out.push(list.elem_type as u8);
            out.extend_from_slice(&(list.elements.len() as i32).to_be_bytes());
            for elem in &list.elements {
                write_binary_value(elem, out);
            }
        }
        ProtocolValue::Set(set) => {
            out.push(set.elem_type as u8);
            out.extend_from_slice(&(set.elements.len() as i32).to_be_bytes());
            for elem in &set.elements {
                write_binary_value(elem, out);
            }
        }
        ProtocolValue::Map(map) => {
            out.push(map.key_type as u8);
            out.push(map.value_type as u8);
            out.extend_from_slice(&(map.entries.len() as i32).to_be_bytes());
            for (k, v) in &map.entries {
                write_binary_value(k, out);
                write_binary_value(v, out);
            }
        }
        ProtocolValue::Object(obj) => write_binary_object(obj, out),
    }
}

fn read_binary_len(cursor: &mut Cursor<'_>) -> Result<usize, PatchError> {
    let raw = cursor.read_be_i32()?;
    usize::try_from(raw).map_err(|_| PatchError::MalformedWireData {
        detail: format!("negative binary container/string length: {raw}"),
    })
}

fn read_binary_object(cursor: &mut Cursor<'_>, depth: usize) -> Result<ProtocolObject, PatchError> {
    if depth >= MAX_DECODE_DEPTH {
        return Err(PatchError::NestingLimitExceeded {
            limit: MAX_DECODE_DEPTH,
        });
    }
    let mut fields = BTreeMap::new();
    loop {
        let ttype = TType::from_binary_byte(cursor.read_u8()?)?;
        if ttype == TType::Stop {
            break;
        }
        let field_id = cursor.read_be_i16()?;
        let val = read_binary_value(cursor, ttype, depth + 1)?;
        fields.insert(field_id, val);
    }
    Ok(ProtocolObject { fields })
}

fn read_binary_value(
    cursor: &mut Cursor<'_>,
    ttype: TType,
    depth: usize,
) -> Result<ProtocolValue, PatchError> {
    if depth >= MAX_DECODE_DEPTH {
        return Err(PatchError::NestingLimitExceeded {
            limit: MAX_DECODE_DEPTH,
        });
    }
    match ttype {
        TType::Bool => Ok(ProtocolValue::Bool(cursor.read_u8()? != 0)),
        TType::Byte => Ok(ProtocolValue::Byte(cursor.read_u8()? as i8)),
        TType::I16 => Ok(ProtocolValue::I16(cursor.read_be_i16()?)),
        TType::I32 => Ok(ProtocolValue::I32(cursor.read_be_i32()?)),
        TType::I64 => Ok(ProtocolValue::I64(cursor.read_be_i64()?)),
        TType::Float => Ok(ProtocolValue::Float(OrderedF32(cursor.read_be_f32()?))),
        TType::Double => Ok(ProtocolValue::Double(OrderedF64(cursor.read_be_f64()?))),
        TType::Binary => {
            let len = read_binary_len(cursor)?;
            let slice = cursor.read_exact(len)?;
            Ok(ProtocolValue::Binary(slice.to_vec()))
        }
        TType::List => {
            let elem_type = TType::from_binary_byte(cursor.read_u8()?)?;
            if elem_type == TType::Stop {
                return Err(PatchError::InvalidWireType { tag: 0 });
            }
            let len = read_binary_len(cursor)?;
            if len > cursor.remaining() {
                return Err(PatchError::UnexpectedEof { needed: len });
            }
            let mut elements = Vec::with_capacity(len.min(MAX_PREALLOC_ELEMENTS));
            for _ in 0..len {
                elements.push(read_binary_value(cursor, elem_type, depth + 1)?);
            }
            Ok(ProtocolValue::List(ProtocolList {
                elem_type,
                elements,
            }))
        }
        TType::Set => {
            let elem_type = TType::from_binary_byte(cursor.read_u8()?)?;
            if elem_type == TType::Stop {
                return Err(PatchError::InvalidWireType { tag: 0 });
            }
            let len = read_binary_len(cursor)?;
            if len > cursor.remaining() {
                return Err(PatchError::UnexpectedEof { needed: len });
            }
            let mut elements = BTreeSet::new();
            for _ in 0..len {
                elements.insert(read_binary_value(cursor, elem_type, depth + 1)?);
            }
            Ok(ProtocolValue::Set(ProtocolSet {
                elem_type,
                elements,
            }))
        }
        TType::Map => {
            let key_type = TType::from_binary_byte(cursor.read_u8()?)?;
            let value_type = TType::from_binary_byte(cursor.read_u8()?)?;
            if key_type == TType::Stop || value_type == TType::Stop {
                return Err(PatchError::InvalidWireType { tag: 0 });
            }
            let len = read_binary_len(cursor)?;
            if len > cursor.remaining() {
                return Err(PatchError::UnexpectedEof { needed: len });
            }
            let mut entries = BTreeMap::new();
            for _ in 0..len {
                let k = read_binary_value(cursor, key_type, depth + 1)?;
                let v = read_binary_value(cursor, value_type, depth + 1)?;
                entries.insert(k, v);
            }
            Ok(ProtocolValue::Map(ProtocolMap {
                key_type,
                value_type,
                entries,
            }))
        }
        TType::Struct => Ok(ProtocolValue::Object(read_binary_object(
            cursor,
            depth + 1,
        )?)),
        TType::Stop => Err(PatchError::InvalidWireType { tag: 0 }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_nonzero_delta_stop_nibble_is_rejected() {
        let mut reader = CompactReader::new(&[0x10]);
        assert_eq!(
            reader.read_field_begin(),
            Err(PatchError::InvalidWireType { tag: 0 })
        );
        assert_eq!(
            decode_compact_object(&[0x10, 0x00]),
            Err(PatchError::InvalidWireType { tag: 0 })
        );
        assert_eq!(
            CompactReader::struct_has_field(&[0x10, 0x00], 1),
            Err(PatchError::InvalidWireType { tag: 0 })
        );
    }
}
