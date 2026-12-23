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

//! Typed Thrift `Any` (`any::Any`) pack, unpack, and inspection helpers for
//! `fbthrift`-generated Rust structs, unions, and exceptions.

use fbthrift::GetUri;
use fbthrift::binary_protocol;
use fbthrift::compact_protocol;
use fbthrift_patch::PatchError;
use fbthrift_patch::Protocol;

use crate::ThriftAny;
use crate::any_protocol_to_protocol;
use crate::extract_any_uri;

/// Thrift `type.TypeName` discriminator for user-defined URI-bearing types.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AnyTypeKind {
    /// Thrift `struct` (`TypeName::structType`).
    Struct,
    /// Thrift `union` (`TypeName::unionType`).
    Union,
    /// Thrift `exception` (`TypeName::exceptionType`).
    Exception,
}

/// Builds a canonical `type_::Type` carrying `uri` with `kind`.
pub fn thrift_type_for_uri(uri: &str, kind: AnyTypeKind) -> Result<type_::Type, PatchError> {
    if uri.is_empty() {
        return Err(PatchError::InvalidSafePatchUri {
            uri: String::new(),
            reason: "Thrift Any type URI must be non-empty",
        });
    }
    let type_uri = standard::TypeUri::uri(uri.to_owned());
    let name = match kind {
        AnyTypeKind::Struct => standard::TypeName::structType(type_uri),
        AnyTypeKind::Union => standard::TypeName::unionType(type_uri),
        AnyTypeKind::Exception => standard::TypeName::exceptionType(type_uri),
    };
    Ok(type_::Type {
        name,
        ..Default::default()
    })
}

/// Returns the URI string carried by `any.r#type`, if present.
#[inline]
pub fn any_uri(any: &ThriftAny) -> Option<&str> {
    extract_any_uri(&any.r#type)
}

/// Returns `true` if `any` carries `T`'s canonical Thrift URI (`<T as GetUri>::uri()`).
#[inline]
pub fn is_any_type<T: GetUri>(any: &ThriftAny) -> bool {
    let expected = T::uri();
    !expected.is_empty() && any_uri(any) == Some(expected)
}

/// Packs a Thrift value `value` into a [`ThriftAny`] using `kind` and `protocol`.
pub fn pack_any_with_protocol<T>(
    value: &T,
    kind: AnyTypeKind,
    protocol: Protocol,
) -> Result<ThriftAny, PatchError>
where
    T: compact_protocol::SerializeRef + binary_protocol::SerializeRef + GetUri,
{
    let any_type = thrift_type_for_uri(T::uri(), kind)?;
    let (proto_union, data) = match protocol {
        Protocol::Compact => (
            type_rep::ProtocolUnion::standard(standard::StandardProtocol::Compact),
            compact_protocol::serialize_ref(value).to_vec(),
        ),
        Protocol::Binary => (
            type_rep::ProtocolUnion::standard(standard::StandardProtocol::Binary),
            binary_protocol::serialize_ref(value).to_vec(),
        ),
    };
    Ok(ThriftAny {
        r#type: any_type,
        protocol: proto_union,
        data,
        ..Default::default()
    })
}

/// Packs a Thrift `struct` value into a Compact-encoded [`ThriftAny`].
#[inline]
pub fn pack_any<T: compact_protocol::SerializeRef + GetUri>(
    value: &T,
) -> Result<ThriftAny, PatchError> {
    let any_type = thrift_type_for_uri(T::uri(), AnyTypeKind::Struct)?;
    Ok(ThriftAny {
        r#type: any_type,
        protocol: type_rep::ProtocolUnion::standard(standard::StandardProtocol::Compact),
        data: compact_protocol::serialize_ref(value).to_vec(),
        ..Default::default()
    })
}

/// Packs a Thrift `struct` value into a Binary-encoded [`ThriftAny`].
#[inline]
pub fn pack_any_binary<T: binary_protocol::SerializeRef + GetUri>(
    value: &T,
) -> Result<ThriftAny, PatchError> {
    let any_type = thrift_type_for_uri(T::uri(), AnyTypeKind::Struct)?;
    Ok(ThriftAny {
        r#type: any_type,
        protocol: type_rep::ProtocolUnion::standard(standard::StandardProtocol::Binary),
        data: binary_protocol::serialize_ref(value).to_vec(),
        ..Default::default()
    })
}

/// Packs a Thrift `union` value into a Compact-encoded [`ThriftAny`].
#[inline]
pub fn pack_union_any<T: compact_protocol::SerializeRef + GetUri>(
    value: &T,
) -> Result<ThriftAny, PatchError> {
    let any_type = thrift_type_for_uri(T::uri(), AnyTypeKind::Union)?;
    Ok(ThriftAny {
        r#type: any_type,
        protocol: type_rep::ProtocolUnion::standard(standard::StandardProtocol::Compact),
        data: compact_protocol::serialize_ref(value).to_vec(),
        ..Default::default()
    })
}

/// Unpacks `any` into `T` if its URI matches `<T as GetUri>::uri()`, returning `Ok(None)`
/// on URI mismatch. Supports both Compact and Binary payloads transparently.
pub fn try_unpack_any<T>(any: &ThriftAny) -> Result<Option<T>, PatchError>
where
    T: compact_protocol::DeserializeSlice + binary_protocol::DeserializeSlice + GetUri,
{
    let expected = T::uri();
    if expected.is_empty() {
        return Err(PatchError::InvalidSafePatchUri {
            uri: String::new(),
            reason: "expected target Thrift type has an empty URI",
        });
    }
    if any_uri(any) != Some(expected) {
        return Ok(None);
    }
    let decoded = decode_any_payload::<T>(any)?;
    Ok(Some(decoded))
}

/// Unpacks `any` into `T`, returning [`PatchError::TargetTypeMismatch`] when `any` holds
/// a different Thrift type. Supports both Compact and Binary payloads transparently.
pub fn unpack_any<T>(any: &ThriftAny) -> Result<T, PatchError>
where
    T: compact_protocol::DeserializeSlice + binary_protocol::DeserializeSlice + GetUri,
{
    let expected = T::uri();
    if expected.is_empty() {
        return Err(PatchError::InvalidSafePatchUri {
            uri: String::new(),
            reason: "expected target Thrift type has an empty URI",
        });
    }
    let actual = any_uri(any).unwrap_or("");
    if actual != expected {
        return Err(PatchError::TargetTypeMismatch {
            expected_uri: expected.to_owned(),
            actual_uri: actual.to_owned(),
        });
    }
    decode_any_payload::<T>(any)
}

fn decode_any_payload<T>(any: &ThriftAny) -> Result<T, PatchError>
where
    T: compact_protocol::DeserializeSlice + binary_protocol::DeserializeSlice,
{
    let proto = any_protocol_to_protocol(&any.protocol)?;
    let result = match proto {
        Protocol::Compact => compact_protocol::deserialize::<T, _, _>(&any.data[..]),
        Protocol::Binary => binary_protocol::deserialize::<T, _, _>(&any.data[..]),
    };
    result.map_err(|e| PatchError::TypedCodec {
        detail: e.to_string(),
    })
}
