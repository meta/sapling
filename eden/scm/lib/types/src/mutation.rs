/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Tracking of commit mutations (amends, rebases, etc.)

use std::io;
use std::io::Read;
use std::io::Write;

use anyhow::Result;
use anyhow::anyhow;
use byteorder::BigEndian;
use byteorder::ReadBytesExt;
use byteorder::WriteBytesExt;
use vlqencoding::VLQDecode;
use vlqencoding::VLQEncode;

use crate::node::Node;
use crate::node::ReadNodeExt;
use crate::node::WriteNodeExt;

#[derive(Clone, PartialEq, PartialOrd)]
pub struct MutationEntry {
    pub succ: Node,
    pub preds: Vec<Node>,
    pub split: Vec<Node>,
    pub op: String,
    pub user: String,
    pub time: i64,
    pub tz: i32,
    pub extra: Vec<(Box<[u8]>, Box<[u8]>)>,
}

/// Default size for a buffer that will be used for serializing a mutation entry.
///
/// This is:
///   * Version (1 byte)
///   * Successor hash (20 bytes)
///   * Predecessor count (1 byte)
///   * Predecessor hash (20 bytes) - most entries have only one predecessor
///   * Operation (~7 bytes) - e.g. amend, rebase
///   * User (~40 bytes)
///   * Time (4-8 bytes)
///   * Timezone (~2 bytes)
///   * Extra count (1 byte)
pub const DEFAULT_ENTRY_SIZE: usize = 100;

const DEFAULT_VERSION: u8 = 1;

/// Most list items and bytes pre-allocated from a count or length in an entry,
/// which comes from the input and can be anything. Real entries are far below
/// these, so they are allocated exactly as declared; a larger field grows its
/// buffer as its data is read.
const MAX_PREALLOC_ITEMS: usize = 1024;
const MAX_PREALLOC_BYTES: usize = 64 * 1024;

impl MutationEntry {
    pub fn serialize(&self, w: &mut dyn Write) -> Result<()> {
        w.write_u8(DEFAULT_VERSION)?;
        w.write_node(&self.succ)?;
        w.write_vlq(self.preds.len())?;
        for pred in self.preds.iter() {
            w.write_node(pred)?;
        }
        w.write_vlq(self.split.len())?;
        for split in self.split.iter() {
            w.write_node(split)?;
        }
        w.write_vlq(self.op.len())?;
        w.write_all(self.op.as_bytes())?;
        w.write_vlq(self.user.len())?;
        w.write_all(self.user.as_bytes())?;
        w.write_f64::<BigEndian>(self.time as f64)?;
        w.write_vlq(self.tz)?;
        w.write_vlq(self.extra.len())?;
        for (key, value) in self.extra.iter() {
            w.write_vlq(key.len())?;
            w.write_all(key)?;
            w.write_vlq(value.len())?;
            w.write_all(value)?;
        }
        Ok(())
    }

    pub fn deserialize(r: &mut dyn Read) -> Result<Self> {
        enum EntryFormat {
            FloatDate,
            Latest,
        }
        let format = match r.read_u8()? {
            0 => return Err(anyhow!("invalid mutation entry version: 0")),
            1..=4 => {
                // These versions stored the date as an f64.
                EntryFormat::FloatDate
            }
            5 => EntryFormat::Latest,
            v => return Err(anyhow!("unsupported mutation entry version: {v}")),
        };
        let succ = r.read_node()?;
        let pred_count: usize = r.read_vlq()?;
        let mut preds = Vec::with_capacity(pred_count.min(MAX_PREALLOC_ITEMS));
        for _ in 0..pred_count {
            preds.push(r.read_node()?);
        }
        let split_count: usize = r.read_vlq()?;
        let mut split = Vec::with_capacity(split_count.min(MAX_PREALLOC_ITEMS));
        for _ in 0..split_count {
            split.push(r.read_node()?);
        }
        let op_len = r.read_vlq()?;
        let op = String::from_utf8(read_bytes(r, op_len)?)?;
        let user_len = r.read_vlq()?;
        let user = String::from_utf8(read_bytes(r, user_len)?)?;
        let time = match format {
            EntryFormat::FloatDate => {
                // The date was stored as a floating point number.  We
                // actually want an integer, so truncate and convert.
                r.read_f64::<BigEndian>()?.trunc() as i64
            }
            _ => r.read_vlq()?,
        };
        let tz = r.read_vlq()?;
        let extra_count: usize = r.read_vlq()?;
        let mut extra = Vec::with_capacity(extra_count.min(MAX_PREALLOC_ITEMS));
        for _ in 0..extra_count {
            let key_len = r.read_vlq()?;
            let key = read_bytes(r, key_len)?;
            let value_len = r.read_vlq()?;
            let value = read_bytes(r, value_len)?;
            extra.push((key.into_boxed_slice(), value.into_boxed_slice()));
        }
        Ok(MutationEntry {
            succ,
            preds,
            split,
            op,
            user,
            time,
            tz,
            extra,
        })
    }

