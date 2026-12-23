/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::collections::HashMap;
use std::collections::HashSet;
use std::future::Future;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::Weak;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use anyhow::Result;
use arc_swap::ArcSwap;
use cached_config::ConfigStore;
use cached_config::ModificationTime;
use cached_config::TestSource;
use config_reconcile::ConfigSource;
use config_reconcile::RepoState;
use environment::MononokeEnvironment;
use facet::AsyncBuildable;
use fbinit::FacebookInit;
use futures::FutureExt;
use futures::future::BoxFuture;
use justknobs::test_helpers::JustKnobsInMemory;
use justknobs::test_helpers::KnobVal;
use justknobs::test_helpers::with_just_knobs_async;
use metaconfig_parser::RepoConfigs;
use metaconfig_parser::ServiceManifest;
use metaconfig_parser::SharedGenerations;
use metaconfig_parser::StorageConfigs;
use metaconfig_types::CommitIdentityScheme;
use metaconfig_types::CommitIdentityScheme::GIT;
use metaconfig_types::CommitIdentityScheme::HG;
use metaconfig_types::CommitIdentityScheme::UNKNOWN;
use metaconfig_types::CommonConfig;
use metaconfig_types::CommonConfigRef;
use metaconfig_types::LazyLoadingConfig;
use metaconfig_types::RepoConfig;
use metaconfig_types::RepoConfigRef;
use metaconfig_types::ShardedService;
use mononoke_configs::ConfigUpdateReceiver;
use mononoke_configs::MononokeConfigs;
use mononoke_configs::RepoScope;
use mononoke_macros::mononoke;
use mononoke_repos::MononokeRepos;
use mononoke_repos::RepoLoader;
use regex::Regex;
use repo_blobstore::RepoBlobstore;
use repo_factory::RepoFactory;
use repo_factory::RepoFactoryBuilder;
use repos::RawAllowlistIdentity;
use repos::RawBlobstoreConfig;
use repos::RawBlobstoreDisabled;
use repos::RawCommonConfig;
use repos::RawDbLocal;
use repos::RawMetadataConfig;
use repos::RawRedactionConfig;
use repos::RawStorageConfig;
use repos::TierManifest;
use repos::TierRepoEntry;
use tokio::sync::Notify;
use tokio::sync::Semaphore;

use super::BuildOrigin;
use super::FactoryRepoLoader;
use super::GenerationReport;
use super::LFS_RECONCILE_KILLSWITCH_KNOB;
use super::ManagedRepos;
use super::MononokeConfigUpdateReceiver;
use super::MononokeReposManager;
use super::ReconcileConfigSource;
use super::ReconcileDriver;
use super::ReconcileState;
use super::ReconcileTrigger;
use super::ReloadPass;
use super::RepoReport;
use super::SharedInputs;
use super::SplayState;
use super::build_startup_repos;
use super::build_within;
use super::get_or_load_repo_in;
use super::lazy_for_service;
use super::memoized_spec_hash;
use super::next_wake;
use super::poll_traced;
use super::reconcile_killswitch;
use super::reconcile_loop;
use super::reload_passes;
use super::repo_names_from_manifest;
use super::retain_live_cache_entries;
use super::run_exclusive;
use super::scheme_from_config_path;
use super::tick_interval_secs;
use super::unsubscribe_if_absent;
use crate::debug_socket::ReloadError;

#[mononoke::test]
fn test_tick_interval_honors_knob_and_floors_zero() {
    assert_eq!(tick_interval_secs(30), 30);
    assert_eq!(tick_interval_secs(1), 1);
    // 0 must floor to 1s, never a busy loop.
    assert_eq!(tick_interval_secs(0), 1);
}

#[mononoke::test]
fn test_next_wake_is_the_backstop_or_the_next_due_rebuild() {
    let backstop = Duration::from_secs(60);
    assert_eq!(next_wake(backstop, None), backstop);
    assert_eq!(
        next_wake(backstop, Some(Duration::from_secs(5))),
        Duration::from_secs(5)
    );
    assert_eq!(next_wake(backstop, Some(Duration::from_secs(90))), backstop);
    // A due time already past, as a failed or skipped pass leaves it, waits 1s
    // rather than waking at once in a loop.
    assert_eq!(
        next_wake(backstop, Some(Duration::ZERO)),
        Duration::from_secs(1)
    );
}

#[mononoke::test]
async fn test_reconcile_trigger_wakes_on_bulk_update() {
    let notify = Arc::new(Notify::new());
    let trigger = ReconcileTrigger {
        notify: notify.clone(),
        changes: Arc::new(AtomicU64::new(0)),
    };
    trigger
        .apply_update(empty_cache(), storage())
        .await
        .expect("apply_update is infallible");
    // notify_one leaves a permit, so notified() resolves at once; the timeout
    // only guards against a hang if the trigger failed to fire.
    tokio::time::timeout(Duration::from_secs(30), notify.notified())
        .await
        .expect("a bulk config update must wake the reconcile loop");
}

#[mononoke::test]
async fn test_reconcile_trigger_wakes_on_per_repo_update() {
    let notify = Arc::new(Notify::new());
    let trigger = ReconcileTrigger {
        notify: notify.clone(),
        changes: Arc::new(AtomicU64::new(0)),
    };
    trigger
        .apply_repo_update("some_repo", &RepoConfig::default())
        .await
        .expect("apply_repo_update is infallible");
    tokio::time::timeout(Duration::from_secs(30), notify.notified())
        .await
        .expect("a per-repo config update must wake the reconcile loop");
}

// --- memoized_spec_hash ----------------------------------------------------
//
// A tiny `i32` stands in for `RepoSpec`; the injected `compute` treats the value
// itself as the "hash", so two Arcs with the same value hash equal even though
// they are distinct allocations (distinct pointers).

#[mononoke::test]
fn test_memoized_spec_hash_steady_state_hit() {
    // Same Arc across calls: the cached hash is reused, so compute runs once.
    let cache: Mutex<HashMap<String, (Arc<i32>, u64)>> = Mutex::new(HashMap::new());
    let calls = AtomicUsize::new(0);
    let spec = Arc::new(7i32);

    let h1 = memoized_spec_hash(&cache, "repo", &spec, |s| {
        calls.fetch_add(1, Ordering::SeqCst);
        Ok(*s as u64)
    });
    assert_eq!(h1, Some(7), "first call computes and returns the hash");
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let h2 = memoized_spec_hash(&cache, "repo", &spec, |s| {
        calls.fetch_add(1, Ordering::SeqCst);
        Ok(*s as u64)
    });
    assert_eq!(h2, Some(7));
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "pointer-identical Arc must reuse the cached hash without recomputing",
    );
}

#[mononoke::test]
fn test_memoized_spec_hash_noop_bump_recomputes_same_hash() {
    // A new Arc (different allocation) with the same value: the pointer miss
    // forces a recompute, but the resulting hash is unchanged (no-op content bump).
    let cache: Mutex<HashMap<String, (Arc<i32>, u64)>> = Mutex::new(HashMap::new());
    let calls = AtomicUsize::new(0);

    let spec1 = Arc::new(7i32);
    let h1 = memoized_spec_hash(&cache, "repo", &spec1, |s| {
        calls.fetch_add(1, Ordering::SeqCst);
        Ok(*s as u64)
    });
    assert_eq!(h1, Some(7));

    let spec2 = Arc::new(7i32);
    assert!(
        !Arc::ptr_eq(&spec1, &spec2),
        "spec2 must be a distinct allocation",
    );
    let h2 = memoized_spec_hash(&cache, "repo", &spec2, |s| {
        calls.fetch_add(1, Ordering::SeqCst);
        Ok(*s as u64)
    });
    assert_eq!(h2, Some(7), "same content must yield the same hash");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "a new Arc must recompute even when the hash is unchanged",
    );
}

#[mononoke::test]
fn test_memoized_spec_hash_real_change() {
    // A new Arc with a different value: recompute yields the new, different hash.
    let cache: Mutex<HashMap<String, (Arc<i32>, u64)>> = Mutex::new(HashMap::new());

    let spec1 = Arc::new(7i32);
    let h1 = memoized_spec_hash(&cache, "repo", &spec1, |s| Ok(*s as u64));
    assert_eq!(h1, Some(7));

    let spec2 = Arc::new(8i32);
    let h2 = memoized_spec_hash(&cache, "repo", &spec2, |s| Ok(*s as u64));
    assert_eq!(h2, Some(8), "changed content must produce the new hash");
}

#[mononoke::test]
fn test_memoized_spec_hash_caches_arc_strong_count() {
    // ABA proxy: after insert, the cache holds its own clone of the Arc, so the
    // strong count rises to >= 2 (our local + the cached one). Storing the Arc
    // (not a raw pointer) is what stops a reused address from false-matching.
    let cache: Mutex<HashMap<String, (Arc<i32>, u64)>> = Mutex::new(HashMap::new());
    let spec = Arc::new(7i32);
    assert_eq!(Arc::strong_count(&spec), 1);

    let _ = memoized_spec_hash(&cache, "repo", &spec, |s| Ok(*s as u64));
    assert!(
        Arc::strong_count(&spec) >= 2,
        "cache must retain its own clone of the Arc, got {}",
        Arc::strong_count(&spec),
    );
}

#[mononoke::test]
fn test_memoized_spec_hash_compute_err_returns_none() {
    // compute Err => None (matching the caller's `.ok()?`) and nothing is cached.
    let cache: Mutex<HashMap<String, (Arc<i32>, u64)>> = Mutex::new(HashMap::new());
    let spec = Arc::new(7i32);

    let h = memoized_spec_hash(&cache, "repo", &spec, |_| Err(anyhow::anyhow!("boom")));
    assert_eq!(h, None, "a failed compute must return None");
    assert!(
        cache.lock().expect("cache poisoned").is_empty(),
        "a failed compute must not populate the cache",
    );
}

// --- retain_live_cache_entries ---------------------------------------------

#[mononoke::test]
fn test_retain_live_cache_entries_evicts_absent() {
    // Seed {a,b,c}; keep {a,c}; b is evicted and its cached Arc released.
    let cache: Mutex<HashMap<String, (Arc<i32>, u64)>> = Mutex::new(HashMap::new());
    let spec_b = Arc::new(2i32);
    {
        let mut c = cache.lock().expect("cache poisoned");
        c.insert("a".to_string(), (Arc::new(1i32), 1));
        c.insert("b".to_string(), (spec_b.clone(), 2));
        c.insert("c".to_string(), (Arc::new(3i32), 3));
    }
    assert_eq!(
        Arc::strong_count(&spec_b),
        2,
        "local + cached clone before eviction",
    );

    let live: HashSet<&str> = ["a", "c"].into_iter().collect();
    retain_live_cache_entries(&cache, &live);

    let c = cache.lock().expect("cache poisoned");
    let mut names: Vec<&str> = c.keys().map(String::as_str).collect();
    names.sort();
    assert_eq!(names, vec!["a", "c"], "only live entries remain");
    drop(c);
    assert_eq!(
        Arc::strong_count(&spec_b),
        1,
        "evicting b must drop the cache's clone of its Arc",
    );
}

// --- run_exclusive ---------------------------------------------------------

#[mononoke::test]
async fn test_run_exclusive_runs_when_free() {
    let lock = tokio::sync::Mutex::new(());
    let ran = AtomicUsize::new(0);
    let out = run_exclusive(&lock, || async {
        ran.fetch_add(1, Ordering::SeqCst);
        42
    })
    .await;
    assert_eq!(out, Some(42), "free lock runs body and returns its output");
    assert_eq!(ran.load(Ordering::SeqCst), 1);
}

