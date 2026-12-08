/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Augmented derivation of commits with an uploaded Hg changeset, after every
//! Hg tree that has an augmented tree under the same id has been deleted.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::sync::Arc;

use acl_manifest::RootAclManifestId;
use anyhow::Result;
use blobstore::BlobstoreBytes;
use blobstore::KeyedBlobstore;
use blobstore::Loadable;
use blobstore::Storable;
use cacheblob::MemWritesKeyedBlobstore;
use changesets_creation::save_changesets;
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
use mercurial_derivation::augmented_backfill::derive_from_full_hg_manifest;
use mercurial_derivation::derive_hg_augmented_manifest::normalize_acl_root;
use mercurial_types::HgAugmentedManifestEnvelope;
use mercurial_types::HgAugmentedManifestId;
use mercurial_types::HgManifestId;
use mercurial_types::HgNodeHash;
use mercurial_types::MPath;
use mercurial_types::hgmanifest_retirement::HGMANIFEST_RETIREMENT_STAGE;
use mononoke_macros::mononoke;
use mononoke_types::ChangesetId;
use mononoke_types::MPathElement;
use mononoke_types::SubtreeChange;
use mononoke_types::sha1_hash::Sha1;
use mononoke_types::sharded_map_v2::ShardedMapV2Node;
use repo_blobstore::RepoBlobstoreRef;
use repo_derived_data::RepoDerivedDataRef;
use test_repo_factory::TestRepoFactory;
use tests_utils::CreateCommitContext;

use crate::Repo;
use crate::augmented_manifest_tests::load_augmented_directory_envelopes;
use crate::tracing_blobstore::TracingBlobstore;

const HG_MANIFEST_KEY: &str = ".hgmanifest.sha1.";

/// The reader switch stays off: it changes no read these tests look at.
/// Commit-time creation stays off, so that reading a draft's Hg changeset
/// during setup does not derive its augmented manifest. Subtree changes are on
/// so that a test can save a commit with a subtree copy.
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
        (
            "scm/mononoke:enable_subtree_changes".to_string(),
            KnobVal::Bool(true),
        ),
    ])));
}

/// Sets `scm/mononoke:hgmanifest_retirement_stage`, which decides whether
/// derivation from Hg reads Hg trees or stored augmented trees first.
fn set_stage(stage: i64) {
    override_just_knobs(JustKnobsInMemory::new(HashMap::from([(
        HGMANIFEST_RETIREMENT_STAGE.to_string(),
        KnobVal::Int(stage),
    )])));
}

/// A repo whose blobstore records reads, so that tests see which Hg trees
/// derivation reads.
async fn test_repo(fb: FacebookInit) -> Result<(Repo, Arc<TracingBlobstore<Memblob>>)> {
    set_knobs();
    let tracing = Arc::new(TracingBlobstore::new(Memblob::default()));
    let repo: Repo = TestRepoFactory::new(fb)?
        .with_blobstore(tracing.clone())
        .build()
        .await?;
    Ok((repo, tracing))
}

