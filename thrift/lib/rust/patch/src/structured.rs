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

//! Structured Thrift patches: [`StructPatch`] and [`UnionPatch`], plus direct
//! serialized Compact and Binary application preserving unknown fields.

use std::collections::BTreeMap;

use crate::PatchError;
use crate::PatchOp;
use crate::SafePatchEnvelope;
use crate::SmallFieldMap;
use crate::SmallFieldSet;
use crate::dynamic::DynamicPatch;
use crate::protocol::CompactReader;
use crate::protocol::CompactWriter;
use crate::protocol::Protocol;
use crate::protocol::decode_binary_object;
use crate::protocol::encode_binary_object;
use crate::value::ProtocolList;
use crate::value::ProtocolObject;
use crate::value::ProtocolValue;
use crate::value::TType;

/// Shared core for [`StructPatch`] (`IS_UNION = false`) and [`UnionPatch`] (`IS_UNION = true`),
/// mirroring `apache::thrift::protocol::DynamicStructurePatch<IsUnion>`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct StructurePatchCore<const IS_UNION: bool> {
    assign: Option<ProtocolObject>,
    clear: bool,
    remove: SmallFieldSet,
    ensure: SmallFieldMap<ProtocolValue>,
    patch_prior: SmallFieldMap<DynamicPatch>,
    patch_after: SmallFieldMap<DynamicPatch>,
}

impl<const IS_UNION: bool> StructurePatchCore<IS_UNION> {
    fn new() -> Self {
        Self::default()
    }

    fn is_empty(&self) -> bool {
        self.assign.is_none()
            && !self.clear
            && self.remove.is_empty()
            && self.ensure.is_empty()
            && self.patch_prior.iter().all(|(_, p)| p.is_empty())
            && self.patch_after.iter().all(|(_, p)| p.is_empty())
    }

    fn assign(&mut self, obj: ProtocolObject) {
        *self = Self::new();
        self.assign = Some(obj);
    }

    fn clear(&mut self) {
        *self = Self::new();
        self.clear = true;
    }

    fn ensure_and_assign_fields_from_object(&mut self, obj: ProtocolObject) {
        for (id, field) in obj.fields {
            self.ensure.insert(id, field.empty_like());
            self.patch_after
                .insert(id, DynamicPatch::from_assign(field));
        }
    }

    fn ensure_patchable(&mut self) {
        if let Some(assigned) = self.assign.take() {
            self.clear = true;
            self.ensure_and_assign_fields_from_object(assigned);
        }
    }

    fn undo_changes(&mut self, id: i16) {
        self.ensure_patchable();
        self.patch_prior.remove(id);
        self.patch_after.remove(id);
        self.ensure.remove(id);
        self.remove.remove(id);
    }

    fn remove(&mut self, id: i16) {
        self.undo_changes(id);
        self.remove.insert(id);
    }

    fn ensure_field(&mut self, id: i16, value: ProtocolValue) -> Result<(), PatchError> {
        self.ensure_patchable();
        if IS_UNION {
            if self.ensure.contains_key(id) {
                return Ok(());
            }
            if self.clear || !self.ensure.is_empty() || self.remove.contains(id) {
                let mut obj = ProtocolObject::new();
                obj.insert(id, value);
                self.assign(obj);
                return Ok(());
            }
            let mut tmp = self.patch_prior.remove(id).unwrap_or_default();
            if let Some(after) = self.patch_after.remove(id) {
                tmp.merge(&after)?;
            }
            *self = Self::new();
            if !tmp.is_empty() {
                self.patch_prior.insert(id, tmp);
            }
            self.ensure.insert(id, value);
            Ok(())
        } else {
            if self.remove.contains(id) {
                self.undo_changes(id);
                self.ensure.insert(id, value.empty_like());
                self.patch_after
                    .insert(id, DynamicPatch::from_assign(value));
                return Ok(());
            }
            if self.ensure.contains_key(id) {
                return Ok(());
            }
            if let Some(after) = self.patch_after.remove(id) {
                let prior = self
                    .patch_prior
                    .get_or_insert_with(id, DynamicPatch::default);
                prior.merge(&after)?;
            }
            self.ensure.insert(id, value);
            Ok(())
        }
    }

