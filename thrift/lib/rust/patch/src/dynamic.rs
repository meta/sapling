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

//! Unified schema-less [`DynamicPatch`] with canonical wire classification,
//! ambiguous patch promotion, and object diffing.

use std::collections::BTreeSet;

use crate::PatchError;
use crate::PatchOp;
use crate::SafePatchEnvelope;
use crate::any_patch::AnyPatch;
use crate::container::ListPatch;
use crate::container::MapPatch;
use crate::container::SetPatch;
use crate::primitive::BinaryPatch;
use crate::primitive::BoolPatch;
use crate::primitive::BytePatch;
use crate::primitive::DoublePatch;
use crate::primitive::FloatPatch;
use crate::primitive::I16Patch;
use crate::primitive::I32Patch;
use crate::primitive::I64Patch;
use crate::primitive::StringPatch;
use crate::protocol::decode_compact_object;
use crate::protocol::encode_compact_object;
use crate::structured::StructPatch;
use crate::structured::UnionPatch;
use crate::value::OrderedF32;
use crate::value::OrderedF64;
use crate::value::ProtocolObject;
use crate::value::ProtocolValue;
use crate::value::TType;

/// Schema-less dynamic patch representing any Thrift patch type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DynamicPatch {
    /// Ambiguous or empty wire patch (e.g. `{ clear: true }`, `{ assign: object }`,
    /// `{ patchPrior: ... }`, `{ remove: set }`) before target type disambiguation.
    Unknown(ProtocolObject),
    /// Boolean patch.
    Bool(BoolPatch),
    /// Signed 8-bit integer patch.
    Byte(BytePatch),
    /// Signed 16-bit integer patch.
    I16(I16Patch),
    /// Signed 32-bit integer (or enum) patch.
    I32(I32Patch),
    /// Signed 64-bit integer patch.
    I64(I64Patch),
    /// 32-bit float patch.
    Float(FloatPatch),
    /// 64-bit float patch.
    Double(DoublePatch),
    /// Binary / string patch (identical wire representation).
    Binary(BinaryPatch),
    /// List patch.
    List(ListPatch),
    /// Set patch.
    Set(SetPatch),
    /// Map patch.
    Map(Box<MapPatch>),
    /// Struct patch.
    Struct(Box<StructPatch>),
    /// Union patch.
    Union(Box<UnionPatch>),
    /// Thrift `AnyStruct` patch.
    Any(Box<AnyPatch>),
}

impl Default for DynamicPatch {
    fn default() -> Self {
        Self::Unknown(ProtocolObject::new())
    }
}

impl DynamicPatch {
    /// Creates an empty no-op `DynamicPatch`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a `DynamicPatch` that assigns `value`.
    pub fn from_assign(value: ProtocolValue) -> Self {
        match value {
            ProtocolValue::Bool(v) => Self::Bool(BoolPatch::from_assign(v)),
            ProtocolValue::Byte(v) => Self::Byte(BytePatch::from_assign(v)),
            ProtocolValue::I16(v) => Self::I16(I16Patch::from_assign(v)),
            ProtocolValue::I32(v) => Self::I32(I32Patch::from_assign(v)),
            ProtocolValue::I64(v) => Self::I64(I64Patch::from_assign(v)),
            ProtocolValue::Float(OrderedF32(v)) => Self::Float(FloatPatch::from_assign(v)),
            ProtocolValue::Double(OrderedF64(v)) => Self::Double(DoublePatch::from_assign(v)),
            ProtocolValue::Binary(v) => Self::Binary(BinaryPatch::from_assign(v)),
            ProtocolValue::List(l) => {
                let mut p = ListPatch::new();
                if p.assign(l.clone()).is_ok() {
                    Self::List(p)
                } else {
                    let mut obj = ProtocolObject::new();
                    obj.insert(PatchOp::Assign as i16, ProtocolValue::List(l));
                    Self::Unknown(obj)
                }
            }
            ProtocolValue::Set(s) => {
                let mut p = SetPatch::new();
                if p.assign(s.clone()).is_ok() {
                    Self::Set(p)
                } else {
                    let mut obj = ProtocolObject::new();
                    obj.insert(PatchOp::Assign as i16, ProtocolValue::Set(s));
                    Self::Unknown(obj)
                }
            }
            ProtocolValue::Map(m) => {
                let mut p = MapPatch::new();
                if p.assign(m.clone()).is_ok() {
                    Self::Map(Box::new(p))
                } else {
                    let mut obj = ProtocolObject::new();
                    obj.insert(PatchOp::Assign as i16, ProtocolValue::Map(m));
                    Self::Unknown(obj)
                }
            }
            ProtocolValue::Object(o) => {
                let mut obj = ProtocolObject::new();
                obj.insert(PatchOp::Assign as i16, ProtocolValue::Object(o));
                Self::Unknown(obj)
            }
        }
    }

