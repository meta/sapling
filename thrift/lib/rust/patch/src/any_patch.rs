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

//! Thrift `AnyPatch` (v1 + v2 operations) and canonical SafePatch URI / envelope validation.

use std::collections::BTreeMap;

use crate::MAX_SAFE_PATCH_VERSION;
use crate::PatchError;
use crate::PatchOp;
use crate::dynamic::DynamicPatch;
use crate::protocol::Protocol;
use crate::protocol::decode_compact_object;
use crate::protocol::decode_object;
use crate::protocol::encode_compact_object;
use crate::protocol::encode_object;
use crate::value::ProtocolList;
use crate::value::ProtocolObject;
use crate::value::ProtocolValue;
use crate::value::TType;

const PATCH_URI_SUFFIX: &str = "Patch";
const SAFE_PATCH_URI_SUFFIX: &str = "SafePatch";

/// Transforms a Thrift target type URI into its canonical SafePatch URI
/// (matching `apache::thrift::protocol::detail::toSafePatchUri`).
pub fn to_safe_patch_uri(target_uri: &str) -> Result<String, PatchError> {
    if target_uri.is_empty() {
        return Err(PatchError::InvalidSafePatchUri {
            uri: target_uri.to_owned(),
            reason: "target URI must not be empty",
        });
    }
    if target_uri.ends_with(PATCH_URI_SUFFIX) {
        return Err(PatchError::InvalidSafePatchUri {
            uri: target_uri.to_owned(),
            reason: "URI already ends with Patch",
        });
    }
    Ok(format!("{target_uri}{SAFE_PATCH_URI_SUFFIX}"))
}

/// Validates a canonical SafePatch URI and strips its `SafePatch` suffix to recover
/// the target type URI (matching `apache::thrift::protocol::detail::fromSafePatchUri`).
pub fn from_safe_patch_uri(safe_patch_uri: &str) -> Result<String, PatchError> {
    match safe_patch_uri.strip_suffix(SAFE_PATCH_URI_SUFFIX) {
        Some(target) if !target.is_empty() => Ok(target.to_owned()),
        _ => Err(PatchError::InvalidSafePatchUri {
            uri: safe_patch_uri.to_owned(),
            reason: "URI must end with SafePatch and have a non-empty target prefix",
        }),
    }
}

/// Wire representation of a generated `<T>SafePatch` struct (`{ 1: i32 version, 2: binary data }`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SafePatchEnvelope {
    /// Minimum SafePatch protocol version required to interpret `data` (`1` or `2`).
    pub version: i32,
    /// Compact-encoded `DynamicPatch` payload.
    pub data: Vec<u8>,
}

impl SafePatchEnvelope {
    /// Validates envelope version bounds and presence of payload bytes.
    pub fn validate_header(&self) -> Result<(), PatchError> {
        if self.version <= 0 {
            return Err(PatchError::MissingEnvelopeField { field: "version" });
        }
        if self.version > MAX_SAFE_PATCH_VERSION {
            return Err(PatchError::UnsupportedSafePatchVersion {
                version: self.version,
                max_supported: MAX_SAFE_PATCH_VERSION,
            });
        }
        if self.data.is_empty() {
            return Err(PatchError::MissingEnvelopeField { field: "data" });
        }
        Ok(())
    }

    /// Encodes `{ 1: version, 2: data }` using the requested wire protocol.
    pub fn encode(&self, protocol: Protocol) -> Vec<u8> {
        let mut obj = ProtocolObject::new();
        obj.insert(1, ProtocolValue::I32(self.version));
        obj.insert(2, ProtocolValue::Binary(self.data.clone()));
        encode_object(protocol, &obj)
    }

    /// Decodes `{ 1: version, 2: data }` from the requested wire protocol, rejecting
    /// missing required fields, unsupported versions, and trailing bytes.
    pub fn decode(protocol: Protocol, bytes: &[u8]) -> Result<Self, PatchError> {
        let obj = decode_object(protocol, bytes)?;
        let version = match obj.get(1) {
            Some(ProtocolValue::I32(v)) => *v,
            Some(other) => {
                return Err(PatchError::FieldTypeMismatch {
                    op: 1,
                    expected: TType::I32,
                    actual: other.ttype(),
                });
            }
            None => return Err(PatchError::MissingEnvelopeField { field: "version" }),
        };
        let data = match obj.get(2) {
            Some(ProtocolValue::Binary(b)) => b.clone(),
            Some(other) => {
                return Err(PatchError::FieldTypeMismatch {
                    op: 2,
                    expected: TType::Binary,
                    actual: other.ttype(),
                });
            }
            None => return Err(PatchError::MissingEnvelopeField { field: "data" }),
        };
        let env = Self { version, data };
        env.validate_header()?;
        Ok(env)
    }
}

