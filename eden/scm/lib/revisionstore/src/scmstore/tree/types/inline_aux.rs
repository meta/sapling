/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Aux data stored inline with a cached tree.
//!
//! A tree fetched from the server carries its own aux data (the augmented
//! manifest digest and size) and the aux data of each child: for files the
//! size, SHA-1 and BLAKE3 of the content, for directories their augmented
//! manifest digest and size. Storing it next to the tree in the indexedlog
//! lets a later local tree hit hand the aux data to the caller without
//! probing the file and tree aux stores, whose radix indexes are as large as
//! their data and cost a random disk read per lookup when cold.
//!
//! Layout (all integers VLQ unless noted):
//!
//! ```text
//! u8   version (0)
//! u8   flags: bit 0 = the tree's own aux data follows
//! [32 bytes digest][size]           when flags & 1
//! child count                       must match the manifest entry count
//! per child, in manifest order:
//!   u8 kind: 0 none
//!            1 file: [size][20 bytes sha1][32 bytes blake3][u8 has_header][header len][header]
//!            2 dir:  [32 bytes digest][size]
//! ```
//!
//! Children are positional so the encoding carries no hashes of its own;
//! the writer supplies one record per manifest entry in manifest order and
//! the reader pairs each record with the entry at the same index.

use std::io::Cursor;
use std::io::Read;
use std::io::Write;

use anyhow::Result;
use anyhow::bail;
use anyhow::ensure;
use byteorder::ReadBytesExt;
use byteorder::WriteBytesExt;
use edenapi_types::FileAuxData;
use edenapi_types::TreeAuxData;
use manifest_tree::TreeEntry as ManifestTreeEntry;
use minibytes::Bytes;
use storemodel::TreeEntry as _;
use types::Blake3;
use types::HgId;
use types::Sha1;
use vlqencoding::VLQDecode;
use vlqencoding::VLQEncode;

use super::AuxData;

const VERSION: u8 = 0;
const FLAG_SELF_AUX: u8 = 1;
const KIND_NONE: u8 = 0;
const KIND_FILE: u8 = 1;
const KIND_DIR: u8 = 2;

/// Encode the aux data of a tree and its children. `children` yields one
/// item per manifest entry, in manifest order; `None` records a child whose
/// aux data is unknown. Returns `None` when there is nothing to record, so the
/// caller does not mark a tree as carrying aux data it does not have.
pub(crate) fn encode(
    self_aux: Option<&TreeAuxData>,
    children: impl ExactSizeIterator<Item = Option<AuxData>>,
) -> Result<Option<Bytes>> {
    let mut buf = Vec::new();
    buf.write_u8(VERSION)?;
    match self_aux {
        Some(aux) => {
            buf.write_u8(FLAG_SELF_AUX)?;
            write_tree_aux(&mut buf, aux)?;
        }
        None => buf.write_u8(0)?,
    }

    buf.write_vlq(children.len())?;
    let mut any_child = false;
    for aux in children {
        match aux {
            None => buf.write_u8(KIND_NONE)?,
            Some(AuxData::File(aux)) => {
                any_child = true;
                buf.write_u8(KIND_FILE)?;
                write_file_aux(&mut buf, &aux)?;
            }
            Some(AuxData::Tree(aux)) => {
                any_child = true;
                buf.write_u8(KIND_DIR)?;
                write_tree_aux(&mut buf, &aux)?;
            }
        }
    }
    if self_aux.is_none() && !any_child {
        return Ok(None);
    }
    Ok(Some(buf.into()))
}

/// The tree's own aux data, read from the header without touching the
/// children.
pub(crate) fn decode_self_aux(encoded: &Bytes) -> Result<Option<TreeAuxData>> {
    let mut cur = Cursor::new(encoded.as_ref());
    read_header(&mut cur)
}

/// Reads the children's aux data records one at a time. The records are
/// positional, so the caller pairs each one with the manifest entry at the
/// same index.
pub(crate) struct ChildAuxReader {
    encoded: Bytes,
    pos: u64,
    remaining: usize,
}

impl ChildAuxReader {
    pub(crate) fn new(encoded: &Bytes) -> Result<Self> {
        let mut cur = Cursor::new(encoded.as_ref());
        read_header(&mut cur)?;
        let remaining: usize = cur.read_vlq()?;
        // Every record takes at least its kind byte.
        ensure!(
            remaining <= encoded.len() - cur.position() as usize,
            "inline tree aux data records more children than it has bytes for"
        );
        Ok(Self {
            encoded: encoded.clone(),
            pos: cur.position(),
            remaining,
        })
    }

    /// The number of records not yet read.
    pub(crate) fn remaining(&self) -> usize {
        self.remaining
    }

