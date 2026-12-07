/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Conversion of snapshots uploaded as hg commits into snapshot bonsais, and
//! storage of their objects in a bubble.

use std::collections::BTreeSet;
use std::collections::HashSet;

use anyhow::Context;
use anyhow::anyhow;
use blobrepo_hg::create_bonsai_changeset_object;
use blobstore::BlobstoreIsPresent;
use blobstore::KeyedBlobstore;
use blobstore::Loadable;
use blobstore::LoadableError;
use bonsai_hg_mapping::BonsaiHgMappingEntry;
use bonsai_hg_mapping::BonsaiHgMappingError;
use bonsai_hg_mapping::BonsaiHgMappingRef;
use bytes::Bytes;
use context::CoreContext;
use ephemeral_blobstore::Bubble;
use ephemeral_blobstore::BubbleId;
use ephemeral_blobstore::EphemeralBlobstoreError;
use ephemeral_blobstore::bubble_hg_mapping_enabled;
use filestore::FetchKey;
use filestore::FilestoreConfig;
use filestore::FilestoreConfigRef;
use futures::StreamExt;
use futures::TryStreamExt;
use futures::future;
use futures::stream;
use manifest::Entry;
use manifest::ManifestOps;
use mercurial_derivation::access_labels;
use mercurial_types::HgAugmentedManifestId;
use mercurial_types::HgChangesetId;
use mercurial_types::HgFileNodeId;
use mercurial_types::HgManifestEnvelope;
use mercurial_types::HgManifestId;
use mercurial_types::HgNodeHash;
use mercurial_types::NULL_HASH;
use mercurial_types::blobs::ContentBlobMeta;
use mercurial_types::blobs::File;
use mercurial_types::blobs::HgBlobChangeset;
use mercurial_types::blobs::HgBlobManifest;
use mercurial_types::blobs::HgChangesetContent;
use mercurial_types::blobs::MononokeHgBlobError;
use mercurial_types::blobs::UploadHgFileContents;
use mercurial_types::blobs::UploadHgFileEntry;
use mercurial_types::blobs::UploadHgNodeHash;
use mercurial_types::blobs::fetch_manifest_envelope;
use mercurial_types::blobs::hg_manifests_read_from_augmented;
use mercurial_types::blobs::snapshot_state;
use mercurial_types::blobs::store_manifest_envelope;
use mercurial_types::hgmanifest_retirement::HgManifestRetirementStage;
use mononoke_api::MononokeRepo;
use mononoke_types::BlobstoreKey;
use mononoke_types::BonsaiChangeset;
use mononoke_types::ChangesetId;
use mononoke_types::ContentId;
use mononoke_types::FileChange;
use mononoke_types::FileContents;
use mononoke_types::NonRootMPath;
use repo_blobstore::RepoBlobstore;
use repo_blobstore::RepoBlobstoreRef;
use repo_derived_data::RepoDerivedDataRef;
use repo_identity::RepoIdentityRef;
use thiserror::Error;

use crate::HgRepoContext;
use crate::UploadTreeBuildError;

/// An error from turning an uploaded snapshot into Mononoke objects.
#[derive(Debug, Error)]
pub enum SnapshotUploadError {
    /// The client sent something that is not a valid snapshot, or a snapshot
    /// that refers to objects that are neither in the request nor stored.
    #[error("Invalid snapshot: {0:#}")]
    InvalidSnapshot(anyhow::Error),
    /// The snapshot's hg commit is already mapped in another bubble, for
    /// example by an identical upload that finished first. Nothing refers to
    /// the objects this request stored.
    #[error("the snapshot's hg commit is already in bubble {0}")]
    InAnotherBubble(BubbleId),
    /// A storage or other server failure. Conversion failures that the checks
    /// for an invalid snapshot do not catch are reported here too, for example
    /// copy information whose source is in no parent.
    #[error(transparent)]
    Internal(anyhow::Error),
}

/// A snapshot as the client sent it, to be stored in a bubble.
///
/// The client may leave out objects of the parent commits and objects it sent
/// with an earlier snapshot that was stored in the same bubble. A request that
/// fails can leave some of its objects in the bubble without the objects they
/// refer to, so the client does not leave out objects it sent with a request
/// that failed.
#[derive(Clone, Debug)]
pub struct SnapshotUpload {
    /// The hg changeset id the client computed and sent.
    pub hg_changeset_id: HgChangesetId,
    /// The snapshot's hg changeset as the client sent it. Its id is computed
    /// from it and checked against `hg_changeset_id`.
    pub changeset: HgChangesetContent,
    /// The trees the snapshot adds.
    pub trees: Vec<SnapshotTree>,
    /// The filenodes the snapshot adds.
    pub filenodes: Vec<SnapshotFilenode>,
}

/// A tree of a snapshot, in the hg manifest format.
#[derive(Clone, Debug)]
pub struct SnapshotTree {
    /// The node id the client sent, checked against `data` and the parents.
    pub node_id: HgNodeHash,
    pub p1: Option<HgNodeHash>,
    pub p2: Option<HgNodeHash>,
    /// The tree's text: one `name\0<hex id><flag>\n` line per entry.
    pub data: Bytes,
}

/// A filenode of a snapshot.
#[derive(Clone, Debug)]
pub struct SnapshotFilenode {
    /// The node id the client sent, checked against the metadata, the
    /// contents and the parents.
    pub node_id: HgFileNodeId,
    pub p1: Option<HgFileNodeId>,
    pub p2: Option<HgFileNodeId>,
    /// The hg filelog metadata header, such as copy information, or empty if
    /// there is none.
    pub metadata: Bytes,
    pub contents: SnapshotFileContents,
}

/// Where the contents of a snapshot's file come from.
#[derive(Clone, Debug)]
pub enum SnapshotFileContents {
    /// Sent in the request.
    Inline(Bytes),
    /// Uploaded beforehand, to the bubble or to permanent storage.
    Uploaded(ContentId),
}

/// A snapshot stored in a bubble.
#[derive(Clone, Debug)]
pub struct StoredSnapshot {
    /// The snapshot's hg commit, stored in the bubble.
    pub hg_changeset: HgBlobChangeset,
    /// The snapshot bonsai, saved in the bubble's commit graph.
    pub bonsai: BonsaiChangeset,
}

impl<R: MononokeRepo> HgRepoContext<R> {
    /// Stores a snapshot in the bubble this context's repo was opened in.
    ///
    /// The hg commit, trees and filenodes are checked against their ids and
    /// stored; once the repo writes no Hg manifests, the trees are stored only
    /// as augmented manifests. Building the snapshot's bonsai then loads every
    /// tree and filenode that differs from the parents', so it fails if the
    /// request leaves out one that is not stored, and, as in
    /// `upload/changesets`, the contents of every changed file must be stored.
    /// The bubble's commit and bonsai<->hg mapping row are written last, the
    /// row only while `scm/mononoke:enable_bubble_hg_mapping` is on for the
    /// repo, so a request that fails leaves only objects that nothing refers
    /// to.
    pub async fn store_snapshot(
        &self,
        upload: SnapshotUpload,
    ) -> Result<StoredSnapshot, SnapshotUploadError> {
        let ctx = self.ctx();
        let repo = self.repo();
        let blobstore = repo.repo_blobstore();
        if repo.repo_derived_data().manager().bubble_id().is_none() {
            return Err(SnapshotUploadError::Internal(anyhow!(
                "snapshots can only be stored in a repo opened in a bubble"
            )));
        }
        let SnapshotUpload {
            hg_changeset_id,
            changeset,
            trees,
            filenodes,
        } = upload;

        let changeset = HgBlobChangeset::new(changeset)
            .map_err(|err| invalid(err.context("the hg changeset cannot be serialized")))?;
        let computed_id = changeset.get_changeset_id();
        if computed_id != hg_changeset_id {
            return Err(invalid(anyhow!(
                "the hg changeset id {hg_changeset_id} does not match the changeset, whose id is {computed_id}"
            )));
        }
        snapshot_state(changeset.extra())
            .map_err(invalid)?
            .ok_or_else(|| {
                invalid(anyhow!(
                    "not a snapshot: the hg commit has no snapshot extra"
                ))
            })?;
        let mut bonsai_parents = Vec::new();
        let mut parent_manifests = Vec::new();
        for parent in &changeset.parents() {
            let parent = HgChangesetId::new(parent);
            let bonsai = repo
                .bonsai_hg_mapping()
                .get_bonsai_from_hg(ctx, parent)
                .await
                .map_err(SnapshotUploadError::Internal)?
                .ok_or_else(|| invalid(anyhow!("the parent commit {parent} is not stored")))?;
            let parent_cs = parent
                .load(ctx, blobstore)
                .await
                .map_err(|err| SnapshotUploadError::Internal(err.into()))?;
            bonsai_parents.push(bonsai);
            parent_manifests.push(parent_cs.manifestid());
        }
        let stage = HgManifestRetirementStage::for_repo(repo.repo_identity().name())
            .map_err(|err| SnapshotUploadError::Internal(err.into()))?;
        let trees: Vec<HgManifestEnvelope> = stream::iter(trees)
            .then(|tree| async move {
                self.verify_tree(tree.node_id, tree.p1, tree.p2, tree.data, None, stage)
                    .await
                    .map_err(|err| invalid(err.into()))
            })
            .try_collect()
            .await?;

        let filestore_config = *repo.filestore_config();
        let stored_contents: HashSet<ContentId> = stream::iter(filenodes)
            .map(|filenode| store_filenode(ctx, blobstore, filestore_config, filenode))
            .buffer_unordered(100)
            .try_collect()
            .await?;
        // Once Hg writes stop, the trees' augmented manifests are the only
        // stored trees, as at tree upload. They are stored before the Hg
        // changeset, so a failed build leaves no Hg changeset without its
        // trees.
        if stage.writes_hg_manifests() {
            let tree_ctx = &ctx.with_access_label(access_labels::SNAPSHOT_UPLOAD);
            stream::iter(trees.iter().cloned())
                .map(|envelope| store_manifest_envelope(tree_ctx, blobstore, envelope))
                .buffer_unordered(100)
                .try_collect::<Vec<_>>()
                .await
                .map_err(SnapshotUploadError::Internal)?;
        }
        // Once Hg writes stop, the parents' trees may exist only as augmented
        // manifests, so the snapshot's commit is built from augmented
        // manifests, which needs the snapshot's own built first. Before
        // stage 2 this follows the reader switch, as commit upload does, so
        // that after a rollback from stage 2 a snapshot on a commit made there
        // still works.
        let read_from_augmented = !stage.writes_hg_manifests()
            || (hg_manifests_read_from_augmented(repo.repo_identity().name())
                && self.stores_augmented_manifests_at_tree_upload(stage));
        let unbuilt_trees = if read_from_augmented {
            self.build_augmented_manifests(changeset.manifestid(), trees, stage)
                .await?;
            None
        } else {
            Some(trees)
        };
        changeset
            .save(ctx, blobstore)
            .await
            .map_err(SnapshotUploadError::Internal)?;

        // Once the build has loaded every blob the snapshot names, a blob
        // missing here is the augmented manifest of a parent, or of a root the
        // snapshot leaves out that has only an Hg tree, which is not the
        // client's fault.
        let bonsai = snapshot_bonsai_from_hg(
            ctx,
            blobstore,
            changeset.clone(),
            parent_manifests,
            bonsai_parents,
            read_from_augmented,
        )
        .await
        .map_err(|err| {
            if read_from_augmented {
                err
            } else {
                missing_blob_is_invalid(err)
            }
        })?;
        // A filenode that the request leaves out may come from a failed request
        // that stored it without its contents.
        let missing_contents: BTreeSet<ContentId> = stream::iter(
            bonsai
                .file_changes()
                .filter_map(|(_, change)| change.simplify())
                .map(|change| change.content_id())
                .filter(|content_id| !stored_contents.contains(content_id))
                .collect::<HashSet<_>>(),
        )
        .map(|content_id| async move {
            let present = blobstore
                .is_present(ctx, &content_id.blobstore_key())
                .await?
                .fail_if_unsure()?;
            anyhow::Ok((!present).then_some(content_id))
        })
        .buffer_unordered(100)
        .try_filter_map(future::ok)
        .try_collect()
        .await
        .map_err(SnapshotUploadError::Internal)?;
        if !missing_contents.is_empty() {
            let missing_contents: Vec<String> =
                missing_contents.iter().map(ContentId::to_string).collect();
            return Err(invalid(anyhow!(
                "the contents {} of changed files are neither in the request nor stored",
                missing_contents.join(", ")
            )));
        }

        if let Some(trees) = unbuilt_trees
            && let Err(err) = self
                .build_and_store_augmented_manifests_for_uploaded_trees(trees, stage)
                .await
        {
            ctx.scuba().clone().log_with_msg(
                "Failed to build augmented Hg manifests for a snapshot",
                Some(format!("hg_cs_id: {hg_changeset_id}, err: {err:#}")),
            );
        }

        changesets_creation::save_changesets(ctx, repo, vec![bonsai.clone()])
            .await
            .map_err(SnapshotUploadError::Internal)?;

        if bubble_hg_mapping_enabled(repo.repo_identity().name()) {
            repo.bonsai_hg_mapping()
                .add(
                    ctx,
                    BonsaiHgMappingEntry {
                        hg_cs_id: hg_changeset_id,
                        bcs_id: bonsai.get_changeset_id(),
                    },
                )
                .await
                .map_err(mapping_error)?;
        }

        Ok(StoredSnapshot {
            hg_changeset: changeset,
            bonsai,
        })
    }
}

