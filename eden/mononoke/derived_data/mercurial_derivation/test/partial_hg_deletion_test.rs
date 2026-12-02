/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Augmented derivation of commits with an uploaded Hg changeset, after every
//! Hg tree that has an augmented copy under the same id has been deleted.

use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use anyhow::Result;
use blobstore::BlobstoreGetData;
use blobstore::BlobstoreIsPresent;
use blobstore::Loadable;
use context::CoreContext;
use derivation_queue_thrift::DerivationPriority;
use fbinit::FacebookInit;
use futures::TryStreamExt;
use justknobs::test_helpers::JustKnobsInMemory;
use justknobs::test_helpers::KnobVal;
use justknobs::test_helpers::override_just_knobs;
use manifest::Entry;
use manifest::ManifestOps;
use memblob::Memblob;
use mercurial_derivation::DeriveHgChangeset;
use mercurial_derivation::RootHgAugmentedManifestId;
use mercurial_types::HgManifestId;
use mercurial_types::MPath;
use mononoke_macros::mononoke;
use mononoke_types::ChangesetId;
use repo_blobstore::RepoBlobstoreRef;
use repo_derived_data::RepoDerivedDataRef;
use samplingblob::SamplingBlobstore;
use samplingblob::SamplingHandler;
use test_repo_factory::TestRepoFactory;
use tests_utils::CreateCommitContext;

use crate::Repo;

const HG_MANIFEST_KEY: &str = ".hgmanifest.sha1.";

/// The reader switch stays off: it changes no read these tests look at.
/// Commit-time creation stays off, so that reading a draft's Hg changeset
/// during setup does not derive its augmented manifest.
fn set_knobs() {
    override_just_knobs(JustKnobsInMemory::new(HashMap::from([
        (
            "scm/mononoke:hgmanifest_read_from_augmented".to_string(),
            KnobVal::Bool(false),
        ),
        (
            "scm/mononoke:derive_hg_augmented_manifest_with_hg_changeset".to_string(),
            KnobVal::Bool(false),
        ),
    ])));
}

/// Stands in for a store where some Hg trees have been deleted. Records each
/// read of a deleted Hg tree, and fails it while `fail` is set.
#[derive(Debug, Default)]
struct DeletedHgTrees {
    deleted: Mutex<HashSet<HgManifestId>>,
    reads: Mutex<BTreeSet<HgManifestId>>,
    fail: AtomicBool,
}

impl DeletedHgTrees {
    fn check(&self, key: &str) -> Result<()> {
        let Some(id) = key
            .split_once(HG_MANIFEST_KEY)
            .and_then(|(_, hash)| hash.parse::<HgManifestId>().ok())
        else {
            return Ok(());
        };
        if !self.deleted.lock().expect("lock poisoned").contains(&id) {
            return Ok(());
        }
        self.reads.lock().expect("lock poisoned").insert(id);
        if self.fail.load(Ordering::Relaxed) {
            anyhow::bail!("read of deleted Hg manifest {}", id.blobstore_key());
        }
        Ok(())
    }

    fn delete(&self, ids: impl IntoIterator<Item = HgManifestId>) {
        self.deleted.lock().expect("lock poisoned").extend(ids);
    }

    fn set_fail(&self, fail: bool) {
        self.fail.store(fail, Ordering::Relaxed);
    }

    fn take_reads(&self) -> BTreeSet<HgManifestId> {
        std::mem::take(&mut *self.reads.lock().expect("lock poisoned"))
    }
}

impl SamplingHandler for DeletedHgTrees {
    fn sample_get(
        &self,
        _ctx: &CoreContext,
        key: &str,
        _value: Option<&BlobstoreGetData>,
    ) -> Result<()> {
        self.check(key)
    }

    fn sample_is_present(
        &self,
        _ctx: &CoreContext,
        key: &str,
        _value: &BlobstoreIsPresent,
    ) -> Result<()> {
        self.check(key)
    }
}