    /// Returns `true` if this patch performs no operations.
    pub fn is_empty(&self) -> bool {
        match self {
            Self::Unknown(o) => o.is_empty(),
            Self::Bool(p) => p.is_empty(),
            Self::Byte(p) => p.is_empty(),
            Self::I16(p) => p.is_empty(),
            Self::I32(p) => p.is_empty(),
            Self::I64(p) => p.is_empty(),
            Self::Float(p) => p.is_empty(),
            Self::Double(p) => p.is_empty(),
            Self::Binary(p) => p.is_empty(),
            Self::List(p) => p.is_empty(),
            Self::Set(p) => p.is_empty(),
            Self::Map(p) => p.is_empty(),
            Self::Struct(p) => p.is_empty(),
            Self::Union(p) => p.is_empty(),
            Self::Any(p) => p.is_empty(),
        }
    }

    /// Returns the minimum SafePatch wire version required (`1` or `2`).
    pub fn min_safe_patch_version(&self) -> i32 {
        match self {
            Self::Map(p) => p.min_safe_patch_version(),
            Self::Struct(p) => p.min_safe_patch_version(),
            Self::Union(p) => p.min_safe_patch_version(),
            Self::Any(p) => p.min_safe_patch_version(),
            Self::Unknown(obj) => {
                let mut ver = 1;
                for op in [PatchOp::PatchPrior as i16, PatchOp::PatchAfter as i16] {
                    if let Some(ProtocolValue::Object(fields)) = obj.get(op) {
                        for val in fields.fields.values() {
                            if let ProtocolValue::Object(sub) = val
                                && let Ok(dp) = Self::from_object(sub)
                            {
                                ver = ver.max(dp.min_safe_patch_version());
                            }
                        }
                    }
                }
                ver
            }
            _ => 1,
        }
    }

    /// Returns a mutable reference as a [`BoolPatch`], promoting from [`Self::Unknown`] if needed.
    pub fn as_bool_mut(&mut self) -> Result<&mut BoolPatch, PatchError> {
        if let Self::Unknown(obj) = self {
            *self = Self::Bool(BoolPatch::from_object(obj)?);
        }
        match self {
            Self::Bool(p) => Ok(p),
            other => Err(PatchError::IncompatiblePatchKind {
                expected: "BoolPatch",
                actual: other.kind_name(),
            }),
        }
    }

    /// Returns a mutable reference as a [`BytePatch`], promoting from [`Self::Unknown`] if needed.
    pub fn as_byte_mut(&mut self) -> Result<&mut BytePatch, PatchError> {
        if let Self::Unknown(obj) = self {
            *self = Self::Byte(BytePatch::from_object(obj)?);
        }
        match self {
            Self::Byte(p) => Ok(p),
            other => Err(PatchError::IncompatiblePatchKind {
                expected: "BytePatch",
                actual: other.kind_name(),
            }),
        }
    }

    /// Returns a mutable reference as an [`I16Patch`], promoting from [`Self::Unknown`] if needed.
    pub fn as_i16_mut(&mut self) -> Result<&mut I16Patch, PatchError> {
        if let Self::Unknown(obj) = self {
            *self = Self::I16(I16Patch::from_object(obj)?);
        }
        match self {
            Self::I16(p) => Ok(p),
            other => Err(PatchError::IncompatiblePatchKind {
                expected: "I16Patch",
                actual: other.kind_name(),
            }),
        }
    }

    /// Returns a mutable reference as an [`I32Patch`], promoting from [`Self::Unknown`] if needed.
    pub fn as_i32_mut(&mut self) -> Result<&mut I32Patch, PatchError> {
        if let Self::Unknown(obj) = self {
            *self = Self::I32(I32Patch::from_object(obj)?);
        }
        match self {
            Self::I32(p) => Ok(p),
            other => Err(PatchError::IncompatiblePatchKind {
                expected: "I32Patch",
                actual: other.kind_name(),
            }),
        }
    }

    /// Returns a mutable reference as an [`I64Patch`], promoting from [`Self::Unknown`] if needed.
    pub fn as_i64_mut(&mut self) -> Result<&mut I64Patch, PatchError> {
        if let Self::Unknown(obj) = self {
            *self = Self::I64(I64Patch::from_object(obj)?);
        }
        match self {
            Self::I64(p) => Ok(p),
            other => Err(PatchError::IncompatiblePatchKind {
                expected: "I64Patch",
                actual: other.kind_name(),
            }),
        }
    }

    /// Returns a mutable reference as a [`FloatPatch`], promoting from [`Self::Unknown`] if needed.
    pub fn as_float_mut(&mut self) -> Result<&mut FloatPatch, PatchError> {
        if let Self::Unknown(obj) = self {
            *self = Self::Float(FloatPatch::from_object(obj)?);
        }
        match self {
            Self::Float(p) => Ok(p),
            other => Err(PatchError::IncompatiblePatchKind {
                expected: "FloatPatch",
                actual: other.kind_name(),
            }),
        }
    }

    /// Returns a mutable reference as a [`DoublePatch`], promoting from [`Self::Unknown`] if needed.
    pub fn as_double_mut(&mut self) -> Result<&mut DoublePatch, PatchError> {
        if let Self::Unknown(obj) = self {
            *self = Self::Double(DoublePatch::from_object(obj)?);
        }
        match self {
            Self::Double(p) => Ok(p),
            other => Err(PatchError::IncompatiblePatchKind {
                expected: "DoublePatch",
                actual: other.kind_name(),
            }),
        }
    }

