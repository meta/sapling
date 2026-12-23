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

//! Primitive Thrift patches: `BoolPatch`, numeric patches (`BytePatch` through `DoublePatch`),
//! `StringPatch`, and `BinaryPatch`.

use crate::PatchError;
use crate::PatchOp;
use crate::protocol::CompactReader;
use crate::protocol::CompactWriter;
use crate::value::OrderedF32;
use crate::value::OrderedF64;
use crate::value::ProtocolObject;
use crate::value::ProtocolValue;
use crate::value::TType;

/// Patch for a Thrift `bool` value (`facebook.com/thrift/op/BoolPatch`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BoolPatch {
    assign: Option<bool>,
    clear: bool,
    invert: bool,
}

impl BoolPatch {
    /// Creates an empty no-op `BoolPatch`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a `BoolPatch` that assigns `value`.
    pub fn from_assign(value: bool) -> Self {
        Self {
            assign: Some(value),
            clear: false,
            invert: false,
        }
    }

    /// Creates a `BoolPatch` that clears the target to `false`.
    pub fn from_clear() -> Self {
        Self {
            assign: None,
            clear: true,
            invert: false,
        }
    }

    /// Returns `true` if this patch performs no operations.
    pub fn is_empty(&self) -> bool {
        self.assign.is_none() && !self.clear && !self.invert
    }

    /// Sets the target value, superseding all prior operations.
    pub fn assign(&mut self, value: bool) {
        self.assign = Some(value);
        self.clear = false;
        self.invert = false;
    }

    /// Clears the target to `false`, superseding all prior operations.
    pub fn clear(&mut self) {
        self.assign = None;
        self.clear = true;
        self.invert = false;
    }

    /// Inverts the target boolean value.
    pub fn invert(&mut self) {
        if let Some(ref mut v) = self.assign {
            *v = !*v;
        } else {
            self.invert = !self.invert;
        }
    }

    /// Applies this patch in place to `value`.
    pub fn apply(&self, value: &mut bool) {
        if let Some(v) = self.assign {
            *value = v;
            return;
        }
        if self.clear {
            *value = false;
        }
        if self.invert {
            *value = !*value;
        }
    }

    /// Composes `other` after `self` so `(self.merge(other)).apply(v) == other.apply(self.apply(v))`.
    pub fn merge(&mut self, other: &Self) {
        if let Some(v) = other.assign {
            self.assign(v);
            return;
        }
        if other.clear {
            self.clear();
        }
        if other.invert {
            self.invert();
        }
    }

    /// Encodes this patch directly to Compact Protocol without an intermediate [`ProtocolObject`].
    #[inline]
    pub fn encode_compact(&self, w: &mut CompactWriter) {
        let saved = w.begin_struct();
        if let Some(v) = self.assign {
            w.write_bool_field(PatchOp::Assign as i16, v);
            w.end_struct(saved);
            return;
        }
        if self.clear {
            w.write_bool_field(PatchOp::Clear as i16, true);
        }
        if self.invert {
            w.write_bool_field(PatchOp::Put as i16, true);
        }
        w.end_struct(saved);
    }

    /// Decodes a `BoolPatch` directly from Compact Protocol.
    #[inline]
    pub fn decode_compact(r: &mut CompactReader<'_>) -> Result<Self, PatchError> {
        let saved = r.begin_struct()?;
        let mut patch = Self::new();
        while let Some((fid, ttype, bool_val)) = r.read_field_begin()? {
            let Some(b) = bool_val else {
                return Err(PatchError::FieldTypeMismatch {
                    op: fid,
                    expected: TType::Bool,
                    actual: ttype,
                });
            };
            match fid {
                f if f == PatchOp::Assign as i16 => patch.assign = Some(b),
                f if f == PatchOp::Clear as i16 => patch.clear = b,
                f if f == PatchOp::Put as i16 => patch.invert = b,
                unknown => {
                    return Err(PatchError::UnknownPatchOp {
                        patch_kind: "BoolPatch",
                        field_id: unknown,
                    });
                }
            }
        }
        r.end_struct(saved);
        if patch.assign.is_some() {
            patch.clear = false;
            patch.invert = false;
        }
        Ok(patch)
    }

    /// Encodes this patch into canonical [`ProtocolObject`] wire form.
    pub fn to_object(&self) -> ProtocolObject {
        let mut obj = ProtocolObject::new();
        if let Some(v) = self.assign {
            obj.insert(PatchOp::Assign as i16, ProtocolValue::Bool(v));
            return obj;
        }
        if self.clear {
            obj.insert(PatchOp::Clear as i16, ProtocolValue::Bool(true));
        }
        if self.invert {
            obj.insert(PatchOp::Put as i16, ProtocolValue::Bool(true));
        }
        obj
    }

    /// Decodes a `BoolPatch` from a wire [`ProtocolObject`], validating all field IDs and types.
    pub fn from_object(obj: &ProtocolObject) -> Result<Self, PatchError> {
        let mut patch = Self::new();
        for (&fid, val) in &obj.fields {
            match fid {
                f if f == PatchOp::Assign as i16 => match val {
                    ProtocolValue::Bool(b) => patch.assign = Some(*b),
                    other => {
                        return Err(PatchError::FieldTypeMismatch {
                            op: fid,
                            expected: TType::Bool,
                            actual: other.ttype(),
                        });
                    }
                },
                f if f == PatchOp::Clear as i16 => match val {
                    ProtocolValue::Bool(b) => patch.clear = *b,
                    other => {
                        return Err(PatchError::FieldTypeMismatch {
                            op: fid,
                            expected: TType::Bool,
                            actual: other.ttype(),
                        });
                    }
                },
                f if f == PatchOp::Put as i16 => match val {
                    ProtocolValue::Bool(b) => patch.invert = *b,
                    other => {
                        return Err(PatchError::FieldTypeMismatch {
                            op: fid,
                            expected: TType::Bool,
                            actual: other.ttype(),
                        });
                    }
                },
                unknown => {
                    return Err(PatchError::UnknownPatchOp {
                        patch_kind: "BoolPatch",
                        field_id: unknown,
                    });
                }
            }
        }
        if patch.assign.is_some() {
            patch.clear = false;
            patch.invert = false;
        }
        Ok(patch)
    }
}

