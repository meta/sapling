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

//! Typed `fbthrift` SafePatch runtime backing `--gen rust_patch` facades.
//!
//! Bridges `fbthrift`-generated Rust structs, unions, enums, and `<T>SafePatch`
//! envelopes directly onto [`fbthrift_patch`] with zero `unsafe` code and zero
//! C++ FFI dependencies.

#![deny(warnings)]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod any_helpers;
pub mod static_patch;

use fbthrift::compact_protocol::DeserializeSlice;
use fbthrift::compact_protocol::SerializeRef;
pub use fbthrift_patch::AnyPatch;
pub use fbthrift_patch::BinaryPatch;
pub use fbthrift_patch::BoolPatch;
pub use fbthrift_patch::BytePatch;
pub use fbthrift_patch::CompactPatchOutput;
pub use fbthrift_patch::CompactReader;
pub use fbthrift_patch::CompactWriter;
pub use fbthrift_patch::DoublePatch;
pub use fbthrift_patch::DynamicPatch;
pub use fbthrift_patch::FloatPatch;
pub use fbthrift_patch::I16Patch;
pub use fbthrift_patch::I32Patch;
pub use fbthrift_patch::I64Patch;
pub use fbthrift_patch::ListPatch;
pub use fbthrift_patch::MapPatch;
pub use fbthrift_patch::OrderedF32;
pub use fbthrift_patch::OrderedF64;
pub use fbthrift_patch::PatchError;
pub use fbthrift_patch::PatchOp;
pub use fbthrift_patch::Protocol;
pub use fbthrift_patch::ProtocolList;
pub use fbthrift_patch::ProtocolMap;
pub use fbthrift_patch::ProtocolObject;
pub use fbthrift_patch::ProtocolSet;
pub use fbthrift_patch::ProtocolValue;
pub use fbthrift_patch::SafePatchAny;
pub use fbthrift_patch::SafePatchEnvelope;
pub use fbthrift_patch::SetPatch;
pub use fbthrift_patch::SmallFieldMap;
pub use fbthrift_patch::SmallFieldSet;
pub use fbthrift_patch::StringPatch;
pub use fbthrift_patch::StructPatch;
pub use fbthrift_patch::TType;
pub use fbthrift_patch::UnionPatch;
use fbthrift_patch::from_safe_patch_uri;
use fbthrift_patch::protocol::decode_compact_object;
use fbthrift_patch::protocol::encode_compact_object;
use fbthrift_patch::to_safe_patch_uri;

pub use crate::any_helpers::AnyTypeKind;
pub use crate::any_helpers::any_uri;
pub use crate::any_helpers::is_any_type;
pub use crate::any_helpers::pack_any;
pub use crate::any_helpers::pack_any_binary;
pub use crate::any_helpers::pack_any_with_protocol;
pub use crate::any_helpers::pack_union_any;
pub use crate::any_helpers::thrift_type_for_uri;
pub use crate::any_helpers::try_unpack_any;
pub use crate::any_helpers::unpack_any;

/// Encodes an `fbthrift` struct/union into a [`ProtocolObject`] via Compact Protocol.
pub fn encode_thrift_object<T: SerializeRef>(value: &T) -> Result<ProtocolObject, PatchError> {
    let bytes = fbthrift::compact_protocol::serialize_ref(value);
    decode_compact_object(&bytes)
}

/// Decodes an `fbthrift` struct/union from a [`ProtocolObject`] via Compact Protocol.
pub fn decode_thrift_object<T: DeserializeSlice>(obj: &ProtocolObject) -> Result<T, PatchError> {
    let bytes = encode_compact_object(obj);
    fbthrift::compact_protocol::deserialize::<T, _, _>(&bytes[..]).map_err(|e| {
        PatchError::TypedCodec {
            detail: e.to_string(),
        }
    })
}

/// Re-exported Thrift `Any` struct (`any::Any`, identical to `ThriftAny`).
pub type ThriftAny = any::Any;

/// Extracts the URI string from a Thrift `type_::Type` (if it carries a URI name).
pub(crate) fn extract_any_uri(any_ty: &type_::Type) -> Option<&str> {
    let type_uri = match &any_ty.name {
        standard::TypeName::structType(u)
        | standard::TypeName::unionType(u)
        | standard::TypeName::exceptionType(u)
        | standard::TypeName::enumType(u) => u,
        _ => return None,
    };
    match type_uri {
        standard::TypeUri::uri(s) => Some(s.as_str()),
        _ => None,
    }
}

pub(crate) fn any_protocol_to_protocol(
    proto: &type_rep::ProtocolUnion,
) -> Result<Protocol, PatchError> {
    match proto {
        type_rep::ProtocolUnion::standard(standard::StandardProtocol::Compact) => {
            Ok(Protocol::Compact)
        }
        type_rep::ProtocolUnion::standard(standard::StandardProtocol::Binary) => {
            Ok(Protocol::Binary)
        }
        other => Err(PatchError::UnsupportedProtocol {
            detail: format!("{other:?}"),
        }),
    }
}