    fn patch_if_set_mut(&mut self, id: i16) -> &mut DynamicPatch {
        self.ensure_patchable();
        let target = if self.ensure.contains_key(id) || self.remove.contains(id) {
            &mut self.patch_after
        } else {
            &mut self.patch_prior
        };
        target.get_or_insert_with(id, DynamicPatch::default)
    }

    fn patch_if_set(&mut self, id: i16, patch: &DynamicPatch) -> Result<(), PatchError> {
        self.ensure_patchable();
        let target = if self.ensure.contains_key(id) || self.remove.contains(id) {
            &mut self.patch_after
        } else {
            &mut self.patch_prior
        };
        match target.get_mut(id) {
            Some(existing) => existing.merge(patch),
            None => {
                if !patch.is_empty() {
                    target.insert(id, patch.clone());
                }
                Ok(())
            }
        }
    }

    fn min_safe_patch_version(&self) -> i32 {
        let mut ver = 1;
        for (_, p) in self.patch_prior.iter().chain(self.patch_after.iter()) {
            ver = ver.max(p.min_safe_patch_version());
        }
        ver
    }

    fn apply(&self, obj: &mut ProtocolObject) -> Result<(), PatchError> {
        if let Some(ref assigned) = self.assign {
            *obj = assigned.clone();
            return Ok(());
        }
        if self.clear {
            obj.fields.clear();
        }
        for (id, sub) in self.patch_prior.iter() {
            if let Some(field) = obj.get_mut(id) {
                sub.apply(field)?;
            }
        }
        for &id in self.remove.as_slice() {
            obj.remove(id);
        }
        for (id, default_val) in self.ensure.iter() {
            if IS_UNION {
                if !obj.contains(id) {
                    obj.fields.clear();
                    obj.insert(id, default_val.clone());
                }
            } else {
                obj.fields.entry(id).or_insert_with(|| default_val.clone());
            }
        }
        for (id, sub) in self.patch_after.iter() {
            if let Some(field) = obj.get_mut(id) {
                sub.apply(field)?;
            }
        }
        Ok(())
    }

    fn apply_to_serialized(&self, protocol: Protocol, bytes: &[u8]) -> Result<Vec<u8>, PatchError> {
        match protocol {
            Protocol::Compact => crate::protocol::apply_compact_struct_streaming(
                bytes,
                IS_UNION,
                self.assign.as_ref(),
                self.clear,
                &self.remove,
                &self.ensure,
                &self.patch_prior,
                &self.patch_after,
            ),
            Protocol::Binary => {
                let mut obj = decode_binary_object(bytes)?;
                self.apply(&mut obj)?;
                Ok(encode_binary_object(&obj))
            }
        }
    }

    fn merge(&mut self, other: &Self) -> Result<(), PatchError> {
        if let Some(ref assigned) = other.assign {
            self.assign(assigned.clone());
            return Ok(());
        }
        let mut next = self.clone();
        if other.clear {
            next.clear();
        }
        for (id, sub) in other.patch_prior.iter() {
            next.patch_if_set(id, sub)?;
        }
        for &id in other.remove.as_slice() {
            next.remove(id);
        }
        for (id, val) in other.ensure.iter() {
            next.ensure_field(id, val.clone())?;
        }
        for (id, sub) in other.patch_after.iter() {
            next.patch_if_set(id, sub)?;
        }
        *self = next;
        Ok(())
    }

