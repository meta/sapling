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

//! Container Thrift patches: `ListPatch`, `SetPatch`, and `MapPatch`.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use crate::PatchError;
use crate::PatchOp;
use crate::dynamic::DynamicPatch;
use crate::value::ProtocolList;
use crate::value::ProtocolMap;
use crate::value::ProtocolObject;
use crate::value::ProtocolSet;
use crate::value::ProtocolValue;
use crate::value::TType;

/// Patch for a Thrift `list<T>` value (`DynamicListPatch`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ListPatch {
    assign: Option<ProtocolList>,
    clear: bool,
    prepend: Option<ProtocolList>,
    append: Option<ProtocolList>,
}

impl ListPatch {
    /// Creates an empty no-op `ListPatch`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns `true` if this patch performs no operations.
    pub fn is_empty(&self) -> bool {
        self.assign.is_none()
            && !self.clear
            && self.prepend.as_ref().is_none_or(|l| l.elements.is_empty())
            && self.append.as_ref().is_none_or(|l| l.elements.is_empty())
    }

    /// Assigns `list`, superseding all prior operations.
    pub fn assign(&mut self, list: ProtocolList) -> Result<(), PatchError> {
        let validated = ProtocolList::try_new(list.elem_type, list.elements)?;
        self.assign = Some(validated);
        self.clear = false;
        self.prepend = None;
        self.append = None;
        Ok(())
    }

    /// Clears the target list, superseding all prior operations.
    pub fn clear(&mut self) {
        self.assign = None;
        self.clear = true;
        self.prepend = None;
        self.append = None;
    }

    /// Appends a single element to the end of the list.
    pub fn append(&mut self, value: ProtocolValue) -> Result<(), PatchError> {
        if let Some(ref mut list) = self.assign {
            if !list.elements.is_empty() && list.elem_type != value.ttype() {
                return Err(PatchError::HeterogeneousContainer {
                    expected: list.elem_type,
                    actual: value.ttype(),
                });
            }
            if list.elements.is_empty() {
                list.elem_type = value.ttype();
            }
            list.elements.push(value);
            return Ok(());
        }
        let target = self
            .append
            .get_or_insert_with(|| ProtocolList::new(value.ttype()));
        if !target.elements.is_empty() && target.elem_type != value.ttype() {
            return Err(PatchError::HeterogeneousContainer {
                expected: target.elem_type,
                actual: value.ttype(),
            });
        }
        if target.elements.is_empty() {
            target.elem_type = value.ttype();
        }
        target.elements.push(value);
        Ok(())
    }

    /// Appends all elements from `values`.
    pub fn append_multi(&mut self, values: Vec<ProtocolValue>) -> Result<(), PatchError> {
        for v in values {
            self.append(v)?;
        }
        Ok(())
    }

    /// Prepends elements to the front of the list.
    pub fn prepend_multi(&mut self, values: Vec<ProtocolValue>) -> Result<(), PatchError> {
        if values.is_empty() {
            return Ok(());
        }
        let validated = ProtocolList::try_from_vec(values)?;
        if let Some(ref mut list) = self.assign {
            if !list.elements.is_empty() && list.elem_type != validated.elem_type {
                return Err(PatchError::HeterogeneousContainer {
                    expected: list.elem_type,
                    actual: validated.elem_type,
                });
            }
            list.elem_type = validated.elem_type;
            let mut next = validated.elements;
            next.append(&mut list.elements);
            list.elements = next;
            return Ok(());
        }
        if let Some(ref mut prep) = self.prepend {
            if !prep.elements.is_empty() && prep.elem_type != validated.elem_type {
                return Err(PatchError::HeterogeneousContainer {
                    expected: prep.elem_type,
                    actual: validated.elem_type,
                });
            }
            prep.elem_type = validated.elem_type;
            let mut next = validated.elements;
            next.append(&mut prep.elements);
            prep.elements = next;
        } else {
            self.prepend = Some(validated);
        }
        Ok(())
    }

    /// Applies this patch in place to `list`.
    pub fn apply(&self, list: &mut ProtocolList) -> Result<(), PatchError> {
        if let Some(ref assigned) = self.assign {
            *list = assigned.clone();
            return Ok(());
        }
        if self.clear {
            list.elements.clear();
        }
        if let Some(ref prep) = self.prepend
            && !prep.elements.is_empty()
        {
            if !list.elements.is_empty() && list.elem_type != prep.elem_type {
                return Err(PatchError::HeterogeneousContainer {
                    expected: list.elem_type,
                    actual: prep.elem_type,
                });
            }
            list.elem_type = prep.elem_type;
            let mut next = prep.elements.clone();
            next.append(&mut list.elements);
            list.elements = next;
        }
        if let Some(ref app) = self.append
            && !app.elements.is_empty()
        {
            if !list.elements.is_empty() && list.elem_type != app.elem_type {
                return Err(PatchError::HeterogeneousContainer {
                    expected: list.elem_type,
                    actual: app.elem_type,
                });
            }
            list.elem_type = app.elem_type;
            list.elements.extend(app.elements.iter().cloned());
        }
        Ok(())
    }