macro_rules! define_int_patch {
    ($name:ident, $doc:literal, $ty:ty, $variant:ident, $ttype:expr, $write_fn:ident, $read_fn:ident) => {
        #[doc = $doc]
        #[derive(Debug, Clone, Default, PartialEq, Eq)]
        pub struct $name {
            assign: Option<$ty>,
            clear: bool,
            add: $ty,
        }

        impl $name {
            /// Creates an empty no-op patch.
            pub fn new() -> Self {
                Self::default()
            }

            /// Creates a patch that assigns `value`.
            pub fn from_assign(value: $ty) -> Self {
                Self {
                    assign: Some(value),
                    clear: false,
                    add: 0,
                }
            }

            /// Creates a patch that clears the target to `0`.
            pub fn from_clear() -> Self {
                Self {
                    assign: None,
                    clear: true,
                    add: 0,
                }
            }

            /// Returns `true` if this patch performs no operations.
            pub fn is_empty(&self) -> bool {
                self.assign.is_none() && !self.clear && self.add == 0
            }

            /// Sets the target value, superseding all prior operations.
            pub fn assign(&mut self, value: $ty) {
                self.assign = Some(value);
                self.clear = false;
                self.add = 0;
            }

            /// Clears the target to `0`, superseding all prior operations.
            pub fn clear(&mut self) {
                self.assign = None;
                self.clear = true;
                self.add = 0;
            }

            /// Adds `delta` to the target value (wrapping arithmetic).
            pub fn add(&mut self, delta: $ty) {
                if let Some(ref mut v) = self.assign {
                    *v = v.wrapping_add(delta);
                } else {
                    self.add = self.add.wrapping_add(delta);
                }
            }

            /// Subtracts `delta` from the target value (wrapping arithmetic).
            pub fn subtract(&mut self, delta: $ty) {
                if let Some(ref mut v) = self.assign {
                    *v = v.wrapping_sub(delta);
                } else {
                    self.add = self.add.wrapping_sub(delta);
                }
            }

            /// Applies this patch in place to `value`.
            pub fn apply(&self, value: &mut $ty) {
                if let Some(v) = self.assign {
                    *value = v;
                    return;
                }
                if self.clear {
                    *value = 0;
                }
                if self.add != 0 {
                    *value = value.wrapping_add(self.add);
                }
            }

            /// Composes `other` after `self`.
            pub fn merge(&mut self, other: &Self) {
                if let Some(v) = other.assign {
                    self.assign(v);
                    return;
                }
                if other.clear {
                    self.clear();
                }
                if other.add != 0 {
                    self.add(other.add);
                }
            }

            /// Encodes this patch directly to Compact Protocol without an intermediate [`ProtocolObject`].
            #[inline]
            pub fn encode_compact(&self, w: &mut CompactWriter) {
                let saved = w.begin_struct();
                if let Some(v) = self.assign {
                    w.write_field_header(PatchOp::Assign as i16, $ttype);
                    w.$write_fn(v);
                    w.end_struct(saved);
                    return;
                }
                if self.clear {
                    w.write_bool_field(PatchOp::Clear as i16, true);
                }
                if self.add != 0 {
                    w.write_field_header(PatchOp::Add as i16, $ttype);
                    w.$write_fn(self.add);
                }
                w.end_struct(saved);
            }

            /// Decodes this patch directly from Compact Protocol.
            #[inline]
            pub fn decode_compact(r: &mut CompactReader<'_>) -> Result<Self, PatchError> {
                let saved = r.begin_struct()?;
                let mut patch = Self::new();
                while let Some((fid, ttype, bool_val)) = r.read_field_begin()? {
                    match fid {
                        f if f == PatchOp::Assign as i16 => {
                            if ttype != $ttype {
                                return Err(PatchError::FieldTypeMismatch {
                                    op: fid,
                                    expected: $ttype,
                                    actual: ttype,
                                });
                            }
                            patch.assign = Some(r.$read_fn()?);
                        }
                        f if f == PatchOp::Clear as i16 => {
                            let Some(b) = bool_val else {
                                return Err(PatchError::FieldTypeMismatch {
                                    op: fid,
                                    expected: TType::Bool,
                                    actual: ttype,
                                });
                            };
                            patch.clear = b;
                        }
                        f if f == PatchOp::Add as i16 => {
                            if ttype != $ttype {
                                return Err(PatchError::FieldTypeMismatch {
                                    op: fid,
                                    expected: $ttype,
                                    actual: ttype,
                                });
                            }
                            patch.add = r.$read_fn()?;
                        }
                        unknown => {
                            return Err(PatchError::UnknownPatchOp {
                                patch_kind: stringify!($name),
                                field_id: unknown,
                            });
                        }
                    }
                }
                r.end_struct(saved);
                if patch.assign.is_some() {
                    patch.clear = false;
                    patch.add = 0;
                }
                Ok(patch)
            }

            /// Encodes this patch into canonical [`ProtocolObject`] wire form.
            pub fn to_object(&self) -> ProtocolObject {
                let mut obj = ProtocolObject::new();
                if let Some(v) = self.assign {
                    obj.insert(PatchOp::Assign as i16, ProtocolValue::$variant(v));
                    return obj;
                }
                if self.clear {
                    obj.insert(PatchOp::Clear as i16, ProtocolValue::Bool(true));
                }
                if self.add != 0 {
                    obj.insert(PatchOp::Add as i16, ProtocolValue::$variant(self.add));
                }
                obj
            }

            /// Decodes this patch from a wire [`ProtocolObject`], validating all field IDs and types.
            pub fn from_object(obj: &ProtocolObject) -> Result<Self, PatchError> {
                let mut patch = Self::new();
                for (&fid, val) in &obj.fields {
                    match fid {
                        f if f == PatchOp::Assign as i16 => match val {
                            ProtocolValue::$variant(v) => patch.assign = Some(*v),
                            other => {
                                return Err(PatchError::FieldTypeMismatch {
                                    op: fid,
                                    expected: $ttype,
                                    actual: other.ttype(),
                                });
                            }
                        },
                        f if f == PatchOp::Clear as i16 => match val {
                            ProtocolValue::Bool(b) => patch.clear = *b,
                            other => {
                                return Err(PatchError::FieldTypeMismatch {
                                    op: fid,
                                    expected: TType::Bool,
                                    actual: other.ttype(),
                                });
                            }
                        },
                        f if f == PatchOp::Add as i16 => match val {
                            ProtocolValue::$variant(v) => patch.add = *v,
                            other => {
                                return Err(PatchError::FieldTypeMismatch {
                                    op: fid,
                                    expected: $ttype,
                                    actual: other.ttype(),
                                });
                            }
                        },
                        unknown => {
                            return Err(PatchError::UnknownPatchOp {
                                patch_kind: stringify!($name),
                                field_id: unknown,
                            });
                        }
                    }
                }
                if patch.assign.is_some() {
                    patch.clear = false;
                    patch.add = 0;
                }
                Ok(patch)
            }
        }
    };
}

define_int_patch!(
    BytePatch,
    "Patch for a Thrift `byte` (`i8`) value.",
    i8,
    Byte,
    TType::Byte,
    write_byte,
    read_byte
);
define_int_patch!(
    I16Patch,
    "Patch for a Thrift `i16` value.",
    i16,
    I16,
    TType::I16,
    write_i16,
    read_i16
);
define_int_patch!(
    I32Patch,
    "Patch for a Thrift `i32` (or enum) value.",
    i32,
    I32,
    TType::I32,
    write_i32,
    read_i32
);
define_int_patch!(
    I64Patch,
    "Patch for a Thrift `i64` value.",
    i64,
    I64,
    TType::I64,
    write_i64,
    read_i64
);

