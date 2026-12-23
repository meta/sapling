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

//! Static zero-boxing typed patches and direct Compact Protocol codecs backing
//! `--gen rust_patch` facades.
//!
//! Eliminates intermediate `ProtocolObject` / `ProtocolValue` boxing on typed
//! patch construction, in-place struct/union application, `SafePatch` wire
//! serialization, and zero-copy streaming Compact application.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::marker::PhantomData;

use fbthrift::GetUri;
use fbthrift::ThriftEnum;
use fbthrift::compact_protocol::DeserializeSlice;
use fbthrift::compact_protocol::SerializeRef;
use fbthrift::export::OrderedFloat;
use fbthrift_patch::AnyPatch;
use fbthrift_patch::BinaryPatch;
use fbthrift_patch::BoolPatch;
use fbthrift_patch::BytePatch;
use fbthrift_patch::CompactPatchOutput;
use fbthrift_patch::CompactReader;
use fbthrift_patch::CompactWriter;
use fbthrift_patch::DoublePatch;
use fbthrift_patch::FloatPatch;
use fbthrift_patch::I16Patch;
use fbthrift_patch::I32Patch;
use fbthrift_patch::I64Patch;
use fbthrift_patch::PatchError;
use fbthrift_patch::PatchOp;
use fbthrift_patch::StringPatch;
use fbthrift_patch::TType;

use crate::ThriftAny;
use crate::decode_thrift_object;
use crate::encode_thrift_object;

/// Direct Thrift Compact Protocol codec for a concrete Rust Thrift value type.
pub trait CompactCodec: Sized {
    /// Canonical Thrift wire type tag.
    const TTYPE: TType;

    /// Encodes `self` directly to `w` (without field header).
    fn encode_compact_value(&self, w: &mut CompactWriter);

    /// Decodes a value directly from `r` (after field/container type header).
    fn decode_compact_value(r: &mut CompactReader<'_>) -> Result<Self, PatchError>;

    /// Encodes `self` as a struct field with `field_id`.
    #[inline]
    fn encode_compact_field(&self, field_id: i16, w: &mut CompactWriter) {
        w.write_field_header(field_id, Self::TTYPE);
        self.encode_compact_value(w);
    }

    /// Decodes a struct field value given its wire `ttype` and optional folded `bool_val`.
    #[inline]
    fn decode_compact_field(
        ttype: TType,
        _bool_val: Option<bool>,
        r: &mut CompactReader<'_>,
    ) -> Result<Self, PatchError> {
        if ttype != Self::TTYPE {
            return Err(PatchError::FieldTypeMismatch {
                op: 0,
                expected: Self::TTYPE,
                actual: ttype,
            });
        }
        Self::decode_compact_value(r)
    }
}

impl CompactCodec for bool {
    const TTYPE: TType = TType::Bool;

    #[inline]
    fn encode_compact_value(&self, w: &mut CompactWriter) {
        w.write_bool(*self);
    }

    #[inline]
    fn decode_compact_value(r: &mut CompactReader<'_>) -> Result<Self, PatchError> {
        r.read_bool()
    }

    #[inline]
    fn encode_compact_field(&self, field_id: i16, w: &mut CompactWriter) {
        w.write_bool_field(field_id, *self);
    }

    #[inline]
    fn decode_compact_field(
        ttype: TType,
        bool_val: Option<bool>,
        _r: &mut CompactReader<'_>,
    ) -> Result<Self, PatchError> {
        bool_val.ok_or(PatchError::FieldTypeMismatch {
            op: 0,
            expected: TType::Bool,
            actual: ttype,
        })
    }
}

impl CompactCodec for i8 {
    const TTYPE: TType = TType::Byte;
    #[inline]
    fn encode_compact_value(&self, w: &mut CompactWriter) {
        w.write_byte(*self);
    }
    #[inline]
    fn decode_compact_value(r: &mut CompactReader<'_>) -> Result<Self, PatchError> {
        r.read_byte()
    }
}

impl CompactCodec for i16 {
    const TTYPE: TType = TType::I16;
    #[inline]
    fn encode_compact_value(&self, w: &mut CompactWriter) {
        w.write_i16(*self);
    }
    #[inline]
    fn decode_compact_value(r: &mut CompactReader<'_>) -> Result<Self, PatchError> {
        r.read_i16()
    }
}

impl CompactCodec for i32 {
    const TTYPE: TType = TType::I32;
    #[inline]
    fn encode_compact_value(&self, w: &mut CompactWriter) {
        w.write_i32(*self);
    }
    #[inline]
    fn decode_compact_value(r: &mut CompactReader<'_>) -> Result<Self, PatchError> {
        r.read_i32()
    }
}

impl CompactCodec for i64 {
    const TTYPE: TType = TType::I64;
    #[inline]
    fn encode_compact_value(&self, w: &mut CompactWriter) {
        w.write_i64(*self);
    }
    #[inline]
    fn decode_compact_value(r: &mut CompactReader<'_>) -> Result<Self, PatchError> {
        r.read_i64()
    }
}

impl CompactCodec for f32 {
    const TTYPE: TType = TType::Float;
    #[inline]
    fn encode_compact_value(&self, w: &mut CompactWriter) {
        w.write_f32(*self);
    }
    #[inline]
    fn decode_compact_value(r: &mut CompactReader<'_>) -> Result<Self, PatchError> {
        r.read_f32()
    }
}

impl CompactCodec for f64 {
    const TTYPE: TType = TType::Double;
    #[inline]
    fn encode_compact_value(&self, w: &mut CompactWriter) {
        w.write_f64(*self);
    }
    #[inline]
    fn decode_compact_value(r: &mut CompactReader<'_>) -> Result<Self, PatchError> {
        r.read_f64()
    }
}

impl CompactCodec for OrderedFloat<f32> {
    const TTYPE: TType = TType::Float;
    #[inline]
    fn encode_compact_value(&self, w: &mut CompactWriter) {
        w.write_f32(self.0);
    }
    #[inline]
    fn decode_compact_value(r: &mut CompactReader<'_>) -> Result<Self, PatchError> {
        Ok(OrderedFloat(r.read_f32()?))
    }
}

impl CompactCodec for OrderedFloat<f64> {
    const TTYPE: TType = TType::Double;
    #[inline]
    fn encode_compact_value(&self, w: &mut CompactWriter) {
        w.write_f64(self.0);
    }
    #[inline]
    fn decode_compact_value(r: &mut CompactReader<'_>) -> Result<Self, PatchError> {
        Ok(OrderedFloat(r.read_f64()?))
    }
}

impl CompactCodec for String {
    const TTYPE: TType = TType::Binary;
    #[inline]
    fn encode_compact_value(&self, w: &mut CompactWriter) {
        w.write_str(self);
    }
    #[inline]
    fn decode_compact_value(r: &mut CompactReader<'_>) -> Result<Self, PatchError> {
        Ok(r.read_str_slice()?.to_owned())
    }
}

impl CompactCodec for Vec<u8> {
    const TTYPE: TType = TType::Binary;
    #[inline]
    fn encode_compact_value(&self, w: &mut CompactWriter) {
        w.write_binary(self);
    }
    #[inline]
    fn decode_compact_value(r: &mut CompactReader<'_>) -> Result<Self, PatchError> {
        Ok(r.read_binary_slice()?.to_vec())
    }
}

/// Marker codec for generated `fbthrift` structs and unions (`SerializeRef + DeserializeSlice`).
pub struct ThriftStructCodec<T>(PhantomData<fn() -> T>);

/// Marker codec for generated `fbthrift` enums (`ThriftEnum + From<i32>`).
pub struct ThriftEnumCodec<E>(PhantomData<fn() -> E>);

/// Marker codec for `@rust.Box` values (`Box<T>`).
pub struct BoxCodec<C>(PhantomData<fn() -> C>);

/// Marker codec for `Vec<T>` lists using element codec `C`.
pub struct ListCodec<C>(PhantomData<fn() -> C>);

/// Marker codec for `BTreeSet<T>` sets using element codec `C`.
pub struct SetCodec<C>(PhantomData<fn() -> C>);

/// Marker codec for `BTreeMap<K, V>` maps using key codec `KC` and value codec `VC`.
pub struct MapCodec<KC, VC>(PhantomData<fn() -> (KC, VC)>);

/// Marker codec forwarding directly to any `T: CompactCodec`.
pub struct PrimitiveCodec<T>(PhantomData<fn() -> T>);

/// Trait implemented by codec markers (`PrimitiveCodec`, `ThriftStructCodec`, `ThriftEnumCodec`,
/// `ListCodec`, `SetCodec`, `MapCodec`, `BoxCodec`, and generated `@rust.NewType` codecs) so
/// every Thrift type encodes/decodes directly without orphan-rule conflicts.
pub trait ValueCodecMarker {
    /// Rust value type encoded/decoded by this marker.
    type Value;
    /// Canonical Thrift wire type tag.
    const TTYPE: TType;

    /// Encodes `value` directly to `w` (without field header).
    fn encode_value(value: &Self::Value, w: &mut CompactWriter);

    /// Decodes a value directly from `r`.
    fn decode_value(r: &mut CompactReader<'_>) -> Result<Self::Value, PatchError>;

    /// Encodes `value` as a struct field with `field_id`.
    #[inline]
    fn encode_field(value: &Self::Value, field_id: i16, w: &mut CompactWriter) {
        w.write_field_header(field_id, Self::TTYPE);
        Self::encode_value(value, w);
    }

    /// Decodes a struct field value given its wire `ttype` and optional folded `bool_val`.
    #[inline]
    fn decode_field(
        ttype: TType,
        _bool_val: Option<bool>,
        r: &mut CompactReader<'_>,
    ) -> Result<Self::Value, PatchError> {
        if ttype != Self::TTYPE {
            return Err(PatchError::FieldTypeMismatch {
                op: 0,
                expected: Self::TTYPE,
                actual: ttype,
            });
        }
        Self::decode_value(r)
    }
}

impl<T: CompactCodec> ValueCodecMarker for PrimitiveCodec<T> {
    type Value = T;
    const TTYPE: TType = T::TTYPE;