    /// Composes `other` after `self` atomically (leaving `self` unchanged on error).
    pub fn merge(&mut self, other: &Self) -> Result<(), PatchError> {
        if let Some(ref assigned) = other.assign {
            return self.assign(assigned.clone());
        }
        let mut next = self.clone();
        if other.clear {
            next.clear();
        }
        if let Some(ref prep) = other.prepend
            && !prep.elements.is_empty()
        {
            next.prepend_multi(prep.elements.clone())?;
        }
        if let Some(ref app) = other.append
            && !app.elements.is_empty()
        {
            next.append_multi(app.elements.clone())?;
        }
        *self = next;
        Ok(())
    }

    /// Encodes this patch into canonical [`ProtocolObject`] wire form.
    pub fn to_object(&self) -> ProtocolObject {
        let mut obj = ProtocolObject::new();
        if let Some(ref assigned) = self.assign {
            obj.insert(
                PatchOp::Assign as i16,
                ProtocolValue::List(assigned.clone()),
            );
            return obj;
        }
        if self.clear {
            obj.insert(PatchOp::Clear as i16, ProtocolValue::Bool(true));
        }
        if let Some(ref prep) = self.prepend
            && !prep.elements.is_empty()
        {
            obj.insert(PatchOp::Add as i16, ProtocolValue::List(prep.clone()));
        }
        if let Some(ref app) = self.append
            && !app.elements.is_empty()
        {
            obj.insert(PatchOp::Put as i16, ProtocolValue::List(app.clone()));
        }
        obj
    }

