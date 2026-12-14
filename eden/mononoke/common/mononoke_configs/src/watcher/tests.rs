/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::sync::RwLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use anyhow::anyhow;
use arc_swap::ArcSwap;
use async_trait::async_trait;
use cached_config::ConfigHandle;
use metaconfig_parser::parse_manifest_common_and_storage;
use mononoke_macros::mononoke;
use repos::TierManifest;
use repos::TierRepoEntry;

use super::*;
use crate::spec_provider::SpecSource;

mod model;

fn tier_entry(name: &str, is_deep_sharded: bool) -> TierRepoEntry {
    TierRepoEntry {
        repo_name: name.to_owned(),
        is_deep_sharded,
        ..Default::default()
    }
}

fn manifest_with(entries: Vec<TierRepoEntry>) -> ServiceManifest {
    ServiceManifest::from(TierManifest {
        repos: entries,
        ..Default::default()
    })
}

// Regression: deep-sharded handles inserted on-demand by ShardManager
// must survive manifest refresh. See D106658358.
#[mononoke::test]
fn test_compute_handles_to_remove_preserves_deep_sharded() {
    let manifest = manifest_with(vec![
        tier_entry("non_sharded_repo", false),
        tier_entry("deep_sharded_repo", true),
    ]);
    let current = listed_handles(&["non_sharded_repo", "deep_sharded_repo"]);
    let to_remove = compute_handles_to_remove(&current, &manifest, "test_tier");
    assert!(
        to_remove.is_empty(),
        "deep-sharded repo present in manifest must not be removed, got {to_remove:?}",
    );
}

#[mononoke::test]
fn test_compute_handles_to_remove_drops_repos_missing_from_manifest() {
    let manifest = manifest_with(vec![tier_entry("still_present", true)]);
    let current = listed_handles(&["still_present", "gone_from_manifest"]);
    let to_remove = compute_handles_to_remove(&current, &manifest, "test_tier");
    assert_eq!(
        to_remove,
        vec!["gone_from_manifest".to_string()],
        "only entries absent from manifest should be removed",
    );
}

#[mononoke::test]
fn test_compute_handles_to_remove_empty_manifest() {
    let manifest = manifest_with(vec![]);
    let current = listed_handles(&["a", "b"]);
    let mut to_remove = compute_handles_to_remove(&current, &manifest, "test_tier");
    to_remove.sort();
    assert_eq!(to_remove, vec!["a".to_string(), "b".to_string()]);
}

#[mononoke::test]
fn test_compute_handles_to_remove_empty_current() {
    let manifest = manifest_with(vec![tier_entry("a", false), tier_entry("b", true)]);
    let current = listed_handles(&[]);
    let to_remove = compute_handles_to_remove(&current, &manifest, "test_tier");
    assert!(to_remove.is_empty());
}

/// Records every `apply_repo_update` call for assertion. Tracks the
/// snapshot of the bulk `RepoConfigs` Arc observed at the moment of the
/// call so tests can verify the rcu-patch-THEN-receiver ordering.
struct RecordingReceiver {
    repo_configs: Swappable<RepoConfigs>,
    calls: tokio::sync::Mutex<Vec<RecordedCall>>,
}

#[derive(Clone)]
struct RecordedCall {
    repo_name: String,
    repo_config: RepoConfig,
    bulk_arc_snapshot: Arc<RepoConfigs>,
}

#[async_trait]
impl ConfigUpdateReceiver for RecordingReceiver {
    async fn apply_update(
        &self,
        _repo_configs: Arc<RepoConfigs>,
        _storage_configs: Arc<StorageConfigs>,
    ) -> Result<()> {
        Ok(())
    }

    async fn apply_repo_update(&self, repo_name: &str, repo_config: &RepoConfig) -> Result<()> {
        self.calls.lock().await.push(RecordedCall {
            repo_name: repo_name.to_owned(),
            repo_config: repo_config.clone(),
            bulk_arc_snapshot: self.repo_configs.load_full(),
        });
        Ok(())
    }
}

fn empty_repo_configs() -> Arc<ArcSwap<RepoConfigs>> {
    Arc::new(ArcSwap::from_pointee(RepoConfigs::new(
        HashMap::new(),
        CommonConfig::default(),
    )))
}

fn repo_config_with_id(id: i32) -> RepoConfig {
    RepoConfig {
        repoid: mononoke_types::RepositoryId::new(id),
        ..Default::default()
    }
}

// Verifies (b): apply_repo_update is called on every registered receiver
// with the correct repo name and config.
#[mononoke::test]
async fn test_apply_per_repo_update_calls_receivers() {
    let repo_configs = empty_repo_configs();
    let receiver = Arc::new(RecordingReceiver {
        repo_configs: repo_configs.clone(),
        calls: tokio::sync::Mutex::new(Vec::new()),
    });
    let receivers: Swappable<Vec<Arc<dyn ConfigUpdateReceiver>>> =
        Arc::new(ArcSwap::from_pointee(vec![
            receiver.clone() as Arc<dyn ConfigUpdateReceiver>
        ]));

    let succeeded = apply_per_repo_update(
        "foo",
        repo_config_with_id(42),
        RepoConfigSource::default(),
        &repo_configs,
        &receivers,
    )
    .await;
    succeeded.expect("every receiver applies the update");

    let calls = receiver.calls.lock().await;
    assert_eq!(
        calls.len(),
        1,
        "exactly one apply_repo_update call expected"
    );
    assert_eq!(calls[0].repo_name, "foo");
    assert_eq!(calls[0].repo_config.repoid.id(), 42);
}

// Verifies (a): the bulk RepoConfigs Arc is patched with the new config.
#[mononoke::test]
async fn test_apply_per_repo_update_patches_bulk_arc() {
    let repo_configs = empty_repo_configs();
    let receivers: Swappable<Vec<Arc<dyn ConfigUpdateReceiver>>> =
        Arc::new(ArcSwap::from_pointee(vec![]));

    let succeeded = apply_per_repo_update(
        "foo",
        repo_config_with_id(7),
        RepoConfigSource::default(),
        &repo_configs,
        &receivers,
    )
    .await;
    succeeded.expect("every receiver applies the update");

    let after = repo_configs.load();
    let stored = after
        .repos
        .get("foo")
        .expect("foo should be in bulk Arc after per-repo apply");
    assert_eq!(stored.config.repoid.id(), 7);
}

// Regression: a repo added via apply_per_repo_update is findable by id.
#[mononoke::test]
async fn test_apply_per_repo_update_maintains_id_index() {
    let repo_configs = empty_repo_configs();
    let receivers: Swappable<Vec<Arc<dyn ConfigUpdateReceiver>>> =
        Arc::new(ArcSwap::from_pointee(vec![]));

    let succeeded = apply_per_repo_update(
        "foo",
        repo_config_with_id(7),
        RepoConfigSource::default(),
        &repo_configs,
        &receivers,
    )
    .await;
    succeeded.expect("every receiver applies the update");

    let after = repo_configs.load();
    assert!(after.repos.contains_key("foo"), "foo missing by name");
    let (name, config) = after
        .get_repo_config_by_raw_id(7)
        .expect("foo must be findable by raw id after per-repo apply");
    assert_eq!(name, "foo");
    assert_eq!(config.repoid.id(), 7);
}

// Verifies the ordering invariant: the bulk Arc is patched BEFORE the
// receiver is notified.
#[mononoke::test]
async fn test_apply_per_repo_update_arc_patched_before_receiver_called() {
    let repo_configs = empty_repo_configs();
    let receiver = Arc::new(RecordingReceiver {
        repo_configs: repo_configs.clone(),
        calls: tokio::sync::Mutex::new(Vec::new()),
    });
    let receivers: Swappable<Vec<Arc<dyn ConfigUpdateReceiver>>> =
        Arc::new(ArcSwap::from_pointee(vec![
            receiver.clone() as Arc<dyn ConfigUpdateReceiver>
        ]));

    let succeeded = apply_per_repo_update(
        "foo",
        repo_config_with_id(99),
        RepoConfigSource::default(),
        &repo_configs,
        &receivers,
    )
    .await;
    succeeded.expect("every receiver applies the update");

    let calls = receiver.calls.lock().await;
    let snapshot = &calls[0].bulk_arc_snapshot;
    let in_snapshot = snapshot
        .repos
        .get("foo")
        .expect("bulk Arc must contain new config BEFORE receiver is called");
    assert_eq!(
        in_snapshot.config.repoid.id(),
        99,
        "receiver must observe the new config in the bulk Arc",
    );
}