    #[inline]
    fn encode_value(value: &T, w: &mut CompactWriter) {
        value.encode_compact_value(w);
    }

    #[inline]
    fn decode_value(r: &mut CompactReader<'_>) -> Result<T, PatchError> {
        T::decode_compact_value(r)
    }

    #[inline]
    fn encode_field(value: &T, field_id: i16, w: &mut CompactWriter) {
        value.encode_compact_field(field_id, w);
    }

    #[inline]
    fn decode_field(
        ttype: TType,
        bool_val: Option<bool>,
        r: &mut CompactReader<'_>,
    ) -> Result<T, PatchError> {
        T::decode_compact_field(ttype, bool_val, r)
    }
}

impl<T: SerializeRef + DeserializeSlice> ValueCodecMarker for ThriftStructCodec<T> {
    type Value = T;
    const TTYPE: TType = TType::Struct;

    #[inline]
    fn encode_value(value: &T, w: &mut CompactWriter) {
        let bytes = fbthrift::compact_protocol::serialize_ref(value);
        w.write_raw_bytes(&bytes);
    }

    #[inline]
    fn decode_value(r: &mut CompactReader<'_>) -> Result<T, PatchError> {
        let slice = r.read_raw_struct_slice()?;
        fbthrift::compact_protocol::deserialize::<T, _, _>(slice).map_err(|e| {
            PatchError::TypedCodec {
                detail: e.to_string(),
            }
        })
    }
}

impl<E: ThriftEnum + From<i32>> ValueCodecMarker for ThriftEnumCodec<E> {
    type Value = E;
    const TTYPE: TType = TType::I32;

    #[inline]
    fn encode_value(value: &E, w: &mut CompactWriter) {
        w.write_i32(value.inner_value());
    }

    #[inline]
    fn decode_value(r: &mut CompactReader<'_>) -> Result<E, PatchError> {
        Ok(E::from(r.read_i32()?))
    }
}

impl<C: ValueCodecMarker> ValueCodecMarker for BoxCodec<C> {
    type Value = Box<C::Value>;
    const TTYPE: TType = C::TTYPE;

    #[inline]
    fn encode_value(value: &Box<C::Value>, w: &mut CompactWriter) {
        C::encode_value(value.as_ref(), w);
    }

    #[inline]
    fn decode_value(r: &mut CompactReader<'_>) -> Result<Box<C::Value>, PatchError> {
        Ok(Box::new(C::decode_value(r)?))
    }

    #[inline]
    fn encode_field(value: &Box<C::Value>, field_id: i16, w: &mut CompactWriter) {
        C::encode_field(value.as_ref(), field_id, w);
    }

    #[inline]
    fn decode_field(
        ttype: TType,
        bool_val: Option<bool>,
        r: &mut CompactReader<'_>,
    ) -> Result<Box<C::Value>, PatchError> {
        Ok(Box::new(C::decode_field(ttype, bool_val, r)?))
    }
}

impl<C: ValueCodecMarker> ValueCodecMarker for ListCodec<C> {
    type Value = Vec<C::Value>;
    const TTYPE: TType = TType::List;

    #[inline]
    fn encode_value(value: &Vec<C::Value>, w: &mut CompactWriter) {
        w.write_sequence_header(C::TTYPE, value.len());
        for elem in value {
            C::encode_value(elem, w);
        }
    }

    #[inline]
    fn decode_value(r: &mut CompactReader<'_>) -> Result<Vec<C::Value>, PatchError> {
        let (elem_ty, len) = r.read_sequence_header()?;
        if len > 0 && elem_ty != C::TTYPE {
            return Err(PatchError::HeterogeneousContainer {
                expected: C::TTYPE,
                actual: elem_ty,
            });
        }
        let mut out = Vec::with_capacity(len.min(1024));
        for _ in 0..len {
            out.push(C::decode_value(r)?);
        }
        Ok(out)
    }
}

impl<C> ValueCodecMarker for SetCodec<C>
where
    C: ValueCodecMarker,
    C::Value: Ord,
{
    type Value = BTreeSet<C::Value>;
    const TTYPE: TType = TType::Set;

    #[inline]
    fn encode_value(value: &BTreeSet<C::Value>, w: &mut CompactWriter) {
        w.write_sequence_header(C::TTYPE, value.len());
        for elem in value {
            C::encode_value(elem, w);
        }
    }

    #[inline]
    fn decode_value(r: &mut CompactReader<'_>) -> Result<BTreeSet<C::Value>, PatchError> {
        let (elem_ty, len) = r.read_sequence_header()?;
        if len > 0 && elem_ty != C::TTYPE {
            return Err(PatchError::HeterogeneousContainer {
                expected: C::TTYPE,
                actual: elem_ty,
            });
        }
        let mut out = BTreeSet::new();
        for _ in 0..len {
            out.insert(C::decode_value(r)?);
        }
        Ok(out)
    }
}

impl<KC, VC> ValueCodecMarker for MapCodec<KC, VC>
where
    KC: ValueCodecMarker,
    VC: ValueCodecMarker,
    KC::Value: Ord,
{
    type Value = BTreeMap<KC::Value, VC::Value>;
    const TTYPE: TType = TType::Map;

    #[inline]
    fn encode_value(value: &BTreeMap<KC::Value, VC::Value>, w: &mut CompactWriter) {
        w.write_map_header(KC::TTYPE, VC::TTYPE, value.len());
        for (k, v) in value {
            KC::encode_value(k, w);
            VC::encode_value(v, w);
        }
    }

    #[inline]
    fn decode_value(
        r: &mut CompactReader<'_>,
    ) -> Result<BTreeMap<KC::Value, VC::Value>, PatchError> {
        let (kt, vt, len) = r.read_map_header()?;
        if len == 0 {
            return Ok(BTreeMap::new());
        }
        if kt != KC::TTYPE {
            return Err(PatchError::HeterogeneousContainer {
                expected: KC::TTYPE,
                actual: kt,
            });
        }
        if vt != VC::TTYPE {
            return Err(PatchError::HeterogeneousContainer {
                expected: VC::TTYPE,
                actual: vt,
            });
        }
        let mut out = BTreeMap::new();
        for _ in 0..len {
            let k = KC::decode_value(r)?;
            let v = VC::decode_value(r)?;
            out.insert(k, v);
        }
        Ok(out)
    }
}

// ---------------------------------------------------------------------------
// StaticFieldPatch trait + concrete implementations
// ---------------------------------------------------------------------------

/// Concrete zero-boxing static Thrift patch supporting direct in-place mutation,
/// associative composition, direct Compact serialization, and streaming wire apply.
pub trait StaticFieldPatch: Default + Clone {
    /// Rust value type modified by this patch.
    type Value;

    /// Returns `true` if this patch performs no operations.
    fn is_empty(&self) -> bool;

    /// Minimum SafePatch version required (`1` or `2`).
    #[inline]
    fn min_safe_patch_version(&self) -> i32 {
        1
    }

    /// Replaces the patch with an `assign(value)` operation.
    fn assign_value(&mut self, value: &Self::Value) -> Result<(), PatchError>;

    /// Applies this patch in place to a Rust value with zero Compact serialization.
    fn apply_in_place(&self, value: &mut Self::Value) -> Result<(), PatchError>;

    /// Composes `other` after `self`.
    fn merge_from(&mut self, other: &Self) -> Result<(), PatchError>;

    /// Encodes this patch directly to Compact Protocol without an intermediate `ProtocolObject`.
    fn encode_compact(&self, w: &mut CompactWriter);

    /// Decodes this patch directly from Compact Protocol.
    fn decode_compact(r: &mut CompactReader<'_>) -> Result<Self, PatchError>;

    /// Applies `prior` and `after` patches directly to a Compact-encoded field value on wire
    /// and writes the patched field to `w`.
    fn apply_compact_field(
        prior: Option<&Self>,
        after: Option<&Self>,
        field_id: i16,
        ttype: TType,
        bool_val: Option<bool>,
        r: &mut CompactReader<'_>,
        w: &mut CompactWriter,
    ) -> Result<(), PatchError>;
}

macro_rules! impl_static_prim_patch {
    ($patch:ty, $val:ty) => {
        impl StaticFieldPatch for $patch {
            type Value = $val;

            #[inline]
            fn is_empty(&self) -> bool {
                <$patch>::is_empty(self)
            }

            #[inline]
            fn assign_value(&mut self, value: &$val) -> Result<(), PatchError> {
                <$patch>::assign(self, value.clone());
                Ok(())
            }

            #[inline]
            fn apply_in_place(&self, value: &mut $val) -> Result<(), PatchError> {
                <$patch>::apply(self, value);
                Ok(())
            }

            #[inline]
            fn merge_from(&mut self, other: &Self) -> Result<(), PatchError> {
                <$patch>::merge(self, other);
                Ok(())
            }

            #[inline]
            fn encode_compact(&self, w: &mut CompactWriter) {
                <$patch>::encode_compact(self, w);
            }

            #[inline]
            fn decode_compact(r: &mut CompactReader<'_>) -> Result<Self, PatchError> {
                <$patch>::decode_compact(r)
            }

            #[inline]
            fn apply_compact_field(
                prior: Option<&Self>,
                after: Option<&Self>,
                field_id: i16,
                ttype: TType,
                bool_val: Option<bool>,
                r: &mut CompactReader<'_>,
                w: &mut CompactWriter,
            ) -> Result<(), PatchError> {
                let mut val = <$val as CompactCodec>::decode_compact_field(ttype, bool_val, r)?;
                if let Some(p) = prior {
                    p.apply(&mut val);
                }
                if let Some(p) = after {
                    p.apply(&mut val);
                }
                val.encode_compact_field(field_id, w);
                Ok(())
            }
        }
    };
}

impl_static_prim_patch!(BoolPatch, bool);
impl_static_prim_patch!(BytePatch, i8);
impl_static_prim_patch!(I16Patch, i16);
impl_static_prim_patch!(I32Patch, i32);
impl_static_prim_patch!(I64Patch, i64);
impl_static_prim_patch!(FloatPatch, f32);
impl_static_prim_patch!(DoublePatch, f64);

impl StaticFieldPatch for StringPatch {
    type Value = String;