#[mononoke::test]
async fn test_run_exclusive_skips_when_held() {
    let lock = tokio::sync::Mutex::new(());
    let guard = lock.lock().await; // hold the lock
    let ran = AtomicUsize::new(0);

    // try_lock fails, so this returns promptly without queuing.
    let out = run_exclusive(&lock, || async {
        ran.fetch_add(1, Ordering::SeqCst);
        42
    })
    .await;
    assert_eq!(out, None, "a held lock must skip (not queue)");
    assert_eq!(ran.load(Ordering::SeqCst), 0, "skipped body must not run");
    drop(guard);
}

#[mononoke::test]
async fn test_run_exclusive_reruns_after_release() {
    let lock = tokio::sync::Mutex::new(());
    let ran = AtomicUsize::new(0);
    {
        let guard = lock.lock().await;
        let skipped = run_exclusive(&lock, || async {
            ran.fetch_add(1, Ordering::SeqCst);
            1
        })
        .await;
        assert_eq!(skipped, None, "skipped while held");
        drop(guard);
    }
    let out = run_exclusive(&lock, || async {
        ran.fetch_add(1, Ordering::SeqCst);
        1
    })
    .await;
    assert_eq!(out, Some(1), "must run once the lock is free again");
    assert_eq!(
        ran.load(Ordering::SeqCst),
        1,
        "only the post-release run fired"
    );
}

#[mononoke::test]
async fn test_run_exclusive_sequential_calls_both_run() {
    // No contention between sequential calls: each acquires and releases the lock.
    let lock = tokio::sync::Mutex::new(());
    let ran = AtomicUsize::new(0);
    let a = run_exclusive(&lock, || async {
        ran.fetch_add(1, Ordering::SeqCst);
    })
    .await;
    let b = run_exclusive(&lock, || async {
        ran.fetch_add(1, Ordering::SeqCst);
    })
    .await;
    assert_eq!(a, Some(()));
    assert_eq!(b, Some(()));
    assert_eq!(
        ran.load(Ordering::SeqCst),
        2,
        "both sequential (non-contending) calls run",
    );
}

// --- reconcile_loop --------------------------------------------------------
//
// Virtual time (`tokio::time::pause`) drives the backstop; the pass closure
// signals a `passed` Notify after each run so the test can await exactly one pass
// per phase (rather than guess yield counts). The backstop advance goes just past
// the interval so the sleep deadline is definitely reached. The injected
// `next_interval` keeps justknobs out of the loop.

/// Spawn a `reconcile_loop` whose pass bumps `count` then fires `passed`.
fn spawn_counting_loop(
    count: Arc<AtomicUsize>,
    passed: Arc<Notify>,
    trigger: Arc<Notify>,
    interval: Duration,
) -> tokio::task::JoinHandle<()> {
    mononoke::spawn_task(reconcile_loop(
        move || {
            let count = count.clone();
            let passed = passed.clone();
            async move {
                count.fetch_add(1, Ordering::SeqCst);
                passed.notify_one();
            }
        },
        trigger,
        move || interval,
    ))
}

#[mononoke::test]
async fn test_reconcile_loop_reconcile_first_and_wakes() {
    tokio::time::pause();
    let count = Arc::new(AtomicUsize::new(0));
    let passed = Arc::new(Notify::new());
    let trigger = Arc::new(Notify::new());
    let interval = Duration::from_secs(60);

    let handle = spawn_counting_loop(count.clone(), passed.clone(), trigger.clone(), interval);

    // Reconcile-first: one pass runs before the loop ever waits.
    passed.notified().await;
    assert_eq!(
        count.load(Ordering::SeqCst),
        1,
        "loop must run a pass before waiting",
    );

    // A trigger notification wakes it for another pass.
    trigger.notify_one();
    passed.notified().await;
    assert_eq!(
        count.load(Ordering::SeqCst),
        2,
        "a trigger notification must run another pass",
    );

    // The backstop sleep wakes it: advance just past the interval to fire it.
    tokio::time::advance(interval + Duration::from_millis(1)).await;
    passed.notified().await;
    assert_eq!(
        count.load(Ordering::SeqCst),
        3,
        "the backstop sleep must run another pass",
    );

    handle.abort();
}

#[mononoke::test]
async fn test_reconcile_loop_abort_stops() {
    tokio::time::pause();
    let count = Arc::new(AtomicUsize::new(0));
    let passed = Arc::new(Notify::new());
    let trigger = Arc::new(Notify::new());
    let interval = Duration::from_secs(60);

    let handle = spawn_counting_loop(count.clone(), passed.clone(), trigger.clone(), interval);

    // Let the reconcile-first pass run, then stop the loop.
    passed.notified().await;
    assert_eq!(count.load(Ordering::SeqCst), 1);
    handle.abort();
    tokio::task::yield_now().await;

    // Neither a trigger nor the backstop runs a pass after abort. There is no
    // pass to await, so drive the scheduler and assert the count is unchanged.
    trigger.notify_one();
    tokio::time::advance(interval + Duration::from_millis(1)).await;
    tokio::task::yield_now().await;
    tokio::task::yield_now().await;
    assert_eq!(
        count.load(Ordering::SeqCst),
        1,
        "an aborted loop must not run further passes",
    );
}

// --- repo_names_from_manifest ----------------------------------------------

fn git_path(name: &str) -> String {
    format!("scm/mononoke/repos/git/ab/{name}")
}

fn hg_path(name: &str) -> String {
    format!("scm/mononoke/repos/hg/cd/{name}")
}

fn entry(name: &str, config_path: &str) -> TierRepoEntry {
    TierRepoEntry {
        repo_name: name.to_owned(),
        config_path: config_path.to_owned(),
        is_deep_sharded: true,
        ..Default::default()
    }
}

fn manifest_of(entries: &[(&str, String)]) -> TierManifest {
    TierManifest {
        repos: entries.iter().map(|(n, p)| entry(n, p)).collect(),
        ..Default::default()
    }
}

fn names_of(entries: &[(&str, CommitIdentityScheme)]) -> HashMap<String, CommitIdentityScheme> {
    entries
        .iter()
        .map(|(n, s)| (n.to_string(), s.clone()))
        .collect()
}

// The layout convention is the only source of the scheme: git/, hg/ and p4/
// trees map to their schemes, anything else is UNKNOWN rather than a guess.
#[mononoke::test]
fn test_scheme_from_config_path_follows_the_tree_layout() {
    assert_eq!(scheme_from_config_path(&git_path("org/repo")), GIT);
    assert_eq!(scheme_from_config_path(&hg_path("fbsource")), HG);
    assert_eq!(
        scheme_from_config_path("scm/mononoke/repos/p4/d7/test_p4-repo"),
        CommitIdentityScheme::P4
    );
    assert_eq!(
        scheme_from_config_path("scm/mononoke/repos/common/x"),
        UNKNOWN
    );
    assert_eq!(scheme_from_config_path("test/repos/x"), UNKNOWN);
    assert_eq!(scheme_from_config_path(""), UNKNOWN);
}

// Every manifest entry is listed, served or not, unless it is disabled; an
// empty manifest yields an empty map.
#[mononoke::test]
fn test_repo_names_from_manifest_lists_every_enabled_entry() {
    let mut manifest = manifest_of(&[
        ("a", git_path("a")),
        ("fbsource", hg_path("fbsource")),
        ("odd", "elsewhere/odd".to_string()),
        ("off", git_path("off")),
    ]);
    manifest.repos[3].enabled = Some(false);
    let names = repo_names_from_manifest(&ServiceManifest::from(manifest));
    assert_eq!(
        names,
        names_of(&[("a", GIT), ("fbsource", HG), ("odd", UNKNOWN)])
    );
    assert!(repo_names_from_manifest(&ServiceManifest::from(manifest_of(&[]))).is_empty());
}

// --- MononokeConfigUpdateReceiver ------------------------------------------

fn storage() -> Arc<StorageConfigs> {
    Arc::new(StorageConfigs {
        storage: HashMap::new(),
    })
}

fn empty_cache() -> Arc<RepoConfigs> {
    Arc::new(RepoConfigs::new(HashMap::new(), CommonConfig::default()))
}

// MononokeConfigs gone (teardown): the map is left as it is, no panic.
#[mononoke::test]
async fn test_receiver_without_configs_leaves_the_map() {
    let map = Arc::new(ArcSwap::from_pointee(names_of(&[("a", GIT)])));
    let receiver = MononokeConfigUpdateReceiver::new(map.clone(), Weak::new());
    receiver
        .apply_update(empty_cache(), storage())
        .await
        .unwrap();
    assert_eq!(**map.load(), names_of(&[("a", GIT)]));
}

const TIER: &str = "scs";
const MANIFEST_PATH: &str = "scm/mononoke/repos/tiers/scs_manifest";
const STORAGE: &str = "test_storage";

fn manifest_json(entries: &[(&str, String)]) -> String {
    let manifest = TierManifest {
        repos: entries.iter().map(|(n, p)| entry(n, p)).collect(),
        common: RawCommonConfig {
            trusted_parties_hipster_tier: Some("tier".to_string()),
            internal_identity: Some(RawAllowlistIdentity {
                identity_type: "SERVICE_IDENTITY".to_string(),
                identity_data: "internal".to_string(),
            }),
            redaction_config: Some(RawRedactionConfig {
                blobstore: STORAGE.to_string(),
                redaction_sets_location: "test/redaction_sets".to_string(),
                ..Default::default()
            }),
            ..Default::default()
        },
        storage: HashMap::from([(
            STORAGE.to_string(),
            RawStorageConfig {
                metadata: RawMetadataConfig::local(RawDbLocal {
                    local_db_path: "/tmp/test_db".to_string(),
                }),
                blobstore: RawBlobstoreConfig::disabled(RawBlobstoreDisabled {}),
                ephemeral_blobstore: None,
                ephemeral_commits: None,
                mutable_blobstore: RawBlobstoreConfig::disabled(RawBlobstoreDisabled {}),
            },
        )]),
        ..Default::default()
    };
    serde_json::to_string(&manifest).unwrap()
}

/// Manifest-mode MononokeConfigs over a TestSource. Every entry is deep-sharded
/// so the watcher subscribes nothing; no spec is readable because none is read.
/// Leaves the store's poller thread sleeping (as the mononoke_configs tests do).
fn manifest_configs(
    entries: &[(&str, String)],
) -> (Arc<MononokeConfigs>, Arc<TestSource>, ConfigStore) {
    let source = Arc::new(TestSource::new());
    source.insert_config(
        MANIFEST_PATH,
        &manifest_json(entries),
        ModificationTime::UnixTimestamp(0),
    );
    let store = ConfigStore::new(source.clone(), Duration::from_secs(3600), None);
    let configs = Arc::new(
        MononokeConfigs::new(TIER, None, &store, tokio::runtime::Handle::current(), None)
            .expect("manifest mode constructs"),
    );
    (configs, source, store)
}

// Manifest source live: the map is exactly the manifest, whatever the cache
// holds. A stale entry drops, a never-cached entry appears, and a second pass
// over the same manifest is stable.
#[mononoke::test]
async fn test_receiver_manifest_source_derives_from_manifest() {
    let (configs, _source, _store) = manifest_configs(&[
        ("a", git_path("a")),
        ("b", git_path("b")),
        ("hg", hg_path("hg")),
    ]);
    let map = Arc::new(ArcSwap::from_pointee(names_of(&[
        ("a", GIT),
        ("gone", GIT),
    ])));
    let receiver = MononokeConfigUpdateReceiver::new(map.clone(), Arc::downgrade(&configs));

    let expected = names_of(&[("a", GIT), ("b", GIT), ("hg", HG)]);
    receiver
        .apply_update(empty_cache(), storage())
        .await
        .unwrap();
    assert_eq!(**map.load(), expected);

    receiver
        .apply_update(empty_cache(), storage())
        .await
        .unwrap();
    assert_eq!(**map.load(), expected, "second pass is stable");
}