// Verifies update_receivers fan-out: every registered receiver sees the call.
#[mononoke::test]
async fn test_apply_per_repo_update_fans_out_to_all_receivers() {
    let repo_configs = empty_repo_configs();
    let r1 = Arc::new(RecordingReceiver {
        repo_configs: repo_configs.clone(),
        calls: tokio::sync::Mutex::new(Vec::new()),
    });
    let r2 = Arc::new(RecordingReceiver {
        repo_configs: repo_configs.clone(),
        calls: tokio::sync::Mutex::new(Vec::new()),
    });
    let receivers: Swappable<Vec<Arc<dyn ConfigUpdateReceiver>>> =
        Arc::new(ArcSwap::from_pointee(vec![
            r1.clone() as Arc<dyn ConfigUpdateReceiver>,
            r2.clone() as Arc<dyn ConfigUpdateReceiver>,
        ]));

    let succeeded = apply_per_repo_update(
        "bar",
        repo_config_with_id(11),
        RepoConfigSource::default(),
        &repo_configs,
        &receivers,
    )
    .await;
    succeeded.expect("every receiver applies the update");

    assert_eq!(r1.calls.lock().await.len(), 1, "first receiver called");
    assert_eq!(r2.calls.lock().await.len(), 1, "second receiver called");
}

// A receiver that errors out must not block other receivers from being
// notified — and the overall return must reflect failure.
struct FailingReceiver;

#[async_trait]
impl ConfigUpdateReceiver for FailingReceiver {
    async fn apply_update(
        &self,
        _repo_configs: Arc<RepoConfigs>,
        _storage_configs: Arc<StorageConfigs>,
    ) -> Result<()> {
        Ok(())
    }

    async fn apply_repo_update(&self, _repo_name: &str, _repo_config: &RepoConfig) -> Result<()> {
        Err(anyhow!("simulated receiver failure"))
    }
}

#[mononoke::test]
async fn test_apply_per_repo_update_receiver_error_does_not_block_others() {
    let repo_configs = empty_repo_configs();
    let healthy = Arc::new(RecordingReceiver {
        repo_configs: repo_configs.clone(),
        calls: tokio::sync::Mutex::new(Vec::new()),
    });
    let failing = Arc::new(FailingReceiver);
    let receivers: Swappable<Vec<Arc<dyn ConfigUpdateReceiver>>> =
        Arc::new(ArcSwap::from_pointee(vec![
            failing.clone() as Arc<dyn ConfigUpdateReceiver>,
            healthy.clone() as Arc<dyn ConfigUpdateReceiver>,
        ]));

    let succeeded = apply_per_repo_update(
        "baz",
        repo_config_with_id(3),
        RepoConfigSource::default(),
        &repo_configs,
        &receivers,
    )
    .await;
    assert!(succeeded.is_err(), "must fail when any receiver fails");

    assert_eq!(
        healthy.calls.lock().await.len(),
        1,
        "healthy receiver must still be called after failing receiver errors",
    );
    // And the bulk Arc must still be patched.
    let stored = repo_configs.load();
    assert!(stored.repos.contains_key("baz"));
}

// -------------------------------------------------------------------------
// handle_per_repo_fire orchestration tests
//
// These cover the per-repo arm orchestration in isolation: missing-handle,
// missing-tier, missing-manifest, and the re-push contract.
//
// We can't construct real ConfigUpdateWatcher<RepoSpec> values in tests (no
// public constructor), so these tests cover paths where `result: Err`
// means we don't even reach the parse step — `wait_for_next` produced an
// Err, the path early-returns without touching the watcher again. That
// catches the still-present, tier-missing, manifest-missing, and parse-
// failure paths without needing a watcher mock.
// -------------------------------------------------------------------------

/// Handles of repos the manifest lists, one per name.
fn listed_handles(names: &[&str]) -> HashMap<String, RepoSpecHandle> {
    names
        .iter()
        .map(|n| {
            (
                n.to_string(),
                RepoSpecHandle {
                    config_path: String::new(),
                    handle: make_static_handle(),
                    source: SpecSource::Listed,
                },
            )
        })
        .collect()
}

fn make_repo_handles(names: &[&str]) -> Arc<RepoHandles> {
    Arc::new(RwLock::new(listed_handles(names)))
}

/// Static handle that can never produce a watcher. Used to populate
/// `repo_handles` so the `still_present` check finds the entry but the
/// test never needs to inject a real watcher fire.
fn make_static_handle() -> ConfigHandle<RepoSpec> {
    ConfigHandle::from_json("{}").expect("RepoSpec::default serializes as {}")
}

// Orchestration tests for handle_per_repo_fire. We can't construct
// ConfigUpdateWatcher<RepoSpec> from a static handle (`watcher()` returns
// Err for `from_json`-built handles), so we spin up a ConfigStore +
// TestSource and register a real handle for a dummy path to obtain a
// live watcher value for the test fixtures.
fn fresh_watcher() -> ConfigUpdateWatcher<RepoSpec> {
    let source = cached_config::TestSource::new();
    source.insert_config(
        "test/path",
        "{}",
        cached_config::ModificationTime::UnixTimestamp(0),
    );
    let store = cached_config::ConfigStore::new(Arc::new(source), Duration::from_secs(1), None);
    store
        .get_config_handle::<RepoSpec>("test/path".to_string())
        .expect("handle for inserted path")
        .watcher()
        .expect("registered handle has a watcher")
}

fn empty_receivers() -> Swappable<Vec<Arc<dyn ConfigUpdateReceiver>>> {
    Arc::new(ArcSwap::from_pointee(vec![]))
}

// still_present=false → handle was removed between fire and dispatch
// → drop the watcher, do NOT re-push.
#[mononoke::test]
async fn test_handle_per_repo_fire_drops_removed_repo() {
    let handles = make_repo_handles(&[]); // empty: "removed_repo" not present
    let configs = empty_repo_configs();
    let receivers = empty_receivers();
    let mut futs: FuturesUnordered<PerRepoFuture> = FuturesUnordered::new();
    let mut prev_specs: HashMap<String, Arc<RepoSpec>> = HashMap::new();

    handle_per_repo_fire(
        "removed_repo".to_string(),
        Ok(Arc::new(RepoSpec::default())),
        fresh_watcher(),
        &handles,
        Some("test_tier".into()),
        None,
        &configs,
        &receivers,
        &mut futs,
        &mut prev_specs,
    )
    .await;

    assert!(
        futs.is_empty(),
        "must not re-push for an absent repo (would leak the watcher subscription)",
    );
    assert!(
        !configs.load().repos.contains_key("removed_repo"),
        "bulk Arc must not be patched for an absent repo",
    );
}

// result=Err (handle dropped) → drop the watcher, do NOT re-push.
#[mononoke::test]
async fn test_handle_per_repo_fire_drops_on_err_result() {
    let handles = make_repo_handles(&["foo"]); // present
    let configs = empty_repo_configs();
    let receivers = empty_receivers();
    let mut futs: FuturesUnordered<PerRepoFuture> = FuturesUnordered::new();
    let mut prev_specs: HashMap<String, Arc<RepoSpec>> = HashMap::new();

    handle_per_repo_fire(
        "foo".to_string(),
        Err(anyhow!("simulated watch channel closed")),
        fresh_watcher(),
        &handles,
        Some("test_tier".into()),
        None,
        &configs,
        &receivers,
        &mut futs,
        &mut prev_specs,
    )
    .await;

    assert!(
        futs.is_empty(),
        "Err result must not re-push (sender gone, no future updates possible)",
    );
    assert!(
        !configs.load().repos.contains_key("foo"),
        "bulk Arc must not be patched on Err result",
    );
}

// tier_name=None → log+skip but re-push so watching continues in case
// tier_name appears later.
#[mononoke::test]
async fn test_handle_per_repo_fire_repushes_when_tier_missing() {
    let handles = make_repo_handles(&["foo"]);
    let configs = empty_repo_configs();
    let receivers = empty_receivers();
    let mut futs: FuturesUnordered<PerRepoFuture> = FuturesUnordered::new();
    let mut prev_specs: HashMap<String, Arc<RepoSpec>> = HashMap::new();

    handle_per_repo_fire(
        "foo".to_string(),
        Ok(Arc::new(RepoSpec::default())),
        fresh_watcher(),
        &handles,
        None, // tier missing
        None,
        &configs,
        &receivers,
        &mut futs,
        &mut prev_specs,
    )
    .await;

    assert_eq!(
        futs.len(),
        1,
        "must re-push watcher when tier_name is missing so future fires are observed",
    );
}