    #[inline]
    fn is_empty(&self) -> bool {
        StringPatch::is_empty(self)
    }

    #[inline]
    fn assign_value(&mut self, value: &String) -> Result<(), PatchError> {
        StringPatch::assign(self, value.clone());
        Ok(())
    }

    #[inline]
    fn apply_in_place(&self, value: &mut String) -> Result<(), PatchError> {
        StringPatch::apply(self, value);
        Ok(())
    }

    #[inline]
    fn merge_from(&mut self, other: &Self) -> Result<(), PatchError> {
        StringPatch::merge(self, other);
        Ok(())
    }

    #[inline]
    fn encode_compact(&self, w: &mut CompactWriter) {
        StringPatch::encode_compact(self, w);
    }

    #[inline]
    fn decode_compact(r: &mut CompactReader<'_>) -> Result<Self, PatchError> {
        StringPatch::decode_compact(r)
    }

    #[inline]
    fn apply_compact_field(
        prior: Option<&Self>,
        after: Option<&Self>,
        field_id: i16,
        ttype: TType,
        _bool_val: Option<bool>,
        r: &mut CompactReader<'_>,
        w: &mut CompactWriter,
    ) -> Result<(), PatchError> {
        if ttype != TType::Binary {
            return Err(PatchError::FieldTypeMismatch {
                op: field_id,
                expected: TType::Binary,
                actual: ttype,
            });
        }
        let raw = r.read_binary_slice()?;
        match (prior, after) {
            (Some(p), None) | (None, Some(p)) => {
                let s = std::str::from_utf8(raw).map_err(|e| PatchError::InvalidUtf8 {
                    detail: e.to_string(),
                })?;
                p.apply_compact_str_parts(s, field_id, w);
            }
            (Some(p1), Some(p2)) => {
                let s = std::str::from_utf8(raw).map_err(|e| PatchError::InvalidUtf8 {
                    detail: e.to_string(),
                })?;
                let mut owned = s.to_owned();
                p1.apply(&mut owned);
                p2.apply(&mut owned);
                owned.encode_compact_field(field_id, w);
            }
            (None, None) => {
                w.write_field_header(field_id, TType::Binary);
                w.write_binary(raw);
            }
        }
        Ok(())
    }
}

impl StaticFieldPatch for BinaryPatch {
    type Value = Vec<u8>;

    #[inline]
    fn is_empty(&self) -> bool {
        BinaryPatch::is_empty(self)
    }

    #[inline]
    fn assign_value(&mut self, value: &Vec<u8>) -> Result<(), PatchError> {
        BinaryPatch::assign(self, value.clone());
        Ok(())
    }

    #[inline]
    fn apply_in_place(&self, value: &mut Vec<u8>) -> Result<(), PatchError> {
        BinaryPatch::apply(self, value);
        Ok(())
    }

    #[inline]
    fn merge_from(&mut self, other: &Self) -> Result<(), PatchError> {
        BinaryPatch::merge(self, other);
        Ok(())
    }

    #[inline]
    fn encode_compact(&self, w: &mut CompactWriter) {
        BinaryPatch::encode_compact(self, w);
    }

    #[inline]
    fn decode_compact(r: &mut CompactReader<'_>) -> Result<Self, PatchError> {
        BinaryPatch::decode_compact(r)
    }

    #[inline]
    fn apply_compact_field(
        prior: Option<&Self>,
        after: Option<&Self>,
        field_id: i16,
        ttype: TType,
        _bool_val: Option<bool>,
        r: &mut CompactReader<'_>,
        w: &mut CompactWriter,
    ) -> Result<(), PatchError> {
        if ttype != TType::Binary {
            return Err(PatchError::FieldTypeMismatch {
                op: field_id,
                expected: TType::Binary,
                actual: ttype,
            });
        }
        let b = r.read_binary_slice()?;
        match (prior, after) {
            (Some(p), None) | (None, Some(p)) => p.apply_compact_bin_parts(b, field_id, w),
            (Some(p1), Some(p2)) => {
                let mut owned = b.to_vec();
                p1.apply(&mut owned);
                p2.apply(&mut owned);
                owned.encode_compact_field(field_id, w);
            }
            (None, None) => {
                w.write_field_header(field_id, TType::Binary);
                w.write_binary(b);
            }
        }
        Ok(())
    }
}

/// Concrete static patch for a Thrift `enum` field (wire-encoded as `I32Patch`).
pub struct StaticEnumPatch<E> {
    inner: I32Patch,
    marker: PhantomData<fn() -> E>,
}

impl<E> std::fmt::Debug for StaticEnumPatch<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StaticEnumPatch")
            .field("inner", &self.inner)
            .finish()
    }
}

impl<E> Clone for StaticEnumPatch<E> {
    #[inline]
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            marker: PhantomData,
        }
    }
}

impl<E> Default for StaticEnumPatch<E> {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl<E> StaticEnumPatch<E> {
    /// Creates an empty no-op enum patch.
    #[inline]
    pub fn new() -> Self {
        Self {
            inner: I32Patch::new(),
            marker: PhantomData,
        }
    }

    /// Clears the enum to `0`.
    #[inline]
    pub fn clear(&mut self) {
        self.inner.clear();
    }
}

impl<E: ThriftEnum> StaticEnumPatch<E> {
    /// Assigns enum value `value`.
    #[inline]
    pub fn assign(&mut self, value: E) {
        self.inner.assign(value.inner_value());
    }
}

impl<E: ThriftEnum + From<i32>> StaticFieldPatch for StaticEnumPatch<E> {
    type Value = E;

    #[inline]
    fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    #[inline]
    fn assign_value(&mut self, value: &E) -> Result<(), PatchError> {
        self.inner.assign(value.inner_value());
        Ok(())
    }

    #[inline]
    fn apply_in_place(&self, value: &mut E) -> Result<(), PatchError> {
        let mut raw = value.inner_value();
        self.inner.apply(&mut raw);
        *value = E::from(raw);
        Ok(())
    }

    #[inline]
    fn merge_from(&mut self, other: &Self) -> Result<(), PatchError> {
        self.inner.merge(&other.inner);
        Ok(())
    }

    #[inline]
    fn encode_compact(&self, w: &mut CompactWriter) {
        self.inner.encode_compact(w);
    }

    #[inline]
    fn decode_compact(r: &mut CompactReader<'_>) -> Result<Self, PatchError> {
        Ok(Self {
            inner: I32Patch::decode_compact(r)?,
            marker: PhantomData,
        })
    }

    #[inline]
    fn apply_compact_field(
        prior: Option<&Self>,
        after: Option<&Self>,
        field_id: i16,
        ttype: TType,
        bool_val: Option<bool>,
        r: &mut CompactReader<'_>,
        w: &mut CompactWriter,
    ) -> Result<(), PatchError> {
        I32Patch::apply_compact_field(
            prior.map(|p| &p.inner),
            after.map(|p| &p.inner),
            field_id,
            ttype,
            bool_val,
            r,
            w,
        )
    }
}

/// Concrete static patch for a Thrift `list<T>` field (zero `ProtocolValue` boxing).
pub struct StaticListPatch<C: ValueCodecMarker> {
    assign: Option<Vec<C::Value>>,
    clear: bool,
    prepend: Vec<C::Value>,
    append: Vec<C::Value>,
}

impl<C: ValueCodecMarker> std::fmt::Debug for StaticListPatch<C>
where
    C::Value: std::fmt::Debug,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StaticListPatch")
            .field("assign", &self.assign)
            .field("clear", &self.clear)
            .field("prepend", &self.prepend)
            .field("append", &self.append)
            .finish()
    }
}

impl<C: ValueCodecMarker> Default for StaticListPatch<C> {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl<C: ValueCodecMarker> Clone for StaticListPatch<C>
where
    C::Value: Clone,
{
    fn clone(&self) -> Self {
        Self {
            assign: self.assign.clone(),
            clear: self.clear,
            prepend: self.prepend.clone(),
            append: self.append.clone(),
        }
    }
}

impl<C: ValueCodecMarker> StaticListPatch<C> {
    /// Creates an empty no-op list patch.
    #[inline]
    pub const fn new() -> Self {
        Self {
            assign: None,
            clear: false,
            prepend: Vec::new(),
            append: Vec::new(),
        }
    }

