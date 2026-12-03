/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Tree upload's augmented build against canonical derivation, for the shapes
//! where building trees on their own tasks, each after its first parent when
//! that parent is in the same request, and reusing the parent's unchanged
//! shards could change the result: very large and deep directories, stacks,
//! merges, ACL files, failures, and the order builds finish in.
//!
//! Every successful build here is checked the same way: each envelope is
//! byte-identical to the one canonical derivation stored for the same tree,
//! and every shard and ACL node the build wrote is one canonical derivation
//! also stored, byte for byte.

use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::hash_map::DefaultHasher;
use std::fmt;
use std::hash::Hash;
use std::hash::Hasher;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use acl_manifest::RootAclManifestId;
use anyhow::Context;
use anyhow::Result;
use async_trait::async_trait;
use blobstore::BlobstoreBytes;
use blobstore::BlobstoreGetData;
use blobstore::BlobstoreIsPresent;
use blobstore::KeyedBlobstore;
use blobstore::Loadable;
use blobstore::Storable;
use cacheblob::MemWritesKeyedBlobstore;
use context::CoreContext;
use derived_data_manager::BonsaiDerivable;
use fbinit::FacebookInit;
use futures::FutureExt;
use futures::TryStreamExt;
use justknobs::test_helpers::JustKnobsInMemory;
use justknobs::test_helpers::KnobVal;
use justknobs::test_helpers::with_just_knobs_async;
use manifest::Entry;
use manifest::ManifestOps;
use manifest::find_intersection_of_diffs;
use mercurial_derivation::derive_hg_augmented_manifest;
use mercurial_derivation::upload_augmented_manifest::DirectoryAcl;
use mercurial_derivation::upload_augmented_manifest::UploadTreeAugmented;
use mercurial_derivation::upload_augmented_manifest::UploadTreeBuildError;
use mercurial_derivation::upload_augmented_manifest::build_augmented_manifests_for_uploaded_trees;
use mercurial_derivation::upload_augmented_manifest::store_uploaded_tree_envelopes;
use mercurial_types::HgAugmentedManifestId;
use mercurial_types::HgManifestEnvelope;
use mercurial_types::HgManifestId;
use mercurial_types::HgNodeHash;
use mercurial_types::blobs::HgBlobManifest;
use mercurial_types::blobs::fetch_manifest_envelope;
use mononoke_macros::mononoke;
use mononoke_types::ChangesetId;
use mononoke_types::ContentMetadataV2Id;
use mononoke_types::MPath;
use mononoke_types::typed_hash::BlobstoreKey;
use rand::SeedableRng;
use rand::seq::SliceRandom;
use rand_xorshift::XorShiftRng;
use repo_blobstore::RepoBlobstore;
use repo_blobstore::RepoBlobstoreRef;
use repo_derived_data::RepoDerivedDataRef;
use restricted_paths::RestrictedPathsRef;
use tests_utils::CreateCommitContext;
use tokio::sync::Barrier;
use tokio::time::timeout;

use crate::Repo;
use crate::augmented_manifest_tests::DenyGetKeyedBlobstore;
use crate::augmented_manifest_tests::TEST_ACL_CONTENT;
use crate::augmented_manifest_tests::derive_acl_overlay;
use crate::augmented_manifest_tests::hg_manifest_id_of;
use crate::augmented_manifest_tests::uploaded_trees_for;

/// The most tree builds one upload runs at once.
const BUILDS_AT_ONCE: usize = 6;

/// A stored node of an augmented manifest's sharded map.
const SHARD_KEY: &str = "hgaugmentedmanifest.map2node.";

fn augmented_key(id: HgNodeHash) -> String {
    HgAugmentedManifestId::new(id).blobstore_key()
}

/// Holds reads of chosen keys until `BUILDS_AT_ONCE` of them wait together,
/// recording how many waited at once and on which tasks.
#[derive(Debug)]
struct Gate {
    keys: HashSet<String>,
    together: Barrier,
    in_flight: AtomicUsize,
    max_in_flight: AtomicUsize,
    tasks: Mutex<HashSet<tokio::task::Id>>,
}

impl Gate {
    fn new(keys: HashSet<String>) -> Self {
        Self {
            keys,
            together: Barrier::new(BUILDS_AT_ONCE),
            in_flight: AtomicUsize::new(0),
            max_in_flight: AtomicUsize::new(0),
            tasks: Mutex::new(HashSet::new()),
        }
    }

    async fn pass(&self, key: &str) {
        if !self.keys.contains(key) {
            return;
        }
        if let Some(task) = tokio::task::try_id() {
            self.tasks.lock().expect("not poisoned").insert(task);
        }
        let waiting = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_in_flight.fetch_max(waiting, Ordering::SeqCst);
        // A last, smaller wave is let through by the timeout.
        let _ = timeout(Duration::from_secs(5), self.together.wait()).await;
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
    }
}

/// What the build sees as its blobstore: the request's in-memory overlay,
/// with every read and write recorded.
#[derive(Debug)]
struct Observed {
    inner: Arc<MemWritesKeyedBlobstore<DenyGetKeyedBlobstore<RepoBlobstore>>>,
    gets: Mutex<Vec<String>>,
    puts: Mutex<Vec<(String, BlobstoreBytes)>>,
    /// Delays each read by up to 2 ms, taken from the key and this seed, so
    /// builds finish in an order that depends on the seed.
    delay_seed: Option<u64>,
    gate: Option<Gate>,
}

impl fmt::Display for Observed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Observed<{}>", self.inner)
    }
}

#[async_trait]
impl KeyedBlobstore for Observed {
    async fn get<'a>(
        &'a self,
        ctx: &'a CoreContext,
        key: &'a str,
    ) -> Result<Option<BlobstoreGetData>> {
        self.gets
            .lock()
            .expect("not poisoned")
            .push(key.to_string());
        if let Some(gate) = &self.gate {
            gate.pass(key).await;
        }
        if let Some(seed) = self.delay_seed {
            let mut hasher = DefaultHasher::new();
            (seed, key).hash(&mut hasher);
            tokio::time::sleep(Duration::from_micros(hasher.finish() % 2000)).await;
        }
        self.inner.get(ctx, key).await
    }

    async fn put<'a>(
        &'a self,
        ctx: &'a CoreContext,
        key: String,
        value: BlobstoreBytes,
    ) -> Result<()> {
        self.puts
            .lock()
            .expect("not poisoned")
            .push((key.clone(), value.clone()));
        self.inner.put(ctx, key, value).await
    }

    async fn is_present<'a>(
        &'a self,
        ctx: &'a CoreContext,
        key: &'a str,
    ) -> Result<BlobstoreIsPresent> {
        self.inner.is_present(ctx, key).await
    }

    async fn copy<'a>(
        &'a self,
        ctx: &'a CoreContext,
        old_key: &'a str,
        new_key: String,
    ) -> Result<()> {
        self.inner.copy(ctx, old_key, new_key).await
    }

    async fn unlink<'a>(&'a self, ctx: &'a CoreContext, key: &'a str) -> Result<()> {
        self.inner.unlink(ctx, key).await
    }
}

/// Canonical derivation's store, with the records an upload must not find
/// hidden, under the request's in-memory overlay.
struct Stores {
    observed: Arc<Observed>,
}

impl Stores {
    fn new(
        repo: &Repo,
        hidden: HashSet<String>,
        delay_seed: Option<u64>,
        gate: Option<Gate>,
    ) -> Self {
        let observed = Arc::new(Observed {
            inner: Arc::new(MemWritesKeyedBlobstore::new(
                DenyGetKeyedBlobstore::missing(repo.repo_blobstore().clone(), hidden),
            )),
            gets: Mutex::new(Vec::new()),
            puts: Mutex::new(Vec::new()),
            delay_seed,
            gate,
        });
        Self { observed }
    }

    fn blobstore(&self) -> Arc<dyn KeyedBlobstore> {
        self.observed.clone()
    }

    fn gets(&self) -> Vec<String> {
        self.observed.gets.lock().expect("not poisoned").clone()
    }

    fn take_puts(&self) -> Vec<(String, BlobstoreBytes)> {
        std::mem::take(&mut *self.observed.puts.lock().expect("not poisoned"))
    }
}

