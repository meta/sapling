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

//! Schema-less Thrift protocol values, objects, and wire type tags.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::collections::BTreeSet;

use crate::PatchError;

/// Canonical Thrift wire type tag (`TType`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum TType {
    /// End-of-struct sentinel.
    Stop = 0,
    /// Boolean value.
    Bool = 2,
    /// Signed 8-bit integer.
    Byte = 3,
    /// 64-bit IEEE-754 float.
    Double = 4,
    /// Signed 16-bit integer.
    I16 = 6,
    /// Signed 32-bit integer.
    I32 = 8,
    /// Signed 64-bit integer.
    I64 = 10,
    /// UTF-8 string or raw binary bytes (identical on Binary and Compact wire).
    Binary = 11,
    /// Nested struct, union, or exception.
    Struct = 12,
    /// Key-value map.
    Map = 13,
    /// Unique element set.
    Set = 14,
    /// Ordered element list.
    List = 15,
    /// 32-bit IEEE-754 float.
    Float = 19,
}

impl TType {
    /// Decodes a Binary Protocol wire type byte.
    pub fn from_binary_byte(byte: u8) -> Result<Self, PatchError> {
        match byte {
            0 => Ok(Self::Stop),
            2 => Ok(Self::Bool),
            3 => Ok(Self::Byte),
            4 => Ok(Self::Double),
            6 => Ok(Self::I16),
            8 => Ok(Self::I32),
            10 => Ok(Self::I64),
            11 => Ok(Self::Binary),
            12 => Ok(Self::Struct),
            13 => Ok(Self::Map),
            14 => Ok(Self::Set),
            15 => Ok(Self::List),
            19 => Ok(Self::Float),
            other => Err(PatchError::InvalidWireType { tag: other }),
        }
    }

    /// Returns the human-readable Thrift type name.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Stop => "stop",
            Self::Bool => "bool",
            Self::Byte => "byte",
            Self::Double => "double",
            Self::I16 => "i16",
            Self::I32 => "i32",
            Self::I64 => "i64",
            Self::Binary => "binary",
            Self::Struct => "struct",
            Self::Map => "map",
            Self::Set => "set",
            Self::List => "list",
            Self::Float => "float",
        }
    }
}

/// Bit-preserving total-ordered wrapper for `f32` values used in [`ProtocolValue`].
#[derive(Debug, Clone, Copy)]
pub struct OrderedF32(pub f32);

impl PartialEq for OrderedF32 {
    fn eq(&self, other: &Self) -> bool {
        self.0.total_cmp(&other.0) == Ordering::Equal
    }
}

impl Eq for OrderedF32 {}

impl PartialOrd for OrderedF32 {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for OrderedF32 {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.total_cmp(&other.0)
    }
}

impl std::hash::Hash for OrderedF32 {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.0.to_bits().hash(state);
    }
}

/// Bit-preserving total-ordered wrapper for `f64` values used in [`ProtocolValue`].
#[derive(Debug, Clone, Copy)]
pub struct OrderedF64(pub f64);

impl PartialEq for OrderedF64 {
    fn eq(&self, other: &Self) -> bool {
        self.0.total_cmp(&other.0) == Ordering::Equal
    }
}

impl Eq for OrderedF64 {}

impl PartialOrd for OrderedF64 {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for OrderedF64 {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.total_cmp(&other.0)
    }
}

impl std::hash::Hash for OrderedF64 {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.0.to_bits().hash(state);
    }
}

/// A schema-less Thrift struct/union object keyed by 16-bit field ID.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProtocolObject {
    /// Fields keyed by Thrift field ID.
    pub fields: BTreeMap<i16, ProtocolValue>,
}

impl ProtocolObject {
    /// Creates an empty [`ProtocolObject`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns `true` if no fields are present.
    pub fn is_empty(&self) -> bool {
        self.fields.is_empty()
    }

    /// Returns the number of present fields.
    pub fn len(&self) -> usize {
        self.fields.len()
    }

    /// Returns a shared reference to the field with `id`, if present.
    pub fn get(&self, id: i16) -> Option<&ProtocolValue> {
        self.fields.get(&id)
    }

    /// Returns a mutable reference to the field with `id`, if present.
    pub fn get_mut(&mut self, id: i16) -> Option<&mut ProtocolValue> {
        self.fields.get_mut(&id)
    }

    /// Inserts or replaces field `id`.
    pub fn insert(&mut self, id: i16, value: ProtocolValue) -> Option<ProtocolValue> {
        self.fields.insert(id, value)
    }

    /// Removes field `id`, returning its previous value if present.
    pub fn remove(&mut self, id: i16) -> Option<ProtocolValue> {
        self.fields.remove(&id)
    }

    /// Returns `true` if field `id` is present.
    pub fn contains(&self, id: i16) -> bool {
        self.fields.contains_key(&id)
    }
}