    /// Clears the list, superseding prior operations.
    #[inline]
    pub fn clear(&mut self) {
        self.assign = None;
        self.clear = true;
        self.prepend.clear();
        self.append.clear();
    }
}

impl<C: ValueCodecMarker> StaticListPatch<C>
where
    C::Value: Clone,
{
    /// Replaces the entire list with `values`.
    #[inline]
    pub fn assign(&mut self, values: &[C::Value]) -> Result<(), PatchError> {
        self.assign = Some(values.to_vec());
        self.clear = false;
        self.prepend.clear();
        self.append.clear();
        Ok(())
    }

    /// Appends a single element to the list.
    #[inline]
    pub fn append(&mut self, value: &C::Value) -> Result<(), PatchError> {
        if let Some(ref mut a) = self.assign {
            a.push(value.clone());
        } else {
            self.append.push(value.clone());
        }
        Ok(())
    }

    /// Appends multiple elements to the list.
    #[inline]
    pub fn append_multi(&mut self, values: &[C::Value]) -> Result<(), PatchError> {
        if let Some(ref mut a) = self.assign {
            a.extend_from_slice(values);
        } else {
            self.append.extend_from_slice(values);
        }
        Ok(())
    }

    /// Prepends multiple elements to the front of the list.
    #[inline]
    pub fn prepend_multi(&mut self, values: &[C::Value]) -> Result<(), PatchError> {
        if values.is_empty() {
            return Ok(());
        }
        if let Some(ref mut a) = self.assign {
            let mut next = Vec::with_capacity(values.len() + a.len());
            next.extend_from_slice(values);
            next.append(a);
            *a = next;
        } else {
            let mut next = Vec::with_capacity(values.len() + self.prepend.len());
            next.extend_from_slice(values);
            next.append(&mut self.prepend);
            self.prepend = next;
        }
        Ok(())
    }
}

impl<C: ValueCodecMarker> StaticFieldPatch for StaticListPatch<C>
where
    C::Value: Clone,
{
    type Value = Vec<C::Value>;

    #[inline]
    fn is_empty(&self) -> bool {
        self.assign.is_none() && !self.clear && self.prepend.is_empty() && self.append.is_empty()
    }

    #[inline]
    fn assign_value(&mut self, value: &Vec<C::Value>) -> Result<(), PatchError> {
        self.assign(value)
    }

    #[inline]
    fn apply_in_place(&self, value: &mut Vec<C::Value>) -> Result<(), PatchError> {
        if let Some(ref a) = self.assign {
            value.clone_from(a);
            return Ok(());
        }
        if self.clear {
            value.clear();
        }
        if !self.prepend.is_empty() {
            let mut next = Vec::with_capacity(self.prepend.len() + value.len() + self.append.len());
            next.extend_from_slice(&self.prepend);
            next.append(value);
            next.extend_from_slice(&self.append);
            *value = next;
            return Ok(());
        }
        if !self.append.is_empty() {
            value.extend_from_slice(&self.append);
        }
        Ok(())
    }

    fn merge_from(&mut self, other: &Self) -> Result<(), PatchError> {
        if let Some(ref a) = other.assign {
            return self.assign(a);
        }
        if other.clear {
            self.clear();
        }
        if !other.prepend.is_empty() {
            self.prepend_multi(&other.prepend)?;
        }
        if !other.append.is_empty() {
            self.append_multi(&other.append)?;
        }
        Ok(())
    }

    fn encode_compact(&self, w: &mut CompactWriter) {
        let saved = w.begin_struct();
        if let Some(ref a) = self.assign {
            ListCodec::<C>::encode_field(a, PatchOp::Assign as i16, w);
            w.end_struct(saved);
            return;
        }
        if self.clear {
            w.write_bool_field(PatchOp::Clear as i16, true);
        }
        if !self.prepend.is_empty() {
            ListCodec::<C>::encode_field(&self.prepend, PatchOp::Add as i16, w);
        }
        if !self.append.is_empty() {
            ListCodec::<C>::encode_field(&self.append, PatchOp::Put as i16, w);
        }
        w.end_struct(saved);
    }

    #[inline(never)]
    fn decode_compact(r: &mut CompactReader<'_>) -> Result<Self, PatchError> {
        let saved = r.begin_struct()?;
        let mut patch = Self::new();
        while let Some((fid, ttype, bool_val)) = r.read_field_begin()? {
            match fid {
                f if f == PatchOp::Assign as i16 => {
                    patch.assign = Some(ListCodec::<C>::decode_field(ttype, bool_val, r)?);
                }
                f if f == PatchOp::Clear as i16 => {
                    patch.clear = bool::decode_compact_field(ttype, bool_val, r)?;
                }
                f if f == PatchOp::Add as i16 => {
                    patch.prepend = ListCodec::<C>::decode_field(ttype, bool_val, r)?;
                }
                f if f == PatchOp::Put as i16 => {
                    patch.append = ListCodec::<C>::decode_field(ttype, bool_val, r)?;
                }
                unknown => {
                    return Err(PatchError::UnknownPatchOp {
                        patch_kind: "StaticListPatch",
                        field_id: unknown,
                    });
                }
            }
        }
        r.end_struct(saved);
        if patch.assign.is_some() {
            patch.clear = false;
            patch.prepend.clear();
            patch.append.clear();
        }
        Ok(patch)
    }

    fn apply_compact_field(
        prior: Option<&Self>,
        after: Option<&Self>,
        field_id: i16,
        ttype: TType,
        bool_val: Option<bool>,
        r: &mut CompactReader<'_>,
        w: &mut CompactWriter,
    ) -> Result<(), PatchError> {
        let mut val = ListCodec::<C>::decode_field(ttype, bool_val, r)?;
        if let Some(p) = prior {
            p.apply_in_place(&mut val)?;
        }
        if let Some(p) = after {
            p.apply_in_place(&mut val)?;
        }
        ListCodec::<C>::encode_field(&val, field_id, w);
        Ok(())
    }
}

/// Concrete static patch for a Thrift `set<T>` field (zero `ProtocolValue` boxing).
pub struct StaticSetPatch<C: ValueCodecMarker> {
    assign: Option<BTreeSet<C::Value>>,
    clear: bool,
    remove: BTreeSet<C::Value>,
    add: BTreeSet<C::Value>,
}

impl<C: ValueCodecMarker> std::fmt::Debug for StaticSetPatch<C>
where
    C::Value: std::fmt::Debug,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StaticSetPatch")
            .field("assign", &self.assign)
            .field("clear", &self.clear)
            .field("remove", &self.remove)
            .field("add", &self.add)
            .finish()
    }
}

impl<C: ValueCodecMarker> Default for StaticSetPatch<C> {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl<C: ValueCodecMarker> Clone for StaticSetPatch<C>
where
    C::Value: Clone,
{
    fn clone(&self) -> Self {
        Self {
            assign: self.assign.clone(),
            clear: self.clear,
            remove: self.remove.clone(),
            add: self.add.clone(),
        }
    }
}

impl<C: ValueCodecMarker> StaticSetPatch<C> {
    /// Creates an empty no-op set patch.
    #[inline]
    pub const fn new() -> Self {
        Self {
            assign: None,
            clear: false,
            remove: BTreeSet::new(),
            add: BTreeSet::new(),
        }
    }

    /// Clears the set, superseding prior operations.
    #[inline]
    pub fn clear(&mut self) {
        self.assign = None;
        self.clear = true;
        self.remove.clear();
        self.add.clear();
    }
}

impl<C: ValueCodecMarker> StaticSetPatch<C>
where
    C::Value: Clone + Ord,
{
    /// Replaces the entire set with `values`.
    #[inline]
    pub fn assign(&mut self, values: &BTreeSet<C::Value>) -> Result<(), PatchError> {
        self.assign = Some(values.clone());
        self.clear = false;
        self.remove.clear();
        self.add.clear();
        Ok(())
    }

    /// Adds a single element to the set.
    #[inline]
    pub fn add(&mut self, value: &C::Value) -> Result<(), PatchError> {
        if let Some(ref mut a) = self.assign {
            a.insert(value.clone());
            return Ok(());
        }
        self.remove.remove(value);
        self.add.insert(value.clone());
        Ok(())
    }

    /// Adds multiple elements to the set.
    #[inline]
    pub fn add_multi(&mut self, values: &BTreeSet<C::Value>) -> Result<(), PatchError> {
        for v in values {
            self.add(v)?;
        }
        Ok(())
    }

    /// Removes a single element from the set.
    #[inline]
    pub fn remove(&mut self, value: &C::Value) -> Result<(), PatchError> {
        if let Some(ref mut a) = self.assign {
            a.remove(value);
            return Ok(());
        }
        self.add.remove(value);
        self.remove.insert(value.clone());
        Ok(())
    }

    /// Removes multiple elements from the set.
    #[inline]
    pub fn remove_multi(&mut self, values: &BTreeSet<C::Value>) -> Result<(), PatchError> {
        for v in values {
            self.remove(v)?;
        }
        Ok(())
    }
}

impl<C: ValueCodecMarker> StaticFieldPatch for StaticSetPatch<C>
where
    C::Value: Clone + Ord,
{
    type Value = BTreeSet<C::Value>;

    #[inline]
    fn is_empty(&self) -> bool {
        self.assign.is_none() && !self.clear && self.remove.is_empty() && self.add.is_empty()
    }

    #[inline]
    fn assign_value(&mut self, value: &BTreeSet<C::Value>) -> Result<(), PatchError> {
        self.assign(value)
    }

    #[inline]
    fn apply_in_place(&self, value: &mut BTreeSet<C::Value>) -> Result<(), PatchError> {
        if let Some(ref a) = self.assign {
            value.clone_from(a);
            return Ok(());
        }
        if self.clear {
            value.clear();
        }
        for elem in &self.remove {
            value.remove(elem);
        }
        for elem in &self.add {
            value.insert(elem.clone());
        }
        Ok(())
    }

    fn merge_from(&mut self, other: &Self) -> Result<(), PatchError> {
        if let Some(ref a) = other.assign {
            return self.assign(a);
        }
        if other.clear {
            self.clear();
        }
        if !other.remove.is_empty() {
            self.remove_multi(&other.remove)?;
        }
        if !other.add.is_empty() {
            self.add_multi(&other.add)?;
        }
        Ok(())
    }

    fn encode_compact(&self, w: &mut CompactWriter) {
        let saved = w.begin_struct();
        if let Some(ref a) = self.assign {
            SetCodec::<C>::encode_field(a, PatchOp::Assign as i16, w);
            w.end_struct(saved);
            return;
        }
        if self.clear {
            w.write_bool_field(PatchOp::Clear as i16, true);
        }
        if !self.remove.is_empty() {
            SetCodec::<C>::encode_field(&self.remove, PatchOp::Remove as i16, w);
        }
        if !self.add.is_empty() {
            SetCodec::<C>::encode_field(&self.add, PatchOp::Add as i16, w);
        }
        w.end_struct(saved);
    }

    #[inline(never)]
    fn decode_compact(r: &mut CompactReader<'_>) -> Result<Self, PatchError> {
        let saved = r.begin_struct()?;
        let mut patch = Self::new();
        while let Some((fid, ttype, bool_val)) = r.read_field_begin()? {
            match fid {
                f if f == PatchOp::Assign as i16 => {
                    patch.assign = Some(SetCodec::<C>::decode_field(ttype, bool_val, r)?);
                }
                f if f == PatchOp::Clear as i16 => {
                    patch.clear = bool::decode_compact_field(ttype, bool_val, r)?;
                }
                f if f == PatchOp::Remove as i16 => {
                    patch.remove = SetCodec::<C>::decode_field(ttype, bool_val, r)?;
                }
                f if f == PatchOp::Add as i16 => {
                    patch.add = SetCodec::<C>::decode_field(ttype, bool_val, r)?;
                }
                unknown => {
                    return Err(PatchError::UnknownPatchOp {
                        patch_kind: "StaticSetPatch",
                        field_id: unknown,
                    });
                }
            }
        }
        r.end_struct(saved);
        if patch.assign.is_some() {
            patch.clear = false;
            patch.remove.clear();
            patch.add.clear();
        }
        Ok(patch)
    }

    fn apply_compact_field(
        prior: Option<&Self>,
        after: Option<&Self>,
        field_id: i16,
        ttype: TType,
        bool_val: Option<bool>,
        r: &mut CompactReader<'_>,
        w: &mut CompactWriter,
    ) -> Result<(), PatchError> {
        let mut val = SetCodec::<C>::decode_field(ttype, bool_val, r)?;
        if let Some(p) = prior {
            p.apply_in_place(&mut val)?;
        }
        if let Some(p) = after {
            p.apply_in_place(&mut val)?;
        }
        SetCodec::<C>::encode_field(&val, field_id, w);
        Ok(())
    }
}

/// Concrete static patch for a Thrift `map<K, V>` field storing typed Rust keys, values,
/// and sub-patches directly (zero Compact serialization or `ProtocolValue` boxing on `put`).
pub struct StaticMapPatch<KC: ValueCodecMarker, VC: ValueCodecMarker, VP> {
    assign: Option<BTreeMap<KC::Value, VC::Value>>,
    clear: bool,
    patch_prior: BTreeMap<KC::Value, VP>,
    add: BTreeMap<KC::Value, VC::Value>,
    remove: BTreeSet<KC::Value>,
    put: BTreeMap<KC::Value, VC::Value>,
    patch_after: BTreeMap<KC::Value, VP>,
}

impl<KC: ValueCodecMarker, VC: ValueCodecMarker, VP: std::fmt::Debug> std::fmt::Debug
    for StaticMapPatch<KC, VC, VP>
where
    KC::Value: std::fmt::Debug,
    VC::Value: std::fmt::Debug,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StaticMapPatch")
            .field("assign", &self.assign)
            .field("clear", &self.clear)
            .field("patch_prior", &self.patch_prior)
            .field("add", &self.add)
            .field("remove", &self.remove)
            .field("put", &self.put)
            .field("patch_after", &self.patch_after)
            .finish()
    }
}