async fn build(
    ctx: &CoreContext,
    repo: &Repo,
    stores: &Stores,
    trees: Vec<HgManifestEnvelope>,
) -> Result<Vec<UploadTreeAugmented>> {
    build_augmented_manifests_for_uploaded_trees(
        ctx,
        &stores.blobstore(),
        repo.restricted_paths().config_based(),
        trees,
    )
    .await
}

/// Commits, parents first, each derived canonically.
struct History {
    hg: HashMap<ChangesetId, HgManifestId>,
    parents: HashMap<ChangesetId, Vec<ChangesetId>>,
}

async fn derive_history(
    ctx: &CoreContext,
    repo: &Repo,
    commits: &[ChangesetId],
) -> Result<History> {
    let mut history = History {
        hg: HashMap::new(),
        parents: HashMap::new(),
    };
    let mut roots: HashMap<ChangesetId, HgAugmentedManifestId> = HashMap::new();
    for cs_id in commits {
        let parents: Vec<ChangesetId> = cs_id
            .load(ctx, repo.repo_blobstore())
            .await?
            .parents()
            .collect();
        let parent_roots = parents
            .iter()
            .map(|parent| {
                roots
                    .get(parent)
                    .copied()
                    .with_context(|| format!("{parent} must come before its child {cs_id}"))
            })
            .collect::<Result<Vec<_>>>()?;
        let hg = hg_manifest_id_of(ctx, repo, *cs_id).await?;
        let root = derive_hg_augmented_manifest::derive_from_hg_manifest_and_parents(
            ctx,
            repo.repo_blobstore(),
            hg,
            parent_roots,
            &Default::default(),
            repo.restricted_paths().config_based(),
            derive_acl_overlay(ctx, repo, *cs_id).await?,
        )
        .await?;
        assert_eq!(root.into_nodehash(), hg.into_nodehash());
        roots.insert(*cs_id, root);
        history.hg.insert(*cs_id, hg);
        history.parents.insert(*cs_id, parents);
    }
    Ok(history)
}

/// A tree the client sends for a commit: one no parent of the commit has.
#[derive(Clone, Debug)]
struct UploadedTree {
    commit: ChangesetId,
    path: MPath,
    id: HgManifestId,
}

async fn new_trees(
    ctx: &CoreContext,
    repo: &Repo,
    history: &History,
    cs_id: ChangesetId,
) -> Result<Vec<UploadedTree>> {
    let parents = history.parents[&cs_id]
        .iter()
        .map(|parent| history.hg[parent])
        .collect();
    let mut trees: Vec<UploadedTree> = find_intersection_of_diffs(
        ctx.clone(),
        repo.repo_blobstore().clone(),
        history.hg[&cs_id],
        parents,
    )
    .try_filter_map(|(path, entry)| async move {
        Ok(entry.into_tree().map(|id| UploadedTree {
            commit: cs_id,
            path,
            id,
        }))
    })
    .try_collect()
    .await?;
    // As the client sends them: deeper trees first.
    trees.sort_by_key(|tree| std::cmp::Reverse(tree.path.num_components()));
    Ok(trees)
}

struct Case<'a> {
    /// Commits whose new trees the client sends in this one request, oldest first.
    uploaded: &'a [ChangesetId],
    /// Commits whose augmented manifests are not stored yet, besides the uploaded ones.
    not_stored: &'a [ChangesetId],
    /// Non-zero: shuffle the request and delay reads, both from this seed.
    seed: u64,
}

struct Run {
    trees: Vec<UploadedTree>,
    built: Vec<UploadTreeAugmented>,
    gets: Vec<String>,
    /// Keys the build wrote, envelopes excluded.
    puts: Vec<String>,
}

impl Run {
    fn filenode_loads(&self) -> usize {
        self.gets
            .iter()
            .filter(|key| key.starts_with("hgfilenode.sha1."))
            .count()
    }

    fn shard_writes(&self) -> usize {
        self.puts
            .iter()
            .filter(|key| key.starts_with(SHARD_KEY))
            .count()
    }

    fn reads_of_uploaded_records(&self) -> Vec<&String> {
        let uploaded: HashSet<String> = self
            .trees
            .iter()
            .map(|tree| augmented_key(tree.id.into_nodehash()))
            .collect();
        self.gets
            .iter()
            .filter(|key| uploaded.contains(*key))
            .collect()
    }

    /// The whole output, by tree, to compare runs that built in other orders.
    fn by_tree(&self) -> Vec<String> {
        let mut built: Vec<String> = self.built.iter().map(|tree| format!("{tree:?}")).collect();
        built.sort();
        built
    }
}

/// Send `case.uploaded`'s new trees in one request and check the build
/// against canonical derivation.
async fn upload(ctx: &CoreContext, repo: &Repo, history: &History, case: Case<'_>) -> Result<Run> {
    let mut trees = Vec::new();
    let mut seen = HashSet::new();
    for cs_id in case.uploaded {
        trees.extend(
            new_trees(ctx, repo, history, *cs_id)
                .await?
                .into_iter()
                .filter(|tree| seen.insert(tree.id)),
        );
    }
    let mut envelopes = Vec::with_capacity(trees.len());
    for tree in &trees {
        envelopes.push(fetch_manifest_envelope(ctx, repo.repo_blobstore(), tree.id).await?);
    }

    // A tree listed but not sent was uploaded earlier, so it stays stored.
    let listed: HashSet<HgNodeHash> = envelopes
        .iter()
        .map(|envelope| HgBlobManifest::parse(envelope.clone()))
        .collect::<Result<Vec<_>>>()?
        .iter()
        .flat_map(|manifest| {
            manifest
                .content()
                .files
                .values()
                .filter_map(|entry| entry.clone().into_tree().map(|id| id.into_nodehash()))
                .collect::<Vec<_>>()
        })
        .collect();
    let mut hidden: HashSet<String> = trees
        .iter()
        .map(|tree| augmented_key(tree.id.into_nodehash()))
        .collect();
    for cs_id in case.not_stored {
        hidden.extend(
            new_trees(ctx, repo, history, *cs_id)
                .await?
                .into_iter()
                .filter(|tree| !listed.contains(&tree.id.into_nodehash()))
                .map(|tree| augmented_key(tree.id.into_nodehash())),
        );
    }

    if case.seed != 0 {
        envelopes.shuffle(&mut XorShiftRng::seed_from_u64(case.seed));
    }
    let stores = Stores::new(repo, hidden, (case.seed != 0).then_some(case.seed), None);
    let built = build(ctx, repo, &stores, envelopes).await?;
    let gets = stores.gets();
    let writes = stores.take_puts();

    let mut built_ids: Vec<HgNodeHash> = built.iter().map(|tree| tree.node_id).collect();
    let mut sent_ids: Vec<HgNodeHash> = trees.iter().map(|tree| tree.id.into_nodehash()).collect();
    built_ids.sort();
    sent_ids.sort();
    assert_eq!(built_ids, sent_ids, "every tree sent is built exactly once");

    for (key, bytes) in &writes {
        let canonical = repo
            .repo_blobstore()
            .get(ctx, key)
            .await?
            .with_context(|| {
                format!("the build wrote {key}, which canonical derivation never stored")
            })?
            .into_raw_bytes();
        assert_eq!(
            &canonical,
            bytes.as_bytes(),
            "the build wrote {key} with other bytes than canonical derivation"
        );
    }

    for tree in &built {
        let pointer = match &tree.acl {
            DirectoryAcl::Node(entry) => Some(entry.id),
            DirectoryAcl::NotNeeded | DirectoryAcl::Empty => None,
        };
        assert_eq!(
            pointer, tree.envelope.augmented_manifest.acl_manifest_directory_id,
            "{}: the ACL node handed back is the one in the envelope",
            tree.node_id
        );
    }

    store_uploaded_tree_envelopes(ctx, &stores.blobstore(), &built).await?;
    for tree in &trees {
        let key = augmented_key(tree.id.into_nodehash());
        let uploaded = stores
            .observed
            .inner
            .get(ctx, &key)
            .await?
            .with_context(|| format!("no envelope stored for {}", tree.id))?
            .into_raw_bytes();
        let canonical = repo
            .repo_blobstore()
            .get(ctx, &key)
            .await?
            .with_context(|| format!("canonical derivation stored no envelope for {}", tree.id))?
            .into_raw_bytes();
        assert_eq!(
            uploaded, canonical,
            "{} at {:?} in {}: the uploaded envelope is byte-identical to the canonical one",
            tree.id, tree.path, tree.commit
        );
    }

    Ok(Run {
        trees,
        built,
        gets,
        puts: writes.into_iter().map(|(key, _)| key).collect(),
    })
}