// prev_manifest=None → log+skip but re-push (next manifest fire bulk-reloads anyway).
#[mononoke::test]
async fn test_handle_per_repo_fire_repushes_when_manifest_missing() {
    let handles = make_repo_handles(&["foo"]);
    let configs = empty_repo_configs();
    let receivers = empty_receivers();
    let mut futs: FuturesUnordered<PerRepoFuture> = FuturesUnordered::new();
    let mut prev_specs: HashMap<String, Arc<RepoSpec>> = HashMap::new();

    handle_per_repo_fire(
        "foo".to_string(),
        Ok(Arc::new(RepoSpec::default())),
        fresh_watcher(),
        &handles,
        Some("test_tier".into()),
        None, // manifest missing
        &configs,
        &receivers,
        &mut futs,
        &mut prev_specs,
    )
    .await;

    assert_eq!(
        futs.len(),
        1,
        "must re-push watcher when manifest is missing so future fires are observed",
    );
}

// A repo the applied manifest lacks has no entry to check its spec's repo id
// against, so its update waits for the bulk pass rather than being served.
#[mononoke::test]
async fn test_handle_per_repo_fire_defers_repo_missing_from_manifest() {
    // The fire reads the spec from the repo's handle.
    let handles: Arc<RepoHandles> = Arc::new(RwLock::new(HashMap::from([(
        "foo".to_string(),
        RepoSpecHandle {
            config_path: String::new(),
            handle: ConfigHandle::from_json(&valid_repo_spec_json(7, "foo")).expect("spec parses"),
            source: SpecSource::Listed,
        },
    )])));
    let configs = empty_repo_configs();
    let receivers = empty_receivers();
    let mut futs: FuturesUnordered<PerRepoFuture> = FuturesUnordered::new();
    let mut prev_specs: HashMap<String, Arc<RepoSpec>> = HashMap::new();

    handle_per_repo_fire(
        "foo".to_string(),
        Ok(Arc::new(RepoSpec::default())),
        fresh_watcher(),
        &handles,
        Some("test_tier".into()),
        Some(&ServiceManifest::from(good_manifest("tier", vec![]))),
        &configs,
        &receivers,
        &mut futs,
        &mut prev_specs,
    )
    .await;

    assert_eq!(futs.len(), 1, "the watcher is re-pushed");
    assert!(
        !configs.load().repos.contains_key("foo"),
        "the spec isn't served without a manifest entry to check it against"
    );
}

// None -> changed (first fire applies); identical -> unchanged; differing -> changed.
#[mononoke::test]
fn test_spec_content_changed() {
    let prev = Arc::new(RepoSpec::default());
    let identical = RepoSpec::default();
    let different = RepoSpec {
        repo_id: 42,
        ..Default::default()
    };

    assert!(
        spec_content_changed(None, &identical),
        "no recorded spec must be treated as changed so the first fire applies",
    );
    assert!(
        !spec_content_changed(Some(&prev), &identical),
        "identical RepoSpec content is a spurious version bump, not a change",
    );
    assert!(
        spec_content_changed(Some(&prev), &different),
        "a differing RepoSpec must be treated as changed",
    );
}

// A fire applies the spec the repo's handle holds now, not the one it fired
// with, so a fire from the handle of the spec's old path can't bring it back.
#[mononoke::test]
async fn test_handle_per_repo_fire_applies_the_spec_the_handle_holds() {
    let handles = make_repo_handles(&["foo"]);
    let configs = empty_repo_configs();
    let receiver = Arc::new(RecordingReceiver {
        repo_configs: configs.clone(),
        calls: tokio::sync::Mutex::new(Vec::new()),
    });
    let receivers: Swappable<Vec<Arc<dyn ConfigUpdateReceiver>>> =
        Arc::new(ArcSwap::from_pointee(vec![
            receiver.clone() as Arc<dyn ConfigUpdateReceiver>
        ]));
    let mut futs: FuturesUnordered<PerRepoFuture> = FuturesUnordered::new();
    // The handle's spec has already been applied.
    let mut prev_specs: HashMap<String, Arc<RepoSpec>> =
        HashMap::from([("foo".to_string(), Arc::new(RepoSpec::default()))]);
    let manifest = manifest_with(vec![tier_entry("foo", false)]);
    let old_path_spec = RepoSpec {
        repo_id: 7,
        ..Default::default()
    };

    handle_per_repo_fire(
        "foo".to_string(),
        Ok(Arc::new(old_path_spec)),
        fresh_watcher(),
        &handles,
        Some("test_tier".into()),
        Some(&manifest),
        &configs,
        &receivers,
        &mut futs,
        &mut prev_specs,
    )
    .await;

    assert_eq!(receiver.calls.lock().await.len(), 0, "nothing is applied");
    assert!(!configs.load().repos.contains_key("foo"));
    assert_eq!(prev_specs["foo"].repo_id, 0, "the handle's spec is kept");
    assert_eq!(futs.len(), 1, "the watcher is re-pushed");
}

// Identical content -> no apply (no receiver call, bulk untouched), watcher
// still re-pushed. tier+manifest present so only the dedup can short-circuit.
#[mononoke::test]
async fn test_handle_per_repo_fire_skips_unchanged_spec() {
    let handles = make_repo_handles(&["foo"]);
    let configs = empty_repo_configs();
    let receiver = Arc::new(RecordingReceiver {
        repo_configs: configs.clone(),
        calls: tokio::sync::Mutex::new(Vec::new()),
    });
    let receivers: Swappable<Vec<Arc<dyn ConfigUpdateReceiver>>> =
        Arc::new(ArcSwap::from_pointee(vec![
            receiver.clone() as Arc<dyn ConfigUpdateReceiver>
        ]));
    let mut futs: FuturesUnordered<PerRepoFuture> = FuturesUnordered::new();

    let spec = Arc::new(RepoSpec::default());
    let mut prev_specs: HashMap<String, Arc<RepoSpec>> = HashMap::new();
    prev_specs.insert("foo".to_string(), spec.clone());
    let manifest = manifest_with(vec![tier_entry("foo", false)]);

    handle_per_repo_fire(
        "foo".to_string(),
        Ok(spec.clone()), // identical content to the seeded prev_spec
        fresh_watcher(),
        &handles,
        Some("test_tier".into()),
        Some(&manifest),
        &configs,
        &receivers,
        &mut futs,
        &mut prev_specs,
    )
    .await;

    assert_eq!(
        receiver.calls.lock().await.len(),
        0,
        "identical content must not trigger a per-repo apply/rebuild",
    );
    assert!(
        !configs.load().repos.contains_key("foo"),
        "bulk Arc must not be patched when content is unchanged",
    );
    assert_eq!(
        futs.len(),
        1,
        "watcher must be re-pushed so future real changes are still observed",
    );
}

// run_reload_pass tests: driven directly (no select! loop) so they are deterministic.

use cached_config::ModificationTime;
use cached_config::TestSource;
use futures::FutureExt;
use justknobs::test_helpers::JustKnobsInMemory;
use justknobs::test_helpers::KnobVal;
use justknobs::test_helpers::with_just_knobs_async;
use regex::Regex;

use crate::RepoScope;
use crate::tests::TEST_STORAGE;
use crate::tests::marked_repo_spec_json;
use crate::tests::spec_json;
use crate::tests::test_raw_common_config;
use crate::tests::test_storage_map;
use crate::tests::unlisted_repos_knob;
use crate::tests::valid_repo_spec;
use crate::tests::valid_repo_spec_json;

const MANIFEST_PATH: &str = "test/manifest";

/// Manifest entry with a RepoSpec config path; non-deep-sharded so `sync_repo_handles` subscribes it.
fn spec_entry(name: &str, repo_id: i32, config_path: &str) -> TierRepoEntry {
    TierRepoEntry {
        repo_name: name.to_owned(),
        repo_id,
        config_path: config_path.to_owned(),
        is_deep_sharded: false,
        ..Default::default()
    }
}