impl<KC: ValueCodecMarker, VC: ValueCodecMarker, VP> Default for StaticMapPatch<KC, VC, VP> {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl<KC: ValueCodecMarker, VC: ValueCodecMarker, VP: Clone> Clone for StaticMapPatch<KC, VC, VP>
where
    KC::Value: Clone,
    VC::Value: Clone,
{
    fn clone(&self) -> Self {
        Self {
            assign: self.assign.clone(),
            clear: self.clear,
            patch_prior: self.patch_prior.clone(),
            add: self.add.clone(),
            remove: self.remove.clone(),
            put: self.put.clone(),
            patch_after: self.patch_after.clone(),
        }
    }
}

impl<KC: ValueCodecMarker, VC: ValueCodecMarker, VP> StaticMapPatch<KC, VC, VP> {
    /// Creates an empty no-op map patch.
    #[inline]
    pub const fn new() -> Self {
        Self {
            assign: None,
            clear: false,
            patch_prior: BTreeMap::new(),
            add: BTreeMap::new(),
            remove: BTreeSet::new(),
            put: BTreeMap::new(),
            patch_after: BTreeMap::new(),
        }
    }

    /// Clears the map, superseding prior operations.
    #[inline]
    pub fn clear(&mut self) {
        self.assign = None;
        self.clear = true;
        self.patch_prior.clear();
        self.add.clear();
        self.remove.clear();
        self.put.clear();
        self.patch_after.clear();
    }
}

impl<KC, VC, VP> StaticMapPatch<KC, VC, VP>
where
    KC: ValueCodecMarker,
    VC: ValueCodecMarker,
    KC::Value: Clone + Ord,
    VC::Value: Clone,
    VP: StaticFieldPatch<Value = VC::Value>,
{
    #[inline]
    fn ensure_patchable(&mut self) {
        if let Some(assigned) = self.assign.take() {
            self.clear = true;
            self.put = assigned;
        }
    }

    #[inline]
    fn undo_changes(&mut self, key: &KC::Value) {
        self.ensure_patchable();
        if !self.add.is_empty() {
            self.add.remove(key);
        }
        if !self.patch_prior.is_empty() {
            self.patch_prior.remove(key);
        }
        if !self.patch_after.is_empty() {
            self.patch_after.remove(key);
        }
        if !self.remove.is_empty() {
            self.remove.remove(key);
        }
        if !self.put.is_empty() {
            self.put.remove(key);
        }
    }

    /// Replaces the entire map with `entries`.
    #[inline]
    pub fn assign(&mut self, entries: &BTreeMap<KC::Value, VC::Value>) -> Result<(), PatchError> {
        *self = Self::new();
        self.assign = Some(entries.clone());
        Ok(())
    }

    /// Inserts or replaces a single `key -> value` entry with zero serialization overhead.
    #[inline]
    pub fn put(&mut self, key: &KC::Value, value: &VC::Value) -> Result<(), PatchError> {
        self.ensure_patchable();
        if !self.add.is_empty() {
            self.add.remove(key);
        }
        if !self.patch_prior.is_empty() {
            self.patch_prior.remove(key);
        }
        if !self.patch_after.is_empty() {
            self.patch_after.remove(key);
        }
        if !self.remove.is_empty() {
            self.remove.remove(key);
        }
        self.put.insert(key.clone(), value.clone());
        Ok(())
    }

    /// Inserts or replaces all entries in `entries`.
    #[inline]
    pub fn put_multi(
        &mut self,
        entries: &BTreeMap<KC::Value, VC::Value>,
    ) -> Result<(), PatchError> {
        for (k, v) in entries {
            self.put(k, v)?;
        }
        Ok(())
    }

    /// Inserts `key -> value` only if `key` is absent.
    #[inline]
    pub fn try_put(&mut self, key: &KC::Value, value: &VC::Value) -> Result<(), PatchError> {
        self.ensure_patchable();
        if self.put.contains_key(key) {
            return Ok(());
        }
        if self.remove.remove(key) {
            self.patch_after.remove(key);
            self.put.insert(key.clone(), value.clone());
        } else if !self.add.contains_key(key) {
            self.add.insert(key.clone(), value.clone());
        }
        Ok(())
    }

    /// Inserts entries only for keys not already present.
    #[inline]
    pub fn try_put_multi(
        &mut self,
        entries: &BTreeMap<KC::Value, VC::Value>,
    ) -> Result<(), PatchError> {
        for (k, v) in entries {
            self.try_put(k, v)?;
        }
        Ok(())
    }

    /// Removes `key` from the map.
    #[inline]
    pub fn remove(&mut self, key: &KC::Value) -> Result<(), PatchError> {
        self.undo_changes(key);
        self.remove.insert(key.clone());
        Ok(())
    }

    /// Removes all keys in `keys` from the map.
    #[inline]
    pub fn remove_multi(&mut self, keys: &BTreeSet<KC::Value>) -> Result<(), PatchError> {
        for k in keys {
            self.remove(k)?;
        }
        Ok(())
    }

    /// Returns a mutable reference to the concrete typed sub-patch for `key`.
    #[inline]
    pub fn patch_by_key(&mut self, key: &KC::Value) -> Result<&mut VP, PatchError> {
        self.ensure_patchable();
        let use_after = self.add.contains_key(key)
            || self.put.contains_key(key)
            || self.remove.contains(key)
            || self.patch_after.contains_key(key);
        let map = if use_after {
            &mut self.patch_after
        } else {
            &mut self.patch_prior
        };
        if !map.contains_key(key) {
            map.insert(key.clone(), VP::default());
        }
        Ok(map
            .get_mut(key)
            .expect("inserted key must be present in StaticMapPatch"))
    }
}

impl<KC, VC, VP> StaticFieldPatch for StaticMapPatch<KC, VC, VP>
where
    KC: ValueCodecMarker,
    VC: ValueCodecMarker,
    KC::Value: Clone + Ord,
    VC::Value: Clone,
    VP: StaticFieldPatch<Value = VC::Value>,
{
    type Value = BTreeMap<KC::Value, VC::Value>;

    #[inline]
    fn is_empty(&self) -> bool {
        self.assign.is_none()
            && !self.clear
            && self.patch_prior.is_empty()
            && self.add.is_empty()
            && self.remove.is_empty()
            && self.put.is_empty()
            && self.patch_after.is_empty()
    }

    fn min_safe_patch_version(&self) -> i32 {
        let mut ver = 1;
        for p in self.patch_prior.values().chain(self.patch_after.values()) {
            ver = ver.max(p.min_safe_patch_version());
        }
        ver
    }

    #[inline]
    fn assign_value(&mut self, value: &BTreeMap<KC::Value, VC::Value>) -> Result<(), PatchError> {
        self.assign(value)
    }

    fn apply_in_place(&self, value: &mut BTreeMap<KC::Value, VC::Value>) -> Result<(), PatchError> {
        if let Some(ref assigned) = self.assign {
            value.clone_from(assigned);
            return Ok(());
        }
        if self.clear {
            value.clear();
        }
        for (k, sub) in &self.patch_prior {
            if let Some(v) = value.get_mut(k) {
                sub.apply_in_place(v)?;
            }
        }
        for k in &self.remove {
            value.remove(k);
        }
        for (k, v) in &self.add {
            value.entry(k.clone()).or_insert_with(|| v.clone());
        }
        for (k, v) in &self.put {
            value.insert(k.clone(), v.clone());
        }
        for (k, sub) in &self.patch_after {
            if let Some(v) = value.get_mut(k) {
                sub.apply_in_place(v)?;
            }
        }
        Ok(())
    }

    fn merge_from(&mut self, other: &Self) -> Result<(), PatchError> {
        if let Some(ref assigned) = other.assign {
            return self.assign(assigned);
        }
        if other.clear {
            self.clear();
        }
        for (k, sub) in &other.patch_prior {
            self.patch_by_key(k)?.merge_from(sub)?;
        }
        if !other.remove.is_empty() {
            self.remove_multi(&other.remove)?;
        }
        if !other.add.is_empty() {
            self.try_put_multi(&other.add)?;
        }
        if !other.put.is_empty() {
            self.put_multi(&other.put)?;
        }
        for (k, sub) in &other.patch_after {
            self.patch_by_key(k)?.merge_from(sub)?;
        }
        Ok(())
    }

    fn encode_compact(&self, w: &mut CompactWriter) {
        let saved = w.begin_struct();
        if let Some(ref assigned) = self.assign {
            MapCodec::<KC, VC>::encode_field(assigned, PatchOp::Assign as i16, w);
            w.end_struct(saved);
            return;
        }
        if self.clear {
            w.write_bool_field(PatchOp::Clear as i16, true);
        }
        if !self.patch_prior.is_empty() {
            w.write_field_header(PatchOp::PatchPrior as i16, TType::Map);
            w.write_map_header(KC::TTYPE, TType::Struct, self.patch_prior.len());
            for (k, p) in &self.patch_prior {
                KC::encode_value(k, w);
                p.encode_compact(w);
            }
        }
        if !self.patch_after.is_empty() {
            w.write_field_header(PatchOp::PatchAfter as i16, TType::Map);
            w.write_map_header(KC::TTYPE, TType::Struct, self.patch_after.len());
            for (k, p) in &self.patch_after {
                KC::encode_value(k, w);
                p.encode_compact(w);
            }
        }
        if !self.add.is_empty() {
            MapCodec::<KC, VC>::encode_field(&self.add, PatchOp::EnsureStruct as i16, w);
        }
        if !self.remove.is_empty() {
            SetCodec::<KC>::encode_field(&self.remove, PatchOp::Remove as i16, w);
        }
        if !self.put.is_empty() {
            MapCodec::<KC, VC>::encode_field(&self.put, PatchOp::Put as i16, w);
        }
        w.end_struct(saved);
    }

    #[inline(never)]
    fn decode_compact(r: &mut CompactReader<'_>) -> Result<Self, PatchError> {
        let saved = r.begin_struct()?;
        let mut patch = Self::new();
        while let Some((fid, ttype, bool_val)) = r.read_field_begin()? {
            match fid {
                f if f == PatchOp::Assign as i16 => {
                    patch.assign = Some(MapCodec::<KC, VC>::decode_field(ttype, bool_val, r)?);
                }
                f if f == PatchOp::Clear as i16 => {
                    patch.clear = bool::decode_compact_field(ttype, bool_val, r)?;
                }
                f if f == PatchOp::PatchPrior as i16 => {
                    if ttype != TType::Map {
                        return Err(PatchError::FieldTypeMismatch {
                            op: fid,
                            expected: TType::Map,
                            actual: ttype,
                        });
                    }
                    let (kt, vt, len) = r.read_map_header()?;
                    if len > 0 {
                        if kt != KC::TTYPE {
                            return Err(PatchError::HeterogeneousContainer {
                                expected: KC::TTYPE,
                                actual: kt,
                            });
                        }
                        if vt != TType::Struct {
                            return Err(PatchError::FieldTypeMismatch {
                                op: fid,
                                expected: TType::Struct,
                                actual: vt,
                            });
                        }
                        for _ in 0..len {
                            let k = KC::decode_value(r)?;
                            let p = VP::decode_compact(r)?;
                            patch.patch_prior.insert(k, p);
                        }
                    }
                }
                f if f == PatchOp::PatchAfter as i16 => {
                    if ttype != TType::Map {
                        return Err(PatchError::FieldTypeMismatch {
                            op: fid,
                            expected: TType::Map,
                            actual: ttype,
                        });
                    }
                    let (kt, vt, len) = r.read_map_header()?;
                    if len > 0 {
                        if kt != KC::TTYPE {
                            return Err(PatchError::HeterogeneousContainer {
                                expected: KC::TTYPE,
                                actual: kt,
                            });
                        }
                        if vt != TType::Struct {
                            return Err(PatchError::FieldTypeMismatch {
                                op: fid,
                                expected: TType::Struct,
                                actual: vt,
                            });
                        }
                        for _ in 0..len {
                            let k = KC::decode_value(r)?;
                            let p = VP::decode_compact(r)?;
                            patch.patch_after.insert(k, p);
                        }
                    }
                }
                f if f == PatchOp::EnsureStruct as i16 => {
                    patch.add = MapCodec::<KC, VC>::decode_field(ttype, bool_val, r)?;
                }
                f if f == PatchOp::Remove as i16 => {
                    patch.remove = SetCodec::<KC>::decode_field(ttype, bool_val, r)?;
                }
                f if f == PatchOp::Put as i16 => {
                    patch.put = MapCodec::<KC, VC>::decode_field(ttype, bool_val, r)?;
                }
                unknown => {
                    return Err(PatchError::UnknownPatchOp {
                        patch_kind: "StaticMapPatch",
                        field_id: unknown,
                    });
                }
            }
        }
        r.end_struct(saved);
        if let Some(assigned) = patch.assign.take() {
            let mut clean = Self::new();
            clean.assign(&assigned)?;
            return Ok(clean);
        }
        Ok(patch)
    }

    fn apply_compact_field(
        prior: Option<&Self>,
        after: Option<&Self>,
        field_id: i16,
        ttype: TType,
        bool_val: Option<bool>,
        r: &mut CompactReader<'_>,
        w: &mut CompactWriter,
    ) -> Result<(), PatchError> {
        let mut val = MapCodec::<KC, VC>::decode_field(ttype, bool_val, r)?;
        if let Some(p) = prior {
            p.apply_in_place(&mut val)?;
        }
        if let Some(p) = after {
            p.apply_in_place(&mut val)?;
        }
        MapCodec::<KC, VC>::encode_field(&val, field_id, w);
        Ok(())
    }
}

/// Concrete static patch wrapping a `@rust.Box` field (`Box<P::Value>`),
/// dereferencing transparently to `P`.
#[derive(Debug, Clone, Default)]
pub struct StaticBoxPatch<P> {
    inner: Box<P>,
}

impl<P> std::ops::Deref for StaticBoxPatch<P> {
    type Target = P;

