/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Augmented derivation of a commit with a mapped Hg changeset maps it to the
//! augmented manifest stored under its root tree id whenever one is stored,
//! including one that fails a check. It builds from the Hg manifest only to
//! store directory records the root lacks, or when no record is stored, and
//! derives from the commit's file changes the records no Hg tree can rebuild.

use std::collections::HashMap;
use std::sync::Arc;

use acl_manifest::RootAclManifestId;
use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use async_trait::async_trait;
use blobstore::BlobstoreBytes;
use blobstore::KeyedBlobstore;
use blobstore::Loadable;
use blobstore::Storable;
use bonsai_hg_mapping::BonsaiHgMappingRef;
use bytes::Bytes;
use context::CoreContext;
use derivation_queue_thrift::DerivationPriority;
use derived_data_manager::BonsaiDerivable;
use fbinit::FacebookInit;
use fbthrift::compact_protocol;
use futures::future;
use futures::stream::TryStreamExt;
use justknobs::test_helpers::JustKnobsInMemory;
use justknobs::test_helpers::KnobVal;
use justknobs::test_helpers::override_just_knobs;
use manifest::Entry;
use manifest::ManifestOps;
use memblob::Memblob;
use mercurial_derivation::RootHgAugmentedManifestId;
use mercurial_derivation::derive_hg_augmented_manifest;
use mercurial_types::HgAugmentedManifestId;
use mercurial_types::HgManifestEnvelope;
use mercurial_types::HgManifestId;
use mercurial_types::HgNodeHash;
use mercurial_types::ShardedHgAugmentedManifest;
use mercurial_types::hgmanifest_retirement::HGMANIFEST_RETIREMENT_STAGE;
use metaconfig_types::PathRestrictionMetadata;
use metaconfig_types::RestrictedPathsConfig;
use mononoke_macros::mononoke;
use mononoke_types::BlobstoreValue;
use mononoke_types::ChangesetId;
use mononoke_types::ChunkedFileContents;
use mononoke_types::ContentChunk;
use mononoke_types::ContentChunkPointer;
use mononoke_types::ContentMetadataV2Id;
use mononoke_types::FileContents;
use mononoke_types::MPath;
use mononoke_types::NonRootMPath;
use mononoke_types::RepoPath;
use mononoke_types::RepositoryId;
use mononoke_types::acl_manifest::AclManifest;
use mononoke_types::acl_manifest::AclManifestEntry;
use mononoke_types::hash::Blake2;
use mononoke_types::sha1_hash::Sha1;
use mononoke_types::sharded_map_v2::ShardedMapV2Node;
use mononoke_types::thrift;
use mononoke_types::typed_hash::AclManifestId;
use mononoke_types::typed_hash::BlobstoreKey;
use permission_checker::MononokeIdentity;
use permission_checker::dummy::DummyAclProvider;
use repo_blobstore::RepoBlobstoreRef;
use repo_derived_data::RepoDerivedDataArc;
use repo_derived_data::RepoDerivedDataRef;
use restricted_paths::ManifestType;
use restricted_paths::RestrictedManifestId;
use restricted_paths::RestrictedPathManifestIdEntry;
use restricted_paths::RestrictedPaths;
use restricted_paths::RestrictedPathsConfigBased;
use restricted_paths::RestrictedPathsManifestIdStore;
use restricted_paths::RestrictedPathsRef;
use scuba_ext::MononokeScubaSampleBuilder;
use test_repo_factory::TestRepoFactory;
use tests_utils::CreateCommitContext;

use crate::Repo;
use crate::tracing_blobstore::TracingBlobstore;

/// The two entry points of augmented derivation: the derived data manager
/// derives through `derive_batch`, and `derive_single` is called directly.
#[derive(Clone, Copy, Debug)]
enum Derive {
    Single,
    Batch,
}

const DERIVE_MODES: [Derive; 2] = [Derive::Single, Derive::Batch];

impl Derive {
    /// Derive `cs_id`'s augmented manifest. Its parents' must be derived.
    async fn root(
        self,
        ctx: &CoreContext,
        repo: &Repo,
        cs_id: ChangesetId,
    ) -> Result<HgAugmentedManifestId> {
        // Neither entry point derives dependencies.
        repo.repo_derived_data()
            .derive::<RootAclManifestId>(ctx, cs_id, DerivationPriority::LOW)
            .await?;
        let manager = repo.repo_derived_data().manager();
        let root = match self {
            Derive::Single => {
                let bonsai = cs_id.load(ctx, repo.repo_blobstore()).await?;
                let mut parents = Vec::new();
                for parent in bonsai.parents() {
                    parents.push(
                        manager
                            .fetch_derived::<RootHgAugmentedManifestId>(ctx, parent, None)
                            .await?
                            .with_context(|| format!("missing augmented manifest for {parent}"))?,
                    );
                }
                RootHgAugmentedManifestId::derive_single(
                    ctx,
                    &manager.derivation_context(None),
                    bonsai,
                    parents,
                    None,
                )
                .await?
            }
            Derive::Batch => {
                manager
                    .derive_exactly_batch::<RootHgAugmentedManifestId>(ctx, vec![cs_id], None)
                    .await?;
                manager
                    .fetch_derived::<RootHgAugmentedManifestId>(ctx, cs_id, None)
                    .await?
                    .with_context(|| format!("missing augmented manifest for {cs_id}"))?
            }
        };
        Ok(root.hg_augmented_manifest_id())
    }
}

/// A child commit stored the way a client upload stores it: it and its parent
/// have Hg changesets and ACL manifests, and only the parent has an augmented
/// manifest.
struct MappedCommit {
    parent_root: HgAugmentedManifestId,
    child: ChangesetId,
    hg_root: HgManifestId,
}

impl MappedCommit {
    async fn new(ctx: &CoreContext, repo: &Repo) -> Result<Self> {
        Self::with_files(ctx, repo, &[("dir/a", "a")], &[("dir/b", "b"), ("c", "c")]).await
    }

    async fn with_files(
        ctx: &CoreContext,
        repo: &Repo,
        parent_files: &[(impl AsRef<str>, impl AsRef<str>)],
        child_files: &[(impl AsRef<str>, impl AsRef<str>)],
    ) -> Result<Self> {
        let parent_files: Vec<_> = parent_files
            .iter()
            .map(|(path, content)| (path.as_ref(), content.as_ref()))
            .collect();
        let child_files: Vec<_> = child_files
            .iter()
            .map(|(path, content)| (path.as_ref(), content.as_ref()))
            .collect();
        Self::with_changes(ctx, repo, &parent_files, &[], &child_files).await
    }

    /// Like `with_files`, and the child also deletes `child_deletions`.
    async fn with_changes(
        ctx: &CoreContext,
        repo: &Repo,
        parent_files: &[(&str, &str)],
        child_deletions: &[&str],
        child_files: &[(&str, &str)],
    ) -> Result<Self> {
        let parent = parent_files
            .iter()
            .fold(
                CreateCommitContext::new_root(ctx, repo),
                |commit, (path, content)| commit.add_file(*path, *content),
            )
            .commit()
            .await?;
        let child = child_deletions
            .iter()
            .fold(
                CreateCommitContext::new(ctx, repo, vec![parent]),
                |commit, path| commit.delete_file(*path),
            )
            .add_files(child_files.iter().copied())
            .commit()
            .await?;
        fixtures::store_hg_changesets_as_uploaded(ctx, repo, vec![parent, child]).await?;
        let manager = repo.repo_derived_data().manager();
        manager
            .derive_exactly_batch::<RootAclManifestId>(ctx, vec![parent, child], None)
            .await?;
        manager
            .derive_exactly_batch::<RootHgAugmentedManifestId>(ctx, vec![parent], None)
            .await?;
        let parent_root = manager
            .fetch_derived::<RootHgAugmentedManifestId>(ctx, parent, None)
            .await?
            .context("missing parent augmented manifest")?
            .hg_augmented_manifest_id();
        let hg_root = repo
            .bonsai_hg_mapping()
            .get_hg_from_bonsai(ctx, child)
            .await?
            .context("missing child Hg changeset")?
            .load(ctx, repo.repo_blobstore())
            .await?
            .manifestid();
        Ok(Self {
            parent_root,
            child,
            hg_root,
        })
    }

    /// A child of this commit that adds `files`, stored as `with_changes`
    /// stores its child.
    async fn child_with_files(
        &self,
        ctx: &CoreContext,
        repo: &Repo,
        files: &[(&str, &str)],
    ) -> Result<Self> {
        let child = CreateCommitContext::new(ctx, repo, vec![self.child])
            .add_files(files.iter().copied())
            .commit()
            .await?;
        fixtures::store_hg_changesets_as_uploaded(ctx, repo, vec![child]).await?;
        repo.repo_derived_data()
            .manager()
            .derive_exactly_batch::<RootAclManifestId>(ctx, vec![child], None)
            .await?;
        let hg_root = repo
            .bonsai_hg_mapping()
            .get_hg_from_bonsai(ctx, child)
            .await?
            .context("missing child Hg changeset")?
            .load(ctx, repo.repo_blobstore())
            .await?
            .manifestid();
        Ok(Self {
            parent_root: self.root_id(),
            child,
            hg_root,
        })
    }

    fn root_id(&self) -> HgAugmentedManifestId {
        HgAugmentedManifestId::from(self.hg_root)
    }

    fn hg_root_key(&self) -> String {
        self.hg_root.blobstore_key()
    }

    fn parent_hg_root_key(&self) -> String {
        HgManifestId::new(self.parent_root.into_nodehash()).blobstore_key()
    }

    /// Store the child's augmented manifest under its root tree id without
    /// mapping the commit to it, as tree upload does.
    async fn store_root(&self, ctx: &CoreContext, repo: &Repo) -> Result<()> {
        let acl_root = repo
            .repo_derived_data()
            .derive::<RootAclManifestId>(ctx, self.child, DerivationPriority::LOW)
            .await?;
        let root = derive_hg_augmented_manifest::derive_from_hg_manifest_and_parents(
            ctx,
            repo.repo_blobstore(),
            self.hg_root,
            vec![self.parent_root],
            &Default::default(),
            repo.restricted_paths().config_based(),
            derive_hg_augmented_manifest::normalize_acl_root(&acl_root)?,
        )
        .await?;
        assert_eq!(root, self.root_id(), "the stored root is the child's tree");
        Ok(())
    }

    /// Replace the stored root record with a changed copy under the same key,
    /// and return the changed record. Puts do not overwrite, so the record is
    /// removed first.
    async fn tamper_root(
        &self,
        ctx: &CoreContext,
        repo: &Repo,
        tamper: impl FnOnce(&mut ShardedHgAugmentedManifest),
    ) -> Result<ShardedHgAugmentedManifest> {
        tamper_record(ctx, repo, self.root_id(), tamper).await
    }

    /// The record stored under the child's root tree id.
    async fn stored_root(
        &self,
        ctx: &CoreContext,
        repo: &Repo,
    ) -> Result<ShardedHgAugmentedManifest> {
        Ok(self
            .root_id()
            .load(ctx, repo.repo_blobstore())
            .await?
            .augmented_manifest)
    }

    /// Remove blobs, as Hg manifests are once they are no longer written, and
    /// return them so they can be put back.
    async fn remove(
        &self,
        ctx: &CoreContext,
        repo: &Repo,
        keys: Vec<String>,
    ) -> Result<Vec<(String, BlobstoreBytes)>> {
        let mut removed = Vec::new();
        for key in keys {
            let bytes = repo
                .repo_blobstore()
                .get(ctx, &key)
                .await?
                .with_context(|| format!("missing {key}"))?
                .into_bytes();
            repo.repo_blobstore().unlink(ctx, &key).await?;
            removed.push((key, bytes));
        }
        Ok(removed)
    }

    /// Derive the child with the blobs under `keys` removed, then put them
    /// back. Also returns the Hg manifests derivation read.
    async fn derive_without(
        &self,
        ctx: &CoreContext,
        repo: &Repo,
        hg_reads: &TracingBlobstore<Memblob>,
        derive: Derive,
        keys: Vec<String>,
    ) -> Result<(Result<HgAugmentedManifestId>, Vec<String>)> {
        let removed = self.remove(ctx, repo, keys).await?;
        hg_manifest_reads(hg_reads);
        let result = derive.root(ctx, repo, self.child).await;
        let read = hg_manifest_reads(hg_reads);
        for (key, bytes) in removed {
            repo.repo_blobstore().put(ctx, key, bytes).await?;
        }
        Ok((result, read))
    }

    /// Derive the child with or without its root Hg manifest.
    async fn derive(
        &self,
        ctx: &CoreContext,
        repo: &Repo,
        hg_reads: &TracingBlobstore<Memblob>,
        derive: Derive,
        with_hg: bool,
    ) -> Result<(Result<HgAugmentedManifestId>, Vec<String>)> {
        let removed = if with_hg {
            vec![]
        } else {
            vec![self.hg_root_key()]
        };
        self.derive_without(ctx, repo, hg_reads, derive, removed)
            .await
    }

    /// The child's `dir`, which it changes, so its record is new over the
    /// parent's.
    async fn changed_dir(&self, ctx: &CoreContext, repo: &Repo) -> Result<HgAugmentedManifestId> {
        self.root_id()
            .find_entry(
                ctx.clone(),
                repo.repo_blobstore().clone(),
                MPath::new("dir")?,
            )
            .await?
            .and_then(Entry::into_tree)
            .context("the child's root has dir")
    }
}

/// Replace the record stored under `id` with a changed copy under the same
/// key, and return the changed record. Puts do not overwrite, so the record is
/// removed first.
async fn tamper_record(
    ctx: &CoreContext,
    repo: &Repo,
    id: HgAugmentedManifestId,
    tamper: impl FnOnce(&mut ShardedHgAugmentedManifest),
) -> Result<ShardedHgAugmentedManifest> {
    let mut envelope = id.load(ctx, repo.repo_blobstore()).await?;
    tamper(&mut envelope.augmented_manifest);
    let changed = envelope.augmented_manifest.clone();
    repo.repo_blobstore()
        .unlink(ctx, &id.blobstore_key())
        .await?;
    let key = envelope.store(ctx, repo.repo_blobstore()).await?;
    assert_eq!(key, id, "the changed record keeps its key");
    assert_eq!(
        id.load(ctx, repo.repo_blobstore())
            .await?
            .augmented_manifest,
        changed,
        "the changed record replaced the stored one"
    );
    Ok(changed)
}

/// Replace the blob under `key` with bytes that do not decode.
async fn garble(ctx: &CoreContext, repo: &Repo, key: &str) -> Result<()> {
    repo.repo_blobstore().unlink(ctx, key).await?;
    repo.repo_blobstore()
        .put(ctx, key.to_string(), BlobstoreBytes::from_bytes("garbage"))
        .await
}