    /// Returns a mutable reference as a [`BinaryPatch`], promoting from [`Self::Unknown`] if needed.
    pub fn as_binary_mut(&mut self) -> Result<&mut BinaryPatch, PatchError> {
        if let Self::Unknown(obj) = self {
            *self = Self::Binary(BinaryPatch::from_object(obj)?);
        }
        match self {
            Self::Binary(p) => Ok(p),
            other => Err(PatchError::IncompatiblePatchKind {
                expected: "BinaryPatch",
                actual: other.kind_name(),
            }),
        }
    }

    /// Returns a mutable reference as a [`ListPatch`], promoting from [`Self::Unknown`] if needed.
    pub fn as_list_mut(&mut self) -> Result<&mut ListPatch, PatchError> {
        if let Self::Unknown(obj) = self {
            *self = Self::List(ListPatch::from_object(obj)?);
        }
        match self {
            Self::List(p) => Ok(p),
            other => Err(PatchError::IncompatiblePatchKind {
                expected: "ListPatch",
                actual: other.kind_name(),
            }),
        }
    }

    /// Returns a mutable reference as a [`SetPatch`], promoting from [`Self::Unknown`] if needed.
    pub fn as_set_mut(&mut self) -> Result<&mut SetPatch, PatchError> {
        if let Self::Unknown(obj) = self {
            *self = Self::Set(SetPatch::from_object(obj)?);
        }
        match self {
            Self::Set(p) => Ok(p),
            other => Err(PatchError::IncompatiblePatchKind {
                expected: "SetPatch",
                actual: other.kind_name(),
            }),
        }
    }

    /// Returns a mutable reference as a [`MapPatch`], promoting from [`Self::Unknown`] if needed.
    pub fn as_map_mut(&mut self) -> Result<&mut MapPatch, PatchError> {
        if let Self::Unknown(obj) = self {
            *self = Self::Map(Box::new(MapPatch::from_object(obj)?));
        }
        match self {
            Self::Map(p) => Ok(p),
            other => Err(PatchError::IncompatiblePatchKind {
                expected: "MapPatch",
                actual: other.kind_name(),
            }),
        }
    }

    /// Returns a mutable reference as a [`StructPatch`], promoting from [`Self::Unknown`] if needed.
    pub fn as_struct_mut(&mut self) -> Result<&mut StructPatch, PatchError> {
        if let Self::Unknown(obj) = self {
            *self = Self::Struct(Box::new(StructPatch::from_object(obj)?));
        }
        match self {
            Self::Struct(p) => Ok(p),
            other => Err(PatchError::IncompatiblePatchKind {
                expected: "StructPatch",
                actual: other.kind_name(),
            }),
        }
    }

    /// Returns a mutable reference as a [`UnionPatch`], promoting from [`Self::Unknown`] if needed.
    pub fn as_union_mut(&mut self) -> Result<&mut UnionPatch, PatchError> {
        if let Self::Unknown(obj) = self {
            *self = Self::Union(Box::new(UnionPatch::from_object(obj)?));
        }
        match self {
            Self::Union(p) => Ok(p),
            other => Err(PatchError::IncompatiblePatchKind {
                expected: "UnionPatch",
                actual: other.kind_name(),
            }),
        }
    }

    /// Returns a mutable reference as an [`AnyPatch`], promoting from [`Self::Unknown`] if needed.
    pub fn as_any_mut(&mut self) -> Result<&mut AnyPatch, PatchError> {
        if let Self::Unknown(obj) = self {
            *self = Self::Any(Box::new(AnyPatch::from_object(obj)?));
        }
        match self {
            Self::Any(p) => Ok(p),
            other => Err(PatchError::IncompatiblePatchKind {
                expected: "AnyPatch",
                actual: other.kind_name(),
            }),
        }
    }