    #[inline]
    fn deref(&self) -> &P {
        &self.inner
    }
}

impl<P> std::ops::DerefMut for StaticBoxPatch<P> {
    #[inline]
    fn deref_mut(&mut self) -> &mut P {
        &mut self.inner
    }
}

impl<P: StaticFieldPatch> StaticFieldPatch for StaticBoxPatch<P> {
    type Value = Box<P::Value>;

    #[inline]
    fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    #[inline]
    fn min_safe_patch_version(&self) -> i32 {
        self.inner.min_safe_patch_version()
    }

    #[inline]
    fn assign_value(&mut self, value: &Box<P::Value>) -> Result<(), PatchError> {
        self.inner.assign_value(value.as_ref())
    }

    #[inline]
    fn apply_in_place(&self, value: &mut Box<P::Value>) -> Result<(), PatchError> {
        self.inner.apply_in_place(value.as_mut())
    }

    #[inline]
    fn merge_from(&mut self, other: &Self) -> Result<(), PatchError> {
        self.inner.merge_from(&other.inner)
    }

    #[inline]
    fn encode_compact(&self, w: &mut CompactWriter) {
        self.inner.encode_compact(w);
    }

    #[inline]
    fn decode_compact(r: &mut CompactReader<'_>) -> Result<Self, PatchError> {
        Ok(Self {
            inner: Box::new(P::decode_compact(r)?),
        })
    }

    #[inline]
    fn apply_compact_field(
        prior: Option<&Self>,
        after: Option<&Self>,
        field_id: i16,
        ttype: TType,
        bool_val: Option<bool>,
        r: &mut CompactReader<'_>,
        w: &mut CompactWriter,
    ) -> Result<(), PatchError> {
        P::apply_compact_field(
            prior.map(|p| p.inner.as_ref()),
            after.map(|p| p.inner.as_ref()),
            field_id,
            ttype,
            bool_val,
            r,
            w,
        )
    }
}

/// Concrete static patch for `@patch.AssignOnlyPatch` fields.
pub struct StaticAssignOnlyPatch<C: ValueCodecMarker> {
    assign: Option<C::Value>,
    clear: bool,
}

impl<C: ValueCodecMarker> std::fmt::Debug for StaticAssignOnlyPatch<C>
where
    C::Value: std::fmt::Debug,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StaticAssignOnlyPatch")
            .field("assign", &self.assign)
            .field("clear", &self.clear)
            .finish()
    }
}