/// Stores a filenode and, for inline contents, its contents, after checking
/// its hash. Returns the id of its contents.
async fn store_filenode(
    ctx: &CoreContext,
    blobstore: &RepoBlobstore,
    filestore_config: FilestoreConfig,
    filenode: SnapshotFilenode,
) -> Result<ContentId, SnapshotUploadError> {
    let SnapshotFilenode {
        node_id,
        p1,
        p2,
        metadata,
        contents,
    } = filenode;
    let copy_from = File::extract_copied_from(&metadata).map_err(|err| {
        invalid(err.context(format!("filenode {node_id} has invalid copy metadata")))
    })?;
    // As in `upload/filenodes`, a copied filenode keeps its parent in p2.
    let (p1, p2) = match copy_from {
        Some(_) if p2.is_some() => {
            return Err(invalid(anyhow!(
                "copy metadata is not valid for merged filenode {node_id}"
            )));
        }
        Some(_) => (None, p1),
        None => (p1, p2),
    };
    let (content_id, contents) = match contents {
        SnapshotFileContents::Inline(bytes) => {
            let raw = Bytes::from([metadata.as_ref(), bytes.as_ref()].concat());
            // Without `metadata`, contents that start with a metadata header
            // are stored without it.
            let stored = File::new(raw.clone(), p1, p2).file_contents().into_bytes();
            (
                FileContents::content_id_for_bytes(&stored),
                UploadHgFileContents::RawBytes(raw, filestore_config),
            )
        }
        SnapshotFileContents::Uploaded(content_id) => {
            let size = filestore::get_metadata(blobstore, ctx, &FetchKey::Canonical(content_id))
                .await
                .map_err(SnapshotUploadError::Internal)?
                .ok_or_else(|| {
                    invalid(anyhow!(
                        "filenode {node_id} names contents {content_id} that are not stored"
                    ))
                })?
                .total_size;
            (
                content_id,
                UploadHgFileContents::ContentUploaded(ContentBlobMeta {
                    id: content_id,
                    size,
                    copy_from,
                }),
            )
        }
    };
    UploadHgFileEntry {
        upload_node_id: UploadHgNodeHash::Checked(node_id.into_nodehash()),
        contents,
        p1,
        p2,
    }
    .upload(ctx.clone(), blobstore.boxed(), None)
    .await
    .map_err(|err| match err.downcast_ref::<MononokeHgBlobError>() {
        Some(
            MononokeHgBlobError::InconsistentEntryHash(..)
            | MononokeHgBlobError::InconsistentEntryHashForPath(..),
        ) => invalid(err),
        _ => SnapshotUploadError::Internal(err),
    })?;
    Ok(content_id)
}

impl<R: MononokeRepo> HgRepoContext<R> {
    /// Builds and stores the snapshot's augmented manifests. A tree that the
    /// snapshot leaves out because an earlier snapshot in the same bubble
    /// sent it has an augmented manifest only if that snapshot built one,
    /// which before stage 2 is best effort. Such trees are built from their
    /// Hg trees in the bubble with the snapshot's: below a root the snapshot
    /// leaves out, before the build, and otherwise once the build cannot find
    /// a directory. Trees outside the bubble are never built here.
    async fn build_augmented_manifests(
        &self,
        root: HgManifestId,
        trees: Vec<HgManifestEnvelope>,
        stage: HgManifestRetirementStage,
    ) -> Result<(), SnapshotUploadError> {
        let ctx = self.ctx();
        let blobstore = self.repo().repo_blobstore();
        let root = root.into_nodehash();
        let trees = if root != NULL_HASH && !trees.iter().any(|tree| tree.node_id() == root) {
            let unbuilt = self
                .bubble_trees_without_augmented_manifests(&trees, vec![root])
                .await
                .map_err(SnapshotUploadError::Internal)?;
            if unbuilt.is_empty() {
                check_omitted_root(ctx, blobstore, root).await?;
            }
            trees.into_iter().chain(unbuilt).collect()
        } else {
            trees
        };
        let Err(err) = self
            .build_and_store_augmented_manifests_for_uploaded_trees(trees.clone(), stage)
            .await
        else {
            return Ok(());
        };
        let err = if matches!(
            build_failure(&err),
            Some(UploadTreeBuildError::MissingChild { .. })
        ) {
            let subdirectories = trees
                .iter()
                .map(subdirectories)
                .collect::<Result<Vec<_>, _>>()
                .map_err(SnapshotUploadError::Internal)?
                .concat();
            let unbuilt = self
                .bubble_trees_without_augmented_manifests(&trees, subdirectories)
                .await
                .map_err(SnapshotUploadError::Internal)?;
            if unbuilt.is_empty() {
                err
            } else {
                match self
                    .build_and_store_augmented_manifests_for_uploaded_trees(
                        trees.into_iter().chain(unbuilt).collect(),
                        stage,
                    )
                    .await
                {
                    Ok(_) => return Ok(()),
                    Err(err) => err,
                }
            }
        } else {
            err
        };
        let err = err.context("building the snapshot's augmented manifests failed");
        Err(build_error(ctx, blobstore, err).await)
    }

    /// The Hg trees of the bubble that have no augmented manifest, among
    /// `ids` and below them, leaving out `trees`.
    async fn bubble_trees_without_augmented_manifests(
        &self,
        trees: &[HgManifestEnvelope],
        ids: Vec<HgNodeHash>,
    ) -> Result<Vec<HgManifestEnvelope>, anyhow::Error> {
        // Reading the bubble's Hg trees, to build their augmented manifests.
        let ctx = &self.ctx().with_access_label(access_labels::SNAPSHOT_UPLOAD);
        let repo = self.repo();
        let blobstore = repo.repo_blobstore();
        let bubble_id = repo
            .repo_derived_data()
            .manager()
            .bubble_id()
            .context("snapshots are stored in a bubble")?;
        let bubble = self.ephemeral_store().open_bubble(ctx, bubble_id).await?;
        let prefix = repo.repo_identity().id().prefix();
        let mut seen: HashSet<HgNodeHash> = trees.iter().map(|tree| tree.node_id()).collect();
        let mut level = ids;
        let mut unbuilt = Vec::new();
        while !level.is_empty() {
            let new: Vec<HgNodeHash> = level.into_iter().filter(|id| seen.insert(*id)).collect();
            let found: Vec<HgManifestEnvelope> = stream::iter(new)
                .map(|id| unbuilt_bubble_tree(ctx, blobstore, &bubble, &prefix, id))
                .buffer_unordered(MAX_CONCURRENT_BUBBLE_TREE_CHECKS)
                .try_filter_map(future::ok)
                .try_collect()
                .await?;
            level = found
                .iter()
                .map(subdirectories)
                .collect::<Result<Vec<_>, _>>()?
                .concat();
            unbuilt.extend(found);
        }
        Ok(unbuilt)
    }
}

const MAX_CONCURRENT_BUBBLE_TREE_CHECKS: usize = 100;

/// The Hg tree `id` if it is in the bubble itself and has no augmented
/// manifest.
async fn unbuilt_bubble_tree(
    ctx: &CoreContext,
    blobstore: &RepoBlobstore,
    bubble: &Bubble,
    prefix: &str,
    id: HgNodeHash,
) -> Result<Option<HgManifestEnvelope>, anyhow::Error> {
    let hg_id = HgManifestId::new(id);
    if !bubble
        .contains(ctx, &format!("{prefix}{}", hg_id.blobstore_key()))
        .await?
        || matches!(
            blobstore
                .is_present(ctx, &HgAugmentedManifestId::new(id).blobstore_key())
                .await?,
            BlobstoreIsPresent::Present
        )
    {
        return Ok(None);
    }
    Ok(Some(fetch_manifest_envelope(ctx, blobstore, hg_id).await?))
}

/// A root the snapshot leaves out and that has no augmented manifest must at
/// least have an Hg tree; one stored nowhere is one the client should have
/// sent.
async fn check_omitted_root(
    ctx: &CoreContext,
    blobstore: &RepoBlobstore,
    root: HgNodeHash,
) -> Result<(), SnapshotUploadError> {
    let augmented = blobstore
        .is_present(ctx, &HgAugmentedManifestId::new(root).blobstore_key())
        .await
        .map_err(SnapshotUploadError::Internal)?;
    if matches!(augmented, BlobstoreIsPresent::Present) {
        return Ok(());
    }
    match blobstore
        .is_present(
            &ctx.with_access_label(access_labels::SNAPSHOT_UPLOAD),
            &HgManifestId::new(root).blobstore_key(),
        )
        .await
    {
        Ok(BlobstoreIsPresent::Absent) => Err(invalid(anyhow!(
            "the snapshot's root tree {root} is neither in the request nor stored"
        ))),
        Ok(_) => Ok(()),
        Err(err) => Err(SnapshotUploadError::Internal(err.context(format!(
            "checking whether the snapshot's root tree {root} is stored failed"
        )))),
    }
}

/// The error a failed build of augmented manifests for uploaded trees
/// reports, if it is one the build names.
fn build_failure(err: &anyhow::Error) -> Option<&UploadTreeBuildError> {
    err.chain()
        .find_map(|cause| cause.downcast_ref::<UploadTreeBuildError>())
}

/// Classifies a failure to write a snapshot's bonsai<->hg mapping row.
fn mapping_error(err: anyhow::Error) -> SnapshotUploadError {
    if let Some(EphemeralBlobstoreError::HgChangesetInAnotherBubble(_, bubble_id)) =
        err.downcast_ref()
    {
        return SnapshotUploadError::InAnotherBubble(*bubble_id);
    }
    match err.downcast_ref::<BonsaiHgMappingError>() {
        // The bonsai does not record everything in the hg commit, such as its
        // list of changed files, so two hg commits can have the same bonsai.
        Some(BonsaiHgMappingError::ConflictingEntries(stored, attempted))
            if stored.bcs_id == attempted.bcs_id =>
        {
            invalid(anyhow!(
                "the snapshot's bonsai {} is already stored as hg commit {}",
                stored.bcs_id,
                stored.hg_cs_id
            ))
        }
        _ => SnapshotUploadError::Internal(err),
    }
}

