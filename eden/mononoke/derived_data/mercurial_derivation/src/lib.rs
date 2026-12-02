/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

mod acl_overlay_manifest;
pub mod augmented_backfill;
mod augmented_derivation;
mod augmented_pipeline;
pub mod derive_hg_augmented_manifest;
pub mod derive_hg_changeset;
mod derive_hg_from_augmented;
pub mod derive_hg_manifest;
// Rich, sharded-backed adapter types for the no-Hg Bonsai-direct augmented
// path (aug-manifest-v2 Option 1).
mod indexed_augmented_manifest;
mod mapping;
pub mod pipeline;
mod pipeline_from_augmented;
pub mod rebuild_hg_manifests;
pub mod upload_augmented_manifest;

/// Access labels for the components allowed to read Hg manifests in a repo
/// that reads augmented manifests. See `CoreContext::with_access_label`.
pub mod access_labels {
    /// Hg changeset derivation through the derived data manager.
    pub const HG_CHANGESET_DERIVATION: &str = "hg_changeset_derivation";
    /// The stages of the Hg changeset derivation pipeline.
    pub const HG_CHANGESET_PIPELINE: &str = "hg_changeset_pipeline";
    /// The backfill of augmented manifests from Hg manifests.
    pub const AUGMENTED_BACKFILL_FROM_HG: &str = "augmented_backfill_from_hg";
    /// Augmented manifest derivation of a commit with a mapped Hg changeset,
    /// which builds the augmented manifest from the commit's Hg manifest.
    pub const AUGMENTED_DERIVATION_FROM_HG: &str = "augmented_derivation_from_hg";
    /// The comparison of stored Hg trees with ones rebuilt from augmented
    /// manifests.
    pub const HG_MANIFEST_REBUILD: &str = "hg_manifest_rebuild";
    /// The admin check that compares Hg changesets and Hg trees derived from
    /// augmented manifests with the stored ones.
    pub const HG_FROM_AUGMENTED_CHECK: &str = "hg_from_augmented_check";
    /// The walker, whose scrub and validate jobs check stored Hg manifests
    /// until the repo stops writing them.
    pub const WALKER: &str = "walker";
    /// Snapshot upload, which stores the snapshot's own Hg trees in its
    /// bubble until the repo stops writing them, and, when building its
    /// augmented manifests fails, checks whether a directory the build cannot
    /// find has an Hg tree.
    pub const SNAPSHOT_UPLOAD: &str = "snapshot_upload";
    /// Wireproto push, which stores the Hg trees the client pushes.
    pub const WIREPROTO_PUSH: &str = "wireproto_push";
    /// gitimport's `--derive-hg`, which builds and stores the Hg trees of the
    /// commits it imports.
    pub const GITIMPORT: &str = "gitimport";
}

pub use derive_hg_changeset::DeriveHgChangeset;
pub use derive_hg_changeset::derive_hg_augmented_manifest_at_creation;
pub use derive_hg_changeset::derive_hg_changeset;
pub use derive_hg_changeset::get_manifest_entry_from_bonsai;
pub use derive_hg_changeset::get_manifest_from_bonsai;
pub use mapping::MappedHgChangesetId;
pub use mapping::RootHgAugmentedManifestId;
pub use mapping::derive_hg_changeset_from_augmented_root;