/// The keys of the stored shards of the record under `id`, without the repo
/// prefix.
async fn stored_shards(
    ctx: &CoreContext,
    repo: &Repo,
    tracing: &TracingBlobstore<Memblob>,
    id: HgAugmentedManifestId,
) -> Result<Vec<String>> {
    let envelope = id.load(ctx, repo.repo_blobstore()).await?;
    tracing.tracing_gets();
    envelope
        .augmented_manifest
        .subentries
        .into_entries(ctx, repo.repo_blobstore())
        .try_for_each(|_| future::ok(()))
        .await?;
    let shards: Vec<String> = tracing
        .tracing_gets()
        .into_iter()
        .filter(|key| key.contains("map2node"))
        .filter_map(|key| key.split_once('.').map(|(_repo, key)| key.to_string()))
        .collect();
    anyhow::ensure!(
        !shards.is_empty(),
        "the record under {id} has no stored shard"
    );
    Ok(shards)
}

/// The child's record at `path`.
async fn record_at(
    ctx: &CoreContext,
    repo: &Repo,
    root: HgAugmentedManifestId,
    path: &str,
) -> Result<HgAugmentedManifestId> {
    root.find_entry(
        ctx.clone(),
        repo.repo_blobstore().clone(),
        MPath::new(path)?,
    )
    .await?
    .and_then(Entry::into_tree)
    .with_context(|| format!("{root} has a directory at {path}"))
}

/// The Hg manifest blobs read beneath the repo blobstore since the last call.
fn hg_manifest_reads(tracing: &TracingBlobstore<Memblob>) -> Vec<String> {
    tracing
        .tracing_gets()
        .into_iter()
        .filter(|key| key.contains("hgmanifest."))
        .collect()
}

/// A repo that records its reads, so tests can tell a stored root that is
/// mapped directly from one derivation builds from Hg.
async fn repo_recording_hg_reads(
    fb: FacebookInit,
) -> Result<(Repo, Arc<TracingBlobstore<Memblob>>)> {
    let tracing = Arc::new(TracingBlobstore::new(Memblob::default()));
    let repo = TestRepoFactory::new(fb)?
        .with_blobstore(tracing.clone())
        .build()
        .await?;
    Ok((repo, tracing))
}

/// Both entry points, with and without the commit's root Hg manifest.
fn cases() -> impl Iterator<Item = (Derive, bool)> {
    DERIVE_MODES
        .into_iter()
        .flat_map(|derive| [(derive, true), (derive, false)])
}