/// Classifies a failure to build the snapshot's augmented manifests. A
/// directory or content that is stored nowhere is one the client should have
/// sent. A directory with an Hg tree, such as a directory of a parent whose
/// augmented manifests are not derived, or content stored without its
/// metadata, is not the client's fault.
async fn build_error(
    ctx: &CoreContext,
    blobstore: &impl KeyedBlobstore,
    err: anyhow::Error,
) -> SnapshotUploadError {
    let missing_key = match build_failure(&err) {
        Some(UploadTreeBuildError::MissingChild { child, .. }) => {
            HgManifestId::new(*child).blobstore_key()
        }
        Some(UploadTreeBuildError::MissingContentMetadata { content_id }) => {
            content_id.blobstore_key()
        }
        None => return missing_blob_is_invalid(SnapshotUploadError::Internal(err)),
    };
    match blobstore
        .is_present(
            &ctx.with_access_label(access_labels::SNAPSHOT_UPLOAD),
            &missing_key,
        )
        .await
    {
        Ok(BlobstoreIsPresent::Absent) => {
            invalid(err.context(
                "the snapshot refers to an object that is neither in the request nor stored",
            ))
        }
        _ => SnapshotUploadError::Internal(err),
    }
}

/// The directories `envelope` names.
fn subdirectories(envelope: &HgManifestEnvelope) -> Result<Vec<HgNodeHash>, anyhow::Error> {
    Ok(HgBlobManifest::parse(envelope.clone())?
        .content()
        .files
        .values()
        .filter_map(|entry| match entry {
            Entry::Tree(id) => Some(id.into_nodehash()),
            Entry::Leaf(_) => None,
        })
        .collect())
}

/// A blob the snapshot needs that is not stored is taken to be one the client
/// should have sent, though a blob of ours that was lost reads the same.
fn missing_blob_is_invalid(err: SnapshotUploadError) -> SnapshotUploadError {
    match err {
        SnapshotUploadError::Internal(err) if is_missing_blob(&err) => {
            invalid(err.context(
                "the snapshot refers to an object that is neither in the request nor stored",
            ))
        }
        err => err,
    }
}

/// Whether `err` comes from loading a blob that is not stored.
fn is_missing_blob(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<LoadableError>(),
            Some(LoadableError::Missing(_))
        )
    })
}

/// Builds the snapshot bonsai for a snapshot hg commit, whose manifest is the
/// working copy including untracked files and excluding missing files.
///
/// The untracked and missing paths come from the commit's `snapshot` extra and
/// become untracked changes and untracked deletions. The hg extras, including
/// `snapshot`, are kept. The commit's trees and filenodes and the parents'
/// trees must be readable from `blobstore`: as augmented manifests when
/// `read_from_augmented` is set, and as Hg trees otherwise.
pub async fn snapshot_bonsai_from_hg(
    ctx: &CoreContext,
    blobstore: &RepoBlobstore,
    hg_cs: HgBlobChangeset,
    parent_manifests: Vec<HgManifestId>,
    bonsai_parents: Vec<ChangesetId>,
    read_from_augmented: bool,
) -> Result<BonsaiChangeset, SnapshotUploadError> {
    let state = snapshot_state(hg_cs.extra())
        .map_err(SnapshotUploadError::InvalidSnapshot)?
        .ok_or_else(|| {
            invalid(anyhow!(
                "not a snapshot: the hg commit has no snapshot extra"
            ))
        })?;
    // `create_bonsai_changeset_object` would fail on these with an internal
    // error.
    std::str::from_utf8(hg_cs.user())
        .map_err(|err| invalid(anyhow!(err).context("the author is not valid UTF-8")))?;
    if hg_cs.user().contains(&b'\n') {
        return Err(invalid(anyhow!("the author contains a newline")));
    }
    std::str::from_utf8(hg_cs.message())
        .map_err(|err| invalid(anyhow!(err).context("the message is not valid UTF-8")))?;
    for key in hg_cs.extra().keys() {
        std::str::from_utf8(key).map_err(|err| {
            invalid(anyhow!(err).context(format!("the extra key {key:?} is not valid UTF-8")))
        })?;
    }
    let manifest_id = hg_cs.manifestid();
    let mut bcs = create_bonsai_changeset_object(
        ctx,
        hg_cs,
        parent_manifests,
        bonsai_parents,
        Default::default(),
        blobstore,
        read_from_augmented,
    )
    .await
    .map_err(SnapshotUploadError::Internal)?
    .into_mut();

    let file_changes = &mut bcs.file_changes;
    let missing: HashSet<&NonRootMPath> = state.missing.iter().collect();
    for path in &state.untracked {
        if missing.contains(path) {
            return Err(invalid(anyhow!("{path} is both untracked and missing")));
        }
        let untracked = match file_changes.get(path) {
            Some(FileChange::Change(change)) if change.copy_from().is_none() => {
                FileChange::untracked(change.content_id(), change.file_type(), change.size())
            }
            _ => {
                return Err(invalid(anyhow!(
                    "untracked file {path} is not a new or changed file without copy information in the snapshot"
                )));
            }
        };
        file_changes.insert(path.clone(), untracked);
    }

    // A missing path with no change was added and then deleted from disk, so
    // it must be absent from the snapshot's manifest as well as the parents'.
    let mut added_then_missing = Vec::new();
    for path in state.missing {
        match file_changes.get(&path) {
            Some(FileChange::Deletion) => {
                file_changes.insert(path, FileChange::UntrackedDeletion);
            }
            None => added_then_missing.push(path),
            Some(_) => {
                return Err(invalid(anyhow!(
                    "missing file {path} is changed in the snapshot"
                )));
            }
        }
    }
    if !added_then_missing.is_empty() {
        // A directory at a missing path holds untracked files. Unchanged
        // directories are the parents', whose Hg trees may be gone at stage 2.
        let present = if !read_from_augmented {
            manifest_id
                .find_entries(ctx.clone(), blobstore.clone(), added_then_missing.clone())
                .try_filter_map(|(path, entry)| future::ok(entry.into_leaf().map(|_| path)))
                .try_next()
                .await
        } else if manifest_id.into_nodehash() == NULL_HASH {
            // The null manifest is empty and has no augmented manifest.
            Ok(None)
        } else {
            HgAugmentedManifestId::new(manifest_id.into_nodehash())
                .find_entries(ctx.clone(), blobstore.clone(), added_then_missing.clone())
                .try_filter_map(|(path, entry)| future::ok(entry.into_leaf().map(|_| path)))
                .try_next()
                .await
        }
        .map_err(SnapshotUploadError::Internal)?;
        if let Some(path) = present {
            return Err(invalid(anyhow!(
                "missing file {path} is present in the snapshot's manifest"
            )));
        }
        file_changes.extend(
            added_then_missing
                .into_iter()
                .map(|path| (path, FileChange::UntrackedDeletion)),
        );
    }

    bcs.is_snapshot = true;
    bcs.freeze().map_err(invalid)
}

