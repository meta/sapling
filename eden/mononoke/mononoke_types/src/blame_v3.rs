/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! BlameV3: blame data keyed by HistoryManifestFileId instead of FileUnodeId.
//!
//! The blame data format is identical to BlameV2 — only the ID type and
//! blobstore key prefix change. This allows blame to be derived from
//! history manifests without depending on unodes.

use anyhow::Result;
use async_trait::async_trait;
use blobstore::BlobstoreBytes;
use blobstore::KeyedBlobstore;
use blobstore::Loadable;
use blobstore::LoadableError;
use context::CoreContext;
use fbthrift::compact_protocol;
use futures_watchdog::WatchdogExt;

use crate::blame_v2::BlameV2;
use crate::derivable_type::DerivedDataRegeneration;
use crate::typed_hash::BlobstoreKey;
use crate::typed_hash::HistoryManifestFileId;
use crate::typed_hash::MononokeId;

/// A file's blame at one regeneration of blame_v3, whose prefix is in the key
/// after the type, as in mapping keys.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct BlameV3Id {
    hm_file_id: HistoryManifestFileId,
    regeneration: DerivedDataRegeneration,
}

impl BlameV3Id {
    pub fn new(hm_file_id: HistoryManifestFileId, regeneration: DerivedDataRegeneration) -> Self {
        Self {
            hm_file_id,
            regeneration,
        }
    }
    pub fn blobstore_key(&self) -> String {
        format!(
            "blame_v3.{}{}",
            self.regeneration.key_prefix(),
            self.hm_file_id.blobstore_key()
        )
    }
    pub fn sampling_fingerprint(&self) -> u64 {
        self.hm_file_id.sampling_fingerprint()
    }
}

impl From<BlameV3Id> for HistoryManifestFileId {
    fn from(blame_id: BlameV3Id) -> Self {
        blame_id.hm_file_id
    }
}

impl AsRef<HistoryManifestFileId> for BlameV3Id {
    fn as_ref(&self) -> &HistoryManifestFileId {
        &self.hm_file_id
    }
}

#[async_trait]
impl Loadable for BlameV3Id {
    type Value = BlameV2;

    async fn load<'a, B: KeyedBlobstore>(
        &'a self,
        ctx: &'a CoreContext,
        blobstore: &'a B,
    ) -> Result<Self::Value, LoadableError> {
        let blobstore_key = self.blobstore_key();
        let bytes = blobstore
            .get(ctx, &blobstore_key)
            .watched()
            .with_max_poll(blobstore::BLOBSTORE_MAX_POLL_TIME_MS)
            .await?
            .ok_or(LoadableError::Missing(blobstore_key))?;
        let blame_t = compact_protocol::deserialize(bytes.as_raw_bytes().as_ref())?;
        let blame = BlameV2::from_thrift(blame_t)?;
        Ok(blame)
    }
}

/// Store blame object associated with a HistoryManifestFileId, at `regeneration`.
pub async fn store_blame_v3<'a, B: KeyedBlobstore>(
    ctx: &'a CoreContext,
    blobstore: &'a B,
    hm_file_id: HistoryManifestFileId,
    regeneration: DerivedDataRegeneration,
    blame: BlameV2,
) -> Result<BlameV3Id> {
    let blame_t = blame.into_thrift();
    let data = compact_protocol::serialize(&blame_t);
    let data = BlobstoreBytes::from_bytes(data);
    let blame_id = BlameV3Id::new(hm_file_id, regeneration);
    blobstore.put(ctx, blame_id.blobstore_key(), data).await?;
    Ok(blame_id)
}

#[cfg(test)]
mod tests {
    use mononoke_macros::mononoke;

    use super::*;
    use crate::derivable_type::DerivableType;

    #[mononoke::test]
    fn test_blobstore_key() {
        let id = HistoryManifestFileId::from_byte_array([1; 32]);
        assert_eq!(
            BlameV3Id::new(
                id,
                DerivedDataRegeneration::original(DerivableType::BlameV3)
            )
            .blobstore_key(),
            format!("blame_v3.{}", id.blobstore_key())
        );
        assert_eq!(
            BlameV3Id::new(
                id,
                DerivedDataRegeneration::try_new(DerivableType::BlameV3, 2).expect("r2 exists")
            )
            .blobstore_key(),
            format!("blame_v3.r2.{}", id.blobstore_key()),
            "a regeneration's prefix goes after the type, as in mapping keys"
        );
    }
}