/// Complete Thrift `Any`-wrapped SafePatch envelope for cross-service boundaries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SafePatchAny {
    /// Canonical SafePatch URI (e.g. `meta.com/foo/BarSafePatch`).
    pub safe_patch_uri: String,
    /// Protocol used to serialize the inner [`SafePatchEnvelope`].
    pub protocol: Protocol,
    /// Serialized [`SafePatchEnvelope`] bytes.
    pub data: Vec<u8>,
}

impl SafePatchAny {
    /// Wraps a [`SafePatchEnvelope`] for `target_uri` as a Compact-encoded [`SafePatchAny`].
    pub fn from_envelope(
        target_uri: &str,
        envelope: &SafePatchEnvelope,
    ) -> Result<Self, PatchError> {
        let safe_patch_uri = to_safe_patch_uri(target_uri)?;
        Ok(Self {
            safe_patch_uri,
            protocol: Protocol::Compact,
            data: envelope.encode(Protocol::Compact),
        })
    }

    /// Validates the SafePatch URI against `expected_target_uri`, decodes the outer
    /// envelope (rejecting trailing bytes and unsupported versions), and returns the
    /// validated [`SafePatchEnvelope`].
    pub fn decode_for_target(
        &self,
        expected_target_uri: &str,
    ) -> Result<SafePatchEnvelope, PatchError> {
        let actual_target = from_safe_patch_uri(&self.safe_patch_uri)?;
        if actual_target != expected_target_uri {
            return Err(PatchError::TargetTypeMismatch {
                expected_uri: expected_target_uri.to_owned(),
                actual_uri: actual_target,
            });
        }
        SafePatchEnvelope::decode(self.protocol, &self.data)
    }
}

/// Patch for a Thrift `AnyStruct` (`facebook.com/thrift/op/AnyPatch`).
///
/// Operations `assign` and `clear` stay at SafePatch v1; conditional
/// `patch_if_type_is_prior`, `ensure_any`, and `patch_if_type_is_after` require v2.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AnyPatch {
    assign: Option<ProtocolObject>,
    clear: bool,
    patch_if_type_is_prior: BTreeMap<ProtocolObject, DynamicPatch>,
    ensure_any: Option<ProtocolObject>,
    patch_if_type_is_after: BTreeMap<ProtocolObject, DynamicPatch>,
}

impl AnyPatch {
    /// Creates an empty no-op `AnyPatch`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns `true` if this patch performs no operations.
    pub fn is_empty(&self) -> bool {
        self.assign.is_none()
            && !self.clear
            && self.patch_if_type_is_prior.is_empty()
            && self.ensure_any.is_none()
            && self.patch_if_type_is_after.is_empty()
    }

    /// Assigns an `AnyStruct` object, superseding all prior operations.
    pub fn assign(&mut self, any_obj: ProtocolObject) {
        *self = Self::new();
        self.assign = Some(any_obj);
    }

    /// Clears the `AnyStruct`, superseding all prior operations.
    pub fn clear(&mut self) {
        *self = Self::new();
        self.clear = true;
    }

    /// Ensures the stored `AnyStruct` holds the type of `default_any` (v2 op).
    pub fn ensure_any(&mut self, default_any: ProtocolObject) {
        if let Some(ref assigned) = self.assign {
            if assigned.get(1) == default_any.get(1) {
                return;
            }
            self.assign = Some(default_any);
            return;
        }
        if self.clear {
            self.assign(default_any);
            return;
        }
        if let Some(ref existing) = self.ensure_any {
            if existing.get(1) == default_any.get(1) {
                return;
            }
            self.assign(default_any);
            return;
        }
        self.ensure_any = Some(default_any);
    }

