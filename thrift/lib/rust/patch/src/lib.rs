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

//! Native Thrift SafePatch runtime and Compact/Binary wire codec.
//!
//! Implements the canonical Thrift `PatchOp` wire format (`xplat/thrift/lib/thrift/patch_op.thrift`),
//! SafePatch v1/v2 version negotiation (`MAX_SAFE_PATCH_VERSION = 2`), strict envelope validation,
//! associative patch composition (`merge`), schema-less [`DynamicPatch`], and direct serialized
//! Compact/Binary application that preserves unknown fields verbatim — with zero `unsafe` code
//! and zero C++ dependencies.

#![deny(warnings)]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod any_patch;
pub mod container;
pub mod dynamic;
pub mod primitive;
pub mod protocol;
pub mod small_map;
pub mod structured;
pub mod value;

#[cfg(test)]
mod integration_tests;

use thiserror::Error;

pub use crate::any_patch::AnyPatch;
pub use crate::any_patch::SafePatchAny;
pub use crate::any_patch::SafePatchEnvelope;
pub use crate::any_patch::from_safe_patch_uri;
pub use crate::any_patch::to_safe_patch_uri;
pub use crate::container::ListPatch;
pub use crate::container::MapPatch;
pub use crate::container::SetPatch;
pub use crate::dynamic::DynamicPatch;
pub use crate::primitive::BinaryPatch;
pub use crate::primitive::BoolPatch;
pub use crate::primitive::BytePatch;
pub use crate::primitive::DoublePatch;
pub use crate::primitive::FloatPatch;
pub use crate::primitive::I16Patch;
pub use crate::primitive::I32Patch;
pub use crate::primitive::I64Patch;
pub use crate::primitive::StringPatch;
pub use crate::protocol::CompactPatchOutput;
pub use crate::protocol::CompactReader;
pub use crate::protocol::CompactWriter;
pub use crate::protocol::Protocol;
pub use crate::small_map::SmallFieldMap;
pub use crate::small_map::SmallFieldSet;
pub use crate::structured::StructPatch;
pub use crate::structured::UnionPatch;
pub use crate::value::OrderedF32;
pub use crate::value::OrderedF64;
pub use crate::value::ProtocolList;
pub use crate::value::ProtocolMap;
pub use crate::value::ProtocolObject;
pub use crate::value::ProtocolSet;
pub use crate::value::ProtocolValue;
pub use crate::value::TType;

/// Maximum SafePatch protocol version understood by this runtime
/// (matches `apache::thrift::op::detail::kThriftDynamicPatchVersion`).
pub const MAX_SAFE_PATCH_VERSION: i32 = 2;

/// Canonical Thrift `PatchOp` field IDs (`facebook.com/thrift/op/PatchOp`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(i16)]
pub enum PatchOp {
    /// Unspecified sentinel (`0`).
    Unspecified = 0,
    /// Set value, superseding all other operations (`1`).
    Assign = 1,
    /// Clear value to its intrinsic default (`2`).
    Clear = 2,
    /// Apply sub-patches before `remove`/`ensure`/`put` (`3`).
    PatchPrior = 3,
    /// Ensure a union arm is active (`4`).
    EnsureUnion = 4,
    /// Ensure struct fields or map keys (`tryPut`) exist (`5`).
    EnsureStruct = 5,
    /// Apply sub-patches after `remove`/`ensure`/`put` (`6`).
    PatchAfter = 6,
    /// Remove fields (struct), keys (map), or elements (set) (`7`).
    Remove = 7,
    /// Add (numeric/set) or prepend (list/string/binary) (`8`).
    Add = 8,
    /// Put (map), append (list/string/binary), or invert (bool) (`9`).
    Put = 9,
    /// Conditional `AnyPatch` sub-patch prior to `EnsureAny` (`10`, SafePatch v2).
    PatchIfTypeIsPrior = 10,
    /// Ensure `AnyStruct` holds a given type (`11`, SafePatch v2).
    EnsureAny = 11,
    /// Conditional `AnyPatch` sub-patch after `EnsureAny` (`12`, SafePatch v2).
    PatchIfTypeIsAfter = 12,
}