/// Decodes and validates a Thrift `Any`-wrapped SafePatch envelope for `expected_target_uri`.
pub fn decode_safe_patch_any_for_uri(
    any: &ThriftAny,
    expected_target_uri: &str,
) -> Result<SafePatchEnvelope, PatchError> {
    let Some(actual_safe_uri) = extract_any_uri(&any.r#type) else {
        return Err(PatchError::InvalidSafePatchUri {
            uri: format!("{:?}", any.r#type.name),
            reason: "Any type must carry a canonical SafePatch struct URI",
        });
    };
    if !matches!(any.r#type.name, standard::TypeName::structType(_)) {
        return Err(PatchError::InvalidSafePatchUri {
            uri: actual_safe_uri.to_owned(),
            reason: "SafePatch Any type must be a structType",
        });
    }
    let actual_target = from_safe_patch_uri(actual_safe_uri)?;
    if actual_target != expected_target_uri {
        return Err(PatchError::TargetTypeMismatch {
            expected_uri: expected_target_uri.to_owned(),
            actual_uri: actual_target,
        });
    }
    let protocol = any_protocol_to_protocol(&any.protocol)?;
    SafePatchEnvelope::decode(protocol, &any.data)
}

/// Encodes a [`SafePatchEnvelope`] wrapped in a canonical Thrift `Any` for `target_uri`.
pub fn encode_safe_patch_any_for_uri(
    target_uri: &str,
    envelope: &SafePatchEnvelope,
) -> Result<ThriftAny, PatchError> {
    let safe_uri = to_safe_patch_uri(target_uri)?;
    let any_type = type_::Type {
        name: standard::TypeName::structType(standard::TypeUri::uri(safe_uri)),
        ..Default::default()
    };
    Ok(ThriftAny {
        r#type: any_type,
        protocol: type_rep::ProtocolUnion::standard(standard::StandardProtocol::Compact),
        data: envelope.encode(Protocol::Compact),
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_patch_any_round_trip_and_target_validation() {
        let env = SafePatchEnvelope {
            version: 1,
            data: vec![0x00],
        };
        let uri = "facebook.com/thrift/test/MyStruct";
        let any = encode_safe_patch_any_for_uri(uri, &env).expect("encode SafePatch Any");
        let decoded = decode_safe_patch_any_for_uri(&any, uri).expect("decode SafePatch Any");
        assert_eq!(decoded, env);

        let mismatch = decode_safe_patch_any_for_uri(&any, "facebook.com/thrift/test/Other");
        assert!(
            matches!(mismatch, Err(PatchError::TargetTypeMismatch { .. })),
            "mismatched target URI must fail with TargetTypeMismatch, got {mismatch:?}"
        );
    }

    #[test]
    fn validate_safe_patch_version_bounds() {
        assert!(static_patch::validate_safe_patch_version(1).is_ok());
        assert!(static_patch::validate_safe_patch_version(2).is_ok());
        for invalid in [i32::MIN, -1, 0, 99] {
            assert!(
                matches!(
                    static_patch::validate_safe_patch_version(invalid),
                    Err(PatchError::UnsupportedSafePatchVersion { version, .. }) if version == invalid
                ),
                "version {invalid} must be rejected"
            );
        }
    }

    #[test]
    fn string_patch_passthrough_allows_unvalidated_bytes() {
        use crate::static_patch::StaticFieldPatch;

        let invalid_utf8: &[u8] = &[0xFF, 0xFE, 0x80];
        let mut src_w = CompactWriter::new();
        let saved = src_w.begin_struct();
        src_w.write_field_header(1, TType::Binary);
        src_w.write_binary(invalid_utf8);
        src_w.end_struct(saved);
        let src_bytes = src_w.into_bytes();

        let mut r = CompactReader::new(&src_bytes);
        let r_saved = r.begin_struct().expect("begin");
        let (fid, tty, bval) = r.read_field_begin().expect("field").expect("some");
        let mut out_w = CompactWriter::new();
        let out_saved = out_w.begin_struct();
        StringPatch::apply_compact_field(None, None, fid, tty, bval, &mut r, &mut out_w)
            .expect("passthrough must not reject invalid UTF-8");
        out_w.end_struct(out_saved);
        r.end_struct(r_saved);
        assert_eq!(out_w.into_bytes(), src_bytes);

        let mut r2 = CompactReader::new(&src_bytes);
        let _ = r2.begin_struct().expect("begin");
        let (fid2, tty2, bval2) = r2.read_field_begin().expect("field").expect("some");
        let mut p = StringPatch::new();
        p.append("_x");
        let mut out_w2 = CompactWriter::new();
        let _ = out_w2.begin_struct();
        let err = StringPatch::apply_compact_field(
            Some(&p),
            None,
            fid2,
            tty2,
            bval2,
            &mut r2,
            &mut out_w2,
        );
        assert!(
            matches!(err, Err(PatchError::InvalidUtf8 { .. })),
            "patched string field must reject invalid UTF-8, got {err:?}"
        );
    }

    #[test]
    fn decode_safe_patch_any_rejects_unsupported_protocol() {
        let env = SafePatchEnvelope {
            version: 1,
            data: vec![0x00],
        };
        let mut any = encode_safe_patch_any_for_uri("facebook.com/thrift/test/S", &env)
            .expect("encode SafePatch Any");
        any.protocol = type_rep::ProtocolUnion::standard(standard::StandardProtocol::SimpleJson);
        let err = decode_safe_patch_any_for_uri(&any, "facebook.com/thrift/test/S");
        assert!(
            matches!(err, Err(PatchError::UnsupportedProtocol { .. })),
            "SimpleJson protocol must be rejected, got {err:?}"
        );
    }
}