fn good_manifest(trusted_tier: &str, repos: Vec<TierRepoEntry>) -> TierManifest {
    let manifest = TierManifest {
        common: test_raw_common_config(trusted_tier),
        storage: test_storage_map(),
        repos,
        ..Default::default()
    };
    assert!(
        parse_manifest_common_and_storage(&manifest).is_ok(),
        "fixture must parse, else tests pass via the failure branch"
    );
    manifest
}

/// A common config that fails conversion, so common/storage parsing fails.
fn unparsable_manifest(repos: Vec<TierRepoEntry>) -> TierManifest {
    let manifest = TierManifest {
        common: crate::tests::unparsable_raw_common_config(),
        storage: test_storage_map(),
        repos,
        ..Default::default()
    };
    assert!(
        parse_manifest_common_and_storage(&manifest).is_err(),
        "fixture must NOT parse, else tests pass for the wrong reason"
    );
    manifest
}

/// Records the `common` served with every bulk `apply_update`.
struct BulkRecordingReceiver {
    commons: tokio::sync::Mutex<Vec<CommonConfig>>,
}

#[async_trait]
impl ConfigUpdateReceiver for BulkRecordingReceiver {
    async fn apply_update(
        &self,
        repo_configs: Arc<RepoConfigs>,
        _storage_configs: Arc<StorageConfigs>,
    ) -> Result<()> {
        self.commons.lock().await.push(repo_configs.common.clone());
        Ok(())
    }

    async fn apply_repo_update(&self, _repo_name: &str, _repo_config: &RepoConfig) -> Result<()> {
        Ok(())
    }
}

/// Everything one `run_reload_pass` invocation needs; the TestSource lets tests swap content between passes.
struct ReloadFixture {
    source: Arc<TestSource>,
    store: ConfigStore,
    manifest: Arc<ManifestSource>,
    repo_handles: Arc<RepoHandles>,
    repo_configs: Swappable<RepoConfigs>,
    storage_configs: Swappable<StorageConfigs>,
    receiver: Arc<BulkRecordingReceiver>,
    receivers: Swappable<Vec<Arc<dyn ConfigUpdateReceiver>>>,
    state: ReloadState,
    prev_specs: HashMap<String, Arc<RepoSpec>>,
    futs: FuturesUnordered<PerRepoFuture>,
}

impl ReloadFixture {
    /// A tier manifest at `MANIFEST_PATH`.
    fn new(initial_manifest: &TierManifest, seeded_repos: &[&str]) -> Self {
        let json = serde_json::to_string(initial_manifest).expect("manifest serializes");
        Self::with_source(&json, seeded_repos, |store| {
            ManifestSource::tier(
                store
                    .get_config_handle::<TierManifest>(MANIFEST_PATH.to_string())
                    .expect("manifest handle for inserted path"),
            )
        })
    }

    /// A tier manifest at `MANIFEST_PATH`, narrowed to `scope`.
    fn new_narrowed(initial_manifest: &TierManifest, scope: RepoScope) -> Self {
        let json = serde_json::to_string(initial_manifest).expect("manifest serializes");
        Self::with_source(&json, &[], |store| {
            ManifestSource::tier(
                store
                    .get_config_handle::<TierManifest>(MANIFEST_PATH.to_string())
                    .expect("manifest handle for inserted path"),
            )
            .narrowed(scope)
        })
    }

    /// A deployment at `MANIFEST_PATH`, seen as the SCS server.
    fn new_deployment(initial: &repos::Deployment, seeded_repos: &[&str]) -> Self {
        let json = serde_json::to_string(initial).expect("deployment serializes");
        Self::with_source(&json, seeded_repos, |store| {
            ManifestSource::deployment(
                metaconfig_parser::deployment_config_handle(MANIFEST_PATH, store)
                    .expect("deployment handle for inserted path"),
                metaconfig_parser::DeploymentLocation {
                    root: metaconfig_parser::ConfigRoot::ConfigStore,
                    name: "prod".to_owned(),
                },
                repos::MononokeService::SCS_SERVER,
            )
            .expect("the deployment has the SCS server")
        })
    }

    fn with_source(
        initial_json: &str,
        seeded_repos: &[&str],
        manifest: impl FnOnce(&ConfigStore) -> ManifestSource,
    ) -> Self {
        let source = Arc::new(TestSource::new());
        source.insert_config(
            MANIFEST_PATH,
            initial_json,
            ModificationTime::UnixTimestamp(0),
        );
        source.insert_to_refresh(MANIFEST_PATH.to_string());
        // Poll interval is irrelevant: tests refresh via force_update_configs.
        let store = ConfigStore::new(source.clone(), Duration::from_secs(3600), None);
        let manifest = Arc::new(manifest(&store));
        let receiver = Arc::new(BulkRecordingReceiver {
            commons: tokio::sync::Mutex::new(Vec::new()),
        });
        let receivers: Swappable<Vec<Arc<dyn ConfigUpdateReceiver>>> =
            Arc::new(ArcSwap::from_pointee(vec![
                receiver.clone() as Arc<dyn ConfigUpdateReceiver>
            ]));
        Self {
            source,
            store,
            manifest,
            repo_handles: make_repo_handles(seeded_repos),
            repo_configs: empty_repo_configs(),
            storage_configs: Arc::new(ArcSwap::from_pointee(StorageConfigs {
                storage: HashMap::new(),
            })),
            receiver,
            receivers,
            state: ReloadState::default(),
            prev_specs: HashMap::new(),
            futs: FuturesUnordered::new(),
        }
    }

    /// Replace the manifest content and propagate it to the handle.
    fn swap_manifest(&self, manifest: &TierManifest, timestamp: u64) {
        self.swap_json(
            &serde_json::to_string(manifest).expect("manifest serializes"),
            timestamp,
        );
    }

    /// Replace the deployment content and propagate it to the handle.
    fn swap_deployment(&self, deployment: &repos::Deployment, timestamp: u64) {
        self.swap_json(
            &serde_json::to_string(deployment).expect("deployment serializes"),
            timestamp,
        );
    }

    fn swap_json(&self, json: &str, timestamp: u64) {
        self.source.insert_config(
            MANIFEST_PATH,
            json,
            ModificationTime::UnixTimestamp(timestamp),
        );
        self.store.force_update_configs();
    }

    /// Insert or replace a per-repo RepoSpec blob and propagate it to subscribed handles.
    fn put_spec(&self, path: &str, json: &str, timestamp: u64) {
        self.source
            .insert_config(path, json, ModificationTime::UnixTimestamp(timestamp));
        self.source.insert_to_refresh(path.to_string());
        self.store.force_update_configs();
    }

    async fn run(&mut self) {
        let source = ConfigSource {
            manifest: self.manifest.clone(),
            tier: "test_tier".to_string(),
            service: None,
        };
        run_reload_pass(
            &source,
            &self.repo_handles,
            &self.store,
            &self.repo_configs,
            &self.storage_configs,
            &self.receivers,
            &mut self.state,
            &mut self.prev_specs,
            &mut self.futs,
        )
        .await;
    }

    fn served_trusted_tier(&self) -> Option<String> {
        self.repo_configs
            .load()
            .common
            .trusted_parties_hipster_tier
            .clone()
    }
}

/// Fails every bulk update while `failing` is set.
struct SwitchableBulkReceiver {
    failing: AtomicBool,
}

#[async_trait]
impl ConfigUpdateReceiver for SwitchableBulkReceiver {
    async fn apply_update(
        &self,
        _repo_configs: Arc<RepoConfigs>,
        _storage_configs: Arc<StorageConfigs>,
    ) -> Result<()> {
        if self.failing.load(Ordering::SeqCst) {
            Err(anyhow!("simulated bulk receiver failure"))
        } else {
            Ok(())
        }
    }

    async fn apply_repo_update(&self, _repo_name: &str, _repo_config: &RepoConfig) -> Result<()> {
        Ok(())
    }
}