macro_rules! define_float_patch {
    ($name:ident, $doc:literal, $ty:ty, $wrapper:ident, $variant:ident, $ttype:expr, $write_fn:ident, $read_fn:ident) => {
        #[doc = $doc]
        #[derive(Debug, Clone, Default)]
        pub struct $name {
            assign: Option<$ty>,
            clear: bool,
            add: $ty,
        }

        impl PartialEq for $name {
            fn eq(&self, other: &Self) -> bool {
                self.assign.map($wrapper) == other.assign.map($wrapper)
                    && self.clear == other.clear
                    && $wrapper(self.add) == $wrapper(other.add)
            }
        }

        impl Eq for $name {}

        impl $name {
            /// Creates an empty no-op patch.
            pub fn new() -> Self {
                Self::default()
            }

            /// Creates a patch that assigns `value`.
            pub fn from_assign(value: $ty) -> Self {
                Self {
                    assign: Some(value),
                    clear: false,
                    add: 0.0,
                }
            }

            /// Creates a patch that clears the target to `0.0`.
            pub fn from_clear() -> Self {
                Self {
                    assign: None,
                    clear: true,
                    add: 0.0,
                }
            }

            /// Returns `true` if this patch performs no operations.
            pub fn is_empty(&self) -> bool {
                self.assign.is_none() && !self.clear && self.add == 0.0
            }

            /// Sets the target value, superseding all prior operations.
            pub fn assign(&mut self, value: $ty) {
                self.assign = Some(value);
                self.clear = false;
                self.add = 0.0;
            }

            /// Clears the target to `0.0`, superseding all prior operations.
            pub fn clear(&mut self) {
                self.assign = None;
                self.clear = true;
                self.add = 0.0;
            }

            /// Adds `delta` to the target value.
            pub fn add(&mut self, delta: $ty) {
                if let Some(ref mut v) = self.assign {
                    *v += delta;
                } else {
                    self.add += delta;
                }
            }

            /// Subtracts `delta` from the target value.
            pub fn subtract(&mut self, delta: $ty) {
                if let Some(ref mut v) = self.assign {
                    *v -= delta;
                } else {
                    self.add -= delta;
                }
            }

            /// Applies this patch in place to `value`.
            pub fn apply(&self, value: &mut $ty) {
                if let Some(v) = self.assign {
                    *value = v;
                    return;
                }
                if self.clear {
                    *value = 0.0;
                }
                if self.add != 0.0 {
                    *value += self.add;
                }
            }

            /// Composes `other` after `self`.
            pub fn merge(&mut self, other: &Self) {
                if let Some(v) = other.assign {
                    self.assign(v);
                    return;
                }
                if other.clear {
                    self.clear();
                }
                if other.add != 0.0 {
                    self.add(other.add);
                }
            }

            /// Encodes this patch directly to Compact Protocol.
            #[inline]
            pub fn encode_compact(&self, w: &mut CompactWriter) {
                let saved = w.begin_struct();
                if let Some(v) = self.assign {
                    w.write_field_header(PatchOp::Assign as i16, $ttype);
                    w.$write_fn(v);
                    w.end_struct(saved);
                    return;
                }
                if self.clear {
                    w.write_bool_field(PatchOp::Clear as i16, true);
                }
                if self.add != 0.0 {
                    w.write_field_header(PatchOp::Add as i16, $ttype);
                    w.$write_fn(self.add);
                }
                w.end_struct(saved);
            }

            /// Decodes this patch directly from Compact Protocol.
            #[inline]
            pub fn decode_compact(r: &mut CompactReader<'_>) -> Result<Self, PatchError> {
                let saved = r.begin_struct()?;
                let mut patch = Self::new();
                while let Some((fid, ttype, bool_val)) = r.read_field_begin()? {
                    match fid {
                        f if f == PatchOp::Assign as i16 => {
                            if ttype != $ttype {
                                return Err(PatchError::FieldTypeMismatch {
                                    op: fid,
                                    expected: $ttype,
                                    actual: ttype,
                                });
                            }
                            patch.assign = Some(r.$read_fn()?);
                        }
                        f if f == PatchOp::Clear as i16 => {
                            let Some(b) = bool_val else {
                                return Err(PatchError::FieldTypeMismatch {
                                    op: fid,
                                    expected: TType::Bool,
                                    actual: ttype,
                                });
                            };
                            patch.clear = b;
                        }
                        f if f == PatchOp::Add as i16 => {
                            if ttype != $ttype {
                                return Err(PatchError::FieldTypeMismatch {
                                    op: fid,
                                    expected: $ttype,
                                    actual: ttype,
                                });
                            }
                            patch.add = r.$read_fn()?;
                        }
                        unknown => {
                            return Err(PatchError::UnknownPatchOp {
                                patch_kind: stringify!($name),
                                field_id: unknown,
                            });
                        }
                    }
                }
                r.end_struct(saved);
                if patch.assign.is_some() {
                    patch.clear = false;
                    patch.add = 0.0;
                }
                Ok(patch)
            }

            /// Encodes this patch into canonical [`ProtocolObject`] wire form.
            pub fn to_object(&self) -> ProtocolObject {
                let mut obj = ProtocolObject::new();
                if let Some(v) = self.assign {
                    obj.insert(PatchOp::Assign as i16, ProtocolValue::$variant($wrapper(v)));
                    return obj;
                }
                if self.clear {
                    obj.insert(PatchOp::Clear as i16, ProtocolValue::Bool(true));
                }
                if self.add != 0.0 {
                    obj.insert(
                        PatchOp::Add as i16,
                        ProtocolValue::$variant($wrapper(self.add)),
                    );
                }
                obj
            }

            /// Decodes this patch from a wire [`ProtocolObject`].
            pub fn from_object(obj: &ProtocolObject) -> Result<Self, PatchError> {
                let mut patch = Self::new();
                for (&fid, val) in &obj.fields {
                    match fid {
                        f if f == PatchOp::Assign as i16 => match val {
                            ProtocolValue::$variant($wrapper(v)) => patch.assign = Some(*v),
                            other => {
                                return Err(PatchError::FieldTypeMismatch {
                                    op: fid,
                                    expected: $ttype,
                                    actual: other.ttype(),
                                });
                            }
                        },
                        f if f == PatchOp::Clear as i16 => match val {
                            ProtocolValue::Bool(b) => patch.clear = *b,
                            other => {
                                return Err(PatchError::FieldTypeMismatch {
                                    op: fid,
                                    expected: TType::Bool,
                                    actual: other.ttype(),
                                });
                            }
                        },
                        f if f == PatchOp::Add as i16 => match val {
                            ProtocolValue::$variant($wrapper(v)) => patch.add = *v,
                            other => {
                                return Err(PatchError::FieldTypeMismatch {
                                    op: fid,
                                    expected: $ttype,
                                    actual: other.ttype(),
                                });
                            }
                        },
                        unknown => {
                            return Err(PatchError::UnknownPatchOp {
                                patch_kind: stringify!($name),
                                field_id: unknown,
                            });
                        }
                    }
                }
                if patch.assign.is_some() {
                    patch.clear = false;
                    patch.add = 0.0;
                }
                Ok(patch)
            }
        }
    };
}

define_float_patch!(
    FloatPatch,
    "Patch for a Thrift `float` (`f32`) value.",
    f32,
    OrderedF32,
    Float,
    TType::Float,
    write_f32,
    read_f32
);
define_float_patch!(
    DoublePatch,
    "Patch for a Thrift `double` (`f64`) value.",
    f64,
    OrderedF64,
    Double,
    TType::Double,
    write_f64,
    read_f64
);

const INLINE_CAP: usize = 22;

/// Small-buffer-optimized byte payload (24 bytes total, zero heap alloc for `<= 22` bytes).
#[derive(Clone)]
enum PatchBytes {
    Inline { len: u8, buf: [u8; INLINE_CAP] },
    Heap(Box<[u8]>),
}