impl<C: ValueCodecMarker> Default for StaticAssignOnlyPatch<C> {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl<C: ValueCodecMarker> Clone for StaticAssignOnlyPatch<C>
where
    C::Value: Clone,
{
    fn clone(&self) -> Self {
        Self {
            assign: self.assign.clone(),
            clear: self.clear,
        }
    }
}

impl<C: ValueCodecMarker> StaticAssignOnlyPatch<C> {
    /// Creates an empty no-op assign-only patch.
    #[inline]
    pub const fn new() -> Self {
        Self {
            assign: None,
            clear: false,
        }
    }

    /// Clears the target to its default value.
    #[inline]
    pub fn clear(&mut self) {
        self.assign = None;
        self.clear = true;
    }
}

impl<C: ValueCodecMarker> StaticAssignOnlyPatch<C>
where
    C::Value: Clone,
{
    /// Replaces the target value with `value`.
    #[inline]
    pub fn assign(&mut self, value: &C::Value) -> Result<(), PatchError> {
        self.assign = Some(value.clone());
        self.clear = false;
        Ok(())
    }
}

impl<C: ValueCodecMarker> StaticFieldPatch for StaticAssignOnlyPatch<C>
where
    C::Value: Clone + Default,
{
    type Value = C::Value;

    #[inline]
    fn is_empty(&self) -> bool {
        self.assign.is_none() && !self.clear
    }

    #[inline]
    fn assign_value(&mut self, value: &C::Value) -> Result<(), PatchError> {
        self.assign(value)
    }

    #[inline]
    fn apply_in_place(&self, value: &mut C::Value) -> Result<(), PatchError> {
        if let Some(ref a) = self.assign {
            value.clone_from(a);
            return Ok(());
        }
        if self.clear {
            *value = C::Value::default();
        }
        Ok(())
    }

    #[inline]
    fn merge_from(&mut self, other: &Self) -> Result<(), PatchError> {
        if let Some(ref a) = other.assign {
            return self.assign(a);
        }
        if other.clear {
            self.clear();
        }
        Ok(())
    }

    fn encode_compact(&self, w: &mut CompactWriter) {
        let saved = w.begin_struct();
        if let Some(ref a) = self.assign {
            C::encode_field(a, PatchOp::Assign as i16, w);
            w.end_struct(saved);
            return;
        }
        if self.clear {
            w.write_bool_field(PatchOp::Clear as i16, true);
        }
        w.end_struct(saved);
    }

    #[inline(never)]
    fn decode_compact(r: &mut CompactReader<'_>) -> Result<Self, PatchError> {
        let saved = r.begin_struct()?;
        let mut patch = Self::new();
        while let Some((fid, ttype, bool_val)) = r.read_field_begin()? {
            match fid {
                f if f == PatchOp::Assign as i16 => {
                    patch.assign = Some(C::decode_field(ttype, bool_val, r)?);
                }
                f if f == PatchOp::Clear as i16 => {
                    patch.clear = bool::decode_compact_field(ttype, bool_val, r)?;
                }
                unknown => {
                    return Err(PatchError::UnknownPatchOp {
                        patch_kind: "StaticAssignOnlyPatch",
                        field_id: unknown,
                    });
                }
            }
        }
        r.end_struct(saved);
        if patch.assign.is_some() {
            patch.clear = false;
        }
        Ok(patch)
    }

    fn apply_compact_field(
        prior: Option<&Self>,
        after: Option<&Self>,
        field_id: i16,
        ttype: TType,
        bool_val: Option<bool>,
        r: &mut CompactReader<'_>,
        w: &mut CompactWriter,
    ) -> Result<(), PatchError> {
        let mut val = C::decode_field(ttype, bool_val, r)?;
        if let Some(p) = prior {
            p.apply_in_place(&mut val)?;
        }
        if let Some(p) = after {
            p.apply_in_place(&mut val)?;
        }
        C::encode_field(&val, field_id, w);
        Ok(())
    }
}

/// Concrete static patch for a Thrift `AnyStruct` field (SafePatch v1 + v2).
#[derive(Debug, Clone, Default)]
pub struct StaticAnyPatch {
    inner: AnyPatch,
}

impl StaticAnyPatch {
    /// Creates an empty no-op `Any` patch.
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }

    /// Replaces the stored `Any` with `value` (v1).
    pub fn assign(&mut self, value: &ThriftAny) -> Result<(), PatchError> {
        self.inner.assign(encode_thrift_object(value)?);
        Ok(())
    }

    /// Clears the stored `Any` (v1).
    pub fn clear(&mut self) {
        self.inner.clear();
    }

    /// Ensures the stored `Any` holds `default_any`'s type (upgrades SafePatch to v2).
    pub fn ensure_any(&mut self, default_any: &ThriftAny) -> Result<(), PatchError> {
        self.inner.ensure_any(encode_thrift_object(default_any)?);
        Ok(())
    }

    /// Replaces the stored `Any` with a Compact-packed Thrift `struct` value (v1).
    pub fn assign_typed<T: SerializeRef + GetUri>(&mut self, value: &T) -> Result<(), PatchError> {
        let packed = crate::pack_any(value)?;
        self.assign(&packed)
    }

    /// Replaces the stored `Any` with a Compact-packed Thrift `union` value (v1).
    pub fn assign_union_typed<T: SerializeRef + GetUri>(
        &mut self,
        value: &T,
    ) -> Result<(), PatchError> {
        let packed = crate::pack_union_any(value)?;
        self.assign(&packed)
    }

    /// Ensures the stored `Any` holds a `struct` of type `T`, initializing with
    /// `default_value` if absent or holding another type (v2).
    pub fn ensure_typed<T: SerializeRef + GetUri>(
        &mut self,
        default_value: &T,
    ) -> Result<(), PatchError> {
        let packed = crate::pack_any(default_value)?;
        self.ensure_any(&packed)
    }

    /// Ensures the stored `Any` holds a `union` of type `T`, initializing with
    /// `default_value` if absent or holding another type (v2).
    pub fn ensure_union_typed<T: SerializeRef + GetUri>(
        &mut self,
        default_value: &T,
    ) -> Result<(), PatchError> {
        let packed = crate::pack_union_any(default_value)?;
        self.ensure_any(&packed)
    }

    /// Applies typed `patch` conditionally when the `Any` currently holds Thrift `struct` `T` (v2).
    pub fn patch_if_type_is<T, P>(&mut self, patch: &P) -> Result<(), PatchError>
    where
        T: GetUri,
        P: StaticFieldPatch<Value = T>,
    {
        self.patch_if_type_is_with_kind::<T, P>(crate::AnyTypeKind::Struct, patch)
    }

    /// Applies typed `patch` conditionally when the `Any` currently holds Thrift `union` `T` (v2).
    pub fn patch_if_union_type_is<T, P>(&mut self, patch: &P) -> Result<(), PatchError>
    where
        T: GetUri,
        P: StaticFieldPatch<Value = T>,
    {
        self.patch_if_type_is_with_kind::<T, P>(crate::AnyTypeKind::Union, patch)
    }

    fn patch_if_type_is_with_kind<T, P>(
        &mut self,
        kind: crate::AnyTypeKind,
        patch: &P,
    ) -> Result<(), PatchError>
    where
        T: GetUri,
        P: StaticFieldPatch<Value = T>,
    {
        if patch.is_empty() {
            return Ok(());
        }
        let any_type = crate::thrift_type_for_uri(T::uri(), kind)?;
        let type_obj = encode_thrift_object(&any_type)?;
        let mut w = CompactWriter::new();
        patch.encode_compact(&mut w);
        let patch_obj = fbthrift_patch::protocol::decode_compact_object(&w.into_bytes())?;
        let dyn_patch = fbthrift_patch::DynamicPatch::from_object(&patch_obj)?;
        self.inner.patch_if_type_is(type_obj, dyn_patch)
    }

    /// Applies this `Any` patch in place to `value`.
    pub fn apply(&self, value: &mut ThriftAny) -> Result<(), PatchError> {
        <Self as StaticFieldPatch>::apply_in_place(self, value)
    }

    /// Returns a patched copy of `value`.
    pub fn apply_copy(&self, value: &ThriftAny) -> Result<ThriftAny, PatchError> {
        let mut copy = value.clone();
        self.apply(&mut copy)?;
        Ok(copy)
    }
}

impl StaticFieldPatch for StaticAnyPatch {
    type Value = ThriftAny;

    fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    fn min_safe_patch_version(&self) -> i32 {
        self.inner.min_safe_patch_version()
    }

    fn assign_value(&mut self, value: &ThriftAny) -> Result<(), PatchError> {
        self.assign(value)
    }

    fn apply_in_place(&self, value: &mut ThriftAny) -> Result<(), PatchError> {
        let mut obj = encode_thrift_object(value)?;
        self.inner.apply(&mut obj)?;
        *value = decode_thrift_object(&obj)?;
        Ok(())
    }

    fn merge_from(&mut self, other: &Self) -> Result<(), PatchError> {
        self.inner.merge(&other.inner)
    }

    fn encode_compact(&self, w: &mut CompactWriter) {
        w.write_protocol_object(&self.inner.to_object());
    }

    fn decode_compact(r: &mut CompactReader<'_>) -> Result<Self, PatchError> {
        let obj = r.read_protocol_object()?;
        Ok(Self {
            inner: AnyPatch::from_object(&obj)?,
        })
    }

    fn apply_compact_field(
        prior: Option<&Self>,
        after: Option<&Self>,
        field_id: i16,
        ttype: TType,
        bool_val: Option<bool>,
        r: &mut CompactReader<'_>,
        w: &mut CompactWriter,
    ) -> Result<(), PatchError> {
        let mut val = ThriftStructCodec::<ThriftAny>::decode_field(ttype, bool_val, r)?;
        if let Some(p) = prior {
            p.apply_in_place(&mut val)?;
        }
        if let Some(p) = after {
            p.apply_in_place(&mut val)?;
        }
        ThriftStructCodec::<ThriftAny>::encode_field(&val, field_id, w);
        Ok(())
    }
}