// A receiver that failed on the committed manifest stays reported, as later
// passes skip that manifest, until a later manifest reaches every receiver.
#[mononoke::test]
async fn test_receiver_failure_stays_reported_until_a_later_manifest_applies() {
    let v0 = good_manifest("tier_v0", vec![tier_entry("foo", true)]);
    let mut fx = ReloadFixture::new(&v0, &["foo"]);
    let receiver = Arc::new(SwitchableBulkReceiver {
        failing: AtomicBool::new(true),
    });
    fx.receivers.store(Arc::new(vec![
        receiver.clone() as Arc<dyn ConfigUpdateReceiver>
    ]));

    fx.run().await;
    assert_eq!(fx.state.receiver_failures.len(), 1, "the failure is kept");
    assert!(
        fx.state.receiver_failures[0].contains("simulated bulk receiver failure"),
        "{:?}",
        fx.state.receiver_failures
    );

    fx.run().await;
    assert_eq!(
        fx.state.receiver_failures.len(),
        1,
        "a pass that skips the committed manifest keeps the failure"
    );

    receiver.failing.store(false, Ordering::SeqCst);
    let v1 = good_manifest("tier_v1", vec![tier_entry("foo", true)]);
    fx.swap_manifest(&v1, 1);
    fx.run().await;
    assert!(
        fx.state.receiver_failures.is_empty(),
        "a later manifest every receiver applies clears it"
    );
}

// Manifest keep-last-known-good: a failed pass mutates nothing and must not dedup away the retry.
#[mononoke::test]
async fn test_manifest_reload_keeps_last_known_good_on_parse_failure() {
    // "foo" is deep-sharded (no RepoSpec path needed) and pre-seeded to detect an incorrect sync run.
    let v0 = good_manifest("tier_v0", vec![tier_entry("foo", true)]);
    let mut fx = ReloadFixture::new(&v0, &["foo"]);

    // Pass 1: initial good manifest applies.
    fx.run().await;
    assert_eq!(
        fx.served_trusted_tier(),
        Some("tier_v0".to_string()),
        "initial good manifest must be served"
    );
    assert!(
        fx.storage_configs.load().storage.contains_key(TEST_STORAGE),
        "initial manifest storage must be served"
    );
    assert_eq!(
        fx.state.prev_manifest.as_deref(),
        Some(&ServiceManifest::from(v0.clone())),
        "pass 1 must record the applied manifest"
    );

    // Pass 2: unparsable manifest that also drops "foo" (detects a sync run before the bail).
    let bad = unparsable_manifest(vec![]);
    fx.swap_manifest(&bad, 1);
    fx.run().await;

    assert_eq!(
        fx.served_trusted_tier(),
        Some("tier_v0".to_string()),
        "a manifest parse failure must keep the last known good common, \
         never a default-constructed one"
    );
    assert!(
        fx.storage_configs.load().storage.contains_key(TEST_STORAGE),
        "storage_configs must be unchanged on parse failure"
    );
    assert!(
        fx.repo_handles.read().unwrap().contains_key("foo"),
        "repo_handles must be unchanged: the failed pass must return \
         BEFORE sync_repo_handles runs"
    );
    assert_eq!(
        fx.state.prev_manifest.as_deref(),
        Some(&ServiceManifest::from(v0.clone())),
        "prev_manifest must not advance on parse failure, so per-repo \
         fires keep parsing against the last applied snapshot"
    );
    assert_eq!(
        fx.receiver.commons.lock().await.len(),
        1,
        "no receiver update may be pushed for a failed pass"
    );

    // Pass 3: same bad content, new version — the dedup must not swallow the retry.
    fx.swap_manifest(&bad, 2);
    fx.run().await;
    assert_eq!(
        fx.served_trusted_tier(),
        Some("tier_v0".to_string()),
        "retry of the same bad content must still keep last known good"
    );

    // Pass 4: recovery — a good manifest applies normally.
    let v2 = good_manifest("tier_v2", vec![tier_entry("foo", true)]);
    fx.swap_manifest(&v2, 3);
    fx.run().await;
    assert_eq!(
        fx.served_trusted_tier(),
        Some("tier_v2".to_string()),
        "a later good manifest must be applied (retry not deduped)"
    );
    assert_eq!(
        fx.state.prev_manifest.as_deref(),
        Some(&ServiceManifest::from(v2.clone())),
        "recovery must advance prev_manifest"
    );
    assert_eq!(
        fx.receiver.commons.lock().await.len(),
        2,
        "exactly the two good passes may reach receivers"
    );
}

// Commit overlay: a manifest member rcu-inserted mid-pass survives; a non-member drops.
#[mononoke::test]
async fn test_manifest_reload_preserves_concurrently_loaded_repo() {
    let v0 = good_manifest("tier_v0", vec![tier_entry("concurrent/repo", true)]);
    let mut fx = ReloadFixture::new(&v0, &[]);
    // Simulate a concurrent get_or_load landing between the handle snapshot and the commit.
    fx.repo_configs.rcu(|current| {
        let mut next = (**current).clone();
        next.insert_repo("concurrent/repo".to_string(), repo_config_with_id(1));
        next.insert_repo("gone/repo".to_string(), repo_config_with_id(2));
        next
    });

    fx.run().await;

    let served = fx.repo_configs.load();
    assert!(
        served.repos.contains_key("concurrent/repo"),
        "a concurrently loaded manifest member must survive the bulk commit"
    );
    assert!(
        !served.repos.contains_key("gone/repo"),
        "a repo absent from the manifest must be dropped by the bulk commit"
    );
}

// Bulk merge: a spec whose repo id moves away from the manifest's is refused
// like one that does not parse, keeping the served entry.
#[mononoke::test]
async fn test_manifest_reload_refuses_spec_with_another_repo_id() {
    const X_PATH: &str = "test/repos/x";

    let v0 = good_manifest("tier_v0", vec![spec_entry("repo/x", 1, X_PATH)]);
    let mut fx = ReloadFixture::new(&v0, &[]);
    fx.put_spec(X_PATH, &valid_repo_spec_json(1, "repo/x"), 0);
    fx.run().await;

    fx.put_spec(X_PATH, &valid_repo_spec_json(2, "repo/x"), 1);
    fx.swap_manifest(
        &good_manifest("tier_v1", vec![spec_entry("repo/x", 1, X_PATH)]),
        2,
    );
    fx.run().await;

    assert_eq!(
        fx.repo_configs
            .load()
            .repos
            .get("repo/x")
            .expect("repo/x stays served")
            .config
            .repoid
            .id(),
        1,
        "repo/x keeps the config whose repo id matches the manifest"
    );
}

// Bulk merge: a manifest change that alone moves a repo's id away from its
// spec's is not covered by the cached parse, so the spec is parsed again and
// refused, keeping the served entry and the last good parse.
#[mononoke::test]
async fn test_manifest_reload_refuses_a_cached_spec_under_another_repo_id() {
    const X_PATH: &str = "test/repos/x";

    let v0 = good_manifest("tier_v0", vec![spec_entry("repo/x", 1, X_PATH)]);
    let mut fx = ReloadFixture::new(&v0, &[]);
    fx.put_spec(X_PATH, &valid_repo_spec_json(1, "repo/x"), 0);
    fx.run().await;

    fx.swap_manifest(
        &good_manifest("tier_v0", vec![spec_entry("repo/x", 2, X_PATH)]),
        1,
    );
    fx.run().await;

    assert_eq!(served_entry(&fx, "repo/x").config.repoid.id(), 1);
    assert_eq!(
        fx.state
            .parsed_specs
            .get("repo/x")
            .expect("the last good parse is kept")
            .manifest_entry
            .repo_id,
        1,
        "the cached parse was not reused for the new entry"
    );
}

// Bulk merge: a transiently bad RepoSpec keeps the served entry (the merge starts from an empty map).
#[mononoke::test]
async fn test_manifest_reload_retains_served_repo_on_spec_parse_failure() {
    const X_PATH: &str = "test/repos/x";
    const Y_PATH: &str = "test/repos/y";

    let v0 = good_manifest("tier_v0", vec![spec_entry("repo/x", 1, X_PATH)]);
    let mut fx = ReloadFixture::new(&v0, &[]);
    fx.put_spec(X_PATH, &valid_repo_spec_json(1, "repo/x"), 0);

    // Pass 1: X subscribes (sync_repo_handles) and parses into serving.
    fx.run().await;
    assert_eq!(
        fx.repo_configs
            .load()
            .repos
            .get("repo/x")
            .expect("repo/x must be served after the initial good pass")
            .config
            .repoid
            .id(),
        1,
        "repo/x must be served with its parsed config"
    );

    // X's spec goes bad; an unrelated manifest change (new repo Y) triggers the next pass.
    fx.put_spec(X_PATH, "{}", 1);
    fx.put_spec(Y_PATH, &valid_repo_spec_json(2, "repo/y"), 1);
    let v1 = good_manifest(
        "tier_v0",
        vec![
            spec_entry("repo/x", 1, X_PATH),
            spec_entry("repo/y", 2, Y_PATH),
        ],
    );
    fx.swap_manifest(&v1, 2);
    fx.run().await;

    let served = fx.repo_configs.load();
    assert_eq!(
        served
            .repos
            .get("repo/x")
            .expect("repo/x must STAY served: transient spec parse failure must keep the last known good per-repo config")
            .config
            .repoid
            .id(),
        1,
        "repo/x must retain its previously served config"
    );
    assert_eq!(
        served
            .repos
            .get("repo/y")
            .expect("the unrelated new repo/y must appear")
            .config
            .repoid
            .id(),
        2,
        "repo/y must be served from its freshly parsed spec"
    );
}