impl PatchBytes {
    #[inline]
    fn from_slice(src: &[u8]) -> Self {
        if src.len() <= INLINE_CAP {
            let mut buf = [0_u8; INLINE_CAP];
            buf[..src.len()].copy_from_slice(src);
            Self::Inline {
                len: src.len() as u8,
                buf,
            }
        } else {
            Self::Heap(src.into())
        }
    }

    #[inline]
    fn from_vec(src: Vec<u8>) -> Self {
        if src.len() <= INLINE_CAP {
            Self::from_slice(&src)
        } else {
            Self::Heap(src.into_boxed_slice())
        }
    }

    #[inline]
    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Inline { len, buf } => &buf[..usize::from(*len)],
            Self::Heap(b) => b,
        }
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.as_slice().is_empty()
    }
}

impl PartialEq for PatchBytes {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl Eq for PatchBytes {}

impl std::fmt::Debug for PatchBytes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.as_slice().fmt(f)
    }
}

/// Multi-operation fallback state for [`BinaryPatch`] (heap-boxed only when combining
/// multiple operations like `clear + append` or `prepend + append`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct BinaryPatchFull {
    clear: bool,
    prepend: Vec<u8>,
    append: Vec<u8>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
enum BinaryPatchRepr {
    #[default]
    Empty,
    Clear,
    Assign(PatchBytes),
    Prepend(PatchBytes),
    Append(PatchBytes),
    Full(Box<BinaryPatchFull>),
}

/// Patch for a Thrift `binary` (`Vec<u8>`) value (`facebook.com/thrift/op/BinaryPatch`).
///
/// Compact 24-byte representation with inline small-buffer storage (up to 22 bytes)
/// so single-operation patches allocate zero heap memory.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BinaryPatch {
    repr: BinaryPatchRepr,
}

impl BinaryPatch {
    /// Creates an empty no-op `BinaryPatch`.
    #[inline]
    pub const fn new() -> Self {
        Self {
            repr: BinaryPatchRepr::Empty,
        }
    }

    /// Creates a `BinaryPatch` that assigns `value`.
    #[inline]
    pub fn from_assign(value: impl Into<Vec<u8>>) -> Self {
        Self {
            repr: BinaryPatchRepr::Assign(PatchBytes::from_vec(value.into())),
        }
    }

    /// Creates a `BinaryPatch` that clears the target to empty bytes.
    #[inline]
    pub const fn from_clear() -> Self {
        Self {
            repr: BinaryPatchRepr::Clear,
        }
    }

    /// Returns `true` if this patch performs no operations.
    #[inline]
    pub fn is_empty(&self) -> bool {
        match &self.repr {
            BinaryPatchRepr::Empty => true,
            BinaryPatchRepr::Prepend(p) | BinaryPatchRepr::Append(p) => p.is_empty(),
            BinaryPatchRepr::Full(f) => !f.clear && f.prepend.is_empty() && f.append.is_empty(),
            BinaryPatchRepr::Clear | BinaryPatchRepr::Assign(_) => false,
        }
    }

    /// Assigns `value`, superseding all prior operations.
    #[inline]
    pub fn assign(&mut self, value: impl Into<Vec<u8>>) {
        self.repr = BinaryPatchRepr::Assign(PatchBytes::from_vec(value.into()));
    }

    /// Clears the target to empty bytes, superseding all prior operations.
    #[inline]
    pub fn clear(&mut self) {
        self.repr = BinaryPatchRepr::Clear;
    }

    fn promote_to_full(&mut self) -> &mut BinaryPatchFull {
        let prev = std::mem::take(&mut self.repr);
        let full = match prev {
            BinaryPatchRepr::Full(f) => f,
            BinaryPatchRepr::Empty => Box::new(BinaryPatchFull::default()),
            BinaryPatchRepr::Clear => Box::new(BinaryPatchFull {
                clear: true,
                prepend: Vec::new(),
                append: Vec::new(),
            }),
            BinaryPatchRepr::Prepend(p) => Box::new(BinaryPatchFull {
                clear: false,
                prepend: p.as_slice().to_vec(),
                append: Vec::new(),
            }),
            BinaryPatchRepr::Append(a) => Box::new(BinaryPatchFull {
                clear: false,
                prepend: Vec::new(),
                append: a.as_slice().to_vec(),
            }),
            BinaryPatchRepr::Assign(_) => unreachable!("Assign must be handled before promote"),
        };
        self.repr = BinaryPatchRepr::Full(full);
        match &mut self.repr {
            BinaryPatchRepr::Full(f) => f,
            _ => unreachable!("just set repr to Full"),
        }
    }

    /// Prepends `prefix` to the target bytes.
    #[inline]
    pub fn prepend(&mut self, prefix: &[u8]) {
        if prefix.is_empty() {
            return;
        }
        match &mut self.repr {
            BinaryPatchRepr::Empty => {
                self.repr = BinaryPatchRepr::Prepend(PatchBytes::from_slice(prefix));
            }
            BinaryPatchRepr::Assign(v) => {
                let mut next = Vec::with_capacity(prefix.len() + v.as_slice().len());
                next.extend_from_slice(prefix);
                next.extend_from_slice(v.as_slice());
                *v = PatchBytes::from_vec(next);
            }
            BinaryPatchRepr::Prepend(existing) => {
                let mut next = Vec::with_capacity(prefix.len() + existing.as_slice().len());
                next.extend_from_slice(prefix);
                next.extend_from_slice(existing.as_slice());
                *existing = PatchBytes::from_vec(next);
            }
            _ => {
                let full = self.promote_to_full();
                let mut next = Vec::with_capacity(prefix.len() + full.prepend.len());
                next.extend_from_slice(prefix);
                next.extend_from_slice(&full.prepend);
                full.prepend = next;
            }
        }
    }

    /// Appends `suffix` to the target bytes.
    #[inline]
    pub fn append(&mut self, suffix: &[u8]) {
        if suffix.is_empty() {
            return;
        }
        match &mut self.repr {
            BinaryPatchRepr::Empty => {
                self.repr = BinaryPatchRepr::Append(PatchBytes::from_slice(suffix));
            }
            BinaryPatchRepr::Assign(v) => {
                let mut next = Vec::with_capacity(v.as_slice().len() + suffix.len());
                next.extend_from_slice(v.as_slice());
                next.extend_from_slice(suffix);
                *v = PatchBytes::from_vec(next);
            }
            BinaryPatchRepr::Append(existing) => {
                let mut next = Vec::with_capacity(existing.as_slice().len() + suffix.len());
                next.extend_from_slice(existing.as_slice());
                next.extend_from_slice(suffix);
                *existing = PatchBytes::from_vec(next);
            }
            _ => {
                let full = self.promote_to_full();
                full.append.extend_from_slice(suffix);
            }
        }
    }