    /// Applies `patch` if the stored `AnyStruct` has type `type_obj` (v2 op).
    pub fn patch_if_type_is(
        &mut self,
        type_obj: ProtocolObject,
        patch: DynamicPatch,
    ) -> Result<(), PatchError> {
        if patch.is_empty() {
            return Ok(());
        }
        if let Some(ref mut assigned) = self.assign {
            if assigned.get(1) == Some(&ProtocolValue::Object(type_obj)) {
                apply_single_any_patch(assigned, &patch)?;
            }
            return Ok(());
        }
        let map = if self.ensure_any.is_some() {
            &mut self.patch_if_type_is_after
        } else {
            &mut self.patch_if_type_is_prior
        };
        match map.get_mut(&type_obj) {
            Some(existing) => existing.merge(&patch),
            None => {
                map.insert(type_obj, patch);
                Ok(())
            }
        }
    }

    /// Returns `2` if any v2 conditional Any operation is present, otherwise `1`.
    pub fn min_safe_patch_version(&self) -> i32 {
        if !self.patch_if_type_is_prior.is_empty()
            || self.ensure_any.is_some()
            || !self.patch_if_type_is_after.is_empty()
        {
            2
        } else {
            1
        }
    }

    /// Applies this `AnyPatch` in place to an `AnyStruct` wire [`ProtocolObject`].
    pub fn apply(&self, any_obj: &mut ProtocolObject) -> Result<(), PatchError> {
        if let Some(ref assigned) = self.assign {
            *any_obj = assigned.clone();
            return Ok(());
        }
        if self.clear {
            any_obj.fields.clear();
        }
        apply_conditional_any_patches(any_obj, &self.patch_if_type_is_prior)?;
        if let Some(ref ensured) = self.ensure_any
            && any_obj.get(1) != ensured.get(1)
        {
            *any_obj = ensured.clone();
        }
        apply_conditional_any_patches(any_obj, &self.patch_if_type_is_after)?;
        Ok(())
    }

    /// Composes `other` after `self` atomically (leaving `self` unchanged on error).
    pub fn merge(&mut self, other: &Self) -> Result<(), PatchError> {
        if let Some(ref assigned) = other.assign {
            self.assign(assigned.clone());
            return Ok(());
        }
        let mut next = self.clone();
        if other.clear {
            next.clear();
        }
        for (ty, p) in &other.patch_if_type_is_prior {
            next.patch_if_type_is(ty.clone(), p.clone())?;
        }
        if let Some(ref ensured) = other.ensure_any {
            next.ensure_any(ensured.clone());
        }
        for (ty, p) in &other.patch_if_type_is_after {
            next.patch_if_type_is(ty.clone(), p.clone())?;
        }
        *self = next;
        Ok(())
    }

    /// Encodes this `AnyPatch` into canonical [`ProtocolObject`] wire form.
    pub fn to_object(&self) -> ProtocolObject {
        let mut obj = ProtocolObject::new();
        if let Some(ref assigned) = self.assign {
            obj.insert(
                PatchOp::Assign as i16,
                ProtocolValue::Object(assigned.clone()),
            );
            return obj;
        }
        if self.clear {
            obj.insert(PatchOp::Clear as i16, ProtocolValue::Bool(true));
        }
        if !self.patch_if_type_is_prior.is_empty() {
            obj.insert(
                PatchOp::PatchIfTypeIsPrior as i16,
                encode_type_to_patch_list(&self.patch_if_type_is_prior),
            );
        }
        if let Some(ref ensured) = self.ensure_any {
            obj.insert(
                PatchOp::EnsureAny as i16,
                ProtocolValue::Object(ensured.clone()),
            );
        }
        if !self.patch_if_type_is_after.is_empty() {
            obj.insert(
                PatchOp::PatchIfTypeIsAfter as i16,
                encode_type_to_patch_list(&self.patch_if_type_is_after),
            );
        }
        obj
    }

