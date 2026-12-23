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

//! Compact inline-storage maps and sets keyed by 16-bit Thrift field IDs.
//!
//! Most Thrift patches touch 1–2 fields; keeping up to 2 entries inline avoids
//! heap allocation on the common path while spilling seamlessly to a sorted
//! `Vec` for wider patches.

/// Field-ID-keyed map storing up to 2 entries inline without heap allocation.
#[derive(Debug, Clone, Default)]
pub enum SmallFieldMap<V> {
    /// Empty map (zero allocations).
    #[default]
    Empty,
    /// Single inline entry.
    One(i16, V),
    /// Two inline entries, kept sorted by field ID (`a.0 < b.0`).
    Two((i16, V), (i16, V)),
    /// Heap-allocated sorted entries (`len >= 3`).
    Many(Vec<(i16, V)>),
}

impl<V: PartialEq> PartialEq for SmallFieldMap<V> {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && self.iter().eq(other.iter())
    }
}

impl<V: Eq> Eq for SmallFieldMap<V> {}

impl<V> SmallFieldMap<V> {
    /// Creates an empty map with zero heap allocations.
    #[inline]
    pub const fn new() -> Self {
        Self::Empty
    }

    /// Returns `true` if no entries are stored.
    #[inline]
    pub fn is_empty(&self) -> bool {
        match self {
            Self::Empty => true,
            Self::Many(v) => v.is_empty(),
            _ => false,
        }
    }