    /// Applies this patch in place to `value`.
    #[inline]
    pub fn apply(&self, value: &mut Vec<u8>) {
        match &self.repr {
            BinaryPatchRepr::Empty => {}
            BinaryPatchRepr::Clear => value.clear(),
            BinaryPatchRepr::Assign(v) => {
                value.clear();
                value.extend_from_slice(v.as_slice());
            }
            BinaryPatchRepr::Append(a) => {
                value.extend_from_slice(a.as_slice());
            }
            BinaryPatchRepr::Prepend(p) => {
                let p = p.as_slice();
                if !p.is_empty() {
                    let mut next = Vec::with_capacity(p.len() + value.len());
                    next.extend_from_slice(p);
                    next.extend_from_slice(value);
                    *value = next;
                }
            }
            BinaryPatchRepr::Full(f) => {
                if f.clear {
                    value.clear();
                }
                if !f.prepend.is_empty() {
                    let mut next =
                        Vec::with_capacity(f.prepend.len() + value.len() + f.append.len());
                    next.extend_from_slice(&f.prepend);
                    next.extend_from_slice(value);
                    next.extend_from_slice(&f.append);
                    *value = next;
                } else if !f.append.is_empty() {
                    value.extend_from_slice(&f.append);
                }
            }
        }
    }

    /// Composes `other` after `self`.
    #[inline]
    pub fn merge(&mut self, other: &Self) {
        match &other.repr {
            BinaryPatchRepr::Empty => {}
            BinaryPatchRepr::Clear => self.clear(),
            BinaryPatchRepr::Assign(v) => {
                self.repr = BinaryPatchRepr::Assign(v.clone());
            }
            BinaryPatchRepr::Prepend(p) => self.prepend(p.as_slice()),
            BinaryPatchRepr::Append(a) => self.append(a.as_slice()),
            BinaryPatchRepr::Full(f) => {
                if f.clear {
                    self.clear();
                }
                if !f.prepend.is_empty() {
                    self.prepend(&f.prepend);
                }
                if !f.append.is_empty() {
                    self.append(&f.append);
                }
            }
        }
    }

    /// Applies this patch directly to a borrowed byte slice and writes the resulting
    /// Compact binary field to `w` without allocating an intermediate `Vec<u8>`.
    #[inline]
    pub fn apply_compact_bin_parts(&self, input: &[u8], field_id: i16, w: &mut CompactWriter) {
        w.write_field_header(field_id, TType::Binary);
        match &self.repr {
            BinaryPatchRepr::Empty => w.write_binary(input),
            BinaryPatchRepr::Clear => w.write_binary(&[]),
            BinaryPatchRepr::Assign(v) => w.write_binary(v.as_slice()),
            BinaryPatchRepr::Prepend(p) => w.write_binary_parts(&[p.as_slice(), input]),
            BinaryPatchRepr::Append(a) => w.write_binary_parts(&[input, a.as_slice()]),
            BinaryPatchRepr::Full(f) => {
                if f.clear {
                    w.write_binary_parts(&[&f.prepend, &f.append]);
                } else {
                    w.write_binary_parts(&[&f.prepend, input, &f.append]);
                }
            }
        }
    }

    /// Encodes this patch directly to Compact Protocol.
    #[inline]
    pub fn encode_compact(&self, w: &mut CompactWriter) {
        let saved = w.begin_struct();
        match &self.repr {
            BinaryPatchRepr::Empty => {}
            BinaryPatchRepr::Clear => {
                w.write_bool_field(PatchOp::Clear as i16, true);
            }
            BinaryPatchRepr::Assign(v) => {
                w.write_field_header(PatchOp::Assign as i16, TType::Binary);
                w.write_binary(v.as_slice());
            }
            BinaryPatchRepr::Prepend(p) => {
                if !p.is_empty() {
                    w.write_field_header(PatchOp::Add as i16, TType::Binary);
                    w.write_binary(p.as_slice());
                }
            }
            BinaryPatchRepr::Append(a) => {
                if !a.is_empty() {
                    w.write_field_header(PatchOp::Put as i16, TType::Binary);
                    w.write_binary(a.as_slice());
                }
            }
            BinaryPatchRepr::Full(f) => {
                if f.clear {
                    w.write_bool_field(PatchOp::Clear as i16, true);
                }
                if !f.prepend.is_empty() {
                    w.write_field_header(PatchOp::Add as i16, TType::Binary);
                    w.write_binary(&f.prepend);
                }
                if !f.append.is_empty() {
                    w.write_field_header(PatchOp::Put as i16, TType::Binary);
                    w.write_binary(&f.append);
                }
            }
        }
        w.end_struct(saved);
    }

    /// Decodes a `BinaryPatch` directly from Compact Protocol.
    #[inline]
    pub fn decode_compact(r: &mut CompactReader<'_>) -> Result<Self, PatchError> {
        let saved = r.begin_struct()?;
        let mut assign: Option<&[u8]> = None;
        let mut clear = false;
        let mut prepend: Option<&[u8]> = None;
        let mut append: Option<&[u8]> = None;
        while let Some((fid, ttype, bool_val)) = r.read_field_begin()? {
            match fid {
                f if f == PatchOp::Assign as i16 => {
                    if ttype != TType::Binary {
                        return Err(PatchError::FieldTypeMismatch {
                            op: fid,
                            expected: TType::Binary,
                            actual: ttype,
                        });
                    }
                    assign = Some(r.read_binary_slice()?);
                }
                f if f == PatchOp::Clear as i16 => {
                    let Some(b) = bool_val else {
                        return Err(PatchError::FieldTypeMismatch {
                            op: fid,
                            expected: TType::Bool,
                            actual: ttype,
                        });
                    };
                    clear = b;
                }
                f if f == PatchOp::Add as i16 => {
                    if ttype != TType::Binary {
                        return Err(PatchError::FieldTypeMismatch {
                            op: fid,
                            expected: TType::Binary,
                            actual: ttype,
                        });
                    }
                    let s = r.read_binary_slice()?;
                    if !s.is_empty() {
                        prepend = Some(s);
                    }
                }
                f if f == PatchOp::Put as i16 => {
                    if ttype != TType::Binary {
                        return Err(PatchError::FieldTypeMismatch {
                            op: fid,
                            expected: TType::Binary,
                            actual: ttype,
                        });
                    }
                    let s = r.read_binary_slice()?;
                    if !s.is_empty() {
                        append = Some(s);
                    }
                }
                unknown => {
                    return Err(PatchError::UnknownPatchOp {
                        patch_kind: "BinaryPatch",
                        field_id: unknown,
                    });
                }
            }
        }
        r.end_struct(saved);
        if let Some(a) = assign {
            return Ok(Self {
                repr: BinaryPatchRepr::Assign(PatchBytes::from_slice(a)),
            });
        }
        let repr = match (clear, prepend, append) {
            (false, None, None) => BinaryPatchRepr::Empty,
            (true, None, None) => BinaryPatchRepr::Clear,
            (false, Some(p), None) => BinaryPatchRepr::Prepend(PatchBytes::from_slice(p)),
            (false, None, Some(a)) => BinaryPatchRepr::Append(PatchBytes::from_slice(a)),
            (c, p, a) => BinaryPatchRepr::Full(Box::new(BinaryPatchFull {
                clear: c,
                prepend: p.map_or_else(Vec::new, <[u8]>::to_vec),
                append: a.map_or_else(Vec::new, <[u8]>::to_vec),
            })),
        };
        Ok(Self { repr })
    }