    /// Decodes a `ListPatch` from a wire [`ProtocolObject`].
    pub fn from_object(obj: &ProtocolObject) -> Result<Self, PatchError> {
        let mut patch = Self::new();
        for (&fid, val) in &obj.fields {
            match fid {
                f if f == PatchOp::Assign as i16 => match val {
                    ProtocolValue::List(l) => {
                        patch.assign =
                            Some(ProtocolList::try_new(l.elem_type, l.elements.clone())?);
                    }
                    other => {
                        return Err(PatchError::FieldTypeMismatch {
                            op: fid,
                            expected: TType::List,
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
                    ProtocolValue::List(l) => {
                        let validated = ProtocolList::try_new(l.elem_type, l.elements.clone())?;
                        if !validated.elements.is_empty() {
                            patch.prepend = Some(validated);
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
                f if f == PatchOp::Put as i16 => match val {
                    ProtocolValue::List(l) => {
                        let validated = ProtocolList::try_new(l.elem_type, l.elements.clone())?;
                        if !validated.elements.is_empty() {
                            patch.append = Some(validated);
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
                unknown => {
                    return Err(PatchError::UnknownPatchOp {
                        patch_kind: "ListPatch",
                        field_id: unknown,
                    });
                }
            }
        }
        if patch.assign.is_some() {
            patch.clear = false;
            patch.prepend = None;
            patch.append = None;
        }
        Ok(patch)
    }
}

/// Patch for a Thrift `set<T>` value (`DynamicSetPatch`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SetPatch {
    assign: Option<ProtocolSet>,
    clear: bool,
    remove: Option<ProtocolSet>,
    add: Option<ProtocolSet>,
}

impl SetPatch {
    /// Creates an empty no-op `SetPatch`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns `true` if this patch performs no operations.
    pub fn is_empty(&self) -> bool {
        self.assign.is_none()
            && !self.clear
            && self.remove.as_ref().is_none_or(|s| s.elements.is_empty())
            && self.add.as_ref().is_none_or(|s| s.elements.is_empty())
    }

    /// Assigns `set`, superseding all prior operations.
    pub fn assign(&mut self, set: ProtocolSet) -> Result<(), PatchError> {
        let validated = ProtocolSet::try_new(set.elem_type, set.elements)?;
        self.assign = Some(validated);
        self.clear = false;
        self.remove = None;
        self.add = None;
        Ok(())
    }

    /// Clears the target set, superseding all prior operations.
    pub fn clear(&mut self) {
        self.assign = None;
        self.clear = true;
        self.remove = None;
        self.add = None;
    }

    /// Adds a single element to the set.
    pub fn add(&mut self, value: ProtocolValue) -> Result<(), PatchError> {
        if let Some(ref mut assigned) = self.assign {
            if !assigned.elements.is_empty() && assigned.elem_type != value.ttype() {
                return Err(PatchError::HeterogeneousContainer {
                    expected: assigned.elem_type,
                    actual: value.ttype(),
                });
            }
            if assigned.elements.is_empty() {
                assigned.elem_type = value.ttype();
            }
            assigned.elements.insert(value);
            return Ok(());
        }
        if let Some(ref target) = self.add
            && !target.elements.is_empty()
            && target.elem_type != value.ttype()
        {
            return Err(PatchError::HeterogeneousContainer {
                expected: target.elem_type,
                actual: value.ttype(),
            });
        }
        if let Some(ref mut rem) = self.remove {
            rem.elements.remove(&value);
        }
        let target = self
            .add
            .get_or_insert_with(|| ProtocolSet::new(value.ttype()));
        if target.elements.is_empty() {
            target.elem_type = value.ttype();
        }
        target.elements.insert(value);
        Ok(())
    }

    /// Adds all elements in `values`.
    pub fn add_multi(&mut self, values: BTreeSet<ProtocolValue>) -> Result<(), PatchError> {
        for v in values {
            self.add(v)?;
        }
        Ok(())
    }

    /// Removes a single element from the set.
    pub fn remove(&mut self, value: ProtocolValue) -> Result<(), PatchError> {
        if let Some(ref mut assigned) = self.assign {
            assigned.elements.remove(&value);
            return Ok(());
        }
        if let Some(ref target) = self.remove
            && !target.elements.is_empty()
            && target.elem_type != value.ttype()
        {
            return Err(PatchError::HeterogeneousContainer {
                expected: target.elem_type,
                actual: value.ttype(),
            });
        }
        if let Some(ref mut added) = self.add {
            added.elements.remove(&value);
        }
        let target = self
            .remove
            .get_or_insert_with(|| ProtocolSet::new(value.ttype()));
        if target.elements.is_empty() {
            target.elem_type = value.ttype();
        }
        target.elements.insert(value);
        Ok(())
    }

    /// Removes all elements in `values`.
    pub fn remove_multi(&mut self, values: BTreeSet<ProtocolValue>) -> Result<(), PatchError> {
        for v in values {
            self.remove(v)?;
        }
        Ok(())
    }

    /// Applies this patch in place to `set`.
    pub fn apply(&self, set: &mut ProtocolSet) -> Result<(), PatchError> {
        if let Some(ref assigned) = self.assign {
            *set = assigned.clone();
            return Ok(());
        }
        if self.clear {
            set.elements.clear();
        }
        if let Some(ref rem) = self.remove {
            for elem in &rem.elements {
                set.elements.remove(elem);
            }
        }
        if let Some(ref added) = self.add
            && !added.elements.is_empty()
        {
            if !set.elements.is_empty() && set.elem_type != added.elem_type {
                return Err(PatchError::HeterogeneousContainer {
                    expected: set.elem_type,
                    actual: added.elem_type,
                });
            }
            set.elem_type = added.elem_type;
            for elem in &added.elements {
                set.elements.insert(elem.clone());
            }
        }
        Ok(())
    }

    /// Composes `other` after `self` atomically (leaving `self` unchanged on error).
    pub fn merge(&mut self, other: &Self) -> Result<(), PatchError> {
        if let Some(ref assigned) = other.assign {
            return self.assign(assigned.clone());
        }
        let mut next = self.clone();
        if other.clear {
            next.clear();
        }
        if let Some(ref rem) = other.remove {
            next.remove_multi(rem.elements.clone())?;
        }
        if let Some(ref added) = other.add {
            next.add_multi(added.elements.clone())?;
        }
        *self = next;
        Ok(())
    }

    /// Encodes this patch into canonical [`ProtocolObject`] wire form.
    pub fn to_object(&self) -> ProtocolObject {
        let mut obj = ProtocolObject::new();
        if let Some(ref assigned) = self.assign {
            obj.insert(PatchOp::Assign as i16, ProtocolValue::Set(assigned.clone()));
            return obj;
        }
        if self.clear {
            obj.insert(PatchOp::Clear as i16, ProtocolValue::Bool(true));
        }
        if let Some(ref rem) = self.remove
            && !rem.elements.is_empty()
        {
            obj.insert(PatchOp::Remove as i16, ProtocolValue::Set(rem.clone()));
        }
        if let Some(ref added) = self.add
            && !added.elements.is_empty()
        {
            obj.insert(PatchOp::Add as i16, ProtocolValue::Set(added.clone()));
        }
        obj
    }

    /// Decodes a `SetPatch` from a wire [`ProtocolObject`].
    pub fn from_object(obj: &ProtocolObject) -> Result<Self, PatchError> {
        let mut patch = Self::new();
        for (&fid, val) in &obj.fields {
            match fid {
                f if f == PatchOp::Assign as i16 => match val {
                    ProtocolValue::Set(s) => {
                        patch.assign = Some(ProtocolSet::try_new(s.elem_type, s.elements.clone())?);
                    }
                    other => {
                        return Err(PatchError::FieldTypeMismatch {
                            op: fid,
                            expected: TType::Set,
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
                    ProtocolValue::Set(s) => {
                        let validated = ProtocolSet::try_new(s.elem_type, s.elements.clone())?;
                        if !validated.elements.is_empty() {
                            patch.remove = Some(validated);
                        }
                    }
                    other => {
                        return Err(PatchError::FieldTypeMismatch {
                            op: fid,
                            expected: TType::Set,
                            actual: other.ttype(),
                        });
                    }
                },
                f if f == PatchOp::Add as i16 => match val {
                    ProtocolValue::Set(s) => {
                        let validated = ProtocolSet::try_new(s.elem_type, s.elements.clone())?;
                        if !validated.elements.is_empty() {
                            patch.add = Some(validated);
                        }
                    }
                    other => {
                        return Err(PatchError::FieldTypeMismatch {
                            op: fid,
                            expected: TType::Set,
                            actual: other.ttype(),
                        });
                    }
                },
                unknown => {
                    return Err(PatchError::UnknownPatchOp {
                        patch_kind: "SetPatch",
                        field_id: unknown,
                    });
                }
            }
        }
        if patch.assign.is_some() {
            patch.clear = false;
            patch.remove = None;
            patch.add = None;
        }
        Ok(patch)
    }
}

/// Patch for a Thrift `map<K, V>` value (`DynamicMapPatch`).
///
/// Canonical operation order:
/// `assign` OR (`clear` → `patch_prior` → `remove` → `add` (`try_put`) → `put` → `patch_after`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MapPatch {
    assign: Option<ProtocolMap>,
    clear: bool,
    patch_prior: BTreeMap<ProtocolValue, DynamicPatch>,
    add: BTreeMap<ProtocolValue, ProtocolValue>,
    remove: BTreeSet<ProtocolValue>,
    put: BTreeMap<ProtocolValue, ProtocolValue>,
    patch_after: BTreeMap<ProtocolValue, DynamicPatch>,
    key_type: Option<TType>,
    value_type: Option<TType>,
}

impl MapPatch {
    /// Creates an empty no-op `MapPatch`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns `true` if this patch performs no operations.
    pub fn is_empty(&self) -> bool {
        self.assign.is_none()
            && !self.clear
            && self.patch_prior.is_empty()
            && self.add.is_empty()
            && self.remove.is_empty()
            && self.put.is_empty()
            && self.patch_after.is_empty()
    }

    fn check_key_type(&mut self, key: &ProtocolValue) -> Result<(), PatchError> {
        if let Some(expected) = self.key_type {
            if expected != key.ttype() {
                return Err(PatchError::HeterogeneousContainer {
                    expected,
                    actual: key.ttype(),
                });
            }
        } else {
            self.key_type = Some(key.ttype());
        }
        Ok(())
    }

    fn check_kv_types(
        &mut self,
        key: &ProtocolValue,
        val: &ProtocolValue,
    ) -> Result<(), PatchError> {
        self.check_key_type(key)?;
        if let Some(expected) = self.value_type {
            if expected != val.ttype() {
                return Err(PatchError::HeterogeneousContainer {
                    expected,
                    actual: val.ttype(),
                });
            }
        } else {
            self.value_type = Some(val.ttype());
        }
        Ok(())
    }

    fn ensure_patchable(&mut self) {
        if let Some(assigned) = self.assign.take() {
            self.clear = true;
            self.put = assigned.entries;
        }
    }

    fn undo_changes(&mut self, key: &ProtocolValue) {
        self.ensure_patchable();
        self.add.remove(key);
        self.patch_prior.remove(key);
        self.patch_after.remove(key);
        self.remove.remove(key);
        self.put.remove(key);
    }

    /// Assigns `map`, superseding all prior operations.
    pub fn assign(&mut self, map: ProtocolMap) -> Result<(), PatchError> {
        let validated = ProtocolMap::try_new(map.key_type, map.value_type, map.entries)?;
        *self = Self::new();
        if !validated.entries.is_empty() {
            self.key_type = Some(validated.key_type);
            self.value_type = Some(validated.value_type);
        }
        self.assign = Some(validated);
        Ok(())
    }

    /// Clears the target map, superseding all prior operations.
    pub fn clear(&mut self) {
        *self = Self::new();
        self.clear = true;
    }

    /// Inserts or replaces `key -> value`.
    pub fn put(&mut self, key: ProtocolValue, value: ProtocolValue) -> Result<(), PatchError> {
        self.check_kv_types(&key, &value)?;
        self.undo_changes(&key);
        self.put.insert(key, value);
        Ok(())
    }

    /// Inserts or replaces all entries in `entries`.
    pub fn put_multi(
        &mut self,
        entries: BTreeMap<ProtocolValue, ProtocolValue>,
    ) -> Result<(), PatchError> {
        for (k, v) in entries {
            self.put(k, v)?;
        }
        Ok(())
    }

    /// Inserts `key -> value` only if `key` is absent (`tryPutMulti` / `EnsureStruct` op).
    pub fn try_put(&mut self, key: ProtocolValue, value: ProtocolValue) -> Result<(), PatchError> {
        self.ensure_patchable();
        self.check_kv_types(&key, &value)?;
        if self.put.contains_key(&key) || self.add.contains_key(&key) {
            return Ok(());
        }
        if self.remove.remove(&key) {
            self.patch_after.remove(&key);
            self.put.insert(key, value);
        } else {
            if let Some(post) = self.patch_after.get(&key) {
                if !self.clear {
                    let mut merged_prior = self
                        .patch_prior
                        .get(&key)
                        .cloned()
                        .unwrap_or_else(DynamicPatch::new);
                    merged_prior.merge(post)?;
                    self.patch_prior.insert(key.clone(), merged_prior);
                }
                self.patch_after.remove(&key);
            }
            self.add.insert(key, value);
        }
        Ok(())
    }

    /// Inserts entries only for keys not already present.
    pub fn try_put_multi(
        &mut self,
        entries: BTreeMap<ProtocolValue, ProtocolValue>,
    ) -> Result<(), PatchError> {
        for (k, v) in entries {
            self.try_put(k, v)?;
        }
        Ok(())
    }

    /// Removes `key` from the map.
    pub fn remove(&mut self, key: ProtocolValue) -> Result<(), PatchError> {
        self.check_key_type(&key)?;
        self.undo_changes(&key);
        self.remove.insert(key);
        Ok(())
    }

    /// Removes all keys in `keys`.
    pub fn remove_multi(&mut self, keys: BTreeSet<ProtocolValue>) -> Result<(), PatchError> {
        for k in keys {
            self.remove(k)?;
        }
        Ok(())
    }

    /// Returns a mutable reference to the sub-patch for `key`, creating one if absent.
    pub fn patch_by_key_mut(
        &mut self,
        key: ProtocolValue,
    ) -> Result<&mut DynamicPatch, PatchError> {
        self.check_key_type(&key)?;
        self.ensure_patchable();
        let use_after = self.add.contains_key(&key)
            || self.put.contains_key(&key)
            || self.remove.contains(&key);
        let map = if use_after {
            &mut self.patch_after
        } else {
            &mut self.patch_prior
        };
        Ok(map.entry(key).or_default())
    }

    /// Merges `sub_patch` into the entry patch for `key`.
    pub fn patch_by_key(
        &mut self,
        key: ProtocolValue,
        sub_patch: DynamicPatch,
    ) -> Result<(), PatchError> {
        self.check_key_type(&key)?;
        self.ensure_patchable();
        let use_after = self.add.contains_key(&key)
            || self.put.contains_key(&key)
            || self.remove.contains(&key);
        let map = if use_after {
            &mut self.patch_after
        } else {
            &mut self.patch_prior
        };
        match map.get_mut(&key) {
            Some(existing) => existing.merge(&sub_patch)?,
            None => {
                map.insert(key, sub_patch);
            }
        }
        Ok(())
    }

    /// Returns the minimum SafePatch wire version required by this map patch.
    pub fn min_safe_patch_version(&self) -> i32 {
        let mut ver = 1;
        for p in self.patch_prior.values().chain(self.patch_after.values()) {
            ver = ver.max(p.min_safe_patch_version());
        }
        ver
    }

    /// Applies this patch in place to `map`.
    pub fn apply(&self, map: &mut ProtocolMap) -> Result<(), PatchError> {
        if let Some(ref assigned) = self.assign {
            *map = assigned.clone();
            return Ok(());
        }
        if self.clear {
            map.entries.clear();
        }
        for (k, sub) in &self.patch_prior {
            if let Some(val) = map.entries.get_mut(k) {
                sub.apply(val)?;
            }
        }
        for k in &self.remove {
            map.entries.remove(k);
        }
        for (k, v) in &self.add {
            if map.entries.is_empty() {
                map.key_type = k.ttype();
                map.value_type = v.ttype();
            }
            map.entries.entry(k.clone()).or_insert_with(|| v.clone());
        }
        for (k, v) in &self.put {
            if map.entries.is_empty() {
                map.key_type = k.ttype();
                map.value_type = v.ttype();
            }
            map.entries.insert(k.clone(), v.clone());
        }
        for (k, sub) in &self.patch_after {
            if let Some(val) = map.entries.get_mut(k) {
                sub.apply(val)?;
            }
        }
        Ok(())
    }

    /// Composes `other` after `self` atomically following canonical `DynamicMapPatch::customVisit` order.
    pub fn merge(&mut self, other: &Self) -> Result<(), PatchError> {
        if let Some(ref assigned) = other.assign {
            return self.assign(assigned.clone());
        }
        let mut next = self.clone();
        if other.clear {
            next.clear();
        }
        for (k, p) in &other.patch_prior {
            next.patch_by_key(k.clone(), p.clone())?;
        }
        if !other.remove.is_empty() {
            next.remove_multi(other.remove.clone())?;
        }
        if !other.add.is_empty() {
            next.try_put_multi(other.add.clone())?;
        }
        if !other.put.is_empty() {
            next.put_multi(other.put.clone())?;
        }
        for (k, p) in &other.patch_after {
            next.patch_by_key(k.clone(), p.clone())?;
        }
        *self = next;
        Ok(())
    }

    /// Encodes this patch into canonical [`ProtocolObject`] wire form.
    pub fn to_object(&self) -> ProtocolObject {
        let mut obj = ProtocolObject::new();
        if let Some(ref assigned) = self.assign {
            obj.insert(PatchOp::Assign as i16, ProtocolValue::Map(assigned.clone()));
            return obj;
        }
        if self.clear {
            obj.insert(PatchOp::Clear as i16, ProtocolValue::Bool(true));
        }
        if !self.patch_prior.is_empty() {
            let kt = self
                .patch_prior
                .keys()
                .next()
                .map(ProtocolValue::ttype)
                .unwrap_or(TType::Binary);
            let entries = self
                .patch_prior
                .iter()
                .map(|(k, p)| (k.clone(), ProtocolValue::Object(p.to_object())))
                .collect();
            obj.insert(
                PatchOp::PatchPrior as i16,
                ProtocolValue::Map(ProtocolMap {
                    key_type: kt,
                    value_type: TType::Struct,
                    entries,
                }),
            );
        }
        if !self.patch_after.is_empty() {
            let kt = self
                .patch_after
                .keys()
                .next()
                .map(ProtocolValue::ttype)
                .unwrap_or(TType::Binary);
            let entries = self
                .patch_after
                .iter()
                .map(|(k, p)| (k.clone(), ProtocolValue::Object(p.to_object())))
                .collect();
            obj.insert(
                PatchOp::PatchAfter as i16,
                ProtocolValue::Map(ProtocolMap {
                    key_type: kt,
                    value_type: TType::Struct,
                    entries,
                }),
            );
        }
        if !self.add.is_empty() {
            let (kt, vt) = self
                .add
                .first_key_value()
                .map(|(k, v)| (k.ttype(), v.ttype()))
                .unwrap_or((TType::Binary, TType::Binary));
            obj.insert(
                PatchOp::EnsureStruct as i16,
                ProtocolValue::Map(ProtocolMap {
                    key_type: kt,
                    value_type: vt,
                    entries: self.add.clone(),
                }),
            );
        }
        if !self.remove.is_empty() {
            let kt = self
                .remove
                .iter()
                .next()
                .map(ProtocolValue::ttype)
                .unwrap_or(TType::Binary);
            obj.insert(
                PatchOp::Remove as i16,
                ProtocolValue::Set(ProtocolSet {
                    elem_type: kt,
                    elements: self.remove.clone(),
                }),
            );
        }
        if !self.put.is_empty() {
            let (kt, vt) = self
                .put
                .first_key_value()
                .map(|(k, v)| (k.ttype(), v.ttype()))
                .unwrap_or((TType::Binary, TType::Binary));
            obj.insert(
                PatchOp::Put as i16,
                ProtocolValue::Map(ProtocolMap {
                    key_type: kt,
                    value_type: vt,
                    entries: self.put.clone(),
                }),
            );
        }
        obj
    }

    /// Decodes a `MapPatch` from a wire [`ProtocolObject`].
    pub fn from_object(obj: &ProtocolObject) -> Result<Self, PatchError> {
        let mut patch = Self::new();
        for (&fid, val) in &obj.fields {
            match fid {
                f if f == PatchOp::Assign as i16 => match val {
                    ProtocolValue::Map(m) => {
                        let validated =
                            ProtocolMap::try_new(m.key_type, m.value_type, m.entries.clone())?;
                        if !validated.entries.is_empty() {
                            patch.key_type = Some(validated.key_type);
                            patch.value_type = Some(validated.value_type);
                        }
                        patch.assign = Some(validated);
                    }
                    other => {
                        return Err(PatchError::FieldTypeMismatch {
                            op: fid,
                            expected: TType::Map,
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
                f if f == PatchOp::PatchPrior as i16 => match val {
                    ProtocolValue::Map(m) => {
                        for (k, v) in &m.entries {
                            let ProtocolValue::Object(sub_obj) = v else {
                                return Err(PatchError::FieldTypeMismatch {
                                    op: fid,
                                    expected: TType::Struct,
                                    actual: v.ttype(),
                                });
                            };
                            patch.check_key_type(k)?;
                            patch
                                .patch_prior
                                .insert(k.clone(), DynamicPatch::from_object(sub_obj)?);
                        }
                    }
                    other => {
                        return Err(PatchError::FieldTypeMismatch {
                            op: fid,
                            expected: TType::Map,
                            actual: other.ttype(),
                        });
                    }
                },
                f if f == PatchOp::PatchAfter as i16 => match val {
                    ProtocolValue::Map(m) => {
                        for (k, v) in &m.entries {
                            let ProtocolValue::Object(sub_obj) = v else {
                                return Err(PatchError::FieldTypeMismatch {
                                    op: fid,
                                    expected: TType::Struct,
                                    actual: v.ttype(),
                                });
                            };
                            patch.check_key_type(k)?;
                            patch
                                .patch_after
                                .insert(k.clone(), DynamicPatch::from_object(sub_obj)?);
                        }
                    }
                    other => {
                        return Err(PatchError::FieldTypeMismatch {
                            op: fid,
                            expected: TType::Map,
                            actual: other.ttype(),
                        });
                    }
                },
                f if f == PatchOp::EnsureStruct as i16 => match val {
                    ProtocolValue::Map(m) => {
                        for (k, v) in &m.entries {
                            patch.check_kv_types(k, v)?;
                            patch.add.insert(k.clone(), v.clone());
                        }
                    }
                    other => {
                        return Err(PatchError::FieldTypeMismatch {
                            op: fid,
                            expected: TType::Map,
                            actual: other.ttype(),
                        });
                    }
                },
                f if f == PatchOp::Remove as i16 => match val {
                    ProtocolValue::Set(s) => {
                        for k in &s.elements {
                            patch.check_key_type(k)?;
                            patch.remove.insert(k.clone());
                        }
                    }
                    other => {
                        return Err(PatchError::FieldTypeMismatch {
                            op: fid,
                            expected: TType::Set,
                            actual: other.ttype(),
                        });
                    }
                },
                f if f == PatchOp::Put as i16 => match val {
                    ProtocolValue::Map(m) => {
                        for (k, v) in &m.entries {
                            patch.check_kv_types(k, v)?;
                            patch.put.insert(k.clone(), v.clone());
                        }
                    }
                    other => {
                        return Err(PatchError::FieldTypeMismatch {
                            op: fid,
                            expected: TType::Map,
                            actual: other.ttype(),
                        });
                    }
                },
                unknown => {
                    return Err(PatchError::UnknownPatchOp {
                        patch_kind: "MapPatch",
                        field_id: unknown,
                    });
                }
            }
        }
        if let Some(assigned) = patch.assign.take() {
            let mut clean = Self::new();
            clean.assign(assigned)?;
            return Ok(clean);
        }
        Ok(patch)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::primitive::I32Patch;

    #[test]
    fn list_patch_apply_merge_atomic_and_roundtrip() {
        let mut p1 = ListPatch::new();
        p1.prepend_multi(vec![ProtocolValue::I32(0)]).expect("prep");
        p1.append(ProtocolValue::I32(3)).expect("app");

        let mut p2 = ListPatch::new();
        p2.append(ProtocolValue::I32(4)).expect("app2");
        let mut merged = p1.clone();
        merged.merge(&p2).expect("merge");

        let mut target = ProtocolList::try_new(
            TType::I32,
            vec![ProtocolValue::I32(1), ProtocolValue::I32(2)],
        )
        .expect("list");
        merged.apply(&mut target).expect("apply");
        assert_eq!(
            target.elements,
            vec![
                ProtocolValue::I32(0),
                ProtocolValue::I32(1),
                ProtocolValue::I32(2),
                ProtocolValue::I32(3),
                ProtocolValue::I32(4),
            ]
        );

        let rt = ListPatch::from_object(&merged.to_object()).expect("roundtrip");
        assert_eq!(rt, merged);

        // Failed merge leaves accumulator unchanged.
        let before = merged.clone();
        let mut bad = ListPatch::new();
        bad.prepend_multi(vec![ProtocolValue::Binary(b"a".to_vec())])
            .expect("bad prep");
        bad.append(ProtocolValue::Binary(b"b".to_vec()))
            .expect("bad app");
        assert!(merged.merge(&bad).is_err());
        assert_eq!(merged, before);
    }

    #[test]
    fn set_patch_apply_merge_atomic_and_roundtrip() {
        let mut p1 = SetPatch::new();
        p1.remove(ProtocolValue::I32(1)).expect("rm");
        p1.add(ProtocolValue::I32(3)).expect("add");
        let mut p2 = SetPatch::new();
        p2.add(ProtocolValue::I32(4)).expect("add2");
        let mut merged = p1.clone();
        merged.merge(&p2).expect("merge");

        let mut set = ProtocolSet::new(TType::I32);
        set.elements.insert(ProtocolValue::I32(1));
        set.elements.insert(ProtocolValue::I32(2));
        merged.apply(&mut set).expect("apply");
        assert_eq!(
            set.elements,
            BTreeSet::from([
                ProtocolValue::I32(2),
                ProtocolValue::I32(3),
                ProtocolValue::I32(4),
            ])
        );

        let rt = SetPatch::from_object(&merged.to_object()).expect("roundtrip");
        assert_eq!(rt, merged);

        // Type error during add must not mutate opposite remove set.
        let mut s = SetPatch::new();
        s.remove(ProtocolValue::I64(5)).expect("rm i64");
        s.add(ProtocolValue::I32(1)).expect("add i32");
        let snap = s.clone();
        assert!(s.add(ProtocolValue::I64(5)).is_err());
        assert_eq!(s, snap);
    }

    #[test]
    fn map_patch_apply_merge_subpatch_and_roundtrip() {
        let mut mp = MapPatch::new();
        let mut inc = I32Patch::new();
        inc.add(10);
        mp.patch_by_key(ProtocolValue::I32(1), DynamicPatch::I32(inc))
            .expect("patch k=1");
        mp.put(ProtocolValue::I32(2), ProtocolValue::I32(20))
            .expect("put k=2");
        mp.remove(ProtocolValue::I32(3)).expect("rm k=3");

        let mut map = ProtocolMap::new(TType::I32, TType::I32);
        map.entries
            .insert(ProtocolValue::I32(1), ProtocolValue::I32(5));
        map.entries
            .insert(ProtocolValue::I32(3), ProtocolValue::I32(30));
        mp.apply(&mut map).expect("apply");
        assert_eq!(
            map.entries.get(&ProtocolValue::I32(1)),
            Some(&ProtocolValue::I32(15))
        );
        assert_eq!(
            map.entries.get(&ProtocolValue::I32(2)),
            Some(&ProtocolValue::I32(20))
        );
        assert!(!map.entries.contains_key(&ProtocolValue::I32(3)));

        let rt = MapPatch::from_object(&mp.to_object()).expect("roundtrip");
        assert_eq!(rt, mp);

        // Type mismatch on put must not clear existing entry ops.
        let snap = mp.clone();
        assert!(
            mp.put(
                ProtocolValue::I32(1),
                ProtocolValue::Binary(b"bad".to_vec()),
            )
            .is_err()
        );
        assert_eq!(mp, snap);

        // Decoded `{patchAfter: {1: +1}}` followed by `try_put(1, 5)` must not run `+1`
        // on the newly inserted entry (absent -> 5, present 10 -> 11).
        let mut wire_post = ProtocolObject::new();
        let mut inc1 = I32Patch::new();
        inc1.add(1);
        let mut pa = ProtocolMap::new(TType::I32, TType::Struct);
        pa.entries.insert(
            ProtocolValue::I32(1),
            ProtocolValue::Object(inc1.to_object()),
        );
        wire_post.insert(PatchOp::PatchAfter as i16, ProtocolValue::Map(pa));
        let mut after_then_try = MapPatch::from_object(&wire_post).expect("from wire");
        after_then_try
            .try_put(ProtocolValue::I32(1), ProtocolValue::I32(5))
            .expect("try_put");

        let mut empty_map = ProtocolMap::new(TType::I32, TType::I32);
        after_then_try.apply(&mut empty_map).expect("apply empty");
        assert_eq!(
            empty_map.entries.get(&ProtocolValue::I32(1)),
            Some(&ProtocolValue::I32(5))
        );

        let mut existing_map = ProtocolMap::new(TType::I32, TType::I32);
        existing_map
            .entries
            .insert(ProtocolValue::I32(1), ProtocolValue::I32(10));
        after_then_try
            .apply(&mut existing_map)
            .expect("apply existing");
        assert_eq!(
            existing_map.entries.get(&ProtocolValue::I32(1)),
            Some(&ProtocolValue::I32(11))
        );
    }
}