fn served_entry(fx: &ReloadFixture, name: &str) -> Arc<RepoConfigEntry> {
    fx.repo_configs
        .load()
        .repos
        .get(name)
        .unwrap_or_else(|| panic!("{name} must be served"))
        .clone()
}

// Incremental bulk pass: adding a repo to the manifest parses only the new repo.
#[mononoke::test]
async fn test_manifest_reload_reuses_parse_for_unchanged_spec() {
    const X_PATH: &str = "test/repos/x";
    const Y_PATH: &str = "test/repos/y";

    let v0 = good_manifest("tier_v0", vec![spec_entry("repo/x", 1, X_PATH)]);
    let mut fx = ReloadFixture::new(&v0, &[]);
    fx.put_spec(X_PATH, &valid_repo_spec_json(1, "repo/x"), 0);
    fx.run().await;
    let x_before = served_entry(&fx, "repo/x");

    fx.put_spec(Y_PATH, &valid_repo_spec_json(2, "repo/y"), 1);
    let v1 = good_manifest(
        "tier_v0",
        vec![
            spec_entry("repo/x", 1, X_PATH),
            spec_entry("repo/y", 2, Y_PATH),
        ],
    );
    fx.swap_manifest(&v1, 2);
    fx.run().await;

    assert!(
        Arc::ptr_eq(&x_before, &served_entry(&fx, "repo/x")),
        "repo/x's spec did not change, so the pass must serve the same parsed config, not a re-parse"
    );
    assert_eq!(
        served_entry(&fx, "repo/y").config.repoid.id(),
        2,
        "the newly added repo/y must be parsed and served"
    );
    assert_eq!(
        fx.state.parsed_specs.len(),
        2,
        "both repos must be recorded for the next pass"
    );
}

// A changed spec is re-parsed by the bulk pass even when its per-repo fire has not been handled.
#[mononoke::test]
async fn test_manifest_reload_reparses_changed_spec() {
    const X_PATH: &str = "test/repos/x";
    const Y_PATH: &str = "test/repos/y";

    let v0 = good_manifest("tier_v0", vec![spec_entry("repo/x", 1, X_PATH)]);
    let mut fx = ReloadFixture::new(&v0, &[]);
    fx.put_spec(X_PATH, &valid_repo_spec_json(1, "repo/x"), 0);
    fx.run().await;
    let x_before = served_entry(&fx, "repo/x");

    fx.put_spec(X_PATH, &marked_repo_spec_json(1, "repo/x", "new"), 1);
    fx.put_spec(Y_PATH, &valid_repo_spec_json(2, "repo/y"), 1);
    let v1 = good_manifest(
        "tier_v0",
        vec![
            spec_entry("repo/x", 1, X_PATH),
            spec_entry("repo/y", 2, Y_PATH),
        ],
    );
    fx.swap_manifest(&v1, 2);
    fx.run().await;

    let x_after = served_entry(&fx, "repo/x");
    assert!(
        !Arc::ptr_eq(&x_before, &x_after),
        "a changed spec must not be served from the previous parse"
    );
    assert_eq!(
        x_after.config.hipster_acl.as_deref(),
        Some("new"),
        "repo/x must be served from its new spec"
    );
}

// A parse depends on the storage config its spec names, so only a change to that one re-parses.
#[mononoke::test]
async fn test_manifest_reload_reparses_on_a_named_storage_change_only() {
    const X_PATH: &str = "test/repos/x";

    let v0 = good_manifest("tier_v0", vec![spec_entry("repo/x", 1, X_PATH)]);
    let mut fx = ReloadFixture::new(&v0, &[]);
    fx.put_spec(X_PATH, &valid_repo_spec_json(1, "repo/x"), 0);
    fx.run().await;
    let x_before = served_entry(&fx, "repo/x");

    let mut v1 = v0.clone();
    let extra = v1.storage[TEST_STORAGE].clone();
    v1.storage.insert("other_storage".to_string(), extra);
    fx.swap_manifest(&v1, 1);
    fx.run().await;
    let x_after_add = served_entry(&fx, "repo/x");
    assert!(
        Arc::ptr_eq(&x_before, &x_after_add),
        "adding a storage config repo/x does not name must reuse its parse"
    );

    let mut v2 = v1.clone();
    v2.storage.insert(
        TEST_STORAGE.to_string(),
        repos::RawStorageConfig {
            metadata: repos::RawMetadataConfig::local(repos::RawDbLocal {
                local_db_path: "/tmp/other_db".to_string(),
            }),
            ..v1.storage[TEST_STORAGE].clone()
        },
    );
    fx.swap_manifest(&v2, 2);
    fx.run().await;
    assert!(
        !Arc::ptr_eq(&x_after_add, &served_entry(&fx, "repo/x")),
        "a change to the storage config repo/x names must re-parse it"
    );
}

// A parse depends on the presets its spec names, so only a change to one of those re-parses.
#[mononoke::test]
async fn test_manifest_reload_reparses_on_a_named_preset_change_only() {
    const X_PATH: &str = "scm/mononoke/repos/x";

    let manifest = good_manifest("tier_v0", vec![]);
    let deployment = |git_preset: repos::RawRepoConfig, other: Option<&str>| repos::Deployment {
        common: manifest.common.clone(),
        storage: manifest.storage.clone().into_iter().collect(),
        services: [(
            repos::MononokeService::SCS_SERVER,
            repos::ServiceConfig {
                legacy_tier: "test_tier".to_owned(),
                ..Default::default()
            },
        )]
        .into_iter()
        .collect(),
        repos: vec![repos::DeploymentRepo {
            repo_name: "repo/x".to_owned(),
            repo_id: 1,
            spec_path: "x".to_owned(),
            loading_profile: "scs".to_owned(),
            ..Default::default()
        }],
        loading_profiles: [(
            "scs".to_owned(),
            repos::LoadingProfile {
                services: vec![repos::MononokeService::SCS_SERVER],
                ..Default::default()
            },
        )]
        .into(),
        presets: Some(
            std::iter::once(("git".to_string(), git_preset))
                .chain(other.map(|name| (name.to_string(), Default::default())))
                .collect(),
        ),
        ..Default::default()
    };
    let v0 = deployment(Default::default(), None);
    let mut fx = ReloadFixture::new_deployment(&v0, &[]);
    let mut spec: repos::RepoSpec =
        serde_json::from_str(&valid_repo_spec_json(1, "repo/x")).expect("spec parses");
    spec.preset = Some("git".to_string());
    fx.put_spec(
        X_PATH,
        &serde_json::to_string(&spec).expect("spec serializes"),
        0,
    );
    fx.run().await;
    let x_before = served_entry(&fx, "repo/x");

    fx.swap_deployment(&deployment(Default::default(), Some("other")), 1);
    fx.run().await;
    let x_after_add = served_entry(&fx, "repo/x");
    assert!(
        Arc::ptr_eq(&x_before, &x_after_add),
        "adding a preset repo/x does not name must reuse its parse"
    );

    let changed = repos::RawRepoConfig {
        hook_max_file_size: Some(1),
        ..Default::default()
    };
    fx.swap_deployment(&deployment(changed, Some("other")), 2);
    fx.run().await;
    assert!(
        !Arc::ptr_eq(&x_after_add, &served_entry(&fx, "repo/x")),
        "a change to the preset repo/x names must re-parse it"
    );
}

