/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

// Codecs related to infinitepush also known as Commit Cloud.

use std::io::Cursor;

use anyhow::Error;
use anyhow::Result;
use anyhow::bail;
use byteorder::ReadBytesExt;
use byteorder::WriteBytesExt;
use bytes::Buf;
use bytes::Bytes;
use bytes::BytesMut;
use mercurial_mutation::HgMutationEntry;
use tokio_util::codec::Decoder;
use types::mutation::MutationEntry;
use vlqencoding::VLQDecode;
use vlqencoding::VLQEncode;

#[derive(Debug)]
pub struct InfinitepushBookmarksUnpacker {
    finished: bool,
    expected_len: Option<usize>,
}

impl InfinitepushBookmarksUnpacker {
    pub fn new() -> Self {
        Self {
            finished: false,
            expected_len: None,
        }
    }
}

impl Decoder for InfinitepushBookmarksUnpacker {
    type Item = Bytes;
    type Error = Error;

    fn decode(&mut self, buf: &mut BytesMut) -> Result<Option<Self::Item>> {
        if self.finished {
            return Ok(None);
        }
        match self.expected_len {
            Some(toread) => {
                if buf.len() < toread {
                    Ok(None)
                } else {
                    self.finished = true;
                    Ok(Some(buf.split_to(toread).freeze()))
                }
            }
            None => {
                if buf.len() >= 4 {
                    self.expected_len = Some(buf.get_u32() as usize);
                }
                Ok(None)
            }
        }
    }
}

#[derive(Debug)]
pub struct InfinitepushMutationUnpacker {}

impl InfinitepushMutationUnpacker {
    pub fn new() -> Self {
        Self {}
    }
}

const MUTATION_PART_VERSION: u8 = 1;

/// Decoder for infinitepush mutation entries
///
/// This decoder decodes all entries in one operation, so needs to wait for eof.
impl Decoder for InfinitepushMutationUnpacker {
    type Item = Vec<HgMutationEntry>;
    type Error = Error;

    fn decode(&mut self, _buf: &mut BytesMut) -> Result<Option<Self::Item>> {
        Ok(None)
    }

    fn decode_eof(&mut self, buf: &mut BytesMut) -> Result<Option<Self::Item>> {
        let mut cursor = Cursor::new(buf);
        let version = cursor.read_u8()?;
        if version != MUTATION_PART_VERSION {
            bail!("Unsupported infinitepush mutation part format: {version}");
        }
        let count: usize = cursor.read_vlq()?;
        // The count comes from the client, so the vector grows as entries are
        // decoded rather than being sized from it.
        let entries = (0..count)
            .map(|_| HgMutationEntry::deserialize(&mut cursor))
            .collect::<Result<Vec<_>>>()?;
        let size = cursor.position();
        cursor.into_inner().advance(size as usize);
        Ok(Some(entries))
    }
}

pub fn infinitepush_mutation_packer(entries: Vec<HgMutationEntry>) -> Result<Bytes> {
    let mut buf = Vec::with_capacity(entries.len() * types::mutation::DEFAULT_ENTRY_SIZE);
    buf.write_u8(MUTATION_PART_VERSION)?;
    buf.write_vlq(entries.len())?;
    for entry in entries {
        let entry: MutationEntry = entry.into();
        entry.serialize(&mut buf)?;
    }
    Ok(buf.into())
}

#[cfg(test)]
mod tests {
    use mercurial_types_mocks::nodehash::ONES_CSID;
    use mercurial_types_mocks::nodehash::THREES_CSID;
    use mercurial_types_mocks::nodehash::TWOS_CSID;
    use mononoke_macros::mononoke;

    use super::*;

    fn make_entry() -> HgMutationEntry {
        HgMutationEntry::new(
            TWOS_CSID,
            vec![ONES_CSID],
            vec![THREES_CSID],
            "amend".to_string(),
            "test".to_string(),
            1_700_000_000,
            0,
            vec![("key".to_string(), "value".to_string())],
        )
    }

    #[mononoke::test]
    fn test_mutation_part_roundtrip() -> Result<()> {
        let entries = vec![make_entry(), make_entry()];
        let packed = infinitepush_mutation_packer(entries.clone())?;
        let mut buf = BytesMut::from(packed.as_ref());

        let decoded = InfinitepushMutationUnpacker::new().decode_eof(&mut buf)?;
        assert_eq!(decoded, Some(entries));
        assert!(buf.is_empty(), "the whole part should be consumed");

        Ok(())
    }

    #[mononoke::test]
    fn test_mutation_part_huge_count() -> Result<()> {
        // Reserving space for this many entries up front would panic.
        let mut payload = vec![MUTATION_PART_VERSION];
        payload.write_vlq(usize::MAX)?;
        let entry: MutationEntry = make_entry().into();
        entry.serialize(&mut payload)?;
        let mut buf = BytesMut::from(payload.as_slice());

        let res = InfinitepushMutationUnpacker::new().decode_eof(&mut buf);
        assert!(
            res.is_err(),
            "a count larger than the entries present should fail to decode"
        );

        Ok(())
    }
}