/// Leaves of each uploaded tree whose filenode or type differs from its first
/// parent's: what a build reusing the first parent must load.
async fn leaves_changed_since_first_parent(
    ctx: &CoreContext,
    repo: &Repo,
    trees: &[UploadedTree],
) -> Result<usize> {
    let mut changed = 0;
    for tree in trees {
        let manifest = tree.id.load(ctx, repo.repo_blobstore()).await?;
        let parent_files = match manifest.p1() {
            Some(p1) => HgManifestId::new(p1)
                .load(ctx, repo.repo_blobstore())
                .await?
                .content()
                .files
                .clone(),
            None => Default::default(),
        };
        changed += manifest
            .content()
            .files
            .iter()
            .filter(|(name, entry)| {
                matches!(entry, Entry::Leaf(_)) && parent_files.get(*name) != Some(*entry)
            })
            .count();
    }
    Ok(changed)
}

fn acl_pointers_on() -> JustKnobsInMemory {
    JustKnobsInMemory::new(HashMap::from([(
        "scm/mononoke:add_acl_manifest_pointer".to_string(),
        KnobVal::Bool(true),
    )]))
}

async fn commit_files(
    ctx: &CoreContext,
    repo: &Repo,
    parents: Vec<ChangesetId>,
    files: impl IntoIterator<Item = (String, Option<String>)>,
) -> Result<ChangesetId> {
    let commit = files.into_iter().fold(
        CreateCommitContext::new(ctx, repo, parents),
        |commit, (path, content)| match content {
            Some(content) => commit.add_file(path.as_str(), content),
            None => commit.delete_file(path.as_str()),
        },
    );
    commit.commit().await
}

/// What it tests: a stack whose trees are all in one request builds each tree
/// after its first parent and from that parent's build, so it loads only the
/// files that changed since the first parent, never reads a record the request
/// itself will write, and still builds canonical bytes.
///
/// Why it matters: a stacked tree's first parent is usually in the same
/// request, where nothing is stored yet, so without it the tree is built from
/// an older stored version or from scratch, loading every file changed since.
#[mononoke::fbinit_test]
async fn test_upload_stack_builds_each_tree_from_its_first_parent(fb: FacebookInit) -> Result<()> {
    let ctx = CoreContext::test_mock(fb);
    let repo: Repo = test_repo_factory::build_empty(fb).await?;

    let base = commit_files(
        &ctx,
        &repo,
        vec![],
        (0..300).map(|i| (format!("big/f{i:03}"), Some(format!("base {i}")))),
    )
    .await?;
    let mut commits = vec![base];
    for n in 1..=3 {
        let parent = *commits.last().context("not empty")?;
        commits.push(
            commit_files(
                &ctx,
                &repo,
                vec![parent],
                [(format!("big/f{n:03}"), Some(format!("v{n}")))],
            )
            .await?,
        );
    }
    let history = derive_history(&ctx, &repo, &commits).await?;

    let run = upload(
        &ctx,
        &repo,
        &history,
        Case {
            uploaded: &commits[1..],
            not_stored: &[],
            seed: 0,
        },
    )
    .await?;

    // Each commit changes one file of big/ from its first parent. Against the
    // stored base instead the versions would load one, two and three files.
    assert_eq!(
        leaves_changed_since_first_parent(&ctx, &repo, &run.trees).await?,
        3
    );
    assert_eq!(
        run.filenode_loads(),
        3,
        "only files changed since each tree's first parent are loaded"
    );
    assert_eq!(
        run.reads_of_uploaded_records(),
        Vec::<&String>::new(),
        "no build reads a record that the request itself will write"
    );
    Ok(())
}

/// What it tests: at most six builds run at once, each on its own task, and
/// six do run at once when six trees are ready.
///
/// Why it matters: builds that share one task share one core, which is what
/// makes large uploads slow; more than six at once costs a server task more
/// memory than its first canary should risk.
#[mononoke::fbinit_test]
fn test_upload_builds_run_on_their_own_tasks_six_at_once(fb: FacebookInit) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(8)
        .enable_all()
        .build()?;
    runtime.block_on(async move {
        let ctx = CoreContext::test_mock(fb);
        let repo: Repo = test_repo_factory::build_empty(fb).await?;
        let dirs = 2 * BUILDS_AT_ONCE;
        let parent = commit_files(
            &ctx,
            &repo,
            vec![],
            (0..dirs).map(|i| (format!("d{i:02}/file"), Some(format!("parent {i}")))),
        )
        .await?;
        let child = commit_files(
            &ctx,
            &repo,
            vec![parent],
            (0..dirs).map(|i| (format!("d{i:02}/file"), Some(format!("child {i}")))),
        )
        .await?;
        let history = derive_history(&ctx, &repo, &[parent, child]).await?;
        let trees = new_trees(&ctx, &repo, &history, child).await?;
        assert_eq!(
            trees.len(),
            dirs + 1,
            "every directory and the root are new"
        );

        // Each directory's build starts by reading its parent's record.
        let mut gated = HashSet::new();
        for i in 0..dirs {
            let path = MPath::new(format!("d{i:02}"))?;
            let parent_dir = history.hg[&parent]
                .find_entry(ctx.clone(), repo.repo_blobstore().clone(), path)
                .await?
                .and_then(|entry| entry.into_tree())
                .context("the parent has the directory")?;
            gated.insert(augmented_key(parent_dir.into_nodehash()));
        }
        let mut envelopes = Vec::new();
        for tree in &trees {
            envelopes.push(fetch_manifest_envelope(&ctx, repo.repo_blobstore(), tree.id).await?);
        }
        let stores = Stores::new(
            &repo,
            trees
                .iter()
                .map(|tree| augmented_key(tree.id.into_nodehash()))
                .collect(),
            None,
            Some(Gate::new(gated)),
        );
        let built = build(&ctx, &repo, &stores, envelopes).await?;
        assert_eq!(built.len(), dirs + 1);

        let gate = stores.observed.gate.as_ref().context("gated")?;
        assert_eq!(
            gate.max_in_flight.load(Ordering::SeqCst),
            BUILDS_AT_ONCE,
            "six builds, and no more, wait together"
        );
        let tasks = gate.tasks.lock().expect("not poisoned").clone();
        assert_eq!(
            tasks.len(),
            dirs,
            "each directory's build ran on its own task"
        );
        assert!(
            tokio::task::try_id().is_none_or(|own| !tasks.contains(&own)),
            "no build ran on the caller's task"
        );
        anyhow::Ok(())
    })
}