// A repo that leaves the manifest must not keep a stale parse that a later re-add could reuse.
#[mononoke::test]
async fn test_manifest_reload_drops_parse_for_removed_repo() {
    const X_PATH: &str = "test/repos/x";
    const Y_PATH: &str = "test/repos/y";

    let v0 = good_manifest(
        "tier_v0",
        vec![
            spec_entry("repo/x", 1, X_PATH),
            spec_entry("repo/y", 2, Y_PATH),
        ],
    );
    let mut fx = ReloadFixture::new(&v0, &[]);
    fx.put_spec(X_PATH, &valid_repo_spec_json(1, "repo/x"), 0);
    fx.put_spec(Y_PATH, &valid_repo_spec_json(2, "repo/y"), 0);
    fx.run().await;
    assert!(fx.state.parsed_specs.contains_key("repo/y"));

    let v1 = good_manifest("tier_v0", vec![spec_entry("repo/x", 1, X_PATH)]);
    fx.swap_manifest(&v1, 1);
    fx.run().await;

    assert!(
        !fx.state.parsed_specs.contains_key("repo/y"),
        "repo/y left the manifest, so its parse must be dropped"
    );
    assert!(
        !fx.repo_configs.load().repos.contains_key("repo/y"),
        "repo/y must no longer be served"
    );
}

// A repo the manifest stops listing is dropped, even while the spec at the path its entry
// named still serves this tier and unlisted repos are found by name: whether a listed repo
// is served is the manifest's call.
#[mononoke::test]
async fn test_manifest_reload_drops_repo_that_left_the_manifest_while_its_spec_serves() {
    const X_PATH: &str = "test/repos/x";

    let v0 = good_manifest("tier_v0", vec![spec_entry("repo/x", 1, X_PATH)]);
    let mut fx = ReloadFixture::new(&v0, &[]);
    let serving = RepoSpec {
        tiers: vec!["test_tier".to_string()],
        ..valid_repo_spec(1, "repo/x")
    };
    fx.put_spec(X_PATH, &spec_json(&serving), 0);
    with_just_knobs_async(unlisted_repos_knob(true), fx.run().boxed()).await;
    assert!(fx.repo_configs.load().repos.contains_key("repo/x"));

    fx.swap_manifest(&good_manifest("tier_v0", vec![]), 1);
    with_just_knobs_async(unlisted_repos_knob(true), fx.run().boxed()).await;

    assert!(
        !fx.repo_handles.read().unwrap().contains_key("repo/x"),
        "repo/x left the manifest, so its handle must be dropped",
    );
    assert!(
        !fx.repo_configs.load().repos.contains_key("repo/x"),
        "repo/x must no longer be served",
    );
}

// A failed pass must not replace the recorded parses, or the retry would re-parse everything.
#[mononoke::test]
async fn test_manifest_reload_keeps_parses_on_failed_pass() {
    const X_PATH: &str = "test/repos/x";

    let v0 = good_manifest("tier_v0", vec![spec_entry("repo/x", 1, X_PATH)]);
    let mut fx = ReloadFixture::new(&v0, &[]);
    fx.put_spec(X_PATH, &valid_repo_spec_json(1, "repo/x"), 0);
    fx.run().await;
    let x_before = served_entry(&fx, "repo/x");

    fx.swap_manifest(&unparsable_manifest(vec![]), 1);
    fx.run().await;
    assert!(
        fx.state.parsed_specs.contains_key("repo/x"),
        "an aborted pass must leave the recorded parses untouched"
    );

    let v2 = good_manifest("tier_v2", vec![spec_entry("repo/x", 1, X_PATH)]);
    fx.swap_manifest(&v2, 2);
    fx.run().await;
    assert!(
        Arc::ptr_eq(&x_before, &served_entry(&fx, "repo/x")),
        "the recovering pass must reuse repo/x's parse"
    );
}

// A served config replaced outside the bulk pass (per-repo update, on-demand load) is re-parsed, not
// overwritten with the older cached parse.
#[mononoke::test]
async fn test_manifest_reload_reparses_when_served_config_replaced() {
    const X_PATH: &str = "test/repos/x";
    const Y_PATH: &str = "test/repos/y";

    let v0 = good_manifest("tier_v0", vec![spec_entry("repo/x", 1, X_PATH)]);
    let mut fx = ReloadFixture::new(&v0, &[]);
    fx.put_spec(X_PATH, &valid_repo_spec_json(1, "repo/x"), 0);
    fx.run().await;
    let cached = served_entry(&fx, "repo/x");

    fx.repo_configs.rcu(|current| {
        let mut next = (**current).clone();
        next.insert_repo("repo/x".to_string(), repo_config_with_id(1));
        next
    });
    let replaced = served_entry(&fx, "repo/x");

    fx.put_spec(Y_PATH, &valid_repo_spec_json(2, "repo/y"), 1);
    let v1 = good_manifest(
        "tier_v0",
        vec![
            spec_entry("repo/x", 1, X_PATH),
            spec_entry("repo/y", 2, Y_PATH),
        ],
    );
    fx.swap_manifest(&v1, 2);
    fx.run().await;

    let x_after = served_entry(&fx, "repo/x");
    assert!(
        !Arc::ptr_eq(&cached, &x_after),
        "the cached parse is no longer what is served, so it must not be reused"
    );
    assert!(
        !Arc::ptr_eq(&replaced, &x_after),
        "repo/x must be freshly parsed from its spec"
    );
}

// A transient spec failure keeps the last good parse, so a spec fixed back to it reuses that parse.
#[mononoke::test]
async fn test_manifest_reload_carries_parse_across_spec_failure() {
    const X_PATH: &str = "test/repos/x";
    const Y_PATH: &str = "test/repos/y";
    const Z_PATH: &str = "test/repos/z";

    let v0 = good_manifest("tier_v0", vec![spec_entry("repo/x", 1, X_PATH)]);
    let mut fx = ReloadFixture::new(&v0, &[]);
    fx.put_spec(X_PATH, &valid_repo_spec_json(1, "repo/x"), 0);
    fx.run().await;
    let x_good = served_entry(&fx, "repo/x");

    // X's spec goes bad; adding Y triggers a bulk pass.
    fx.put_spec(X_PATH, "{}", 1);
    fx.put_spec(Y_PATH, &valid_repo_spec_json(2, "repo/y"), 1);
    let v1 = good_manifest(
        "tier_v0",
        vec![
            spec_entry("repo/x", 1, X_PATH),
            spec_entry("repo/y", 2, Y_PATH),
        ],
    );
    fx.swap_manifest(&v1, 2);
    fx.run().await;
    assert!(
        Arc::ptr_eq(&x_good, &served_entry(&fx, "repo/x")),
        "a failed spec parse must keep serving the last good config"
    );
    assert!(
        fx.state
            .parsed_specs
            .get("repo/x")
            .is_some_and(|parsed| Arc::ptr_eq(&parsed.entry, &x_good)),
        "the last good parse must be carried into the next pass"
    );

    // X's spec is fixed back to its original content; adding Z triggers another pass.
    fx.put_spec(X_PATH, &valid_repo_spec_json(1, "repo/x"), 3);
    fx.put_spec(Z_PATH, &valid_repo_spec_json(3, "repo/z"), 3);
    let v2 = good_manifest(
        "tier_v0",
        vec![
            spec_entry("repo/x", 1, X_PATH),
            spec_entry("repo/y", 2, Y_PATH),
            spec_entry("repo/z", 3, Z_PATH),
        ],
    );
    fx.swap_manifest(&v2, 4);
    fx.run().await;
    assert!(
        Arc::ptr_eq(&x_good, &served_entry(&fx, "repo/x")),
        "a spec restored to its last good content must reuse the carried parse"
    );
}

// With the kill switch off, every pass re-parses every repo.
#[mononoke::test]
async fn test_manifest_reload_reparses_all_when_knob_off() {
    const X_PATH: &str = "test/repos/x";

    let v0 = good_manifest("tier_v0", vec![spec_entry("repo/x", 1, X_PATH)]);
    let mut fx = ReloadFixture::new(&v0, &[]);
    fx.put_spec(X_PATH, &valid_repo_spec_json(1, "repo/x"), 0);
    fx.run().await;
    let x_before = served_entry(&fx, "repo/x");

    let v1 = good_manifest("tier_v1", vec![spec_entry("repo/x", 1, X_PATH)]);
    fx.swap_manifest(&v1, 1);
    with_just_knobs_async(
        JustKnobsInMemory::new(HashMap::from([(
            INCREMENTAL_RELOAD_KNOB.to_string(),
            KnobVal::Bool(false),
        )])),
        fx.run().boxed(),
    )
    .await;

    assert!(
        !Arc::ptr_eq(&x_before, &served_entry(&fx, "repo/x")),
        "with the kill switch off, an unchanged spec must still be re-parsed"
    );
}