    /// Returns a short static kind label for diagnostics.
    pub const fn kind_name(&self) -> &'static str {
        match self {
            Self::Unknown(_) => "UnknownPatch",
            Self::Bool(_) => "BoolPatch",
            Self::Byte(_) => "BytePatch",
            Self::I16(_) => "I16Patch",
            Self::I32(_) => "I32Patch",
            Self::I64(_) => "I64Patch",
            Self::Float(_) => "FloatPatch",
            Self::Double(_) => "DoublePatch",
            Self::Binary(_) => "BinaryPatch",
            Self::List(_) => "ListPatch",
            Self::Set(_) => "SetPatch",
            Self::Map(_) => "MapPatch",
            Self::Struct(_) => "StructPatch",
            Self::Union(_) => "UnionPatch",
            Self::Any(_) => "AnyPatch",
        }
    }

    /// Applies this patch in place to `value`.
    pub fn apply(&self, value: &mut ProtocolValue) -> Result<(), PatchError> {
        match self {
            Self::Unknown(obj) => apply_unknown(obj, value),
            Self::Bool(p) => match value {
                ProtocolValue::Bool(v) => {
                    p.apply(v);
                    Ok(())
                }
                other => Err(PatchError::IncompatibleTargetValue {
                    patch_kind: "BoolPatch",
                    actual: other.ttype(),
                }),
            },
            Self::Byte(p) => match value {
                ProtocolValue::Byte(v) => {
                    p.apply(v);
                    Ok(())
                }
                other => Err(PatchError::IncompatibleTargetValue {
                    patch_kind: "BytePatch",
                    actual: other.ttype(),
                }),
            },
            Self::I16(p) => match value {
                ProtocolValue::I16(v) => {
                    p.apply(v);
                    Ok(())
                }
                other => Err(PatchError::IncompatibleTargetValue {
                    patch_kind: "I16Patch",
                    actual: other.ttype(),
                }),
            },
            Self::I32(p) => match value {
                ProtocolValue::I32(v) => {
                    p.apply(v);
                    Ok(())
                }
                other => Err(PatchError::IncompatibleTargetValue {
                    patch_kind: "I32Patch",
                    actual: other.ttype(),
                }),
            },
            Self::I64(p) => match value {
                ProtocolValue::I64(v) => {
                    p.apply(v);
                    Ok(())
                }
                other => Err(PatchError::IncompatibleTargetValue {
                    patch_kind: "I64Patch",
                    actual: other.ttype(),
                }),
            },
            Self::Float(p) => match value {
                ProtocolValue::Float(OrderedF32(v)) => {
                    p.apply(v);
                    Ok(())
                }
                other => Err(PatchError::IncompatibleTargetValue {
                    patch_kind: "FloatPatch",
                    actual: other.ttype(),
                }),
            },
            Self::Double(p) => match value {
                ProtocolValue::Double(OrderedF64(v)) => {
                    p.apply(v);
                    Ok(())
                }
                other => Err(PatchError::IncompatibleTargetValue {
                    patch_kind: "DoublePatch",
                    actual: other.ttype(),
                }),
            },
            Self::Binary(p) => match value {
                ProtocolValue::Binary(v) => {
                    p.apply(v);
                    Ok(())
                }
                other => Err(PatchError::IncompatibleTargetValue {
                    patch_kind: "BinaryPatch",
                    actual: other.ttype(),
                }),
            },
            Self::List(p) => match value {
                ProtocolValue::List(v) => p.apply(v),
                other => Err(PatchError::IncompatibleTargetValue {
                    patch_kind: "ListPatch",
                    actual: other.ttype(),
                }),
            },
            Self::Set(p) => match value {
                ProtocolValue::Set(v) => p.apply(v),
                other => Err(PatchError::IncompatibleTargetValue {
                    patch_kind: "SetPatch",
                    actual: other.ttype(),
                }),
            },
            Self::Map(p) => match value {
                ProtocolValue::Map(v) => p.apply(v),
                other => Err(PatchError::IncompatibleTargetValue {
                    patch_kind: "MapPatch",
                    actual: other.ttype(),
                }),
            },
            Self::Struct(p) => match value {
                ProtocolValue::Object(v) => p.apply(v),
                other => Err(PatchError::IncompatibleTargetValue {
                    patch_kind: "StructPatch",
                    actual: other.ttype(),
                }),
            },
            Self::Union(p) => match value {
                ProtocolValue::Object(v) => p.apply(v),
                other => Err(PatchError::IncompatibleTargetValue {
                    patch_kind: "UnionPatch",
                    actual: other.ttype(),
                }),
            },
            Self::Any(p) => match value {
                ProtocolValue::Object(v) => p.apply(v),
                other => Err(PatchError::IncompatibleTargetValue {
                    patch_kind: "AnyPatch",
                    actual: other.ttype(),
                }),
            },
        }
    }

    /// Composes `other` after `self`, promoting [`Self::Unknown`] patches automatically.
    pub fn merge(&mut self, other: &Self) -> Result<(), PatchError> {
        if other.is_empty() {
            return Ok(());
        }
        if self.is_empty() {
            *self = other.clone();
            return Ok(());
        }
        if let Self::Unknown(self_obj) = self {
            if let Self::Unknown(other_obj) = other {
                return merge_unknown_into_unknown(self_obj, other_obj);
            }
            let promoted = promote_unknown_like(self_obj, other)?;
            *self = promoted;
        }
        if let Self::Unknown(other_obj) = other {
            let promoted = promote_unknown_like(other_obj, self)?;
            return self.merge(&promoted);
        }
        match (self, other) {
            (Self::Bool(a), Self::Bool(b)) => {
                a.merge(b);
                Ok(())
            }
            (Self::Byte(a), Self::Byte(b)) => {
                a.merge(b);
                Ok(())
            }
            (Self::I16(a), Self::I16(b)) => {
                a.merge(b);
                Ok(())
            }
            (Self::I32(a), Self::I32(b)) => {
                a.merge(b);
                Ok(())
            }
            (Self::I64(a), Self::I64(b)) => {
                a.merge(b);
                Ok(())
            }
            (Self::Float(a), Self::Float(b)) => {
                a.merge(b);
                Ok(())
            }
            (Self::Double(a), Self::Double(b)) => {
                a.merge(b);
                Ok(())
            }
            (Self::Binary(a), Self::Binary(b)) => {
                a.merge(b);
                Ok(())
            }
            (Self::List(a), Self::List(b)) => a.merge(b),
            (Self::Set(a), Self::Set(b)) => a.merge(b),
            (Self::Map(a), Self::Map(b)) => a.merge(b),
            (Self::Struct(a), Self::Struct(b)) => a.merge(b),
            (Self::Union(a), Self::Union(b)) => a.merge(b),
            (Self::Any(a), Self::Any(b)) => a.merge(b),
            (lhs, rhs) => Err(PatchError::IncompatiblePatchKind {
                expected: lhs.kind_name(),
                actual: rhs.kind_name(),
            }),
        }
    }

    /// Encodes this patch directly to Compact Protocol without an intermediate [`ProtocolObject`]
    /// for primitive and structured patches.
    pub fn encode_compact(&self, w: &mut crate::CompactWriter) {
        match self {
            Self::Bool(p) => p.encode_compact(w),
            Self::Byte(p) => p.encode_compact(w),
            Self::I16(p) => p.encode_compact(w),
            Self::I32(p) => p.encode_compact(w),
            Self::I64(p) => p.encode_compact(w),
            Self::Float(p) => p.encode_compact(w),
            Self::Double(p) => p.encode_compact(w),
            Self::Binary(p) => p.encode_compact(w),
            Self::Struct(p) => p.encode_compact_to(w),
            Self::Union(p) => p.encode_compact_to(w),
            other => w.write_protocol_object(&other.to_object()),
        }
    }

    /// Encodes this patch into its canonical [`ProtocolObject`] wire form.
    pub fn to_object(&self) -> ProtocolObject {
        match self {
            Self::Unknown(o) => o.clone(),
            Self::Bool(p) => p.to_object(),
            Self::Byte(p) => p.to_object(),
            Self::I16(p) => p.to_object(),
            Self::I32(p) => p.to_object(),
            Self::I64(p) => p.to_object(),
            Self::Float(p) => p.to_object(),
            Self::Double(p) => p.to_object(),
            Self::Binary(p) => p.to_object(),
            Self::List(p) => p.to_object(),
            Self::Set(p) => p.to_object(),
            Self::Map(p) => p.to_object(),
            Self::Struct(p) => p.to_object(),
            Self::Union(p) => p.to_object(),
            Self::Any(p) => p.to_object(),
        }
    }

    /// Classifies and decodes a wire [`ProtocolObject`] into a [`DynamicPatch`],
    /// matching `apache::thrift::protocol::DynamicPatch::fromObject` and rejecting
    /// unclassified or malformed patches.
    pub fn from_object(obj: &ProtocolObject) -> Result<Self, PatchError> {
        if obj.is_empty() {
            return Ok(Self::Unknown(ProtocolObject::new()));
        }
        if let Some(val) = obj.get(PatchOp::EnsureStruct as i16) {
            return match val {
                ProtocolValue::Map(_) => Ok(Self::Map(Box::new(MapPatch::from_object(obj)?))),
                ProtocolValue::Object(_) => {
                    Ok(Self::Struct(Box::new(StructPatch::from_object(obj)?)))
                }
                other => Err(PatchError::FieldTypeMismatch {
                    op: PatchOp::EnsureStruct as i16,
                    expected: TType::Struct,
                    actual: other.ttype(),
                }),
            };
        }
        if obj.contains(PatchOp::EnsureUnion as i16) {
            return Ok(Self::Union(Box::new(UnionPatch::from_object(obj)?)));
        }
        if obj.contains(PatchOp::PatchIfTypeIsPrior as i16)
            || obj.contains(PatchOp::PatchIfTypeIsAfter as i16)
            || obj.contains(PatchOp::EnsureAny as i16)
        {
            return Ok(Self::Any(Box::new(AnyPatch::from_object(obj)?)));
        }

        // Disambiguate from typed payload ops (Assign, PatchPrior, PatchAfter, Add, Put).
        for op in [
            PatchOp::Assign,
            PatchOp::PatchPrior,
            PatchOp::PatchAfter,
            PatchOp::Add,
            PatchOp::Put,
        ] {
            if let Some(val) = obj.get(op as i16) {
                return match val {
                    ProtocolValue::Bool(_) => Ok(Self::Bool(BoolPatch::from_object(obj)?)),
                    ProtocolValue::Byte(_) => Ok(Self::Byte(BytePatch::from_object(obj)?)),
                    ProtocolValue::I16(_) => Ok(Self::I16(I16Patch::from_object(obj)?)),
                    ProtocolValue::I32(_) => Ok(Self::I32(I32Patch::from_object(obj)?)),
                    ProtocolValue::I64(_) => Ok(Self::I64(I64Patch::from_object(obj)?)),
                    ProtocolValue::Float(_) => Ok(Self::Float(FloatPatch::from_object(obj)?)),
                    ProtocolValue::Double(_) => Ok(Self::Double(DoublePatch::from_object(obj)?)),
                    ProtocolValue::Binary(_) => Ok(Self::Binary(BinaryPatch::from_object(obj)?)),
                    ProtocolValue::List(_) => Ok(Self::List(ListPatch::from_object(obj)?)),
                    ProtocolValue::Set(_) => Ok(Self::Set(SetPatch::from_object(obj)?)),
                    ProtocolValue::Map(_) => Ok(Self::Map(Box::new(MapPatch::from_object(obj)?))),
                    ProtocolValue::Object(_) => {
                        validate_unknown_patch_object(obj)?;
                        Ok(Self::Unknown(obj.clone()))
                    }
                };
            }
        }

        validate_unknown_patch_object(obj)?;
        Ok(Self::Unknown(obj.clone()))
    }

    /// Encodes this patch into a canonical [`SafePatchEnvelope`].
    pub fn to_safe_patch_envelope(&self) -> SafePatchEnvelope {
        SafePatchEnvelope {
            version: self.min_safe_patch_version(),
            data: encode_compact_object(&self.to_object()),
        }
    }

    /// Decodes a `DynamicPatch` from a validated [`SafePatchEnvelope`].
    pub fn from_safe_patch_envelope(envelope: &SafePatchEnvelope) -> Result<Self, PatchError> {
        envelope.validate_header()?;
        let obj = decode_compact_object(&envelope.data)?;
        Self::from_object(&obj)
    }

    /// Computes a minimal [`DynamicPatch`] transforming `src` into `dst`.
    pub fn diff(src: &ProtocolValue, dst: &ProtocolValue) -> Result<Self, PatchError> {
        if src.ttype() != dst.ttype() {
            return Err(PatchError::IncompatibleTargetValue {
                patch_kind: "diff",
                actual: dst.ttype(),
            });
        }
        if src == dst {
            return Ok(Self::new());
        }
        match (src, dst) {
            (ProtocolValue::Object(a), ProtocolValue::Object(b)) => {
                let mut sp = StructPatch::new();
                for &fid in a.fields.keys() {
                    if !b.contains(fid) {
                        sp.remove(fid);
                    }
                }
                for (&fid, bval) in &b.fields {
                    match a.get(fid) {
                        None => {
                            sp.ensure(fid, bval.empty_like())?;
                            let sub = Self::from_assign(bval.clone());
                            sp.patch_if_set(fid, &sub)?;
                        }
                        Some(aval) if aval != bval => {
                            let sub = Self::diff(aval, bval)?;
                            sp.patch_if_set(fid, &sub)?;
                        }
                        Some(_) => {}
                    }
                }
                Ok(Self::Struct(Box::new(sp)))
            }
            (ProtocolValue::Map(a), ProtocolValue::Map(b)) => {
                let mut mp = MapPatch::new();
                for k in a.entries.keys() {
                    if !b.entries.contains_key(k) {
                        mp.remove(k.clone())?;
                    }
                }
                for (k, bv) in &b.entries {
                    match a.entries.get(k) {
                        None => mp.put(k.clone(), bv.clone())?,
                        Some(av) if av != bv => {
                            let sub = Self::diff(av, bv)?;
                            mp.patch_by_key(k.clone(), sub)?;
                        }
                        Some(_) => {}
                    }
                }
                Ok(Self::Map(Box::new(mp)))
            }
            (ProtocolValue::Set(a), ProtocolValue::Set(b)) => {
                let mut sp = SetPatch::new();
                let to_remove: BTreeSet<_> = a.elements.difference(&b.elements).cloned().collect();
                let to_add: BTreeSet<_> = b.elements.difference(&a.elements).cloned().collect();
                if !to_remove.is_empty() {
                    sp.remove_multi(to_remove)?;
                }
                if !to_add.is_empty() {
                    sp.add_multi(to_add)?;
                }
                Ok(Self::Set(sp))
            }
            (_, dst) => Ok(Self::from_assign(dst.clone())),
        }
    }
}