/// The Hg trees read since the last call.
fn hg_tree_reads(tracing: &TracingBlobstore<Memblob>) -> BTreeSet<HgManifestId> {
    tracing
        .tracing_gets()
        .into_iter()
        .filter_map(|key| {
            key.split_once(HG_MANIFEST_KEY)
                .and_then(|(_, hash)| hash.parse().ok())
        })
        .collect()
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
/// them has an augmented tree stored under the same id.
async fn delete_hg_trees_with_augmented_trees(
    ctx: &CoreContext,
    repo: &Repo,
    derived: &[ChangesetId],
) -> Result<()> {
    let mut trees = BTreeSet::new();
    for cs_id in derived {
        let root = derive_augmented(ctx, repo, *cs_id)
            .await?
            .hg_augmented_manifest_id();
        let ids: Vec<_> = root
            .list_tree_entries(ctx.clone(), repo.repo_blobstore().clone())
            .map_ok(|(_path, id)| HgManifestId::new(id.into_nodehash()))
            .try_collect()
            .await?;
        trees.extend(ids);
    }
    for id in trees {
        remove(ctx, repo, &id.blobstore_key()).await?;
    }
    Ok(())
}

/// Remove a blob, if stored, and return it so that it can be put back.
async fn remove(ctx: &CoreContext, repo: &Repo, key: &str) -> Result<Option<BlobstoreBytes>> {
    let Some(blob) = repo.repo_blobstore().get(ctx, key).await? else {
        return Ok(None);
    };
    repo.repo_blobstore().unlink(ctx, key).await?;
    Ok(Some(blob.into_bytes()))
}

async fn hg_root(ctx: &CoreContext, repo: &Repo, cs_id: ChangesetId) -> Result<HgManifestId> {
    Ok(repo
        .derive_hg_changeset(ctx, cs_id)
        .await?
        .load(ctx, repo.repo_blobstore())
        .await?
        .manifestid())
}

async fn hg_tree(
    ctx: &CoreContext,
    repo: &Repo,
    cs_id: ChangesetId,
    path: &str,
) -> Result<HgManifestId> {
    let root = hg_root(ctx, repo, cs_id).await?;
    root.find_entry(
        ctx.clone(),
        repo.repo_blobstore().clone(),
        MPath::new(path)?,
    )
    .await?
    .and_then(Entry::into_tree)
    .ok_or_else(|| anyhow::anyhow!("setup: {cs_id} has no directory {path:?}"))
}

/// The augmented manifest of `cs_id` as the full-tree backfill builds it from
/// the commit's whole Hg manifest, kept in memory: its root and every directory
/// envelope. The backfill reads no parent, and reads Hg trees before stored
/// augmented trees, so before deletion its result depends on neither; other
/// tests show that it then equals what derivation from parents gave before
/// this change. After deletion it reads the stored augmented trees of deleted
/// Hg trees.
async fn backfill(
    ctx: &CoreContext,
    repo: &Repo,
    cs_id: ChangesetId,
) -> Result<(
    HgAugmentedManifestId,
    BTreeMap<MPath, HgAugmentedManifestEnvelope>,
)> {
    let hg_root = hg_root(ctx, repo, cs_id).await?;
    let acl_root = repo
        .repo_derived_data()
        .derive::<RootAclManifestId>(ctx, cs_id, DerivationPriority::LOW)
        .await?;
    let store: Arc<dyn KeyedBlobstore> =
        Arc::new(MemWritesKeyedBlobstore::new(repo.repo_blobstore().clone()));
    let root = derive_from_full_hg_manifest(
        ctx.clone(),
        store.clone(),
        hg_root,
        normalize_acl_root(&acl_root)?,
    )
    .await?;
    let envelopes = load_augmented_directory_envelopes(ctx, &store, root).await?;
    Ok((root, envelopes))
}

/// Derive `cs_id`'s augmented manifest after deletion, at stage 2, where
/// derivation reads stored augmented trees first. Checks that it equals
/// `expected`, the backfill's result from before deletion, every directory
/// envelope and ACL pointer included, and that the backfill still gives that
/// result. Returns the Hg trees derivation read.
async fn derive_after_deletion(
    ctx: &CoreContext,
    repo: &Repo,
    tracing: &TracingBlobstore<Memblob>,
    cs_id: ChangesetId,
    expected: (
        HgAugmentedManifestId,
        BTreeMap<MPath, HgAugmentedManifestEnvelope>,
    ),
) -> Result<BTreeSet<HgManifestId>> {
    set_stage(2);
    hg_tree_reads(tracing);
    let root = derive_augmented(ctx, repo, cs_id)
        .await?
        .hg_augmented_manifest_id();
    let reads = hg_tree_reads(tracing);

    assert_eq!(root, expected.0, "root of {cs_id}");
    assert_eq!(
        load_augmented_directory_envelopes(ctx, repo.repo_blobstore(), root).await?,
        expected.1,
        "directory envelopes of {cs_id} should equal the backfill's from before deletion",
    );
    assert_eq!(
        backfill(ctx, repo, cs_id).await?,
        expected,
        "the backfill of {cs_id} after deletion should give its result from before deletion",
    );
    Ok(reads)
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
    let (repo, tracing) = test_repo(fb).await?;
    let base = derived_base(&ctx, &repo).await?;
    // An uploaded draft that changes `dir1` and adds `dir3`, keeping `dir2`.
    let draft = CreateCommitContext::new(&ctx, &repo, vec![base])
        .add_file("dir1/x", "x2")
        .add_file("dir3/z", "z")
        .commit()
        .await?;
    fixtures::store_hg_changesets_as_uploaded(&ctx, &repo, vec![draft]).await?;
    let draft_root = hg_tree(&ctx, &repo, draft, "").await?;
    let draft_dir1 = hg_tree(&ctx, &repo, draft, "dir1").await?;
    let draft_dir3 = hg_tree(&ctx, &repo, draft, "dir3").await?;
    let expected = backfill(&ctx, &repo, draft).await?;

    delete_hg_trees_with_augmented_trees(&ctx, &repo, &[base]).await?;
    let reads = derive_after_deletion(&ctx, &repo, &tracing, draft, expected).await?;

    assert_eq!(
        reads,
        BTreeSet::from([draft_root, draft_dir1, draft_dir3]),
        "derivation reads only the draft's own Hg trees of the directories it \
         rebuilds, and compares them with the parent's augmented manifest",
    );
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_draft_on_underived_parent(fb: FacebookInit) -> Result<()> {
    let ctx = CoreContext::test_mock(fb);
    let (repo, tracing) = test_repo(fb).await?;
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
    let first_root = hg_tree(&ctx, &repo, first, "").await?;
    let first_dir1 = hg_tree(&ctx, &repo, first, "dir1").await?;
    let second_root = hg_tree(&ctx, &repo, second, "").await?;
    let second_dir2 = hg_tree(&ctx, &repo, second, "dir2").await?;
    let expected_first = backfill(&ctx, &repo, first).await?;
    let expected_second = backfill(&ctx, &repo, second).await?;

    delete_hg_trees_with_augmented_trees(&ctx, &repo, &[base]).await?;
    let reads = derive_after_deletion(&ctx, &repo, &tracing, second, expected_second).await?;

    assert_eq!(
        reads,
        BTreeSet::from([first_root, first_dir1, second_root, second_dir2]),
        "deriving the second draft derives the first one first; each reads \
         only its own Hg trees of the directories it rebuilds",
    );
    let first_aug = derive_augmented(&ctx, &repo, first)
        .await?
        .hg_augmented_manifest_id();
    assert_eq!(first_aug, expected_first.0, "root of the first draft");
    assert_eq!(
        load_augmented_directory_envelopes(&ctx, repo.repo_blobstore(), first_aug).await?,
        expected_first.1,
        "directory envelopes of the first draft should equal the backfill's",
    );
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_merge_of_derived_parents(fb: FacebookInit) -> Result<()> {
    let ctx = CoreContext::test_mock(fb);
    let (repo, tracing) = test_repo(fb).await?;
    let base = derived_base(&ctx, &repo).await?;
    let other = CreateCommitContext::new_root(&ctx, &repo)
        .add_file("other/w", "w")
        .add_file("dir1/v", "v")
        .commit()
        .await?;
    derive_both(&ctx, &repo, other).await?;
    // An uploaded merge that adds a file to `dir1`, which both parents have.
    let merge = CreateCommitContext::new(&ctx, &repo, vec![base, other])
        .add_file("dir1/m", "m")
        .commit()
        .await?;
    fixtures::store_hg_changesets_as_uploaded(&ctx, &repo, vec![merge]).await?;
    let merge_root = hg_tree(&ctx, &repo, merge, "").await?;
    let merge_dir1 = hg_tree(&ctx, &repo, merge, "dir1").await?;
    let expected = backfill(&ctx, &repo, merge).await?;

    delete_hg_trees_with_augmented_trees(&ctx, &repo, &[base, other]).await?;
    let reads = derive_after_deletion(&ctx, &repo, &tracing, merge, expected).await?;

    assert_eq!(
        reads,
        BTreeSet::from([merge_root, merge_dir1]),
        "the merge reads only its own Hg trees of the root and `dir1`",
    );
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_draft_sharing_a_changed_directory_with_a_derived_commit(
    fb: FacebookInit,
) -> Result<()> {
    let ctx = CoreContext::test_mock(fb);
    let (repo, tracing) = test_repo(fb).await?;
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
    let draft_root = hg_tree(&ctx, &repo, draft, "").await?;
    assert_eq!(
        hg_tree(&ctx, &repo, derived, "dir1").await?,
        hg_tree(&ctx, &repo, draft, "dir1").await?,
        "setup: the draft's changed `dir1` has the same Hg id as the derived commit's"
    );
    let expected = backfill(&ctx, &repo, draft).await?;

    delete_hg_trees_with_augmented_trees(&ctx, &repo, &[base, derived]).await?;
    let reads = derive_after_deletion(&ctx, &repo, &tracing, draft, expected).await?;

    assert_eq!(
        reads,
        BTreeSet::from([draft_root]),
        "derivation reads the draft's own root, but takes `dir1` from the \
         augmented tree stored under its id",
    );
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_draft_sharing_its_root_with_a_derived_commit(fb: FacebookInit) -> Result<()> {
    let ctx = CoreContext::test_mock(fb);
    let (repo, tracing) = test_repo(fb).await?;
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
    let expected = backfill(&ctx, &repo, draft).await?;

    delete_hg_trees_with_augmented_trees(&ctx, &repo, &[base, derived]).await?;
    let reads = derive_after_deletion(&ctx, &repo, &tracing, draft, expected).await?;

    assert_eq!(
        reads,
        BTreeSet::new(),
        "derivation maps the draft to the augmented root already stored under \
         its root tree id, so it reads no Hg tree",
    );
    Ok(())
}

/// A deep subtree copy lists every copied file as a file change. Its Hg tree
/// is the source's, so the copy's tree has an augmented tree stored by the
/// source's commit, at another path. The copied directory holds an ACL file,
/// so the comparison with the backfill checks its ACL pointer at the new path.
#[mononoke::fbinit_test]
async fn test_draft_with_a_subtree_copy(fb: FacebookInit) -> Result<()> {
    let ctx = CoreContext::test_mock(fb);
    let (repo, tracing) = test_repo(fb).await?;
    let base = CreateCommitContext::new_root(&ctx, &repo)
        .add_file("a", "a")
        .add_file(
            "restricted/.slacl",
            "repo_region_acl = \"REPO_REGION:repos/hg/fbsource/=project1\"\n",
        )
        .add_file("restricted/s", "s")
        .commit()
        .await?;
    derive_both(&ctx, &repo, base).await?;
    // An uploaded draft that copies `restricted` to `copied` and changes `a`.
    let mut bonsai = CreateCommitContext::new(&ctx, &repo, vec![base])
        .add_file(
            "copied/.slacl",
            "repo_region_acl = \"REPO_REGION:repos/hg/fbsource/=project1\"\n",
        )
        .add_file("copied/s", "s")
        .add_file("a", "a2")
        .create_commit_object()
        .await?;
    bonsai.subtree_changes = [(
        MPath::new("copied")?,
        SubtreeChange::deep_copy(MPath::new("restricted")?, base),
    )]
    .into_iter()
    .collect();
    let bonsai = bonsai.freeze()?;
    let draft = bonsai.get_changeset_id();
    save_changesets(&ctx, &repo, vec![bonsai]).await?;
    fixtures::store_hg_changesets_as_uploaded(&ctx, &repo, vec![draft]).await?;
    let draft_root = hg_tree(&ctx, &repo, draft, "").await?;
    assert_eq!(
        hg_tree(&ctx, &repo, draft, "copied").await?,
        hg_tree(&ctx, &repo, base, "restricted").await?,
        "setup: the copy has the same Hg tree as its source",
    );
    let expected = backfill(&ctx, &repo, draft).await?;
    assert!(
        expected.1[&MPath::new("copied")?]
            .augmented_manifest
            .acl_manifest_directory_id
            .is_some(),
        "setup: the copied directory has an ACL pointer",
    );

    delete_hg_trees_with_augmented_trees(&ctx, &repo, &[base]).await?;
    let reads = derive_after_deletion(&ctx, &repo, &tracing, draft, expected).await?;

    assert_eq!(
        reads,
        BTreeSet::from([draft_root]),
        "derivation reads the draft's own root, but takes `copied` from the \
         augmented tree stored under its id",
    );
    Ok(())
}

/// Uploaded roots can be stored under an id that is not the hash of their
/// content. Both the parent's and the draft's roots are here.
#[mononoke::fbinit_test]
async fn test_draft_with_client_chosen_root_ids(fb: FacebookInit) -> Result<()> {
    let ctx = CoreContext::test_mock(fb);
    let (repo, tracing) = test_repo(fb).await?;
    let base = derived_base(&ctx, &repo).await?;
    let parent = CreateCommitContext::new(&ctx, &repo, vec![base])
        .add_file("dir1/x", "x2")
        .commit()
        .await?;
    let parent_root = HgNodeHash::new(Sha1::from_byte_array([0xAB; 20]));
    fixtures::store_supplied_hg_root(&ctx, &repo, parent, parent_root).await?;
    derive_augmented(&ctx, &repo, parent).await?;
    let draft = CreateCommitContext::new(&ctx, &repo, vec![parent])
        .add_file("dir2/y", "y2")
        .commit()
        .await?;
    let draft_root = HgNodeHash::new(Sha1::from_byte_array([0xCD; 20]));
    fixtures::store_supplied_hg_root(&ctx, &repo, draft, draft_root).await?;
    let draft_root = HgManifestId::new(draft_root);
    assert_eq!(
        hg_tree(&ctx, &repo, draft, "").await?,
        draft_root,
        "setup: the draft's root is stored under the chosen id",
    );
    assert_eq!(
        hg_tree(&ctx, &repo, parent, "").await?,
        HgManifestId::new(parent_root),
        "setup: the parent's root is stored under the chosen id",
    );
    let draft_dir2 = hg_tree(&ctx, &repo, draft, "dir2").await?;
    let expected = backfill(&ctx, &repo, draft).await?;
    // An empty draft on the parent has the parent's root, whose stored
    // augmented tree hashes to the id it records as computed, not to the
    // chosen id.
    let empty = CreateCommitContext::new(&ctx, &repo, vec![parent])
        .commit()
        .await?;
    fixtures::store_hg_changesets_as_uploaded(&ctx, &repo, vec![empty]).await?;
    assert_eq!(
        hg_root(&ctx, &repo, empty).await?,
        HgManifestId::new(parent_root),
        "setup: the empty draft has the parent's root",
    );
    let expected_empty = backfill(&ctx, &repo, empty).await?;

    delete_hg_trees_with_augmented_trees(&ctx, &repo, &[base, parent]).await?;
    let reads = derive_after_deletion(&ctx, &repo, &tracing, draft, expected).await?;

    assert_eq!(
        reads,
        BTreeSet::from([draft_root, draft_dir2]),
        "derivation reads only the draft's own Hg trees of the directories it \
         rebuilds",
    );
    let reads = derive_after_deletion(&ctx, &repo, &tracing, empty, expected_empty).await?;
    assert_eq!(
        reads,
        BTreeSet::new(),
        "the empty draft maps to the parent's stored root, and the backfill \
         takes the deleted root from its augmented tree",
    );
    Ok(())
}

/// The parent's directory is large enough to be stored in several shards, so
/// derivation lists every shard and reuses unchanged spans from them.
#[mononoke::fbinit_test]
async fn test_draft_changing_a_large_directory(fb: FacebookInit) -> Result<()> {
    let ctx = CoreContext::test_mock(fb);
    let (repo, tracing) = test_repo(fb).await?;
    let base = (0..2500)
        .fold(
            CreateCommitContext::new_root(&ctx, &repo).add_file("a", "a"),
            |commit, i| commit.add_file(format!("big/f{i:04}").as_str(), format!("{i}")),
        )
        .commit()
        .await?;
    derive_both(&ctx, &repo, base).await?;
    // An uploaded draft that changes one file of `big`.
    let draft = CreateCommitContext::new(&ctx, &repo, vec![base])
        .add_file("big/f1234", "changed")
        .commit()
        .await?;
    fixtures::store_hg_changesets_as_uploaded(&ctx, &repo, vec![draft]).await?;
    let draft_root = hg_tree(&ctx, &repo, draft, "").await?;
    let draft_big = hg_tree(&ctx, &repo, draft, "big").await?;
    let expected = backfill(&ctx, &repo, draft).await?;

    delete_hg_trees_with_augmented_trees(&ctx, &repo, &[base]).await?;
    let reads = derive_after_deletion(&ctx, &repo, &tracing, draft, expected).await?;

    assert_eq!(
        reads,
        BTreeSet::from([draft_root, draft_big]),
        "derivation reads only the draft's own Hg trees of the directories it \
         rebuilds",
    );
    Ok(())
}

/// A stored augmented tree whose entries do not hash to its id is not used:
/// derivation reads the Hg tree instead and gives today's result, or derives
/// from the commit's file changes when that Hg tree is deleted too, which
/// replaces the stored tree.
#[mononoke::fbinit_test]
async fn test_draft_sharing_a_directory_whose_augmented_tree_was_altered(
    fb: FacebookInit,
) -> Result<()> {
    for hg_tree_stored in [false, true] {
        let ctx = CoreContext::test_mock(fb);
        let (repo, tracing) = test_repo(fb).await?;
        let base = derived_base(&ctx, &repo).await?;
        // As in the shared changed directory test, with `dir1`'s augmented tree
        // altered.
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
        let draft_root = hg_tree(&ctx, &repo, draft, "").await?;
        let draft_dir1 = hg_tree(&ctx, &repo, draft, "dir1").await?;
        let base_dir1 = hg_tree(&ctx, &repo, base, "dir1").await?;
        let expected = backfill(&ctx, &repo, draft).await?;

        // Point `dir1/x` in the augmented tree at the base's filenode, keeping the
        // id.
        let blobstore = repo.repo_blobstore();
        let augmented_id = HgAugmentedManifestId::new(draft_dir1.into_nodehash());
        let original = blobstore
            .get(&ctx, &augmented_id.blobstore_key())
            .await?
            .expect("setup: dir1's record is stored")
            .into_bytes();
        let mut augmented = augmented_id.load(&ctx, blobstore).await?;
        let base_x = HgAugmentedManifestId::new(base_dir1.into_nodehash())
            .load(&ctx, blobstore)
            .await?
            .augmented_manifest
            .lookup(&ctx, blobstore, &MPathElement::new_from_slice(b"x")?)
            .await?;
        let altered: Vec<_> = augmented
            .augmented_manifest
            .subentries
            .clone()
            .into_entries(&ctx, blobstore)
            .map_ok(|(name, entry)| {
                let entry = match name.as_slice() {
                    b"x" => base_x.clone().expect("setup: the base has `dir1/x`"),
                    _ => entry,
                };
                (
                    MPathElement::from_smallvec(name).expect("valid name"),
                    entry,
                )
            })
            .try_collect()
            .await?;
        augmented.augmented_manifest.subentries =
            ShardedMapV2Node::from_entries(&ctx, blobstore, altered).await?;
        blobstore
            .unlink(&ctx, &augmented_id.blobstore_key())
            .await?;
        augmented.store(&ctx, blobstore).await?;
        let altered = blobstore
            .get(&ctx, &augmented_id.blobstore_key())
            .await?
            .expect("setup: the altered record is stored")
            .into_bytes();

        if !hg_tree_stored {
            // With `dir1`'s Hg tree deleted too, neither can be used: the
            // backfill fails, saying why, and derivation derives the draft from
            // its file changes, which gives today's root and overwrites the
            // altered record.
            remove(&ctx, &repo, &draft_dir1.blobstore_key())
                .await?
                .expect("setup: `dir1`'s Hg tree is stored");
            set_stage(2);
            let err = backfill(&ctx, &repo, draft)
                .await
                .expect_err("the backfill cannot read `dir1`");
            assert!(
                format!("{err:#}").contains("cannot be used"),
                "the error names the unusable augmented tree: {err:#}",
            );
            let root = derive_augmented(&ctx, &repo, draft).await;
            set_stage(0);
            assert_eq!(
                root?.hg_augmented_manifest_id(),
                expected.0,
                "root of {draft}"
            );
            let stored = blobstore
                .get(&ctx, &augmented_id.blobstore_key())
                .await?
                .expect("dir1's record is stored")
                .into_bytes();
            assert_ne!(
                stored, altered,
                "storage no longer holds the altered record"
            );
            assert_eq!(stored, original, "storage holds dir1's record again");
            continue;
        }

        // With `dir1`'s Hg tree stored, derivation reads it instead of the
        // augmented tree.
        set_stage(2);
        hg_tree_reads(&tracing);
        let root = derive_augmented(&ctx, &repo, draft)
            .await?
            .hg_augmented_manifest_id();

        assert_eq!(
            hg_tree_reads(&tracing),
            BTreeSet::from([draft_root, draft_dir1]),
            "derivation reads the Hg tree of `dir1`, whose augmented tree does not hash to its id",
        );
        assert_eq!(root, expected.0, "root of {draft}");
        assert_eq!(
            root.load(&ctx, blobstore).await?,
            expected.1[&MPath::ROOT],
            "the draft's root record, which holds `dir1`'s entry, should equal the \
         backfill's",
        );
    }
    Ok(())
}

/// A stored augmented tree that holds another directory's record, consistent
/// in itself, is not used either: loading a record checks that it is the
/// requested tree.
#[mononoke::fbinit_test]
async fn test_draft_sharing_a_directory_whose_augmented_tree_holds_another_record(
    fb: FacebookInit,
) -> Result<()> {
    for hg_tree_stored in [false, true] {
        let ctx = CoreContext::test_mock(fb);
        let (repo, tracing) = test_repo(fb).await?;
        let base = derived_base(&ctx, &repo).await?;
        // As in the shared changed directory test, with `dir1`'s augmented tree
        // replaced by the record of the base's `dir1`.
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
        let draft_root = hg_tree(&ctx, &repo, draft, "").await?;
        let draft_dir1 = hg_tree(&ctx, &repo, draft, "dir1").await?;
        let base_dir1 = hg_tree(&ctx, &repo, base, "dir1").await?;
        let expected = backfill(&ctx, &repo, draft).await?;

        let blobstore = repo.repo_blobstore();
        let augmented_key = HgAugmentedManifestId::new(draft_dir1.into_nodehash()).blobstore_key();
        let original = blobstore
            .get(&ctx, &augmented_key)
            .await?
            .expect("setup: dir1's record is stored")
            .into_bytes();
        let other = blobstore
            .get(
                &ctx,
                &HgAugmentedManifestId::new(base_dir1.into_nodehash()).blobstore_key(),
            )
            .await?
            .expect("setup: the base's `dir1` has a record")
            .into_bytes();
        blobstore.unlink(&ctx, &augmented_key).await?;
        blobstore
            .put(&ctx, augmented_key.clone(), other.clone())
            .await?;

        if !hg_tree_stored {
            // With `dir1`'s Hg tree deleted too, derivation cannot read `dir1`,
            // so it derives the draft from its file changes, which gives today's
            // root and overwrites the other directory's record.
            remove(&ctx, &repo, &draft_dir1.blobstore_key())
                .await?
                .expect("setup: `dir1`'s Hg tree is stored");
            set_stage(2);
            let root = derive_augmented(&ctx, &repo, draft).await;
            set_stage(0);
            assert_eq!(
                root?.hg_augmented_manifest_id(),
                expected.0,
                "root of {draft}"
            );
            let stored = blobstore
                .get(&ctx, &augmented_key)
                .await?
                .expect("dir1's record is stored")
                .into_bytes();
            assert_ne!(
                stored, other,
                "storage no longer holds the other directory's record"
            );
            assert_eq!(stored, original, "storage holds dir1's record again");
            continue;
        }

        // With `dir1`'s Hg tree stored, derivation reads it instead of the
        // augmented tree.
        set_stage(2);
        hg_tree_reads(&tracing);
        let root = derive_augmented(&ctx, &repo, draft)
            .await?
            .hg_augmented_manifest_id();
        assert_eq!(
            hg_tree_reads(&tracing),
            BTreeSet::from([draft_root, draft_dir1]),
            "derivation reads the Hg tree of `dir1`, whose augmented tree is another directory's",
        );
        assert_eq!(root, expected.0, "root of {draft}");
    }
    Ok(())
}

/// Uploads, on a derived base, a draft that changes `dir1` and adds `dir3`,
/// with every Hg tree stored. Returns the draft and the ids of those two
/// directories, which have no stored augmented trees.
async fn draft_changing_dir1_and_dir3(
    ctx: &CoreContext,
    repo: &Repo,
) -> Result<(ChangesetId, [HgManifestId; 2])> {
    let base = derived_base(ctx, repo).await?;
    let draft = CreateCommitContext::new(ctx, repo, vec![base])
        .add_file("dir1/x", "x2")
        .add_file("dir3/z", "z")
        .commit()
        .await?;
    fixtures::store_hg_changesets_as_uploaded(ctx, repo, vec![draft]).await?;
    let dirs = [
        hg_tree(ctx, repo, draft, "dir1").await?,
        hg_tree(ctx, repo, draft, "dir3").await?,
    ];
    Ok((draft, dirs))
}

#[mononoke::fbinit_test]
async fn test_read_order_follows_the_stage(fb: FacebookInit) -> Result<()> {
    for (stage, augmented_first) in [(0, false), (1, false), (2, true)] {
        let ctx = CoreContext::test_mock(fb);
        let (repo, tracing) = test_repo(fb).await?;
        let (draft, dirs) = draft_changing_dir1_and_dir3(&ctx, &repo).await?;
        let expected = backfill(&ctx, &repo, draft).await?;

        set_stage(stage);
        tracing.tracing_gets();
        let root = derive_augmented(&ctx, &repo, draft)
            .await?
            .hg_augmented_manifest_id();
        let gets = tracing.tracing_gets();
        set_stage(0);

        assert_eq!(root, expected.0, "root of {draft} at stage {stage}");
        for dir in dirs {
            let position = |key: String| gets.iter().position(|get| get.ends_with(&key));
            let hg_tree = position(dir.blobstore_key())
                .unwrap_or_else(|| panic!("stage {stage}: the Hg tree {dir} is read"));
            let augmented =
                position(HgAugmentedManifestId::new(dir.into_nodehash()).blobstore_key());
            assert_eq!(
                augmented.is_some_and(|augmented| augmented < hg_tree),
                augmented_first,
                "stage {stage}: the stored augmented tree of {dir} is read before its Hg tree only once \
                 the repo stops writing Hg trees",
            );
            if !augmented_first {
                assert_eq!(
                    augmented, None,
                    "stage {stage}: with its Hg tree stored, the augmented tree of {dir} is not read",
                );
            }
        }
    }
    Ok(())
}

/// Hg trees can be deleted at stage 1 too, and rolling back from stage 2 to 1
/// keeps the deleted ones deleted: reading Hg trees first then falls back to
/// the stored augmented tree.
#[mononoke::fbinit_test]
async fn test_draft_sharing_a_deleted_hg_tree_at_stage_1(fb: FacebookInit) -> Result<()> {
    let ctx = CoreContext::test_mock(fb);
    let (repo, tracing) = test_repo(fb).await?;
    let base = derived_base(&ctx, &repo).await?;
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
    let draft_root = hg_tree(&ctx, &repo, draft, "").await?;
    let draft_dir1 = hg_tree(&ctx, &repo, draft, "dir1").await?;
    let expected = backfill(&ctx, &repo, draft).await?;
    delete_hg_trees_with_augmented_trees(&ctx, &repo, &[base, derived]).await?;

    set_stage(1);
    hg_tree_reads(&tracing);
    let root = derive_augmented(&ctx, &repo, draft)
        .await?
        .hg_augmented_manifest_id();
    let reads = hg_tree_reads(&tracing);
    set_stage(0);

    assert_eq!(root, expected.0, "root of {draft}");
    assert_eq!(
        load_augmented_directory_envelopes(&ctx, repo.repo_blobstore(), root).await?,
        expected.1,
        "directory envelopes of {draft} should equal the backfill's from before deletion",
    );
    assert_eq!(
        reads,
        BTreeSet::from([draft_root, draft_dir1]),
        "at stage 1 derivation tries `dir1`'s deleted Hg tree first, then takes the \
         augmented tree stored under its id",
    );
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_invalid_stage_fails_derivation_from_hg(fb: FacebookInit) -> Result<()> {
    let ctx = CoreContext::test_mock(fb);
    let (repo, _tracing) = test_repo(fb).await?;
    let (draft, _dirs) = draft_changing_dir1_and_dir3(&ctx, &repo).await?;

    set_stage(3);
    let result = derive_augmented(&ctx, &repo, draft).await;
    set_stage(0);

    let err = result.expect_err("an invalid stage does not choose a read order");
    assert!(
        format!("{err:#}").contains(HGMANIFEST_RETIREMENT_STAGE),
        "the error names the JustKnob: {err:#}",
    );
    Ok(())
}