// Manifest source live: a per-repo update is not a writer. A served repo
// flipping disabled neither removes it nor adds anything.
#[mononoke::test]
async fn test_receiver_manifest_source_ignores_repo_updates() {
    let (configs, _source, _store) = manifest_configs(&[("a", git_path("a"))]);
    let map = Arc::new(ArcSwap::from_pointee(names_of(&[("a", GIT)])));
    let receiver = MononokeConfigUpdateReceiver::new(map.clone(), Arc::downgrade(&configs));
    let disabled = RepoConfig {
        enabled: false,
        ..Default::default()
    };
    receiver.apply_repo_update("a", &disabled).await.unwrap();
    receiver
        .apply_repo_update("new", &RepoConfig::default())
        .await
        .unwrap();
    assert_eq!(**map.load(), names_of(&[("a", GIT)]));
}

// A manifest change reaches the map through the real handle: a new entry
// appears and a removed one drops on the next pass.
#[mononoke::test]
async fn test_receiver_manifest_change_is_picked_up() {
    let (configs, source, store) = manifest_configs(&[("a", git_path("a")), ("b", git_path("b"))]);
    let map = Arc::new(ArcSwap::from_pointee(HashMap::new()));
    let receiver = MononokeConfigUpdateReceiver::new(map.clone(), Arc::downgrade(&configs));
    receiver
        .apply_update(empty_cache(), storage())
        .await
        .unwrap();
    assert_eq!(**map.load(), names_of(&[("a", GIT), ("b", GIT)]));

    source.insert_config(
        MANIFEST_PATH,
        &manifest_json(&[("a", git_path("a")), ("c", hg_path("c"))]),
        ModificationTime::UnixTimestamp(1),
    );
    // TestSource only reports paths it has been told changed; the real
    // configerator source reports every changed path on its own.
    source.insert_to_refresh(MANIFEST_PATH.to_string());
    store.force_update_configs();
    receiver
        .apply_update(empty_cache(), storage())
        .await
        .unwrap();
    assert_eq!(**map.load(), names_of(&[("a", GIT), ("c", HG)]));
}

// The manager refreshes the map once its receiver is registered, so a manifest
// change it missed while building its repos still reaches the map.
#[mononoke::test]
async fn test_receiver_refresh_reads_the_current_manifest() {
    let (configs, _source, _store) =
        manifest_configs(&[("a", git_path("a")), ("b", git_path("b"))]);
    let map = Arc::new(ArcSwap::from_pointee(names_of(&[("a", GIT)])));
    let receiver = MononokeConfigUpdateReceiver::new(map.clone(), Arc::downgrade(&configs));
    assert_eq!(receiver.refresh(), Some(2));
    assert_eq!(**map.load(), names_of(&[("a", GIT), ("b", GIT)]));
}

/// A repo config whose only interesting field is its lazy loading config.
fn repo_config_with(lazy_loading_config: Option<LazyLoadingConfig>) -> RepoConfig {
    RepoConfig {
        lazy_loading_config,
        ..Default::default()
    }
}

#[mononoke::test]
fn test_no_lazy_loading_config_is_eager() {
    let repo_config = repo_config_with(None);

    assert!(!lazy_for_service(
        None,
        &repo_config,
        Some(ShardedService::MononokeGitServer)
    ));
    assert!(!lazy_for_service(None, &repo_config, None));
}

#[mononoke::test]
fn test_lazy_only_for_the_service_it_names() {
    let repo_config = repo_config_with(Some(LazyLoadingConfig {
        sharded: HashMap::from([(ShardedService::MononokeGitServer, true)]),
        unsharded: false,
    }));

    assert!(lazy_for_service(
        None,
        &repo_config,
        Some(ShardedService::MononokeGitServer)
    ));
    // A service with no entry has no opinion, which is eager rather than
    // inheriting the answer given to another service.
    assert!(!lazy_for_service(
        None,
        &repo_config,
        Some(ShardedService::SourceControlService)
    ));
    assert!(!lazy_for_service(None, &repo_config, None));
}

#[mononoke::test]
fn test_explicit_false_is_eager() {
    let repo_config = repo_config_with(Some(LazyLoadingConfig {
        sharded: HashMap::from([(ShardedService::MononokeGitServer, false)]),
        unsharded: false,
    }));

    assert!(!lazy_for_service(
        None,
        &repo_config,
        Some(ShardedService::MononokeGitServer)
    ));
    assert!(!lazy_for_service(None, &repo_config, None));
}

#[mononoke::test]
fn test_unsharded_is_independent_of_the_sharded_map() {
    let repo_config = repo_config_with(Some(LazyLoadingConfig {
        sharded: HashMap::from([(ShardedService::MononokeGitServer, false)]),
        unsharded: true,
    }));

    // A task with no service identity reads `unsharded` and nothing else, so
    // an eager sharded entry does not hold it back.
    assert!(lazy_for_service(None, &repo_config, None));
    assert!(!lazy_for_service(
        None,
        &repo_config,
        Some(ShardedService::MononokeGitServer)
    ));
}

#[mononoke::test]
fn test_manifest_entry_decides_over_the_config() {
    let repo_config = repo_config_with(Some(LazyLoadingConfig {
        sharded: HashMap::from([(ShardedService::MononokeGitServer, true)]),
        unsharded: false,
    }));

    // A deployment's service view says for every task of the service, with
    // or without ShardManager, whatever the repo's config says.
    assert!(lazy_for_service(Some(true), &repo_config, None));
    assert!(!lazy_for_service(
        Some(false),
        &repo_config,
        Some(ShardedService::MononokeGitServer)
    ));
}

// --- get_or_load_repo: a tier member asked for after startup ---

/// Hands out `42` for any name and counts the asks.
#[derive(Default)]
struct CountingLoader {
    loads: AtomicUsize,
}

impl mononoke_repos::RepoLoader<i32> for CountingLoader {
    fn load(&self, _repo_name: String) -> futures::future::BoxFuture<'static, anyhow::Result<i32>> {
        use futures::FutureExt;
        self.loads.fetch_add(1, Ordering::SeqCst);
        async { Ok(42) }.boxed()
    }
}

fn spec_json(repo_id: i32, name: &str, enabled: bool) -> String {
    let spec = repos::RepoSpec {
        repo_id,
        repo_name: name.to_string(),
        enabled,
        default_commit_identity_scheme: repos::RawCommitIdentityScheme::GIT,
        repo_config: Some(repos::RawRepoConfig {
            storage_config: Some(STORAGE.to_string()),
            ..Default::default()
        }),
        ..Default::default()
    };
    serde_json::to_string(&spec).unwrap()
}

/// Manifest-mode configs over `names` (ids 1..), with specs staged only for
/// `with_specs` (name, enabled), plus a lazy collection over a counting loader.
fn on_demand_fixture(
    names: &[&str],
    with_specs: &[(&str, bool)],
) -> (
    Arc<MononokeRepos<i32>>,
    Arc<CountingLoader>,
    Arc<MononokeConfigs>,
    ConfigStore,
) {
    on_demand_fixture_with_disabled(names, with_specs, &[])
}

/// [`on_demand_fixture`], with the manifest marking `disabled` disabled.
fn on_demand_fixture_with_disabled(
    names: &[&str],
    with_specs: &[(&str, bool)],
    disabled: &[&str],
) -> (
    Arc<MononokeRepos<i32>>,
    Arc<CountingLoader>,
    Arc<MononokeConfigs>,
    ConfigStore,
) {
    let entries: Vec<(&str, String)> = names.iter().map(|n| (*n, git_path(n))).collect();
    let mut manifest: TierManifest = serde_json::from_str(&manifest_json(&entries)).unwrap();
    for (i, entry) in manifest.repos.iter_mut().enumerate() {
        entry.repo_id = i as i32 + 1;
        if disabled.contains(&entry.repo_name.as_str()) {
            entry.enabled = Some(false);
        }
    }
    let source = Arc::new(TestSource::new());
    source.insert_config(
        MANIFEST_PATH,
        &serde_json::to_string(&manifest).unwrap(),
        ModificationTime::UnixTimestamp(0),
    );
    for (name, enabled) in with_specs {
        let repo_id = names.iter().position(|n| n == name).unwrap() as i32 + 1;
        source.insert_config(
            &git_path(name),
            &spec_json(repo_id, name, *enabled),
            ModificationTime::UnixTimestamp(0),
        );
    }
    let store = ConfigStore::new(source, Duration::from_secs(3600), None);
    let configs = Arc::new(
        MononokeConfigs::new(TIER, None, &store, tokio::runtime::Handle::current(), None)
            .expect("manifest mode constructs"),
    );
    let loader = Arc::new(CountingLoader::default());
    let repos = Arc::new(MononokeRepos::new_lazy(loader.clone()));
    (repos, loader, configs, store)
}

#[mononoke::test]
async fn test_get_or_load_repo_builds_an_enabled_member_once() {
    let (repos, loader, configs, _store) = on_demand_fixture(&["a"], &[("a", true)]);
    assert!(repos.get_by_name("a").is_none(), "not loaded at startup");
    let repo = get_or_load_repo_in(&repos, &configs, "a")
        .await
        .unwrap()
        .expect("built on first use");
    assert_eq!(*repo, 42);
    assert_eq!(
        repos.get_by_id(1).as_deref(),
        Some(&42),
        "placeholder carried the manifest id"
    );
    let again = get_or_load_repo_in(&repos, &configs, "a")
        .await
        .unwrap()
        .expect("served");
    assert!(
        Arc::ptr_eq(&repo, &again),
        "the resident repo is returned untouched"
    );
    assert_eq!(loader.loads.load(Ordering::SeqCst), 1, "built once");
}

#[mononoke::test]
async fn test_get_or_load_repo_outside_the_manifest_is_unknown_without_reading_a_spec() {
    let (repos, loader, configs, _store) = on_demand_fixture(&["a"], &[]);
    assert!(
        get_or_load_repo_in(&repos, &configs, "ghost")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        repos.iter_names().next().is_none(),
        "no placeholder was registered"
    );
    assert_eq!(loader.loads.load(Ordering::SeqCst), 0);
}

#[mononoke::test]
async fn test_get_or_load_repo_disabled_member_is_unknown() {
    let (repos, loader, configs, _store) = on_demand_fixture(&["a"], &[("a", false)]);
    assert!(
        get_or_load_repo_in(&repos, &configs, "a")
            .await
            .unwrap()
            .is_none()
    );
    assert!(repos.iter_names().next().is_none());
    assert_eq!(loader.loads.load(Ordering::SeqCst), 0);
}

// The manifest marks the repo disabled and it has no spec, which would be an
// error if the spec were read.
#[mononoke::test]
async fn test_get_or_load_repo_disabled_in_the_manifest_is_unknown_without_reading_a_spec() {
    let (repos, loader, configs, _store) = on_demand_fixture_with_disabled(&["a"], &[], &["a"]);
    assert!(
        get_or_load_repo_in(&repos, &configs, "a")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        repos.iter_names().next().is_none(),
        "no placeholder was registered"
    );
    assert_eq!(loader.loads.load(Ordering::SeqCst), 0);
}