    /// The next child's aux data; `None` for a child recorded without any.
    /// Fails once every record has been read.
    pub(crate) fn next_child(&mut self) -> Result<Option<AuxData>> {
        ensure!(
            self.remaining > 0,
            "inline tree aux data has fewer children than the manifest"
        );
        self.remaining -= 1;
        let mut cur = Cursor::new(self.encoded.as_ref());
        cur.set_position(self.pos);
        let aux = match cur.read_u8()? {
            KIND_NONE => None,
            KIND_FILE => Some(AuxData::File(read_file_aux(&mut cur, &self.encoded)?)),
            KIND_DIR => Some(AuxData::Tree(read_tree_aux(&mut cur)?)),
            kind => bail!("unknown inline tree aux child kind {kind}"),
        };
        self.pos = cur.position();
        Ok(aux)
    }

    /// Checks that the manifest consumed exactly the recorded children.
    pub(crate) fn finish(&self) -> Result<()> {
        ensure!(
            self.remaining == 0,
            "inline tree aux data has more children than the manifest"
        );
        ensure!(
            self.pos as usize == self.encoded.len(),
            "inline tree aux data has trailing bytes"
        );
        Ok(())
    }
}

/// The children's aux data, paired with the manifest entries by position.
pub(crate) fn decode_children(
    encoded: &Bytes,
    manifest: &ManifestTreeEntry,
) -> Result<Vec<(HgId, AuxData)>> {
    let mut reader = ChildAuxReader::new(encoded)?;
    let mut children = Vec::with_capacity(reader.remaining());
    for entry in manifest.iter()? {
        let (_, hgid, _) = entry?;
        if let Some(aux) = reader.next_child()? {
            children.push((hgid, aux));
        }
    }
    reader.finish()?;
    Ok(children)
}

fn read_header(cur: &mut Cursor<&[u8]>) -> Result<Option<TreeAuxData>> {
    let version = cur.read_u8()?;
    ensure!(
        version == VERSION,
        "unsupported inline tree aux version {version}"
    );
    let flags = cur.read_u8()?;
    ensure!(
        flags & !FLAG_SELF_AUX == 0,
        "unknown inline tree aux flags {flags:#x}"
    );
    if flags & FLAG_SELF_AUX != 0 {
        Ok(Some(read_tree_aux(cur)?))
    } else {
        Ok(None)
    }
}

fn write_tree_aux(buf: &mut Vec<u8>, aux: &TreeAuxData) -> Result<()> {
    buf.write_all(aux.augmented_manifest_id.as_ref())?;
    buf.write_vlq(aux.augmented_manifest_size)?;
    Ok(())
}

fn read_tree_aux(cur: &mut Cursor<&[u8]>) -> Result<TreeAuxData> {
    let mut digest = [0u8; Blake3::len()];
    cur.read_exact(&mut digest)?;
    Ok(TreeAuxData {
        augmented_manifest_id: Blake3::from_byte_array(digest),
        augmented_manifest_size: cur.read_vlq()?,
    })
}

fn write_file_aux(buf: &mut Vec<u8>, aux: &FileAuxData) -> Result<()> {
    buf.write_vlq(aux.total_size)?;
    buf.write_all(aux.sha1.as_ref())?;
    buf.write_all(aux.blake3.as_ref())?;
    match &aux.file_header_metadata {
        Some(header) => {
            buf.write_u8(1)?;
            buf.write_vlq(header.len())?;
            buf.write_all(header)?;
        }
        None => buf.write_u8(0)?,
    }
    Ok(())
}

fn read_file_aux(cur: &mut Cursor<&[u8]>, encoded: &Bytes) -> Result<FileAuxData> {
    let total_size = cur.read_vlq()?;
    let mut sha1 = [0u8; Sha1::len()];
    cur.read_exact(&mut sha1)?;
    let mut blake3 = [0u8; Blake3::len()];
    cur.read_exact(&mut blake3)?;
    let file_header_metadata = match cur.read_u8()? {
        0 => None,
        1 => {
            let len: usize = cur.read_vlq()?;
            let start = cur.position() as usize;
            let end = start
                .checked_add(len)
                .filter(|end| *end <= encoded.len())
                .ok_or_else(|| {
                    anyhow::anyhow!("inline tree aux file header overruns the buffer")
                })?;
            cur.set_position(end as u64);
            // Most files have an empty header; `Bytes::new()` has no owner to
            // reference-count, unlike an empty slice of `encoded`.
            Some(if len == 0 {
                Bytes::new()
            } else {
                encoded.slice(start..end)
            })
        }
        flag => bail!("unknown inline tree aux file header flag {flag}"),
    };
    Ok(FileAuxData {
        total_size,
        sha1: Sha1::from_byte_array(sha1),
        blake3: Blake3::from_byte_array(blake3),
        file_header_metadata,
    })
}