/// What it tests: a directory of 20,000 files, spread over many shards, and a
/// directory nested 24 deep, changed by a stack of four commits, build
/// canonical bytes whether the stack's base is stored, is not stored at all,
/// or the first two commits of the stack are stored too; each version loads
/// only the files changed since its first parent and reads that parent's
/// shards as the request built them.
///
/// Why it matters: very large directories are where uploads are slow and where
/// the reuse saves the most, and their maps have many shards whose bytes must
/// match canonical derivation exactly.
#[mononoke::fbinit_test]
async fn test_upload_very_large_and_deep_directories_in_a_stack(fb: FacebookInit) -> Result<()> {
    const FILES: usize = 20_000;
    const DEPTH: usize = 24;
    let ctx = CoreContext::test_mock(fb);
    let repo: Repo = test_repo_factory::build_empty(fb).await?;
    let deep_dir = |depth: usize| {
        let levels: Vec<String> = (1..=depth).map(|level| format!("d{level}")).collect();
        format!("deep/{}", levels.join("/"))
    };

    let base = commit_files(
        &ctx,
        &repo,
        vec![],
        (0..FILES)
            .map(|i| (format!("big/f{i:05}"), Some(format!("base {i}"))))
            .chain((1..=DEPTH).map(|depth| {
                (
                    format!("{}/file", deep_dir(depth)),
                    Some(format!("level {depth}")),
                )
            })),
    )
    .await?;
    let mut commits = vec![base];
    for n in 1..=4usize {
        let parent = *commits.last().context("not empty")?;
        let changes = (0..50)
            .map(|i| {
                (
                    format!("big/f{:05}", (n * 997 + i * 389) % 18_000),
                    Some(format!("v{n} {i}")),
                )
            })
            .chain((0..10).map(|i| (format!("big/new{n}_{i}"), Some(format!("new {n} {i}")))))
            .chain((0..5).map(|i| (format!("big/f{:05}", 19_000 + n * 10 + i), None)))
            .chain([
                (
                    format!("{}/file", deep_dir(DEPTH)),
                    Some(format!("deepest v{n}")),
                ),
                (
                    format!("{}/file", deep_dir(n * 5)),
                    Some(format!("level {} v{n}", n * 5)),
                ),
            ]);
        commits.push(commit_files(&ctx, &repo, vec![parent], changes).await?);
    }
    let history = derive_history(&ctx, &repo, &commits).await?;

    let stacked = upload(
        &ctx,
        &repo,
        &history,
        Case {
            uploaded: &commits[1..],
            not_stored: &[],
            seed: 0,
        },
    )
    .await?;
    assert_eq!(
        stacked.filenode_loads(),
        leaves_changed_since_first_parent(&ctx, &repo, &stacked.trees).await?,
        "each version loads only the files changed since its first parent"
    );
    assert!(stacked.reads_of_uploaded_records().is_empty());
    let written: HashSet<&String> = stacked.puts.iter().collect();
    assert!(
        stacked
            .gets
            .iter()
            .any(|key| key.starts_with(SHARD_KEY) && written.contains(key)),
        "a later version reads shards that an earlier version's build wrote"
    );

    upload(
        &ctx,
        &repo,
        &history,
        Case {
            uploaded: &commits[1..],
            not_stored: &[base],
            seed: 0,
        },
    )
    .await?;
    upload(
        &ctx,
        &repo,
        &history,
        Case {
            uploaded: &commits[3..],
            not_stored: &[],
            seed: 0,
        },
    )
    .await?;
    Ok(())
}

/// What it tests: in a directory of 20,000 files, a commit that changes one
/// file writes only the shards on the way to that file, whether its first
/// parent is stored or built in the same request, while building the same
/// directory with nothing to reuse writes all of its shards.
///
/// Why it matters: tree upload persists every blob its build writes, so a
/// build that makes a large directory's map anew writes all of its shards
/// again for one changed file, on every upload of that directory.
#[mononoke::fbinit_test]
async fn test_upload_one_changed_file_writes_only_the_shards_it_changes(
    fb: FacebookInit,
) -> Result<()> {
    let ctx = CoreContext::test_mock(fb);
    let repo: Repo = test_repo_factory::build_empty(fb).await?;
    let base = commit_files(
        &ctx,
        &repo,
        vec![],
        (0..20_000).map(|i| (format!("big/f{i:05}"), Some(format!("base {i}")))),
    )
    .await?;
    let first = commit_files(
        &ctx,
        &repo,
        vec![base],
        [("big/f12345".to_string(), Some("first".to_string()))],
    )
    .await?;
    let second = commit_files(
        &ctx,
        &repo,
        vec![first],
        [("big/f17654".to_string(), Some("second".to_string()))],
    )
    .await?;
    let history = derive_history(&ctx, &repo, &[base, first, second]).await?;
    let mut runs = Vec::new();
    for (uploaded, not_stored) in [
        (vec![first], vec![base]),
        (vec![first], vec![]),
        (vec![first, second], vec![]),
    ] {
        let case = Case {
            uploaded: &uploaded,
            not_stored: &not_stored,
            seed: 0,
        };
        runs.push(upload(&ctx, &repo, &history, case).await?);
    }
    let [from_nothing, alone, stacked] = &runs[..] else {
        anyhow::bail!("three runs");
    };

    // Names `f00000` to `f19999` split by digit. Each thousand-file node
    // `f0d` and `f1d` fits in one shard, and its parent `f0` or `f1` keeps the
    // first of them inline and stores the other nine; the root inlines `f0`
    // and stores `f1`. `f12345` lies in the stored `f12` under the stored
    // `f1`, so one changed file there rewrites those two shards.
    assert_eq!(
        from_nothing.shard_writes(),
        19,
        "with nothing to reuse, every shard is written"
    );
    assert_eq!(
        alone.shard_writes(),
        2,
        "with the first parent stored, only the two shards on the way to the changed file"
    );
    assert_eq!(
        stacked.shard_writes(),
        4,
        "each version writes only the two shards on the way to its changed file"
    );
    Ok(())
}

/// What it tests: merges uploaded with their first parent's branch in the
/// same request, with both branches in it, and with only the second parent's
/// branch in it, build canonical bytes.
///
/// Why it matters: the reuse follows first parents only; a merge's tree must
/// come out the same whichever of its parents are in the request.
#[mononoke::fbinit_test]
async fn test_upload_merges_in_a_stack(fb: FacebookInit) -> Result<()> {
    let ctx = CoreContext::test_mock(fb);
    let repo: Repo = test_repo_factory::build_empty(fb).await?;
    let file = |path: &str, content: &str| (path.to_string(), Some(content.to_string()));

    let base = commit_files(
        &ctx,
        &repo,
        vec![],
        [
            file("a/x", "x"),
            file("a/y", "y"),
            file("b/z", "z"),
            file("c/k", "k"),
        ],
    )
    .await?;
    let c1 = commit_files(&ctx, &repo, vec![base], [file("a/x", "x1")]).await?;
    let c2 = commit_files(
        &ctx,
        &repo,
        vec![c1],
        [file("a/y", "y2"), file("b/z", "z2")],
    )
    .await?;
    let d1 = commit_files(
        &ctx,
        &repo,
        vec![base],
        [file("a/w", "w3"), file("b/v", "v3")],
    )
    .await?;
    // Files the parents disagree on are resolved in the merge, as bonsai requires.
    let merge = commit_files(
        &ctx,
        &repo,
        vec![c2, d1],
        [
            file("a/x", "x1"),
            file("a/y", "y2"),
            file("b/z", "z2"),
            file("a/merge", "m"),
        ],
    )
    .await?;
    let history = derive_history(&ctx, &repo, &[base, c1, c2, d1, merge]).await?;

    for (uploaded, not_stored) in [
        (vec![c1, c2, merge], vec![]),
        (vec![d1, c1, c2, merge], vec![]),
        (vec![d1, merge], vec![]),
        (vec![c1, c2, merge], vec![base]),
    ] {
        upload(
            &ctx,
            &repo,
            &history,
            Case {
                uploaded: &uploaded,
                not_stored: &not_stored,
                seed: 0,
            },
        )
        .await?;
    }
    Ok(())
}