#[mononoke::test]
async fn test_get_or_load_repo_member_without_a_readable_spec_is_an_error() {
    let (repos, loader, configs, _store) = on_demand_fixture(&["a"], &[]);
    let err = match get_or_load_repo_in(&repos, &configs, "a").await {
        Err(e) => e,
        Ok(_) => panic!("in the manifest but its config does not load"),
    };
    assert!(
        format!("{err:#}").contains("loading config for tier repo a"),
        "{err:#}"
    );
    assert!(
        repos.iter_names().next().is_none(),
        "no placeholder for an unreadable member"
    );
    assert_eq!(loader.loads.load(Ordering::SeqCst), 0);
}

#[mononoke::test]
async fn test_get_or_load_repo_filtered_out_member_is_unknown() {
    let (repos, loader, _, store) = on_demand_fixture(&["a"], &[("a", true)]);
    let scope = RepoScope::Matching(Regex::new("^b$").unwrap());
    let configs = MononokeConfigs::new(
        TIER,
        None,
        &store,
        tokio::runtime::Handle::current(),
        Some(scope),
    )
    .expect("manifest mode constructs");
    assert!(
        get_or_load_repo_in(&repos, &configs, "a")
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(loader.loads.load(Ordering::SeqCst), 0);
}

#[mononoke::test]
async fn test_get_or_load_repo_is_a_no_op_without_a_loader() {
    let (_, _, configs, _store) = on_demand_fixture(&["a"], &[("a", true)]);
    let eager: MononokeRepos<i32> = MononokeRepos::new();
    assert!(
        get_or_load_repo_in(&eager, &configs, "a")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        eager.iter_names().next().is_none(),
        "no placeholder without a loader"
    );
}

// --- reconcile and a first-request build ------------------------------------

#[facet::container]
struct ConfigOnlyRepo {
    #[facet]
    repo_config: RepoConfig,
    #[facet]
    common_config: CommonConfig,
}

/// The production first-request loader, holding the repo it built until
/// released, so the slot stays Building.
struct PausedLoader {
    inner: FactoryRepoLoader<ConfigOnlyRepo>,
    built: Arc<Notify>,
    release: Arc<Notify>,
}

impl RepoLoader<ConfigOnlyRepo> for PausedLoader {
    fn load(&self, repo_name: String) -> BoxFuture<'static, Result<ConfigOnlyRepo>> {
        let build = RepoLoader::<ConfigOnlyRepo>::load(&self.inner, repo_name);
        let (built, release) = (self.built.clone(), self.release.clone());
        async move {
            let repo = build.await?;
            built.notify_one();
            release.notified().await;
            Ok(repo)
        }
        .boxed()
    }
}

fn spec_with_acl(acl: &str) -> String {
    let mut spec: repos::RepoSpec = serde_json::from_str(&spec_json(1, "a", true)).unwrap();
    spec.hipster_acl = acl.to_string();
    serde_json::to_string(&spec).unwrap()
}

/// The repos manager's reconcile over a manifest with one repo, `a` (id 1),
/// deep-sharded or shallow, whose spec is at `git_path("a")`.
struct ReconcileFixture<Repo = ConfigOnlyRepo> {
    source: Arc<TestSource>,
    store: ConfigStore,
    repos: Arc<MononokeRepos<Repo>>,
    driver: ReconcileDriver<Repo>,
}

impl<Repo> ReconcileFixture<Repo>
where
    Repo: for<'builder> AsyncBuildable<'builder, RepoFactoryBuilder<'builder>>
        + RepoConfigRef
        + CommonConfigRef
        + Send
        + Sync
        + 'static,
{
    /// Builds repos with the production first-request loader, as `loader` wraps it.
    fn new(
        fb: FacebookInit,
        deep: bool,
        spec: &str,
        loader: impl FnOnce(FactoryRepoLoader<Repo>) -> Arc<dyn RepoLoader<Repo>>,
    ) -> Result<Self> {
        let source = Arc::new(TestSource::new());
        source.insert_config(
            MANIFEST_PATH,
            &manifest_with_a_at(&git_path("a"), deep)?,
            ModificationTime::UnixTimestamp(0),
        );
        source.insert_config(&git_path("a"), spec, ModificationTime::UnixTimestamp(0));
        let store = ConfigStore::new(source.clone(), Duration::from_secs(3600), None);
        let configs = Arc::new(MononokeConfigs::new(
            TIER,
            None,
            &store,
            tokio::runtime::Handle::current(),
            None,
        )?);
        let repo_factory = Arc::new(RepoFactory::new(
            Arc::new(MononokeEnvironment::for_test(fb, &store)),
            configs.clone(),
        ));
        let repos = Arc::new_cyclic(|repos| {
            MononokeRepos::new_lazy(loader(FactoryRepoLoader {
                configs: configs.clone(),
                repo_factory: repo_factory.clone(),
                redaction_disabled: false,
                build_permits: Some(Arc::new(Semaphore::new(1))),
                origin: BuildOrigin::FirstRequest,
                repos: repos.clone(),
            }))
        });
        let driver = ReconcileDriver {
            configs,
            repo_factory,
            repos: repos.clone(),
            redaction_disabled: false,
            managed: ManagedRepos::Manifest,
            reconcile_state: Arc::new(ArcSwap::from_pointee(ReconcileState::default())),
            splay_state: Mutex::new(SplayState::default()),
            spec_hash_cache: Arc::new(Mutex::new(HashMap::new())),
            reconcile_lock: Arc::new(tokio::sync::Mutex::new(())),
            killswitch: None,
            config_changes: Arc::new(AtomicU64::new(0)),
        };
        Ok(Self {
            source,
            store,
            repos,
            driver,
        })
    }

    async fn pass(&self) -> Result<()> {
        with_just_knobs_async(
            JustKnobsInMemory::new(HashMap::from([
                (
                    "scm/mononoke:use_config_reconcile".to_string(),
                    KnobVal::Bool(true),
                ),
                (
                    "scm/mononoke:configs_follow_moved_repo_specs".to_string(),
                    KnobVal::Bool(true),
                ),
            ])),
            self.driver.pass().boxed(),
        )
        .await
    }

    /// Changes a config and propagates it to its handle.
    fn update(&self, path: &str, content: &str, timestamp: u64) {
        self.source
            .insert_config(path, content, ModificationTime::UnixTimestamp(timestamp));
        self.source.insert_to_refresh(path.to_string());
        self.store.force_update_configs();
    }
}

fn manifest_with_a_at(spec_path: &str, deep: bool) -> Result<String> {
    let mut manifest: TierManifest =
        serde_json::from_str(&manifest_json(&[("a", spec_path.to_string())]))?;
    manifest.repos[0].repo_id = 1;
    manifest.repos[0].is_deep_sharded = deep;
    Ok(serde_json::to_string(&manifest)?)
}

/// Reconcile over an assigned repo whose first request builds it while its
/// spec changes (or doesn't, when `change` is false). Returns the config it
/// serves at the end, and whether that is the repo the first request built.
async fn first_request_build_during_a_spec_change(
    fb: FacebookInit,
    deep: bool,
    change: bool,
) -> Result<(RepoConfig, bool)> {
    let built = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let fx = ReconcileFixture::new(fb, deep, &spec_with_acl("old_acl"), |inner| {
        Arc::new(PausedLoader {
            inner,
            built: built.clone(),
            release: release.clone(),
        })
    })?;
    let (repos, driver) = (&fx.repos, &fx.driver);

    // ShardManager assigns the repo, or a request registers it; its first
    // request builds it from the spec as it is then.
    repos.add_lazy_repo("a", 1);
    let first_request = {
        let repos = repos.clone();
        mononoke::spawn_task(async move { repos.get("a").await })
    };
    built.notified().await;
    if change {
        fx.update(&git_path("a"), &spec_with_acl("new_acl"), 1);
    }

    fx.pass().await?;
    assert!(
        repos.get_by_name("a").is_none(),
        "the repo is still building"
    );
    assert!(
        !driver.reconcile_state.load().repos.contains_key("a"),
        "reconcile records no generation for a repo that is building"
    );

    release.notify_one();
    let first = first_request
        .await??
        .expect("the first request gets the repo");
    assert_eq!(
        first.repo_config().hipster_acl.as_deref(),
        Some("old_acl"),
        "built from the old spec"
    );

    fx.pass().await?;
    assert!(
        matches!(
            driver.reconcile_state.load().repos.get("a"),
            Some(RepoState::Loaded { .. })
        ),
        "reconcile records the generation it applied"
    );
    let serving = repos.get_by_name("a").expect("still served");
    fx.pass().await?;
    assert!(
        Arc::ptr_eq(&serving, &repos.get_by_name("a").expect("still served")),
        "a later pass with nothing changed builds nothing"
    );
    Ok((serving.repo_config().clone(), Arc::ptr_eq(&serving, &first)))
}

// A lazily loaded repo whose spec is disabled after it was assigned isn't built
// on its first request.
#[mononoke::fbinit_test]
async fn test_first_request_does_not_build_a_disabled_repo(fb: FacebookInit) -> Result<()> {
    let fx: ReconcileFixture =
        ReconcileFixture::new(fb, true, &spec_json(1, "a", false), |inner| Arc::new(inner))?;
    fx.repos.add_lazy_repo("a", 1);
    let Err(err) = fx.repos.get("a").await else {
        panic!("a disabled repo is not built");
    };
    assert!(format!("{err:#}").contains("Repo a is disabled"), "{err:#}");
    Ok(())
}