    /// Decodes an `AnyPatch` from a wire [`ProtocolObject`].
    pub fn from_object(obj: &ProtocolObject) -> Result<Self, PatchError> {
        let mut patch = Self::new();
        for (&fid, val) in &obj.fields {
            match fid {
                f if f == PatchOp::Assign as i16 => match val {
                    ProtocolValue::Object(o) => patch.assign = Some(o.clone()),
                    other => {
                        return Err(PatchError::FieldTypeMismatch {
                            op: fid,
                            expected: TType::Struct,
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
                f if f == PatchOp::PatchIfTypeIsPrior as i16 => {
                    patch.patch_if_type_is_prior = decode_type_to_patch_list(fid, val)?;
                }
                f if f == PatchOp::EnsureAny as i16 => match val {
                    ProtocolValue::Object(o) => patch.ensure_any = Some(o.clone()),
                    other => {
                        return Err(PatchError::FieldTypeMismatch {
                            op: fid,
                            expected: TType::Struct,
                            actual: other.ttype(),
                        });
                    }
                },
                f if f == PatchOp::PatchIfTypeIsAfter as i16 => {
                    patch.patch_if_type_is_after = decode_type_to_patch_list(fid, val)?;
                }
                unknown => {
                    return Err(PatchError::UnknownPatchOp {
                        patch_kind: "AnyPatch",
                        field_id: unknown,
                    });
                }
            }
        }
        if let Some(assigned) = patch.assign.take() {
            let mut clean = Self::new();
            clean.assign(assigned);
            return Ok(clean);
        }
        Ok(patch)
    }
}

fn encode_type_to_patch_list(map: &BTreeMap<ProtocolObject, DynamicPatch>) -> ProtocolValue {
    let elements = map
        .iter()
        .map(|(ty, patch)| {
            let mut patch_any = ProtocolObject::new();
            // ProtocolUnion::standard(Compact = 2)
            let mut proto_union = ProtocolObject::new();
            proto_union.insert(1, ProtocolValue::I32(2));
            patch_any.insert(1, ProtocolValue::Object(ty.clone()));
            patch_any.insert(2, ProtocolValue::Object(proto_union));
            patch_any.insert(
                3,
                ProtocolValue::Binary(encode_compact_object(&patch.to_object())),
            );

            let mut entry = ProtocolObject::new();
            entry.insert(1, ProtocolValue::Object(ty.clone()));
            entry.insert(2, ProtocolValue::Object(patch_any));
            ProtocolValue::Object(entry)
        })
        .collect();
    ProtocolValue::List(ProtocolList {
        elem_type: TType::Struct,
        elements,
    })
}

fn decode_type_to_patch_list(
    fid: i16,
    val: &ProtocolValue,
) -> Result<BTreeMap<ProtocolObject, DynamicPatch>, PatchError> {
    let ProtocolValue::List(list) = val else {
        return Err(PatchError::FieldTypeMismatch {
            op: fid,
            expected: TType::List,
            actual: val.ttype(),
        });
    };
    let mut out = BTreeMap::new();
    for elem in &list.elements {
        let ProtocolValue::Object(entry) = elem else {
            return Err(PatchError::FieldTypeMismatch {
                op: fid,
                expected: TType::Struct,
                actual: elem.ttype(),
            });
        };
        let Some(ProtocolValue::Object(ty)) = entry.get(1) else {
            return Err(PatchError::MalformedWireData {
                detail: "TypeToPatchInternalDoNotUse missing field 1 (type)".to_owned(),
            });
        };
        let Some(ProtocolValue::Object(patch_any)) = entry.get(2) else {
            return Err(PatchError::MalformedWireData {
                detail: "TypeToPatchInternalDoNotUse missing field 2 (patch)".to_owned(),
            });
        };
        let Some(ProtocolValue::Binary(patch_bytes)) = patch_any.get(3) else {
            return Err(PatchError::MalformedWireData {
                detail: "AnyPatch sub-patch Any missing field 3 (data)".to_owned(),
            });
        };
        let patch_obj = decode_compact_object(patch_bytes)?;
        let sub_patch = DynamicPatch::from_object(&patch_obj)?;
        out.insert(ty.clone(), sub_patch);
    }
    Ok(out)
}

fn apply_single_any_patch(
    any_obj: &mut ProtocolObject,
    sub_patch: &DynamicPatch,
) -> Result<(), PatchError> {
    let proto = match any_obj.get(2) {
        Some(ProtocolValue::Object(p)) => match p.get(1) {
            Some(ProtocolValue::I32(1)) => Protocol::Binary,
            Some(ProtocolValue::I32(2)) => Protocol::Compact,
            _ => {
                return Err(PatchError::UnsupportedProtocol {
                    detail: "AnyStruct protocol must be StandardProtocol::Binary or Compact"
                        .to_owned(),
                });
            }
        },
        _ => {
            return Err(PatchError::UnsupportedProtocol {
                detail: "AnyStruct missing protocol field".to_owned(),
            });
        }
    };
    let Some(ProtocolValue::Binary(data)) = any_obj.get(3) else {
        return Err(PatchError::MalformedWireData {
            detail: "AnyStruct missing data field".to_owned(),
        });
    };
    let inner_obj = decode_object(proto, data)?;
    let mut wrapped = ProtocolValue::Object(inner_obj);
    sub_patch.apply(&mut wrapped)?;
    let ProtocolValue::Object(updated) = wrapped else {
        return Err(PatchError::IncompatibleTargetValue {
            patch_kind: "AnyPatch",
            actual: wrapped.ttype(),
        });
    };
    any_obj.insert(3, ProtocolValue::Binary(encode_object(proto, &updated)));
    Ok(())
}

fn apply_conditional_any_patches(
    any_obj: &mut ProtocolObject,
    patches: &BTreeMap<ProtocolObject, DynamicPatch>,
) -> Result<(), PatchError> {
    if patches.is_empty() {
        return Ok(());
    }
    let Some(ProtocolValue::Object(current_ty)) = any_obj.get(1) else {
        return Ok(());
    };
    let Some(sub_patch) = patches.get(current_ty) else {
        return Ok(());
    };
    apply_single_any_patch(any_obj, sub_patch)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::primitive::I32Patch;
    use crate::structured::StructPatch;

    fn make_type_struct(uri: &str) -> ProtocolObject {
        let mut type_uri = ProtocolObject::new();
        type_uri.insert(2, ProtocolValue::Binary(uri.as_bytes().to_vec()));
        let mut type_name = ProtocolObject::new();
        type_name.insert(14, ProtocolValue::Object(type_uri));
        let mut ts = ProtocolObject::new();
        ts.insert(1, ProtocolValue::Object(type_name));
        ts
    }

    fn make_any_struct(ty: ProtocolObject, inner: &ProtocolObject) -> ProtocolObject {
        let mut any = ProtocolObject::new();
        any.insert(1, ProtocolValue::Object(ty));
        let mut proto = ProtocolObject::new();
        proto.insert(1, ProtocolValue::I32(2)); // Compact
        any.insert(2, ProtocolValue::Object(proto));
        any.insert(
            3,
            ProtocolValue::Binary(encode_object(Protocol::Compact, inner)),
        );
        any
    }

    #[test]
    fn any_patch_apply_assign_then_patch_merge_and_roundtrip() {
        let ty = make_type_struct("facebook.com/test/Item");
        let mut inner = ProtocolObject::new();
        inner.insert(1, ProtocolValue::I32(10));
        let any_val = make_any_struct(ty.clone(), &inner);

        let mut sp = StructPatch::new();
        let mut add = I32Patch::new();
        add.add(5);
        sp.patch_if_set(1, &DynamicPatch::I32(add)).expect("add 5");

        let mut ap = AnyPatch::new();
        ap.assign(any_val.clone());
        ap.patch_if_type_is(ty.clone(), DynamicPatch::Struct(Box::new(sp.clone())))
            .expect("patch after assign");

        let mut target = ProtocolObject::new();
        ap.apply(&mut target).expect("apply");
        let Some(ProtocolValue::Binary(bytes)) = target.get(3) else {
            panic!("expected AnyStruct data");
        };
        let decoded = decode_object(Protocol::Compact, bytes).expect("decode");
        assert_eq!(decoded.get(1), Some(&ProtocolValue::I32(15)));

        let rt = AnyPatch::from_object(&ap.to_object()).expect("roundtrip");
        assert_eq!(rt, ap);

        // Atomic merge rollback on incompatible type patch.
        let mut base = AnyPatch::new();
        base.patch_if_type_is(ty.clone(), DynamicPatch::Struct(Box::new(sp)))
            .expect("base patch");
        let snap = base.clone();
        let mut bad_i32 = I32Patch::new();
        bad_i32.add(1);
        let mut conflicting = AnyPatch::new();
        conflicting
            .patch_if_type_is(ty, DynamicPatch::I32(bad_i32))
            .expect("conflicting");
        assert!(base.merge(&conflicting).is_err());
        assert_eq!(base, snap);
    }
}