    fn encode_compact(&self, w: &mut CompactWriter) {
        let saved = w.begin_struct();
        if let Some(ref assigned) = self.assign {
            w.write_field_header(PatchOp::Assign as i16, TType::Struct);
            w.write_protocol_object(assigned);
            w.end_struct(saved);
            return;
        }
        if self.clear {
            w.write_bool_field(PatchOp::Clear as i16, true);
        }
        if !self.patch_prior.is_empty() && self.patch_prior.iter().any(|(_, p)| !p.is_empty()) {
            w.write_field_header(PatchOp::PatchPrior as i16, TType::Struct);
            let inner = w.begin_struct();
            for (id, p) in self.patch_prior.iter() {
                if !p.is_empty() {
                    w.write_field_header(id, TType::Struct);
                    p.encode_compact(w);
                }
            }
            w.end_struct(inner);
        }
        if !self.ensure.is_empty() {
            let ensure_op = if IS_UNION {
                PatchOp::EnsureUnion as i16
            } else {
                PatchOp::EnsureStruct as i16
            };
            w.write_field_header(ensure_op, TType::Struct);
            let inner = w.begin_struct();
            for (id, val) in self.ensure.iter() {
                match val {
                    ProtocolValue::Bool(b) => w.write_bool_field(id, *b),
                    other => {
                        w.write_field_header(id, other.ttype());
                        w.write_protocol_value(other);
                    }
                }
            }
            w.end_struct(inner);
        }
        if !self.patch_after.is_empty() && self.patch_after.iter().any(|(_, p)| !p.is_empty()) {
            w.write_field_header(PatchOp::PatchAfter as i16, TType::Struct);
            let inner = w.begin_struct();
            for (id, p) in self.patch_after.iter() {
                if !p.is_empty() {
                    w.write_field_header(id, TType::Struct);
                    p.encode_compact(w);
                }
            }
            w.end_struct(inner);
        }
        if !self.remove.is_empty() {
            w.write_field_header(PatchOp::Remove as i16, TType::List);
            let slice = self.remove.as_slice();
            w.write_sequence_header(TType::I16, slice.len());
            for &id in slice {
                w.write_i16(id);
            }
        }
        w.end_struct(saved);
    }