    /// Returns the number of stored entries.
    #[inline]
    pub fn len(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::One(..) => 1,
            Self::Two(..) => 2,
            Self::Many(v) => v.len(),
        }
    }

    /// Returns `true` if `key` is present.
    #[inline]
    pub fn contains_key(&self, key: i16) -> bool {
        self.get(key).is_some()
    }

    /// Looks up `key` immutably.
    #[inline]
    pub fn get(&self, key: i16) -> Option<&V> {
        match self {
            Self::Empty => None,
            Self::One(k, v) => (*k == key).then_some(v),
            Self::Two((k0, v0), (k1, v1)) => {
                if *k0 == key {
                    Some(v0)
                } else if *k1 == key {
                    Some(v1)
                } else {
                    None
                }
            }
            Self::Many(v) => {
                if v.len() <= 16 {
                    v.iter().find(|(k, _)| *k == key).map(|(_, val)| val)
                } else {
                    v.binary_search_by_key(&key, |(k, _)| *k)
                        .ok()
                        .map(|idx| &v[idx].1)
                }
            }
        }
    }

    /// Looks up `key` mutably.
    #[inline]
    pub fn get_mut(&mut self, key: i16) -> Option<&mut V> {
        match self {
            Self::Empty => None,
            Self::One(k, v) => (*k == key).then_some(v),
            Self::Two((k0, v0), (k1, v1)) => {
                if *k0 == key {
                    Some(v0)
                } else if *k1 == key {
                    Some(v1)
                } else {
                    None
                }
            }
            Self::Many(v) => {
                if v.len() <= 16 {
                    v.iter_mut().find(|(k, _)| *k == key).map(|(_, val)| val)
                } else {
                    v.binary_search_by_key(&key, |(k, _)| *k)
                        .ok()
                        .map(|idx| &mut v[idx].1)
                }
            }
        }
    }

    #[cold]
    #[inline(never)]
    fn insert_slow(&mut self, key: i16, value: V) -> Option<V> {
        let prev = std::mem::replace(self, Self::Empty);
        match prev {
            Self::Two((k0, v0), (k1, v1)) => {
                if k0 == key {
                    *self = Self::Two((key, value), (k1, v1));
                    Some(v0)
                } else if k1 == key {
                    *self = Self::Two((k0, v0), (key, value));
                    Some(v1)
                } else {
                    let mut vec = Vec::with_capacity(4);
                    if key < k0 {
                        vec.push((key, value));
                        vec.push((k0, v0));
                        vec.push((k1, v1));
                    } else if key < k1 {
                        vec.push((k0, v0));
                        vec.push((key, value));
                        vec.push((k1, v1));
                    } else {
                        vec.push((k0, v0));
                        vec.push((k1, v1));
                        vec.push((key, value));
                    }
                    *self = Self::Many(vec);
                    None
                }
            }
            Self::Many(mut vec) => {
                let res = match vec.binary_search_by_key(&key, |(k, _)| *k) {
                    Ok(idx) => Some(std::mem::replace(&mut vec[idx].1, value)),
                    Err(idx) => {
                        vec.insert(idx, (key, value));
                        None
                    }
                };
                *self = Self::Many(vec);
                res
            }
            other => {
                *self = other;
                unreachable!("insert_slow only handles Two and Many")
            }
        }
    }

    /// Inserts or replaces `key -> value`, returning the previous value if present.
    #[inline]
    pub fn insert(&mut self, key: i16, value: V) -> Option<V> {
        match self {
            Self::Empty => {
                *self = Self::One(key, value);
                None
            }
            Self::One(k0, v0) if *k0 == key => Some(std::mem::replace(v0, value)),
            Self::One(_, _) => {
                let Self::One(k0, v0) = std::mem::replace(self, Self::Empty) else {
                    unreachable!("matched Self::One");
                };
                if key < k0 {
                    *self = Self::Two((key, value), (k0, v0));
                } else {
                    *self = Self::Two((k0, v0), (key, value));
                }
                None
            }
            Self::Two(_, _) | Self::Many(_) => self.insert_slow(key, value),
        }
    }

    /// Returns a mutable reference to `key`'s value, inserting `f()` if absent.
    #[inline]
    pub fn get_or_insert_with(&mut self, key: i16, f: impl FnOnce() -> V) -> &mut V {
        match self {
            Self::Empty => {
                *self = Self::One(key, f());
                let Self::One(_, v) = self else {
                    unreachable!("just wrote Self::One");
                };
                v
            }
            Self::One(k0, _) if *k0 == key => {
                let Self::One(_, v) = self else {
                    unreachable!("matched Self::One");
                };
                v
            }
            _ => {
                if !self.contains_key(key) {
                    self.insert(key, f());
                }
                self.get_mut(key)
                    .expect("inserted key must be present in SmallFieldMap")
            }
        }
    }

    /// Removes `key`, returning its value if present.
    #[inline]
    pub fn remove(&mut self, key: i16) -> Option<V> {
        let prev = std::mem::replace(self, Self::Empty);
        match prev {
            Self::Empty => None,
            Self::One(k0, v0) => {
                if k0 == key {
                    Some(v0)
                } else {
                    *self = Self::One(k0, v0);
                    None
                }
            }
            Self::Two((k0, v0), (k1, v1)) => {
                if k0 == key {
                    *self = Self::One(k1, v1);
                    Some(v0)
                } else if k1 == key {
                    *self = Self::One(k0, v0);
                    Some(v1)
                } else {
                    *self = Self::Two((k0, v0), (k1, v1));
                    None
                }
            }
            Self::Many(mut vec) => {
                let res = match vec.binary_search_by_key(&key, |(k, _)| *k) {
                    Ok(idx) => Some(vec.remove(idx).1),
                    Err(_) => None,
                };
                match vec.len() {
                    0 => *self = Self::Empty,
                    1 => {
                        let (k0, v0) = vec.pop().expect("len == 1");
                        *self = Self::One(k0, v0);
                    }
                    2 => {
                        let second = vec.pop().expect("len == 2");
                        let first = vec.pop().expect("len == 1");
                        *self = Self::Two(first, second);
                    }
                    _ => *self = Self::Many(vec),
                }
                res
            }
        }
    }

    /// Clears all entries.
    #[inline]
    pub fn clear(&mut self) {
        *self = Self::Empty;
    }

    /// Returns the first key in ascending order, if non-empty.
    #[inline]
    pub fn first_key(&self) -> Option<i16> {
        match self {
            Self::Empty => None,
            Self::One(k, _) | Self::Two((k, _), _) => Some(*k),
            Self::Many(v) => v.first().map(|(k, _)| *k),
        }
    }

    /// Iterates over `(field_id, &V)` in ascending field-ID order.
    #[inline]
    pub fn iter(&self) -> SmallFieldMapIter<'_, V> {
        SmallFieldMapIter {
            map: self,
            index: 0,
        }
    }
}

/// Iterator over [`SmallFieldMap`] entries in ascending field-ID order.
pub struct SmallFieldMapIter<'a, V> {
    map: &'a SmallFieldMap<V>,
    index: usize,
}

impl<'a, V> Iterator for SmallFieldMapIter<'a, V> {
    type Item = (i16, &'a V);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        let idx = self.index;
        self.index += 1;
        match self.map {
            SmallFieldMap::Empty => None,
            SmallFieldMap::One(k, v) => (idx == 0).then_some((*k, v)),
            SmallFieldMap::Two((k0, v0), (k1, v1)) => match idx {
                0 => Some((*k0, v0)),
                1 => Some((*k1, v1)),
                _ => None,
            },
            SmallFieldMap::Many(vec) => vec.get(idx).map(|(k, v)| (*k, v)),
        }
    }
}