async fn test_repo(fb: FacebookInit) -> Result<(Repo, Arc<DeletedHgTrees>)> {
    set_knobs();
    let deleted = Arc::new(DeletedHgTrees::default());
    let repo: Repo = TestRepoFactory::new(fb)?
        .with_blobstore(Arc::new(SamplingBlobstore::new(
            Memblob::default(),
            deleted.clone(),
        )))
        .build()
        .await?;
    Ok((repo, deleted))
}

/// Derive the Hg changeset of `cs_id`, as for a public commit or a draft the
/// backfill has covered. Hg changesets depend on augmented manifests, so this
/// derives its augmented manifest first.
async fn derive_both(ctx: &CoreContext, repo: &Repo, cs_id: ChangesetId) -> Result<()> {
    repo.derive_hg_changeset(ctx, cs_id).await?;
    Ok(())
}

async fn derive_augmented(
    ctx: &CoreContext,
    repo: &Repo,
    cs_id: ChangesetId,
) -> Result<RootHgAugmentedManifestId> {
    Ok(repo
        .repo_derived_data()
        .derive::<RootHgAugmentedManifestId>(ctx, cs_id, DerivationPriority::LOW)
        .await?)
}

/// Delete the Hg trees of every directory of these derived commits: each of
/// them has an augmented copy stored under the same id.
async fn delete_hg_trees_with_augmented_copies(
    ctx: &CoreContext,
    repo: &Repo,
    deleted: &DeletedHgTrees,
    derived: &[ChangesetId],
) -> Result<()> {
    for cs_id in derived {
        let root = derive_augmented(ctx, repo, *cs_id)
            .await?
            .hg_augmented_manifest_id();
        let trees: Vec<_> = root
            .list_tree_entries(ctx.clone(), repo.repo_blobstore().clone())
            .map_ok(|(_path, id)| HgManifestId::new(id.into_nodehash()))
            .try_collect()
            .await?;
        deleted.delete(trees);
    }
    Ok(())
}

async fn hg_tree(
    ctx: &CoreContext,
    repo: &Repo,
    cs_id: ChangesetId,
    path: &str,
) -> Result<HgManifestId> {
    let root = repo
        .derive_hg_changeset(ctx, cs_id)
        .await?
        .load(ctx, repo.repo_blobstore())
        .await?
        .manifestid();
    root.find_entry(
        ctx.clone(),
        repo.repo_blobstore().clone(),
        MPath::new(path)?,
    )
    .await?
    .and_then(Entry::into_tree)
    .ok_or_else(|| anyhow::anyhow!("setup: {cs_id} has no directory {path:?}"))
}

/// Derive `cs_id`'s augmented manifest twice: first with reads of deleted Hg
/// trees failing, then with them allowed. Returns the first error and the
/// deleted Hg trees the second derivation read.
async fn derive_after_deletion(
    ctx: &CoreContext,
    repo: &Repo,
    deleted: &DeletedHgTrees,
    cs_id: ChangesetId,
) -> Result<(String, BTreeSet<HgManifestId>)> {
    deleted.set_fail(true);
    let err = derive_augmented(ctx, repo, cs_id)
        .await
        .expect_err("derivation reads an Hg tree that was deleted");
    deleted.take_reads();

    deleted.set_fail(false);
    derive_augmented(ctx, repo, cs_id).await?;
    Ok((format!("{err:#}"), deleted.take_reads()))
}

/// A derived commit with directories `dir1`, `dir2` and a file `a`.
async fn derived_base(ctx: &CoreContext, repo: &Repo) -> Result<ChangesetId> {
    let base = CreateCommitContext::new_root(ctx, repo)
        .add_file("a", "a")
        .add_file("dir1/x", "x")
        .add_file("dir2/y", "y")
        .commit()
        .await?;
    derive_both(ctx, repo, base).await?;
    Ok(base)
}