// A first request builds an assigned deep-sharded repo from its spec as the
// build starts. Reconcile passes it by while it builds; the first pass after
// that compares the config it serves with the live one and rebuilds it only if
// the spec changed meanwhile, with no further edit or restart.
#[mononoke::fbinit_test]
async fn test_reconcile_applies_a_spec_changed_during_a_first_request_build(
    fb: FacebookInit,
) -> Result<()> {
    let (serving, kept) = first_request_build_during_a_spec_change(fb, true, true).await?;
    assert_eq!(serving.hipster_acl.as_deref(), Some("new_acl"));
    assert!(!kept, "rebuilt");
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_reconcile_keeps_a_first_request_build_whose_spec_is_unchanged(
    fb: FacebookInit,
) -> Result<()> {
    let (serving, kept) = first_request_build_during_a_spec_change(fb, true, false).await?;
    assert_eq!(serving.hipster_acl.as_deref(), Some("old_acl"));
    assert!(kept, "the repo the first request built is kept");
    Ok(())
}

// Reconcile leaves a shallow repo that a request registered to that request,
// without building it, then applies a spec changed during the request's build.
#[mononoke::fbinit_test]
async fn test_reconcile_leaves_a_registered_shallow_repo_to_its_request(
    fb: FacebookInit,
) -> Result<()> {
    let (serving, kept) = first_request_build_during_a_spec_change(fb, false, true).await?;
    assert_eq!(serving.hipster_acl.as_deref(), Some("new_acl"));
    assert!(!kept, "rebuilt");
    Ok(())
}

/// A repo whose build builds its blobstore, so a test can act during the build
/// with `RepoFactory::with_blobstore_override`.
#[facet::container]
struct BlobstoreRepo {
    #[facet]
    repo_config: RepoConfig,
    #[facet]
    common_config: CommonConfig,
    #[facet]
    repo_blobstore: RepoBlobstore,
}

// A request registers an absent shallow repo while reconcile builds it.
// Reconcile installs nothing over the request's slot and records no generation.
#[mononoke::fbinit_test]
async fn test_reconcile_installs_nothing_over_a_shallow_repo_registered_during_its_build(
    fb: FacebookInit,
) -> Result<()> {
    let mut fx: ReconcileFixture<BlobstoreRepo> =
        ReconcileFixture::new(fb, false, &spec_json(1, "a", true), |inner| Arc::new(inner))?;
    let mut repo_factory = RepoFactory::new(
        Arc::new(MononokeEnvironment::for_test(fb, &fx.store)),
        fx.driver.configs.clone(),
    );
    let repos = fx.repos.clone();
    repo_factory.with_blobstore_override(move |blobstore| {
        repos.add_lazy_repo("a", 1);
        blobstore
    });
    fx.driver.repo_factory = Arc::new(repo_factory);
    // So the build reads no redaction sets.
    fx.driver.redaction_disabled = true;

    fx.pass().await?;
    assert!(fx.repos.contains("a"), "the request's slot stays");
    assert!(
        fx.repos.get_by_name("a").is_none(),
        "reconcile installs nothing over the request's slot"
    );
    assert!(
        !fx.driver.reconcile_state.load().repos.contains_key("a"),
        "reconcile records no generation for a repo it did not install"
    );
    Ok(())
}

// --- reconcile and idle repos ------------------------------------------------

// A request builds a lazy repo, then nothing uses it for longer than its idle
// window, over two passes. Returns the repo the request built, held weakly as
// a held repo is never unloaded, and the one serving after those passes.
async fn idle_lazy_repo_after_passes(
    fb: FacebookInit,
    deep: bool,
) -> Result<(Weak<ConfigOnlyRepo>, Option<Arc<ConfigOnlyRepo>>)> {
    let mut manifest: TierManifest =
        serde_json::from_str(&manifest_json(&[("lazy", git_path("lazy"))]))?;
    manifest.repos[0].repo_id = 1;
    manifest.repos[0].is_deep_sharded = deep;
    let source = Arc::new(TestSource::new());
    source.insert_config(
        &git_path("lazy"),
        &spec_json(1, "lazy", true),
        ModificationTime::UnixTimestamp(0),
    );
    source.insert_config(
        MANIFEST_PATH,
        &serde_json::to_string(&manifest)?,
        ModificationTime::UnixTimestamp(0),
    );
    let store = ConfigStore::new(source, Duration::from_secs(3600), None);
    let configs = Arc::new(MononokeConfigs::new(
        TIER,
        None,
        &store,
        tokio::runtime::Handle::current(),
        None,
    )?);
    let repo_factory = Arc::new(RepoFactory::new(
        Arc::new(MononokeEnvironment::for_test(fb, &store)),
        configs.clone(),
    ));
    let repos = Arc::new_cyclic(|repos| {
        MononokeRepos::<ConfigOnlyRepo>::new_lazy(Arc::new(FactoryRepoLoader {
            configs: configs.clone(),
            repo_factory: repo_factory.clone(),
            redaction_disabled: false,
            build_permits: Some(Arc::new(Semaphore::new(1))),
            origin: BuildOrigin::FirstRequest,
            repos: repos.clone(),
        }))
    });
    let driver = ReconcileDriver {
        configs,
        repo_factory,
        repos: repos.clone(),
        redaction_disabled: false,
        managed: ManagedRepos::Manifest,
        reconcile_state: Arc::new(ArcSwap::from_pointee(ReconcileState::default())),
        splay_state: Mutex::new(SplayState::default()),
        spec_hash_cache: Arc::new(Mutex::new(HashMap::new())),
        reconcile_lock: Arc::new(tokio::sync::Mutex::new(())),
        killswitch: None,
        config_changes: Arc::new(AtomicU64::new(0)),
    };
    let pass = |window: i64| {
        with_just_knobs_async(
            JustKnobsInMemory::new(HashMap::from([
                (
                    "scm/mononoke:use_config_reconcile".to_string(),
                    KnobVal::Bool(true),
                ),
                (
                    "scm/mononoke:lazy_repo_idle_unload_secs".to_string(),
                    KnobVal::Int(window),
                ),
            ])),
            driver.pass().boxed(),
        )
    };
    let built = || repos.iter_loaded_names().any(|name| name == "lazy");

    repos.add_lazy_repo("lazy", 1);
    let requested = Arc::downgrade(&repos.get("lazy").await?.expect("built on request"));
    // Reconcile compares the repo with its config without using it (`peek_by_name`).
    pass(0).await?;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    pass(0).await?;
    assert!(built(), "a 0 idle window never unloads");

    pass(1).await?;
    pass(1).await?;
    Ok((requested, repos.get_by_name("lazy")))
}

#[mononoke::fbinit_test]
async fn test_reconcile_unloads_idle_deep_sharded_repos(fb: FacebookInit) -> Result<()> {
    let (_, serving) = idle_lazy_repo_after_passes(fb, true).await?;
    assert!(
        serving.is_none(),
        "the idle repo is unloaded, and the next pass does not build it again"
    );
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_reconcile_keeps_idle_shallow_repos_built(fb: FacebookInit) -> Result<()> {
    let (requested, serving) = idle_lazy_repo_after_passes(fb, false).await?;
    let serving = serving.expect("the idle shallow repo stays built");
    assert!(
        Weak::ptr_eq(&requested, &Arc::downgrade(&serving)),
        "the repo the request built still serves, so no pass rebuilt it"
    );
    Ok(())
}

// A pass follows a moved spec before it plans, so a repo whose spec moved to a
// path with other content is rebuilt from the new spec in that pass.
#[mononoke::fbinit_test]
async fn test_reconcile_rebuilds_a_repo_whose_spec_moved(fb: FacebookInit) -> Result<()> {
    let fx: ReconcileFixture =
        ReconcileFixture::new(fb, true, &spec_with_acl("old_acl"), |inner| Arc::new(inner))?;
    fx.repos.add_lazy_repo("a", 1);
    let first = fx.repos.get("a").await?.expect("the repo is served");
    fx.pass().await?;

    let moved_path = git_path("moved_a");
    fx.update(&moved_path, &spec_with_acl("new_acl"), 1);
    fx.update(MANIFEST_PATH, &manifest_with_a_at(&moved_path, true)?, 1);
    fx.pass().await?;

    let serving = fx.repos.get_by_name("a").expect("still served");
    assert_eq!(
        serving.repo_config().hipster_acl.as_deref(),
        Some("new_acl")
    );
    assert!(!Arc::ptr_eq(&serving, &first), "rebuilt");
    Ok(())
}

// While a manager's killswitch is on, its passes apply nothing; switching it
// off applies what changed meanwhile, without a restart.
#[mononoke::fbinit_test]
async fn test_reconcile_applies_nothing_while_its_killswitch_is_on(fb: FacebookInit) -> Result<()> {
    let mut fx: ReconcileFixture =
        ReconcileFixture::new(fb, true, &spec_with_acl("old_acl"), |inner| Arc::new(inner))?;
    fx.driver.killswitch = reconcile_killswitch(Some(&ShardedService::LargeFilesService));
    let pass = |killed: bool| {
        with_just_knobs_async(
            JustKnobsInMemory::new(HashMap::from([(
                LFS_RECONCILE_KILLSWITCH_KNOB.to_string(),
                KnobVal::Bool(killed),
            )])),
            fx.driver.pass().boxed(),
        )
    };
    fx.repos.add_lazy_repo("a", 1);
    let first = fx.repos.get("a").await?.expect("the repo is served");
    pass(false).await?;

    fx.update(&git_path("a"), &spec_with_acl("new_acl"), 1);
    pass(true).await?;
    let serving = fx.repos.get_by_name("a").expect("still served");
    assert!(
        Arc::ptr_eq(&serving, &first),
        "not rebuilt while the killswitch is on"
    );

    pass(false).await?;
    let serving = fx.repos.get_by_name("a").expect("still served");
    assert_eq!(
        serving.repo_config().hipster_acl.as_deref(),
        Some("new_acl"),
        "rebuilt once it is off"
    );
    assert_eq!(
        reconcile_killswitch(Some(&ShardedService::SourceControlService)),
        None,
        "services without a killswitch always reconcile"
    );
    Ok(())
}

// Reconcile doesn't rebuild a repo from a spec edited to another repo id: the
// repo it serves stays.
#[mononoke::fbinit_test]
async fn test_reconcile_keeps_a_repo_whose_spec_takes_another_id(fb: FacebookInit) -> Result<()> {
    let fx: ReconcileFixture =
        ReconcileFixture::new(fb, true, &spec_with_acl("old_acl"), |inner| Arc::new(inner))?;
    fx.repos.add_lazy_repo("a", 1);
    let first = fx.repos.get("a").await?.expect("the repo is served");
    fx.pass().await?;

    fx.update(&git_path("a"), &spec_json(2, "a", true), 1);
    fx.pass().await?;

    let serving = fx.repos.get_by_name("a").expect("still served");
    assert!(Arc::ptr_eq(&serving, &first), "not rebuilt");
    assert_eq!(serving.repo_config().repoid.id(), 1);
    Ok(())
}

// Reconcile builds only the repos a manager serves: those of the manifest,
// which lists none that `--filter-repos` excludes, or those it was opened for.
#[mononoke::test]
async fn test_reconcile_manifest_is_limited_to_the_served_repos() {
    let source = Arc::new(TestSource::new());
    // Shallow entries: the job would build them all if reconcile saw them.
    let mut manifest: serde_json::Value = serde_json::from_str(&manifest_json(&[
        ("served", git_path("served")),
        ("other", git_path("other")),
    ]))
    .unwrap();
    for entry in manifest["repos"].as_array_mut().unwrap() {
        entry["is_deep_sharded"] = serde_json::Value::Bool(false);
    }
    source.insert_config(
        MANIFEST_PATH,
        &manifest.to_string(),
        ModificationTime::UnixTimestamp(0),
    );
    let store = ConfigStore::new(source, Duration::from_secs(3600), None);
    let configs = Arc::new(
        MononokeConfigs::new(
            TIER,
            None,
            &store,
            tokio::runtime::Handle::current(),
            Some(RepoScope::Matching(Regex::new("^served$").unwrap())),
        )
        .expect("manifest mode constructs"),
    );
    let config = ReconcileConfigSource {
        configs,
        tier: "tier".to_string(),
        shared: Arc::new(SharedInputs::new(
            SharedGenerations::new(&HashMap::new(), None).expect("no shared configs to hash"),
            CommonConfig::default(),
        )),
        managed: ManagedRepos::Manifest,
        spec_hash_cache: Arc::new(Mutex::new(HashMap::new())),
    };
    let entries: Vec<(String, bool)> = config
        .manifest()
        .into_iter()
        .map(|e| (e.name, e.is_deep_sharded))
        .collect();
    assert_eq!(entries, vec![("served".to_string(), false)]);

    // A manager opened for named repos builds and drops those alone; it keeps
    // any other repo it loaded up to date like a deep-sharded one.
    let configs = Arc::new(
        MononokeConfigs::new(TIER, None, &store, tokio::runtime::Handle::current(), None)
            .expect("manifest mode constructs"),
    );
    let config = ReconcileConfigSource {
        configs,
        tier: "tier".to_string(),
        shared: Arc::new(SharedInputs::new(
            SharedGenerations::new(&HashMap::new(), None).expect("no shared configs to hash"),
            CommonConfig::default(),
        )),
        managed: ManagedRepos::Named(Arc::new(HashSet::from(["other".to_string()]))),
        spec_hash_cache: Arc::new(Mutex::new(HashMap::new())),
    };
    let mut entries: Vec<(String, bool)> = config
        .manifest()
        .into_iter()
        .map(|e| (e.name, e.is_deep_sharded))
        .collect();
    entries.sort();
    assert_eq!(
        entries,
        vec![("other".to_string(), false), ("served".to_string(), true)]
    );
}

// --- reload ----------------------------------------------------------------

#[mononoke::test]
async fn test_reload_passes_until_no_change_arrives_during_one() -> Result<()> {
    let passes = AtomicUsize::new(0);
    reload_passes(|| {
        let pass = passes.fetch_add(1, Ordering::SeqCst);
        async move {
            Ok(ReloadPass {
                changed: pass < 2,
                next_due: None,
                rejected: None,
            })
        }
    })
    .await?;
    assert_eq!(
        passes.load(Ordering::SeqCst),
        3,
        "a change arrived during the first two passes, and none during the third"
    );
    Ok(())
}

#[mononoke::test]
async fn test_reload_passes_waits_for_a_splayed_rebuild() -> Result<()> {
    tokio::time::pause();
    let start = tokio::time::Instant::now();
    let due = std::time::Instant::now() + Duration::from_secs(600);
    let passes = AtomicUsize::new(0);
    reload_passes(|| {
        let pass = passes.fetch_add(1, Ordering::SeqCst);
        async move {
            Ok(ReloadPass {
                changed: false,
                next_due: (pass == 0).then_some(due),
                rejected: None,
            })
        }
    })
    .await?;
    assert_eq!(
        passes.load(Ordering::SeqCst),
        2,
        "a pass ran once it was due"
    );
    assert!(
        start.elapsed() >= Duration::from_secs(600),
        "the reload waited for the splayed rebuild"
    );
    Ok(())
}

#[mononoke::test]
async fn test_reload_passes_keeps_a_rejection_from_an_earlier_pass() -> Result<()> {
    let passes = AtomicUsize::new(0);
    let rejected = reload_passes(|| {
        let pass = passes.fetch_add(1, Ordering::SeqCst);
        async move {
            Ok(ReloadPass {
                changed: pass == 0,
                next_due: None,
                rejected: (pass == 0).then(|| anyhow::anyhow!("rejected once")),
            })
        }
    })
    .await?;
    assert_eq!(
        rejected.map(|e| format!("{e:#}")).as_deref(),
        Some("rejected once"),
        "the first pass's rejection is reported though the last pass had none"
    );
    Ok(())
}

#[mononoke::test]
async fn test_reload_passes_keeps_earlier_rejections_when_a_pass_fails() {
    let passes = AtomicUsize::new(0);
    let error = reload_passes(|| {
        let pass = passes.fetch_add(1, Ordering::SeqCst);
        async move {
            match pass {
                0 => Ok(ReloadPass {
                    changed: true,
                    next_due: None,
                    rejected: Some(anyhow::anyhow!("rejected once")),
                }),
                _ => Err(anyhow::anyhow!("no manifest")),
            }
        }
    })
    .await
    .expect_err("the second pass fails");
    let message = format!("{error:#}");
    assert!(message.contains("no manifest"), "{message}");
    assert!(
        message.contains("rejected once"),
        "the first pass's rejection is kept: {message}"
    );
}

#[mononoke::test]
async fn test_reload_passes_stops_at_a_failed_pass() {
    let result = reload_passes(|| async { Err(anyhow::anyhow!("no manifest")) }).await;
    assert!(result.is_err());
}

#[mononoke::test]
async fn test_reconcile_trigger_counts_changes() -> Result<()> {
    let changes = Arc::new(AtomicU64::new(0));
    let trigger = ReconcileTrigger {
        notify: Arc::new(Notify::new()),
        changes: changes.clone(),
    };
    trigger.apply_update(empty_cache(), storage()).await?;
    trigger
        .apply_repo_update("some_repo", &RepoConfig::default())
        .await?;
    assert_eq!(changes.load(Ordering::SeqCst), 2);
    Ok(())
}

/// A spec for repo `name` (id `repo_id`) with `acl` as its ACL, on `storage`.
fn spec_on(repo_id: i32, name: &str, acl: &str, storage: &str) -> String {
    let mut spec: repos::RepoSpec = serde_json::from_str(&spec_json(repo_id, name, true)).unwrap();
    spec.hipster_acl = acl.to_string();
    spec.repo_config = Some(repos::RawRepoConfig {
        storage_config: Some(storage.to_string()),
        ..Default::default()
    });
    serde_json::to_string(&spec).unwrap()
}

/// The repos manager's reconcile over a manifest of shallow repos with these
/// specs (ids 1.. in order), plus `lazy`, deep-sharded so it builds only on
/// request. The store is polled hourly, so only a reload reads an edit.
struct ReloadFixture {
    source: Arc<TestSource>,
    repos: Arc<MononokeRepos<ConfigOnlyRepo>>,
    driver: ReconcileDriver<ConfigOnlyRepo>,
}

impl ReloadFixture {
    fn new(fb: FacebookInit, specs: &[(&str, String)]) -> Result<Self> {
        let mut entries: Vec<(&str, String)> = specs
            .iter()
            .map(|(name, _)| (*name, git_path(name)))
            .collect();
        entries.push(("lazy", git_path("lazy")));
        let mut manifest: TierManifest = serde_json::from_str(&manifest_json(&entries))?;
        for (i, entry) in manifest.repos.iter_mut().enumerate() {
            entry.repo_id = i as i32 + 1;
            entry.is_deep_sharded = entry.repo_name == "lazy";
        }
        let source = Arc::new(TestSource::new());
        source.insert_config(
            MANIFEST_PATH,
            &serde_json::to_string(&manifest)?,
            ModificationTime::UnixTimestamp(0),
        );
        for (name, spec) in specs {
            source.insert_config(&git_path(name), spec, ModificationTime::UnixTimestamp(0));
        }
        source.insert_config(
            &git_path("lazy"),
            &spec_json(specs.len() as i32 + 1, "lazy", true),
            ModificationTime::UnixTimestamp(0),
        );
        let store = ConfigStore::new(source.clone(), Duration::from_secs(3600), None);
        let configs = Arc::new(MononokeConfigs::new(
            TIER,
            None,
            &store,
            tokio::runtime::Handle::current(),
            None,
        )?);
        let repo_factory = Arc::new(RepoFactory::new(
            Arc::new(MononokeEnvironment::for_test(fb, &store)),
            configs.clone(),
        ));
        let repos = Arc::new_cyclic(|repos| {
            MononokeRepos::new_lazy(Arc::new(FactoryRepoLoader {
                configs: configs.clone(),
                repo_factory: repo_factory.clone(),
                redaction_disabled: false,
                build_permits: Some(Arc::new(Semaphore::new(1))),
                origin: BuildOrigin::FirstRequest,
                repos: repos.clone(),
            }))
        });
        repos.add_lazy_repo("lazy", specs.len() as i32 + 1);
        let changes = Arc::new(AtomicU64::new(0));
        configs.register_for_update(Arc::new(ReconcileTrigger {
            notify: Arc::new(Notify::new()),
            changes: changes.clone(),
        }));
        let driver = ReconcileDriver {
            configs,
            repo_factory,
            repos: repos.clone(),
            redaction_disabled: false,
            managed: ManagedRepos::Manifest,
            reconcile_state: Arc::new(ArcSwap::from_pointee(ReconcileState::default())),
            splay_state: Mutex::new(SplayState::default()),
            spec_hash_cache: Arc::new(Mutex::new(HashMap::new())),
            reconcile_lock: Arc::new(tokio::sync::Mutex::new(())),
            config_changes: changes,
            killswitch: None,
        };
        Ok(Self {
            source,
            repos,
            driver,
        })
    }

    /// Edits a config without telling the store, as a write the poller has
    /// not seen yet.
    fn edit(&self, path: &str, content: &str, timestamp: u64) {
        self.source
            .insert_config(path, content, ModificationTime::UnixTimestamp(timestamp));
        self.source.insert_to_refresh(path.to_string());
    }

    fn acl(&self, name: &str) -> Option<String> {
        self.repos
            .get_by_name(name)
            .and_then(|repo| repo.repo_config().hipster_acl.clone())
    }
}

/// The reported state of each repo, and the reported repos.
fn repo_states(state: &serde_json::Value) -> HashMap<String, String> {
    state["repos"]
        .as_object()
        .expect("the state lists the repos")
        .iter()
        .map(|(name, repo)| {
            (
                name.clone(),
                repo["state"].as_str().unwrap_or("").to_string(),
            )
        })
        .collect()
}

#[mononoke::fbinit_test]
async fn test_reload_builds_and_reports_the_repos(fb: FacebookInit) -> Result<()> {
    let fx = ReloadFixture::new(
        fb,
        &[
            ("a", spec_on(1, "a", "acl_1", STORAGE)),
            ("off", spec_json(2, "off", false)),
        ],
    )?;
    let state = fx.driver.reload().await.expect("nothing failed");
    assert_eq!(
        repo_states(&state),
        HashMap::from([
            ("a".to_string(), "built".to_string()),
            ("off".to_string(), "disabled".to_string()),
            ("lazy".to_string(), "not_built".to_string()),
        ]),
        "a repo built only on request stays unbuilt: {state}"
    );
    let a = &state["repos"]["a"];
    assert_eq!(a["spec_hash"].as_str().map(str::len), Some(16), "{a}");
    assert_eq!(a["shared_gen"].as_str().map(str::len), Some(16), "{a}");
    assert!(a.get("error").is_none(), "{a}");
    assert!(state["repos"]["lazy"].get("spec_hash").is_none());
    assert_eq!(fx.acl("a").as_deref(), Some("acl_1"));

    // An edit the poller has not read yet is applied by the next reload.
    fx.edit(&git_path("a"), &spec_on(1, "a", "acl_2", STORAGE), 1);
    let edited = fx.driver.reload().await.expect("nothing failed");
    assert_eq!(fx.acl("a").as_deref(), Some("acl_2"));
    assert_ne!(
        edited["repos"]["a"]["spec_hash"], a["spec_hash"],
        "the spec hash follows the edit"
    );
    assert_eq!(
        edited["repos"]["a"]["shared_gen"], a["shared_gen"],
        "the shared configs did not change"
    );
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_reload_reports_a_failed_build(fb: FacebookInit) -> Result<()> {
    let fx = ReloadFixture::new(
        fb,
        &[
            ("a", spec_on(1, "a", "acl_1", STORAGE)),
            ("broken", spec_on(2, "broken", "acl_1", "missing_storage")),
        ],
    )?;
    let Err(ReloadError { error, state }) = fx.driver.reload().await else {
        panic!("a repo that does not build fails the reload");
    };
    assert_eq!(format!("{error:#}"), "Repos failed to build: broken");
    let state = state.expect("a failed reload still reports the repos");
    assert_eq!(
        repo_states(&state)["a"],
        "built",
        "the others are built: {state}"
    );
    let broken = &state["repos"]["broken"];
    assert_eq!(broken["state"], "failed");
    assert!(
        broken["error"]
            .as_str()
            .is_some_and(|error| error.contains("missing_storage")),
        "the error says why: {broken}"
    );
    assert!(
        broken.get("spec_hash").is_none(),
        "it never built, so it serves no generation: {broken}"
    );

    // Fixing the spec reloads it.
    fx.edit(
        &git_path("broken"),
        &spec_on(2, "broken", "acl_1", STORAGE),
        1,
    );
    let fixed = fx.driver.reload().await.expect("nothing failed");
    assert_eq!(repo_states(&fixed)["broken"], "built");
    Ok(())
}

// While the killswitch is on, a reload fails rather than report repos it
// did not reconcile.
#[mononoke::fbinit_test]
async fn test_reload_fails_while_the_killswitch_is_on(fb: FacebookInit) -> Result<()> {
    let mut fx = ReloadFixture::new(fb, &[("a", spec_on(1, "a", "acl_1", STORAGE))])?;
    fx.driver.killswitch = reconcile_killswitch(Some(&ShardedService::LargeFilesService));
    let reload = |killed: bool| {
        with_just_knobs_async(
            JustKnobsInMemory::new(HashMap::from([(
                LFS_RECONCILE_KILLSWITCH_KNOB.to_string(),
                KnobVal::Bool(killed),
            )])),
            fx.driver.reload().boxed(),
        )
    };
    let Err(ReloadError { error, state }) = reload(true).await else {
        panic!("a reload fails while the killswitch is on");
    };
    assert_eq!(
        format!("{error:#}"),
        "Repo config reloading is switched off by scm/mononoke:lfs_server_disable_config_reconcile"
    );
    assert!(state.is_none(), "it reports no repos");
    assert_eq!(fx.acl("a"), None, "nothing was built");

    let state = reload(false).await.expect("nothing failed");
    assert_eq!(repo_states(&state)["a"], "built");
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_reload_waits_for_a_running_pass(fb: FacebookInit) -> Result<()> {
    let fx = ReloadFixture::new(fb, &[("a", spec_on(1, "a", "acl_1", STORAGE))])?;
    let running = fx.driver.reconcile_lock.lock().await;
    let reload = fx.driver.reload();
    futures::pin_mut!(reload);
    assert!(
        tokio::time::timeout(Duration::from_millis(500), &mut reload)
            .await
            .is_err(),
        "the reload waits while a pass runs"
    );
    assert!(fx.repos.get_by_name("a").is_none(), "nothing was built yet");
    drop(running);
    let state = reload.await.expect("nothing failed");
    assert_eq!(repo_states(&state)["a"], "built");
    Ok(())
}

#[mononoke::test]
fn test_repo_reports_name_their_state_in_snake_case() {
    let generation = GenerationReport {
        spec_hash: "00000000000000aa".to_owned(),
        shared_gen: "00000000000000bb".to_owned(),
    };
    assert_eq!(
        serde_json::to_value([
            RepoReport::Built {
                generation: Some(generation),
            },
            RepoReport::Disabled,
            RepoReport::Failed {
                serving: None,
                error: "no storage".to_owned(),
            },
            RepoReport::NotBuilt,
        ])
        .unwrap(),
        serde_json::json!([
            {"state": "built", "spec_hash": "00000000000000aa", "shared_gen": "00000000000000bb"},
            {"state": "disabled"},
            {"state": "failed", "error": "no storage"},
            {"state": "not_built"},
        ])
    );
}

#[mononoke::test]
async fn test_reload_passes_waits_out_many_splayed_rebuilds() -> Result<()> {
    tokio::time::pause();
    let passes = AtomicUsize::new(0);
    reload_passes(|| {
        let pass = passes.fetch_add(1, Ordering::SeqCst);
        async move {
            Ok(ReloadPass {
                changed: false,
                next_due: (pass < 30).then(|| std::time::Instant::now() + Duration::from_secs(1)),
                rejected: None,
            })
        }
    })
    .await?;
    assert_eq!(
        passes.load(Ordering::SeqCst),
        31,
        "waiting for splayed rebuilds does not count as configs changing"
    );
    Ok(())
}

#[mononoke::test]
async fn test_reload_passes_gives_up_while_configs_keep_changing() {
    let result = reload_passes(|| async {
        Ok(ReloadPass {
            changed: true,
            next_due: None,
            rejected: None,
        })
    })
    .await;
    let error = result.expect_err("a reload does not run forever");
    assert!(format!("{error:#}").contains("kept changing"), "{error:#}");
}

// --- build_within ----------------------------------------------------------

#[mononoke::test]
async fn test_build_within_returns_the_build() {
    let result = build_within("repo", Duration::from_secs(60), async { anyhow::Ok(42) }).await;
    assert_eq!(
        result.expect("the build succeeds"),
        42,
        "a build that finishes in time returns its result",
    );
}

#[mononoke::test]
async fn test_build_within_gives_up_on_a_stuck_build() {
    tokio::time::pause();
    let never = Notify::new();
    let result = build_within("repo", Duration::from_secs(60), async {
        never.notified().await;
        anyhow::Ok(())
    })
    .await;
    let err = result.expect_err("a build that never finishes must time out");
    assert!(
        err.to_string()
            .contains("building repo took longer than 60s"),
        "the error names the repo and the timeout: {err}",
    );
}

#[mononoke::test]
async fn test_poll_traced_shows_where_a_future_waits() {
    let never = Notify::new();
    let mut fut = std::pin::pin!(async { never.notified().await });
    // As in `build_within`, the future has started waiting before it is traced.
    assert!(
        futures::poll!(fut.as_mut()).is_pending(),
        "the future waits"
    );
    let (poll, waiting_at) = poll_traced(fut.as_mut()).await;
    assert!(poll.is_pending(), "the future is still waiting");
    if cfg!(all(
        fbcode_build,
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    )) {
        assert!(
            waiting_at.contains("notify"),
            "the trace names the Notify the future waits on:\n{waiting_at}",
        );
    }
}

// Reconcile rebuilds a repo whose build never finishes.
#[mononoke::test]
async fn test_a_rebuild_that_times_out_installs_nothing() {
    tokio::time::pause();
    let repos: MononokeRepos<i32> = MononokeRepos::new();
    repos.add("a", 1, 100);
    let serving = repos.get_by_name("a").expect("a is built");
    let never = Notify::new();
    let build = build_within("a", Duration::from_secs(60), async {
        never.notified().await;
        anyhow::Ok(200)
    });

    let err = repos
        .rebuild_if_present("a", &serving, build)
        .await
        .expect_err("a build that never finishes times out");
    assert!(
        err.to_string().contains("building a took longer than 60s"),
        "the rebuild fails with the timeout, so reconcile retries it: {err}"
    );
    assert!(
        Arc::ptr_eq(&repos.get_by_name("a").expect("a is still built"), &serving),
        "a rebuild that times out installs nothing"
    );
}

/// A manager over the fixture's repos, as servers reach it, for `add_repo`,
/// with one assignment build permit. Returns the fixture's store too, which
/// must outlive the manager's configs, and its config source.
fn manager_of(
    fx: ReconcileFixture,
) -> (
    MononokeReposManager<ConfigOnlyRepo>,
    ConfigStore,
    Arc<TestSource>,
) {
    let assigned = Arc::downgrade(&fx.repos);
    let manager = MononokeReposManager {
        repos: fx.repos,
        configs: fx.driver.configs.clone(),
        redaction_disabled: false,
        assignment_loader: Arc::new(FactoryRepoLoader {
            configs: fx.driver.configs.clone(),
            repo_factory: fx.driver.repo_factory.clone(),
            redaction_disabled: false,
            build_permits: Some(Arc::new(Semaphore::new(1))),
            origin: BuildOrigin::Assignment,
            repos: assigned,
        }),
        repo_names_in_tier: Arc::new(ArcSwap::from_pointee(HashMap::new())),
        reconcile_driver: Arc::new(fx.driver),
        reconcile_loop_handle: None,
        config_reload: None,
    };
    (manager, fx.store, fx.source)
}

/// Fails the test rather than hanging it if `future` never finishes.
async fn bounded<F: Future>(future: F) -> F::Output {
    tokio::time::timeout(Duration::from_secs(60), future)
        .await
        .expect("timed out")
}

/// Lets spawned tasks run until `reached` holds: the point a test waits for.
async fn wait_until(reached: impl Fn() -> bool) {
    bounded(async {
        while !reached() {
            tokio::task::yield_now().await;
        }
    })
    .await
}

// ShardManager assigns a repo whose spec was disabled since it was listed.
#[mononoke::fbinit_test]
async fn test_a_failed_add_and_its_subscription(fb: FacebookInit) -> Result<()> {
    let fx: ReconcileFixture =
        ReconcileFixture::new(fb, true, &spec_json(1, "a", false), |inner| Arc::new(inner))?;
    let configs = fx.driver.configs.clone();
    let (manager, _store, _source) = manager_of(fx);

    assert!(
        manager.add_repo("a").await.is_err(),
        "a disabled repo is not added"
    );
    assert_eq!(manager.repos().iter_names().count(), 0);
    assert!(
        configs.live_repo_spec("a").is_none(),
        "the failed add ends the spec subscription it took"
    );
    Ok(())
}

// ShardManager drops a repo, and assigns it here again after the drop removed
// the repo but before it ended the repo's subscription.
#[mononoke::fbinit_test]
async fn test_a_remove_racing_an_add(fb: FacebookInit) -> Result<()> {
    let fx: ReconcileFixture =
        ReconcileFixture::new(fb, true, &spec_json(1, "a", true), |inner| Arc::new(inner))?;
    let configs = fx.driver.configs.clone();
    let (manager, _store, _source) = manager_of(fx);
    manager.add_repo("a").await?;

    // `remove_repo` in two halves, with the add in between.
    manager.repos().remove("a");
    manager.add_repo("a").await?;
    unsubscribe_if_absent(manager.repos(), &manager.configs, "a");
    assert!(manager.repos().get_by_name("a").is_some());
    assert!(
        configs.live_repo_spec("a").is_some(),
        "the repo added again keeps its subscription"
    );
    Ok(())
}

// The repo is removed while its build runs, before the build's config read:
// the removal ends the repo's subscription but not the build, which then reads
// the config of a repo that is absent.
#[mononoke::fbinit_test]
async fn test_a_build_that_ends_with_its_repo_absent(fb: FacebookInit) -> Result<()> {
    let fx: ReconcileFixture =
        ReconcileFixture::new(fb, true, &spec_json(1, "a", true), |inner| Arc::new(inner))?;
    let loader = FactoryRepoLoader {
        configs: fx.driver.configs.clone(),
        repo_factory: fx.driver.repo_factory.clone(),
        redaction_disabled: false,
        build_permits: Some(Arc::new(Semaphore::new(1))),
        origin: BuildOrigin::FirstRequest,
        repos: Arc::downgrade(&fx.repos),
    };

    RepoLoader::<ConfigOnlyRepo>::load(&loader, "a".to_string()).await?;
    assert!(!fx.repos.contains("a"));
    assert!(
        fx.driver.configs.live_repo_spec("a").is_none(),
        "the build ends the subscription it took"
    );
    Ok(())
}

// --- add_repo: a repo ShardManager assigns eagerly -------------------------

// ShardManager assigns a repo eagerly while a first request is building it.
#[mononoke::fbinit_test]
async fn test_add_repo_during_a_first_request_build(fb: FacebookInit) -> Result<()> {
    let built = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let fx = ReconcileFixture::new(fb, true, &spec_json(1, "a", true), |inner| {
        Arc::new(PausedLoader {
            inner,
            built: built.clone(),
            release: release.clone(),
        })
    })?;
    let (manager, _store, _source) = manager_of(fx);
    let manager = Arc::new(manager);
    let repos = manager.repos().clone();

    repos.add_lazy_repo("a", 1);
    let first_request = {
        let repos = repos.clone();
        mononoke::spawn_task(async move { repos.get("a").await })
    };
    built.notified().await;
    let add = {
        let manager = manager.clone();
        mononoke::spawn_task(async move { manager.add_repo("a").await })
    };
    release.notify_one();

    let first = first_request
        .await??
        .expect("the first request gets the repo");
    let added = add.await??;
    assert!(
        Arc::ptr_eq(&first, &added),
        "add_repo shares the build in flight"
    );
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_add_repo_of_a_built_repo(fb: FacebookInit) -> Result<()> {
    let fx: ReconcileFixture =
        ReconcileFixture::new(fb, true, &spec_json(1, "a", true), |inner| Arc::new(inner))?;
    let (manager, _store, _source) = manager_of(fx);

    let first = manager.add_repo("a").await?;
    let second = manager.add_repo("a").await?;
    assert!(
        Arc::ptr_eq(&first, &second),
        "add_repo returns a built repo rather than building it again"
    );
    Ok(())
}

// A repo registered lazily, then assigned eagerly, stays built however long
// it is idle.
#[mononoke::fbinit_test]
async fn test_add_repo_keeps_a_lazy_repo_built(fb: FacebookInit) -> Result<()> {
    let fx: ReconcileFixture =
        ReconcileFixture::new(fb, true, &spec_json(1, "a", true), |inner| Arc::new(inner))?;
    let (manager, _store, _source) = manager_of(fx);
    let repos = manager.repos().clone();

    repos.add_lazy_repo("a", 1);
    drop(manager.add_repo("a").await?);

    let window = Duration::from_secs(1);
    assert!(
        !repos.unload_if_idle("a", window, Instant::now() + window),
        "an eagerly assigned repo is never unloaded"
    );
    assert!(repos.get_by_name("a").is_some());
    Ok(())
}

// Two assignments of one repo at once, such as ShardManager's and the Git
// server's rescue.
#[mononoke::fbinit_test]
async fn test_concurrent_add_repo_of_one_repo(fb: FacebookInit) -> Result<()> {
    let fx: ReconcileFixture =
        ReconcileFixture::new(fb, true, &spec_json(1, "a", true), |inner| Arc::new(inner))?;
    let (manager, _store, _source) = manager_of(fx);

    let (first, second) =
        futures::future::try_join(manager.add_repo("a"), manager.add_repo("a")).await?;
    assert!(
        Arc::ptr_eq(&first, &second),
        "concurrent adds share one build"
    );
    Ok(())
}

// Every build permit the manager has is taken, as in a burst of assignments.
#[mononoke::fbinit_test]
async fn test_add_repo_when_every_build_permit_is_taken(fb: FacebookInit) -> Result<()> {
    let mut build_permits = None;
    let fx = ReconcileFixture::new(fb, true, &spec_json(1, "a", true), |inner| {
        build_permits = inner.build_permits.clone();
        Arc::new(inner)
    })?;
    let (manager, _store, _source) = manager_of(fx);
    let manager = Arc::new(manager);
    let taken = (
        build_permits
            .expect("the fixture built a loader")
            .acquire_owned()
            .await?,
        manager
            .assignment_loader
            .build_permits
            .clone()
            .expect("assignments take permits")
            .acquire_owned()
            .await?,
    );

    let add = {
        let manager = manager.clone();
        mononoke::spawn_task(async move { manager.add_repo("a").await })
    };
    // The add registers the repo, and its build waits for a permit.
    wait_until(|| manager.repos().contains("a")).await;
    assert!(
        manager.repos().get_by_name("a").is_none(),
        "the build waits for an assignment permit"
    );

    drop(taken);
    add.await??;
    assert!(manager.repos().get_by_name("a").is_some());
    Ok(())
}

// A burst of first requests holds every first-request permit.
#[mononoke::fbinit_test]
async fn test_add_repo_does_not_wait_for_first_request_permits(fb: FacebookInit) -> Result<()> {
    let mut build_permits = None;
    let fx = ReconcileFixture::new(fb, true, &spec_json(1, "a", true), |inner| {
        build_permits = inner.build_permits.clone();
        Arc::new(inner)
    })?;
    let (manager, _store, _source) = manager_of(fx);
    let _taken = build_permits
        .expect("the fixture built a loader")
        .acquire_owned()
        .await?;

    manager.add_repo("a").await?;
    Ok(())
}

// A burst of ShardManager assignments holds every assignment permit.
#[mononoke::fbinit_test]
async fn test_a_first_request_does_not_wait_for_assignment_permits(fb: FacebookInit) -> Result<()> {
    let fx: ReconcileFixture =
        ReconcileFixture::new(fb, true, &spec_json(1, "a", true), |inner| Arc::new(inner))?;
    let (manager, _store, _source) = manager_of(fx);
    let _taken = manager
        .assignment_loader
        .build_permits
        .clone()
        .expect("assignments take permits")
        .acquire_owned()
        .await?;

    manager.repos().add_lazy_repo("a", 1);
    assert!(manager.repos().get("a").await?.is_some());
    Ok(())
}

// A Git server request gives up on its rescue while the add's build waits for
// a permit.
#[mononoke::fbinit_test]
async fn test_a_cancelled_add_repo(fb: FacebookInit) -> Result<()> {
    let fx: ReconcileFixture =
        ReconcileFixture::new(fb, true, &spec_json(1, "a", true), |inner| Arc::new(inner))?;
    let configs = fx.driver.configs.clone();
    let (manager, _store, _source) = manager_of(fx);
    let manager = Arc::new(manager);
    let permits = manager
        .assignment_loader
        .build_permits
        .clone()
        .expect("assignments take permits");
    let taken = permits.clone().acquire_owned().await?;
    let add = {
        let manager = manager.clone();
        mononoke::spawn_task(async move { manager.add_repo("a").await })
    };
    wait_until(|| manager.repos().contains("a")).await;
    assert_eq!(manager.repos().iter_names().collect::<Vec<_>>(), vec!["a"]);

    add.abort();
    assert!(bounded(add).await.is_err_and(|e| e.is_cancelled()));
    assert_eq!(
        manager.repos().iter_names().collect::<Vec<_>>(),
        vec!["a"],
        "the cancelled add leaves the repo registered"
    );
    assert!(
        configs.live_repo_spec("a").is_some(),
        "the cancelled add keeps the subscription it took"
    );
    drop(taken);
    // Its build carries on once a permit is free.
    wait_until(|| manager.repos().get_by_name("a").is_some()).await;
    Ok(())
}

// The repo is disabled while its assignment build waits for a permit.
#[mononoke::fbinit_test]
async fn test_add_repo_whose_build_fails(fb: FacebookInit) -> Result<()> {
    let fx: ReconcileFixture =
        ReconcileFixture::new(fb, true, &spec_json(1, "a", true), |inner| Arc::new(inner))?;
    let configs = fx.driver.configs.clone();
    let (manager, store, source) = manager_of(fx);
    let manager = Arc::new(manager);
    let permits = manager
        .assignment_loader
        .build_permits
        .clone()
        .expect("assignments take permits");
    let taken = permits.clone().acquire_owned().await?;
    #[cfg(fbcode_build)]
    let failures = add_repo_failures(fb).await;
    let add = {
        let manager = manager.clone();
        mononoke::spawn_task(async move { manager.add_repo("a").await })
    };
    wait_until(|| manager.repos().contains("a")).await;

    let mut manifest: TierManifest =
        serde_json::from_str(&manifest_with_a_at(&git_path("a"), true)?)?;
    manifest.repos[0].enabled = Some(false);
    source.insert_config(
        MANIFEST_PATH,
        &serde_json::to_string(&manifest)?,
        ModificationTime::UnixTimestamp(1),
    );
    source.insert_to_refresh(MANIFEST_PATH.to_string());
    store.force_update_configs();
    drop(taken);

    let Err(err) = bounded(add).await? else {
        panic!("the build of a disabled repo fails");
    };
    assert!(format!("{err:#}").contains("Repo a is disabled"), "{err:#}");
    assert_eq!(
        manager.repos().iter_names().collect::<Vec<_>>(),
        vec!["a"],
        "the failed add leaves the repo registered"
    );
    assert!(manager.repos().get_by_name("a").is_none(), "but not built");
    assert!(configs.live_repo_spec("a").is_some());
    assert_eq!(permits.available_permits(), 1);
    #[cfg(fbcode_build)]
    assert_eq!(
        add_repo_failures(fb).await - failures,
        1,
        "a failed add counts once"
    );
    Ok(())
}

/// `mononoke.app.add_repo_failed` so far, once every thread's stats are
/// aggregated.
#[cfg(fbcode_build)]
async fn add_repo_failures(fb: FacebookInit) -> i64 {
    use stats_facebook::service_data::ServiceData;

    stats::thread_local_aggregator::schedule_stats_on_stream_preview(futures::stream::once(
        futures::future::ready(()),
    ))
    .await;
    stats_facebook::service_data::get_service_data_singleton(fb)
        .get_counter("mononoke.app.add_repo_failed.sum")
        .unwrap_or(0)
}

// ShardManager assigns a repo whose spec was disabled since it was listed.
#[mononoke::fbinit_test]
async fn test_a_failed_add_repo(fb: FacebookInit) -> Result<()> {
    let fx: ReconcileFixture =
        ReconcileFixture::new(fb, true, &spec_json(1, "a", false), |inner| Arc::new(inner))?;
    let (manager, _store, _source) = manager_of(fx);
    #[cfg(fbcode_build)]
    let failures = add_repo_failures(fb).await;

    let Err(err) = manager.add_repo("a").await else {
        panic!("a disabled repo is not added");
    };
    assert!(format!("{err:#}").contains("Repo a is disabled"), "{err:#}");
    assert_eq!(
        manager.repos().iter_names().count(),
        0,
        "an add that fails on its config leaves the repo absent"
    );
    #[cfg(fbcode_build)]
    assert_eq!(
        add_repo_failures(fb).await - failures,
        1,
        "a failed add counts once"
    );
    Ok(())
}

/// Fails `a`'s build at once, and holds `b`'s until released, telling the test
/// when it finished.
#[derive(Default)]
struct StartupLoader {
    release: Arc<Notify>,
    finished: Arc<Notify>,
}

impl RepoLoader<i32> for StartupLoader {
    fn load(&self, repo_name: String) -> BoxFuture<'static, Result<i32>> {
        if repo_name == "a" {
            return async { anyhow::bail!("Repo a does not build") }.boxed();
        }
        let (release, finished) = (self.release.clone(), self.finished.clone());
        async move {
            release.notified().await;
            finished.notify_one();
            Ok(2)
        }
        .boxed()
    }
}

// The manager starts with two repos.
#[mononoke::test]
async fn test_a_startup() -> Result<()> {
    let (repos, loader, configs, _store) =
        on_demand_fixture(&["a", "b"], &[("a", true), ("b", true)]);

    let names = ["a".to_string(), "b".to_string()];
    build_startup_repos(&repos, &configs, names, loader.clone()).await?;
    assert_eq!(
        loader.loads.load(Ordering::SeqCst),
        2,
        "each repo builds once"
    );
    assert!(repos.get_by_name("a").is_some() && repos.get_by_name("b").is_some());
    assert!(
        !repos.unload_if_idle(
            "a",
            Duration::ZERO,
            Instant::now() + Duration::from_secs(3600)
        ),
        "a startup repo is eager, so it stays built however long it is idle"
    );
    Ok(())
}

// One repo fails to build as the manager starts, while another still builds.
#[mononoke::test]
async fn test_a_failed_startup() {
    let (repos, _loader, configs, _store) =
        on_demand_fixture(&["a", "b"], &[("a", true), ("b", true)]);
    let loader = StartupLoader::default();
    let (release, finished) = (loader.release.clone(), loader.finished.clone());

    let names = ["a".to_string(), "b".to_string()];
    let Err(err) = build_startup_repos(&repos, &configs, names, Arc::new(loader)).await else {
        panic!("a startup with a repo that does not build fails");
    };
    assert!(
        format!("{err:#}").contains("Failed to initialize repo 'a'"),
        "{err:#}"
    );
    // Like any slot's build, the other build outlives the startup.
    release.notify_one();
    bounded(finished.notified()).await;
}

#[cfg(fbcode_build)]
mod facebook;