#[cfg(test)]
mod tests {
    use storemodel::SerializationFormat;

    use super::*;

    fn manifest(entries: &[(&str, HgId, &str)]) -> ManifestTreeEntry {
        let text: String = entries
            .iter()
            .map(|(name, hgid, flag)| format!("{name}\0{}{flag}\n", hgid.to_hex()))
            .collect();
        ManifestTreeEntry(Bytes::from(text.into_bytes()), SerializationFormat::Hg)
    }

    fn hgid(byte: u8) -> HgId {
        HgId::from_byte_array([byte; 20])
    }

    fn file_aux(byte: u8, header: Option<&[u8]>) -> FileAuxData {
        FileAuxData {
            total_size: byte as u64 * 1000,
            sha1: Sha1::from_byte_array([byte; 20]),
            blake3: Blake3::from_byte_array([byte; 32]),
            file_header_metadata: header.map(|h| Bytes::from(h.to_vec())),
        }
    }

    fn tree_aux(byte: u8) -> TreeAuxData {
        TreeAuxData {
            augmented_manifest_id: Blake3::from_byte_array([byte; 32]),
            augmented_manifest_size: byte as u64 * 7,
        }
    }

    #[test]
    fn roundtrip() -> Result<()> {
        let manifest = manifest(&[
            ("a.txt", hgid(1), ""),
            ("dir", hgid(2), "t"),
            ("no_aux", hgid(3), ""),
            ("x.py", hgid(4), "x"),
        ]);
        let children = vec![
            Some(AuxData::File(file_aux(1, None))),
            Some(AuxData::Tree(tree_aux(2))),
            None,
            Some(AuxData::File(file_aux(
                4,
                Some(b"\x01\ncopy: y.py\n\x01\n"),
            ))),
        ];
        let encoded = encode(Some(&tree_aux(9)), children.into_iter())?.expect("has aux");

        assert_eq!(decode_self_aux(&encoded)?, Some(tree_aux(9)));
        let decoded = decode_children(&encoded, &manifest)?;
        assert_eq!(decoded.len(), 3, "the child without aux is skipped");
        match &decoded[0] {
            (id, AuxData::File(aux)) => {
                assert_eq!(*id, hgid(1));
                assert_eq!(*aux, file_aux(1, None));
            }
            _ => panic!("expected a.txt file aux"),
        }
        match &decoded[1] {
            (id, AuxData::Tree(aux)) => {
                assert_eq!(*id, hgid(2));
                assert_eq!(*aux, tree_aux(2));
            }
            _ => panic!("expected dir tree aux"),
        }
        match &decoded[2] {
            (id, AuxData::File(aux)) => {
                assert_eq!(*id, hgid(4));
                assert_eq!(*aux, file_aux(4, Some(b"\x01\ncopy: y.py\n\x01\n")));
            }
            _ => panic!("expected x.py file aux"),
        }
        Ok(())
    }

    #[test]
    fn nothing_to_encode() -> Result<()> {
        assert!(encode(None, [None].into_iter())?.is_none());
        Ok(())
    }

    #[test]
    fn self_aux_only_for_empty_tree() -> Result<()> {
        let manifest = manifest(&[]);
        let encoded = encode(Some(&tree_aux(5)), std::iter::empty())?.expect("has aux");
        assert_eq!(decode_self_aux(&encoded)?, Some(tree_aux(5)));
        assert!(decode_children(&encoded, &manifest)?.is_empty());
        Ok(())
    }

    #[test]
    fn manifest_mismatch_is_an_error() -> Result<()> {
        let children = vec![Some(AuxData::File(file_aux(1, None))), None];
        let encoded = encode(None, children.into_iter())?.expect("has aux");
        let one = manifest(&[("a", hgid(1), "")]);
        assert!(decode_children(&encoded, &one).is_err());
        let three = manifest(&[("a", hgid(1), ""), ("b", hgid(2), ""), ("c", hgid(3), "")]);
        assert!(decode_children(&encoded, &three).is_err());
        Ok(())
    }

    #[test]
    fn rejects_a_child_count_larger_than_the_data() {
        // Version, no flags, then a count of 2^60 children and no records.
        let mut bytes = vec![VERSION, 0];
        bytes.write_vlq(1u64 << 60).unwrap();
        let encoded = Bytes::from(bytes);
        assert!(decode_children(&encoded, &manifest(&[("a", hgid(1), "")])).is_err());
    }

    #[test]
    fn rejects_unknown_version() {
        let encoded = Bytes::from(vec![1u8, 0, 0]);
        assert!(decode_self_aux(&encoded).is_err());
    }
}