/// What it tests: a stack that changes, reverts and deletes ACL files and adds
/// and removes restricted child directories builds canonical bytes and ACL
/// pointers, whether the first parent is built in the request, stored, or
/// not stored at all.
///
/// Why it matters: a first parent's ACL node is reused only when the ACL file
/// and every child's ACL pointer match, and children built in the request
/// change pointers from one version to the next.
#[mononoke::fbinit_test]
async fn test_upload_acl_restricted_paths_in_a_stack(fb: FacebookInit) -> Result<()> {
    let ctx = CoreContext::test_mock(fb);
    let repo: Repo = test_repo_factory::build_empty(fb).await?;
    let acl =
        |project: &str| format!("repo_region_acl = \"REPO_REGION:repos/hg/fbsource/={project}\"\n");
    let file = |path: &str, content: String| (path.to_string(), Some(content));
    let delete = |path: &str| (path.to_string(), None);

    with_just_knobs_async(
        acl_pointers_on(),
        async {
            let base = commit_files(
                &ctx,
                &repo,
                vec![],
                [
                    file("restricted/.slacl", TEST_ACL_CONTENT.to_string()),
                    file("restricted/a.rs", "a".into()),
                    file("restricted/sub/.slacl", acl("project2")),
                    file("restricted/sub/s.rs", "s".into()),
                    file("keep/.slacl", acl("project4")),
                    file("keep/k.rs", "k".into()),
                    file("keep/inner/i.rs", "i".into()),
                    file("r2/.slacl", acl("project5")),
                    file("r2/f.rs", "f".into()),
                    file("open/o.rs", "o".into()),
                ],
            )
            .await?;
            let c1 = commit_files(
                &ctx,
                &repo,
                vec![base],
                [
                    file("restricted/.slacl", acl("project3")),
                    file("keep/k.rs", "k1".into()),
                    file("r2/inner/.slacl", acl("project2")),
                    file("r2/inner/x.rs", "x".into()),
                ],
            )
            .await?;
            let c2 = commit_files(
                &ctx,
                &repo,
                vec![c1],
                [
                    file("restricted/a.rs", "a2".into()),
                    file("restricted/sub/s.rs", "s2".into()),
                    file("keep/k.rs", "k2".into()),
                ],
            )
            .await?;
            let c3 = commit_files(
                &ctx,
                &repo,
                vec![c2],
                [
                    delete("restricted/sub/.slacl"),
                    file("keep/inner/i.rs", "i3".into()),
                    delete("r2/inner/.slacl"),
                    file("r2/f.rs", "f3".into()),
                ],
            )
            .await?;
            let c4 = commit_files(
                &ctx,
                &repo,
                vec![c3],
                [
                    file("restricted/.slacl", TEST_ACL_CONTENT.to_string()),
                    file("open/o.rs", "o4".into()),
                    file("keep/k.rs", "k4".into()),
                ],
            )
            .await?;
            let history = derive_history(&ctx, &repo, &[base, c1, c2, c3, c4]).await?;
            let acl_file_load = |path: &str| {
                let path = MPath::new(path);
                let base_root = history.hg[&base];
                let ctx = &ctx;
                let repo = &repo;
                async move {
                    match base_root
                        .find_entry(ctx.clone(), repo.repo_blobstore().clone(), path?)
                        .await?
                    {
                        Some(Entry::Leaf((_, filenode))) => anyhow::Ok(filenode.blobstore_key()),
                        other => anyhow::bail!("expected a file, got {other:?}"),
                    }
                }
            };

            let stacked = upload(
                &ctx,
                &repo,
                &history,
                Case {
                    uploaded: &[c1, c2, c3, c4],
                    not_stored: &[],
                    seed: 0,
                },
            )
            .await?;
            // keep/ never changes its ACL file or its children's ACL pointers, so
            // every version reuses its first parent's ACL node and never reads
            // the file. Each ACL file has its own content, so no two share a
            // filenode.
            let keep_acl = acl_file_load("keep/.slacl").await?;
            assert!(
                !stacked.gets.contains(&keep_acl),
                "keep/.slacl is never read: each version reuses its first parent's ACL node"
            );
            // r2/ gains a restricted child in the first commit, so its ACL node
            // is rebuilt from its ACL file.
            let r2_acl = acl_file_load("r2/.slacl").await?;
            assert!(
                stacked.gets.contains(&r2_acl),
                "r2/ has a new restricted child, so its ACL node is rebuilt"
            );

            for (uploaded, not_stored) in [
                (vec![c2, c3, c4], vec![]),
                (vec![c3, c4], vec![]),
                (vec![c1, c2, c3, c4], vec![base]),
            ] {
                upload(
                    &ctx,
                    &repo,
                    &history,
                    Case {
                        uploaded: &uploaded,
                        not_stored: &not_stored,
                        seed: 0,
                    },
                )
                .await?;
            }
            anyhow::Ok(())
        }
        .boxed(),
    )
    .await
}

/// What it tests: an ACL file deleted and re-added with the same content
/// inside one request, after the base's ACL entry was recorded from another
/// parse of that content, builds the canonical ACL pointer.
///
/// Why it matters: canonical derivation carries an ACL file's parsed entry
/// forward only while the file is unchanged from commit to commit, and parses
/// it again when it comes back. The re-added file has the same filenode as the
/// base's, so reusing the base's entry would store a pointer canonical
/// derivation never makes, permanently. An older parser, or a server on
/// another version, is modelled by recording another commit's ACL tree as the
/// base's.
#[mononoke::fbinit_test]
async fn test_upload_acl_file_deleted_and_re_added_in_a_stack(fb: FacebookInit) -> Result<()> {
    let ctx = CoreContext::test_mock(fb);
    let repo: Repo = test_repo_factory::build_empty(fb).await?;
    with_just_knobs_async(
        acl_pointers_on(),
        async {
            let file = |path: &str, content: &str| (path.to_string(), Some(content.to_string()));
            let older = commit_files(
                &ctx,
                &repo,
                vec![],
                [file(
                    "dir/.slacl",
                    "repo_region_acl = \"REPO_REGION:repos/hg/fbsource/=older\"\n",
                )],
            )
            .await?;
            let base = commit_files(
                &ctx,
                &repo,
                vec![],
                [
                    file("dir/.slacl", TEST_ACL_CONTENT),
                    file("dir/file.rs", "one"),
                ],
            )
            .await?;
            let deleted =
                commit_files(&ctx, &repo, vec![base], [("dir/.slacl".to_string(), None)]).await?;
            let re_added = commit_files(
                &ctx,
                &repo,
                vec![deleted],
                [file("dir/.slacl", TEST_ACL_CONTENT)],
            )
            .await?;

            // Before anything derives the base, which would record its own.
            let manager = repo.repo_derived_data().manager();
            derive_acl_overlay(&ctx, &repo, older).await?;
            manager
                .fetch_derived::<RootAclManifestId>(&ctx, older, None)
                .await?
                .context("older was just derived")?
                .store_mapping(&ctx, &manager.derivation_context(None), base)
                .await?;
            let history = derive_history(&ctx, &repo, &[base, deleted, re_added]).await?;

            let trees = new_trees(&ctx, &repo, &history, re_added).await?;
            let re_added_dir = tree_at(&trees, "dir")?;
            let base_dir = history.hg[&base]
                .find_entry(
                    ctx.clone(),
                    repo.repo_blobstore().clone(),
                    MPath::new("dir")?,
                )
                .await?
                .and_then(|entry| entry.into_tree())
                .context("base has dir")?;
            let acl_file = |id: HgManifestId| {
                let ctx = &ctx;
                let repo = &repo;
                async move {
                    anyhow::Ok(
                        id.load(ctx, repo.repo_blobstore())
                            .await?
                            .content()
                            .files
                            .get(&mononoke_types::MPathElement::new(b".slacl".to_vec())?)
                            .cloned(),
                    )
                }
            };
            assert_eq!(
                acl_file(re_added_dir.id).await?,
                acl_file(base_dir).await?,
                "the re-added ACL file has the base's filenode"
            );

            upload(
                &ctx,
                &repo,
                &history,
                Case {
                    uploaded: &[deleted, re_added],
                    not_stored: &[],
                    seed: 0,
                },
            )
            .await?;
            anyhow::Ok(())
        }
        .boxed(),
    )
    .await
}

/// What it tests: a request of 601 small trees, and a request of one tree,
/// build canonical bytes.
///
/// Why it matters: most production requests are one of these two shapes, and
/// the parallel build must not change either.
#[mononoke::fbinit_test]
async fn test_upload_many_small_trees_and_a_single_tree(fb: FacebookInit) -> Result<()> {
    let ctx = CoreContext::test_mock(fb);
    let repo: Repo = test_repo_factory::build_empty(fb).await?;
    let base = commit_files(
        &ctx,
        &repo,
        vec![],
        (0..300)
            .map(|i| (format!("s{i:03}/sub/file"), Some(format!("base {i}"))))
            .chain([("top.txt".to_string(), Some("top".to_string()))]),
    )
    .await?;
    let many = commit_files(
        &ctx,
        &repo,
        vec![base],
        (0..300).map(|i| (format!("s{i:03}/sub/file"), Some(format!("many {i}")))),
    )
    .await?;
    let single = commit_files(
        &ctx,
        &repo,
        vec![many],
        [("top.txt".to_string(), Some("changed".to_string()))],
    )
    .await?;
    let history = derive_history(&ctx, &repo, &[base, many, single]).await?;

    let run = upload(
        &ctx,
        &repo,
        &history,
        Case {
            uploaded: &[many],
            not_stored: &[],
            seed: 0,
        },
    )
    .await?;
    assert_eq!(
        run.trees.len(),
        601,
        "300 directories, 300 subdirectories and the root"
    );

    let run = upload(
        &ctx,
        &repo,
        &history,
        Case {
            uploaded: &[single],
            not_stored: &[],
            seed: 0,
        },
    )
    .await?;
    assert_eq!(run.trees.len(), 1, "only the root changed");
    Ok(())
}