impl From<BoolPatch> for DynamicPatch {
    fn from(p: BoolPatch) -> Self {
        Self::Bool(p)
    }
}
impl From<BytePatch> for DynamicPatch {
    fn from(p: BytePatch) -> Self {
        Self::Byte(p)
    }
}
impl From<I16Patch> for DynamicPatch {
    fn from(p: I16Patch) -> Self {
        Self::I16(p)
    }
}
impl From<I32Patch> for DynamicPatch {
    fn from(p: I32Patch) -> Self {
        Self::I32(p)
    }
}
impl From<I64Patch> for DynamicPatch {
    fn from(p: I64Patch) -> Self {
        Self::I64(p)
    }
}
impl From<FloatPatch> for DynamicPatch {
    fn from(p: FloatPatch) -> Self {
        Self::Float(p)
    }
}
impl From<DoublePatch> for DynamicPatch {
    fn from(p: DoublePatch) -> Self {
        Self::Double(p)
    }
}
impl From<BinaryPatch> for DynamicPatch {
    fn from(p: BinaryPatch) -> Self {
        Self::Binary(p)
    }
}
impl From<StringPatch> for DynamicPatch {
    fn from(p: StringPatch) -> Self {
        Self::Binary(p.to_binary_patch())
    }
}
impl From<ListPatch> for DynamicPatch {
    fn from(p: ListPatch) -> Self {
        Self::List(p)
    }
}
impl From<SetPatch> for DynamicPatch {
    fn from(p: SetPatch) -> Self {
        Self::Set(p)
    }
}
impl From<MapPatch> for DynamicPatch {
    fn from(p: MapPatch) -> Self {
        Self::Map(Box::new(p))
    }
}
impl From<StructPatch> for DynamicPatch {
    fn from(p: StructPatch) -> Self {
        Self::Struct(Box::new(p))
    }
}
impl From<UnionPatch> for DynamicPatch {
    fn from(p: UnionPatch) -> Self {
        Self::Union(Box::new(p))
    }
}
impl From<AnyPatch> for DynamicPatch {
    fn from(p: AnyPatch) -> Self {
        Self::Any(Box::new(p))
    }
}