/// Typed list representation preserving the declared wire element type when empty.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProtocolList {
    /// Declared wire element type.
    pub elem_type: TType,
    /// Ordered elements.
    pub elements: Vec<ProtocolValue>,
}

impl ProtocolList {
    /// Creates an empty list with the given wire element type.
    pub fn new(elem_type: TType) -> Self {
        Self {
            elem_type,
            elements: Vec::new(),
        }
    }

    /// Constructs a homogeneous list, validating every element matches `elem_type`.
    pub fn try_new(elem_type: TType, elements: Vec<ProtocolValue>) -> Result<Self, PatchError> {
        for elem in &elements {
            if elem.ttype() != elem_type {
                return Err(PatchError::HeterogeneousContainer {
                    expected: elem_type,
                    actual: elem.ttype(),
                });
            }
        }
        Ok(Self {
            elem_type,
            elements,
        })
    }

    /// Constructs a list inferring element type from the first element (or `TType::Binary` if empty).
    pub fn try_from_vec(elements: Vec<ProtocolValue>) -> Result<Self, PatchError> {
        let elem_type = elements
            .first()
            .map(ProtocolValue::ttype)
            .unwrap_or(TType::Binary);
        Self::try_new(elem_type, elements)
    }
}

/// Typed set representation preserving the declared wire element type when empty.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProtocolSet {
    /// Declared wire element type.
    pub elem_type: TType,
    /// Unique elements.
    pub elements: BTreeSet<ProtocolValue>,
}

impl ProtocolSet {
    /// Creates an empty set with the given wire element type.
    pub fn new(elem_type: TType) -> Self {
        Self {
            elem_type,
            elements: BTreeSet::new(),
        }
    }

    /// Constructs a homogeneous set, validating every element matches `elem_type`.
    pub fn try_new(
        elem_type: TType,
        elements: BTreeSet<ProtocolValue>,
    ) -> Result<Self, PatchError> {
        for elem in &elements {
            if elem.ttype() != elem_type {
                return Err(PatchError::HeterogeneousContainer {
                    expected: elem_type,
                    actual: elem.ttype(),
                });
            }
        }
        Ok(Self {
            elem_type,
            elements,
        })
    }

    /// Constructs a set inferring element type from the first element (or `TType::Binary` if empty).
    pub fn try_from_set(elements: BTreeSet<ProtocolValue>) -> Result<Self, PatchError> {
        let elem_type = elements
            .first()
            .map(ProtocolValue::ttype)
            .unwrap_or(TType::Binary);
        Self::try_new(elem_type, elements)
    }
}

/// Typed map representation preserving declared wire key/value types when empty.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProtocolMap {
    /// Declared wire key type.
    pub key_type: TType,
    /// Declared wire value type.
    pub value_type: TType,
    /// Key-value entries.
    pub entries: BTreeMap<ProtocolValue, ProtocolValue>,
}

impl ProtocolMap {
    /// Creates an empty map with the given wire key and value types.
    pub fn new(key_type: TType, value_type: TType) -> Self {
        Self {
            key_type,
            value_type,
            entries: BTreeMap::new(),
        }
    }

    /// Constructs a homogeneous map, validating every key and value type.
    pub fn try_new(
        key_type: TType,
        value_type: TType,
        entries: BTreeMap<ProtocolValue, ProtocolValue>,
    ) -> Result<Self, PatchError> {
        for (k, v) in &entries {
            if k.ttype() != key_type {
                return Err(PatchError::HeterogeneousContainer {
                    expected: key_type,
                    actual: k.ttype(),
                });
            }
            if v.ttype() != value_type {
                return Err(PatchError::HeterogeneousContainer {
                    expected: value_type,
                    actual: v.ttype(),
                });
            }
        }
        Ok(Self {
            key_type,
            value_type,
            entries,
        })
    }

    /// Constructs a map inferring key/value types from the first entry (or `TType::Binary` if empty).
    pub fn try_from_map(
        entries: BTreeMap<ProtocolValue, ProtocolValue>,
    ) -> Result<Self, PatchError> {
        let (key_type, value_type) = entries
            .first_key_value()
            .map(|(k, v)| (k.ttype(), v.ttype()))
            .unwrap_or((TType::Binary, TType::Binary));
        Self::try_new(key_type, value_type, entries)
    }
}

/// A schema-less Thrift wire value.
///
/// Strings and binary blobs share the same wire tag (`TType::Binary`) in both
/// Thrift Compact and Binary protocols, matching C++ `DynamicPatch`'s
/// `convertStringToBinary` normalization.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ProtocolValue {
    /// Boolean value.
    Bool(bool),
    /// Signed 8-bit integer.
    Byte(i8),
    /// Signed 16-bit integer.
    I16(i16),
    /// Signed 32-bit integer (also used for Thrift enums on wire).
    I32(i32),
    /// Signed 64-bit integer.
    I64(i64),
    /// 32-bit IEEE-754 floating point value.
    Float(OrderedF32),
    /// 64-bit IEEE-754 floating point value.
    Double(OrderedF64),
    /// UTF-8 string or raw binary bytes.
    Binary(Vec<u8>),
    /// Ordered homogeneous list.
    List(ProtocolList),
    /// Homogeneous set.
    Set(ProtocolSet),
    /// Homogeneous map.
    Map(ProtocolMap),
    /// Nested Thrift struct or union object.
    Object(ProtocolObject),
}