/// A commit with `dirs` changed directories, built while one more tree in the
/// same request cannot be built.
struct FailingUpload {
    child: ChangesetId,
    trees: Vec<UploadedTree>,
}

async fn failing_upload(
    ctx: &CoreContext,
    repo: &Repo,
    dirs: usize,
    extra_base: &[(&str, &str)],
    extra_child: &[(&str, &str)],
) -> Result<FailingUpload> {
    let base = commit_files(
        ctx,
        repo,
        vec![],
        (0..dirs)
            .map(|i| (format!("p{i:02}/f"), Some(format!("base {i}"))))
            .chain(
                extra_base
                    .iter()
                    .map(|(path, content)| (path.to_string(), Some(content.to_string()))),
            ),
    )
    .await?;
    let child = commit_files(
        ctx,
        repo,
        vec![base],
        (0..dirs)
            .map(|i| (format!("p{i:02}/f"), Some(format!("child {i}"))))
            .chain(
                extra_child
                    .iter()
                    .map(|(path, content)| (path.to_string(), Some(content.to_string()))),
            ),
    )
    .await?;
    let history = derive_history(ctx, repo, &[base, child]).await?;
    let trees = new_trees(ctx, repo, &history, child).await?;
    Ok(FailingUpload { child, trees })
}

fn tree_at<'a>(trees: &'a [UploadedTree], path: &str) -> Result<&'a UploadedTree> {
    let path = MPath::new(path)?;
    trees
        .iter()
        .find(|tree| tree.path == path)
        .with_context(|| format!("no uploaded tree at {path}"))
}

/// What it tests: in a request with 30 other directories building, a tree
/// whose child is neither sent nor stored fails the request with the typed
/// missing-child error naming that tree.
///
/// Why it matters: tree upload classifies this error by its type, and the
/// failure must not depend on builds now running on other tasks.
#[mononoke::fbinit_test]
async fn test_upload_failure_with_a_missing_child_fails_the_request(
    fb: FacebookInit,
) -> Result<()> {
    let ctx = CoreContext::test_mock(fb);
    let repo: Repo = test_repo_factory::build_empty(fb).await?;
    let FailingUpload { trees, .. } = failing_upload(
        &ctx,
        &repo,
        30,
        &[("q/inner/f", "base")],
        &[("q/inner/f", "child")],
    )
    .await?;
    let q = tree_at(&trees, "q")?;
    let inner = tree_at(&trees, "q/inner")?;
    let sent: Vec<HgManifestId> = trees
        .iter()
        .map(|tree| tree.id)
        .filter(|id| *id != inner.id)
        .collect();

    let stores = Stores::new(
        &repo,
        trees
            .iter()
            .map(|tree| augmented_key(tree.id.into_nodehash()))
            .collect(),
        None,
        None,
    );
    let err = build(
        &ctx,
        &repo,
        &stores,
        uploaded_trees_for(&ctx, &repo, &sent).await?,
    )
    .await
    .expect_err("a child neither sent nor stored fails the request");

    assert!(
        format!("{err:#}").contains(&format!(
            "building the augmented manifest for uploaded tree {}",
            q.id
        )),
        "the error names the tree that failed: {err:#}"
    );
    let missing = err
        .chain()
        .find_map(|cause| cause.downcast_ref::<UploadTreeBuildError>())
        .context("the typed error is still in the chain")?;
    let UploadTreeBuildError::MissingChild { tree, child, .. } = missing else {
        anyhow::bail!("expected the missing-child error, got {missing:?}");
    };
    assert_eq!(
        (*tree, *child),
        (q.id.into_nodehash(), inner.id.into_nodehash())
    );
    Ok(())
}

/// What it tests: in a request with 30 other directories building, a file
/// whose content was never uploaded fails the request with the same error as
/// before.
#[mononoke::fbinit_test]
async fn test_upload_failure_with_missing_content_fails_the_request(
    fb: FacebookInit,
) -> Result<()> {
    let ctx = CoreContext::test_mock(fb);
    let repo: Repo = test_repo_factory::build_empty(fb).await?;
    let FailingUpload { trees, child, .. } =
        failing_upload(&ctx, &repo, 30, &[], &[("bad/file", "never uploaded")]).await?;
    let bad = tree_at(&trees, "bad")?;
    let content_id = child
        .load(&ctx, repo.repo_blobstore())
        .await?
        .file_changes()
        .find_map(|(path, change)| {
            (path.to_string() == "bad/file")
                .then(|| change.content_id())
                .flatten()
        })
        .context("the commit adds bad/file")?;
    let sent: Vec<HgManifestId> = trees.iter().map(|tree| tree.id).collect();

    let stores = Stores::new(
        &repo,
        trees
            .iter()
            .map(|tree| augmented_key(tree.id.into_nodehash()))
            .chain([ContentMetadataV2Id::from(content_id).blobstore_key()])
            .collect(),
        None,
        None,
    );
    let err = build(
        &ctx,
        &repo,
        &stores,
        uploaded_trees_for(&ctx, &repo, &sent).await?,
    )
    .await
    .expect_err("a file with no content metadata fails the request");
    let message = format!("{err:#}");
    assert!(
        message.contains(&format!(
            "building the augmented manifest for uploaded tree {}",
            bad.id
        )) && message.contains(&format!("missing content metadata for {content_id}")),
        "the error names the tree and the content: {message}"
    );
    Ok(())
}

/// Blocks reads of chosen keys until the read is dropped, counting both. A
/// read of `fail_key` waits until every blocked key is being read, then finds
/// nothing.
#[derive(Debug)]
struct Blocking {
    inner: Arc<dyn KeyedBlobstore>,
    blocked: HashSet<String>,
    fail_key: Option<String>,
    waiting: AtomicUsize,
    dropped: Arc<AtomicUsize>,
}

/// Counts a blocked read as dropped when its future goes away.
struct DropCounter(Arc<AtomicUsize>);

impl Drop for DropCounter {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

impl fmt::Display for Blocking {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Blocking<{}>", self.inner)
    }
}

#[async_trait]
impl KeyedBlobstore for Blocking {
    async fn get<'a>(
        &'a self,
        ctx: &'a CoreContext,
        key: &'a str,
    ) -> Result<Option<BlobstoreGetData>> {
        if self.blocked.contains(key) {
            let _counter = DropCounter(self.dropped.clone());
            self.waiting.fetch_add(1, Ordering::SeqCst);
            return futures::future::pending().await;
        }
        if self.fail_key.as_deref() == Some(key) {
            wait_for(|| self.waiting.load(Ordering::SeqCst) == self.blocked.len()).await?;
            return Ok(None);
        }
        self.inner.get(ctx, key).await
    }

    async fn put<'a>(
        &'a self,
        ctx: &'a CoreContext,
        key: String,
        value: BlobstoreBytes,
    ) -> Result<()> {
        self.inner.put(ctx, key, value).await
    }

    async fn is_present<'a>(
        &'a self,
        ctx: &'a CoreContext,
        key: &'a str,
    ) -> Result<BlobstoreIsPresent> {
        self.inner.is_present(ctx, key).await
    }

    async fn copy<'a>(
        &'a self,
        ctx: &'a CoreContext,
        old_key: &'a str,
        new_key: String,
    ) -> Result<()> {
        self.inner.copy(ctx, old_key, new_key).await
    }

    async fn unlink<'a>(&'a self, ctx: &'a CoreContext, key: &'a str) -> Result<()> {
        self.inner.unlink(ctx, key).await
    }
}