#[mononoke::fbinit_test]
async fn test_draft_on_derived_parent(fb: FacebookInit) -> Result<()> {
    let ctx = CoreContext::test_mock(fb);
    let (repo, deleted) = test_repo(fb).await?;
    let base = derived_base(&ctx, &repo).await?;
    // An uploaded draft that changes `dir1` and adds `dir3`, keeping `dir2`.
    let draft = CreateCommitContext::new(&ctx, &repo, vec![base])
        .add_file("dir1/x", "x2")
        .add_file("dir3/z", "z")
        .commit()
        .await?;
    fixtures::store_hg_changesets_as_uploaded(&ctx, &repo, vec![draft]).await?;
    let base_root = hg_tree(&ctx, &repo, base, "").await?;
    let base_dir1 = hg_tree(&ctx, &repo, base, "dir1").await?;
    let base_dir2 = hg_tree(&ctx, &repo, base, "dir2").await?;
    assert_eq!(
        hg_tree(&ctx, &repo, draft, "dir2").await?,
        base_dir2,
        "setup: the draft shares its unchanged `dir2` with the base"
    );

    delete_hg_trees_with_augmented_copies(&ctx, &repo, &deleted, &[base]).await?;
    let (err, reads) = derive_after_deletion(&ctx, &repo, &deleted, draft).await?;

    assert!(
        err.contains(&base_root.blobstore_key()),
        "derivation fails reading the parent's root Hg tree: {err}"
    );
    assert_eq!(
        reads,
        BTreeSet::from([base_root, base_dir1]),
        "derivation reads the parent's Hg tree of every directory it rebuilds, \
         but not of `dir2`, which it reuses from the parent's augmented manifest"
    );
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_draft_on_underived_parent(fb: FacebookInit) -> Result<()> {
    let ctx = CoreContext::test_mock(fb);
    let (repo, deleted) = test_repo(fb).await?;
    let base = derived_base(&ctx, &repo).await?;
    // Two uploaded drafts: the first changes `dir1`, the second `dir2`.
    let first = CreateCommitContext::new(&ctx, &repo, vec![base])
        .add_file("dir1/x", "x2")
        .commit()
        .await?;
    let second = CreateCommitContext::new(&ctx, &repo, vec![first])
        .add_file("dir2/y", "y2")
        .commit()
        .await?;
    fixtures::store_hg_changesets_as_uploaded(&ctx, &repo, vec![first, second]).await?;
    let base_root = hg_tree(&ctx, &repo, base, "").await?;
    let base_dir1 = hg_tree(&ctx, &repo, base, "dir1").await?;
    let base_dir2 = hg_tree(&ctx, &repo, base, "dir2").await?;

    let first_root = hg_tree(&ctx, &repo, first, "").await?;

    delete_hg_trees_with_augmented_copies(&ctx, &repo, &deleted, &[base]).await?;
    deleted.set_fail(true);
    let err = derive_augmented(&ctx, &repo, second)
        .await
        .expect_err("derivation reads an Hg tree that was deleted");
    assert!(
        format!("{err:#}").contains(&base_root.blobstore_key()),
        "deriving the second draft derives the first one first, which fails \
         reading the base's root Hg tree: {err:#}"
    );
    deleted.take_reads();

    deleted.set_fail(false);
    derive_augmented(&ctx, &repo, first).await?;
    assert_eq!(
        deleted.take_reads(),
        BTreeSet::from([base_root, base_dir1]),
        "the first draft reads the base's root and `dir1`"
    );
    // Once derived, the first draft's trees have augmented copies too.
    delete_hg_trees_with_augmented_copies(&ctx, &repo, &deleted, &[first]).await?;
    derive_augmented(&ctx, &repo, second).await?;
    assert_eq!(
        deleted.take_reads(),
        BTreeSet::from([first_root, base_dir2]),
        "the second draft reads the first one's root and `dir2`, which the \
         first draft kept from the base"
    );
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_merge_of_derived_parents(fb: FacebookInit) -> Result<()> {
    let ctx = CoreContext::test_mock(fb);
    let (repo, deleted) = test_repo(fb).await?;
    let base = derived_base(&ctx, &repo).await?;
    let other = CreateCommitContext::new_root(&ctx, &repo)
        .add_file("other/w", "w")
        .commit()
        .await?;
    derive_both(&ctx, &repo, other).await?;
    // An uploaded merge that adds a file to `dir1`.
    let merge = CreateCommitContext::new(&ctx, &repo, vec![base, other])
        .add_file("dir1/m", "m")
        .commit()
        .await?;
    fixtures::store_hg_changesets_as_uploaded(&ctx, &repo, vec![merge]).await?;
    let base_root = hg_tree(&ctx, &repo, base, "").await?;
    let base_dir1 = hg_tree(&ctx, &repo, base, "dir1").await?;
    let other_root = hg_tree(&ctx, &repo, other, "").await?;

    delete_hg_trees_with_augmented_copies(&ctx, &repo, &deleted, &[base, other]).await?;
    let (err, reads) = derive_after_deletion(&ctx, &repo, &deleted, merge).await?;

    assert!(
        err.contains("read of deleted Hg manifest"),
        "derivation fails reading a parent's Hg tree: {err}"
    );
    assert_eq!(
        reads,
        BTreeSet::from([base_root, other_root, base_dir1]),
        "the merge reads both parents' root Hg trees and the first parent's `dir1`"
    );
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_draft_sharing_a_changed_directory_with_a_derived_commit(
    fb: FacebookInit,
) -> Result<()> {
    let ctx = CoreContext::test_mock(fb);
    let (repo, deleted) = test_repo(fb).await?;
    let base = derived_base(&ctx, &repo).await?;
    // A derived commit changes `dir1`. An uploaded sibling makes the same
    // change, as an amended or rebased version of it would, and changes `a`.
    let derived = CreateCommitContext::new(&ctx, &repo, vec![base])
        .add_file("dir1/x", "x2")
        .commit()
        .await?;
    derive_both(&ctx, &repo, derived).await?;
    let draft = CreateCommitContext::new(&ctx, &repo, vec![base])
        .add_file("dir1/x", "x2")
        .add_file("a", "a2")
        .commit()
        .await?;
    fixtures::store_hg_changesets_as_uploaded(&ctx, &repo, vec![draft]).await?;
    let base_root = hg_tree(&ctx, &repo, base, "").await?;
    let base_dir1 = hg_tree(&ctx, &repo, base, "dir1").await?;
    let draft_dir1 = hg_tree(&ctx, &repo, draft, "dir1").await?;
    assert_eq!(
        hg_tree(&ctx, &repo, derived, "dir1").await?,
        draft_dir1,
        "setup: the draft's changed `dir1` has the same Hg id as the derived commit's"
    );

    delete_hg_trees_with_augmented_copies(&ctx, &repo, &deleted, &[base, derived]).await?;
    let (_err, reads) = derive_after_deletion(&ctx, &repo, &deleted, draft).await?;

    assert_eq!(
        reads,
        BTreeSet::from([base_root, base_dir1, draft_dir1]),
        "besides the parent's trees, derivation reads the draft's own Hg tree \
         of `dir1`, which has an augmented copy and so was deleted"
    );
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_draft_sharing_its_root_with_a_derived_commit(fb: FacebookInit) -> Result<()> {
    let ctx = CoreContext::test_mock(fb);
    let (repo, deleted) = test_repo(fb).await?;
    let base = derived_base(&ctx, &repo).await?;
    // A derived commit, and an uploaded sibling with the same files and a
    // different message, as when only the message is amended.
    let derived = CreateCommitContext::new(&ctx, &repo, vec![base])
        .add_file("dir1/x", "x2")
        .set_message("before amend")
        .commit()
        .await?;
    derive_both(&ctx, &repo, derived).await?;
    let draft = CreateCommitContext::new(&ctx, &repo, vec![base])
        .add_file("dir1/x", "x2")
        .set_message("after amend")
        .commit()
        .await?;
    fixtures::store_hg_changesets_as_uploaded(&ctx, &repo, vec![draft]).await?;
    assert_eq!(
        hg_tree(&ctx, &repo, derived, "").await?,
        hg_tree(&ctx, &repo, draft, "").await?,
        "setup: the draft has the same root Hg tree as the derived commit"
    );

    delete_hg_trees_with_augmented_copies(&ctx, &repo, &deleted, &[base, derived]).await?;
    deleted.set_fail(true);
    deleted.take_reads();
    derive_augmented(&ctx, &repo, draft).await?;

    assert_eq!(
        deleted.take_reads(),
        BTreeSet::new(),
        "derivation maps the draft to the augmented root already stored under \
         its root tree id, so it reads no deleted Hg tree"
    );
    Ok(())
}