/// Validates that an ambiguous patch object belongs to one of C++
/// `DynamicUnknownPatch::Category` (`Empty`, `ClearPatch`, `StructuredOrAnyPatch`,
/// `AssociativeContainerPatch`, or `StructuredPatch`) and rejects unknown ops.
fn validate_unknown_patch_object(obj: &ProtocolObject) -> Result<(), PatchError> {
    if obj.is_empty() {
        return Ok(());
    }
    if let Some(assign) = obj.get(PatchOp::Assign as i16) {
        if !matches!(assign, ProtocolValue::Object(_)) {
            return Err(PatchError::FieldTypeMismatch {
                op: PatchOp::Assign as i16,
                expected: TType::Struct,
                actual: assign.ttype(),
            });
        }
        return Ok(());
    }
    if let Some(clear) = obj.get(PatchOp::Clear as i16)
        && !matches!(clear, ProtocolValue::Bool(_))
    {
        return Err(PatchError::FieldTypeMismatch {
            op: PatchOp::Clear as i16,
            expected: TType::Bool,
            actual: clear.ttype(),
        });
    }

    let mut has_remove_set = false;
    let mut has_structured_subpatch = false;
    for (&fid, val) in &obj.fields {
        match fid {
            f if f == PatchOp::Clear as i16 => {}
            f if f == PatchOp::Remove as i16 => match val {
                ProtocolValue::Set(_) => has_remove_set = true,
                ProtocolValue::List(list) => {
                    if !list.elements.is_empty() && list.elem_type != TType::I16 {
                        return Err(PatchError::HeterogeneousContainer {
                            expected: TType::I16,
                            actual: list.elem_type,
                        });
                    }
                    has_structured_subpatch = true;
                }
                other => {
                    return Err(PatchError::FieldTypeMismatch {
                        op: fid,
                        expected: TType::Set,
                        actual: other.ttype(),
                    });
                }
            },
            f if f == PatchOp::PatchPrior as i16 || f == PatchOp::PatchAfter as i16 => match val {
                ProtocolValue::Object(sub_fields) => {
                    has_structured_subpatch = true;
                    for sub_val in sub_fields.fields.values() {
                        let ProtocolValue::Object(sub_obj) = sub_val else {
                            return Err(PatchError::FieldTypeMismatch {
                                op: fid,
                                expected: TType::Struct,
                                actual: sub_val.ttype(),
                            });
                        };
                        let _ = DynamicPatch::from_object(sub_obj)?;
                    }
                }
                other => {
                    return Err(PatchError::FieldTypeMismatch {
                        op: fid,
                        expected: TType::Struct,
                        actual: other.ttype(),
                    });
                }
            },
            unknown => {
                return Err(PatchError::UnknownPatchOp {
                    patch_kind: "DynamicUnknownPatch",
                    field_id: unknown,
                });
            }
        }
    }
    if has_remove_set && has_structured_subpatch {
        return Err(PatchError::MalformedWireData {
            detail:
                "patch mixes associative-container Remove with structured PatchPrior/PatchAfter"
                    .to_owned(),
        });
    }
    Ok(())
}