    /// Encodes this patch into canonical [`ProtocolObject`] wire form.
    pub fn to_object(&self) -> ProtocolObject {
        let mut obj = ProtocolObject::new();
        match &self.repr {
            BinaryPatchRepr::Empty => {}
            BinaryPatchRepr::Clear => {
                obj.insert(PatchOp::Clear as i16, ProtocolValue::Bool(true));
            }
            BinaryPatchRepr::Assign(v) => {
                obj.insert(
                    PatchOp::Assign as i16,
                    ProtocolValue::Binary(v.as_slice().to_vec()),
                );
            }
            BinaryPatchRepr::Prepend(p) => {
                if !p.is_empty() {
                    obj.insert(
                        PatchOp::Add as i16,
                        ProtocolValue::Binary(p.as_slice().to_vec()),
                    );
                }
            }
            BinaryPatchRepr::Append(a) => {
                if !a.is_empty() {
                    obj.insert(
                        PatchOp::Put as i16,
                        ProtocolValue::Binary(a.as_slice().to_vec()),
                    );
                }
            }
            BinaryPatchRepr::Full(f) => {
                if f.clear {
                    obj.insert(PatchOp::Clear as i16, ProtocolValue::Bool(true));
                }
                if !f.prepend.is_empty() {
                    obj.insert(
                        PatchOp::Add as i16,
                        ProtocolValue::Binary(f.prepend.clone()),
                    );
                }
                if !f.append.is_empty() {
                    obj.insert(PatchOp::Put as i16, ProtocolValue::Binary(f.append.clone()));
                }
            }
        }
        obj
    }

    /// Decodes a `BinaryPatch` from a wire [`ProtocolObject`].
    pub fn from_object(obj: &ProtocolObject) -> Result<Self, PatchError> {
        let mut assign: Option<&[u8]> = None;
        let mut clear = false;
        let mut prepend: Option<&[u8]> = None;
        let mut append: Option<&[u8]> = None;
        for (&fid, val) in &obj.fields {
            match fid {
                f if f == PatchOp::Assign as i16 => match val {
                    ProtocolValue::Binary(b) => assign = Some(b.as_slice()),
                    other => {
                        return Err(PatchError::FieldTypeMismatch {
                            op: fid,
                            expected: TType::Binary,
                            actual: other.ttype(),
                        });
                    }
                },
                f if f == PatchOp::Clear as i16 => match val {
                    ProtocolValue::Bool(b) => clear = *b,
                    other => {
                        return Err(PatchError::FieldTypeMismatch {
                            op: fid,
                            expected: TType::Bool,
                            actual: other.ttype(),
                        });
                    }
                },
                f if f == PatchOp::Add as i16 => match val {
                    ProtocolValue::Binary(b) => {
                        if !b.is_empty() {
                            prepend = Some(b.as_slice());
                        }
                    }
                    other => {
                        return Err(PatchError::FieldTypeMismatch {
                            op: fid,
                            expected: TType::Binary,
                            actual: other.ttype(),
                        });
                    }
                },
                f if f == PatchOp::Put as i16 => match val {
                    ProtocolValue::Binary(b) => {
                        if !b.is_empty() {
                            append = Some(b.as_slice());
                        }
                    }
                    other => {
                        return Err(PatchError::FieldTypeMismatch {
                            op: fid,
                            expected: TType::Binary,
                            actual: other.ttype(),
                        });
                    }
                },
                unknown => {
                    return Err(PatchError::UnknownPatchOp {
                        patch_kind: "BinaryPatch",
                        field_id: unknown,
                    });
                }
            }
        }
        if let Some(a) = assign {
            return Ok(Self {
                repr: BinaryPatchRepr::Assign(PatchBytes::from_slice(a)),
            });
        }
        let repr = match (clear, prepend, append) {
            (false, None, None) => BinaryPatchRepr::Empty,
            (true, None, None) => BinaryPatchRepr::Clear,
            (false, Some(p), None) => BinaryPatchRepr::Prepend(PatchBytes::from_slice(p)),
            (false, None, Some(a)) => BinaryPatchRepr::Append(PatchBytes::from_slice(a)),
            (c, p, a) => BinaryPatchRepr::Full(Box::new(BinaryPatchFull {
                clear: c,
                prepend: p.map_or_else(Vec::new, <[u8]>::to_vec),
                append: a.map_or_else(Vec::new, <[u8]>::to_vec),
            })),
        };
        Ok(Self { repr })
    }
}

/// Multi-operation fallback state for [`StringPatch`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct StringPatchFull {
    clear: bool,
    prepend: String,
    append: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
enum StringPatchRepr {
    #[default]
    Empty,
    Clear,
    Assign(PatchBytes),
    Prepend(PatchBytes),
    Append(PatchBytes),
    Full(Box<StringPatchFull>),
}

/// Patch for a Thrift UTF-8 `string` value (`facebook.com/thrift/op/StringPatch`).
///
/// Shares identical wire encoding with [`BinaryPatch`] (UTF-8 encoded bytes),
/// using a compact 24-byte representation with inline storage up to 22 bytes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StringPatch {
    repr: StringPatchRepr,
}

impl StringPatch {
    /// Creates an empty no-op `StringPatch`.
    #[inline]
    pub const fn new() -> Self {
        Self {
            repr: StringPatchRepr::Empty,
        }
    }

    /// Creates a `StringPatch` that assigns `value`.
    #[inline]
    pub fn from_assign(value: impl Into<String>) -> Self {
        Self {
            repr: StringPatchRepr::Assign(PatchBytes::from_vec(value.into().into_bytes())),
        }
    }

    /// Creates a `StringPatch` that clears the target to `""`.
    #[inline]
    pub const fn from_clear() -> Self {
        Self {
            repr: StringPatchRepr::Clear,
        }
    }

    /// Returns `true` if this patch performs no operations.
    #[inline]
    pub fn is_empty(&self) -> bool {
        match &self.repr {
            StringPatchRepr::Empty => true,
            StringPatchRepr::Prepend(p) | StringPatchRepr::Append(p) => p.is_empty(),
            StringPatchRepr::Full(f) => !f.clear && f.prepend.is_empty() && f.append.is_empty(),
            StringPatchRepr::Clear | StringPatchRepr::Assign(_) => false,
        }
    }

    /// Assigns `value`, superseding all prior operations.
    #[inline]
    pub fn assign(&mut self, value: impl Into<String>) {
        self.repr = StringPatchRepr::Assign(PatchBytes::from_vec(value.into().into_bytes()));
    }

    /// Clears the target to `""`, superseding all prior operations.
    #[inline]
    pub fn clear(&mut self) {
        self.repr = StringPatchRepr::Clear;
    }

    #[inline]
    fn bytes_as_str(b: &PatchBytes) -> &str {
        std::str::from_utf8(b.as_slice()).expect("StringPatch invariant: bytes are valid UTF-8")
    }

    fn promote_to_full(&mut self) -> &mut StringPatchFull {
        let prev = std::mem::take(&mut self.repr);
        let full = match prev {
            StringPatchRepr::Full(f) => f,
            StringPatchRepr::Empty => Box::new(StringPatchFull::default()),
            StringPatchRepr::Clear => Box::new(StringPatchFull {
                clear: true,
                prepend: String::new(),
                append: String::new(),
            }),
            StringPatchRepr::Prepend(p) => Box::new(StringPatchFull {
                clear: false,
                prepend: Self::bytes_as_str(&p).to_owned(),
                append: String::new(),
            }),
            StringPatchRepr::Append(a) => Box::new(StringPatchFull {
                clear: false,
                prepend: String::new(),
                append: Self::bytes_as_str(&a).to_owned(),
            }),
            StringPatchRepr::Assign(_) => unreachable!("Assign must be handled before promote"),
        };
        self.repr = StringPatchRepr::Full(full);
        match &mut self.repr {
            StringPatchRepr::Full(f) => f,
            _ => unreachable!("just set repr to Full"),
        }
    }