    /// Return true if this represents an 1:1 commit replacement.
    /// A split or a fold are not 1:1 replacement.
    ///
    /// Note: Resolving divergence should use multiple 1:1 records
    /// and are considered 1:1 replacements.
    ///
    /// If this function returns true, `preds` is ensured to only
    /// have one item.
    pub fn is_one_to_one(&self) -> bool {
        self.split.is_empty() && self.preds.len() == 1
    }
}

/// Read exactly `len` bytes, allocating them up front unless `len` is over
/// `MAX_PREALLOC_BYTES`.
fn read_bytes(r: &mut dyn Read, len: usize) -> io::Result<Vec<u8>> {
    if len <= MAX_PREALLOC_BYTES {
        let mut buf = vec![0; len];
        r.read_exact(&mut buf)?;
        return Ok(buf);
    }
    let mut buf = Vec::with_capacity(MAX_PREALLOC_BYTES);
    r.take(len as u64).read_to_end(&mut buf)?;
    if buf.len() != len {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            format!("expected {len} bytes, found {}", buf.len()),
        ));
    }
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hgid::HgId;

    /// A latest-format entry with a fixed successor, followed by `values` as
    /// VLQs. In this format every field after the successor is a VLQ.
    fn entry_bytes(values: &[usize]) -> Result<Vec<u8>> {
        let mut buf: Vec<u8> = vec![5];
        buf.write_node(&HgId::from_byte_array([1; 20]))?;
        for value in values {
            buf.write_vlq(*value)?;
        }
        Ok(buf)
    }

    #[test]
    fn test_roundtrip() -> Result<()> {
        let entry = MutationEntry {
            succ: HgId::from_byte_array([1; 20]),
            preds: vec![HgId::from_byte_array([2; 20])],
            split: vec![HgId::from_byte_array([3; 20])],
            op: "amend".to_string(),
            user: "test".to_string(),
            time: 1_700_000_000,
            tz: -3600,
            extra: vec![(Box::from(&b"key"[..]), Box::from(&b"value"[..]))],
        };
        let mut buf = Vec::new();
        entry.serialize(&mut buf)?;

        let decoded = MutationEntry::deserialize(&mut buf.as_slice())?;
        assert!(decoded == entry, "entry should survive a round trip");

        Ok(())
    }

    #[test]
    fn test_deserialize_fields_over_prealloc_caps() -> Result<()> {
        let entry = MutationEntry {
            succ: HgId::from_byte_array([1; 20]),
            preds: vec![HgId::from_byte_array([2; 20]); MAX_PREALLOC_ITEMS + 1],
            split: vec![],
            op: "a".repeat(MAX_PREALLOC_BYTES + 1),
            user: "test".to_string(),
            time: 1_700_000_000,
            tz: 0,
            extra: vec![(
                Box::from(&b"key"[..]),
                vec![7; MAX_PREALLOC_BYTES + 1].into_boxed_slice(),
            )],
        };
        let mut buf = Vec::new();
        entry.serialize(&mut buf)?;

        let decoded = MutationEntry::deserialize(&mut buf.as_slice())?;
        assert!(
            decoded == entry,
            "fields over the pre-allocation caps should still decode"
        );

        Ok(())
    }

    #[test]
    fn test_deserialize_huge_lengths() -> Result<()> {
        let empty = [0, 0, 0, 0, 0, 0, 0];
        let one_empty_extra = [0, 0, 0, 0, 0, 0, 1, 0, 0];
        for values in [&empty[..], &one_empty_extra[..]] {
            let bytes = entry_bytes(values)?;
            assert!(
                MutationEntry::deserialize(&mut bytes.as_slice()).is_ok(),
                "fields {values:?} should decode"
            );
        }

        // Sizing any of these fields from the declared length would panic or
        // abort the process.
        let max = usize::MAX;
        for values in [
            &[max][..],
            &[0, max],
            &[0, 0, max],
            &[0, 0, 0, max],
            &[0, 0, 0, 0, 0, 0, max],
            &[0, 0, 0, 0, 0, 0, 1, max],
            &[0, 0, 0, 0, 0, 0, 1, 0, max],
        ] {
            let bytes = entry_bytes(values)?;
            assert!(
                MutationEntry::deserialize(&mut bytes.as_slice()).is_err(),
                "fields {values:?} should fail to decode"
            );
        }

        Ok(())
    }
}