impl ProtocolValue {
    /// Returns the canonical Thrift wire type tag for this value.
    pub fn ttype(&self) -> TType {
        match self {
            Self::Bool(_) => TType::Bool,
            Self::Byte(_) => TType::Byte,
            Self::I16(_) => TType::I16,
            Self::I32(_) => TType::I32,
            Self::I64(_) => TType::I64,
            Self::Float(_) => TType::Float,
            Self::Double(_) => TType::Double,
            Self::Binary(_) => TType::Binary,
            Self::List(_) => TType::List,
            Self::Set(_) => TType::Set,
            Self::Map(_) => TType::Map,
            Self::Object(_) => TType::Struct,
        }
    }

    /// Returns the intrinsic Thrift default value for a given wire type.
    pub fn intrinsic_default(ttype: TType) -> Result<Self, PatchError> {
        match ttype {
            TType::Bool => Ok(Self::Bool(false)),
            TType::Byte => Ok(Self::Byte(0)),
            TType::I16 => Ok(Self::I16(0)),
            TType::I32 => Ok(Self::I32(0)),
            TType::I64 => Ok(Self::I64(0)),
            TType::Float => Ok(Self::Float(OrderedF32(0.0))),
            TType::Double => Ok(Self::Double(OrderedF64(0.0))),
            TType::Binary => Ok(Self::Binary(Vec::new())),
            TType::List => Ok(Self::List(ProtocolList::new(TType::Binary))),
            TType::Set => Ok(Self::Set(ProtocolSet::new(TType::Binary))),
            TType::Map => Ok(Self::Map(ProtocolMap::new(TType::Binary, TType::Binary))),
            TType::Struct => Ok(Self::Object(ProtocolObject::new())),
            TType::Stop => Err(PatchError::InvalidWireType { tag: 0 }),
        }
    }

    /// Returns the intrinsic Thrift empty value matching this value's wire type
    /// (preserving container element types).
    pub fn empty_like(&self) -> Self {
        match self {
            Self::Bool(_) => Self::Bool(false),
            Self::Byte(_) => Self::Byte(0),
            Self::I16(_) => Self::I16(0),
            Self::I32(_) => Self::I32(0),
            Self::I64(_) => Self::I64(0),
            Self::Float(_) => Self::Float(OrderedF32(0.0)),
            Self::Double(_) => Self::Double(OrderedF64(0.0)),
            Self::Binary(_) => Self::Binary(Vec::new()),
            Self::List(l) => Self::List(ProtocolList::new(l.elem_type)),
            Self::Set(s) => Self::Set(ProtocolSet::new(s.elem_type)),
            Self::Map(m) => Self::Map(ProtocolMap::new(m.key_type, m.value_type)),
            Self::Object(_) => Self::Object(ProtocolObject::new()),
        }
    }

    /// Attempts to view a binary value as UTF-8 text.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Binary(bytes) => std::str::from_utf8(bytes).ok(),
            _ => None,
        }
    }
}

impl From<bool> for ProtocolValue {
    fn from(v: bool) -> Self {
        Self::Bool(v)
    }
}
impl From<i8> for ProtocolValue {
    fn from(v: i8) -> Self {
        Self::Byte(v)
    }
}
impl From<i16> for ProtocolValue {
    fn from(v: i16) -> Self {
        Self::I16(v)
    }
}
impl From<i32> for ProtocolValue {
    fn from(v: i32) -> Self {
        Self::I32(v)
    }
}
impl From<i64> for ProtocolValue {
    fn from(v: i64) -> Self {
        Self::I64(v)
    }
}
impl From<f32> for ProtocolValue {
    fn from(v: f32) -> Self {
        Self::Float(OrderedF32(v))
    }
}
impl From<f64> for ProtocolValue {
    fn from(v: f64) -> Self {
        Self::Double(OrderedF64(v))
    }
}
impl From<String> for ProtocolValue {
    fn from(v: String) -> Self {
        Self::Binary(v.into_bytes())
    }
}
impl From<&str> for ProtocolValue {
    fn from(v: &str) -> Self {
        Self::Binary(v.as_bytes().to_vec())
    }
}
impl From<Vec<u8>> for ProtocolValue {
    fn from(v: Vec<u8>) -> Self {
        Self::Binary(v)
    }
}
impl From<&[u8]> for ProtocolValue {
    fn from(v: &[u8]) -> Self {
        Self::Binary(v.to_vec())
    }
}
impl From<ProtocolObject> for ProtocolValue {
    fn from(v: ProtocolObject) -> Self {
        Self::Object(v)
    }
}