fn invalid(err: anyhow::Error) -> SnapshotUploadError {
    SnapshotUploadError::InvalidSnapshot(err)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use anyhow::Result;
    use blobstore::BlobstoreEnumerableWithExpiry;
    use blobstore::KeyedBlobstore;
    use blobstore::Loadable;
    use bonsai_hg_mapping::BonsaiHgMappingRef;
    use bytes::Bytes;
    use commit_graph::CommitGraphRef;
    use derivation_queue_thrift::DerivationPriority;
    use ephemeral_blobstore::BubbleId;
    use ephemeral_blobstore::RepoEphemeralStoreRef;
    use fbinit::FacebookInit;
    use filestore::FilestoreConfigRef;
    use futures::FutureExt;
    use justknobs::test_helpers::JustKnobsInMemory;
    use justknobs::test_helpers::KnobVal;
    use justknobs::test_helpers::with_just_knobs_async;
    use manifest::Entry;
    use maplit::hashmap;
    use memblob::Memblob;
    use mercurial_derivation::DeriveHgChangeset;
    use mercurial_derivation::RootHgAugmentedManifestId;
    use mercurial_derivation::access_labels;
    use mercurial_types::HgAugmentedManifestId;
    use mercurial_types::HgBlobNode;
    use mercurial_types::HgFileEnvelopeMut;
    use mercurial_types::HgParents;
    use mercurial_types::blobs::ChangesetMetadata;
    use mercurial_types::blobs::ManifestContent;
    use mercurial_types::blobs::SNAPSHOT_METADATA_KEY;
    use mercurial_types::calculate_hg_node_id;
    use mercurial_types::hgmanifest_retirement::HGMANIFEST_RETIREMENT_STAGE;
    use mononoke_api::repo::Repo;
    use mononoke_api::repo::RepoContext;
    use mononoke_api::repo::RepoWithBubble;
    use mononoke_macros::mononoke;
    use mononoke_types::BlobstoreKey;
    use mononoke_types::BlobstoreValue;
    use mononoke_types::DateTime;
    use mononoke_types::FileContents;
    use repo_blobstore::RepoBlobstoreRef;
    use test_repo_factory::TestRepoFactory;
    use tests_utils::CreateCommitContext;
    use tests_utils::hg_manifest_reads::HgManifestWriteLabels;

    use super::*;
    use crate::RepoContextHgExt;

    const AUTHOR: &str = "Alice <alice@example.com>";
    const MESSAGE: &str = "snapshot";

    struct Fixture {
        ctx: CoreContext,
        repo: Repo,
        parent: ChangesetId,
        parent_hg: HgBlobChangeset,
        /// A commit of the working copy with untracked files added, whose hg
        /// manifest is the snapshot's manifest.
        working_copy: ChangesetId,
        snapshot_manifest: HgManifestId,
    }

    async fn fixture(fb: FacebookInit) -> Result<Fixture> {
        let ctx = CoreContext::test_mock(fb);
        let repo: Repo = test_repo_factory::build_empty(fb).await?;
        let parent = CreateCommitContext::new_root(&ctx, &repo)
            .add_file("modified", "old")
            .add_file("removed", "removed")
            .add_file("missing", "missing")
            .add_file("unchanged", "unchanged")
            .commit()
            .await?;
        let working_copy = CreateCommitContext::new(&ctx, &repo, vec![parent])
            .add_file("modified", "new")
            .add_file("added", "added")
            .add_file("untracked", "untracked contents")
            .delete_file("removed")
            .delete_file("missing")
            .commit()
            .await?;
        let parent_hg = load_hg_changeset(&ctx, &repo, parent).await?;
        let snapshot_manifest = load_hg_changeset(&ctx, &repo, working_copy)
            .await?
            .manifestid();
        Ok(Fixture {
            ctx,
            repo,
            parent,
            parent_hg,
            working_copy,
            snapshot_manifest,
        })
    }

    async fn load_hg_changeset(
        ctx: &CoreContext,
        repo: &Repo,
        cs_id: ChangesetId,
    ) -> Result<HgBlobChangeset> {
        Ok(repo
            .derive_hg_changeset(ctx, cs_id)
            .await?
            .load(ctx, repo.repo_blobstore())
            .await?)
    }

    fn snapshot_extra(untracked: &[&str], missing: &[&str]) -> Result<BTreeMap<Bytes, Bytes>> {
        let mut metadata = changeset_metadata(BTreeMap::new())?;
        metadata.record_snapshot_state(
            untracked
                .iter()
                .map(NonRootMPath::new)
                .collect::<Result<Vec<_>>>()?,
            missing
                .iter()
                .map(NonRootMPath::new)
                .collect::<Result<Vec<_>>>()?,
        )?;
        Ok(metadata.extra)
    }

    fn changeset_metadata(extra: BTreeMap<Bytes, Bytes>) -> Result<ChangesetMetadata> {
        Ok(ChangesetMetadata {
            user: AUTHOR.to_string(),
            time: DateTime::from_timestamp(1_700_000_000, 3600)?,
            extra,
            message: MESSAGE.to_string(),
        })
    }

    fn snapshot_hg_cs(fixture: &Fixture, extra: BTreeMap<Bytes, Bytes>) -> Result<HgBlobChangeset> {
        snapshot_hg_cs_with_metadata(fixture, changeset_metadata(extra)?)
    }

    fn snapshot_hg_cs_with_metadata(
        fixture: &Fixture,
        metadata: ChangesetMetadata,
    ) -> Result<HgBlobChangeset> {
        let files = ["added", "missing", "modified", "removed", "untracked"]
            .iter()
            .map(NonRootMPath::new)
            .collect::<Result<Vec<_>>>()?;
        HgBlobChangeset::new(HgChangesetContent::new_from_parts(
            HgParents::new(
                Some(fixture.parent_hg.get_changeset_id().into_nodehash()),
                None,
            ),
            fixture.snapshot_manifest,
            metadata,
            files,
        ))
    }

    async fn convert(
        fixture: &Fixture,
        hg_cs: HgBlobChangeset,
    ) -> Result<BonsaiChangeset, SnapshotUploadError> {
        snapshot_bonsai_from_hg(
            &fixture.ctx,
            fixture.repo.repo_blobstore(),
            hg_cs,
            vec![fixture.parent_hg.manifestid()],
            vec![fixture.parent],
            false,
        )
        .await
    }

    fn assert_invalid<T: std::fmt::Debug>(result: Result<T, SnapshotUploadError>, expected: &str) {
        match result {
            Err(SnapshotUploadError::InvalidSnapshot(err)) => {
                let message = format!("{err:#}");
                assert!(
                    message.contains(expected),
                    "expected {expected:?} in {message:?}"
                );
            }
            other => panic!("expected an invalid snapshot error, got {other:?}"),
        }
    }

    #[mononoke::fbinit_test]
    async fn test_snapshot_bonsai_from_hg(fb: FacebookInit) -> Result<()> {
        let fixture = fixture(fb).await?;
        let extra = snapshot_extra(&["untracked"], &["missing", "added_then_missing"])?;
        let hg_cs = snapshot_hg_cs(&fixture, extra.clone())?;

        let bcs = convert(&fixture, hg_cs.clone()).await?;

        let working_copy = fixture
            .working_copy
            .load(&fixture.ctx, fixture.repo.repo_blobstore())
            .await?;
        let working_copy_changes = working_copy.file_changes_map();
        let changes = bcs.file_changes_map();
        let change = |path: &str| -> Result<Option<&FileChange>> {
            Ok(changes.get(&NonRootMPath::new(path)?))
        };
        let working_copy_change = |path: &str| -> Result<Option<&FileChange>> {
            Ok(working_copy_changes.get(&NonRootMPath::new(path)?))
        };

        assert!(matches!(change("modified")?, Some(FileChange::Change(_))));
        assert_eq!(change("modified")?, working_copy_change("modified")?);
        assert!(matches!(change("added")?, Some(FileChange::Change(_))));
        assert_eq!(change("added")?, working_copy_change("added")?);
        assert_eq!(change("removed")?, Some(&FileChange::Deletion));
        let untracked = working_copy_change("untracked")?
            .and_then(FileChange::simplify)
            .ok_or_else(|| anyhow!("untracked has no contents in the working copy"))?;
        assert_eq!(
            change("untracked")?,
            Some(&FileChange::untracked(
                untracked.content_id(),
                untracked.file_type(),
                "untracked contents".len() as u64,
            ))
        );
        assert_eq!(change("missing")?, Some(&FileChange::UntrackedDeletion));
        assert_eq!(
            change("added_then_missing")?,
            Some(&FileChange::UntrackedDeletion)
        );
        assert_eq!(change("unchanged")?, None);
        assert_eq!(changes.len(), 6);

        assert!(bcs.is_snapshot());
        let expected_extra = extra
            .iter()
            .map(|(key, value)| Ok((std::str::from_utf8(key)?, value.as_ref())))
            .collect::<Result<Vec<(&str, &[u8])>, std::str::Utf8Error>>()?;
        assert_eq!(bcs.hg_extra().collect::<Vec<_>>(), expected_extra);
        assert_eq!(bcs.message(), MESSAGE);
        assert_eq!(bcs.author(), AUTHOR);
        assert_eq!(bcs.author_date(), hg_cs.time());
        assert_eq!(bcs.parents().collect::<Vec<_>>(), vec![fixture.parent]);
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn test_snapshot_bonsai_from_hg_without_extra(fb: FacebookInit) -> Result<()> {
        let fixture = fixture(fb).await?;
        let hg_cs = snapshot_hg_cs(&fixture, BTreeMap::new())?;
        assert_invalid(convert(&fixture, hg_cs).await, "not a snapshot");
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn test_snapshot_bonsai_from_hg_bad_extra(fb: FacebookInit) -> Result<()> {
        let fixture = fixture(fb).await?;
        for (value, expected) in [
            ("not json", "Failed to parse snapshot state"),
            (
                r#"{"v":2,"untracked":[],"missing":[]}"#,
                "Unsupported version of snapshot state: 2",
            ),
        ] {
            let extra = BTreeMap::from([(
                Bytes::from_static(SNAPSHOT_METADATA_KEY),
                Bytes::from_static(value.as_bytes()),
            )]);
            let hg_cs = snapshot_hg_cs(&fixture, extra)?;
            assert_invalid(convert(&fixture, hg_cs).await, expected);
        }
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn test_snapshot_bonsai_from_hg_untracked_not_in_manifest(
        fb: FacebookInit,
    ) -> Result<()> {
        let fixture = fixture(fb).await?;
        let hg_cs = snapshot_hg_cs(&fixture, snapshot_extra(&["not_on_disk"], &[])?)?;
        assert_invalid(convert(&fixture, hg_cs).await, "not_on_disk");
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn test_snapshot_bonsai_from_hg_missing_in_manifest(fb: FacebookInit) -> Result<()> {
        let fixture = fixture(fb).await?;
        let hg_cs = snapshot_hg_cs(&fixture, snapshot_extra(&[], &["unchanged"])?)?;
        assert_invalid(convert(&fixture, hg_cs).await, "unchanged");
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn test_snapshot_bonsai_from_hg_missing_with_change(fb: FacebookInit) -> Result<()> {
        let fixture = fixture(fb).await?;
        let hg_cs = snapshot_hg_cs(&fixture, snapshot_extra(&[], &["modified"])?)?;
        assert_invalid(convert(&fixture, hg_cs).await, "modified");
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn test_snapshot_bonsai_from_hg_untracked_and_missing(fb: FacebookInit) -> Result<()> {
        let fixture = fixture(fb).await?;
        let hg_cs = snapshot_hg_cs(&fixture, snapshot_extra(&["untracked"], &["untracked"])?)?;
        assert_invalid(
            convert(&fixture, hg_cs).await,
            "untracked is both untracked and missing",
        );
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn test_snapshot_bonsai_from_hg_directory_at_missing_path(
        fb: FacebookInit,
    ) -> Result<()> {
        let fixture = fixture(fb).await?;
        // `sl add x; rm x; mkdir x; echo y > x/y` leaves `x` missing and
        // `x/y` untracked.
        let working_copy =
            CreateCommitContext::new(&fixture.ctx, &fixture.repo, vec![fixture.parent])
                .add_file("x/y", "y")
                .commit()
                .await?;
        let snapshot_manifest = load_hg_changeset(&fixture.ctx, &fixture.repo, working_copy)
            .await?
            .manifestid();
        let fixture = Fixture {
            working_copy,
            snapshot_manifest,
            ..fixture
        };
        let hg_cs = snapshot_hg_cs(&fixture, snapshot_extra(&["x/y"], &["x"])?)?;

        let bcs = convert(&fixture, hg_cs).await?;

        let working_copy = fixture
            .working_copy
            .load(&fixture.ctx, fixture.repo.repo_blobstore())
            .await?;
        let untracked = working_copy
            .file_changes_map()
            .get(&NonRootMPath::new("x/y")?)
            .and_then(FileChange::simplify)
            .ok_or_else(|| anyhow!("x/y has no contents in the working copy"))?;
        let changes = bcs.file_changes_map();
        assert_eq!(
            changes.get(&NonRootMPath::new("x")?),
            Some(&FileChange::UntrackedDeletion)
        );
        assert_eq!(
            changes.get(&NonRootMPath::new("x/y")?),
            Some(&FileChange::untracked(
                untracked.content_id(),
                untracked.file_type(),
                "y".len() as u64,
            ))
        );
        assert_eq!(changes.len(), 2);
        assert!(bcs.is_snapshot());
        Ok(())
    }

    /// A bubble and a parent commit in permanent storage, for storing
    /// snapshots.
    struct StoreFixture {
        ctx: CoreContext,
        /// The permanent repo.
        repo: Repo,
        /// Opened in the bubble.
        hg: HgRepoContext<Repo>,
        bubble_id: BubbleId,
        parent: ChangesetId,
        parent_hg: HgBlobChangeset,
        parent_root: ManifestContent,
    }

    async fn store_fixture(fb: FacebookInit) -> Result<StoreFixture> {
        store_fixture_on(
            fb,
            Arc::new(Memblob::default()),
            Arc::new(Memblob::default()),
        )
        .await
    }

    /// `store_fixture` with `blobstore` as the permanent repo's storage and
    /// `bubbles` as the bubbles' storage.
    async fn store_fixture_on(
        fb: FacebookInit,
        blobstore: Arc<Memblob>,
        bubbles: Arc<dyn BlobstoreEnumerableWithExpiry>,
    ) -> Result<StoreFixture> {
        let ctx = CoreContext::test_mock(fb);
        let repo: Repo = TestRepoFactory::new(fb)?
            .with_blobstore(blobstore)
            .with_ephemeral_blobstore(bubbles)
            .build()
            .await?;
        let parent = CreateCommitContext::new_root(&ctx, &repo)
            .add_file("kept/x", "x")
            .add_file("missing", "missing")
            .add_file("modified", "old")
            .add_file("removed", "removed")
            .add_file("unchanged", "unchanged")
            .commit()
            .await?;
        let parent_hg = load_hg_changeset(&ctx, &repo, parent).await?;
        let parent_root = parent_hg
            .manifestid()
            .load(&ctx, repo.repo_blobstore())
            .await?
            .content()
            .clone();
        let bubble = repo
            .repo_ephemeral_store()
            .create_bubble(&ctx, None, vec![])
            .await?;
        let bubble_id = bubble.bubble_id();
        let hg = RepoContext::new_test(ctx.clone(), Arc::new(repo.with_bubble(bubble)))
            .await?
            .hg();
        Ok(StoreFixture {
            ctx,
            repo,
            hg,
            bubble_id,
            parent,
            parent_hg,
            parent_root,
        })
    }

    type TreeEntry = Entry<HgManifestId, HgFileNodeId>;

    impl StoreFixture {
        /// The parent commit's root entry `name`.
        fn parent_entry<'a>(&self, name: &'a str) -> Result<(&'a str, TreeEntry)> {
            let entry = self
                .parent_root
                .files
                .get(&mononoke_types::MPathElement::new_from_slice(
                    name.as_bytes(),
                )?)
                .ok_or_else(|| anyhow!("{name} is not in the parent"))?;
            Ok((name, entry.clone().map_leaf(|(_, filenode)| filenode)))
        }

        /// The parent's root entries for `names`.
        fn parent_entries<'a>(&self, names: &[&'a str]) -> Result<Vec<(&'a str, TreeEntry)>> {
            names.iter().map(|name| self.parent_entry(name)).collect()
        }

        fn parent_filenode(&self, name: &str) -> Result<HgFileNodeId> {
            match self.parent_entry(name)?.1 {
                Entry::Leaf(filenode) => Ok(filenode),
                Entry::Tree(_) => Err(anyhow!("{name} is a tree in the parent")),
            }
        }

        fn upload(
            &self,
            root: &SnapshotTree,
            trees: Vec<SnapshotTree>,
            filenodes: Vec<SnapshotFilenode>,
            untracked: &[&str],
            missing: &[&str],
        ) -> Result<SnapshotUpload> {
            let changeset = HgChangesetContent::new_from_parts(
                HgParents::new(
                    Some(self.parent_hg.get_changeset_id().into_nodehash()),
                    None,
                ),
                HgManifestId::new(root.node_id),
                changeset_metadata(snapshot_extra(untracked, missing)?)?,
                vec![],
            );
            Ok(SnapshotUpload {
                hg_changeset_id: changeset.compute_hash()?,
                changeset,
                trees,
                filenodes,
            })
        }

        async fn store(
            &self,
            upload: SnapshotUpload,
        ) -> Result<StoredSnapshot, SnapshotUploadError> {
            self.hg.store_snapshot(upload).await
        }

        async fn is_present(&self, blobstore: &RepoBlobstore, key: &str) -> Result<bool> {
            Ok(blobstore
                .is_present(&self.ctx, key)
                .await?
                .assume_not_found_if_unsure())
        }

        async fn in_bubble(&self, key: &str) -> Result<bool> {
            self.is_present(self.hg.repo().repo_blobstore(), key).await
        }

        async fn in_permanent_storage(&self, key: &str) -> Result<bool> {
            self.is_present(self.repo.repo_blobstore(), key).await
        }

        /// No commit is stored in the bubble, so nothing refers to what a
        /// rejected request stored.
        async fn assert_no_commit(&self) -> Result<()> {
            assert_eq!(
                self.repo
                    .repo_ephemeral_store()
                    .changesets_from_bubble(&self.ctx, &self.bubble_id)
                    .await?,
                vec![],
                "no commit is stored in the bubble"
            );
            Ok(())
        }

        async fn assert_nothing_stored(&self) -> Result<()> {
            assert_eq!(
                self.repo
                    .repo_ephemeral_store()
                    .keys_in_bubble(&self.ctx, self.bubble_id, None, 100)
                    .await?,
                Vec::<String>::new(),
                "no blob is stored in the bubble"
            );
            self.assert_no_commit().await
        }
    }

    /// A tree with sorted `entries`, whose leaves are regular files.
    fn tree(entries: Vec<(&str, TreeEntry)>, p1: Option<HgManifestId>) -> SnapshotTree {
        let mut entries = entries;
        entries.sort_by(|(a, _), (b, _)| a.as_bytes().cmp(b.as_bytes()));
        let data: String = entries
            .into_iter()
            .map(|(name, entry)| match entry {
                Entry::Tree(id) => format!("{name}\0{}t\n", id.into_nodehash()),
                Entry::Leaf(id) => format!("{name}\0{}\n", id.into_nodehash()),
            })
            .collect();
        let data = Bytes::from(data);
        let p1 = p1.map(HgManifestId::into_nodehash);
        SnapshotTree {
            node_id: calculate_hg_node_id(&data, &HgParents::new(p1, None)),
            p1,
            p2: None,
            data,
        }
    }

    fn tree_entry(tree: &SnapshotTree) -> TreeEntry {
        Entry::Tree(HgManifestId::new(tree.node_id))
    }

    fn filenode_entry(filenode: &SnapshotFilenode) -> TreeEntry {
        Entry::Leaf(filenode.node_id)
    }

    fn filenode_id(contents: &[u8], p1: Option<HgFileNodeId>) -> HgFileNodeId {
        HgFileNodeId::new(
            HgBlobNode::new(
                Bytes::copy_from_slice(contents),
                p1.map(HgFileNodeId::into_nodehash),
                None,
            )
            .nodeid(),
        )
    }

    /// A filenode without metadata whose contents are in the request.
    fn inline_filenode(contents: &'static str, p1: Option<HgFileNodeId>) -> SnapshotFilenode {
        SnapshotFilenode {
            node_id: filenode_id(contents.as_bytes(), p1),
            p1,
            p2: None,
            metadata: Bytes::new(),
            contents: SnapshotFileContents::Inline(Bytes::from_static(contents.as_bytes())),
        }
    }

    /// A filenode without metadata whose contents are named by content id.
    fn uploaded_filenode(contents: &'static str) -> SnapshotFilenode {
        let content_id =
            FileContents::content_id_for_bytes(&Bytes::from_static(contents.as_bytes()));
        SnapshotFilenode {
            node_id: filenode_id(contents.as_bytes(), None),
            p1: None,
            p2: None,
            metadata: Bytes::new(),
            contents: SnapshotFileContents::Uploaded(content_id),
        }
    }

    /// The keys of every object in the request.
    fn request_keys(upload: &SnapshotUpload) -> Vec<String> {
        let changeset = upload.hg_changeset_id.blobstore_key();
        let trees = upload
            .trees
            .iter()
            .map(|tree| HgManifestId::new(tree.node_id).blobstore_key());
        let filenodes = upload
            .filenodes
            .iter()
            .map(|filenode| filenode.node_id.blobstore_key());
        let contents = upload
            .filenodes
            .iter()
            .filter_map(|filenode| match &filenode.contents {
                SnapshotFileContents::Inline(bytes) => {
                    Some(FileContents::content_id_for_bytes(bytes).blobstore_key())
                }
                SnapshotFileContents::Uploaded(_) => None,
            });
        std::iter::once(changeset)
            .chain(trees)
            .chain(filenodes)
            .chain(contents)
            .collect()
    }

    /// The first snapshot: `modified` changed, `new/untracked` untracked,
    /// `removed` removed and `missing` missing.
    struct FirstSnapshot {
        upload: SnapshotUpload,
        root: SnapshotTree,
        modified: SnapshotFilenode,
        new: SnapshotTree,
    }

    fn first_snapshot(fixture: &StoreFixture) -> Result<FirstSnapshot> {
        first_snapshot_with_missing(fixture, &["missing"])
    }

    /// The first snapshot, with `missing` as its missing paths.
    fn first_snapshot_with_missing(
        fixture: &StoreFixture,
        missing: &[&str],
    ) -> Result<FirstSnapshot> {
        let modified = inline_filenode("new", Some(fixture.parent_filenode("modified")?));
        let untracked = inline_filenode("untracked contents", None);
        let new = tree(vec![("untracked", filenode_entry(&untracked))], None);
        let mut entries = fixture.parent_entries(&["kept", "unchanged"])?;
        entries.extend([
            ("modified", filenode_entry(&modified)),
            ("new", tree_entry(&new)),
        ]);
        let root = tree(entries, Some(fixture.parent_hg.manifestid()));
        let upload = fixture.upload(
            &root,
            vec![root.clone(), new.clone()],
            vec![modified.clone(), untracked],
            &["new/untracked"],
            missing,
        )?;
        Ok(FirstSnapshot {
            upload,
            root,
            modified,
            new,
        })
    }

    async fn with_snapshot_knobs(
        bubble_hg_mapping: bool,
        test: impl Future<Output = Result<()>> + Send + 'static,
    ) -> Result<()> {
        with_just_knobs_async(
            JustKnobsInMemory::new(hashmap! {
                "scm/mononoke:enable_bubble_hg_mapping".to_string() => KnobVal::Bool(bubble_hg_mapping),
                "scm/mononoke:store_augmented_manifests_at_tree_upload".to_string() => KnobVal::Bool(true),
            }),
            test.boxed(),
        )
        .await
    }

    async fn assert_store_snapshot(fb: FacebookInit) -> Result<()> {
        let fixture = store_fixture(fb).await?;
        let first = first_snapshot(&fixture)?;

        let stored = fixture.store(first.upload.clone()).await?;

        assert_eq!(
            stored.hg_changeset.get_changeset_id(),
            first.upload.hg_changeset_id
        );
        for key in request_keys(&first.upload) {
            assert!(fixture.in_bubble(&key).await?, "{key} is in the bubble");
            assert!(
                !fixture.in_permanent_storage(&key).await?,
                "{key} is not in permanent storage"
            );
        }
        let hg_cs = stored
            .hg_changeset
            .get_changeset_id()
            .load(&fixture.ctx, fixture.hg.repo().repo_blobstore())
            .await?;
        assert_eq!(hg_cs.manifestid(), stored.hg_changeset.manifestid());
        assert_eq!(
            hg_cs.manifestid(),
            HgManifestId::new(first.upload.trees[0].node_id)
        );
        // `assert_nothing_stored` relies on the bubble listing its blobs.
        assert!(
            !fixture
                .repo
                .repo_ephemeral_store()
                .keys_in_bubble(&fixture.ctx, fixture.bubble_id, None, 100)
                .await?
                .is_empty()
        );

        let bcs_id = stored.bonsai.get_changeset_id();
        assert!(
            fixture
                .hg
                .repo()
                .commit_graph()
                .exists(&fixture.ctx, bcs_id)
                .await?
        );
        assert!(
            !fixture
                .repo
                .commit_graph()
                .exists(&fixture.ctx, bcs_id)
                .await?
        );
        assert_eq!(
            fixture
                .repo
                .repo_ephemeral_store()
                .changesets_from_bubble(&fixture.ctx, &fixture.bubble_id)
                .await?,
            vec![bcs_id]
        );
        let bcs = bcs_id
            .load(&fixture.ctx, fixture.hg.repo().repo_blobstore())
            .await?;
        assert_eq!(bcs, stored.bonsai);
        assert!(bcs.is_snapshot());
        let changes = bcs.file_changes_map();
        let change = |path: &str| -> Result<Option<&FileChange>> {
            Ok(changes.get(&NonRootMPath::new(path)?))
        };
        let new_content = FileContents::content_id_for_bytes(&Bytes::from_static(b"new"));
        assert!(
            matches!(change("modified")?, Some(FileChange::Change(tc)) if tc.content_id() == new_content)
        );
        let untracked_content =
            FileContents::content_id_for_bytes(&Bytes::from_static(b"untracked contents"));
        assert!(
            matches!(change("new/untracked")?, Some(FileChange::UntrackedChange(bc)) if bc.content_id() == untracked_content)
        );
        assert_eq!(change("removed")?, Some(&FileChange::Deletion));
        assert_eq!(change("missing")?, Some(&FileChange::UntrackedDeletion));
        assert_eq!(changes.len(), 4);
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn test_store_snapshot(fb: FacebookInit) -> Result<()> {
        with_snapshot_knobs(true, assert_store_snapshot(fb)).await
    }

    async fn assert_store_snapshot_reusing_bubble_objects(fb: FacebookInit) -> Result<()> {
        let fixture = store_fixture(fb).await?;
        let first = first_snapshot(&fixture)?;
        fixture.store(first.upload.clone()).await?;
        let upload = reusing_snapshot(&fixture, &first)?;

        let stored = fixture.store(upload).await?;

        let changes = stored.bonsai.file_changes_map();
        assert!(matches!(
            changes.get(&NonRootMPath::new("another")?),
            Some(FileChange::UntrackedChange(_))
        ));
        assert!(matches!(
            changes.get(&NonRootMPath::new("modified")?),
            Some(FileChange::Change(_))
        ));
        assert_eq!(changes.len(), 5);
        Ok(())
    }

    /// A snapshot that refers to the first snapshot's `modified` filenode and
    /// `new` tree without sending them.
    fn reusing_snapshot(fixture: &StoreFixture, first: &FirstSnapshot) -> Result<SnapshotUpload> {
        let another = inline_filenode("another", None);
        let mut entries = fixture.parent_entries(&["kept", "unchanged"])?;
        entries.extend([
            ("another", filenode_entry(&another)),
            ("modified", filenode_entry(&first.modified)),
            ("new", tree_entry(&first.new)),
        ]);
        let root = tree(entries, Some(fixture.parent_hg.manifestid()));
        fixture.upload(
            &root,
            vec![root.clone()],
            vec![another],
            &["another", "new/untracked"],
            &["missing"],
        )
    }

    #[mononoke::fbinit_test]
    async fn test_store_snapshot_reusing_bubble_objects(fb: FacebookInit) -> Result<()> {
        with_snapshot_knobs(true, assert_store_snapshot_reusing_bubble_objects(fb)).await
    }

    async fn assert_store_snapshot_missing_reference(fb: FacebookInit) -> Result<()> {
        let fixture = store_fixture(fb).await?;
        // Neither is in the request or stored.
        let ghost_filenode = inline_filenode("ghost", None);
        let ghost_tree = tree(vec![("x", filenode_entry(&ghost_filenode))], None);
        for (name, entry, key) in [
            (
                "ghost",
                filenode_entry(&ghost_filenode),
                ghost_filenode.node_id.blobstore_key(),
            ),
            (
                "ghost_dir",
                tree_entry(&ghost_tree),
                HgManifestId::new(ghost_tree.node_id).blobstore_key(),
            ),
        ] {
            let mut entries =
                fixture.parent_entries(&["kept", "missing", "modified", "removed", "unchanged"])?;
            entries.push((name, entry));
            let root = tree(entries, Some(fixture.parent_hg.manifestid()));
            let upload = fixture.upload(&root, vec![root.clone()], vec![], &[], &[])?;

            assert_invalid(fixture.store(upload).await, &key);
        }
        fixture.assert_no_commit().await
    }

    #[mononoke::fbinit_test]
    async fn test_store_snapshot_missing_reference(fb: FacebookInit) -> Result<()> {
        with_snapshot_knobs(true, assert_store_snapshot_missing_reference(fb)).await
    }

    /// A snapshot that only adds the untracked file `uploaded`.
    fn uploaded_snapshot(
        fixture: &StoreFixture,
        uploaded: &SnapshotFilenode,
    ) -> Result<SnapshotUpload> {
        let mut entries =
            fixture.parent_entries(&["kept", "missing", "modified", "removed", "unchanged"])?;
        entries.push(("uploaded", filenode_entry(uploaded)));
        let root = tree(entries, Some(fixture.parent_hg.manifestid()));
        fixture.upload(
            &root,
            vec![root.clone()],
            vec![uploaded.clone()],
            &["uploaded"],
            &[],
        )
    }

    async fn assert_store_snapshot_uploaded_contents(fb: FacebookInit) -> Result<()> {
        let fixture = store_fixture(fb).await?;
        let ((content_id, _), store_contents) = filestore::store_bytes(
            fixture.hg.repo().repo_blobstore(),
            *fixture.hg.repo().filestore_config(),
            &fixture.ctx,
            Bytes::from_static(b"uploaded contents"),
        );
        store_contents.await?;
        let uploaded = uploaded_filenode("uploaded contents");
        let upload = uploaded_snapshot(&fixture, &uploaded)?;

        let stored = fixture.store(upload).await?;

        assert!(matches!(
            stored.bonsai.file_changes_map().get(&NonRootMPath::new("uploaded")?),
            Some(FileChange::UntrackedChange(bc)) if bc.content_id() == content_id
        ));
        assert!(fixture.in_bubble(&uploaded.node_id.blobstore_key()).await?);
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn test_store_snapshot_uploaded_contents(fb: FacebookInit) -> Result<()> {
        with_snapshot_knobs(true, assert_store_snapshot_uploaded_contents(fb)).await
    }

    async fn assert_store_snapshot_missing_uploaded_contents(fb: FacebookInit) -> Result<()> {
        let fixture = store_fixture(fb).await?;
        let uploaded = uploaded_filenode("never uploaded");
        let upload = uploaded_snapshot(&fixture, &uploaded)?;
        let content_id = FileContents::content_id_for_bytes(&Bytes::from_static(b"never uploaded"));

        assert_invalid(
            fixture.store(upload).await,
            &format!("contents {content_id} that are not stored"),
        );
        fixture.assert_no_commit().await
    }

    #[mononoke::fbinit_test]
    async fn test_store_snapshot_missing_uploaded_contents(fb: FacebookInit) -> Result<()> {
        with_snapshot_knobs(true, assert_store_snapshot_missing_uploaded_contents(fb)).await
    }

    async fn assert_store_snapshot_wrong_filenode_hash(fb: FacebookInit) -> Result<()> {
        let fixture = store_fixture(fb).await?;
        let tampered = SnapshotFilenode {
            contents: SnapshotFileContents::Inline(Bytes::from_static(b"tampered")),
            ..inline_filenode("added", None)
        };
        let upload = added_snapshot(&fixture, &tampered)?;

        assert_invalid(
            fixture.store(upload).await,
            "Inconsistent node hash for entry",
        );
        // The contents may be stored before the filenode's hash is checked.
        fixture.assert_no_commit().await
    }

    #[mononoke::fbinit_test]
    async fn test_store_snapshot_wrong_filenode_hash(fb: FacebookInit) -> Result<()> {
        with_snapshot_knobs(true, assert_store_snapshot_wrong_filenode_hash(fb)).await
    }

    async fn assert_store_snapshot_wrong_changeset_id(fb: FacebookInit) -> Result<()> {
        let fixture = store_fixture(fb).await?;
        let upload = SnapshotUpload {
            hg_changeset_id: fixture.parent_hg.get_changeset_id(),
            ..first_snapshot(&fixture)?.upload
        };

        assert_invalid(fixture.store(upload).await, "hg changeset id");
        fixture.assert_nothing_stored().await
    }

    #[mononoke::fbinit_test]
    async fn test_store_snapshot_wrong_changeset_id(fb: FacebookInit) -> Result<()> {
        with_snapshot_knobs(true, assert_store_snapshot_wrong_changeset_id(fb)).await
    }

    async fn assert_store_snapshot_wrong_tree_hash(fb: FacebookInit) -> Result<()> {
        let fixture = store_fixture(fb).await?;
        let mut upload = first_snapshot(&fixture)?.upload;
        upload.trees[1].data = Bytes::from_static(b"tampered");

        assert_invalid(
            fixture.store(upload).await,
            "Inconsistent node hash for entry",
        );
        fixture.assert_nothing_stored().await
    }

    #[mononoke::fbinit_test]
    async fn test_store_snapshot_wrong_tree_hash(fb: FacebookInit) -> Result<()> {
        with_snapshot_knobs(true, assert_store_snapshot_wrong_tree_hash(fb)).await
    }

    async fn assert_store_snapshot_missing_parent(fb: FacebookInit) -> Result<()> {
        let fixture = store_fixture(fb).await?;
        let ghost_parent = HgChangesetId::new(calculate_hg_node_id(
            b"never stored",
            &HgParents::new(None, None),
        ));
        let first = first_snapshot(&fixture)?;
        let changeset = HgChangesetContent::new_from_parts(
            HgParents::new(Some(ghost_parent.into_nodehash()), None),
            HgManifestId::new(first.upload.trees[0].node_id),
            changeset_metadata(snapshot_extra(&[], &[])?)?,
            vec![],
        );
        let upload = SnapshotUpload {
            hg_changeset_id: changeset.compute_hash()?,
            changeset,
            ..first.upload
        };

        assert_invalid(
            fixture.store(upload).await,
            &format!("the parent commit {ghost_parent} is not stored"),
        );
        fixture.assert_nothing_stored().await
    }

    #[mononoke::fbinit_test]
    async fn test_store_snapshot_missing_parent(fb: FacebookInit) -> Result<()> {
        with_snapshot_knobs(true, assert_store_snapshot_missing_parent(fb)).await
    }

    async fn assert_store_snapshot_mapping_row(fb: FacebookInit, enabled: bool) -> Result<()> {
        let fixture = store_fixture(fb).await?;

        let stored = fixture.store(first_snapshot(&fixture)?.upload).await?;

        let bubble = fixture
            .repo
            .repo_ephemeral_store()
            .bubble_from_hg_changeset(&fixture.ctx, stored.hg_changeset.get_changeset_id())
            .await?;
        if enabled {
            assert_eq!(bubble, Some(fixture.bubble_id));
            let bonsai = fixture
                .hg
                .repo()
                .bonsai_hg_mapping()
                .get_bonsai_from_hg(&fixture.ctx, stored.hg_changeset.get_changeset_id())
                .await?;
            assert_eq!(bonsai, Some(stored.bonsai.get_changeset_id()));
        } else {
            assert_eq!(bubble, None, "no mapping row with the knob off");
        }
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn test_store_snapshot_mapping_row(fb: FacebookInit) -> Result<()> {
        for enabled in [true, false] {
            with_snapshot_knobs(enabled, assert_store_snapshot_mapping_row(fb, enabled)).await?;
        }
        Ok(())
    }

    async fn assert_store_snapshot_outside_bubble(fb: FacebookInit) -> Result<()> {
        let fixture = store_fixture(fb).await?;
        let upload = first_snapshot(&fixture)?.upload;
        let permanent = RepoContext::new_test(fixture.ctx.clone(), Arc::new(fixture.repo.clone()))
            .await?
            .hg();

        match permanent.store_snapshot(upload).await {
            Err(SnapshotUploadError::Internal(err)) => {
                assert!(format!("{err:#}").contains("bubble"), "{err:#}")
            }
            other => panic!("expected an internal error, got {other:?}"),
        }
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn test_store_snapshot_outside_bubble(fb: FacebookInit) -> Result<()> {
        with_snapshot_knobs(true, assert_store_snapshot_outside_bubble(fb)).await
    }

    /// A snapshot that only adds `added`, whose filenode is `added_filenode`.
    fn added_snapshot(
        fixture: &StoreFixture,
        added_filenode: &SnapshotFilenode,
    ) -> Result<SnapshotUpload> {
        let mut entries =
            fixture.parent_entries(&["kept", "missing", "modified", "removed", "unchanged"])?;
        entries.push(("added", filenode_entry(added_filenode)));
        let root = tree(entries, Some(fixture.parent_hg.manifestid()));
        fixture.upload(
            &root,
            vec![root.clone()],
            vec![added_filenode.clone()],
            &[],
            &[],
        )
    }

    /// Stores in the bubble what a request that failed while writing its
    /// objects can leave there: a filenode without its contents `content_id`.
    async fn put_filenode_without_contents(
        fixture: &StoreFixture,
        content_id: ContentId,
    ) -> Result<HgFileNodeId> {
        let orphan = HgFileEnvelopeMut {
            node_id: filenode_id(b"orphan", None),
            p1: None,
            p2: None,
            content_id,
            content_size: 6,
            metadata: Bytes::new(),
        };
        fixture
            .hg
            .repo()
            .repo_blobstore()
            .put(
                &fixture.ctx,
                orphan.node_id.blobstore_key(),
                orphan.clone().freeze().into_blob().into(),
            )
            .await?;
        Ok(orphan.node_id)
    }

    async fn assert_store_snapshot_missing_contents_of_left_out_filenode(
        fb: FacebookInit,
    ) -> Result<()> {
        let fixture = store_fixture(fb).await?;
        let content_id = FileContents::content_id_for_bytes(&Bytes::from_static(b"orphan"));
        let orphan = put_filenode_without_contents(&fixture, content_id).await?;
        let mut entries =
            fixture.parent_entries(&["kept", "missing", "modified", "removed", "unchanged"])?;
        entries.push(("orphan", Entry::Leaf(orphan)));
        let root = tree(entries, Some(fixture.parent_hg.manifestid()));
        let upload = fixture.upload(&root, vec![root.clone()], vec![], &[], &[])?;

        assert_invalid(fixture.store(upload).await, &content_id.to_string());
        fixture.assert_no_commit().await
    }

    async fn assert_store_snapshot_inline_contents_with_metadata_header(
        fb: FacebookInit,
    ) -> Result<()> {
        let fixture = store_fixture(fb).await?;
        // Without separate metadata, hg reads a metadata header at the start
        // of the contents, so only `stripped` is stored.
        let raw: &'static [u8] = b"\x01\n\x01\nstripped";
        let header = SnapshotFilenode {
            node_id: filenode_id(raw, None),
            p1: None,
            p2: None,
            metadata: Bytes::new(),
            contents: SnapshotFileContents::Inline(Bytes::from_static(raw)),
        };
        let raw_content_id = FileContents::content_id_for_bytes(&Bytes::from_static(raw));
        let orphan = put_filenode_without_contents(&fixture, raw_content_id).await?;
        let mut entries =
            fixture.parent_entries(&["kept", "missing", "modified", "removed", "unchanged"])?;
        entries.extend([
            ("header", filenode_entry(&header)),
            ("orphan", Entry::Leaf(orphan)),
        ]);
        let root = tree(entries, Some(fixture.parent_hg.manifestid()));
        let upload = fixture.upload(&root, vec![root.clone()], vec![header], &[], &[])?;

        assert_invalid(fixture.store(upload).await, &raw_content_id.to_string());
        fixture.assert_no_commit().await
    }

    #[mononoke::fbinit_test]
    async fn test_store_snapshot_inline_contents_with_metadata_header(
        fb: FacebookInit,
    ) -> Result<()> {
        with_snapshot_knobs(
            true,
            assert_store_snapshot_inline_contents_with_metadata_header(fb),
        )
        .await
    }

    async fn assert_store_snapshot_same_bonsai_as_stored_snapshot(fb: FacebookInit) -> Result<()> {
        let fixture = store_fixture(fb).await?;
        let first = first_snapshot(&fixture)?.upload;
        let stored = fixture.store(first.clone()).await?;
        // The bonsai does not record the hg commit's list of changed files.
        let changeset = HgChangesetContent::new_from_parts(
            HgParents::new(
                Some(fixture.parent_hg.get_changeset_id().into_nodehash()),
                None,
            ),
            HgManifestId::new(first.trees[0].node_id),
            changeset_metadata(snapshot_extra(&["new/untracked"], &["missing"])?)?,
            vec![NonRootMPath::new("modified")?],
        );
        let second = SnapshotUpload {
            hg_changeset_id: changeset.compute_hash()?,
            changeset,
            ..first.clone()
        };
        assert_ne!(second.hg_changeset_id, first.hg_changeset_id);

        assert_invalid(
            fixture.store(second).await,
            &format!("already stored as hg commit {}", first.hg_changeset_id),
        );
        assert_eq!(
            fixture
                .hg
                .repo()
                .bonsai_hg_mapping()
                .get_bonsai_from_hg(&fixture.ctx, first.hg_changeset_id)
                .await?,
            Some(stored.bonsai.get_changeset_id())
        );
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn test_store_snapshot_same_bonsai_as_stored_snapshot(fb: FacebookInit) -> Result<()> {
        with_snapshot_knobs(
            true,
            assert_store_snapshot_same_bonsai_as_stored_snapshot(fb),
        )
        .await
    }

    async fn assert_store_snapshot_in_another_bubble(fb: FacebookInit) -> Result<()> {
        let fixture = store_fixture(fb).await?;
        let upload = first_snapshot(&fixture)?.upload;
        fixture.store(upload.clone()).await?;
        let other_bubble = fixture
            .repo
            .repo_ephemeral_store()
            .create_bubble(&fixture.ctx, None, vec![])
            .await?;
        let other = RepoContext::new_test(
            fixture.ctx.clone(),
            Arc::new(fixture.repo.with_bubble(other_bubble)),
        )
        .await?
        .hg();

        match other.store_snapshot(upload).await {
            Err(SnapshotUploadError::InAnotherBubble(bubble_id)) => {
                assert_eq!(bubble_id, fixture.bubble_id)
            }
            other => panic!("expected the snapshot to be in another bubble, got {other:?}"),
        }
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn test_store_snapshot_in_another_bubble(fb: FacebookInit) -> Result<()> {
        with_snapshot_knobs(true, assert_store_snapshot_in_another_bubble(fb)).await
    }

    #[mononoke::fbinit_test]
    async fn test_store_snapshot_missing_contents_of_left_out_filenode(
        fb: FacebookInit,
    ) -> Result<()> {
        with_snapshot_knobs(
            true,
            assert_store_snapshot_missing_contents_of_left_out_filenode(fb),
        )
        .await
    }

    async fn assert_store_snapshot_builds_augmented_manifests(fb: FacebookInit) -> Result<()> {
        let fixture = store_fixture(fb).await?;
        fixture
            .repo
            .repo_derived_data()
            .derive::<RootHgAugmentedManifestId>(
                &fixture.ctx,
                fixture.parent,
                DerivationPriority::LOW,
            )
            .await?;
        let first = first_snapshot(&fixture)?;

        fixture.store(first.upload.clone()).await?;

        for tree in &first.upload.trees {
            let key = HgAugmentedManifestId::new(tree.node_id).blobstore_key();
            assert!(fixture.in_bubble(&key).await?, "{key} is in the bubble");
            assert!(
                !fixture.in_permanent_storage(&key).await?,
                "{key} is not in permanent storage"
            );
        }
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn test_store_snapshot_builds_augmented_manifests(fb: FacebookInit) -> Result<()> {
        with_snapshot_knobs(true, assert_store_snapshot_builds_augmented_manifests(fb)).await
    }

    async fn assert_store_snapshot_labels_hg_tree_writes(fb: FacebookInit) -> Result<()> {
        let (bubbles, labels) = HgManifestWriteLabels::wrap(Memblob::default());
        let fixture = store_fixture_on(fb, Arc::new(Memblob::default()), bubbles).await?;

        fixture.store(first_snapshot(&fixture)?.upload).await?;

        let labels = labels.take();
        assert!(!labels.is_empty(), "the snapshot stores its Hg trees");
        assert!(
            labels
                .iter()
                .all(|label| *label == Some(access_labels::SNAPSHOT_UPLOAD)),
            "the read check counts the snapshot's Hg tree writes under its own label: {labels:?}"
        );
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn test_store_snapshot_labels_hg_tree_writes(fb: FacebookInit) -> Result<()> {
        with_snapshot_knobs(true, assert_store_snapshot_labels_hg_tree_writes(fb)).await
    }

    #[mononoke::fbinit_test]
    async fn test_store_snapshot_writes_no_hg_trees_at_stage_2(fb: FacebookInit) -> Result<()> {
        let (bubbles, labels) = HgManifestWriteLabels::wrap(Memblob::default());
        let fixture = store_fixture_on(fb, Arc::new(Memblob::default()), bubbles).await?;
        fixture
            .repo
            .repo_derived_data()
            .derive::<RootHgAugmentedManifestId>(
                &fixture.ctx,
                fixture.parent,
                DerivationPriority::LOW,
            )
            .await?;
        let first = first_snapshot(&fixture)?;

        let stored = store_at_stage(&fixture, first.upload.clone(), 2).await?;

        assert_eq!(
            labels.take(),
            Vec::<Option<&str>>::new(),
            "at stage 2 a snapshot writes no Hg manifests"
        );
        for tree in &first.upload.trees {
            let hg_key = HgManifestId::new(tree.node_id).blobstore_key();
            assert!(!fixture.in_bubble(&hg_key).await?, "{hg_key} is not stored");
            let augmented_key = HgAugmentedManifestId::new(tree.node_id).blobstore_key();
            assert!(
                fixture.in_bubble(&augmented_key).await?,
                "{augmented_key} is in the bubble"
            );
        }
        let blobstore = fixture.hg.repo().repo_blobstore();
        let bonsai = stored
            .bonsai
            .get_changeset_id()
            .load(&fixture.ctx, blobstore)
            .await?;
        assert_eq!(bonsai, stored.bonsai, "the snapshot can be fetched");
        let hg_changeset = first
            .upload
            .hg_changeset_id
            .load(&fixture.ctx, blobstore)
            .await?;
        assert_eq!(
            hg_changeset.get_changeset_id(),
            first.upload.hg_changeset_id,
            "the snapshot's Hg changeset is still stored"
        );
        Ok(())
    }

    /// A fixture whose parent's root and `kept` directory have lost the blob
    /// `key` names for each: its Hg trees, as for a commit made at stage 2,
    /// or its augmented manifests, as for a draft that was never derived.
    async fn store_fixture_without_parent_trees(
        fb: FacebookInit,
        key: impl Fn(HgManifestId) -> String,
    ) -> Result<StoreFixture> {
        let blobstore = Arc::new(Memblob::default());
        let fixture = store_fixture_on(fb, blobstore.clone(), Arc::new(Memblob::default())).await?;
        fixture
            .repo
            .repo_derived_data()
            .derive::<RootHgAugmentedManifestId>(
                &fixture.ctx,
                fixture.parent,
                DerivationPriority::LOW,
            )
            .await?;
        let Entry::Tree(kept) = fixture.parent_entry("kept")?.1 else {
            anyhow::bail!("kept is a directory in the parent");
        };
        let prefix = fixture.repo.repo_identity().id().prefix();
        for tree in [fixture.parent_hg.manifestid(), kept] {
            let key = key(tree);
            blobstore
                .unlink(format!("{prefix}{key}"))
                .await?
                .ok_or_else(|| anyhow!("the parent's {key} is not stored"))?;
        }
        Ok(fixture)
    }

    async fn store_fixture_without_parent_hg_trees(fb: FacebookInit) -> Result<StoreFixture> {
        store_fixture_without_parent_trees(fb, |tree| tree.blobstore_key()).await
    }

    async fn store_fixture_without_parent_augmented_manifests(
        fb: FacebookInit,
    ) -> Result<StoreFixture> {
        store_fixture_without_parent_trees(fb, |tree| {
            HgAugmentedManifestId::new(tree.into_nodehash()).blobstore_key()
        })
        .await
    }

    /// Stores `upload` with `scm/mononoke:hgmanifest_retirement_stage` at
    /// `stage`.
    async fn store_at_stage(
        fixture: &StoreFixture,
        upload: SnapshotUpload,
        stage: i64,
    ) -> Result<StoredSnapshot, SnapshotUploadError> {
        store_with_switches(fixture, upload, stage, false, true).await
    }

    /// As `store_at_stage`, with the reader switch
    /// `scm/mononoke:hgmanifest_read_from_augmented` and
    /// `scm/mononoke:store_augmented_manifests_at_tree_upload` as given.
    async fn store_with_switches(
        fixture: &StoreFixture,
        upload: SnapshotUpload,
        stage: i64,
        read_from_augmented: bool,
        store_at_tree_upload: bool,
    ) -> Result<StoredSnapshot, SnapshotUploadError> {
        with_just_knobs_async(
            JustKnobsInMemory::new(hashmap! {
                "scm/mononoke:enable_bubble_hg_mapping".to_string() => KnobVal::Bool(true),
                "scm/mononoke:store_augmented_manifests_at_tree_upload".to_string() => KnobVal::Bool(store_at_tree_upload),
                "scm/mononoke:hgmanifest_read_from_augmented".to_string() => KnobVal::Bool(read_from_augmented),
                HGMANIFEST_RETIREMENT_STAGE.to_string() => KnobVal::Int(stage),
            }),
            fixture.store(upload).boxed(),
        )
        .await
    }

    #[mononoke::fbinit_test]
    async fn test_store_snapshot_missing_reference_at_stage_2(fb: FacebookInit) -> Result<()> {
        // At stage 2 the augmented manifests are built first, so the build is
        // what finds the filenode that is neither in the request nor stored.
        let fixture = store_fixture(fb).await?;
        let ghost = inline_filenode("ghost", None);
        let mut entries =
            fixture.parent_entries(&["kept", "missing", "modified", "removed", "unchanged"])?;
        entries.push(("ghost", filenode_entry(&ghost)));
        let root = tree(entries, Some(fixture.parent_hg.manifestid()));
        let upload = fixture.upload(&root, vec![root.clone()], vec![], &[], &[])?;

        assert_invalid(
            store_at_stage(&fixture, upload, 2).await,
            &ghost.node_id.blobstore_key(),
        );
        fixture.assert_no_commit().await
    }

    #[mononoke::fbinit_test]
    async fn test_store_snapshot_reusing_a_bubble_tree_without_augmented_manifests_at_stage_2(
        fb: FacebookInit,
    ) -> Result<()> {
        // Given: a first snapshot stored at stage 0 while tree upload stores
        // no augmented manifests, so its `new` tree has none.
        let fixture = store_fixture(fb).await?;
        let first = first_snapshot(&fixture)?;
        store_with_switches(&fixture, first.upload.clone(), 0, false, false).await?;
        let new_key = HgAugmentedManifestId::new(first.new.node_id).blobstore_key();
        assert!(
            !fixture.in_bubble(&new_key).await?,
            "fixture: `new` has no augmented manifest"
        );

        // When: a second snapshot at stage 2 refers to `new` without sending
        // it.
        let upload = reusing_snapshot(&fixture, &first)?;
        let stored = store_at_stage(&fixture, upload, 2).await?;

        // Then: it is stored, and `new`'s augmented manifest is built from
        // its Hg tree in the bubble.
        assert_eq!(stored.bonsai.file_changes_map().len(), 5);
        assert!(fixture.in_bubble(&new_key).await?);
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn test_store_snapshot_leaving_out_a_root_stored_nowhere_at_stage_2(
        fb: FacebookInit,
    ) -> Result<()> {
        // Given: a snapshot whose root tree is neither in the request nor
        // stored.
        let fixture = store_fixture(fb).await?;
        let ghost = inline_filenode("ghost", None);
        let mut entries = fixture.parent_entries(&["kept", "unchanged"])?;
        entries.push(("ghost", filenode_entry(&ghost)));
        let root = tree(entries, Some(fixture.parent_hg.manifestid()));
        let upload = fixture.upload(&root, vec![], vec![ghost], &["ghost"], &[])?;

        // When: storing it at stage 2.
        let result = store_at_stage(&fixture, upload, 2).await;

        // Then: it is refused as invalid.
        assert_invalid(result, &root.node_id.to_string());
        fixture.assert_no_commit().await
    }

    #[mononoke::fbinit_test]
    async fn test_store_snapshot_reusing_a_bubble_root_without_augmented_manifests_at_stage_2(
        fb: FacebookInit,
    ) -> Result<()> {
        // Given: a first snapshot stored at stage 0 while tree upload stores
        // no augmented manifests, so its trees have none.
        let fixture = store_fixture(fb).await?;
        let first = first_snapshot(&fixture)?;
        store_with_switches(&fixture, first.upload.clone(), 0, false, false).await?;
        let augmented_key =
            |tree: &SnapshotTree| HgAugmentedManifestId::new(tree.node_id).blobstore_key();

        // When: a second snapshot at stage 2 with the same root, which it
        // does not send, and other missing files.
        let upload = fixture.upload(&first.root, vec![], vec![], &["new/untracked"], &[])?;
        let stored = store_at_stage(&fixture, upload, 2).await?;

        // Then: it is stored, and the root's and `new`'s augmented manifests
        // are built from their Hg trees in the bubble.
        assert_eq!(
            stored.hg_changeset.manifestid().into_nodehash(),
            first.root.node_id
        );
        assert!(fixture.in_bubble(&augmented_key(&first.root)).await?);
        assert!(fixture.in_bubble(&augmented_key(&first.new)).await?);
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn test_store_snapshot_missing_directory_or_contents_at_stage_2(
        fb: FacebookInit,
    ) -> Result<()> {
        // A directory neither in the request nor stored.
        let fixture = store_fixture(fb).await?;
        let ghost_tree = tree(
            vec![("x", filenode_entry(&inline_filenode("ghost", None)))],
            None,
        );
        let mut entries =
            fixture.parent_entries(&["kept", "missing", "modified", "removed", "unchanged"])?;
        entries.push(("ghost_dir", tree_entry(&ghost_tree)));
        let root = tree(entries, Some(fixture.parent_hg.manifestid()));
        let upload = fixture.upload(&root, vec![root.clone()], vec![], &[], &[])?;

        assert_invalid(
            store_at_stage(&fixture, upload, 2).await,
            &ghost_tree.node_id.to_string(),
        );
        fixture.assert_no_commit().await?;

        // A left-out filenode that a failed request stored without its
        // contents.
        let fixture = store_fixture(fb).await?;
        let content_id = FileContents::content_id_for_bytes(&Bytes::from_static(b"orphan"));
        let orphan = put_filenode_without_contents(&fixture, content_id).await?;
        let mut entries =
            fixture.parent_entries(&["kept", "missing", "modified", "removed", "unchanged"])?;
        entries.push(("orphan", Entry::Leaf(orphan)));
        let root = tree(entries, Some(fixture.parent_hg.manifestid()));
        let upload = fixture.upload(&root, vec![root.clone()], vec![], &[], &[])?;

        assert_invalid(
            store_at_stage(&fixture, upload.clone(), 2).await,
            &content_id.to_string(),
        );
        fixture.assert_no_commit().await?;

        // The same filenode with its contents stored without their metadata,
        // which is ours to repair.
        fixture
            .hg
            .repo()
            .repo_blobstore()
            .put(
                &fixture.ctx,
                content_id.blobstore_key(),
                FileContents::new_bytes(Bytes::from_static(b"orphan"))
                    .into_blob()
                    .into(),
            )
            .await?;
        let result = store_at_stage(&fixture, upload, 2).await;
        assert!(
            matches!(result, Err(SnapshotUploadError::Internal(_))),
            "contents stored without metadata are not the client's fault: {result:?}"
        );
        fixture.assert_no_commit().await
    }

    #[mononoke::fbinit_test]
    async fn test_store_snapshot_on_a_parent_without_hg_trees_before_stage_2(
        fb: FacebookInit,
    ) -> Result<()> {
        for stage in [0, 1] {
            // Reading Hg trees, the snapshot does not find the parent's.
            for (read_from_augmented, store_at_tree_upload) in [(false, true), (true, false)] {
                let fixture = store_fixture_without_parent_hg_trees(fb).await?;
                let first = first_snapshot(&fixture)?;

                let result = store_with_switches(
                    &fixture,
                    first.upload,
                    stage,
                    read_from_augmented,
                    store_at_tree_upload,
                )
                .await;

                assert_invalid(
                    result,
                    "the snapshot refers to an object that is neither in the request nor stored",
                );
            }

            // With the repo reading augmented manifests and the snapshot's own
            // stored, as after a rollback from stage 2, the snapshot is
            // compared with the parent's augmented manifests.
            let fixture = store_fixture_without_parent_hg_trees(fb).await?;
            let first = first_snapshot(&fixture)?;

            let stored = store_with_switches(&fixture, first.upload.clone(), stage, true, true)
                .await
                .map_err(|err| anyhow!("stage {stage}: {err:#}"))?;

            assert_eq!(
                stored.hg_changeset.get_changeset_id(),
                first.upload.hg_changeset_id
            );
            assert_eq!(
                stored
                    .bonsai
                    .file_changes_map()
                    .get(&NonRootMPath::new("removed")?),
                Some(&FileChange::Deletion),
                "stage {stage}: the removed file is found by comparing with the parent's augmented manifest"
            );
        }
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn test_store_snapshot_whose_augmented_manifests_cannot_be_built(
        fb: FacebookInit,
    ) -> Result<()> {
        for stage in [0, 1] {
            let fixture = store_fixture_without_parent_augmented_manifests(fb).await?;
            let first = first_snapshot(&fixture)?;
            store_at_stage(&fixture, first.upload, stage)
                .await
                .map_err(|err| {
                    anyhow!("stage {stage}: a failed build only logs, but the upload failed: {err}")
                })?;
        }

        let fixture = store_fixture_without_parent_augmented_manifests(fb).await?;
        let first = first_snapshot(&fixture)?;
        let hg_changeset_key = first.upload.hg_changeset_id.blobstore_key();
        let err = store_at_stage(&fixture, first.upload, 2)
            .await
            .expect_err("at stage 2 the snapshot's commit needs its augmented manifests");
        assert!(
            matches!(err, SnapshotUploadError::Internal(_)),
            "a parent without augmented manifests is not the client's fault: {err:?}"
        );
        assert!(
            format!("{err:#}").contains("augmented"),
            "the error says the augmented manifests could not be built: {err:#}"
        );
        assert!(
            !fixture.in_bubble(&hg_changeset_key).await?,
            "at stage 2 a failed build leaves no Hg changeset without its trees"
        );
        fixture.assert_no_commit().await
    }

    #[mononoke::fbinit_test]
    async fn test_store_snapshot_dropping_a_directory_of_a_parent_without_augmented_manifests(
        fb: FacebookInit,
    ) -> Result<()> {
        // The snapshot drops `kept` and changes the root, so its build reads
        // nothing of the parent; comparing with the parent then finds the
        // parent's augmented root missing.
        let fixture = store_fixture_without_parent_augmented_manifests(fb).await?;
        let entries = fixture.parent_entries(&["missing", "modified", "removed", "unchanged"])?;
        let root = tree(entries, Some(fixture.parent_hg.manifestid()));
        let upload = fixture.upload(&root, vec![root.clone()], vec![], &[], &[])?;

        let err = store_at_stage(&fixture, upload, 2)
            .await
            .expect_err("at stage 2 the snapshot's commit needs its parent's augmented manifests");
        assert!(
            matches!(err, SnapshotUploadError::Internal(_)),
            "a parent without augmented manifests is not the client's fault: {err:?}"
        );
        fixture.assert_no_commit().await
    }

    #[mononoke::fbinit_test]
    async fn test_store_snapshot_missing_a_file_under_a_directory_without_hg_trees_at_stage_2(
        fb: FacebookInit,
    ) -> Result<()> {
        // `kept` is the parent's, with no Hg tree, and the request leaves it
        // out; `kept/added` was added and then deleted from disk.
        let fixture = store_fixture_without_parent_hg_trees(fb).await?;
        let first = first_snapshot_with_missing(&fixture, &["missing", "kept/added"])?;

        let stored = store_at_stage(&fixture, first.upload, 2).await?;

        assert_eq!(
            stored
                .bonsai
                .file_changes_map()
                .get(&NonRootMPath::new("kept/added")?),
            Some(&FileChange::UntrackedDeletion),
            "a file added and then deleted from disk is an untracked deletion"
        );
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn test_store_snapshot_on_a_parent_without_hg_trees_at_stage_2(
        fb: FacebookInit,
    ) -> Result<()> {
        let fixture = store_fixture_without_parent_hg_trees(fb).await?;
        let first = first_snapshot(&fixture)?;

        let stored = store_at_stage(&fixture, first.upload.clone(), 2).await?;

        assert_eq!(
            stored.hg_changeset.get_changeset_id(),
            first.upload.hg_changeset_id
        );
        let changes = stored.bonsai.file_changes_map();
        assert_eq!(
            changes
                .get(&NonRootMPath::new("modified")?)
                .and_then(FileChange::simplify)
                .map(|change| change.content_id()),
            Some(FileContents::content_id_for_bytes(&Bytes::from_static(
                b"new"
            ))),
            "the changed file is found by comparing with the parent's augmented manifest"
        );
        assert_eq!(
            changes.get(&NonRootMPath::new("removed")?),
            Some(&FileChange::Deletion),
            "the removed file is found by comparing with the parent's augmented manifest"
        );
        assert!(
            !changes.contains_key(&NonRootMPath::new("kept/x")?)
                && !changes.contains_key(&NonRootMPath::new("unchanged")?),
            "files the snapshot keeps are not changes: {changes:?}"
        );
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn test_snapshot_bonsai_from_hg_non_utf8_extra_key(fb: FacebookInit) -> Result<()> {
        let fixture = fixture(fb).await?;
        let mut extra = snapshot_extra(&[], &[])?;
        extra.insert(Bytes::from_static(b"bad\xff"), Bytes::from_static(b"value"));
        let hg_cs = snapshot_hg_cs(&fixture, extra)?;
        assert_invalid(
            convert(&fixture, hg_cs).await,
            r#"the extra key b"bad\xff" is not valid UTF-8"#,
        );
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn test_snapshot_bonsai_from_hg_author_with_newline(fb: FacebookInit) -> Result<()> {
        let fixture = fixture(fb).await?;
        let metadata = ChangesetMetadata {
            user: "Alice\n<alice@example.com>".to_string(),
            ..changeset_metadata(snapshot_extra(&[], &[])?)?
        };
        let hg_cs = snapshot_hg_cs_with_metadata(&fixture, metadata)?;
        assert_invalid(
            convert(&fixture, hg_cs).await,
            "the author contains a newline",
        );
        Ok(())
    }
}