    /// Prepends `prefix` to the target string.
    #[inline]
    pub fn prepend(&mut self, prefix: &str) {
        if prefix.is_empty() {
            return;
        }
        match &mut self.repr {
            StringPatchRepr::Empty => {
                self.repr = StringPatchRepr::Prepend(PatchBytes::from_slice(prefix.as_bytes()));
            }
            StringPatchRepr::Assign(v) => {
                let mut next = Vec::with_capacity(prefix.len() + v.as_slice().len());
                next.extend_from_slice(prefix.as_bytes());
                next.extend_from_slice(v.as_slice());
                *v = PatchBytes::from_vec(next);
            }
            StringPatchRepr::Prepend(existing) => {
                let mut next = Vec::with_capacity(prefix.len() + existing.as_slice().len());
                next.extend_from_slice(prefix.as_bytes());
                next.extend_from_slice(existing.as_slice());
                *existing = PatchBytes::from_vec(next);
            }
            _ => {
                let full = self.promote_to_full();
                let mut next = String::with_capacity(prefix.len() + full.prepend.len());
                next.push_str(prefix);
                next.push_str(&full.prepend);
                full.prepend = next;
            }
        }
    }

    /// Appends `suffix` to the target string.
    #[inline]
    pub fn append(&mut self, suffix: &str) {
        if suffix.is_empty() {
            return;
        }
        match &mut self.repr {
            StringPatchRepr::Empty => {
                self.repr = StringPatchRepr::Append(PatchBytes::from_slice(suffix.as_bytes()));
            }
            StringPatchRepr::Assign(v) => {
                let mut next = Vec::with_capacity(v.as_slice().len() + suffix.len());
                next.extend_from_slice(v.as_slice());
                next.extend_from_slice(suffix.as_bytes());
                *v = PatchBytes::from_vec(next);
            }
            StringPatchRepr::Append(existing) => {
                let mut next = Vec::with_capacity(existing.as_slice().len() + suffix.len());
                next.extend_from_slice(existing.as_slice());
                next.extend_from_slice(suffix.as_bytes());
                *existing = PatchBytes::from_vec(next);
            }
            _ => {
                let full = self.promote_to_full();
                full.append.push_str(suffix);
            }
        }
    }

    /// Applies this patch in place to `value`.
    #[inline]
    pub fn apply(&self, value: &mut String) {
        match &self.repr {
            StringPatchRepr::Empty => {}
            StringPatchRepr::Clear => value.clear(),
            StringPatchRepr::Assign(v) => {
                value.clear();
                value.push_str(Self::bytes_as_str(v));
            }
            StringPatchRepr::Append(a) => {
                value.push_str(Self::bytes_as_str(a));
            }
            StringPatchRepr::Prepend(p) => {
                let p = Self::bytes_as_str(p);
                if !p.is_empty() {
                    let mut next = String::with_capacity(p.len() + value.len());
                    next.push_str(p);
                    next.push_str(value);
                    *value = next;
                }
            }
            StringPatchRepr::Full(f) => {
                if f.clear {
                    value.clear();
                }
                if !f.prepend.is_empty() {
                    let mut next =
                        String::with_capacity(f.prepend.len() + value.len() + f.append.len());
                    next.push_str(&f.prepend);
                    next.push_str(value);
                    next.push_str(&f.append);
                    *value = next;
                } else if !f.append.is_empty() {
                    value.push_str(&f.append);
                }
            }
        }
    }

    /// Composes `other` after `self`.
    #[inline]
    pub fn merge(&mut self, other: &Self) {
        match &other.repr {
            StringPatchRepr::Empty => {}
            StringPatchRepr::Clear => self.clear(),
            StringPatchRepr::Assign(v) => {
                self.repr = StringPatchRepr::Assign(v.clone());
            }
            StringPatchRepr::Prepend(p) => self.prepend(Self::bytes_as_str(p)),
            StringPatchRepr::Append(a) => self.append(Self::bytes_as_str(a)),
            StringPatchRepr::Full(f) => {
                if f.clear {
                    self.clear();
                }
                if !f.prepend.is_empty() {
                    self.prepend(&f.prepend);
                }
                if !f.append.is_empty() {
                    self.append(&f.append);
                }
            }
        }
    }

    /// Encodes this patch directly to Compact Protocol without an intermediate [`BinaryPatch`].
    #[inline]
    pub fn encode_compact(&self, w: &mut CompactWriter) {
        let saved = w.begin_struct();
        match &self.repr {
            StringPatchRepr::Empty => {}
            StringPatchRepr::Clear => {
                w.write_bool_field(PatchOp::Clear as i16, true);
            }
            StringPatchRepr::Assign(v) => {
                w.write_field_header(PatchOp::Assign as i16, TType::Binary);
                w.write_binary(v.as_slice());
            }
            StringPatchRepr::Prepend(p) => {
                if !p.is_empty() {
                    w.write_field_header(PatchOp::Add as i16, TType::Binary);
                    w.write_binary(p.as_slice());
                }
            }
            StringPatchRepr::Append(a) => {
                if !a.is_empty() {
                    w.write_field_header(PatchOp::Put as i16, TType::Binary);
                    w.write_binary(a.as_slice());
                }
            }
            StringPatchRepr::Full(f) => {
                if f.clear {
                    w.write_bool_field(PatchOp::Clear as i16, true);
                }
                if !f.prepend.is_empty() {
                    w.write_field_header(PatchOp::Add as i16, TType::Binary);
                    w.write_str(&f.prepend);
                }
                if !f.append.is_empty() {
                    w.write_field_header(PatchOp::Put as i16, TType::Binary);
                    w.write_str(&f.append);
                }
            }
        }
        w.end_struct(saved);
    }