    fn decode_compact(r: &mut CompactReader<'_>) -> Result<Self, PatchError> {
        let ensure_op = if IS_UNION {
            PatchOp::EnsureUnion as i16
        } else {
            PatchOp::EnsureStruct as i16
        };
        let patch_kind = if IS_UNION {
            "UnionPatch"
        } else {
            "StructPatch"
        };
        let saved = r.begin_struct()?;
        let mut patch = Self::new();
        while let Some((fid, ttype, bool_val)) = r.read_field_begin()? {
            match fid {
                f if f == PatchOp::Assign as i16 => {
                    if ttype != TType::Struct {
                        return Err(PatchError::FieldTypeMismatch {
                            op: fid,
                            expected: TType::Struct,
                            actual: ttype,
                        });
                    }
                    patch.assign = Some(r.read_protocol_object()?);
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
                f if f == PatchOp::Remove as i16 => {
                    if ttype != TType::List {
                        return Err(PatchError::FieldTypeMismatch {
                            op: fid,
                            expected: TType::List,
                            actual: ttype,
                        });
                    }
                    let (elem_ty, len) = r.read_sequence_header()?;
                    if elem_ty != TType::I16 {
                        return Err(PatchError::FieldTypeMismatch {
                            op: fid,
                            expected: TType::I16,
                            actual: elem_ty,
                        });
                    }
                    for _ in 0..len {
                        patch.remove.insert(r.read_i16()?);
                    }
                }
                f if f == ensure_op => {
                    if ttype != TType::Struct {
                        return Err(PatchError::FieldTypeMismatch {
                            op: fid,
                            expected: TType::Struct,
                            actual: ttype,
                        });
                    }
                    let ens_obj = r.read_protocol_object()?;
                    if IS_UNION && ens_obj.len() > 1 {
                        return Err(PatchError::MalformedWireData {
                            detail: format!(
                                "EnsureUnion must contain at most 1 field, got {}",
                                ens_obj.len()
                            ),
                        });
                    }
                    for (id, v) in ens_obj.fields {
                        patch.ensure.insert(id, v);
                    }
                }
                f if f == PatchOp::PatchPrior as i16 => {
                    if ttype != TType::Struct {
                        return Err(PatchError::FieldTypeMismatch {
                            op: fid,
                            expected: TType::Struct,
                            actual: ttype,
                        });
                    }
                    let inner = r.begin_struct()?;
                    while let Some((sub_id, sub_ty, _)) = r.read_field_begin()? {
                        if sub_ty != TType::Struct {
                            return Err(PatchError::FieldTypeMismatch {
                                op: fid,
                                expected: TType::Struct,
                                actual: sub_ty,
                            });
                        }
                        let sub_obj = r.read_protocol_object()?;
                        let sub_patch = DynamicPatch::from_object(&sub_obj)?;
                        if !sub_patch.is_empty() {
                            patch.patch_prior.insert(sub_id, sub_patch);
                        }
                    }
                    r.end_struct(inner);
                }
                f if f == PatchOp::PatchAfter as i16 => {
                    if ttype != TType::Struct {
                        return Err(PatchError::FieldTypeMismatch {
                            op: fid,
                            expected: TType::Struct,
                            actual: ttype,
                        });
                    }
                    let inner = r.begin_struct()?;
                    while let Some((sub_id, sub_ty, _)) = r.read_field_begin()? {
                        if sub_ty != TType::Struct {
                            return Err(PatchError::FieldTypeMismatch {
                                op: fid,
                                expected: TType::Struct,
                                actual: sub_ty,
                            });
                        }
                        let sub_obj = r.read_protocol_object()?;
                        let sub_patch = DynamicPatch::from_object(&sub_obj)?;
                        if !sub_patch.is_empty() {
                            patch.patch_after.insert(sub_id, sub_patch);
                        }
                    }
                    r.end_struct(inner);
                }
                unknown => {
                    return Err(PatchError::UnknownPatchOp {
                        patch_kind,
                        field_id: unknown,
                    });
                }
            }
        }
        r.end_struct(saved);
        if let Some(assigned) = patch.assign.take() {
            let mut clean = Self::new();
            clean.assign(assigned);
            return Ok(clean);
        }
        Ok(patch)
    }

    fn to_object(&self) -> ProtocolObject {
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
        if !self.remove.is_empty() {
            let elements = self
                .remove
                .as_slice()
                .iter()
                .map(|&id| ProtocolValue::I16(id))
                .collect();
            obj.insert(
                PatchOp::Remove as i16,
                ProtocolValue::List(ProtocolList {
                    elem_type: TType::I16,
                    elements,
                }),
            );
        }
        if !self.ensure.is_empty() {
            let ensure_op = if IS_UNION {
                PatchOp::EnsureUnion as i16
            } else {
                PatchOp::EnsureStruct as i16
            };
            let fields = self.ensure.iter().map(|(id, v)| (id, v.clone())).collect();
            obj.insert(ensure_op, ProtocolValue::Object(ProtocolObject { fields }));
        }
        if !self.patch_prior.is_empty() {
            let mut fields = BTreeMap::new();
            for (id, p) in self.patch_prior.iter() {
                if !p.is_empty() {
                    fields.insert(id, ProtocolValue::Object(p.to_object()));
                }
            }
            if !fields.is_empty() {
                obj.insert(
                    PatchOp::PatchPrior as i16,
                    ProtocolValue::Object(ProtocolObject { fields }),
                );
            }
        }
        if !self.patch_after.is_empty() {
            let mut fields = BTreeMap::new();
            for (id, p) in self.patch_after.iter() {
                if !p.is_empty() {
                    fields.insert(id, ProtocolValue::Object(p.to_object()));
                }
            }
            if !fields.is_empty() {
                obj.insert(
                    PatchOp::PatchAfter as i16,
                    ProtocolValue::Object(ProtocolObject { fields }),
                );
            }
        }
        obj
    }

    fn from_object(obj: &ProtocolObject) -> Result<Self, PatchError> {
        let ensure_op = if IS_UNION {
            PatchOp::EnsureUnion as i16
        } else {
            PatchOp::EnsureStruct as i16
        };
        let patch_kind = if IS_UNION {
            "UnionPatch"
        } else {
            "StructPatch"
        };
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
                f if f == PatchOp::Remove as i16 => match val {
                    ProtocolValue::List(l) => {
                        for elem in &l.elements {
                            match elem {
                                ProtocolValue::I16(id) => {
                                    patch.remove.insert(*id);
                                }
                                other => {
                                    return Err(PatchError::FieldTypeMismatch {
                                        op: fid,
                                        expected: TType::I16,
                                        actual: other.ttype(),
                                    });
                                }
                            }
                        }
                    }
                    other => {
                        return Err(PatchError::FieldTypeMismatch {
                            op: fid,
                            expected: TType::List,
                            actual: other.ttype(),
                        });
                    }
                },
                f if f == ensure_op => match val {
                    ProtocolValue::Object(o) => {
                        if IS_UNION && o.len() > 1 {
                            return Err(PatchError::MalformedWireData {
                                detail: format!(
                                    "EnsureUnion must contain at most 1 field, got {}",
                                    o.len()
                                ),
                            });
                        }
                        for (&id, v) in &o.fields {
                            patch.ensure.insert(id, v.clone());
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
                f if f == PatchOp::PatchPrior as i16 => match val {
                    ProtocolValue::Object(o) => {
                        for (&id, v) in &o.fields {
                            let ProtocolValue::Object(sub_obj) = v else {
                                return Err(PatchError::FieldTypeMismatch {
                                    op: fid,
                                    expected: TType::Struct,
                                    actual: v.ttype(),
                                });
                            };
                            let sub_patch = DynamicPatch::from_object(sub_obj)?;
                            if !sub_patch.is_empty() {
                                patch.patch_prior.insert(id, sub_patch);
                            }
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
                f if f == PatchOp::PatchAfter as i16 => match val {
                    ProtocolValue::Object(o) => {
                        for (&id, v) in &o.fields {
                            let ProtocolValue::Object(sub_obj) = v else {
                                return Err(PatchError::FieldTypeMismatch {
                                    op: fid,
                                    expected: TType::Struct,
                                    actual: v.ttype(),
                                });
                            };
                            let sub_patch = DynamicPatch::from_object(sub_obj)?;
                            if !sub_patch.is_empty() {
                                patch.patch_after.insert(id, sub_patch);
                            }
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
                        patch_kind,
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

    fn identical_content(&self, other: &Self) -> bool {
        self.to_object() == other.to_object()
    }
}

/// Patch for a Thrift `struct` value (`DynamicStructPatch`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StructPatch {
    core: StructurePatchCore<false>,
}

impl StructPatch {
    /// Creates an empty no-op `StructPatch`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns `true` if this patch performs no operations.
    pub fn is_empty(&self) -> bool {
        self.core.is_empty()
    }

    /// Replaces the entire struct with `obj`, superseding all prior operations.
    pub fn assign(&mut self, obj: ProtocolObject) {
        self.core.assign(obj);
    }

    /// Clears all fields of the struct, superseding all prior operations.
    pub fn clear(&mut self) {
        self.core.clear();
    }

    /// Ensures field `id` is present (setting `default_value` if absent).
    pub fn ensure(&mut self, id: i16, default_value: ProtocolValue) -> Result<(), PatchError> {
        self.core.ensure_field(id, default_value)
    }

    /// Removes field `id` if present.
    pub fn remove(&mut self, id: i16) {
        self.core.remove(id);
    }

    /// Returns a mutable reference to the field sub-patch for `id` (patching only if set).
    pub fn patch_if_set_mut(&mut self, id: i16) -> &mut DynamicPatch {
        self.core.patch_if_set_mut(id)
    }

    /// Ensures field `id` with `default_value`, then returns a mutable reference to its sub-patch.
    pub fn ensure_and_patch_mut(
        &mut self,
        id: i16,
        default_value: ProtocolValue,
    ) -> Result<&mut DynamicPatch, PatchError> {
        self.core.ensure_field(id, default_value)?;
        Ok(self.core.patch_if_set_mut(id))
    }

    /// Merges `patch` into the sub-patch for field `id`.
    pub fn patch_if_set(&mut self, id: i16, patch: &DynamicPatch) -> Result<(), PatchError> {
        self.core.patch_if_set(id, patch)
    }

    /// Returns the minimum SafePatch wire version required (`1` or `2`).
    pub fn min_safe_patch_version(&self) -> i32 {
        self.core.min_safe_patch_version()
    }

    /// Applies this patch in place to `obj`.
    pub fn apply(&self, obj: &mut ProtocolObject) -> Result<(), PatchError> {
        self.core.apply(obj)
    }

    /// Applies this patch directly to Compact-encoded struct bytes, preserving all unknown fields.
    pub fn apply_to_compact(&self, compact_bytes: &[u8]) -> Result<Vec<u8>, PatchError> {
        self.core
            .apply_to_serialized(Protocol::Compact, compact_bytes)
    }

    /// Applies this patch directly to Binary-encoded struct bytes, preserving all unknown fields.
    pub fn apply_to_binary(&self, binary_bytes: &[u8]) -> Result<Vec<u8>, PatchError> {
        self.core
            .apply_to_serialized(Protocol::Binary, binary_bytes)
    }

    /// Composes `other` after `self`.
    pub fn merge(&mut self, other: &Self) -> Result<(), PatchError> {
        self.core.merge(&other.core)
    }

    /// Encodes this patch into a canonical [`ProtocolObject`].
    pub fn to_object(&self) -> ProtocolObject {
        self.core.to_object()
    }

    /// Decodes a `StructPatch` from a wire [`ProtocolObject`].
    pub fn from_object(obj: &ProtocolObject) -> Result<Self, PatchError> {
        Ok(Self {
            core: StructurePatchCore::from_object(obj)?,
        })
    }

    /// Encodes this patch directly to a [`CompactWriter`].
    pub fn encode_compact_to(&self, w: &mut CompactWriter) {
        self.core.encode_compact(w);
    }

    /// Encodes this patch into a canonical [`SafePatchEnvelope`] (`{ version, data }`).
    pub fn to_safe_patch_envelope(&self) -> SafePatchEnvelope {
        let mut w = CompactWriter::new();
        self.core.encode_compact(&mut w);
        SafePatchEnvelope {
            version: self.min_safe_patch_version(),
            data: w.into_bytes(),
        }
    }

    /// Decodes and validates a `StructPatch` from a [`SafePatchEnvelope`].
    pub fn from_safe_patch_envelope(envelope: &SafePatchEnvelope) -> Result<Self, PatchError> {
        envelope.validate_header()?;
        let mut r = CompactReader::new(&envelope.data);
        let core = StructurePatchCore::decode_compact(&mut r)?;
        r.ensure_eof()?;
        Ok(Self { core })
    }

    /// Returns `true` if `self` and `other` encode to identical canonical wire objects.
    pub fn identical_content(&self, other: &Self) -> bool {
        self.core.identical_content(&other.core)
    }
}

/// Patch for a Thrift `union` value (`DynamicUnionPatch`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UnionPatch {
    core: StructurePatchCore<true>,
}

impl UnionPatch {
    /// Creates an empty no-op `UnionPatch`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns `true` if this patch performs no operations.
    pub fn is_empty(&self) -> bool {
        self.core.is_empty()
    }

    /// Replaces the union with `obj`, superseding all prior operations.
    pub fn assign(&mut self, obj: ProtocolObject) {
        self.core.assign(obj);
    }

    /// Clears the active union arm, superseding all prior operations.
    pub fn clear(&mut self) {
        self.core.clear();
    }

    /// Ensures union arm `id` is active (switching to `default_value` if another arm is set).
    pub fn ensure(&mut self, id: i16, default_value: ProtocolValue) -> Result<(), PatchError> {
        self.core.ensure_field(id, default_value)
    }

    /// Returns a mutable reference to the arm sub-patch for `id` (patching only if active).
    pub fn patch_if_set_mut(&mut self, id: i16) -> &mut DynamicPatch {
        self.core.patch_if_set_mut(id)
    }

    /// Ensures union arm `id` with `default_value`, then returns a mutable reference to its sub-patch.
    pub fn ensure_and_patch_mut(
        &mut self,
        id: i16,
        default_value: ProtocolValue,
    ) -> Result<&mut DynamicPatch, PatchError> {
        self.core.ensure_field(id, default_value)?;
        Ok(self.core.patch_if_set_mut(id))
    }

    /// Merges `patch` into the arm sub-patch for `id`.
    pub fn patch_if_set(&mut self, id: i16, patch: &DynamicPatch) -> Result<(), PatchError> {
        self.core.patch_if_set(id, patch)
    }

    /// Returns the minimum SafePatch wire version required (`1` or `2`).
    pub fn min_safe_patch_version(&self) -> i32 {
        self.core.min_safe_patch_version()
    }

    /// Applies this patch in place to `obj`.
    pub fn apply(&self, obj: &mut ProtocolObject) -> Result<(), PatchError> {
        self.core.apply(obj)
    }

    /// Applies this patch directly to Compact-encoded union bytes.
    pub fn apply_to_compact(&self, compact_bytes: &[u8]) -> Result<Vec<u8>, PatchError> {
        self.core
            .apply_to_serialized(Protocol::Compact, compact_bytes)
    }

    /// Applies this patch directly to Binary-encoded union bytes.
    pub fn apply_to_binary(&self, binary_bytes: &[u8]) -> Result<Vec<u8>, PatchError> {
        self.core
            .apply_to_serialized(Protocol::Binary, binary_bytes)
    }

    /// Composes `other` after `self`.
    pub fn merge(&mut self, other: &Self) -> Result<(), PatchError> {
        self.core.merge(&other.core)
    }

    /// Encodes this patch into a canonical [`ProtocolObject`].
    pub fn to_object(&self) -> ProtocolObject {
        self.core.to_object()
    }

    /// Decodes a `UnionPatch` from a wire [`ProtocolObject`].
    pub fn from_object(obj: &ProtocolObject) -> Result<Self, PatchError> {
        Ok(Self {
            core: StructurePatchCore::from_object(obj)?,
        })
    }

    /// Encodes this patch directly to a [`CompactWriter`].
    pub fn encode_compact_to(&self, w: &mut CompactWriter) {
        self.core.encode_compact(w);
    }

    /// Encodes this patch into a canonical [`SafePatchEnvelope`] (`{ version, data }`).
    pub fn to_safe_patch_envelope(&self) -> SafePatchEnvelope {
        let mut w = CompactWriter::new();
        self.core.encode_compact(&mut w);
        SafePatchEnvelope {
            version: self.min_safe_patch_version(),
            data: w.into_bytes(),
        }
    }

    /// Decodes and validates a `UnionPatch` from a [`SafePatchEnvelope`].
    pub fn from_safe_patch_envelope(envelope: &SafePatchEnvelope) -> Result<Self, PatchError> {
        envelope.validate_header()?;
        let mut r = CompactReader::new(&envelope.data);
        let core = StructurePatchCore::decode_compact(&mut r)?;
        r.ensure_eof()?;
        Ok(Self { core })
    }

    /// Returns `true` if `self` and `other` encode to identical canonical wire objects.
    pub fn identical_content(&self, other: &Self) -> bool {
        self.core.identical_content(&other.core)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::primitive::I32Patch;
    use crate::protocol::decode_compact_object;
    use crate::protocol::encode_compact_object;

    #[test]
    fn struct_patch_apply_merge_and_streaming_preserves_unknown_fields() {
        let mut p1 = StructPatch::new();
        let mut inc = I32Patch::new();
        inc.add(5);
        p1.patch_if_set(1, &DynamicPatch::I32(inc))
            .expect("patch f1");
        p1.ensure(2, ProtocolValue::Binary(b"hi".to_vec()))
            .expect("ensure f2");
        p1.remove(3);

        let mut p2 = StructPatch::new();
        p2.ensure(3, ProtocolValue::I32(77))
            .expect("ensure after remove");
        let mut merged = p1.clone();
        merged.merge(&p2).expect("merge");

        let mut obj = ProtocolObject::new();
        obj.insert(1, ProtocolValue::I32(10));
        obj.insert(3, ProtocolValue::I32(99));
        obj.insert(999, ProtocolValue::Binary(b"unknown_blob".to_vec()));

        let compact_in = encode_compact_object(&obj);
        let compact_out = merged
            .apply_to_compact(&compact_in)
            .expect("streaming apply");
        let streamed = decode_compact_object(&compact_out).expect("decode streamed");

        let mut seq_obj = obj;
        p1.apply(&mut seq_obj).expect("p1");
        p2.apply(&mut seq_obj).expect("p2");

        assert_eq!(streamed, seq_obj);
        assert_eq!(
            streamed.get(999),
            Some(&ProtocolValue::Binary(b"unknown_blob".to_vec()))
        );
        assert_eq!(streamed.get(3), Some(&ProtocolValue::I32(77)));

        let env = merged.to_safe_patch_envelope();
        let rt = StructPatch::from_safe_patch_envelope(&env).expect("envelope rt");
        assert!(rt.identical_content(&merged));

        // Empty sub-patches created via `patch_if_set_mut` or decoded `{}` must keep `is_empty()`.
        let mut noop = StructPatch::new();
        let _ = noop.patch_if_set_mut(1);
        assert!(noop.is_empty());
        let mut wire_noop = ProtocolObject::new();
        let mut prior_map = ProtocolObject::new();
        prior_map.insert(1, ProtocolValue::Object(ProtocolObject::new()));
        wire_noop.insert(PatchOp::PatchPrior as i16, ProtocolValue::Object(prior_map));
        let decoded_noop = StructPatch::from_object(&wire_noop).expect("decode noop");
        assert!(decoded_noop.is_empty());
    }

    #[test]
    fn union_patch_apply_merge_and_envelope_roundtrip() {
        let mut rm = ProtocolObject::new();
        rm.insert(
            PatchOp::Remove as i16,
            ProtocolValue::List(ProtocolList {
                elem_type: TType::I16,
                elements: vec![ProtocolValue::I16(1)],
            }),
        );
        let u1 = UnionPatch::from_object(&rm).expect("from_object");
        let mut u2 = UnionPatch::new();
        u2.ensure(1, ProtocolValue::I32(0)).expect("ensure arm 1");
        let mut merged = u1.clone();
        merged.merge(&u2).expect("merge");

        let mut target = ProtocolObject::new();
        target.insert(1, ProtocolValue::I32(42));
        let mut seq = target.clone();
        u1.apply(&mut seq).expect("u1");
        u2.apply(&mut seq).expect("u2");
        merged.apply(&mut target).expect("merged");
        assert_eq!(target, seq);
        assert_eq!(target.get(1), Some(&ProtocolValue::I32(0)));

        let env = merged.to_safe_patch_envelope();
        let rt = UnionPatch::from_safe_patch_envelope(&env).expect("envelope rt");
        assert!(rt.identical_content(&merged));
    }
}