fn promote_unknown_like(
    obj: &ProtocolObject,
    template: &DynamicPatch,
) -> Result<DynamicPatch, PatchError> {
    match template {
        DynamicPatch::Bool(_) => Ok(DynamicPatch::Bool(BoolPatch::from_object(obj)?)),
        DynamicPatch::Byte(_) => Ok(DynamicPatch::Byte(BytePatch::from_object(obj)?)),
        DynamicPatch::I16(_) => Ok(DynamicPatch::I16(I16Patch::from_object(obj)?)),
        DynamicPatch::I32(_) => Ok(DynamicPatch::I32(I32Patch::from_object(obj)?)),
        DynamicPatch::I64(_) => Ok(DynamicPatch::I64(I64Patch::from_object(obj)?)),
        DynamicPatch::Float(_) => Ok(DynamicPatch::Float(FloatPatch::from_object(obj)?)),
        DynamicPatch::Double(_) => Ok(DynamicPatch::Double(DoublePatch::from_object(obj)?)),
        DynamicPatch::Binary(_) => Ok(DynamicPatch::Binary(BinaryPatch::from_object(obj)?)),
        DynamicPatch::List(_) => Ok(DynamicPatch::List(ListPatch::from_object(obj)?)),
        DynamicPatch::Set(_) => Ok(DynamicPatch::Set(SetPatch::from_object(obj)?)),
        DynamicPatch::Map(_) => Ok(DynamicPatch::Map(Box::new(MapPatch::from_object(obj)?))),
        DynamicPatch::Struct(_) => Ok(DynamicPatch::Struct(Box::new(StructPatch::from_object(
            obj,
        )?))),
        DynamicPatch::Union(_) => Ok(DynamicPatch::Union(Box::new(UnionPatch::from_object(obj)?))),
        DynamicPatch::Any(_) => Ok(DynamicPatch::Any(Box::new(AnyPatch::from_object(obj)?))),
        DynamicPatch::Unknown(_) => Ok(DynamicPatch::Unknown(obj.clone())),
    }
}