async fn wait_for(condition: impl Fn() -> bool) -> Result<()> {
    timeout(Duration::from_secs(10), async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .context("timed out waiting")
}

/// What it tests: when one tree fails, or the caller stops waiting, the builds
/// still running for the other trees are dropped.
///
/// Why it matters: before builds had their own tasks, a failed or abandoned
/// request dropped every build with it. A build left running keeps its CPU,
/// the whole parsed request and the request's overlay, and a client retry
/// would start the same work again beside it.
#[mononoke::fbinit_test]
async fn test_upload_failure_and_cancellation_drop_running_builds(fb: FacebookInit) -> Result<()> {
    let ctx = CoreContext::test_mock(fb);
    let repo: Repo = test_repo_factory::build_empty(fb).await?;
    let FailingUpload { trees, child, .. } =
        failing_upload(&ctx, &repo, 3, &[], &[("bad/file", "never uploaded")]).await?;
    let base = child
        .load(&ctx, repo.repo_blobstore())
        .await?
        .parents()
        .next()
        .context("child has a parent")?;
    let base_manifest = hg_manifest_id_of(&ctx, &repo, base).await?;
    // Each directory's build starts by reading its first parent's record.
    let mut blocked = HashSet::new();
    for i in 0..3 {
        let parent_dir = base_manifest
            .find_entry(
                ctx.clone(),
                repo.repo_blobstore().clone(),
                MPath::new(format!("p{i:02}"))?,
            )
            .await?
            .and_then(|entry| entry.into_tree())
            .context("the base has the directory")?;
        blocked.insert(augmented_key(parent_dir.into_nodehash()));
    }
    let content_id = child
        .load(&ctx, repo.repo_blobstore())
        .await?
        .file_changes()
        .find_map(|(path, change)| {
            (path.to_string() == "bad/file")
                .then(|| change.content_id())
                .flatten()
        })
        .context("the commit adds bad/file")?;
    let ids: Vec<HgManifestId> = trees.iter().map(|tree| tree.id).collect();
    let hidden: HashSet<String> = ids
        .iter()
        .map(|id| augmented_key(id.into_nodehash()))
        .collect();
    let blocking = |fail_key: Option<String>| {
        Arc::new(Blocking {
            inner: Stores::new(&repo, hidden.clone(), None, None).blobstore(),
            blocked: blocked.clone(),
            fail_key,
            waiting: AtomicUsize::new(0),
            dropped: Arc::new(AtomicUsize::new(0)),
        })
    };

    // bad/ fails while the three directories' builds wait on their reads.
    let store = blocking(Some(ContentMetadataV2Id::from(content_id).blobstore_key()));
    let blobstore: Arc<dyn KeyedBlobstore> = store.clone();
    build_augmented_manifests_for_uploaded_trees(
        &ctx,
        &blobstore,
        repo.restricted_paths().config_based(),
        uploaded_trees_for(&ctx, &repo, &ids).await?,
    )
    .await
    .expect_err("bad/ has no content metadata");
    wait_for(|| store.dropped.load(Ordering::SeqCst) == 3)
        .await
        .context("the failed request's other builds are dropped")?;

    // The caller gives up while the three builds wait.
    let store = blocking(None);
    let blobstore: Arc<dyn KeyedBlobstore> = store.clone();
    let without_bad: Vec<HgManifestId> = trees
        .iter()
        .filter(|tree| !tree.path.to_string().starts_with("bad"))
        .map(|tree| tree.id)
        .collect();
    let request = build_augmented_manifests_for_uploaded_trees(
        &ctx,
        &blobstore,
        repo.restricted_paths().config_based(),
        uploaded_trees_for(&ctx, &repo, &without_bad).await?,
    );
    let gave_up = timeout(Duration::from_secs(10), async {
        tokio::select! {
            _ = request => anyhow::bail!("the build cannot finish while its reads block"),
            waited = wait_for(|| store.waiting.load(Ordering::SeqCst) == 3) => waited,
        }
    })
    .await;
    gave_up.context("timed out")??;
    wait_for(|| store.dropped.load(Ordering::SeqCst) == 3)
        .await
        .context("an abandoned request's builds are dropped")?;
    Ok(())
}

/// What it tests: trees whose client-chosen ids make their first parents a
/// cycle, a tree that is its own first parent, and a chain leaving the request
/// into an unrelated stored tree all build, and each builds exactly as it does
/// alone in a request of its own.
///
/// Why it matters: mirror uploads choose node ids that are not content
/// hashes, so following first parents through a request must stop.
#[mononoke::fbinit_test]
async fn test_upload_first_parent_cycles_and_foreign_ancestors(fb: FacebookInit) -> Result<()> {
    let ctx = CoreContext::test_mock(fb);
    let repo: Repo = test_repo_factory::build_empty(fb).await?;
    let base = commit_files(
        &ctx,
        &repo,
        vec![],
        (0..50).map(|i| (format!("dir/f{i:02}"), Some(format!("base {i}")))),
    )
    .await?;
    let child = commit_files(
        &ctx,
        &repo,
        vec![base],
        [("dir/f07".to_string(), Some("child".to_string()))],
    )
    .await?;
    let history = derive_history(&ctx, &repo, &[base, child]).await?;
    let dir = tree_at(&new_trees(&ctx, &repo, &history, child).await?, "dir")?.clone();
    let stored_dir = history.hg[&base]
        .find_entry(
            ctx.clone(),
            repo.repo_blobstore().clone(),
            MPath::new("dir")?,
        )
        .await?
        .and_then(|entry| entry.into_tree())
        .context("base has dir")?;
    let template = fetch_manifest_envelope(&ctx, repo.repo_blobstore(), dir.id).await?;

    let id = |digit: char| -> Result<HgNodeHash> { digit.to_string().repeat(40).parse() };
    let crafted = |node_id: HgNodeHash, p1: HgNodeHash| {
        let mut envelope = template.clone().into_mut();
        envelope.node_id = node_id;
        envelope.p1 = Some(p1);
        envelope.p2 = None;
        envelope.freeze()
    };
    let (a, b, c, d, e) = (id('a')?, id('b')?, id('c')?, id('d')?, id('e')?);
    let request = vec![
        crafted(a, b),
        crafted(b, a),
        crafted(c, c),
        crafted(d, e),
        crafted(e, stored_dir.into_nodehash()),
    ];
    let hidden: HashSet<String> = [a, b, c, d, e].into_iter().map(augmented_key).collect();

    let stores = Stores::new(&repo, hidden.clone(), None, None);
    let together = timeout(
        Duration::from_secs(60),
        build(&ctx, &repo, &stores, request.clone()),
    )
    .await
    .context("following first parents through the request must stop")??;

    for envelope in request {
        let node_id = envelope.node_id();
        let alone = build(
            &ctx,
            &repo,
            &Stores::new(&repo, hidden.clone(), None, None),
            vec![envelope],
        )
        .await?;
        let together = together
            .iter()
            .find(|tree| tree.node_id == node_id)
            .with_context(|| format!("{node_id} was built"))?;
        assert_eq!(
            format!("{together:?}"),
            format!("{:?}", alone[0]),
            "{node_id} builds the same in the request as alone"
        );
    }
    Ok(())
}

/// What it tests: a tree whose first parent is a tree that contains it, which
/// only client-chosen node ids allow, builds in either request order, with the
/// same result.
///
/// Why it matters: waiting for that first parent would close a cycle with the
/// containment the build already waits on; whether the cycle is noticed must
/// not depend on the order the client sent the trees in.
#[mononoke::fbinit_test]
async fn test_upload_first_parent_that_contains_the_tree(fb: FacebookInit) -> Result<()> {
    let ctx = CoreContext::test_mock(fb);
    let repo: Repo = test_repo_factory::build_empty(fb).await?;
    let base = commit_files(
        &ctx,
        &repo,
        vec![],
        (0..10).map(|i| (format!("dir/f{i}"), Some(format!("base {i}")))),
    )
    .await?;
    let history = derive_history(&ctx, &repo, &[base]).await?;
    let dir = history.hg[&base]
        .find_entry(
            ctx.clone(),
            repo.repo_blobstore().clone(),
            MPath::new("dir")?,
        )
        .await?
        .and_then(|entry| entry.into_tree())
        .context("base has dir")?;
    let template = fetch_manifest_envelope(&ctx, repo.repo_blobstore(), dir).await?;

    let id = |digit: char| -> Result<HgNodeHash> { digit.to_string().repeat(40).parse() };
    let (inner, outer) = (id('a')?, id('b')?);
    let mut contained = template.clone().into_mut();
    contained.node_id = inner;
    contained.p1 = Some(outer);
    contained.p2 = None;
    let mut container = template.into_mut();
    container.node_id = outer;
    container.p1 = None;
    container.p2 = None;
    container.contents = format!("sub\0{inner}t\n").into();
    let (contained, container) = (contained.freeze(), container.freeze());
    let hidden: HashSet<String> = [inner, outer].into_iter().map(augmented_key).collect();

    let mut outputs = Vec::new();
    for request in [
        vec![contained.clone(), container.clone()],
        vec![container.clone(), contained.clone()],
    ] {
        let built = build(
            &ctx,
            &repo,
            &Stores::new(&repo, hidden.clone(), None, None),
            request,
        )
        .await?;
        let mut built: Vec<String> = built.iter().map(|tree| format!("{tree:?}")).collect();
        built.sort();
        outputs.push(built);
    }
    assert_eq!(outputs[0].len(), 2, "both trees build");
    assert_eq!(
        outputs[0], outputs[1],
        "the request order does not change the result"
    );
    Ok(())
}

/// What it tests: a stored first parent whose own ACL pointer is missing while
/// its child directory keeps its own, as for a record stored before directory
/// ACL pointers existed, still gives the uploaded tree the canonical ACL
/// pointer.
///
/// Why it matters: unchanged children's ACL pointers come from the parent's
/// entries; trusting the parent's own missing pointer instead would store the
/// tree without its restricted child's ACL node, permanently.
#[mononoke::fbinit_test]
async fn test_upload_on_a_parent_without_its_own_acl_pointer(fb: FacebookInit) -> Result<()> {
    let ctx = CoreContext::test_mock(fb);
    let repo: Repo = test_repo_factory::build_empty(fb).await?;
    with_just_knobs_async(
        acl_pointers_on(),
        async {
            let file = |path: &str, content: &str| (path.to_string(), Some(content.to_string()));
            let base = commit_files(
                &ctx,
                &repo,
                vec![],
                [
                    file("restricted/.slacl", TEST_ACL_CONTENT),
                    file("restricted/a.rs", "a"),
                    file("top.txt", "top"),
                ],
            )
            .await?;
            let child = commit_files(&ctx, &repo, vec![base], [file("top.txt", "changed")]).await?;
            let history = derive_history(&ctx, &repo, &[base, child]).await?;

            let trees = new_trees(&ctx, &repo, &history, child).await?;
            let stores = Stores::new(
                &repo,
                trees
                    .iter()
                    .map(|tree| augmented_key(tree.id.into_nodehash()))
                    .collect(),
                None,
                None,
            );
            // The stale record goes in the request's overlay, above the stored
            // one, which the in-memory test store would not overwrite.
            let base_root = HgAugmentedManifestId::new(history.hg[&base].into_nodehash());
            let mut stale = base_root.load(&ctx, repo.repo_blobstore()).await?;
            assert!(
                stale.augmented_manifest.acl_manifest_directory_id.is_some(),
                "fixture: the base root has an ACL pointer"
            );
            stale.augmented_manifest.acl_manifest_directory_id = None;
            let (augmented_manifest_id, augmented_manifest_size) = stale
                .augmented_manifest
                .clone()
                .compute_content_addressed_digest(&ctx, repo.repo_blobstore())
                .await?;
            stale.augmented_manifest_id = augmented_manifest_id;
            stale.augmented_manifest_size = augmented_manifest_size;
            stale.store(&ctx, &stores.observed.inner).await?;

            let mut envelopes = Vec::new();
            for tree in &trees {
                envelopes
                    .push(fetch_manifest_envelope(&ctx, repo.repo_blobstore(), tree.id).await?);
            }
            let built = build(&ctx, &repo, &stores, envelopes).await?;
            assert_eq!(built.len(), 1, "only the root changed");
            let canonical = HgAugmentedManifestId::new(built[0].node_id)
                .load(&ctx, repo.repo_blobstore())
                .await?;
            assert!(
                canonical
                    .augmented_manifest
                    .acl_manifest_directory_id
                    .is_some(),
                "fixture: the canonical root has an ACL pointer"
            );
            assert_eq!(
                built[0].envelope, canonical,
                "the root gets the canonical ACL pointer"
            );
            anyhow::Ok(())
        }
        .boxed(),
    )
    .await
}

/// What it tests: deleting a directory's only ACL file, with no restricted
/// child left, builds without reading the first parent's ACL node.
///
/// Why it matters: an upload must not fail on a parent record it has no use
/// for.
#[mononoke::fbinit_test]
async fn test_upload_does_not_read_a_parent_acl_node_it_does_not_need(
    fb: FacebookInit,
) -> Result<()> {
    let ctx = CoreContext::test_mock(fb);
    let repo: Repo = test_repo_factory::build_empty(fb).await?;
    with_just_knobs_async(
        acl_pointers_on(),
        async {
            let base = commit_files(
                &ctx,
                &repo,
                vec![],
                [
                    ("dir/.slacl".to_string(), Some(TEST_ACL_CONTENT.to_string())),
                    ("dir/f.rs".to_string(), Some("f".to_string())),
                ],
            )
            .await?;
            let child =
                commit_files(&ctx, &repo, vec![base], [("dir/.slacl".to_string(), None)]).await?;
            let history = derive_history(&ctx, &repo, &[base, child]).await?;
            let base_dir = history.hg[&base]
                .find_entry(
                    ctx.clone(),
                    repo.repo_blobstore().clone(),
                    MPath::new("dir")?,
                )
                .await?
                .and_then(|entry| entry.into_tree())
                .context("base has dir")?;
            let acl_key = HgAugmentedManifestId::new(base_dir.into_nodehash())
                .load(&ctx, repo.repo_blobstore())
                .await?
                .augmented_manifest
                .acl_manifest_directory_id
                .context("fixture: the base's dir has an ACL node")?
                .blobstore_key();

            let trees = new_trees(&ctx, &repo, &history, child).await?;
            let mut hidden: HashSet<String> = trees
                .iter()
                .map(|tree| augmented_key(tree.id.into_nodehash()))
                .collect();
            hidden.insert(acl_key.clone());
            let stores = Stores::new(&repo, hidden, None, None);
            let mut envelopes = Vec::new();
            for tree in &trees {
                envelopes
                    .push(fetch_manifest_envelope(&ctx, repo.repo_blobstore(), tree.id).await?);
            }
            let built = build(&ctx, &repo, &stores, envelopes).await?;

            for tree in &built {
                let canonical = HgAugmentedManifestId::new(tree.node_id)
                    .load(&ctx, repo.repo_blobstore())
                    .await?;
                assert_eq!(
                    tree.envelope, canonical,
                    "{}: the canonical envelope",
                    tree.node_id
                );
            }
            assert!(
                !stores.gets().contains(&acl_key),
                "the parent's ACL node is never read"
            );
            anyhow::Ok(())
        }
        .boxed(),
    )
    .await
}

/// What it tests: on randomly generated stacks, with a random part of each
/// stack already stored, the request shuffled and every read delayed by a
/// random amount, the build matches canonical derivation and gives the same
/// output for two different completion orders.
///
/// Why it matters: generated histories reach directory shapes, deletions and
/// reuse patterns that the hand-written fixtures do not.
#[mononoke::fbinit_test]
async fn test_upload_random_stacks_match_derivation_in_any_order(fb: FacebookInit) -> Result<()> {
    let ctx = CoreContext::test_mock(fb);
    for seed in 1..=8u64 {
        let repo: Repo = test_repo_factory::build_empty(fb).await?;
        let mut rng = XorShiftRng::seed_from_u64(seed);
        let (top, _) = tests_utils::random::create_random_stack(
            &ctx,
            &repo,
            &mut rng,
            None,
            [80, 8, 8, 8, 8, 8, 8],
        )
        .await?;
        let mut commits = vec![top];
        while let Some(parent) = commits
            .last()
            .context("not empty")?
            .load(&ctx, repo.repo_blobstore())
            .await?
            .parents()
            .next()
        {
            commits.push(parent);
        }
        commits.reverse();
        let history = derive_history(&ctx, &repo, &commits).await?;

        let stored = 1 + (seed as usize % 3);
        let not_stored = if seed % 2 == 0 {
            vec![commits[stored - 1]]
        } else {
            vec![]
        };
        let mut outputs = Vec::new();
        for order in [seed, seed + 100] {
            let run = upload(
                &ctx,
                &repo,
                &history,
                Case {
                    uploaded: &commits[stored..],
                    not_stored: &not_stored,
                    seed: order,
                },
            )
            .await
            .with_context(|| format!("seed {seed}, order {order}"))?;
            outputs.push(run.by_tree());
        }
        assert_eq!(
            outputs[0], outputs[1],
            "seed {seed}: the output does not depend on build order"
        );
    }
    Ok(())
}