/// Sorted set of 16-bit Thrift field IDs storing up to 4 IDs inline without heap allocation.
#[derive(Debug, Clone, Default)]
pub struct SmallFieldSet {
    inline: [i16; 4],
    inline_len: u8,
    overflow: Vec<i16>,
}

impl PartialEq for SmallFieldSet {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl Eq for SmallFieldSet {}

impl SmallFieldSet {
    /// Creates an empty field set.
    #[inline]
    pub const fn new() -> Self {
        Self {
            inline: [0; 4],
            inline_len: 0,
            overflow: Vec::new(),
        }
    }

    /// Returns `true` if no field IDs are stored.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.inline_len == 0 && self.overflow.is_empty()
    }

    /// Returns the number of stored field IDs.
    #[inline]
    pub fn len(&self) -> usize {
        if self.overflow.is_empty() {
            usize::from(self.inline_len)
        } else {
            self.overflow.len()
        }
    }

    /// Returns the active sorted slice of field IDs.
    #[inline]
    pub fn as_slice(&self) -> &[i16] {
        if self.overflow.is_empty() {
            &self.inline[..usize::from(self.inline_len)]
        } else {
            &self.overflow
        }
    }

    /// Returns `true` if `id` is in the set.
    #[inline]
    pub fn contains(&self, id: i16) -> bool {
        let slice = self.as_slice();
        if slice.len() <= 8 {
            slice.contains(&id)
        } else {
            slice.binary_search(&id).is_ok()
        }
    }

    /// Inserts `id`, returning `true` if it was newly added.
    #[inline]
    pub fn insert(&mut self, id: i16) -> bool {
        if self.overflow.is_empty() {
            let len = usize::from(self.inline_len);
            let slice = &self.inline[..len];
            let Err(pos) = slice.binary_search(&id) else {
                return false;
            };
            if len < 4 {
                self.inline.copy_within(pos..len, pos + 1);
                self.inline[pos] = id;
                self.inline_len += 1;
                return true;
            }
            let mut vec = Vec::with_capacity(8);
            vec.extend_from_slice(slice);
            vec.insert(pos, id);
            self.inline_len = 0;
            self.overflow = vec;
            true
        } else {
            match self.overflow.binary_search(&id) {
                Ok(_) => false,
                Err(pos) => {
                    self.overflow.insert(pos, id);
                    true
                }
            }
        }
    }

    /// Removes `id`, returning `true` if it was present.
    #[inline]
    pub fn remove(&mut self, id: i16) -> bool {
        if self.overflow.is_empty() {
            let len = usize::from(self.inline_len);
            let Ok(pos) = self.inline[..len].binary_search(&id) else {
                return false;
            };
            self.inline.copy_within((pos + 1)..len, pos);
            self.inline[len - 1] = 0;
            self.inline_len -= 1;
            true
        } else {
            match self.overflow.binary_search(&id) {
                Ok(pos) => {
                    self.overflow.remove(pos);
                    if self.overflow.len() <= 4 {
                        let new_len = self.overflow.len();
                        self.inline = [0; 4];
                        self.inline[..new_len].copy_from_slice(&self.overflow);
                        self.inline_len = new_len as u8;
                        self.overflow.clear();
                    }
                    true
                }
                Err(_) => false,
            }
        }
    }

    /// Clears all IDs.
    #[inline]
    pub fn clear(&mut self) {
        self.inline = [0; 4];
        self.inline_len = 0;
        self.overflow.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_field_map_equality_across_spill_and_demote() {
        let mut a = SmallFieldMap::new();
        a.insert(1, "a");
        a.insert(2, "b");
        a.insert(3, "c");
        assert_eq!(a.remove(3), Some("c"));

        let mut b = SmallFieldMap::new();
        b.insert(1, "a");
        b.insert(2, "b");
        assert_eq!(a, b);
        assert!(matches!(a, SmallFieldMap::Two(_, _)));

        assert_eq!(a.remove(1), Some("a"));
        assert_eq!(a.remove(2), Some("b"));
        assert_eq!(a, SmallFieldMap::Empty);
    }

    #[test]
    fn small_field_set_equality_ignores_vacated_slots_and_storage_mode() {
        let mut a = SmallFieldSet::new();
        a.insert(5);

        let mut b = SmallFieldSet::new();
        b.insert(5);
        b.insert(7);
        assert!(b.remove(7));
        assert_eq!(a, b);

        // Spill above 4 and demote back
        let mut c = SmallFieldSet::new();
        for id in [1, 2, 3, 4, 5] {
            c.insert(id);
        }
        for id in [1, 2, 3, 4] {
            assert!(c.remove(id));
        }
        assert_eq!(a, c);
    }
}