fn merge_unknown_into_unknown(
    lhs: &mut ProtocolObject,
    rhs: &ProtocolObject,
) -> Result<(), PatchError> {
    // If either has Remove(Set), merge as SetPatch-compatible associative container ops.
    let lhs_assoc = matches!(lhs.get(PatchOp::Remove as i16), Some(ProtocolValue::Set(_)));
    let rhs_assoc = matches!(rhs.get(PatchOp::Remove as i16), Some(ProtocolValue::Set(_)));
    if lhs_assoc || rhs_assoc {
        let mut a = SetPatch::from_object(lhs)?;
        let b = SetPatch::from_object(rhs)?;
        a.merge(&b)?;
        *lhs = a.to_object();
        return Ok(());
    }
    // Otherwise merge as StructPatch (covers Clear, Assign(Object), PatchPrior/PatchAfter).
    let mut a = StructPatch::from_object(lhs)?;
    let b = StructPatch::from_object(rhs)?;
    a.merge(&b)?;
    *lhs = a.to_object();
    Ok(())
}

fn apply_unknown(obj: &ProtocolObject, value: &mut ProtocolValue) -> Result<(), PatchError> {
    if obj.is_empty() {
        return Ok(());
    }
    match value {
        ProtocolValue::Bool(v) => {
            BoolPatch::from_object(obj)?.apply(v);
            Ok(())
        }
        ProtocolValue::Byte(v) => {
            BytePatch::from_object(obj)?.apply(v);
            Ok(())
        }
        ProtocolValue::I16(v) => {
            I16Patch::from_object(obj)?.apply(v);
            Ok(())
        }
        ProtocolValue::I32(v) => {
            I32Patch::from_object(obj)?.apply(v);
            Ok(())
        }
        ProtocolValue::I64(v) => {
            I64Patch::from_object(obj)?.apply(v);
            Ok(())
        }
        ProtocolValue::Float(OrderedF32(v)) => {
            FloatPatch::from_object(obj)?.apply(v);
            Ok(())
        }
        ProtocolValue::Double(OrderedF64(v)) => {
            DoublePatch::from_object(obj)?.apply(v);
            Ok(())
        }
        ProtocolValue::Binary(v) => {
            BinaryPatch::from_object(obj)?.apply(v);
            Ok(())
        }
        ProtocolValue::List(v) => ListPatch::from_object(obj)?.apply(v),
        ProtocolValue::Set(v) => SetPatch::from_object(obj)?.apply(v),
        ProtocolValue::Map(v) => MapPatch::from_object(obj)?.apply(v),
        ProtocolValue::Object(v) => StructPatch::from_object(obj)?.apply(v),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ProtocolList;

    #[test]
    fn dynamic_patch_diff_apply_merge_and_envelope_roundtrip() {
        let mut src = ProtocolObject::new();
        src.insert(1, ProtocolValue::I32(10));
        src.insert(2, ProtocolValue::Binary(b"hello".to_vec()));
        src.insert(3, ProtocolValue::Bool(false));

        let mut dst = ProtocolObject::new();
        dst.insert(1, ProtocolValue::I32(17));
        dst.insert(2, ProtocolValue::Binary(b"hello world".to_vec()));
        dst.insert(3, ProtocolValue::Bool(true));

        let patch = DynamicPatch::diff(
            &ProtocolValue::Object(src.clone()),
            &ProtocolValue::Object(dst.clone()),
        )
        .expect("diff");
        let env = patch.to_safe_patch_envelope();
        let rt = DynamicPatch::from_safe_patch_envelope(&env).expect("envelope rt");

        let mut applied = ProtocolValue::Object(src);
        rt.apply(&mut applied).expect("apply");
        assert_eq!(applied, ProtocolValue::Object(dst));

        // Ambiguous Remove(List<I16>) wire object merges cleanly into UnionPatch.
        let mut rm_wire = ProtocolObject::new();
        rm_wire.insert(
            PatchOp::Remove as i16,
            ProtocolValue::List(ProtocolList {
                elem_type: TType::I16,
                elements: vec![ProtocolValue::I16(1)],
            }),
        );
        let mut dyn_rm = DynamicPatch::from_object(&rm_wire).expect("from_object");
        let mut up = UnionPatch::new();
        up.ensure(1, ProtocolValue::I32(0)).expect("ensure");
        dyn_rm
            .merge(&DynamicPatch::Union(Box::new(up)))
            .expect("merge unknown remove with union");
        let mut u_val = ProtocolValue::Object({
            let mut o = ProtocolObject::new();
            o.insert(1, ProtocolValue::I32(42));
            o
        });
        dyn_rm.apply(&mut u_val).expect("apply union");
        assert_eq!(
            u_val,
            ProtocolValue::Object({
                let mut o = ProtocolObject::new();
                o.insert(1, ProtocolValue::I32(0));
                o
            })
        );
    }
}
