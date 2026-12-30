/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#![type_length_limit = "1441792"]

mod batch_v2;
mod batch_v3;
mod derive_from_predecessor_v3;
mod derive_v2;
mod derive_v3;
mod fetch;
mod mapping_v2;
mod mapping_v3;
mod pipeline_v2;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_pipeline_v2;

use anyhow::Error;
use blobstore::Loadable;
use blobstore::LoadableError;
use context::CoreContext;
use derivation_queue_thrift::DerivationPriority;
use derived_data::SharedDerivationError;
pub use fetch::FetchOutcome;
pub use fetch::fetch_content_for_blame;
pub use fetch::fetch_content_for_blame_by_content_id;
use manifest::ManifestOps;
pub use mapping_v2::RootBlameV2;
pub use mapping_v2::format_key;
pub use mapping_v3::RootBlameV3;
use mononoke_types::ChangesetId;
use mononoke_types::DerivableType;
use mononoke_types::FileUnodeId;
use mononoke_types::MPath;
use mononoke_types::NonRootMPath;
use mononoke_types::blame_v2::BlameRejected;
use mononoke_types::blame_v2::BlameV2;
use mononoke_types::blame_v2::BlameV2Id;
use mononoke_types::blame_v3::BlameV3Id;
use mononoke_types::typed_hash::HistoryManifestFileId;
use repo_blobstore::RepoBlobstoreArc;
use repo_derived_data::RepoDerivedDataRef;
use thiserror::Error;

pub const DEFAULT_BLAME_FILESIZE_LIMIT: u64 = 10 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum BlameError {
    #[error("No such path: {0}")]
    NoSuchPath(NonRootMPath),
    #[error("Blame is not available for directories: {0:?}")]
    IsDirectory(MPath),
    #[error(transparent)]
    Rejected(#[from] BlameRejected),
    #[error(transparent)]
    DerivationError(#[from] SharedDerivationError),
    #[error(transparent)]
    LoadableError(#[from] LoadableError),
    #[error(transparent)]
    Error(#[from] Error),
}

/// Fetch the blame for a file.  Blame will be derived if necessary.
pub async fn fetch_blame_v2(
    ctx: &CoreContext,
    repo: &(impl RepoBlobstoreArc + RepoDerivedDataRef + Sync + Send),
    csid: ChangesetId,
    path: NonRootMPath,
) -> Result<(BlameV2, FileUnodeId), BlameError> {
    let root_unode = repo
        .repo_derived_data()
        .derive::<RootBlameV2>(ctx, csid, DerivationPriority::LOW)
        .await?
        .root_manifest();
    let blobstore = repo.repo_blobstore();
    let file_unode_id = root_unode
        .manifest_unode_id()
        .clone()
        .find_entry(ctx.clone(), blobstore.clone(), path.clone().into())
        .await?
        .ok_or_else(|| BlameError::NoSuchPath(path.clone()))?
        .into_leaf()
        .ok_or(BlameError::IsDirectory(path.into()))?;
    let blame = BlameV2Id::from(file_unode_id).load(ctx, &blobstore).await?;
    Ok((blame, file_unode_id))
}

/// Fetch the blame for a file using blame V3 (history manifest based).
/// Blame will be derived if necessary.
pub async fn fetch_blame_v3(
    ctx: &CoreContext,
    repo: &(impl RepoBlobstoreArc + RepoDerivedDataRef + Sync + Send),
    csid: ChangesetId,
    path: NonRootMPath,
) -> Result<(BlameV2, HistoryManifestFileId), BlameError> {
    let derived_data = repo.repo_derived_data();
    let regeneration = derived_data
        .manager()
        .regeneration(DerivableType::BlameV3)
        .map_err(BlameError::Error)?;
    let root = derived_data
        .derive::<RootBlameV3>(ctx, csid, DerivationPriority::LOW)
        .await?
        .root_manifest();
    let blobstore = repo.repo_blobstore();
    let hm_file_id = root
        .into_history_manifest_directory_id()
        .find_entry(ctx.clone(), blobstore.clone(), path.clone().into())
        .await?
        .ok_or_else(|| BlameError::NoSuchPath(path.clone()))?
        .into_leaf()
        .ok_or(BlameError::IsDirectory(path.into()))?;
    let blame = BlameV3Id::new(hm_file_id, regeneration)
        .load(ctx, &blobstore)
        .await?;
    Ok((blame, hm_file_id))
}