    /// Decodes a `StringPatch` directly from Compact Protocol, validating UTF-8.
    #[inline]
    pub fn decode_compact(r: &mut CompactReader<'_>) -> Result<Self, PatchError> {
        let saved = r.begin_struct()?;
        let mut assign: Option<&str> = None;
        let mut clear = false;
        let mut prepend: Option<&str> = None;
        let mut append: Option<&str> = None;
        while let Some((fid, ttype, bool_val)) = r.read_field_begin()? {
            match fid {
                f if f == PatchOp::Assign as i16 => {
                    if ttype != TType::Binary {
                        return Err(PatchError::FieldTypeMismatch {
                            op: fid,
                            expected: TType::Binary,
                            actual: ttype,
                        });
                    }
                    assign = Some(r.read_str_slice()?);
                }
                f if f == PatchOp::Clear as i16 => {
                    let Some(b) = bool_val else {
                        return Err(PatchError::FieldTypeMismatch {
                            op: fid,
                            expected: TType::Bool,
                            actual: ttype,
                        });
                    };
                    clear = b;
                }
                f if f == PatchOp::Add as i16 => {
                    if ttype != TType::Binary {
                        return Err(PatchError::FieldTypeMismatch {
                            op: fid,
                            expected: TType::Binary,
                            actual: ttype,
                        });
                    }
                    let s = r.read_str_slice()?;
                    if !s.is_empty() {
                        prepend = Some(s);
                    }
                }
                f if f == PatchOp::Put as i16 => {
                    if ttype != TType::Binary {
                        return Err(PatchError::FieldTypeMismatch {
                            op: fid,
                            expected: TType::Binary,
                            actual: ttype,
                        });
                    }
                    let s = r.read_str_slice()?;
                    if !s.is_empty() {
                        append = Some(s);
                    }
                }
                unknown => {
                    return Err(PatchError::UnknownPatchOp {
                        patch_kind: "StringPatch",
                        field_id: unknown,
                    });
                }
            }
        }
        r.end_struct(saved);
        if let Some(a) = assign {
            return Ok(Self {
                repr: StringPatchRepr::Assign(PatchBytes::from_slice(a.as_bytes())),
            });
        }
        let repr = match (clear, prepend, append) {
            (false, None, None) => StringPatchRepr::Empty,
            (true, None, None) => StringPatchRepr::Clear,
            (false, Some(p), None) => {
                StringPatchRepr::Prepend(PatchBytes::from_slice(p.as_bytes()))
            }
            (false, None, Some(a)) => StringPatchRepr::Append(PatchBytes::from_slice(a.as_bytes())),
            (c, p, a) => StringPatchRepr::Full(Box::new(StringPatchFull {
                clear: c,
                prepend: p.map_or_else(String::new, str::to_owned),
                append: a.map_or_else(String::new, str::to_owned),
            })),
        };
        Ok(Self { repr })
    }

    /// Applies this patch directly to a borrowed UTF-8 slice and writes the resulting
    /// Compact string field to `w` without allocating an intermediate `String`.
    #[inline]
    pub fn apply_compact_str_parts(&self, input: &str, field_id: i16, w: &mut CompactWriter) {
        w.write_field_header(field_id, TType::Binary);
        match &self.repr {
            StringPatchRepr::Empty => w.write_str(input),
            StringPatchRepr::Clear => w.write_str(""),
            StringPatchRepr::Assign(v) => w.write_binary(v.as_slice()),
            StringPatchRepr::Prepend(p) => w.write_binary_parts(&[p.as_slice(), input.as_bytes()]),
            StringPatchRepr::Append(a) => w.write_binary_parts(&[input.as_bytes(), a.as_slice()]),
            StringPatchRepr::Full(f) => {
                if f.clear {
                    w.write_binary_parts(&[f.prepend.as_bytes(), f.append.as_bytes()]);
                } else {
                    w.write_binary_parts(&[
                        f.prepend.as_bytes(),
                        input.as_bytes(),
                        f.append.as_bytes(),
                    ]);
                }
            }
        }
    }

    /// Converts this `StringPatch` into its wire-equivalent [`BinaryPatch`].
    pub fn to_binary_patch(&self) -> BinaryPatch {
        let repr = match &self.repr {
            StringPatchRepr::Empty => BinaryPatchRepr::Empty,
            StringPatchRepr::Clear => BinaryPatchRepr::Clear,
            StringPatchRepr::Assign(v) => BinaryPatchRepr::Assign(v.clone()),
            StringPatchRepr::Prepend(p) => BinaryPatchRepr::Prepend(p.clone()),
            StringPatchRepr::Append(a) => BinaryPatchRepr::Append(a.clone()),
            StringPatchRepr::Full(f) => BinaryPatchRepr::Full(Box::new(BinaryPatchFull {
                clear: f.clear,
                prepend: f.prepend.as_bytes().to_vec(),
                append: f.append.as_bytes().to_vec(),
            })),
        };
        BinaryPatch { repr }
    }

    /// Encodes this patch into canonical [`ProtocolObject`] wire form.
    pub fn to_object(&self) -> ProtocolObject {
        self.to_binary_patch().to_object()
    }

    /// Decodes a `StringPatch` from a wire [`ProtocolObject`], validating UTF-8.
    pub fn from_object(obj: &ProtocolObject) -> Result<Self, PatchError> {
        let bin = BinaryPatch::from_object(obj)?;
        let validate = |bytes: &PatchBytes| -> Result<(), PatchError> {
            std::str::from_utf8(bytes.as_slice()).map_err(|e| PatchError::InvalidUtf8 {
                detail: e.to_string(),
            })?;
            Ok(())
        };
        let repr = match bin.repr {
            BinaryPatchRepr::Empty => StringPatchRepr::Empty,
            BinaryPatchRepr::Clear => StringPatchRepr::Clear,
            BinaryPatchRepr::Assign(v) => {
                validate(&v)?;
                StringPatchRepr::Assign(v)
            }
            BinaryPatchRepr::Prepend(p) => {
                validate(&p)?;
                StringPatchRepr::Prepend(p)
            }
            BinaryPatchRepr::Append(a) => {
                validate(&a)?;
                StringPatchRepr::Append(a)
            }
            BinaryPatchRepr::Full(f) => StringPatchRepr::Full(Box::new(StringPatchFull {
                clear: f.clear,
                prepend: String::from_utf8(f.prepend).map_err(|e| PatchError::InvalidUtf8 {
                    detail: e.to_string(),
                })?,
                append: String::from_utf8(f.append).map_err(|e| PatchError::InvalidUtf8 {
                    detail: e.to_string(),
                })?,
            })),
        };
        Ok(Self { repr })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn string_patch_sso_heap_and_multi_op_compact_roundtrip() {
        // Inline <= 22 bytes
        let mut p_inline = StringPatch::new();
        p_inline.append("_ok");
        let mut w = CompactWriter::new();
        p_inline.encode_compact(&mut w);
        let bytes = w.into_bytes();
        let mut r = CompactReader::new(&bytes);
        let rt = StringPatch::decode_compact(&mut r).expect("decode inline");
        assert_eq!(rt, p_inline);
        let mut s = "hi".to_owned();
        rt.apply(&mut s);
        assert_eq!(s, "hi_ok");

        // Heap > 22 bytes
        let long = "a_very_long_string_exceeding_inline_capacity_22_bytes";
        let mut p_heap = StringPatch::new();
        p_heap.prepend(long);
        let mut w2 = CompactWriter::new();
        p_heap.encode_compact(&mut w2);
        let bytes2 = w2.into_bytes();
        let mut r2 = CompactReader::new(&bytes2);
        let rt2 = StringPatch::decode_compact(&mut r2).expect("decode heap");
        assert_eq!(rt2, p_heap);
        let mut s2 = "_end".to_owned();
        rt2.apply(&mut s2);
        assert_eq!(s2, format!("{long}_end"));

        // Combined Full state (clear + prepend + append)
        let mut p_full = StringPatch::new();
        p_full.clear();
        p_full.prepend("pre_");
        p_full.append("_suf");
        let mut w3 = CompactWriter::new();
        p_full.encode_compact(&mut w3);
        let bytes3 = w3.into_bytes();
        let mut r3 = CompactReader::new(&bytes3);
        let rt3 = StringPatch::decode_compact(&mut r3).expect("decode full");
        assert_eq!(rt3, p_full);
        let mut s3 = "ignored".to_owned();
        rt3.apply(&mut s3);
        assert_eq!(s3, "pre__suf");
    }
}