/// Errors produced during SafePatch encoding, decoding, validation, composition, or application.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum PatchError {
    /// Input buffer ended before a wire value completed.
    #[error("unexpected end of Thrift buffer (needed {needed} bytes)")]
    UnexpectedEof {
        /// Minimum byte count required.
        needed: usize,
    },
    /// Wire buffer contained unconsumed bytes after the decoded value.
    #[error("trailing data after Thrift payload ({remaining} unread bytes)")]
    TrailingData {
        /// Number of unread trailing bytes.
        remaining: usize,
    },
    /// Unknown or invalid Thrift wire type tag.
    #[error("invalid Thrift wire type tag: {tag}")]
    InvalidWireType {
        /// Raw wire type tag byte.
        tag: u8,
    },
    /// Nesting exceeded recursion limit.
    #[error("Thrift nesting depth limit exceeded ({limit})")]
    NestingLimitExceeded {
        /// Maximum allowed nesting depth.
        limit: usize,
    },
    /// Wire payload violated Thrift encoding invariants.
    #[error("malformed Thrift wire data: {detail}")]
    MalformedWireData {
        /// Specific decoding failure.
        detail: String,
    },
    /// Container contained mixed element/key/value wire types.
    #[error("heterogeneous container: expected {expected:?}, got {actual:?}")]
    HeterogeneousContainer {
        /// First/declared element type.
        expected: TType,
        /// Conflicting element type.
        actual: TType,
    },
    /// Patch operation field had an unexpected wire type.
    #[error("patch op field {op} expected {expected:?}, got {actual:?}")]
    FieldTypeMismatch {
        /// `PatchOp` field ID.
        op: i16,
        /// Expected wire type.
        expected: TType,
        /// Observed wire type.
        actual: TType,
    },
    /// Wire object carried an unrecognized `PatchOp` field ID for the patch kind.
    #[error("unknown patch op field {field_id} for {patch_kind}")]
    UnknownPatchOp {
        /// Patch kind name.
        patch_kind: &'static str,
        /// Unrecognized field ID.
        field_id: i16,
    },
    /// Attempted to convert or merge two incompatible patch kinds.
    #[error("incompatible patch kind: expected {expected}, got {actual}")]
    IncompatiblePatchKind {
        /// Expected patch kind.
        expected: &'static str,
        /// Actual patch kind.
        actual: &'static str,
    },
    /// Attempted to apply a patch to a value with an incompatible wire type.
    #[error("cannot apply {patch_kind} to wire value of type {actual:?}")]
    IncompatibleTargetValue {
        /// Patch kind name.
        patch_kind: &'static str,
        /// Target wire value type.
        actual: TType,
    },
    /// Required SafePatch envelope field was absent or invalid (`version <= 0` or empty `data`).
    #[error("missing required SafePatch envelope field `{field}`")]
    MissingEnvelopeField {
        /// Missing field name (`version` or `data`).
        field: &'static str,
    },
    /// SafePatch envelope declared a version newer than this runtime supports.
    #[error("unsupported SafePatch version {version} (max supported: {max_supported})")]
    UnsupportedSafePatchVersion {
        /// Version encoded in the SafePatch envelope.
        version: i32,
        /// Maximum version supported by this binary.
        max_supported: i32,
    },
    /// SafePatch URI did not follow the canonical `<target>SafePatch` convention.
    #[error("invalid SafePatch URI `{uri}`: {reason}")]
    InvalidSafePatchUri {
        /// Invalid URI string.
        uri: String,
        /// Violation reason.
        reason: &'static str,
    },
    /// SafePatch URI targeted a different Thrift type than expected.
    #[error("SafePatch target mismatch: expected `{expected_uri}`, got `{actual_uri}`")]
    TargetTypeMismatch {
        /// Expected target Thrift URI.
        expected_uri: String,
        /// Target URI extracted from the SafePatch envelope.
        actual_uri: String,
    },
    /// Unsupported protocol inside a SafePatch or `AnyStruct` envelope.
    #[error("unsupported protocol: {detail}")]
    UnsupportedProtocol {
        /// Description of the unsupported protocol.
        detail: String,
    },
    /// Invalid UTF-8 encountered while decoding a `StringPatch`.
    #[error("invalid UTF-8 in StringPatch: {detail}")]
    InvalidUtf8 {
        /// UTF-8 error message.
        detail: String,
    },
    /// Typed serialization or deserialization failure at the generated facade boundary.
    #[error("typed codec error: {detail}")]
    TypedCodec {
        /// Serialization or deserialization error detail.
        detail: String,
    },
}
