/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::sync::Arc;

use anyhow::Context;
use anyhow::Result;
use async_trait::async_trait;
use blobstore::BlobCopier;
use blobstore::Blobstore;
use context::CoreContext;
use filestore::FetchKey;
use filestore::FilestoreConfig;
use mononoke_types::ContentMetadataV2;
use mononoke_types::RepositoryId;
use repo_blobstore::RepoBlobstore;

use crate::Bubble;
use crate::bubble::RawBubbleBlobstore;

enum CopyTarget {
    Raw {
        /// Blobstore that writes to ephemeral blobstore but has no bubble prefix
        /// and doesn't fallback to persistent blobstore
        raw_eph_blobstore: Arc<dyn Blobstore>,
        source_prefix: String,
        destination_prefix: String,
    },
    WithExpiry {
        source: RawBubbleBlobstore,
        destination: Bubble,
    },
}

struct Copier {
    repo_prefix: String,
    target: CopyTarget,
}

#[async_trait]
impl BlobCopier for Copier {
    async fn copy(&self, ctx: &CoreContext, key: String) -> Result<()> {
        let key = [self.repo_prefix.as_str(), &key].concat();
        match &self.target {
            CopyTarget::Raw {
                raw_eph_blobstore,
                source_prefix,
                destination_prefix,
            } => {
                let old_key = [source_prefix.as_str(), &key].concat();
                let new_key = [destination_prefix.as_str(), &key].concat();
                raw_eph_blobstore.copy(ctx, &old_key, new_key).await
            }
            CopyTarget::WithExpiry {
                source,
                destination,
            } => {
                let value = source
                    .get(ctx, &key)
                    .await?
                    .with_context(|| format!("key {key} not present"))?;
                destination
                    .put_with_status(ctx, key, value.into_bytes())
                    .await?;
                Ok(())
            }
        }
    }
}

impl Bubble {
    pub async fn copy_file_to_bubble(
        &self,
        ctx: &CoreContext,
        repo_id: RepositoryId,
        repo_blobstore: RepoBlobstore,
        destination: &Bubble,
        config: FilestoreConfig,
        id: FetchKey,
    ) -> Result<Option<ContentMetadataV2>> {
        self.check_unexpired().await?;
        let blobstore = self.wrap_repo_blobstore(repo_blobstore);
        let data = match filestore::get_metadata(&blobstore, ctx, &id).await? {
            Some(data) => data,
            None => return Ok(None),
        };

        let target = if destination.blob_ttl_enabled() {
            CopyTarget::WithExpiry {
                source: self.blobstore.clone(),
                destination: destination.clone(),
            }
        } else {
            CopyTarget::Raw {
                raw_eph_blobstore: Arc::new(self.blobstore.clone().into_inner())
                    as Arc<dyn Blobstore>,
                source_prefix: self.bubble_id().prefix(),
                destination_prefix: destination.bubble_id().prefix(),
            }
        };

        filestore::copy(
            &blobstore,
            &Copier {
                repo_prefix: repo_id.prefix(),
                target,
            },
            config,
            ctx,
            &data,
        )
        .await?;
        Ok(Some(data))
    }
}