/// Zero-copy streaming Compact struct apply helper for generated static struct/union patches.
///
/// Untouched fields (including arbitrarily large unknown fields) are forwarded as raw
/// uncopied slices without decoding or allocating.
#[expect(clippy::too_many_arguments, reason = "streaming static struct patch")]
pub fn apply_static_compact_struct<FRemove, FIsTouched, FApplyField, FEnsureMissing>(
    bytes: &[u8],
    is_union: bool,
    union_ensure_id: Option<i16>,
    ensure_ids: &[i16],
    is_removed: FRemove,
    is_touched: FIsTouched,
    apply_field: FApplyField,
    write_missing_ensure: FEnsureMissing,
) -> Result<Vec<u8>, PatchError>
where
    FRemove: Fn(i16) -> bool,
    FIsTouched: Fn(i16) -> bool,
    FApplyField: FnMut(
        i16,
        TType,
        Option<bool>,
        &mut CompactReader<'_>,
        &mut CompactWriter,
    ) -> Result<(), PatchError>,
    FEnsureMissing: FnMut(i16, &mut CompactWriter) -> Result<(), PatchError>,
{
    let mut out = Vec::with_capacity(bytes.len() + 32);
    apply_static_compact_struct_into(
        bytes,
        is_union,
        union_ensure_id,
        ensure_ids,
        is_removed,
        is_touched,
        apply_field,
        write_missing_ensure,
        &mut out,
    )?;
    Ok(out)
}

/// Streaming Compact struct apply appending into a caller-owned `out` buffer so repeated
/// calls reuse existing allocation capacity with zero page-fault overhead.
#[expect(clippy::too_many_arguments, reason = "streaming static struct patch")]
pub fn apply_static_compact_struct_into<FRemove, FIsTouched, FApplyField, FEnsureMissing>(
    bytes: &[u8],
    is_union: bool,
    union_ensure_id: Option<i16>,
    ensure_ids: &[i16],
    is_removed: FRemove,
    is_touched: FIsTouched,
    mut apply_field: FApplyField,
    mut write_missing_ensure: FEnsureMissing,
    out: &mut Vec<u8>,
) -> Result<(), PatchError>
where
    FRemove: Fn(i16) -> bool,
    FIsTouched: Fn(i16) -> bool,
    FApplyField: FnMut(
        i16,
        TType,
        Option<bool>,
        &mut CompactReader<'_>,
        &mut CompactWriter,
    ) -> Result<(), PatchError>,
    FEnsureMissing: FnMut(i16, &mut CompactWriter) -> Result<(), PatchError>,
{
    out.clear();
    let union_switch_to = if is_union
        && let Some(uid) = union_ensure_id
        && (is_removed(uid) || !CompactReader::struct_has_field(bytes, uid)?)
    {
        Some(uid)
    } else {
        None
    };

    let mut r = CompactReader::new(bytes);
    let mut w = CompactWriter::from_vec(std::mem::take(out));
    let r_saved = r.begin_struct()?;
    let w_saved = w.begin_struct();

    let mut seen_bits: u64 = 0;
    let mut seen_overflow: Vec<bool> = if ensure_ids.len() > 64 {
        vec![false; ensure_ids.len()]
    } else {
        Vec::new()
    };

    let res: Result<(), PatchError> = (|| {
        while let Some((fid, ttype, bool_val)) = r.read_field_begin()? {
            let switching_union = union_switch_to.is_some_and(|uid| uid != fid);
            let removed = is_removed(fid) || switching_union;
            if !removed && !ensure_ids.is_empty() {
                for (idx, &eid) in ensure_ids.iter().enumerate() {
                    if eid == fid {
                        if seen_overflow.is_empty() {
                            seen_bits |= 1_u64 << idx;
                        } else {
                            seen_overflow[idx] = true;
                        }
                        break;
                    }
                }
            }
            if removed {
                if bool_val.is_none() {
                    r.skip_value(ttype)?;
                }
                continue;
            }
            if !is_touched(fid) {
                if let Some(b) = bool_val {
                    w.write_bool_field(fid, b);
                } else {
                    let raw = r.read_raw_value_slice(ttype)?;
                    w.write_field_header(fid, ttype);
                    w.write_raw_bytes(raw);
                }
                continue;
            }
            apply_field(fid, ttype, bool_val, &mut r, &mut w)?;
        }

        r.end_struct(r_saved);
        r.ensure_eof()?;

        for (idx, &eid) in ensure_ids.iter().enumerate() {
            let seen = if seen_overflow.is_empty() {
                (seen_bits & (1_u64 << idx)) != 0
            } else {
                seen_overflow[idx]
            };
            if !seen {
                write_missing_ensure(eid, &mut w)?;
            }
        }
        w.end_struct(w_saved);
        Ok(())
    })();

    *out = w.into_bytes();
    res
}

/// True zero-copy chunked streaming Compact struct apply returning a [`CompactPatchOutput`].
///
/// Untouched fields (including arbitrarily large unknown fields) are borrowed directly
/// from `bytes` without copying or allocating, matching C++ `folly::IOBuf` chain semantics
/// in safe Rust.
#[expect(clippy::too_many_arguments, reason = "streaming static struct patch")]
pub fn apply_static_compact_struct_chunks<'a, FRemove, FIsTouched, FApplyField, FEnsureMissing>(
    bytes: &'a [u8],
    is_union: bool,
    union_ensure_id: Option<i16>,
    ensure_ids: &[i16],
    is_removed: FRemove,
    is_touched: FIsTouched,
    mut apply_field: FApplyField,
    mut write_missing_ensure: FEnsureMissing,
) -> Result<CompactPatchOutput<'a>, PatchError>
where
    FRemove: Fn(i16) -> bool,
    FIsTouched: Fn(i16) -> bool,
    FApplyField: FnMut(
        i16,
        TType,
        Option<bool>,
        &mut CompactReader<'a>,
        &mut CompactWriter,
    ) -> Result<(), PatchError>,
    FEnsureMissing: FnMut(i16, &mut CompactWriter) -> Result<(), PatchError>,
{
    let union_switch_to = if is_union
        && let Some(uid) = union_ensure_id
        && (is_removed(uid) || !CompactReader::struct_has_field(bytes, uid)?)
    {
        Some(uid)
    } else {
        None
    };

    let mut r = CompactReader::new(bytes);
    let mut output = CompactPatchOutput::new(bytes, 128);
    let mut w = CompactWriter::from_vec(output.take_owned_buf());
    let r_saved = r.begin_struct()?;
    let w_saved = w.begin_struct();

    let mut seen_bits: u64 = 0;
    let mut seen_overflow: Vec<bool> = if ensure_ids.len() > 64 {
        vec![false; ensure_ids.len()]
    } else {
        Vec::new()
    };

    loop {
        let field_start = r.position();
        let prev_in_id = r.last_field_id();
        let Some((fid, ttype, bool_val)) = r.read_field_begin()? else {
            break;
        };
        let switching_union = union_switch_to.is_some_and(|uid| uid != fid);
        let removed = is_removed(fid) || switching_union;
        if !removed && !ensure_ids.is_empty() {
            for (idx, &eid) in ensure_ids.iter().enumerate() {
                if eid == fid {
                    if seen_overflow.is_empty() {
                        seen_bits |= 1_u64 << idx;
                    } else {
                        seen_overflow[idx] = true;
                    }
                    break;
                }
            }
        }
        if removed {
            if bool_val.is_none() {
                r.skip_value(ttype)?;
            }
            continue;
        }
        if !is_touched(fid) {
            let val_start = r.position();
            if bool_val.is_none() {
                r.skip_value(ttype)?;
            }
            let val_end = r.position();
            if prev_in_id == w.last_field_id() {
                // Header delta matches verbatim: borrow header + value as one contiguous span.
                output.push_borrowed(field_start, val_end);
                w.set_last_field_id(fid);
            } else {
                // Re-encode only the 1-3 byte field header into owned staging, borrow value bytes.
                let owned_start = w.len();
                if let Some(b) = bool_val {
                    w.write_bool_field(fid, b);
                } else {
                    w.write_field_header(fid, ttype);
                }
                output.push_owned_range(owned_start, w.len());
                if bool_val.is_none() {
                    output.push_borrowed(val_start, val_end);
                }
            }
            continue;
        }
        let owned_start = w.len();
        apply_field(fid, ttype, bool_val, &mut r, &mut w)?;
        output.push_owned_range(owned_start, w.len());
    }

    r.end_struct(r_saved);
    r.ensure_eof()?;

    let tail_start = w.len();
    for (idx, &eid) in ensure_ids.iter().enumerate() {
        let seen = if seen_overflow.is_empty() {
            (seen_bits & (1_u64 << idx)) != 0
        } else {
            seen_overflow[idx]
        };
        if !seen {
            write_missing_ensure(eid, &mut w)?;
        }
    }
    w.end_struct(w_saved);
    output.push_owned_range(tail_start, w.len());
    output.set_owned_buf(w.into_bytes());
    Ok(output)
}

/// Validates a SafePatch header `version` without allocating a `SafePatchEnvelope`.
#[inline]
pub fn validate_safe_patch_version(version: i32) -> Result<(), PatchError> {
    if !(1..=fbthrift_patch::MAX_SAFE_PATCH_VERSION).contains(&version) {
        return Err(PatchError::UnsupportedSafePatchVersion {
            version,
            max_supported: fbthrift_patch::MAX_SAFE_PATCH_VERSION,
        });
    }
    Ok(())
}

/// Validates that `bytes` is a complete Compact-encoded struct with no trailing bytes.
#[inline]
pub fn validate_compact_struct_eof(bytes: &[u8]) -> Result<(), PatchError> {
    let mut r = CompactReader::new(bytes);
    let _ = r.read_raw_struct_slice()?;
    r.ensure_eof()
}