#[mononoke::fbinit_test]
async fn test_mapped_commit_uses_stored_root(fb: FacebookInit) -> Result<()> {
    for derive in DERIVE_MODES {
        // Given: a usable stored root, and the commit's Hg manifests.
        let ctx = CoreContext::test_mock(fb);
        let (repo, hg_reads) = repo_recording_hg_reads(fb).await?;
        let commit = MappedCommit::new(&ctx, &repo).await?;
        commit.store_root(&ctx, &repo).await?;
        hg_manifest_reads(&hg_reads);

        // When: deriving the commit.
        let root = derive.root(&ctx, &repo, commit.child).await?;

        // Then: it maps to the stored root without reading an Hg manifest.
        assert_eq!(root, commit.root_id(), "{derive:?}");
        assert_eq!(
            hg_manifest_reads(&hg_reads),
            Vec::<String>::new(),
            "{derive:?}"
        );
    }
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_mapped_commit_stored_root_with_another_hg_id(fb: FacebookInit) -> Result<()> {
    for (derive, with_hg) in cases() {
        // Given: a stored root whose entries hash to another id than the one
        // it is stored under, because its p1 was dropped.
        let ctx = CoreContext::test_mock(fb);
        let (repo, hg_reads) = repo_recording_hg_reads(fb).await?;
        let commit = MappedCommit::new(&ctx, &repo).await?;
        commit.store_root(&ctx, &repo).await?;
        let tampered = commit
            .tamper_root(&ctx, &repo, |manifest| {
                assert!(manifest.p1.is_some(), "the child's root has a parent");
                manifest.p1 = None;
            })
            .await?;

        // When: deriving the commit.
        let (root, read) = commit
            .derive(&ctx, &repo, &hg_reads, derive, with_hg)
            .await?;
        let root = root?;

        // Then: the commit maps to the rejected record directly, without
        // reading an Hg manifest.
        assert_eq!(root, commit.root_id(), "{derive:?}, Hg {with_hg}");
        assert_eq!(
            commit.stored_root(&ctx, &repo).await?,
            tampered,
            "{derive:?}, Hg {with_hg}"
        );
        assert_eq!(read, Vec::<String>::new(), "{derive:?}, Hg {with_hg}");
    }
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_mapped_commit_stored_root_with_another_acl_manifest(fb: FacebookInit) -> Result<()> {
    for (derive, with_hg) in cases() {
        // Given: a stored root that points to another ACL manifest than the
        // commit's, which is `None` because the commit has no ACL files.
        let ctx = CoreContext::test_mock(fb);
        let (repo, hg_reads) = repo_recording_hg_reads(fb).await?;
        let commit = MappedCommit::new(&ctx, &repo).await?;
        commit.store_root(&ctx, &repo).await?;
        let tampered = commit
            .tamper_root(&ctx, &repo, |manifest| {
                assert_eq!(manifest.acl_manifest_directory_id, None);
                manifest.acl_manifest_directory_id = Some(other_acl());
            })
            .await?;

        // When: deriving the commit.
        let (root, read) = commit
            .derive(&ctx, &repo, &hg_reads, derive, with_hg)
            .await?;
        let root = root?;

        // Then: the commit maps to the rejected record directly, without
        // reading an Hg manifest.
        assert_eq!(root, commit.root_id(), "{derive:?}, Hg {with_hg}");
        assert_eq!(
            commit.stored_root(&ctx, &repo).await?,
            tampered,
            "{derive:?}, Hg {with_hg}"
        );
        assert_eq!(read, Vec::<String>::new(), "{derive:?}, Hg {with_hg}");
    }
    Ok(())
}

fn other_acl() -> AclManifestId {
    AclManifestId::new(Blake2::from_byte_array([1; 32]))
}

#[mononoke::fbinit_test]
async fn test_mapped_commit_stored_root_missing_a_new_directory(fb: FacebookInit) -> Result<()> {
    for (derive, stage) in DERIVE_MODES
        .into_iter()
        .flat_map(|derive| [(derive, 0), (derive, 1), (derive, 2)])
    {
        for (case, removed_hg_roots) in [
            ("no Hg root missing", vec![]),
            ("the commit's Hg root missing", vec!["child"]),
            ("the parent's Hg root missing", vec!["parent"]),
            ("both Hg roots missing", vec!["child", "parent"]),
        ] {
            // Given: a stored root whose record of `dir`, which the commit
            // changes, was never stored, as a failed tree upload can leave it.
            let ctx = CoreContext::test_mock(fb);
            let (repo, hg_reads) = repo_recording_hg_reads(fb).await?;
            let commit = MappedCommit::new(&ctx, &repo).await?;
            commit.store_root(&ctx, &repo).await?;
            let dir = commit.changed_dir(&ctx, &repo).await?;
            repo.repo_blobstore()
                .unlink(&ctx, &dir.blobstore_key())
                .await?;
            let removed = removed_hg_roots
                .iter()
                .map(|which| match *which {
                    "child" => commit.hg_root_key(),
                    _ => commit.parent_hg_root_key(),
                })
                .collect();

            // When: deriving the commit.
            set_stage(stage);
            let derived = commit
                .derive_without(&ctx, &repo, &hg_reads, derive, removed)
                .await;
            set_stage(0);
            let (root, read) = derived?;

            // Then: the repair takes the parent's entries from its augmented
            // record and stores the missing record whether or not the Hg roots
            // exist. At stage 2 it takes the commit's root from its augmented
            // record too and reads only the Hg tree of `dir`; before stage 2
            // it reads the commit's Hg trees first.
            assert_eq!(root?, commit.root_id(), "{derive:?}, stage {stage}, {case}");
            let dir_hg_key = HgManifestId::new(dir.into_nodehash()).blobstore_key();
            assert!(
                read.iter().any(|key| key.ends_with(&dir_hg_key)),
                "{derive:?}, stage {stage}, {case}: reads dir's Hg tree: {read:?}"
            );
            let allowed = |key: &String| {
                key.ends_with(&dir_hg_key) || (stage != 2 && key.ends_with(&commit.hg_root_key()))
            };
            assert!(
                read.iter().all(allowed),
                "{derive:?}, stage {stage}, {case}: reads only the commit's own Hg trees, \
                 and at stage 2 only dir's: {read:?}"
            );
            assert!(
                dir.load(&ctx, repo.repo_blobstore()).await.is_ok(),
                "{derive:?}, stage {stage}, {case}: dir's record should be stored"
            );
        }
    }
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_rejected_stored_root_missing_a_new_directory(fb: FacebookInit) -> Result<()> {
    for ((derive, with_hg), stage) in cases().flat_map(|case| [(case, 0), (case, 1), (case, 2)]) {
        // Given: a stored root that points to another ACL manifest and lacks
        // the record of `dir`, whose Hg tree is not stored either, so neither
        // a build from Hg nor deriving from the commit's file changes is
        // stopped by anything but the rejection.
        let ctx = CoreContext::test_mock(fb);
        let (repo, hg_reads) = repo_recording_hg_reads(fb).await?;
        let commit = MappedCommit::new(&ctx, &repo).await?;
        commit.store_root(&ctx, &repo).await?;
        let tampered = commit
            .tamper_root(&ctx, &repo, |manifest| {
                manifest.acl_manifest_directory_id = Some(other_acl());
            })
            .await?;
        let dir = commit.changed_dir(&ctx, &repo).await?;
        repo.repo_blobstore()
            .unlink(&ctx, &dir.blobstore_key())
            .await?;
        let mut removed = vec![HgManifestId::new(dir.into_nodehash()).blobstore_key()];
        if !with_hg {
            removed.push(commit.hg_root_key());
        }

        // When: deriving the commit.
        set_stage(stage);
        let derived = commit
            .derive_without(&ctx, &repo, &hg_reads, derive, removed)
            .await;
        set_stage(0);
        let (root, read) = derived?;
        let root = root?;

        // Then: the rejected record stays mapped as it is, without building
        // from Hg or from the commit, either of which would put another root
        // under its key.
        let case = format!("{derive:?}, Hg {with_hg}, stage {stage}");
        assert_eq!(root, commit.root_id(), "{case}");
        assert_eq!(read, Vec::<String>::new(), "{case}");
        assert_eq!(commit.stored_root(&ctx, &repo).await?, tampered, "{case}");
        let dir_stored = dir.load(&ctx, repo.repo_blobstore()).await.is_ok();
        assert!(!dir_stored, "{case}");
    }
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_read_error_in_a_new_directory_is_repaired(fb: FacebookInit) -> Result<()> {
    for derive in DERIVE_MODES {
        // Given: a stored root whose new `dir` record fails to read once, and
        // which lacks the record of `dir/sub` below it.
        let ctx = CoreContext::test_mock(fb);
        let (repo, hg_reads) = repo_recording_hg_reads(fb).await?;
        let commit = MappedCommit::with_files(
            &ctx,
            &repo,
            &[("dir/a", "a")],
            &[("dir/sub/b", "b"), ("c", "c")],
        )
        .await?;
        commit.store_root(&ctx, &repo).await?;
        let dir = commit.changed_dir(&ctx, &repo).await?;
        let sub = commit
            .root_id()
            .find_entry(
                ctx.clone(),
                repo.repo_blobstore().clone(),
                MPath::new("dir/sub")?,
            )
            .await?
            .and_then(Entry::into_tree)
            .context("the child's root has dir/sub")?;
        repo.repo_blobstore()
            .unlink(&ctx, &sub.blobstore_key())
            .await?;
        hg_reads.fail_next_get(dir.blobstore_key());

        // When: deriving the commit.
        let (root, _) = commit.derive(&ctx, &repo, &hg_reads, derive, true).await?;

        // Then: it maps the stored root after a repair, which stores the
        // record the read error hid.
        assert_eq!(root?, commit.root_id(), "{derive:?}");
        assert!(
            sub.load(&ctx, repo.repo_blobstore()).await.is_ok(),
            "{derive:?}: dir/sub's record should be stored"
        );
    }
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_read_error_checking_the_stored_root_is_repaired(fb: FacebookInit) -> Result<()> {
    let parent_files: Vec<(String, String)> = (0..3000)
        .map(|i| (format!("f{i}"), format!("{i}")))
        .chain([("dir/a".to_string(), "a".to_string())])
        .collect();
    for derive in DERIVE_MODES {
        // Given: a stored root that lacks the record of `dir`, which the
        // commit changes, and one of whose own shards fails to read once, so
        // the check of the stored root fails before it finds out what is
        // missing.
        let ctx = CoreContext::test_mock(fb);
        let (repo, hg_reads) = repo_recording_hg_reads(fb).await?;
        let commit =
            MappedCommit::with_files(&ctx, &repo, &parent_files, &[("dir/b", "b")]).await?;
        commit.store_root(&ctx, &repo).await?;
        let dir = commit.changed_dir(&ctx, &repo).await?;
        let shard = stored_shards(&ctx, &repo, &hg_reads, commit.root_id())
            .await?
            .into_iter()
            .next()
            .context("the child's root has a stored shard")?;
        repo.repo_blobstore()
            .unlink(&ctx, &dir.blobstore_key())
            .await?;
        hg_reads.fail_next_get(shard);

        // When: deriving the commit.
        let (root, _) = commit.derive(&ctx, &repo, &hg_reads, derive, true).await?;

        // Then: the failed check sends the stored root to the repair, which
        // stores the record of `dir`, and the commit maps to the stored root.
        assert_eq!(root?, commit.root_id(), "{derive:?}");
        assert!(
            dir.load(&ctx, repo.repo_blobstore()).await.is_ok(),
            "{derive:?}: the repair should store dir's record"
        );
    }
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_transient_repair_failure_fails_derivation(fb: FacebookInit) -> Result<()> {
    for derive in DERIVE_MODES {
        // Given: a stored root that lacks the record of `dir`, whose Hg tree
        // fails to read once, as a storage error does.
        let ctx = CoreContext::test_mock(fb);
        let (repo, hg_reads) = repo_recording_hg_reads(fb).await?;
        let commit = MappedCommit::new(&ctx, &repo).await?;
        commit.store_root(&ctx, &repo).await?;
        let dir = commit.changed_dir(&ctx, &repo).await?;
        repo.repo_blobstore()
            .unlink(&ctx, &dir.blobstore_key())
            .await?;
        hg_reads.fail_next_get(HgManifestId::new(dir.into_nodehash()).blobstore_key());

        // When: deriving the commit, then deriving it again.
        let (first, _) = commit.derive(&ctx, &repo, &hg_reads, derive, true).await?;
        let (second, _) = commit.derive(&ctx, &repo, &hg_reads, derive, true).await?;

        // Then: the repair's storage error fails the first derivation, as
        // other derived data types fail on one, rather than mapping the root
        // without its record for good; the retry repairs and maps it.
        assert!(first.is_err(), "{derive:?}: {first:?}");
        assert_eq!(second?, commit.root_id(), "{derive:?}");
        assert!(
            dir.load(&ctx, repo.repo_blobstore()).await.is_ok(),
            "{derive:?}: dir's record should be stored"
        );
    }
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_repair_whose_write_fails_fails_derivation(fb: FacebookInit) -> Result<()> {
    for derive in DERIVE_MODES {
        // Given: a stored root that lacks the record of `dir`, whose write
        // fails once, which in a batch happens when the write cache is
        // flushed.
        let ctx = CoreContext::test_mock(fb);
        let (repo, hg_reads) = repo_recording_hg_reads(fb).await?;
        let commit = MappedCommit::new(&ctx, &repo).await?;
        commit.store_root(&ctx, &repo).await?;
        let dir = commit.changed_dir(&ctx, &repo).await?;
        repo.repo_blobstore()
            .unlink(&ctx, &dir.blobstore_key())
            .await?;
        hg_reads.fail_next_put(dir.blobstore_key());

        // When: deriving the commit, then deriving it again.
        let (first, _) = commit.derive(&ctx, &repo, &hg_reads, derive, true).await?;
        let (second, _) = commit.derive(&ctx, &repo, &hg_reads, derive, true).await?;

        // Then: the failed write fails the repair, as a storage error does,
        // and the retry repairs and maps the stored root.
        let Err(err) = first else {
            bail!("{derive:?}: the first derivation should fail");
        };
        assert!(
            format!("{err:#}").contains("repairing the records root tree"),
            "{derive:?}: the first derivation should fail in the repair: {err:#}"
        );
        assert_eq!(second?, commit.root_id(), "{derive:?}");
        assert!(
            dir.load(&ctx, repo.repo_blobstore()).await.is_ok(),
            "{derive:?}: dir's record should be stored"
        );
    }
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_failed_filenode_overwrite_is_repaired_on_retry(fb: FacebookInit) -> Result<()> {
    for (derive, stage) in DERIVE_MODES
        .into_iter()
        .flat_map(|derive| [(derive, 0), (derive, 2)])
    {
        let case = format!("{derive:?}, stage {stage}");
        // Given: a stored root that lacks the record of `dir`, and a damaged
        // filenode of `dir/b`, which no build from Hg can read, so derivation
        // derives the commit from its file changes; the overwrite of that
        // filenode fails once.
        let ctx = CoreContext::test_mock(fb);
        let (repo, hg_reads) = repo_recording_hg_reads(fb).await?;
        let commit = MappedCommit::new(&ctx, &repo).await?;
        commit.store_root(&ctx, &repo).await?;
        let dir = commit.changed_dir(&ctx, &repo).await?;
        repo.repo_blobstore()
            .unlink(&ctx, &dir.blobstore_key())
            .await?;
        let (_, filenode) = commit
            .hg_root
            .find_entry(
                ctx.clone(),
                repo.repo_blobstore().clone(),
                MPath::new("dir/b")?,
            )
            .await?
            .and_then(Entry::into_leaf)
            .context("the child's Hg manifest has dir/b")?;
        let filenode_bytes = repo
            .repo_blobstore()
            .get(&ctx, &filenode.blobstore_key())
            .await?
            .context("dir/b's filenode is stored")?
            .into_bytes();
        garble(&ctx, &repo, &filenode.blobstore_key()).await?;
        hg_reads.fail_next_put(filenode.blobstore_key());

        // When: deriving the commit, then deriving it again.
        set_stage(stage);
        let first = commit.derive(&ctx, &repo, &hg_reads, derive, true).await;
        let second = commit.derive(&ctx, &repo, &hg_reads, derive, true).await;
        set_stage(0);
        let ((first, _), (second, _)) = (first?, second?);

        // Then: the failed overwrite fails the repair, and `dir`'s record,
        // written after the filenode, is still missing, so the retry repairs
        // again and replaces the damaged filenode.
        let Err(err) = first else {
            bail!("{case}: the first derivation should fail");
        };
        assert!(
            format!("{err:#}").contains("repairing the records root tree"),
            "{case}: the first derivation should fail in the repair: {err:#}"
        );
        assert_eq!(second.context(case.clone())?, commit.root_id(), "{case}");
        let stored_filenode = repo
            .repo_blobstore()
            .get(&ctx, &filenode.blobstore_key())
            .await?
            .with_context(|| format!("{case}: dir/b's filenode should be stored"))?
            .into_bytes();
        assert_eq!(
            stored_filenode, filenode_bytes,
            "{case}: storage should hold dir/b's filenode, not a damaged copy"
        );
    }
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_failed_record_overwrite_is_repaired_on_retry(fb: FacebookInit) -> Result<()> {
    for derive in DERIVE_MODES {
        let case = format!("{derive:?}");
        // Given, at stage 2: a commit that changes `dir` and `dir2`, whose
        // stored record of `dir` is damaged but decodes, and whose record of
        // `dir2` is lost with its Hg tree, so derivation derives the commit
        // from its file changes; the overwrite of `dir`'s record fails once.
        let ctx = CoreContext::test_mock(fb);
        let (repo, hg_reads) = repo_recording_hg_reads(fb).await?;
        let commit = MappedCommit::with_files(
            &ctx,
            &repo,
            &[("dir/a", "a"), ("dir2/c", "c")],
            &[("dir/b", "b"), ("dir2/d", "d")],
        )
        .await?;
        commit.store_root(&ctx, &repo).await?;
        let dir = commit.changed_dir(&ctx, &repo).await?;
        let dir2 = record_at(&ctx, &repo, commit.root_id(), "dir2").await?;
        let dir_bytes = repo
            .repo_blobstore()
            .get(&ctx, &dir.blobstore_key())
            .await?
            .context("dir's record is stored")?
            .into_bytes();
        let other_parent = HgNodeHash::from_static_str("1111111111111111111111111111111111111111")?;
        tamper_record(&ctx, &repo, dir, |manifest| {
            manifest.p1 = Some(other_parent);
        })
        .await?;
        repo.repo_blobstore()
            .unlink(&ctx, &dir2.blobstore_key())
            .await?;
        let dir2_hg_key = HgManifestId::new(dir2.into_nodehash()).blobstore_key();
        hg_reads.fail_next_put(dir.blobstore_key());

        // When: deriving the commit, then deriving it again.
        set_stage(2);
        let first = commit
            .derive_without(&ctx, &repo, &hg_reads, derive, vec![dir2_hg_key.clone()])
            .await;
        let second = commit
            .derive_without(&ctx, &repo, &hg_reads, derive, vec![dir2_hg_key])
            .await;
        set_stage(0);
        let ((first, _), (second, _)) = (first?, second?);

        // Then: the failed overwrite fails the repair, and `dir2`'s missing
        // record, written last, is still missing, so the retry repairs again
        // and replaces the damaged record of `dir`.
        let Err(err) = first else {
            bail!("{case}: the first derivation should fail");
        };
        assert!(
            format!("{err:#}").contains("repairing the records root tree"),
            "{case}: the first derivation should fail in the repair: {err:#}"
        );
        assert_eq!(second.context(case.clone())?, commit.root_id(), "{case}");
        let stored = repo
            .repo_blobstore()
            .get(&ctx, &dir.blobstore_key())
            .await?
            .with_context(|| format!("{case}: dir's record should be stored"))?
            .into_bytes();
        assert_eq!(
            stored, dir_bytes,
            "{case}: storage should hold dir's record, not the damaged copy"
        );
    }
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_storage_error_deriving_from_the_commit_fails_derivation(
    fb: FacebookInit,
) -> Result<()> {
    for (derive, stage) in DERIVE_MODES
        .into_iter()
        .flat_map(|derive| [(derive, 0), (derive, 1), (derive, 2)])
    {
        let case = format!("{derive:?}, stage {stage}");
        // Given: a stored root that lacks the record of `dir`, whose Hg tree
        // is not stored either, so that derivation falls back to deriving
        // from the commit's file changes, and whose write in that derivation
        // fails once, as a storage error does.
        let ctx = CoreContext::test_mock(fb);
        let (repo, hg_reads) = repo_recording_hg_reads(fb).await?;
        let commit = MappedCommit::new(&ctx, &repo).await?;
        commit.store_root(&ctx, &repo).await?;
        let dir = commit.changed_dir(&ctx, &repo).await?;
        repo.repo_blobstore()
            .unlink(&ctx, &dir.blobstore_key())
            .await?;
        let dir_hg_key = HgManifestId::new(dir.into_nodehash()).blobstore_key();
        hg_reads.fail_next_put(dir.blobstore_key());

        // When: deriving the commit, then deriving it again.
        set_stage(stage);
        let first = commit
            .derive_without(&ctx, &repo, &hg_reads, derive, vec![dir_hg_key.clone()])
            .await;
        let second = commit
            .derive_without(&ctx, &repo, &hg_reads, derive, vec![dir_hg_key])
            .await;
        set_stage(0);
        let ((first, _), (second, _)) = (first?, second?);

        // Then: the storage error fails the first derivation, rather than
        // mapping the root without its record, and the retry stores the
        // record and maps the stored root.
        let Err(err) = first else {
            bail!("{case}: the first derivation should fail");
        };
        assert!(
            format!("{err:#}").contains("repairing the records root tree"),
            "{case}: the first derivation should fail in the repair: {err:#}"
        );
        assert_eq!(second.context(case.clone())?, commit.root_id(), "{case}");
        assert!(
            dir.load(&ctx, repo.repo_blobstore()).await.is_ok(),
            "{case}: dir's record should be stored"
        );
    }
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_failed_write_of_an_earlier_commit_in_the_batch_is_not_the_repairs(
    fb: FacebookInit,
) -> Result<()> {
    // Given: in one batch, a commit with no stored root, built from Hg, whose
    // root record fails to be written, and its child, whose stored root lacks
    // the record of `dir` and so is repaired.
    let ctx = CoreContext::test_mock(fb);
    let (repo, hg_reads) = repo_recording_hg_reads(fb).await?;
    let commit = MappedCommit::new(&ctx, &repo).await?;
    let child = commit
        .child_with_files(&ctx, &repo, &[("dir/c", "c")])
        .await?;
    commit.store_root(&ctx, &repo).await?;
    child.store_root(&ctx, &repo).await?;
    repo.repo_blobstore()
        .unlink(&ctx, &commit.root_id().blobstore_key())
        .await?;
    let dir = child.changed_dir(&ctx, &repo).await?;
    repo.repo_blobstore()
        .unlink(&ctx, &dir.blobstore_key())
        .await?;
    hg_reads.fail_next_put(commit.root_id().blobstore_key());

    // When: deriving both in one batch.
    let result = repo
        .repo_derived_data()
        .manager()
        .derive_exactly_batch::<RootHgAugmentedManifestId>(
            &ctx,
            vec![commit.child, child.child],
            None,
        )
        .await;

    // Then: the batch fails on the failed write, which is not the repair's.
    let Err(err) = result else {
        bail!("the failed write should fail the batch");
    };
    assert!(
        !format!("{err:#}").contains("repairing the records root tree"),
        "the earlier commit's failed write is not counted as the repair's: {err:#}"
    );
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_read_error_on_a_root_shard_is_checked_again(fb: FacebookInit) -> Result<()> {
    let parent_files: Vec<(String, String)> = (0..3000)
        .map(|i| (format!("f{i}"), format!("{i}")))
        .collect();
    for derive in DERIVE_MODES {
        // Given: a complete stored root, one of whose own shards fails to
        // read once.
        let ctx = CoreContext::test_mock(fb);
        let (repo, hg_reads) = repo_recording_hg_reads(fb).await?;
        let commit =
            MappedCommit::with_files(&ctx, &repo, &parent_files, &[("dir/b", "b")]).await?;
        commit.store_root(&ctx, &repo).await?;
        let shard = stored_shards(&ctx, &repo, &hg_reads, commit.root_id())
            .await?
            .into_iter()
            .next()
            .context("the child's root has a stored shard")?;
        hg_reads.fail_next_get(shard);

        // When: deriving the commit.
        let (root, read) = commit.derive(&ctx, &repo, &hg_reads, derive, true).await?;

        // Then: the check is run again, finds the root complete, and maps it
        // without building from Hg.
        assert_eq!(root?, commit.root_id(), "{derive:?}");
        assert_eq!(read, Vec::<String>::new(), "{derive:?}");
    }
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_read_error_on_the_root_record_is_checked_again(fb: FacebookInit) -> Result<()> {
    for derive in DERIVE_MODES {
        for failed_reads in [1, 2] {
            // Given: a complete stored root whose own record fails to read
            // once, or twice.
            let case = format!("{derive:?}, {failed_reads} failed reads");
            let ctx = CoreContext::test_mock(fb);
            let (repo, hg_reads) = repo_recording_hg_reads(fb).await?;
            let commit = MappedCommit::new(&ctx, &repo).await?;
            commit.store_root(&ctx, &repo).await?;
            for _ in 0..failed_reads {
                hg_reads.fail_next_get(commit.root_id().blobstore_key());
            }

            // When: deriving the commit.
            let (root, read) = commit.derive(&ctx, &repo, &hg_reads, derive, true).await?;

            // Then: after one failed read, the check is run again and maps
            // the stored root without building from Hg. When the second read
            // fails too, whether a record is stored stays unknown, so the
            // commit is built from Hg.
            assert_eq!(root?, commit.root_id(), "{case}");
            if failed_reads == 1 {
                assert_eq!(read, Vec::<String>::new(), "{case}");
            } else {
                assert!(
                    read.iter().any(|key| key.ends_with(&commit.hg_root_key())),
                    "{case}: should build from Hg: {read:?}"
                );
            }
        }
    }
    Ok(())
}

/// How many reads of a key ending in `key` follow the first read of a key
/// ending in `after`.
fn reads_after(reads: &[String], key: &str, after: &str) -> usize {
    reads
        .iter()
        .skip_while(|read| !read.ends_with(after))
        .filter(|read| read.ends_with(key))
        .count()
}

#[mononoke::fbinit_test]
async fn test_read_error_checking_the_repaired_root_is_checked_again(
    fb: FacebookInit,
) -> Result<()> {
    for derive in DERIVE_MODES {
        let mut root_reads = Vec::new();
        for fail in [false, true] {
            // Given: a stored root that lacks the record of `dir`, which the
            // commit changes, so it is repaired from Hg; in the second case
            // its root record fails to read once after the repair has read
            // the root Hg tree.
            let case = format!("{derive:?}, read error {fail}");
            let ctx = CoreContext::test_mock(fb);
            let (repo, tracing) = repo_recording_hg_reads(fb).await?;
            let commit = MappedCommit::new(&ctx, &repo).await?;
            commit.store_root(&ctx, &repo).await?;
            let dir = commit.changed_dir(&ctx, &repo).await?;
            repo.repo_blobstore()
                .unlink(&ctx, &dir.blobstore_key())
                .await?;
            let root_key = commit.root_id().blobstore_key();
            if fail {
                tracing.fail_next_get_after(root_key.clone(), commit.hg_root_key());
            }
            tracing.tracing_gets();

            // When: deriving the commit.
            let root = derive.root(&ctx, &repo, commit.child).await?;

            // Then: the repair stores `dir`'s record and the commit maps to
            // the stored root.
            assert_eq!(root, commit.root_id(), "{case}");
            assert!(
                dir.load(&ctx, repo.repo_blobstore()).await.is_ok(),
                "{case}: the repair should store dir's record"
            );
            root_reads.push(reads_after(
                &tracing.tracing_gets(),
                &root_key,
                &commit.hg_root_key(),
            ));
        }

        // Then: after the read error, the check that follows the repair reads
        // the root record once more, rather than counting the repaired root
        // as unverified.
        assert_eq!(
            root_reads[1],
            root_reads[0] + 1,
            "{derive:?}: root record reads after the repair, without and with the read error"
        );
    }
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_own_record_without_hg_tree_is_rebuilt_from_the_commit(
    fb: FacebookInit,
) -> Result<()> {
    for (derive, stage, hg_root) in DERIVE_MODES.into_iter().flat_map(|derive| {
        [0, 1, 2]
            .into_iter()
            .flat_map(move |stage| [(derive, stage, true), (derive, stage, false)])
    }) {
        let case = format!("{derive:?}, stage {stage}, root Hg tree {hg_root}");
        // Given: a stored root that lacks the record of `dir`, whose Hg tree
        // is not stored either, as for a commit made at stage 2, which has no
        // Hg trees at all, or after a rollback from stage 2 before the
        // rebuild tool reaches the commit.
        let ctx = CoreContext::test_mock(fb);
        let (repo, hg_reads) = repo_recording_hg_reads(fb).await?;
        let commit = MappedCommit::new(&ctx, &repo).await?;
        commit.store_root(&ctx, &repo).await?;
        let dir = commit.changed_dir(&ctx, &repo).await?;
        let [(_, dir_record)] = commit
            .remove(&ctx, &repo, vec![dir.blobstore_key()])
            .await?
            .try_into()
            .map_err(|_| anyhow::anyhow!("one blob removed"))?;
        let mut removed = vec![HgManifestId::new(dir.into_nodehash()).blobstore_key()];
        if !hg_root {
            removed.push(commit.hg_root_key());
        }

        // When: deriving the commit.
        set_stage(stage);
        let derived = commit
            .derive_without(&ctx, &repo, &hg_reads, derive, removed)
            .await;
        set_stage(0);
        let (root, _) = derived?;

        // Then: no Hg tree can rebuild the record, so derivation falls back
        // to deriving the commit from its file changes and its parents, which
        // gives the stored root and stores the record it lacked, the same
        // record as before, at every stage.
        assert_eq!(root.context(case.clone())?, commit.root_id(), "{case}");
        let stored = repo
            .repo_blobstore()
            .get(&ctx, &dir.blobstore_key())
            .await?
            .with_context(|| format!("{case}: dir's record should be stored"))?
            .into_bytes();
        assert_eq!(
            stored, dir_record,
            "{case}: the record is the one it lacked"
        );
        let bonsai = commit.child.load(&ctx, repo.repo_blobstore()).await?;
        let derived_from_commit =
            derive_hg_augmented_manifest::derive_augmented_manifest_from_bonsai_changeset(
                &ctx,
                repo.repo_blobstore(),
                &bonsai,
                vec![commit.parent_root],
                &repo
                    .repo_derived_data()
                    .manager()
                    .derivation_context(None)
                    .restricted_paths(),
                None,
            )
            .await?;
        assert_eq!(
            derived_from_commit,
            commit.root_id(),
            "{case}: a normal derivation of the commit gives the same root"
        );
    }
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_own_record_rebuilt_under_another_root_maps_stored_root(
    fb: FacebookInit,
) -> Result<()> {
    for (derive, stage) in DERIVE_MODES
        .into_iter()
        .flat_map(|derive| [(derive, 0), (derive, 1), (derive, 2)])
    {
        let case = format!("{derive:?}, stage {stage}");
        // Given: a commit whose root is stored under a client-chosen id, as a
        // mirror upload stores it, so that deriving it from its file changes
        // gives another root, and whose stored root lacks the record of
        // `dir`, whose Hg tree is not stored either.
        let ctx = CoreContext::test_mock(fb);
        let (repo, hg_reads) = repo_recording_hg_reads(fb).await?;
        let parent = CreateCommitContext::new_root(&ctx, &repo)
            .add_file("dir/a", "a")
            .commit()
            .await?;
        let child = CreateCommitContext::new(&ctx, &repo, vec![parent])
            .add_file("dir/b", "b")
            .commit()
            .await?;
        let supplied = HgNodeHash::new(Sha1::from_byte_array([0xCD; 20]));
        fixtures::store_supplied_hg_root(&ctx, &repo, child, supplied).await?;
        let parent_root = repo
            .repo_derived_data()
            .derive::<RootHgAugmentedManifestId>(&ctx, parent, DerivationPriority::LOW)
            .await?
            .hg_augmented_manifest_id();
        let commit = MappedCommit {
            parent_root,
            child,
            hg_root: HgManifestId::new(supplied),
        };
        commit.store_root(&ctx, &repo).await?;
        let stored = commit.stored_root(&ctx, &repo).await?;
        let content_root = HgAugmentedManifestId::new(stored.computed_node_id);
        assert_ne!(
            content_root,
            commit.root_id(),
            "fixture: the client's id is not the content hash"
        );
        let dir = commit.changed_dir(&ctx, &repo).await?;
        repo.repo_blobstore()
            .unlink(&ctx, &dir.blobstore_key())
            .await?;
        let dir_hg_key = HgManifestId::new(dir.into_nodehash()).blobstore_key();

        // When: deriving the commit.
        set_stage(stage);
        let derived = commit
            .derive_without(&ctx, &repo, &hg_reads, derive, vec![dir_hg_key])
            .await;
        set_stage(0);
        let (root, _) = derived?;

        // Then: deriving from the file changes gives the content root, but
        // the commit keeps the tree its Hg changeset names, as a commit must
        // not get two trees, so nothing it built is stored and the stored
        // root is mapped, unchanged, without `dir`.
        assert_eq!(root.context(case.clone())?, commit.root_id(), "{case}");
        assert!(
            content_root
                .load(&ctx, repo.repo_blobstore())
                .await
                .is_err(),
            "{case}: the content root should not be stored"
        );
        assert!(
            dir.load(&ctx, repo.repo_blobstore()).await.is_err(),
            "{case}: dir's record should stay missing"
        );
        assert_eq!(
            commit.stored_root(&ctx, &repo).await?,
            stored,
            "{case}: the stored root is unchanged"
        );
    }
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_mapped_commit_without_stored_root(fb: FacebookInit) -> Result<()> {
    for (derive, stage, with_hg) in DERIVE_MODES.into_iter().flat_map(|derive| {
        [0, 1, 2]
            .into_iter()
            .flat_map(move |stage| [(derive, stage, true), (derive, stage, false)])
    }) {
        let case = format!("{derive:?}, stage {stage}, Hg {with_hg}");
        // Given: a mapped commit with no record stored under its root tree id,
        // with or without its root Hg manifest, as for a commit made at stage
        // 2 whose root record was lost.
        let ctx = CoreContext::test_mock(fb);
        let (repo, hg_reads) = repo_recording_hg_reads(fb).await?;
        let commit = MappedCommit::new(&ctx, &repo).await?;

        // When: deriving it.
        set_stage(stage);
        let derived = commit.derive(&ctx, &repo, &hg_reads, derive, with_hg).await;
        set_stage(0);
        let (root, _) = derived?;

        // Then: it builds from Hg when the Hg manifest is stored, and
        // otherwise derives from the commit's file changes, which gives the
        // same root; either stores the record under the root tree id.
        assert_eq!(root.context(case.clone())?, commit.root_id(), "{case}");
        let stored = commit.stored_root(&ctx, &repo).await?;
        assert_eq!(
            (stored.p1, stored.acl_manifest_directory_id),
            (Some(commit.parent_root.into_nodehash()), None),
            "{case}: the record is stored under the root tree id"
        );
    }
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_commit_without_stored_root_under_client_id_and_hg_tree(
    fb: FacebookInit,
) -> Result<()> {
    for (derive, stage) in DERIVE_MODES
        .into_iter()
        .flat_map(|derive| [(derive, 0), (derive, 2)])
    {
        let case = format!("{derive:?}, stage {stage}");
        // Given: a commit whose root tree is under a client-chosen id, as a
        // mirror upload stores it, with neither an augmented record nor an Hg
        // tree stored under that id.
        let ctx = CoreContext::test_mock(fb);
        let (repo, hg_reads) = repo_recording_hg_reads(fb).await?;
        let parent = CreateCommitContext::new_root(&ctx, &repo)
            .add_file("dir/a", "a")
            .commit()
            .await?;
        let child = CreateCommitContext::new(&ctx, &repo, vec![parent])
            .add_file("dir/b", "b")
            .commit()
            .await?;
        let supplied = HgNodeHash::new(Sha1::from_byte_array([0xCD; 20]));
        fixtures::store_supplied_hg_root(&ctx, &repo, child, supplied).await?;
        let parent_root = repo
            .repo_derived_data()
            .derive::<RootHgAugmentedManifestId>(&ctx, parent, DerivationPriority::LOW)
            .await?
            .hg_augmented_manifest_id();
        let commit = MappedCommit {
            parent_root,
            child,
            hg_root: HgManifestId::new(supplied),
        };

        // When: deriving it.
        set_stage(stage);
        let derived = commit.derive(&ctx, &repo, &hg_reads, derive, false).await;
        set_stage(0);
        let (root, _) = derived?;

        // Then: deriving from the commit's file changes gives another root
        // than the one its Hg changeset names, and a commit must not get two
        // trees, so derivation fails, saying why.
        let Err(err) = root else {
            bail!("{case}: derivation should fail");
        };
        let message = format!("{err:#}");
        assert!(
            message.contains("no augmented manifest is stored")
                && message.contains("not the one its Hg changeset names"),
            "{case}: the error should say why: {message}"
        );
        assert!(
            commit
                .root_id()
                .load(&ctx, repo.repo_blobstore())
                .await
                .is_err(),
            "{case}: nothing is stored under the client's id"
        );
    }
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_empty_commit_on_root_under_client_id(fb: FacebookInit) -> Result<()> {
    for (derive, with_hg) in cases() {
        // Given: a commit whose Hg root is stored under a client-chosen id,
        // as a mirror upload stores it, with its augmented manifest derived,
        // and an empty child with an uploaded Hg changeset, so the child's
        // root tree is that id.
        let ctx = CoreContext::test_mock(fb);
        let (repo, hg_reads) = repo_recording_hg_reads(fb).await?;
        let parent = CreateCommitContext::new_root(&ctx, &repo)
            .add_file("dir/a", "a")
            .commit()
            .await?;
        let supplied = HgNodeHash::new(Sha1::from_byte_array([0xAB; 20]));
        fixtures::store_supplied_hg_root(&ctx, &repo, parent, supplied).await?;
        repo.repo_derived_data()
            .derive::<RootHgAugmentedManifestId>(&ctx, parent, DerivationPriority::LOW)
            .await?;
        let stored = HgAugmentedManifestId::new(supplied)
            .load(&ctx, repo.repo_blobstore())
            .await?
            .augmented_manifest;
        assert_eq!(
            stored.hg_node_id, supplied,
            "fixture: stored under the client's id"
        );
        assert_ne!(
            stored.computed_node_id, supplied,
            "fixture: the client's id is not the content hash"
        );
        let child = CreateCommitContext::new(&ctx, &repo, vec![parent])
            .commit()
            .await?;
        fixtures::store_hg_changesets_as_uploaded(&ctx, &repo, vec![child]).await?;
        let commit = MappedCommit {
            parent_root: HgAugmentedManifestId::new(supplied),
            child,
            hg_root: HgManifestId::new(supplied),
        };

        // When: deriving the child.
        let (root, read) = commit
            .derive(&ctx, &repo, &hg_reads, derive, with_hg)
            .await?;
        let root = root?;

        // Then: it maps to the client's root directly, without reading an Hg
        // manifest, and the record stays as stored.
        assert_eq!(root, commit.root_id(), "{derive:?}, Hg {with_hg}");
        assert_eq!(read, Vec::<String>::new(), "{derive:?}, Hg {with_hg}");
        assert_eq!(
            commit.stored_root(&ctx, &repo).await?,
            stored,
            "{derive:?}, Hg {with_hg}"
        );
    }
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_mapped_commit_stored_root_with_a_corrupt_directory(fb: FacebookInit) -> Result<()> {
    for (derive, with_hg) in cases() {
        // Given: a stored root whose record of `dir` does not decode.
        let ctx = CoreContext::test_mock(fb);
        let (repo, hg_reads) = repo_recording_hg_reads(fb).await?;
        let commit = MappedCommit::new(&ctx, &repo).await?;
        commit.store_root(&ctx, &repo).await?;
        let dir_key = commit.changed_dir(&ctx, &repo).await?.blobstore_key();
        repo.repo_blobstore().unlink(&ctx, &dir_key).await?;
        repo.repo_blobstore()
            .put(&ctx, dir_key.clone(), BlobstoreBytes::from_bytes("garbage"))
            .await?;

        // When: deriving the commit.
        let (root, read) = commit
            .derive(&ctx, &repo, &hg_reads, derive, with_hg)
            .await?;

        // Then: the commit maps to the stored root without building from
        // Hg, and the corrupt record stays.
        assert_eq!(root?, commit.root_id(), "{derive:?}, Hg {with_hg}");
        assert_eq!(read, Vec::<String>::new(), "{derive:?}, Hg {with_hg}");
        let dir_bytes = repo
            .repo_blobstore()
            .get(&ctx, &dir_key)
            .await?
            .context("dir's record")?;
        assert_eq!(
            dir_bytes.into_raw_bytes(),
            Bytes::from_static(b"garbage"),
            "{derive:?}, Hg {with_hg}"
        );
    }
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_mapped_commit_whose_parent_lacks_a_directory(fb: FacebookInit) -> Result<()> {
    for (derive, missing, stage, own_missing) in DERIVE_MODES.into_iter().flat_map(|derive| {
        [
            ("dir record", 0),
            ("dir record", 1),
            ("dir record", 2),
            ("root record", 0),
            ("root record", 2),
        ]
        .into_iter()
        .flat_map(move |(missing, stage)| {
            [
                (derive, missing, stage, false),
                (derive, missing, stage, true),
            ]
        })
    }) {
        let case = format!(
            "{derive:?}, parent's {missing}, stage {stage}, own record and Hg tree missing {own_missing}"
        );
        // Given: a usable stored root whose parent's record of `dir`, which
        // the commit changes, or whose parent's whole root record, is
        // missing, and every Hg manifest; or, as well, the commit's own
        // record of `dir` and its Hg tree are missing, so that derivation
        // falls back to deriving from the commit's file changes.
        let ctx = CoreContext::test_mock(fb);
        let (repo, hg_reads) = repo_recording_hg_reads(fb).await?;
        let commit = MappedCommit::new(&ctx, &repo).await?;
        commit.store_root(&ctx, &repo).await?;
        let missing_key = match missing {
            "dir record" => record_at(&ctx, &repo, commit.parent_root, "dir")
                .await?
                .blobstore_key(),
            _ => commit.parent_root.blobstore_key(),
        };
        repo.repo_blobstore().unlink(&ctx, &missing_key).await?;
        let dir = commit.changed_dir(&ctx, &repo).await?;
        let dir_hg_key = HgManifestId::new(dir.into_nodehash()).blobstore_key();
        let removed = if own_missing {
            repo.repo_blobstore()
                .unlink(&ctx, &dir.blobstore_key())
                .await?;
            vec![dir_hg_key.clone()]
        } else {
            vec![]
        };

        // When: deriving the commit, then deriving it again.
        set_stage(stage);
        let first = commit
            .derive_without(&ctx, &repo, &hg_reads, derive, removed.clone())
            .await;
        let second = commit
            .derive_without(&ctx, &repo, &hg_reads, derive, removed)
            .await;
        set_stage(0);
        let ((first, read), (second, _)) = (first?, second?);

        // Then: neither the repair nor deriving from the commit's file
        // changes can build the commit without its parent's record, so, as
        // other derived data types do on a missing parent record, derivation
        // fails until the parent is repaired by hand. At stage 2 it finds
        // every tree of the commit in its augmented record and so reads no
        // Hg tree; before stage 2 it reads only the commit's own Hg trees.
        let own = |key: &String| key.ends_with(&commit.hg_root_key()) || key.ends_with(&dir_hg_key);
        if !own_missing {
            assert!(
                if stage == 2 {
                    read.is_empty()
                } else {
                    !read.is_empty() && read.iter().all(own)
                },
                "{case}: reads no Hg tree at stage 2, and only the commit's own before: {read:?}"
            );
        }
        for (attempt, result) in [("first", first), ("second", second)] {
            let Err(err) = result else {
                bail!("{case}: the {attempt} derivation should fail");
            };
            assert!(
                format!("{err:#}").contains("repairing the records root tree"),
                "{case}: the {attempt} derivation should fail in the repair: {err:#}"
            );
        }
    }
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_children_of_a_commit_rebuilt_from_its_file_changes(fb: FacebookInit) -> Result<()> {
    for (derive, stage) in DERIVE_MODES
        .into_iter()
        .flat_map(|derive| [(derive, 0), (derive, 2)])
    {
        let case = format!("{derive:?}, stage {stage}");
        // Given: a commit whose stored root lacks the record of `dir`, which
        // it changes, and whose Hg tree of `dir` is missing too, so no build
        // from Hg can rebuild the record; a child that changes `dir` again;
        // and a child that leaves `dir` unchanged, so its root shares that
        // record. Both children's stored roots are complete.
        let ctx = CoreContext::test_mock(fb);
        let (repo, hg_reads) = repo_recording_hg_reads(fb).await?;
        let parent = MappedCommit::new(&ctx, &repo).await?;
        let changes_dir = parent
            .child_with_files(&ctx, &repo, &[("dir/c", "c")])
            .await?;
        let keeps_dir = parent.child_with_files(&ctx, &repo, &[("e", "e")]).await?;
        for commit in [&parent, &changes_dir, &keeps_dir] {
            commit.store_root(&ctx, &repo).await?;
        }
        let dir = parent.changed_dir(&ctx, &repo).await?;
        repo.repo_blobstore()
            .unlink(&ctx, &dir.blobstore_key())
            .await?;
        let dir_hg_key = HgManifestId::new(dir.into_nodehash()).blobstore_key();

        // When: deriving the commit without that Hg tree, through the
        // manager so that it is mapped, then its children.
        set_stage(stage);
        let parent_root = parent
            .derive_without(&ctx, &repo, &hg_reads, Derive::Batch, vec![dir_hg_key])
            .await;
        let changes_dir_root = changes_dir
            .derive(&ctx, &repo, &hg_reads, derive, true)
            .await;
        let keeps_dir_root = keeps_dir.derive(&ctx, &repo, &hg_reads, derive, true).await;
        set_stage(0);
        let ((parent_root, _), (changes_dir_root, _), (keeps_dir_root, _)) =
            (parent_root?, changes_dir_root?, keeps_dir_root?);

        // Then: the commit maps to its stored root, with its own record
        // rebuilt from its file changes, so both children map to theirs,
        // including the one that reads that record as its parent's.
        assert_eq!(parent_root?, parent.root_id(), "{case}");
        assert_eq!(
            changes_dir_root.context(case.clone())?,
            changes_dir.root_id(),
            "{case}"
        );
        assert_eq!(keeps_dir_root?, keeps_dir.root_id(), "{case}");
    }
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_commit_with_root_under_client_id(fb: FacebookInit) -> Result<()> {
    for (derive, with_hg) in cases() {
        // Given: a commit whose Hg root is stored under a client-chosen id, as
        // a mirror upload stores it, with its augmented manifest stored under
        // that id as tree upload stores it, on a parent with another root.
        let ctx = CoreContext::test_mock(fb);
        let (repo, hg_reads) = repo_recording_hg_reads(fb).await?;
        let parent = CreateCommitContext::new_root(&ctx, &repo)
            .add_file("dir/a", "a")
            .commit()
            .await?;
        let child = CreateCommitContext::new(&ctx, &repo, vec![parent])
            .add_file("dir/b", "b")
            .commit()
            .await?;
        let supplied = HgNodeHash::new(Sha1::from_byte_array([0xCD; 20]));
        fixtures::store_supplied_hg_root(&ctx, &repo, child, supplied).await?;
        let parent_root = repo
            .repo_derived_data()
            .derive::<RootHgAugmentedManifestId>(&ctx, parent, DerivationPriority::LOW)
            .await?
            .hg_augmented_manifest_id();
        let commit = MappedCommit {
            parent_root,
            child,
            hg_root: HgManifestId::new(supplied),
        };
        commit.store_root(&ctx, &repo).await?;
        let stored = commit.stored_root(&ctx, &repo).await?;
        assert_ne!(
            stored.computed_node_id, supplied,
            "fixture: the client's id is not the content hash"
        );

        // When: deriving the child.
        let (root, read) = commit
            .derive(&ctx, &repo, &hg_reads, derive, with_hg)
            .await?;

        // Then: it maps to the client's root directly, without reading an Hg
        // manifest.
        assert_eq!(root?, commit.root_id(), "{derive:?}, Hg {with_hg}");
        assert_eq!(read, Vec::<String>::new(), "{derive:?}, Hg {with_hg}");
        assert_eq!(
            commit.stored_root(&ctx, &repo).await?,
            stored,
            "{derive:?}, Hg {with_hg}"
        );
    }
    Ok(())
}

fn set_restricted_paths_logging(on: bool) {
    set_restricted_paths_knobs(on, false);
}

/// Sets `scm/mononoke:hgmanifest_retirement_stage`, which decides whether a
/// repair reads Hg trees or stored augmented trees first.
fn set_stage(stage: i64) {
    override_just_knobs(JustKnobsInMemory::new(HashMap::from([(
        HGMANIFEST_RETIREMENT_STAGE.to_string(),
        KnobVal::Int(stage),
    )])));
}

/// Sets restricted-path recording, and whether a failed recording fails
/// derivation.
fn set_restricted_paths_knobs(logging: bool, fail_derivation: bool) {
    override_just_knobs(JustKnobsInMemory::new(HashMap::from([
        (
            "scm/mononoke:enabled_restricted_paths_access_logging".to_string(),
            KnobVal::Bool(logging),
        ),
        (
            "scm/mononoke:fail_derivation_on_restricted_manifest_id_store_error".to_string(),
            KnobVal::Bool(fail_derivation),
        ),
    ])));
}

fn restricted_paths_config(path: &str) -> Result<RestrictedPathsConfig> {
    restricted_paths_config_for(&[path])
}

fn restricted_paths_config_for(paths: &[&str]) -> Result<RestrictedPathsConfig> {
    let metadata = PathRestrictionMetadata {
        repo_region_acl: MononokeIdentity::from_legacy_type_data("REPO_REGION", "test_acl"),
        permission_request_group: None,
        rollout_allowlist_group: None,
        read_only: false,
    };
    Ok(RestrictedPathsConfig {
        path_restriction_metadata: paths
            .iter()
            .map(|path| Ok((NonRootMPath::new(path)?, metadata.clone())))
            .collect::<Result<_>>()?,
        ..Default::default()
    })
}

/// A repo where `path` is a restricted root that is not read-only, so
/// derivation records its augmented manifest ids, and which records its reads.
async fn repo_restricting(
    fb: FacebookInit,
    path: &str,
) -> Result<(Repo, Arc<TracingBlobstore<Memblob>>)> {
    repo_restricting_paths(fb, &[path]).await
}

async fn repo_restricting_paths(
    fb: FacebookInit,
    paths: &[&str],
) -> Result<(Repo, Arc<TracingBlobstore<Memblob>>)> {
    let config = restricted_paths_config_for(paths)?;
    let tracing = Arc::new(TracingBlobstore::new(Memblob::default()));
    let repo = TestRepoFactory::new(fb)?
        .with_blobstore(tracing.clone())
        .with_config_override(move |cfg| cfg.restricted_paths_config = config)
        .build()
        .await?;
    Ok((repo, tracing))
}

#[mononoke::fbinit_test]
async fn test_mapped_commit_stored_root_records_restricted_directories(
    fb: FacebookInit,
) -> Result<()> {
    for derive in DERIVE_MODES {
        // Given: a stored root, stored without recording its restricted
        // directories, for a commit whose `dir` is restricted.
        let ctx = CoreContext::test_mock(fb);
        let (repo, _) = repo_restricting(fb, "dir").await?;
        set_restricted_paths_logging(false);
        let commit = MappedCommit::new(&ctx, &repo).await?;
        commit.store_root(&ctx, &repo).await?;
        commit
            .remove(&ctx, &repo, vec![commit.hg_root_key()])
            .await?;
        set_restricted_paths_logging(true);

        // When: deriving the commit, which uses the stored root.
        derive.root(&ctx, &repo, commit.child).await?;

        // Then: the stored root's `dir` is recorded, as mapping at upload
        // records it.
        let dir = commit
            .root_id()
            .find_entry(
                ctx.clone(),
                repo.repo_blobstore().clone(),
                MPath::new("dir")?,
            )
            .await?
            .and_then(Entry::into_tree)
            .context("the child's root has dir")?;
        let recorded: Vec<_> = repo
            .restricted_paths()
            .config_based()
            .manifest_id_store()
            .get_all_entries(&ctx)
            .await?
            .into_iter()
            .filter(|entry| entry.manifest_type == ManifestType::HgAugmented)
            .collect();
        assert_eq!(
            recorded,
            vec![RestrictedPathManifestIdEntry::new(
                ManifestType::HgAugmented,
                dir.to_string().into(),
                RepoPath::dir("dir")?,
            )?],
            "{derive:?}: only the stored root's dir is recorded"
        );
    }
    Ok(())
}

/// The augmented restricted-path entries recorded in `repo`.
async fn recorded_restricted_paths(
    ctx: &CoreContext,
    repo: &Repo,
) -> Result<Vec<RestrictedPathManifestIdEntry>> {
    let mut recorded: Vec<_> = repo
        .restricted_paths()
        .config_based()
        .manifest_id_store()
        .get_all_entries(ctx)
        .await?
        .into_iter()
        .filter(|entry| entry.manifest_type == ManifestType::HgAugmented)
        .collect();
    recorded.sort();
    Ok(recorded)
}

/// The entry that records the directory at `path` of `commit`, found in its
/// Hg manifest, whose ids are the augmented records' ids.
async fn restricted_entry(
    ctx: &CoreContext,
    repo: &Repo,
    commit: &MappedCommit,
    path: &str,
) -> Result<RestrictedPathManifestIdEntry> {
    let hg_dir = commit
        .hg_root
        .find_entry(
            ctx.clone(),
            repo.repo_blobstore().clone(),
            MPath::new(path)?,
        )
        .await?
        .and_then(Entry::into_tree)
        .with_context(|| format!("the child's Hg root has {path}"))?;
    RestrictedPathManifestIdEntry::new(
        ManifestType::HgAugmented,
        HgAugmentedManifestId::from(hg_dir).to_string().into(),
        RepoPath::dir(path)?,
    )
}

#[mononoke::fbinit_test]
async fn test_mapped_commit_whose_shared_restricted_directory_is_damaged(
    fb: FacebookInit,
) -> Result<()> {
    for (derive, with_hg) in cases() {
        // Given: a usable stored root whose restricted `shared`, which the
        // commit shares unchanged with its parent, has lost its record.
        let ctx = CoreContext::test_mock(fb);
        let (repo, hg_reads) = repo_restricting(fb, "shared").await?;
        set_restricted_paths_logging(false);
        let commit = MappedCommit::with_files(
            &ctx,
            &repo,
            &[("dir/a", "a"), ("shared/s", "s")],
            &[("dir/b", "b")],
        )
        .await?;
        commit.store_root(&ctx, &repo).await?;
        let shared = commit
            .root_id()
            .find_entry(
                ctx.clone(),
                repo.repo_blobstore().clone(),
                MPath::new("shared")?,
            )
            .await?
            .and_then(Entry::into_tree)
            .context("the child's root has shared")?;
        let expected = restricted_entry(&ctx, &repo, &commit, "shared").await?;
        repo.repo_blobstore()
            .unlink(&ctx, &shared.blobstore_key())
            .await?;
        set_restricted_paths_knobs(true, true);

        // When: deriving the commit, with failed recordings failing
        // derivation.
        let (root, read) = commit
            .derive(&ctx, &repo, &hg_reads, derive, with_hg)
            .await?;

        // Then: it maps to the stored root, accepted without building from
        // Hg: the only Hg manifests it reads are on the way to `shared`.
        // With them, `shared` is recorded under its Hg id, which is its
        // augmented id; without them, nothing is recorded.
        let case = format!("{derive:?}, Hg {with_hg}");
        assert_eq!(root?, commit.root_id(), "{case}");
        let walk = [
            commit.hg_root_key(),
            HgManifestId::new(shared.into_nodehash()).blobstore_key(),
        ];
        assert!(
            read.iter()
                .all(|key| walk.iter().any(|walked| key.ends_with(walked))),
            "{case}: read {read:?}"
        );
        let recorded = recorded_restricted_paths(&ctx, &repo).await?;
        if with_hg {
            assert_eq!(recorded, vec![expected], "{case}");
        } else {
            assert_eq!(recorded, vec![], "{case}");
        }
    }
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_read_error_finding_restricted_directories_in_hg_fails_when_writes_must_fail(
    fb: FacebookInit,
) -> Result<()> {
    for derive in DERIVE_MODES {
        // Given: a usable stored root whose restricted `shared`, which the
        // commit shares unchanged with its parent, has lost its record, and
        // whose root Hg tree fails to read once.
        let ctx = CoreContext::test_mock(fb);
        let (repo, hg_reads) = repo_restricting(fb, "shared").await?;
        set_restricted_paths_logging(false);
        let commit = MappedCommit::with_files(
            &ctx,
            &repo,
            &[("dir/a", "a"), ("shared/s", "s")],
            &[("dir/b", "b")],
        )
        .await?;
        commit.store_root(&ctx, &repo).await?;
        let shared = record_at(&ctx, &repo, commit.root_id(), "shared").await?;
        let expected = restricted_entry(&ctx, &repo, &commit, "shared").await?;
        repo.repo_blobstore()
            .unlink(&ctx, &shared.blobstore_key())
            .await?;
        set_restricted_paths_knobs(true, true);
        hg_reads.fail_next_get(commit.hg_root_key());

        // When: deriving the commit, then deriving it again.
        let first = derive.root(&ctx, &repo, commit.child).await;
        let second = derive.root(&ctx, &repo, commit.child).await;

        // Then: the read error fails the first derivation, as failed
        // recordings do with this knob on, and the retry records `shared`.
        assert!(first.is_err(), "{derive:?}: {first:?}");
        assert_eq!(second?, commit.root_id(), "{derive:?}");
        assert_eq!(
            recorded_restricted_paths(&ctx, &repo).await?,
            vec![expected],
            "{derive:?}"
        );
    }
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_undecodable_hg_tree_finding_restricted_directories_does_not_fail_derivation(
    fb: FacebookInit,
) -> Result<()> {
    for derive in DERIVE_MODES {
        // Given: a usable stored root whose restricted `shared`, which the
        // commit shares unchanged with its parent, has lost its record, and
        // whose root Hg tree does not decode, with failed recordings failing
        // derivation.
        let ctx = CoreContext::test_mock(fb);
        let (repo, _) = repo_restricting(fb, "shared").await?;
        set_restricted_paths_logging(false);
        let commit = MappedCommit::with_files(
            &ctx,
            &repo,
            &[("dir/a", "a"), ("shared/s", "s")],
            &[("dir/b", "b")],
        )
        .await?;
        commit.store_root(&ctx, &repo).await?;
        let shared = record_at(&ctx, &repo, commit.root_id(), "shared").await?;
        repo.repo_blobstore()
            .unlink(&ctx, &shared.blobstore_key())
            .await?;
        garble(&ctx, &repo, &commit.hg_root_key()).await?;
        set_restricted_paths_knobs(true, true);

        // When: deriving the commit.
        let root = derive.root(&ctx, &repo, commit.child).await?;

        // Then: a damaged Hg tree is damage, not a storage error, so the
        // commit maps to the stored root with nothing recorded rather than
        // failing on every retry.
        assert_eq!(root, commit.root_id(), "{derive:?}");
        assert_eq!(
            recorded_restricted_paths(&ctx, &repo).await?,
            vec![],
            "{derive:?}"
        );
    }
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_mapped_commit_with_an_undecodable_root_records_restricted_directories(
    fb: FacebookInit,
) -> Result<()> {
    for derive in DERIVE_MODES {
        // Given: a stored root that does not decode, for a commit that
        // changes the restricted `dir`.
        let ctx = CoreContext::test_mock(fb);
        let (repo, _) = repo_restricting(fb, "dir").await?;
        set_restricted_paths_logging(false);
        let commit = MappedCommit::new(&ctx, &repo).await?;
        commit.store_root(&ctx, &repo).await?;
        garble(&ctx, &repo, &commit.root_id().blobstore_key()).await?;
        set_restricted_paths_logging(true);

        // When: deriving the commit.
        let root = derive.root(&ctx, &repo, commit.child).await?;

        // Then: it maps to the stored root, and records `dir` under the id
        // of its Hg tree, as derivation from Hg records it.
        assert_eq!(root, commit.root_id(), "{derive:?}");
        assert_eq!(
            recorded_restricted_paths(&ctx, &repo).await?,
            vec![restricted_entry(&ctx, &repo, &commit, "dir").await?],
            "{derive:?}"
        );
    }
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_undecodable_shard_on_the_walk_to_a_restricted_directory(
    fb: FacebookInit,
) -> Result<()> {
    // `big`'s map inlines its children in byte order up to its weight limit
    // of 2000 entries, so the 1990 entries under `c` fill it and the child
    // under `d`, which holds `dir`, is stored as a separate shard.
    let parent_files: Vec<(String, String)> = (0..1990)
        .map(|i| (format!("big/c{i}"), format!("{i}")))
        .chain((0..20).map(|i| (format!("big/d{i}"), format!("{i}"))))
        .chain([("big/dir/a".to_string(), "a".to_string())])
        .collect();
    for derive in DERIVE_MODES {
        // Given: a usable stored root whose `big`, which the commit shares
        // unchanged with its parent and which holds the restricted
        // `big/dir`, has shards that do not decode.
        let ctx = CoreContext::test_mock(fb);
        let (repo, tracing) = repo_restricting(fb, "big/dir").await?;
        set_restricted_paths_logging(false);
        let commit = MappedCommit::with_files(&ctx, &repo, &parent_files, &[("c", "c")]).await?;
        commit.store_root(&ctx, &repo).await?;
        let expected = restricted_entry(&ctx, &repo, &commit, "big/dir").await?;
        tracing.tracing_gets();
        commit
            .root_id()
            .find_entry(
                ctx.clone(),
                repo.repo_blobstore().clone(),
                MPath::new("big/dir")?,
            )
            .await?
            .context("the child's root has big/dir")?;
        let shards: Vec<String> = tracing
            .tracing_gets()
            .into_iter()
            .filter(|key| key.contains("map2node"))
            .filter_map(|key| key.split_once('.').map(|(_repo, key)| key.to_string()))
            .collect();
        anyhow::ensure!(!shards.is_empty(), "the walk to big/dir reads a shard");
        for shard in shards {
            garble(&ctx, &repo, &shard).await?;
        }
        set_restricted_paths_knobs(true, true);

        // When: deriving the commit, with failed recordings failing
        // derivation.
        let root = derive.root(&ctx, &repo, commit.child).await;

        // Then: the damage is the stored root's, not a storage error, so it
        // does not fail derivation; `big/dir` is recorded from the Hg
        // manifest.
        assert_eq!(root?, commit.root_id(), "{derive:?}");
        assert_eq!(
            recorded_restricted_paths(&ctx, &repo).await?,
            vec![expected],
            "{derive:?}"
        );
    }
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_read_error_in_a_restricted_directory(fb: FacebookInit) -> Result<()> {
    for (derive, fail_derivation) in DERIVE_MODES
        .into_iter()
        .flat_map(|derive| [(derive, false), (derive, true)])
    {
        // Given: a usable stored root whose restricted `shared`, which the
        // commit shares unchanged with its parent, fails to read once.
        let ctx = CoreContext::test_mock(fb);
        let (repo, tracing) = repo_restricting(fb, "shared").await?;
        set_restricted_paths_logging(false);
        let commit = MappedCommit::with_files(
            &ctx,
            &repo,
            &[("dir/a", "a"), ("shared/s", "s")],
            &[("dir/b", "b")],
        )
        .await?;
        commit.store_root(&ctx, &repo).await?;
        let shared = commit
            .root_id()
            .find_entry(
                ctx.clone(),
                repo.repo_blobstore().clone(),
                MPath::new("shared")?,
            )
            .await?
            .and_then(Entry::into_tree)
            .context("the child's root has shared")?;
        set_restricted_paths_knobs(true, fail_derivation);
        tracing.fail_next_get(shared.blobstore_key());

        // When: deriving the commit.
        let result = derive.root(&ctx, &repo, commit.child).await;

        // Then: the read error fails derivation exactly when failed
        // recordings do.
        let case = format!("{derive:?}, fail derivation {fail_derivation}");
        match result {
            Ok(root) => {
                assert!(!fail_derivation, "{case}: should fail");
                assert_eq!(root, commit.root_id(), "{case}");
            }
            Err(err) => {
                assert!(fail_derivation, "{case}: got {err:#}");
                assert!(
                    format!("{err:#}")
                        .contains(&format!("reading {} failed", shared.blobstore_key())),
                    "{case}: got {err:#}"
                );
            }
        }
    }
    Ok(())
}

/// The writers that record every restricted directory of a root built outside
/// derivation.
#[derive(Clone, Copy, Debug)]
enum RestrictedPathsWriter {
    Derive(Derive),
    UploadMapping,
    Backfill,
}

const RESTRICTED_PATHS_WRITERS: [RestrictedPathsWriter; 4] = [
    RestrictedPathsWriter::Derive(Derive::Single),
    RestrictedPathsWriter::Derive(Derive::Batch),
    RestrictedPathsWriter::UploadMapping,
    RestrictedPathsWriter::Backfill,
];

impl RestrictedPathsWriter {
    async fn write(
        self,
        ctx: &CoreContext,
        repo: &Repo,
        commit: &MappedCommit,
    ) -> Result<HgAugmentedManifestId> {
        let manager = repo.repo_derived_data().manager();
        match self {
            Self::Derive(derive) => derive.root(ctx, repo, commit.child).await,
            Self::UploadMapping => {
                let hg_cs_id = repo
                    .bonsai_hg_mapping()
                    .get_hg_from_bonsai(ctx, commit.child)
                    .await?
                    .context("missing child Hg changeset")?;
                RootHgAugmentedManifestId::new(commit.root_id())
                    .store_prebuilt_mapping(
                        ctx,
                        &manager.derivation_context(None),
                        hg_cs_id,
                        commit.child,
                    )
                    .await?;
                Ok(commit.root_id())
            }
            Self::Backfill => Ok(manager
                .unsafe_derive_untopologically::<RootHgAugmentedManifestId>(ctx, commit.child, None)
                .await?
                .hg_augmented_manifest_id()),
        }
    }
}

/// What a commit's augmented derivation leaves behind: its root, the record
/// under it, its ACL manifest and the restricted directories it recorded.
#[derive(Debug, PartialEq)]
struct DerivedRestrictedCommit {
    root: HgAugmentedManifestId,
    record: ShardedHgAugmentedManifest,
    acl_root: RootAclManifestId,
    recorded: Vec<RestrictedPathManifestIdEntry>,
}

impl DerivedRestrictedCommit {
    async fn read(
        ctx: &CoreContext,
        repo: &Repo,
        commit: &MappedCommit,
        root: HgAugmentedManifestId,
    ) -> Result<Self> {
        let mut recorded: Vec<_> = repo
            .restricted_paths()
            .config_based()
            .manifest_id_store()
            .get_all_entries(ctx)
            .await?
            .into_iter()
            .filter(|entry| entry.manifest_type == ManifestType::HgAugmented)
            .collect();
        recorded.sort();
        Ok(Self {
            root,
            record: root
                .load(ctx, repo.repo_blobstore())
                .await?
                .augmented_manifest,
            acl_root: repo
                .repo_derived_data()
                .manager()
                .fetch_derived::<RootAclManifestId>(ctx, commit.child, None)
                .await?
                .context("missing child ACL manifest")?,
            recorded,
        })
    }
}

/// A commit that changes the type of the restricted root `secret`, or deletes
/// it, and also changes the restricted root `other`. Derivation from Hg records
/// only the restricted directories a commit changes, so each case changes every
/// restricted root that is a directory in the child.
struct PathTypeChange {
    name: &'static str,
    parent_files: &'static [(&'static str, &'static str)],
    child_deletions: &'static [&'static str],
    child_files: &'static [(&'static str, &'static str)],
}

const PATH_TYPE_CHANGES: [PathTypeChange; 3] = [
    PathTypeChange {
        name: "restricted directory replaced by a file",
        parent_files: &[("secret/a", "a"), ("other/o", "o")],
        child_deletions: &[],
        child_files: &[("secret", "now a file"), ("other/p", "p")],
    },
    PathTypeChange {
        name: "file replaced by a restricted directory",
        parent_files: &[("secret", "a file"), ("other/o", "o")],
        child_deletions: &["secret"],
        child_files: &[("secret/a", "a"), ("other/p", "p")],
    },
    PathTypeChange {
        name: "restricted directory deleted",
        parent_files: &[("secret/a", "a"), ("other/o", "o")],
        child_deletions: &["secret/a"],
        child_files: &[("other/p", "p")],
    },
];

impl PathTypeChange {
    /// Creates the commit in a new repo where `secret` and `other` are
    /// writable restricted roots, with nothing recorded yet.
    async fn create(&self, fb: FacebookInit, ctx: &CoreContext) -> Result<(Repo, MappedCommit)> {
        let (repo, _) = repo_restricting_paths(fb, &["secret", "other"]).await?;
        set_restricted_paths_logging(false);
        let commit = MappedCommit::with_changes(
            ctx,
            &repo,
            self.parent_files,
            self.child_deletions,
            self.child_files,
        )
        .await?;
        Ok((repo, commit))
    }
}

#[mononoke::fbinit_test]
async fn test_restricted_root_whose_type_changes_is_recorded_as_derivation_records_it(
    fb: FacebookInit,
) -> Result<()> {
    for change in &PATH_TYPE_CHANGES {
        for writer in RESTRICTED_PATHS_WRITERS {
            for fail_derivation in [false, true] {
                let case = format!(
                    "{}, {writer:?}, fail derivation {fail_derivation}",
                    change.name
                );
                let ctx = CoreContext::test_mock(fb);

                // Given: the commit derived from its Hg manifest, as every
                // mapped commit was before stored roots were used.
                let (canonical_repo, canonical_commit) = change.create(fb, &ctx).await?;
                set_restricted_paths_knobs(true, fail_derivation);
                let canonical_root = Derive::Single
                    .root(&ctx, &canonical_repo, canonical_commit.child)
                    .await?;
                let expected = DerivedRestrictedCommit::read(
                    &ctx,
                    &canonical_repo,
                    &canonical_commit,
                    canonical_root,
                )
                .await?;
                assert!(
                    !expected.recorded.is_empty(),
                    "{case}: derivation from Hg records the changed other"
                );

                // When: the same commit, its root stored as tree upload
                // stores it, goes through a writer that records every
                // restricted directory of that root.
                let (repo, commit) = change.create(fb, &ctx).await?;
                commit.store_root(&ctx, &repo).await?;
                set_restricted_paths_knobs(true, fail_derivation);
                let root = writer
                    .write(&ctx, &repo, &commit)
                    .await
                    .with_context(|| format!("{case}: the writer failed"))?;

                // Then: it records what derivation from Hg records, with the
                // same root, record and ACL manifest.
                assert_eq!(
                    DerivedRestrictedCommit::read(&ctx, &repo, &commit, root).await?,
                    expected,
                    "{case}"
                );
            }
        }
    }
    Ok(())
}

/// A manifest-id store whose writes fail.
struct FailingManifestIdStore;

#[async_trait]
impl RestrictedPathsManifestIdStore for FailingManifestIdStore {
    async fn add_entry(
        &self,
        _ctx: &CoreContext,
        _entry: RestrictedPathManifestIdEntry,
    ) -> Result<bool> {
        bail!("the manifest-id store is down")
    }

    async fn add_entries(
        &self,
        _ctx: &CoreContext,
        _entries: &[RestrictedPathManifestIdEntry],
    ) -> Result<bool> {
        bail!("the manifest-id store is down")
    }

    async fn get_paths_by_manifest_id(
        &self,
        _ctx: &CoreContext,
        _manifest_id: &RestrictedManifestId,
        _manifest_type: &ManifestType,
    ) -> Result<Vec<NonRootMPath>> {
        Ok(vec![])
    }

    async fn get_all_entries(
        &self,
        _ctx: &CoreContext,
    ) -> Result<Vec<RestrictedPathManifestIdEntry>> {
        Ok(vec![])
    }

    async fn get_entries_by_id(
        &self,
        _ctx: &CoreContext,
        _min_id: u64,
    ) -> Result<Vec<RestrictedPathManifestIdEntry>> {
        Ok(vec![])
    }

    async fn get_all_paths_by_manifest_id(
        &self,
        _ctx: &CoreContext,
        _manifest_id: &RestrictedManifestId,
    ) -> Result<Vec<(ManifestType, NonRootMPath)>> {
        Ok(vec![])
    }

    async fn delete_by_manifest_id(
        &self,
        _ctx: &CoreContext,
        _manifest_id: &RestrictedManifestId,
    ) -> Result<u64> {
        Ok(0)
    }

    fn repo_id(&self) -> RepositoryId {
        RepositoryId::new(0)
    }
}

#[mononoke::fbinit_test]
async fn test_mapped_commit_fails_when_a_restricted_directory_write_must_fail(
    fb: FacebookInit,
) -> Result<()> {
    for derive in DERIVE_MODES {
        // Given: a usable stored root whose `dir` is restricted, in a repo
        // whose manifest-id store writes fail, with the JustKnob that makes
        // such failures fail derivation on.
        let ctx = CoreContext::test_mock(fb);
        let config_based = Arc::new(RestrictedPathsConfigBased::new(
            restricted_paths_config("dir")?,
            Arc::new(FailingManifestIdStore),
            None,
        ));
        let throwaway: Repo = test_repo_factory::build_empty(fb).await?;
        let restricted_paths = Arc::new(RestrictedPaths::new(
            "repo".to_string(),
            config_based,
            DummyAclProvider::new(fb)?,
            MononokeScubaSampleBuilder::with_discard(),
            throwaway.repo_derived_data_arc(),
        )?);
        let repo: Repo = TestRepoFactory::new(fb)?
            .with_restricted_paths(restricted_paths)
            .build()
            .await?;
        set_restricted_paths_logging(false);
        let commit = MappedCommit::new(&ctx, &repo).await?;
        commit.store_root(&ctx, &repo).await?;
        override_just_knobs(JustKnobsInMemory::new(HashMap::from([
            (
                "scm/mononoke:enabled_restricted_paths_access_logging".to_string(),
                KnobVal::Bool(true),
            ),
            (
                "scm/mononoke:fail_derivation_on_restricted_manifest_id_store_error".to_string(),
                KnobVal::Bool(true),
            ),
        ])));

        // When: deriving the commit.
        let result = derive.root(&ctx, &repo, commit.child).await;

        // Then: the failed write fails derivation.
        let err = result.expect_err("the write failure should fail derivation");
        assert!(
            format!("{err:#}").contains("Failed to track restricted paths"),
            "{derive:?}: got {err:#}"
        );
    }
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_unmapped_commit_derives_from_bonsai(fb: FacebookInit) -> Result<()> {
    for derive in DERIVE_MODES {
        let ctx = CoreContext::test_mock(fb);
        let repo: Repo = test_repo_factory::build_empty(fb).await?;
        let parent = CreateCommitContext::new_root(&ctx, &repo)
            .add_file("dir/a", "a")
            .commit()
            .await?;
        let child = CreateCommitContext::new(&ctx, &repo, vec![parent])
            .add_file("dir/b", "b")
            .commit()
            .await?;
        let parent_root = repo
            .repo_derived_data()
            .derive::<RootHgAugmentedManifestId>(&ctx, parent, DerivationPriority::LOW)
            .await?
            .hg_augmented_manifest_id();

        let root = derive.root(&ctx, &repo, child).await?;

        assert!(
            repo.bonsai_hg_mapping()
                .get_hg_from_bonsai(&ctx, child)
                .await?
                .is_none(),
            "{derive:?}: deriving the augmented manifest maps no Hg changeset"
        );
        let expected =
            derive_hg_augmented_manifest::derive_augmented_manifest_from_bonsai_changeset(
                &ctx,
                repo.repo_blobstore(),
                &child.load(&ctx, repo.repo_blobstore()).await?,
                vec![parent_root],
                repo.restricted_paths().config_based(),
                None,
            )
            .await?;
        assert_eq!(
            root, expected,
            "{derive:?}: an unmapped commit is built from its Bonsai changes"
        );
    }
    Ok(())
}

/// Records a build from Hg reads, damaged so that no retry of that build can
/// rebuild them.
#[derive(Clone, Copy, Debug)]
enum Unrebuildable {
    /// The Hg filenode of a file in the record the root lacks does not decode.
    UndecodableFilenode,
    /// That file's content is not stored.
    MissingFileContent,
    /// That file's content is stored in chunks, one of which is missing, and
    /// its content metadata is not stored.
    MissingContentChunk,
    /// That file's content metadata does not decode.
    UndecodableContentMetadata,
    /// That file's content metadata decodes but holds an impossible size.
    ImpossibleContentMetadata,
    /// That file's content does not decode, and its content metadata is not
    /// stored.
    UndecodableContentWithoutMetadata,
    /// That file's content is stored in chunks, one of which does not decode,
    /// and its content metadata is not stored.
    UndecodableContentChunkWithoutMetadata,
    /// That file's content is stored in chunks, one of whose pointers decodes
    /// but holds an impossible size, and its content metadata is not stored.
    ImpossibleChunkSize,
    /// The Hg tree of the record the root lacks holds another tree.
    HgTreeUnderAnotherId,
    /// That Hg tree's contents do not parse.
    UnparsableHgTree,
}

impl Unrebuildable {
    /// Whether deriving the commit from its file changes rebuilds the record
    /// despite this damage. It does not read the Hg tree, and it writes the
    /// file's Hg filenode, but it reads the file's content from storage.
    fn rebuilt_from_commit(self) -> bool {
        match self {
            Self::HgTreeUnderAnotherId | Self::UnparsableHgTree | Self::UndecodableFilenode => true,
            Self::MissingFileContent
            | Self::MissingContentChunk
            | Self::UndecodableContentMetadata
            | Self::ImpossibleContentMetadata
            | Self::UndecodableContentWithoutMetadata
            | Self::UndecodableContentChunkWithoutMetadata
            | Self::ImpossibleChunkSize => false,
        }
    }
}

#[mononoke::fbinit_test]
async fn test_unrebuildable_file_or_hg_tree(fb: FacebookInit) -> Result<()> {
    for damage in [
        Unrebuildable::UndecodableFilenode,
        Unrebuildable::MissingFileContent,
        Unrebuildable::MissingContentChunk,
        Unrebuildable::UndecodableContentMetadata,
        Unrebuildable::ImpossibleContentMetadata,
        Unrebuildable::UndecodableContentWithoutMetadata,
        Unrebuildable::UndecodableContentChunkWithoutMetadata,
        Unrebuildable::ImpossibleChunkSize,
        Unrebuildable::HgTreeUnderAnotherId,
        Unrebuildable::UnparsableHgTree,
    ] {
        for (derive, stage) in DERIVE_MODES
            .into_iter()
            .flat_map(|derive| [(derive, 0), (derive, 2)])
        {
            // Given: a stored root that lacks the record of `dir`, which the
            // commit changes, and a record its repair reads that is damaged.
            let ctx = CoreContext::test_mock(fb);
            let (repo, hg_reads) = repo_recording_hg_reads(fb).await?;
            let commit = MappedCommit::new(&ctx, &repo).await?;
            commit.store_root(&ctx, &repo).await?;
            let dir = commit.changed_dir(&ctx, &repo).await?;
            repo.repo_blobstore()
                .unlink(&ctx, &dir.blobstore_key())
                .await?;
            let content = FileContents::content_id_for_bytes(&Bytes::from_static(b"b"));
            let (_, filenode) = commit
                .hg_root
                .find_entry(
                    ctx.clone(),
                    repo.repo_blobstore().clone(),
                    MPath::new("dir/b")?,
                )
                .await?
                .and_then(Entry::into_leaf)
                .context("the child's Hg manifest has dir/b")?;
            let filenode_bytes = repo
                .repo_blobstore()
                .get(&ctx, &filenode.blobstore_key())
                .await?
                .context("dir/b's filenode is stored")?
                .into_bytes();
            match damage {
                Unrebuildable::UndecodableFilenode => {
                    garble(&ctx, &repo, &filenode.blobstore_key()).await?;
                }
                Unrebuildable::MissingFileContent => {
                    commit
                        .remove(
                            &ctx,
                            &repo,
                            vec![
                                content.blobstore_key(),
                                ContentMetadataV2Id::from(content).blobstore_key(),
                            ],
                        )
                        .await?;
                }
                Unrebuildable::MissingContentChunk => {
                    commit
                        .remove(
                            &ctx,
                            &repo,
                            vec![
                                content.blobstore_key(),
                                ContentMetadataV2Id::from(content).blobstore_key(),
                            ],
                        )
                        .await?;
                    let unstored_chunk = *ContentChunk::new_bytes(Bytes::from_static(b"b"))
                        .into_blob()
                        .id();
                    FileContents::Chunked(ChunkedFileContents::new(
                        content,
                        vec![ContentChunkPointer::new(unstored_chunk, 1)],
                    ))
                    .into_blob()
                    .store(&ctx, repo.repo_blobstore())
                    .await?;
                }
                Unrebuildable::UndecodableContentMetadata => {
                    garble(
                        &ctx,
                        &repo,
                        &ContentMetadataV2Id::from(content).blobstore_key(),
                    )
                    .await?;
                }
                Unrebuildable::ImpossibleContentMetadata => {
                    let metadata_key = ContentMetadataV2Id::from(content).blobstore_key();
                    let mut metadata = ContentMetadataV2Id::from(content)
                        .load(&ctx, repo.repo_blobstore())
                        .await?;
                    // Stored as a Thrift i64, so this size is stored as -1.
                    metadata.total_size = u64::MAX;
                    repo.repo_blobstore().unlink(&ctx, &metadata_key).await?;
                    metadata
                        .into_blob()
                        .store(&ctx, repo.repo_blobstore())
                        .await?;
                }
                Unrebuildable::UndecodableContentWithoutMetadata => {
                    commit
                        .remove(
                            &ctx,
                            &repo,
                            vec![ContentMetadataV2Id::from(content).blobstore_key()],
                        )
                        .await?;
                    garble(&ctx, &repo, &content.blobstore_key()).await?;
                }
                Unrebuildable::UndecodableContentChunkWithoutMetadata => {
                    commit
                        .remove(
                            &ctx,
                            &repo,
                            vec![
                                content.blobstore_key(),
                                ContentMetadataV2Id::from(content).blobstore_key(),
                            ],
                        )
                        .await?;
                    let chunk = *ContentChunk::new_bytes(Bytes::from_static(b"b"))
                        .into_blob()
                        .id();
                    repo.repo_blobstore()
                        .put(
                            &ctx,
                            chunk.blobstore_key(),
                            BlobstoreBytes::from_bytes("garbage"),
                        )
                        .await?;
                    FileContents::Chunked(ChunkedFileContents::new(
                        content,
                        vec![ContentChunkPointer::new(chunk, 1)],
                    ))
                    .into_blob()
                    .store(&ctx, repo.repo_blobstore())
                    .await?;
                }
                Unrebuildable::ImpossibleChunkSize => {
                    commit
                        .remove(
                            &ctx,
                            &repo,
                            vec![
                                content.blobstore_key(),
                                ContentMetadataV2Id::from(content).blobstore_key(),
                            ],
                        )
                        .await?;
                    let chunk = *ContentChunk::new_bytes(Bytes::from_static(b"b"))
                        .into_blob()
                        .id();
                    let mut chunked =
                        ChunkedFileContents::new(content, vec![ContentChunkPointer::new(chunk, 1)])
                            .into_thrift();
                    chunked.chunks[0].size = -1;
                    repo.repo_blobstore()
                        .put(
                            &ctx,
                            content.blobstore_key(),
                            BlobstoreBytes::from_bytes(compact_protocol::serialize(
                                thrift::content::FileContents::Chunked(chunked),
                            )),
                        )
                        .await?;
                }
                Unrebuildable::HgTreeUnderAnotherId => {
                    let parent_dir = record_at(&ctx, &repo, commit.parent_root, "dir").await?;
                    let other_tree = repo
                        .repo_blobstore()
                        .get(
                            &ctx,
                            &HgManifestId::new(parent_dir.into_nodehash()).blobstore_key(),
                        )
                        .await?
                        .context("the parent's dir has an Hg tree")?
                        .into_bytes();
                    let dir_hg_key = HgManifestId::new(dir.into_nodehash()).blobstore_key();
                    repo.repo_blobstore().unlink(&ctx, &dir_hg_key).await?;
                    repo.repo_blobstore()
                        .put(&ctx, dir_hg_key, other_tree)
                        .await?;
                }
                Unrebuildable::UnparsableHgTree => {
                    let dir_hg_key = HgManifestId::new(dir.into_nodehash()).blobstore_key();
                    let [(_, bytes)] = commit
                        .remove(&ctx, &repo, vec![dir_hg_key.clone()])
                        .await?
                        .try_into()
                        .map_err(|_| anyhow::anyhow!("one blob removed"))?;
                    let mut envelope = HgManifestEnvelope::from_blob(bytes.into())?.into_mut();
                    envelope.contents = Bytes::from_static(b"no separator\n");
                    repo.repo_blobstore()
                        .put(&ctx, dir_hg_key, envelope.freeze().into_blob().into())
                        .await?;
                }
            }

            // When: deriving the commit, at each stage.
            set_stage(stage);
            let derived = commit.derive(&ctx, &repo, &hg_reads, derive, true).await;
            set_stage(0);
            let (root, _) = derived?;

            // Then: no build from Hg can rebuild the record, so derivation
            // derives the commit from its file changes. When that does not
            // read the damage, it stores the record, overwriting the damaged
            // filenode it rebuilt, and maps the stored root, whether it
            // derives alone or in a batch. When the file's content is lost or
            // damaged, it fails, as normal derivation does, rather than
            // mapping the root without the record.
            let case = format!("{damage:?}, {derive:?}, stage {stage}");
            if damage.rebuilt_from_commit() {
                assert_eq!(root.context(case.clone())?, commit.root_id(), "{case}");
                assert!(
                    dir.load(&ctx, repo.repo_blobstore()).await.is_ok(),
                    "{case}: dir's record should be stored"
                );
                let stored_filenode = repo
                    .repo_blobstore()
                    .get(&ctx, &filenode.blobstore_key())
                    .await?
                    .with_context(|| format!("{case}: dir/b's filenode should be stored"))?
                    .into_bytes();
                assert_eq!(
                    stored_filenode, filenode_bytes,
                    "{case}: storage should hold dir/b's filenode, not a damaged copy"
                );
            } else {
                let Err(err) = root else {
                    bail!("{case}: derivation should fail");
                };
                assert!(
                    format!("{err:#}").contains("repairing the records root tree"),
                    "{case}: derivation should fail in the repair: {err:#}"
                );
            }
        }
    }
    Ok(())
}

/// Damage to the commit's own augmented tree of a directory, which a build
/// from Hg reads when that directory's Hg tree is not stored.
#[derive(Clone, Copy, Debug)]
enum UnusableAugmentedTree {
    /// Its entries and parents do not hash to its id.
    DoesNotHash,
    /// An entry's name is not a valid path element.
    InvalidName,
    /// One of its shards does not decode.
    UndecodableShard,
}

#[mononoke::fbinit_test]
async fn test_unusable_augmented_tree_without_hg_tree(fb: FacebookInit) -> Result<()> {
    // `dir` has enough entries to be stored in shards.
    let many_files: Vec<(String, String)> = (0..3000)
        .map(|i| (format!("dir/f{i}"), format!("{i}")))
        .chain([("dir/sub/b".to_string(), "b".to_string())])
        .collect();
    for damage in [
        UnusableAugmentedTree::DoesNotHash,
        UnusableAugmentedTree::InvalidName,
        UnusableAugmentedTree::UndecodableShard,
    ] {
        for (derive, stage) in DERIVE_MODES
            .into_iter()
            .flat_map(|derive| [(derive, 0), (derive, 1), (derive, 2)])
        {
            // Given: a stored root that lacks the record of `dir/sub`, whose
            // `dir` has a damaged augmented tree and no Hg tree.
            let ctx = CoreContext::test_mock(fb);
            let (repo, hg_reads) = repo_recording_hg_reads(fb).await?;
            let child_files: &[(String, String)] = match damage {
                UnusableAugmentedTree::UndecodableShard => &many_files,
                UnusableAugmentedTree::DoesNotHash | UnusableAugmentedTree::InvalidName => {
                    &many_files[many_files.len() - 1..]
                }
            };
            let commit =
                MappedCommit::with_files(&ctx, &repo, &[("dir/sub/a", "a")], child_files).await?;
            commit.store_root(&ctx, &repo).await?;
            let dir = commit.changed_dir(&ctx, &repo).await?;
            let sub = record_at(&ctx, &repo, commit.root_id(), "dir/sub").await?;
            repo.repo_blobstore()
                .unlink(&ctx, &sub.blobstore_key())
                .await?;
            let stored_bytes = |key: String| {
                let (ctx, repo) = (&ctx, &repo);
                async move {
                    anyhow::Ok(
                        repo.repo_blobstore()
                            .get(ctx, &key)
                            .await?
                            .with_context(|| format!("{key} is stored"))?
                            .into_bytes(),
                    )
                }
            };
            // The blob the damage replaces, with its key and its bytes.
            let damaged_key = match damage {
                UnusableAugmentedTree::DoesNotHash | UnusableAugmentedTree::InvalidName => {
                    dir.blobstore_key()
                }
                UnusableAugmentedTree::UndecodableShard => {
                    stored_shards(&ctx, &repo, &hg_reads, dir)
                        .await?
                        .into_iter()
                        .next()
                        .context("dir has a stored shard")?
                }
            };
            let original = stored_bytes(damaged_key.clone()).await?;
            match damage {
                UnusableAugmentedTree::DoesNotHash => {
                    let other_parent =
                        HgNodeHash::from_static_str("1111111111111111111111111111111111111111")?;
                    tamper_record(&ctx, &repo, dir, |manifest| {
                        manifest.p1 = Some(other_parent);
                    })
                    .await?;
                }
                UnusableAugmentedTree::InvalidName => {
                    let entries: Vec<_> = dir
                        .load(&ctx, repo.repo_blobstore())
                        .await?
                        .augmented_manifest
                        .subentries
                        .into_entries(&ctx, repo.repo_blobstore())
                        .try_collect()
                        .await?;
                    let renamed = entries.into_iter().map(|(name, entry)| {
                        if name.as_slice() == b"sub" {
                            (b"s/ub".to_vec(), entry)
                        } else {
                            (name.to_vec(), entry)
                        }
                    });
                    let subentries =
                        ShardedMapV2Node::from_entries(&ctx, repo.repo_blobstore(), renamed)
                            .await?;
                    tamper_record(&ctx, &repo, dir, |manifest| {
                        manifest.subentries = subentries;
                    })
                    .await?;
                }
                UnusableAugmentedTree::UndecodableShard => {
                    garble(&ctx, &repo, &damaged_key).await?;
                }
            }
            let dir_hg_key = HgManifestId::new(dir.into_nodehash()).blobstore_key();

            // When: deriving the commit, at each stage.
            set_stage(stage);
            let derived = commit
                .derive_without(&ctx, &repo, &hg_reads, derive, vec![dir_hg_key])
                .await;
            set_stage(0);
            let (root, _) = derived?;

            // Then: neither the augmented tree nor an Hg tree can give `dir`'s
            // entries on any retry, so derivation derives the commit from its
            // file changes, which does not read `dir`'s record, stores
            // `dir/sub` and maps the stored root, whether it derives alone or
            // in a batch. It rebuilds `dir`'s record and shards too, and
            // overwrites the damaged one in storage.
            let case = format!("{damage:?}, {derive:?}, stage {stage}");
            assert_eq!(root.context(case.clone())?, commit.root_id(), "{case}");
            assert!(
                sub.load(&ctx, repo.repo_blobstore()).await.is_ok(),
                "{case}: dir/sub's record should be stored"
            );
            assert_eq!(
                stored_bytes(damaged_key.clone()).await?,
                original,
                "{case}: storage should hold the rebuilt blob, not the damaged one"
            );
        }
    }
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_undecodable_acl_node_fails_derivation(fb: FacebookInit) -> Result<()> {
    for ((derive, damage), stage) in DERIVE_MODES
        .into_iter()
        .flat_map(|derive| [(derive, "garbage"), (derive, "invalid name")])
        .flat_map(|case| [(case, 0), (case, 2)])
    {
        // Given: a stored root that lacks the record of `dir`, and whose
        // commit's root ACL manifest node does not decode, or decodes but
        // names `dir` with a name no path can have.
        let ctx = CoreContext::test_mock(fb);
        let (repo, hg_reads) = repo_recording_hg_reads(fb).await?;
        let commit = MappedCommit::with_files(
            &ctx,
            &repo,
            &[("dir/a", "a")],
            &[
                ("dir/b", "b"),
                (
                    "dir/.slacl",
                    "repo_region_acl = \"REPO_REGION:repos/hg/fbsource/=project1\"\n",
                ),
            ],
        )
        .await?;
        commit.store_root(&ctx, &repo).await?;
        let dir = commit.changed_dir(&ctx, &repo).await?;
        repo.repo_blobstore()
            .unlink(&ctx, &dir.blobstore_key())
            .await?;
        let acl_root = repo
            .repo_derived_data()
            .manager()
            .fetch_derived::<RootAclManifestId>(&ctx, commit.child, None)
            .await?
            .context("missing child ACL manifest")?;
        let acl_key = acl_root.inner_id().blobstore_key();
        match damage {
            "garbage" => garble(&ctx, &repo, &acl_key).await?,
            _ => {
                let manifest = acl_root
                    .inner_id()
                    .load(&ctx, repo.repo_blobstore())
                    .await?;
                let entries: Vec<(Vec<u8>, AclManifestEntry)> = manifest
                    .subentries
                    .into_entries(&ctx, repo.repo_blobstore())
                    .map_ok(|(name, entry)| match name.as_slice() {
                        b"dir" => (b"bad/dir".to_vec(), entry),
                        name => (name.to_vec(), entry),
                    })
                    .try_collect()
                    .await?;
                let renamed = AclManifest {
                    restriction: manifest.restriction,
                    subentries: ShardedMapV2Node::from_entries(
                        &ctx,
                        repo.repo_blobstore(),
                        entries,
                    )
                    .await?,
                };
                repo.repo_blobstore().unlink(&ctx, &acl_key).await?;
                repo.repo_blobstore()
                    .put(
                        &ctx,
                        acl_key,
                        BlobstoreBytes::from_bytes(renamed.into_blob().data().clone()),
                    )
                    .await?;
            }
        }

        // When: deriving the commit.
        set_stage(stage);
        let derived = commit.derive(&ctx, &repo, &hg_reads, derive, true).await;
        set_stage(0);
        let (root, _) = derived?;

        // Then: neither a build from Hg nor deriving from the commit's file
        // changes can rebuild `dir` without the commit's ACL manifest, so
        // derivation fails, as normal derivation does on a damaged record.
        let case = format!("{derive:?}, {damage}, stage {stage}");
        let Err(err) = root else {
            bail!("{case}: derivation should fail");
        };
        assert!(
            format!("{err:#}").contains("repairing the records root tree"),
            "{case}: derivation should fail in the repair: {err:#}"
        );
    }
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_undecodable_parent_shard_fails_derivation(fb: FacebookInit) -> Result<()> {
    let parent_files: Vec<(String, String)> = (0..3000)
        .map(|i| (format!("dir/f{i}"), format!("{i}")))
        .collect();
    for (derive, stage) in DERIVE_MODES
        .into_iter()
        .flat_map(|derive| [(derive, 0), (derive, 2)])
    {
        // Given: a stored root that lacks the record of `dir`, which the
        // commit changes, and a shard of the parent's `dir` that does not
        // decode.
        let ctx = CoreContext::test_mock(fb);
        let (repo, hg_reads) = repo_recording_hg_reads(fb).await?;
        let commit =
            MappedCommit::with_files(&ctx, &repo, &parent_files, &[("dir/new", "new")]).await?;
        commit.store_root(&ctx, &repo).await?;
        let dir = commit.changed_dir(&ctx, &repo).await?;
        let parent_dir = record_at(&ctx, &repo, commit.parent_root, "dir").await?;
        let shard = stored_shards(&ctx, &repo, &hg_reads, parent_dir)
            .await?
            .into_iter()
            .next()
            .context("the parent's dir has a stored shard")?;
        repo.repo_blobstore()
            .unlink(&ctx, &dir.blobstore_key())
            .await?;
        garble(&ctx, &repo, &shard).await?;

        // When: deriving the commit, then deriving it again.
        set_stage(stage);
        let first = commit.derive(&ctx, &repo, &hg_reads, derive, true).await;
        let second = commit.derive(&ctx, &repo, &hg_reads, derive, true).await;
        set_stage(0);

        // Then: as for any record of a parent that does not decode, the
        // repair fails derivation until the parent is repaired by hand.
        assert!(first?.0.is_err(), "{derive:?}, stage {stage}");
        assert!(second?.0.is_err(), "{derive:?}, stage {stage}");
    }
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_storage_error_reading_the_only_augmented_tree_fails_derivation(
    fb: FacebookInit,
) -> Result<()> {
    for (derive, hg_tree) in DERIVE_MODES
        .into_iter()
        .flat_map(|derive| [(derive, "missing"), (derive, "corrupt")])
    {
        // Given: at stage 2, a stored root that lacks the record of
        // `dir/sub`, whose `dir` has no usable Hg tree, and whose `dir` record
        // fails to read three times: in the check, in its second run and in
        // the repair.
        let ctx = CoreContext::test_mock(fb);
        let (repo, hg_reads) = repo_recording_hg_reads(fb).await?;
        let commit = MappedCommit::with_files(
            &ctx,
            &repo,
            &[("dir/sub/a", "a")],
            &[("dir/sub/b", "b"), ("c", "c")],
        )
        .await?;
        commit.store_root(&ctx, &repo).await?;
        let dir = commit.changed_dir(&ctx, &repo).await?;
        let sub = record_at(&ctx, &repo, commit.root_id(), "dir/sub").await?;
        repo.repo_blobstore()
            .unlink(&ctx, &sub.blobstore_key())
            .await?;
        let dir_hg_key = HgManifestId::new(dir.into_nodehash()).blobstore_key();
        let removed = match hg_tree {
            "missing" => vec![dir_hg_key.clone()],
            _ => {
                garble(&ctx, &repo, &dir_hg_key).await?;
                vec![]
            }
        };
        for _ in 0..3 {
            hg_reads.fail_next_get(dir.blobstore_key());
        }

        // When: deriving the commit, then deriving it again.
        set_stage(2);
        let first = commit
            .derive_without(&ctx, &repo, &hg_reads, derive, removed.clone())
            .await;
        let second = commit
            .derive_without(&ctx, &repo, &hg_reads, derive, removed)
            .await;
        set_stage(0);

        // Then: the storage error fails the first derivation, so that it is
        // retried, rather than `dir`'s Hg tree deciding the outcome; the
        // retry repairs and maps the stored root.
        let (first, _) = first?;
        let Err(first) = first else {
            bail!("{derive:?}, Hg tree {hg_tree}: the first derivation should fail");
        };
        assert!(
            format!("{first:#}").contains(&dir_hg_key),
            "{derive:?}, Hg tree {hg_tree}: the error should also say why dir's Hg tree cannot be used: {first:#}"
        );
        let (second, _) = second?;
        assert_eq!(second?, commit.root_id(), "{derive:?}, Hg tree {hg_tree}");
        assert!(
            sub.load(&ctx, repo.repo_blobstore()).await.is_ok(),
            "{derive:?}, Hg tree {hg_tree}: dir/sub's record should be stored"
        );
    }
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_undecodable_parent_record_fails_derivation(fb: FacebookInit) -> Result<()> {
    let parent_files: Vec<(String, String)> = (0..3000)
        .map(|i| (format!("f{i}"), format!("{i}")))
        .collect();
    // Enough new root files that the child's root stores shards of its own.
    let child_files: Vec<(String, String)> = (0..3000)
        .map(|i| (format!("g{i}"), format!("{i}")))
        .chain([("dir/b".to_string(), "b".to_string())])
        .collect();
    for (derive, damaged) in DERIVE_MODES
        .into_iter()
        .flat_map(|derive| [(derive, "record"), (derive, "Hg tree")])
    {
        // Given: a stored root that lacks one of its own shards, which its
        // parent's root does not share, as a failed tree upload can leave it,
        // so it goes to the repair, and a parent whose whole root record or
        // root Hg tree does not decode.
        let ctx = CoreContext::test_mock(fb);
        let (repo, hg_reads) = repo_recording_hg_reads(fb).await?;
        let commit = MappedCommit::with_files(&ctx, &repo, &parent_files, &child_files).await?;
        commit.store_root(&ctx, &repo).await?;
        let parent_shards = stored_shards(&ctx, &repo, &hg_reads, commit.parent_root).await?;
        let child_shards = stored_shards(&ctx, &repo, &hg_reads, commit.root_id()).await?;
        let shard = child_shards
            .iter()
            .find(|shard| !parent_shards.contains(shard))
            .cloned()
            .context("the child's root has a shard its parent's does not share")?;
        repo.repo_blobstore().unlink(&ctx, &shard).await?;
        let damaged_key = match damaged {
            "record" => commit.parent_root.blobstore_key(),
            _ => commit.parent_hg_root_key(),
        };
        garble(&ctx, &repo, &damaged_key).await?;

        // When: deriving the commit, then deriving it again.
        let first = commit.derive(&ctx, &repo, &hg_reads, derive, true).await;
        let second = commit.derive(&ctx, &repo, &hg_reads, derive, true).await;

        // Then: like a parent's shard that does not decode, a parent's record
        // that does not decode fails the repair until it is repaired by hand,
        // rather than mapping the commit to a root that lacks its shard. The
        // repair takes the parent's entries from its augmented record, so a
        // parent's Hg tree that does not decode is not read.
        for (attempt, result) in [("first", first?.0), ("second", second?.0)] {
            match (damaged, result) {
                ("record", Ok(_)) => {
                    bail!("{derive:?}, parent's record: the {attempt} derivation should fail")
                }
                ("record", Err(err)) => assert!(
                    format!("{err:#}").contains("repairing the records root tree"),
                    "{derive:?}, parent's record: the {attempt} derivation should fail in the repair: {err:#}"
                ),
                (_, result) => assert_eq!(
                    result?,
                    commit.root_id(),
                    "{derive:?}, parent's {damaged}, {attempt} derivation"
                ),
            }
        }
    }
    Ok(())
}