fn subscribed_path(fx: &ReloadFixture, name: &str) -> String {
    fx.repo_handles
        .read()
        .unwrap()
        .get(name)
        .unwrap_or_else(|| panic!("{name} must be subscribed"))
        .config_path
        .clone()
}

// A manifest change that moves a repo's spec to another path serves the spec at
// the new path, and moving it back serves the old one again.
#[mononoke::test]
async fn test_manifest_reload_follows_moved_spec() {
    const OLD_PATH: &str = "test/repos/x";
    const NEW_PATH: &str = "test/repos/moved/x";

    let v0 = good_manifest("tier_v0", vec![spec_entry("repo/x", 1, OLD_PATH)]);
    let mut fx = ReloadFixture::new(&v0, &[]);
    fx.put_spec(OLD_PATH, &marked_repo_spec_json(1, "repo/x", "old"), 0);
    fx.run().await;

    fx.put_spec(NEW_PATH, &marked_repo_spec_json(1, "repo/x", "new"), 1);
    let moved = good_manifest("tier_v0", vec![spec_entry("repo/x", 1, NEW_PATH)]);
    fx.swap_manifest(&moved, 2);
    fx.run().await;
    assert_eq!(subscribed_path(&fx, "repo/x"), NEW_PATH);
    assert_eq!(
        served_entry(&fx, "repo/x").config.hipster_acl.as_deref(),
        Some("new"),
        "repo/x must be served from the spec at its new path"
    );
    assert_eq!(
        fx.prev_specs
            .get("repo/x")
            .map(|spec| spec.hipster_acl.as_str()),
        Some("new"),
        "the new spec's watcher must be registered"
    );

    fx.swap_manifest(&v0, 3);
    fx.run().await;
    assert_eq!(subscribed_path(&fx, "repo/x"), OLD_PATH);
    assert_eq!(
        served_entry(&fx, "repo/x").config.hipster_acl.as_deref(),
        Some("old")
    );
}

// A spec that is not yet at its new path leaves the repo on the old spec; a later
// manifest change moves it once the new spec exists.
#[mononoke::test]
async fn test_manifest_reload_keeps_spec_until_moved_spec_exists() {
    const OLD_PATH: &str = "test/repos/x";
    const NEW_PATH: &str = "test/repos/moved/x";

    let v0 = good_manifest("tier_v0", vec![spec_entry("repo/x", 1, OLD_PATH)]);
    let mut fx = ReloadFixture::new(&v0, &[]);
    fx.put_spec(OLD_PATH, &marked_repo_spec_json(1, "repo/x", "old"), 0);
    fx.run().await;

    fx.swap_manifest(
        &good_manifest("tier_v0", vec![spec_entry("repo/x", 1, NEW_PATH)]),
        1,
    );
    fx.run().await;
    assert_eq!(subscribed_path(&fx, "repo/x"), OLD_PATH);
    assert_eq!(
        served_entry(&fx, "repo/x").config.hipster_acl.as_deref(),
        Some("old")
    );

    fx.put_spec(NEW_PATH, &marked_repo_spec_json(1, "repo/x", "new"), 2);
    fx.swap_manifest(
        &good_manifest("tier_v1", vec![spec_entry("repo/x", 1, NEW_PATH)]),
        3,
    );
    fx.run().await;
    assert_eq!(subscribed_path(&fx, "repo/x"), NEW_PATH);
    assert_eq!(
        served_entry(&fx, "repo/x").config.hipster_acl.as_deref(),
        Some("new")
    );
}

#[mononoke::test]
async fn test_manifest_reload_ignores_moved_spec_when_knob_off() {
    const OLD_PATH: &str = "test/repos/x";
    const NEW_PATH: &str = "test/repos/moved/x";

    let v0 = good_manifest("tier_v0", vec![spec_entry("repo/x", 1, OLD_PATH)]);
    let mut fx = ReloadFixture::new(&v0, &[]);
    fx.put_spec(OLD_PATH, &marked_repo_spec_json(1, "repo/x", "old"), 0);
    fx.run().await;

    fx.put_spec(NEW_PATH, &marked_repo_spec_json(1, "repo/x", "new"), 1);
    fx.swap_manifest(
        &good_manifest("tier_v0", vec![spec_entry("repo/x", 1, NEW_PATH)]),
        2,
    );
    with_just_knobs_async(
        JustKnobsInMemory::new(HashMap::from([
            (INCREMENTAL_RELOAD_KNOB.to_string(), KnobVal::Bool(true)),
            (FOLLOW_MOVED_SPECS_KNOB.to_string(), KnobVal::Bool(false)),
        ])),
        fx.run().boxed(),
    )
    .await;
    assert_eq!(subscribed_path(&fx, "repo/x"), OLD_PATH);
    assert_eq!(
        served_entry(&fx, "repo/x").config.hipster_acl.as_deref(),
        Some("old")
    );
}

// A manifest entry outside the job's scope is neither subscribed nor served,
// in the manifest the job started with and in later ones.
#[mononoke::test]
async fn test_manifest_reload_ignores_repos_outside_scope() {
    const X_PATH: &str = "test/repos/x";
    const X2_PATH: &str = "test/repos/x2";
    const Y_PATH: &str = "test/repos/y";
    const Z_PATH: &str = "test/repos/z";

    let v0 = good_manifest(
        "tier_v0",
        vec![
            spec_entry("repo/x", 1, X_PATH),
            spec_entry("repo/y", 2, Y_PATH),
        ],
    );
    let mut fx =
        ReloadFixture::new_narrowed(&v0, RepoScope::Matching(Regex::new("^repo/x").unwrap()));
    for (path, id, name) in [
        (X_PATH, 1, "repo/x"),
        (Y_PATH, 2, "repo/y"),
        (X2_PATH, 3, "repo/x2"),
        (Z_PATH, 4, "repo/z"),
    ] {
        fx.put_spec(path, &valid_repo_spec_json(id, name), 0);
    }
    fx.run().await;

    assert_eq!(subscribed_path(&fx, "repo/x"), X_PATH);
    assert!(!fx.repo_handles.read().unwrap().contains_key("repo/y"));
    assert!(fx.repo_configs.load().repos.contains_key("repo/x"));
    assert!(!fx.repo_configs.load().repos.contains_key("repo/y"));

    fx.swap_manifest(
        &good_manifest(
            "tier_v1",
            vec![
                spec_entry("repo/x", 1, X_PATH),
                spec_entry("repo/y", 2, Y_PATH),
                spec_entry("repo/x2", 3, X2_PATH),
                spec_entry("repo/z", 4, Z_PATH),
            ],
        ),
        1,
    );
    fx.run().await;

    assert_eq!(subscribed_path(&fx, "repo/x2"), X2_PATH);
    assert!(!fx.repo_handles.read().unwrap().contains_key("repo/z"));
    assert!(fx.repo_configs.load().repos.contains_key("repo/x2"));
    assert!(!fx.repo_configs.load().repos.contains_key("repo/z"));
}

// A repo renamed in the manifest, same id, is subscribed and served under its
// new name only, and its id names the new repo.
#[mononoke::test]
async fn test_manifest_reload_follows_renamed_repo() {
    const OLD_PATH: &str = "test/repos/x";
    const NEW_PATH: &str = "test/repos/x2";

    let v0 = good_manifest("tier_v0", vec![spec_entry("repo/x", 1, OLD_PATH)]);
    let mut fx = ReloadFixture::new(&v0, &[]);
    fx.put_spec(OLD_PATH, &valid_repo_spec_json(1, "repo/x"), 0);
    fx.run().await;

    fx.put_spec(NEW_PATH, &valid_repo_spec_json(1, "repo/x2"), 1);
    fx.swap_manifest(
        &good_manifest("tier_v0", vec![spec_entry("repo/x2", 1, NEW_PATH)]),
        2,
    );
    fx.run().await;

    assert_eq!(subscribed_path(&fx, "repo/x2"), NEW_PATH);
    assert!(!fx.repo_handles.read().unwrap().contains_key("repo/x"));
    let configs = fx.repo_configs.load();
    assert!(!configs.repos.contains_key("repo/x"));
    assert_eq!(
        configs
            .get_repo_config_by_raw_id(1)
            .map(|(name, _)| name.as_str()),
        Some("repo/x2")
    );
}

#[cfg(fbcode_build)]
mod facebook;
