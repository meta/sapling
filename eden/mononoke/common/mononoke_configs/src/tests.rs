/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Unit tests for `MononokeConfigs`. `mod tests;` submodule so `super` is the
//! crate root and private items stay visible (as the inline module was).

use std::time::Duration;

use cached_config::ConfigHandle;
use cached_config::ModificationTime;
use cached_config::TestSource;
use metaconfig_parser::ConfigurationError;
use metaconfig_parser::parse_manifest_common_and_storage;
use metaconfig_types::CommonConfig;
use mononoke_macros::mononoke;
use mononoke_types::RepositoryId;
use repos::RawAllowlistIdentity;
use repos::RawBlobstoreConfig;
use repos::RawBlobstoreDisabled;
use repos::RawCommitIdentityScheme;
use repos::RawCommonConfig;
use repos::RawDbLocal;
use repos::RawMetadataConfig;
use repos::RawRedactionConfig;
use repos::RawRepoConfig;
use repos::RawStorageConfig;
use repos::TierManifest;
use repos::TierRepoEntry;

use super::*;
use crate::spec_provider::SpecSource;

pub(crate) const TEST_TIER: &str = "scs";
pub(crate) const TEST_STORAGE: &str = "test_storage";

fn empty_configs() -> MononokeConfigs {
    MononokeConfigs {
        repo_configs: Arc::new(ArcSwap::from_pointee(RepoConfigs::new(
            HashMap::new(),
            CommonConfig::default(),
        ))),
        storage_configs: Arc::new(ArcSwap::from_pointee(StorageConfigs {
            storage: HashMap::new(),
        })),
        update_receivers: Arc::new(ArcSwap::from_pointee(vec![])),
        maybe_config_updater: None,
        maybe_liveness_updater: None,
        manifest_source: None,
        repo_handles: Arc::new(RwLock::new(HashMap::new())),
        config_store: None,
        repo_config_store: None,
        tier_name: None,
        settings_service: None,
        repo_handle_event_tx: None,
    }
}

fn static_handle() -> RepoSpecHandle {
    RepoSpecHandle {
        config_path: String::new(),
        handle: ConfigHandle::from_json("{}").expect("RepoSpec::default serializes as {}"),
        source: SpecSource::Listed,
    }
}

fn make_store(entries: &[(&str, &str)]) -> ConfigStore {
    let source = TestSource::new();
    for (path, content) in entries {
        source.insert_config(path, content, ModificationTime::UnixTimestamp(0));
    }
    ConfigStore::new(Arc::new(source), Duration::from_secs(1), None)
}

fn configs_with_manifest(
    manifest_path: &str,
    entries: Vec<TierRepoEntry>,
    extra_paths: &[(&str, &str)],
) -> MononokeConfigs {
    let manifest = TierManifest {
        repos: entries,
        ..Default::default()
    };
    let manifest_json = serde_json::to_string(&manifest).unwrap();

    let mut all = vec![(manifest_path, manifest_json.as_str())];
    all.extend_from_slice(extra_paths);
    let store = make_store(&all);

    let mut cfg = empty_configs();
    cfg.manifest_source = Some(Arc::new(ManifestSource::tier(
        store
            .get_config_handle::<TierManifest>(manifest_path.to_string())
            .unwrap(),
    )));
    cfg.repo_config_store = Some(store.clone());
    cfg.config_store = Some(store);
    cfg.tier_name = Some(TEST_TIER.to_string());
    cfg
}

#[mononoke::test]
fn test_ensure_repo_config_handle_no_manifest_returns_ok() {
    let cfg = empty_configs();
    assert!(cfg.ensure_repo_config_handle("any_repo").is_ok());
    assert!(cfg.repo_handles.read().unwrap().is_empty());
}

#[mononoke::test]
fn test_ensure_repo_config_handle_idempotent_when_already_present() {
    let cfg = empty_configs();
    cfg.repo_handles
        .write()
        .unwrap()
        .insert("existing".to_string(), static_handle());
    assert!(cfg.ensure_repo_config_handle("existing").is_ok());
    // Should not have created a duplicate or attempted manifest lookup.
    assert_eq!(cfg.repo_handles.read().unwrap().len(), 1);
}

#[mononoke::test]
fn test_ensure_repo_config_handle_not_in_manifest_returns_ok() {
    let cfg = configs_with_manifest(
        "test/manifest",
        vec![TierRepoEntry {
            repo_name: "other_repo".to_string(),
            ..Default::default()
        }],
        &[],
    );
    assert!(cfg.ensure_repo_config_handle("missing_repo").is_ok());
    // Repo not in manifest -> no handle registered (legacy-only path).
    assert!(
        cfg.repo_handles
            .read()
            .unwrap()
            .get("missing_repo")
            .is_none()
    );
}

#[mononoke::test]
fn test_ensure_repo_config_handle_registers_when_in_manifest() {
    let repo_cfg_path = "test/repos/aosp_manifest";
    let cfg = configs_with_manifest(
        "test/manifest",
        vec![TierRepoEntry {
            repo_name: "aosp/manifest".to_string(),
            repo_id: 42,
            config_path: repo_cfg_path.to_string(),
            is_deep_sharded: true,
            ..Default::default()
        }],
        &[(repo_cfg_path, "{}")],
    );

    assert!(cfg.ensure_repo_config_handle("aosp/manifest").is_ok());
    // Bug repro: deep-sharded repo in manifest gets a handle registered
    // by ensure_repo_config_handle. This is the registration that S678887
    // relied on but never happened because get_or_load_repo_config's
    // fast path skipped it.
    assert!(
        cfg.repo_handles
            .read()
            .unwrap()
            .get("aosp/manifest")
            .is_some()
    );

    // Idempotency: second call is a no-op fast path.
    assert!(cfg.ensure_repo_config_handle("aosp/manifest").is_ok());
    assert_eq!(cfg.repo_handles.read().unwrap().len(), 1);
}

// S685134: for a split-loaded repo (has a handle), remove_repo_config_handle must
// evict the bulk repo_configs entry too, else a reassigned repo serves stale config.
#[mononoke::test]
fn test_remove_repo_config_handle_evicts_bulk_cache() {
    let cfg = empty_configs();
    // A served split-loaded repo has both a per-repo handle and a bulk entry.
    cfg.repo_handles
        .write()
        .unwrap()
        .insert("foo".to_string(), static_handle());
    cfg.repo_configs.rcu(|current| {
        let mut next = (**current).clone();
        next.insert_repo(
            "foo".to_string(),
            RepoConfig {
                repoid: mononoke_types::RepositoryId::new(7),
                ..Default::default()
            },
        );
        next
    });

    cfg.remove_repo_config_handle("foo");

    assert!(
        !cfg.repo_configs.load().repos.contains_key("foo"),
        "must evict the bulk repo_configs entry (S685134)",
    );
    assert!(
        !cfg.repo_configs
            .load()
            .repos_by_id
            .contains_key(&mononoke_types::RepositoryId::new(7)),
        "eviction must also clean the repos_by_id index",
    );
}

// A legacy-blob-only repo (bulk entry, no handle) must NOT be evicted: there is no
// handle to re-parse from, so the entry must survive for re-add.
#[mononoke::test]
fn test_remove_repo_config_handle_preserves_legacy_only_entry() {
    let cfg = empty_configs();
    cfg.repo_configs.rcu(|current| {
        let mut next = (**current).clone();
        next.insert_repo(
            "legacy".to_string(),
            RepoConfig {
                repoid: mononoke_types::RepositoryId::new(9),
                ..Default::default()
            },
        );
        next
    });

    cfg.remove_repo_config_handle("legacy");

    assert!(
        cfg.repo_configs.load().repos.contains_key("legacy"),
        "legacy-only bulk entry (no handle) must be preserved",
    );
}

/// A minimal valid RawStorageConfig so a RepoSpec referencing it parses.
pub(crate) fn test_raw_storage_config() -> RawStorageConfig {
    RawStorageConfig {
        metadata: RawMetadataConfig::local(RawDbLocal {
            local_db_path: "/tmp/test_db".to_string(),
        }),
        blobstore: RawBlobstoreConfig::disabled(RawBlobstoreDisabled {}),
        ephemeral_blobstore: None,
        ephemeral_commits: None,
        mutable_blobstore: RawBlobstoreConfig::disabled(RawBlobstoreDisabled {}),
    }
}

/// A RepoSpec that parses successfully (references TEST_STORAGE).
pub(crate) fn valid_repo_spec(repo_id: i32, repo_name: &str) -> RepoSpec {
    RepoSpec {
        repo_id,
        repo_name: repo_name.to_string(),
        enabled: true,
        default_commit_identity_scheme: RawCommitIdentityScheme::GIT,
        repo_config: Some(RawRepoConfig {
            storage_config: Some(TEST_STORAGE.to_string()),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// JSON for [`valid_repo_spec`].
pub(crate) fn valid_repo_spec_json(repo_id: i32, repo_name: &str) -> String {
    spec_json(&valid_repo_spec(repo_id, repo_name))
}

pub(crate) fn spec_json(spec: &RepoSpec) -> String {
    serde_json::to_string(spec).expect("RepoSpec serializes")
}

/// [`valid_repo_spec_json`], with `mark` as its ACL to tell versions of a spec
/// apart.
pub(crate) fn marked_repo_spec_json(repo_id: i32, repo_name: &str, mark: &str) -> String {
    let spec = RepoSpec {
        repo_id,
        repo_name: repo_name.to_string(),
        hipster_acl: mark.to_string(),
        enabled: true,
        default_commit_identity_scheme: RawCommitIdentityScheme::GIT,
        repo_config: Some(RawRepoConfig {
            storage_config: Some(TEST_STORAGE.to_string()),
            ..Default::default()
        }),
        ..Default::default()
    };
    serde_json::to_string(&spec).expect("RepoSpec serializes")
}

/// Finding unlisted repos by name switched `on`, for every repo.
pub(crate) fn unlisted_repos_knob(on: bool) -> justknobs::test_helpers::JustKnobsInMemory {
    justknobs::test_helpers::JustKnobsInMemory::new(HashMap::from([(
        crate::spec_provider::RESOLVE_UNLISTED_REPOS_KNOB.to_string(),
        justknobs::test_helpers::KnobVal::Bool(on),
    )]))
}

/// MononokeConfigs with a manifest listing `entries`, a valid named storage,
/// and a tier set (so parse_repo_spec works). `extra_paths` supplies the
/// per-repo config blobs referenced by the entries' config_paths.
pub(crate) fn batch_configs(
    entries: Vec<TierRepoEntry>,
    extra_paths: &[(&str, &str)],
) -> MononokeConfigs {
    scoped_configs(entries, extra_paths, None)
}

/// [`batch_configs`], with the manifest narrowed to `scope`.
fn scoped_configs(
    entries: Vec<TierRepoEntry>,
    extra_paths: &[(&str, &str)],
    scope: Option<RepoScope>,
) -> MononokeConfigs {
    let manifest = TierManifest {
        repos: entries,
        storage: HashMap::from([(TEST_STORAGE.to_string(), test_raw_storage_config())]),
        ..Default::default()
    };
    let manifest_json = serde_json::to_string(&manifest).unwrap();
    let manifest_path = "test/manifest";

    let mut all = vec![(manifest_path, manifest_json.as_str())];
    all.extend_from_slice(extra_paths);
    let store = make_store(&all);

    let mut cfg = empty_configs();
    let source = ManifestSource::tier(
        store
            .get_config_handle::<TierManifest>(manifest_path.to_string())
            .unwrap(),
    );
    cfg.manifest_source = Some(Arc::new(
        narrowed(source, scope).expect("the scope names only configured repos"),
    ));
    cfg.repo_config_store = Some(store.clone());
    cfg.config_store = Some(store);
    cfg.tier_name = Some(TEST_TIER.to_string());
    cfg
}

fn entry(repo_name: &str, repo_id: i32, config_path: &str) -> TierRepoEntry {
    TierRepoEntry {
        repo_name: repo_name.to_string(),
        repo_id,
        config_path: config_path.to_string(),
        // is_deep_sharded is irrelevant here: this fixture never pre-loads
        // handles (it bypasses MononokeConfigs::new).
        is_deep_sharded: true,
        ..Default::default()
    }
}

// A repo whose spec does not parse is kept with its error, apart from the
// repos that read.
#[mononoke::test]
fn test_read_repo_configs_checked_keeps_parse_failures() {
    let good_path = "test/repos/good";
    let bad_path = "test/repos/bad";
    let cfg = batch_configs(
        vec![
            entry("good/repo", 1, good_path),
            entry("bad/repo", 2, bad_path),
        ],
        &[
            (good_path, valid_repo_spec_json(1, "good/repo").as_str()),
            // A default RepoSpec names no storage config, so it does not parse.
            (bad_path, "{}"),
        ],
    );

    let outcome = cfg.read_repo_configs_checked(&["good/repo".to_string(), "bad/repo".to_string()]);

    let loaded: Vec<&str> = outcome.loaded.iter().map(|(n, _)| n.as_str()).collect();
    let failed: Vec<&str> = outcome.failed.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(loaded, ["good/repo"]);
    assert_eq!(failed, ["bad/repo"]);
}

// Reading every repo leaves out one whose spec does not parse, but fails on
// one whose spec can't be fetched.
#[mononoke::test]
fn test_read_all_repo_configs_fails_on_a_spec_it_cannot_fetch() {
    let good_path = "test/repos/good";
    let bad_path = "test/repos/bad";
    let spec = valid_repo_spec_json(1, "good/repo");
    let entries = || {
        vec![
            entry("good/repo", 1, good_path),
            entry("bad/repo", 2, bad_path),
        ]
    };

    let cfg = batch_configs(entries(), &[(good_path, spec.as_str()), (bad_path, "{}")]);
    let read: Vec<String> = cfg
        .read_all_repo_configs()
        .expect("a parse failure is left out")
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    assert_eq!(read, ["good/repo"]);

    let cfg = batch_configs(entries(), &[(good_path, spec.as_str())]);
    let err = cfg
        .read_all_repo_configs()
        .expect_err("bad/repo has no spec to fetch");
    assert!(
        err.to_string().contains("bad/repo"),
        "the error names the repo: {err:#}"
    );
}

// The manifest lists every repo, including one whose spec does not parse,
// without loading any config.
#[mononoke::test]
fn test_configured_repo_ids_come_from_manifest_without_loading() {
    let good_path = "test/repos/good";
    let bad_path = "test/repos/bad";
    let cfg = batch_configs(
        vec![
            entry("good/repo", 1, good_path),
            entry("bad/repo", 2, bad_path),
        ],
        &[
            (good_path, valid_repo_spec_json(1, "good/repo").as_str()),
            (bad_path, "{}"),
        ],
    );

    assert_eq!(cfg.configured_repo_ids(), [1, 2].map(RepositoryId::new));
    assert!(
        cfg.repo_configs().repos.is_empty(),
        "listing ids must not load configs",
    );
}

// Without a manifest the static configs are the configured repos. With one,
// the manifest alone is, so a repo that is only in the cache is not listed.
#[mononoke::test]
fn test_configured_repo_ids_use_manifest_else_static_configs() {
    let cached = |id| RepoConfig {
        repoid: RepositoryId::new(id),
        ..Default::default()
    };
    let repo_configs = || {
        Arc::new(RepoConfigs::new(
            HashMap::from([
                ("both/repo".to_string(), cached(1)),
                ("cache/repo".to_string(), cached(2)),
            ]),
            CommonConfig::default(),
        ))
    };

    let without_manifest = empty_configs();
    assert!(
        without_manifest.configured_repo_ids().is_empty(),
        "no manifest and no static configs list nothing",
    );
    without_manifest.repo_configs.store(repo_configs());
    assert_eq!(
        without_manifest.configured_repo_ids(),
        [1, 2].map(RepositoryId::new),
    );

    let with_manifest = configs_with_manifest(
        "test/manifest",
        vec![
            entry("both/repo", 1, "test/repos/both"),
            entry("manifest/repo", 3, "test/repos/manifest"),
        ],
        &[],
    );
    with_manifest.repo_configs.store(repo_configs());
    assert_eq!(
        with_manifest.configured_repo_ids(),
        [1, 3].map(RepositoryId::new),
    );
}

// A split-loaded repo must record the source-reported config version;
// mutation id is not plumbed yet and must stay None.
#[mononoke::test]
fn test_get_or_load_repo_config_records_config_source() {
    let spec_path = "test/repos/good";
    let manifest_path = "test/manifest";
    let manifest = TierManifest {
        repos: vec![entry("good/repo", 1, spec_path)],
        storage: HashMap::from([(TEST_STORAGE.to_string(), test_raw_storage_config())]),
        ..Default::default()
    };
    let manifest_json = serde_json::to_string(&manifest).unwrap();

    let source = TestSource::new();
    source.insert_config(
        manifest_path,
        &manifest_json,
        ModificationTime::UnixTimestamp(0),
    );
    source.insert_config_with_version(
        spec_path,
        &valid_repo_spec_json(1, "good/repo"),
        ModificationTime::UnixTimestamp(0),
        "config-version-7",
    );
    let store = ConfigStore::new(Arc::new(source), Duration::from_secs(1), None);

    let mut cfg = empty_configs();
    cfg.manifest_source = Some(Arc::new(ManifestSource::tier(
        store
            .get_config_handle::<TierManifest>(manifest_path.to_string())
            .unwrap(),
    )));
    cfg.repo_config_store = Some(store.clone());
    cfg.config_store = Some(store);
    cfg.tier_name = Some(TEST_TIER.to_string());

    let (_, source) = cfg
        .get_or_load_repo_config_and_source("good/repo")
        .expect("split-loaded repo must load");

    assert_eq!(
        source.version.as_deref(),
        Some("config-version-7"),
        "split-loaded repo must record the source-reported config version"
    );
    assert_eq!(
        source.mutation_id, None,
        "mutation id is not plumbed yet and must stay None"
    );

    // The cached fast path must serve the same provenance.
    let (_, cached) = cfg
        .get_or_load_repo_config_and_source("good/repo")
        .expect("cached repo must load");
    assert_eq!(
        cached, source,
        "the cached entry must carry the same source"
    );
    assert_eq!(cfg.repo_config_source("good/repo"), source);

    // Reconcile builds from the live spec, which reports the same source.
    let (_, live) = cfg
        .live_repo_spec("good/repo")
        .expect("a subscribed repo has a live spec");
    assert_eq!(live, source);
}

// --- Sourcing `common`/`storage` from the manifest ---

/// A `RawCommonConfig` that names a redaction blobstore that is not defined, so it
/// fails conversion.
pub(crate) fn unparsable_raw_common_config() -> RawCommonConfig {
    RawCommonConfig {
        redaction_config: Some(RawRedactionConfig {
            blobstore: "undefined_storage".to_string(),
            redaction_sets_location: "test/redaction_sets".to_string(),
            ..Default::default()
        }),
        ..Default::default()
    }
}

pub(crate) fn test_raw_common_config(trusted_tier: &str) -> RawCommonConfig {
    RawCommonConfig {
        trusted_parties_hipster_tier: Some(trusted_tier.to_string()),
        internal_identity: Some(RawAllowlistIdentity {
            identity_type: "SERVICE_IDENTITY".to_string(),
            identity_data: "internal".to_string(),
        }),
        redaction_config: Some(RawRedactionConfig {
            blobstore: TEST_STORAGE.to_string(),
            redaction_sets_location: "test/redaction_sets".to_string(),
            ..Default::default()
        }),
        ..Default::default()
    }
}

pub(crate) fn test_storage_map() -> HashMap<String, RawStorageConfig> {
    HashMap::from([(TEST_STORAGE.to_string(), test_raw_storage_config())])
}

/// Asserted parsable, else the tests below pass via the fallback branch instead.
fn parseable_manifest(trusted_tier: &str) -> TierManifest {
    let manifest = TierManifest {
        common: test_raw_common_config(trusted_tier),
        storage: test_storage_map(),
        ..Default::default()
    };
    assert!(
        parse_manifest_common_and_storage(&manifest).is_ok(),
        "fixture must parse, else the tests below pass for the wrong reason"
    );
    manifest
}

// --- Manifest-mode startup semantics (manifest_path ⇒ manifest authoritative) ---

const TEST_MANIFEST_PATH: &str = "scm/mononoke/repos/tiers/scs_manifest";

/// Runtime handle for `MononokeConfigs::new` to spawn tasks onto; tests never drive them.
fn test_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        // The watcher runs on this runtime and reads knobs, which are thread-local in tests.
        .on_thread_start(mononoke::override_just_knobs)
        .enable_all()
        .build()
        .expect("test runtime builds")
}

#[mononoke::test]
fn test_tier_mode_constructs_from_manifest() {
    let manifest_json = serde_json::to_string(&parseable_manifest("manifest_tier")).unwrap();
    let store = make_store(&[(TEST_MANIFEST_PATH, manifest_json.as_str())]);
    let rt = test_runtime();

    let cfg = MononokeConfigs::new(TEST_TIER, None, &store, rt.handle().clone(), None)
        .expect("tier mode must construct from the manifest alone");

    assert_eq!(
        cfg.repo_configs().common.trusted_parties_hipster_tier,
        Some("manifest_tier".to_string()),
        "common must be sourced from the manifest",
    );
    assert!(
        cfg.storage_configs().storage.contains_key(TEST_STORAGE),
        "storage must be sourced from the manifest",
    );
    assert!(
        cfg.repo_configs().repos.is_empty(),
        "manifest mode starts with no repos; they are batch-loaded on demand",
    );
    assert!(
        cfg.maybe_config_updater.is_some(),
        "the unified watcher must still be spawned in manifest mode",
    );
}

// Fail-closed startup: an unparsable manifest aborts construction.
#[mononoke::test]
fn test_tier_mode_fails_closed_on_unparsable_manifest() {
    let bad_manifest = TierManifest {
        common: unparsable_raw_common_config(),
        storage: test_storage_map(),
        ..Default::default()
    };
    assert!(
        parse_manifest_common_and_storage(&bad_manifest).is_err(),
        "fixture must be unparsable, else this test passes for the wrong reason"
    );
    let manifest_json = serde_json::to_string(&bad_manifest).unwrap();
    let store = make_store(&[(TEST_MANIFEST_PATH, manifest_json.as_str())]);
    let rt = test_runtime();

    let result = MononokeConfigs::new(TEST_TIER, None, &store, rt.handle().clone(), None);

    assert!(
        result.is_err(),
        "tier mode must fail closed on an unparsable manifest",
    );
}

// The bootstrap pass is the sole seeder of the watcher's manifest snapshot:
// a manifest repo must become served with zero config changes after startup.
#[mononoke::test]
fn test_watcher_bootstrap_serves_manifest_repos_without_a_change() {
    let spec_path = "test/repos/good";
    let manifest = TierManifest {
        repos: vec![TierRepoEntry {
            repo_name: "good/repo".to_string(),
            repo_id: 1,
            config_path: spec_path.to_string(),
            is_deep_sharded: false,
            ..Default::default()
        }],
        storage: test_storage_map(),
        common: test_raw_common_config("manifest_tier"),
        ..Default::default()
    };
    assert!(
        parse_manifest_common_and_storage(&manifest).is_ok(),
        "fixture must parse, else construction fails closed and the test \
         cannot observe the bootstrap"
    );
    let manifest_json = serde_json::to_string(&manifest).unwrap();
    let spec_json = valid_repo_spec_json(1, "good/repo");
    let store = make_store(&[
        (TEST_MANIFEST_PATH, manifest_json.as_str()),
        (spec_path, spec_json.as_str()),
    ]);
    let rt = test_runtime();

    let cfg = MononokeConfigs::new(TEST_TIER, None, &store, rt.handle().clone(), None)
        .expect("manifest mode must construct");

    // Poll: the bootstrap needs no config fire, only scheduling on the watcher task.
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while !cfg.repo_configs().repos.contains_key("good/repo") {
        assert!(
            std::time::Instant::now() < deadline,
            "bootstrap pass never subscribed+served the manifest repo; \
             without it every per-repo reload defers forever"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

// --- Deployments ---

const DEPLOYMENT_PATH: &str = "scm/mononoke/deployments/prod";

fn prod_location() -> DeploymentLocation {
    DeploymentLocation {
        root: ConfigRoot::ConfigStore,
        name: "prod".to_owned(),
    }
}

/// A deployment with an SCS server serving `hg` and `git`, and a git server
/// serving `git`, each with its own legacy tier.
fn test_deployment() -> repos::Deployment {
    let repo = |name: &str, repo_id, profile: &str| repos::DeploymentRepo {
        repo_name: name.to_owned(),
        repo_id,
        spec_path: name.to_owned(),
        loading_profile: profile.to_owned(),
        ..Default::default()
    };
    // Every service that serves a repo deep-shards it.
    let profile = |services: Vec<MononokeService>| repos::LoadingProfile {
        deep_sharded: services.clone(),
        services,
        ..Default::default()
    };
    repos::Deployment {
        common: test_raw_common_config("deployment_tier"),
        storage: test_storage_map().into_iter().collect(),
        services: std::collections::BTreeMap::from([
            (
                MononokeService::SCS_SERVER,
                repos::ServiceConfig {
                    legacy_tier: "scs".to_owned(),
                    loadlimiter_category: Some("mononoke-apiserver".to_owned()),
                    ..Default::default()
                },
            ),
            (
                MononokeService::GIT_SERVER,
                repos::ServiceConfig {
                    legacy_tier: "gitimport_content".to_owned(),
                    ..Default::default()
                },
            ),
        ]),
        repos: vec![repo("hg", 1, "scs"), repo("git", 2, "scs_git")],
        loading_profiles: std::collections::BTreeMap::from([
            ("scs".to_owned(), profile(vec![MononokeService::SCS_SERVER])),
            (
                "scs_git".to_owned(),
                profile(vec![
                    MononokeService::SCS_SERVER,
                    MononokeService::GIT_SERVER,
                ]),
            ),
        ]),
        ..Default::default()
    }
}

/// A spec whose callsign each legacy tier overrides, so a parse shows which
/// tier resolved it.
fn tiered_repo_spec_json(repo_id: i32, repo_name: &str) -> String {
    let callsign = |callsign: &str| RawRepoConfig {
        phabricator_callsign: Some(callsign.to_owned()),
        ..Default::default()
    };
    let spec = RepoSpec {
        repo_id,
        repo_name: repo_name.to_owned(),
        tiers: vec!["scs".to_owned(), "gitimport_content".to_owned()],
        default_commit_identity_scheme: RawCommitIdentityScheme::GIT,
        repo_config: Some(RawRepoConfig {
            storage_config: Some(TEST_STORAGE.to_string()),
            ..Default::default()
        }),
        tier_overrides: Some(HashMap::from([
            ("scs".to_owned(), callsign("SCS")),
            ("gitimport_content".to_owned(), callsign("GIT")),
        ])),
        ..Default::default()
    };
    serde_json::to_string(&spec).expect("RepoSpec serializes")
}

#[mononoke::test]
fn test_deployment_mode_resolves_per_service_settings() {
    let deployment = serde_json::to_string(&test_deployment()).unwrap();
    let spec = RepoSpec {
        repo_id: 2,
        repo_name: "git".to_owned(),
        tiers: vec!["scs".to_owned(), "gitimport_content".to_owned()],
        default_commit_identity_scheme: RawCommitIdentityScheme::GIT,
        repo_config: Some(RawRepoConfig {
            storage_config: Some(TEST_STORAGE.to_string()),
            draft_writes: Some(repos::RawPerServiceBool::per_service(
                repos::RawServiceBools {
                    others: Some(false),
                    services: Some([(MononokeService::GIT_SERVER, true)].into()),
                    ..Default::default()
                },
            )),
            ..Default::default()
        }),
        ..Default::default()
    };
    let git = serde_json::to_string(&spec).expect("RepoSpec serializes");
    let hg = tiered_repo_spec_json(1, "hg");
    let store = make_store(&[
        (DEPLOYMENT_PATH, deployment.as_str()),
        ("scm/mononoke/repos/hg", hg.as_str()),
        ("scm/mononoke/repos/git", git.as_str()),
    ]);
    let rt = test_runtime();
    let draft_writes = |service| {
        MononokeConfigs::new_from_deployment(
            &prod_location(),
            service,
            &store,
            rt.handle().clone(),
            None,
        )
        .expect("the service's view loads")
        .get_or_load_repo_config("git")
        .expect("git loads")
        .infinitepush
        .allow_writes
    };
    assert!(draft_writes(MononokeService::GIT_SERVER));
    assert!(!draft_writes(MononokeService::SCS_SERVER));
}

#[mononoke::test]
fn test_deployment_mode_loads_the_service_view() {
    let deployment = serde_json::to_string(&test_deployment()).unwrap();
    let hg = tiered_repo_spec_json(1, "hg");
    let git = tiered_repo_spec_json(2, "git");
    let store = make_store(&[
        (DEPLOYMENT_PATH, deployment.as_str()),
        ("scm/mononoke/repos/hg", hg.as_str()),
        ("scm/mononoke/repos/git", git.as_str()),
    ]);
    let rt = test_runtime();
    let location = prod_location();

    let git_server = MononokeConfigs::new_from_deployment(
        &location,
        MononokeService::GIT_SERVER,
        &store,
        rt.handle().clone(),
        None,
    )
    .expect("the git server's view loads");
    assert_eq!(git_server.service(), Some(MononokeService::GIT_SERVER));
    assert_eq!(git_server.tier_name(), Some("gitimport_content"));
    let names: Vec<_> = git_server
        .manifest()
        .expect("deployment mode has a manifest")
        .repos()
        .iter()
        .map(|entry| entry.repo_name.clone())
        .collect();
    assert_eq!(names, vec!["git".to_owned()]);
    let config = git_server
        .get_or_load_repo_config("git")
        .expect("git loads");
    assert_eq!(
        config.phabricator_callsign.as_deref(),
        Some("GIT"),
        "the service's legacy tier resolves tier_overrides"
    );
    assert!(
        git_server.get_or_load_repo_config("hg").is_err(),
        "a repo the service does not serve is not in its manifest"
    );

    // The SCS server's view, with its common config field applied.
    let default = MononokeConfigs::new_from_deployment(
        &location,
        MononokeService::SCS_SERVER,
        &store,
        rt.handle().clone(),
        None,
    )
    .expect("the SCS server's view loads");
    assert_eq!(default.service(), Some(MononokeService::SCS_SERVER));
    assert_eq!(
        default
            .repo_configs()
            .common
            .loadlimiter_category
            .as_deref(),
        Some("mononoke-apiserver")
    );
    assert_eq!(
        default
            .get_or_load_repo_config("hg")
            .expect("hg loads")
            .phabricator_callsign
            .as_deref(),
        Some("SCS")
    );

    assert!(
        MononokeConfigs::new_from_deployment(
            &location,
            MononokeService::LFS_SERVER,
            &store,
            rt.handle().clone(),
            None,
        )
        .is_err(),
        "a service the deployment does not have refuses to start"
    );
}

#[mononoke::test]
fn test_deployment_mode_reads_a_directory() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(dir.path().join("deployments")).unwrap();
    std::fs::create_dir_all(dir.path().join("repos")).unwrap();
    std::fs::write(
        dir.path().join("deployments/prod.json"),
        serde_json::to_string(&test_deployment()).unwrap(),
    )
    .unwrap();
    std::fs::write(
        dir.path().join("repos/git.json"),
        tiered_repo_spec_json(2, "git"),
    )
    .unwrap();
    let location = DeploymentLocation {
        root: ConfigRoot::Directory(dir.path().to_path_buf()),
        name: "prod".to_owned(),
    };
    // The configerator store has nothing: everything comes from the files.
    let store = make_store(&[]);
    let rt = test_runtime();

    let configs = MononokeConfigs::new_from_deployment(
        &location,
        MononokeService::GIT_SERVER,
        &store,
        rt.handle().clone(),
        None,
    )
    .expect("the deployment loads from files");
    assert_eq!(
        configs
            .get_or_load_repo_config("git")
            .expect("git loads from its file")
            .phabricator_callsign
            .as_deref(),
        Some("GIT")
    );
}

#[mononoke::test]
fn test_deployment_source_keeps_its_legacy_tier() {
    let source = Arc::new(TestSource::new());
    let publish = |deployment: &repos::Deployment, timestamp, version: &str| {
        source.insert_config_with_version(
            DEPLOYMENT_PATH,
            &serde_json::to_string(deployment).unwrap(),
            ModificationTime::UnixTimestamp(timestamp),
            version,
        );
        source.insert_to_refresh(DEPLOYMENT_PATH.to_owned());
    };
    let mut deployment = test_deployment();
    publish(&deployment, 0, "v0");
    let store = ConfigStore::new(source.clone(), Duration::from_secs(3600), None);
    let handle = metaconfig_parser::deployment_config_handle(DEPLOYMENT_PATH, &store).unwrap();
    let location = prod_location();
    let manifest_source = ManifestSource::deployment(handle, location, MononokeService::GIT_SERVER)
        .expect("the view loads");
    assert_eq!(manifest_source.get().repos().len(), 1);
    assert_eq!(manifest_source.version().as_deref(), Some("v0"));

    // A change to the service's repos is picked up.
    deployment.repos[0].loading_profile = "scs_git".to_owned();
    publish(&deployment, 1, "v1");
    store.force_update_configs();
    let accepted = manifest_source.get();
    assert_eq!(accepted.repos().len(), 2);
    assert_eq!(manifest_source.version().as_deref(), Some("v1"));

    // A change to its legacy tier is refused: the last good view, version and
    // deployment stay, and repeated reads reuse them without converting again.
    deployment
        .services
        .get_mut(&MononokeService::GIT_SERVER)
        .unwrap()
        .legacy_tier = "scs".to_owned();
    deployment.repos.pop();
    publish(&deployment, 2, "v2");
    store.force_update_configs();
    for _ in 0..3 {
        assert!(Arc::ptr_eq(&manifest_source.get(), &accepted));
        assert_eq!(manifest_source.version().as_deref(), Some("v1"));
        let (_, applied) = manifest_source
            .applied_deployment()
            .expect("a deployment source");
        assert_eq!(
            applied.services[&MononokeService::GIT_SERVER].legacy_tier,
            "gitimport_content"
        );
    }
    assert_eq!(
        manifest_source.deployment_service(),
        Some((MononokeService::GIT_SERVER, "gitimport_content"))
    );

    // A later valid change is picked up again.
    deployment
        .services
        .get_mut(&MononokeService::GIT_SERVER)
        .unwrap()
        .legacy_tier = "gitimport_content".to_owned();
    publish(&deployment, 3, "v3");
    store.force_update_configs();
    assert_eq!(manifest_source.get().repos().len(), 1);
    assert_eq!(manifest_source.version().as_deref(), Some("v3"));
}

// A deep-sharded repo loaded here follows its spec to a new path once the spec
// is there, and its cached config comes from the new spec.
#[mononoke::test]
fn test_follow_moved_repo_specs() {
    const MANIFEST_PATH: &str = "test/manifest";
    const OLD_PATH: &str = "test/repos/x";
    const NEW_PATH: &str = "test/repos/moved/x";
    let manifest = |config_path: &str| {
        serde_json::to_string(&TierManifest {
            repos: vec![entry("repo/x", 1, config_path)],
            storage: HashMap::from([(TEST_STORAGE.to_string(), test_raw_storage_config())]),
            ..Default::default()
        })
        .unwrap()
    };
    let source = Arc::new(TestSource::new());
    source.insert_config(
        MANIFEST_PATH,
        &manifest(OLD_PATH),
        ModificationTime::UnixTimestamp(0),
    );
    source.insert_config(
        OLD_PATH,
        &marked_repo_spec_json(1, "repo/x", "old"),
        ModificationTime::UnixTimestamp(0),
    );
    let store = ConfigStore::new(source.clone(), Duration::from_secs(1), None);
    let mut cfg = empty_configs();
    cfg.manifest_source = Some(Arc::new(ManifestSource::tier(
        store
            .get_config_handle::<TierManifest>(MANIFEST_PATH.to_string())
            .unwrap(),
    )));
    cfg.repo_config_store = Some(store.clone());
    cfg.config_store = Some(store.clone());
    cfg.tier_name = Some(TEST_TIER.to_string());
    let subscribed_path = |cfg: &MononokeConfigs| {
        cfg.repo_handles.read().unwrap()["repo/x"]
            .config_path
            .clone()
    };

    assert_eq!(
        cfg.get_or_load_repo_config("repo/x")
            .unwrap()
            .hipster_acl
            .as_deref(),
        Some("old")
    );
    assert_eq!(cfg.follow_moved_repo_specs().unwrap(), Vec::<String>::new());

    source.insert_config(
        MANIFEST_PATH,
        &manifest(NEW_PATH),
        ModificationTime::UnixTimestamp(1),
    );
    source.insert_to_refresh(MANIFEST_PATH.to_string());
    store.force_update_configs();
    // The spec is not at its new path yet: the repo keeps the old one.
    assert_eq!(cfg.follow_moved_repo_specs().unwrap(), Vec::<String>::new());
    assert_eq!(subscribed_path(&cfg), OLD_PATH);
    assert_eq!(
        cfg.get_or_load_repo_config("repo/x")
            .unwrap()
            .hipster_acl
            .as_deref(),
        Some("old")
    );

    source.insert_config(
        NEW_PATH,
        &marked_repo_spec_json(1, "repo/x", "new"),
        ModificationTime::UnixTimestamp(2),
    );
    assert_eq!(cfg.follow_moved_repo_specs().unwrap(), vec!["repo/x"]);
    assert_eq!(subscribed_path(&cfg), NEW_PATH);
    assert_eq!(
        cfg.get_or_load_repo_config("repo/x")
            .unwrap()
            .hipster_acl
            .as_deref(),
        Some("new"),
        "the cached config must come from the moved spec"
    );
}

// A repo the manifest sync keeps subscribed, but whose spec wasn't readable when
// the manifest listed it, is subscribed once the spec is there.
#[mononoke::test]
fn test_subscribe_missing_repo_specs() {
    const MANIFEST_PATH: &str = "test/manifest";
    let shallow = |name: &str, id| TierRepoEntry {
        is_deep_sharded: false,
        ..entry(name, id, &format!("test/repos/{name}"))
    };
    let manifest = TierManifest {
        repos: vec![
            shallow("a", 1),
            shallow("b", 2),
            entry("c", 3, "test/repos/c"),
        ],
        storage: HashMap::from([(TEST_STORAGE.to_string(), test_raw_storage_config())]),
        ..Default::default()
    };
    let source = Arc::new(TestSource::new());
    source.insert_config(
        MANIFEST_PATH,
        &serde_json::to_string(&manifest).unwrap(),
        ModificationTime::UnixTimestamp(0),
    );
    for (name, id) in [("a", 1), ("c", 3)] {
        source.insert_config(
            &format!("test/repos/{name}"),
            &valid_repo_spec_json(id, name),
            ModificationTime::UnixTimestamp(0),
        );
    }
    let store = ConfigStore::new(source.clone(), Duration::from_secs(1), None);
    let mut cfg = empty_configs();
    cfg.manifest_source = Some(Arc::new(ManifestSource::tier(
        store
            .get_config_handle::<TierManifest>(MANIFEST_PATH.to_string())
            .unwrap(),
    )));
    cfg.repo_config_store = Some(store.clone());
    cfg.config_store = Some(store.clone());
    cfg.tier_name = Some(TEST_TIER.to_string());

    assert_eq!(
        cfg.subscribe_missing_repo_specs(),
        vec!["a"],
        "b has no spec yet, and c is deep-sharded"
    );
    assert_eq!(
        cfg.subscribe_missing_repo_specs(),
        Vec::<String>::new(),
        "a is subscribed"
    );

    source.insert_config(
        "test/repos/b",
        &valid_repo_spec_json(2, "b"),
        ModificationTime::UnixTimestamp(1),
    );
    assert_eq!(cfg.subscribe_missing_repo_specs(), vec!["b"]);
    assert!(cfg.repo_handles.read().unwrap().contains_key("b"));
}

// A disabled manifest entry is not configured, before any spec is read.
#[mononoke::test]
fn test_disabled_repo_is_not_configured() {
    let cfg = batch_configs(
        vec![
            entry("repo/x", 1, "test/repos/x"),
            TierRepoEntry {
                enabled: Some(false),
                ..entry("repo/y", 2, "test/repos/y")
            },
        ],
        &[],
    );
    assert!(cfg.is_enabled("repo/x"));
    assert!(!cfg.is_disabled("repo/x"));
    assert!(!cfg.is_enabled("repo/y"));
    assert!(cfg.is_disabled("repo/y"));
    assert!(!cfg.is_enabled("repo/z"));
    assert!(!cfg.is_disabled("repo/z"));
    assert!(cfg.repo_handles.read().unwrap().is_empty());
}

// A repo outside the job's scope is not in its manifest: it is neither
// configured nor loaded, even when asked for.
#[mononoke::test]
fn test_scope_narrows_the_manifest() {
    let x = valid_repo_spec_json(1, "repo/x");
    let y = valid_repo_spec_json(2, "repo/y");
    let cfg = scoped_configs(
        vec![
            entry("repo/x", 1, "test/repos/x"),
            entry("repo/y", 2, "test/repos/y"),
        ],
        &[("test/repos/x", x.as_str()), ("test/repos/y", y.as_str())],
        Some(RepoScope::Matching(Regex::new("^repo/x$").unwrap())),
    );

    let manifest = cfg.manifest().expect("a manifest");
    let names: Vec<&str> = manifest
        .repos()
        .iter()
        .map(|entry| entry.repo_name.as_str())
        .collect();
    assert_eq!(names, ["repo/x"]);
    assert_eq!(cfg.enabled_repo_names(), vec!["repo/x".to_string()]);
    assert!(cfg.is_enabled("repo/x"));
    assert!(!cfg.is_enabled("repo/y"));

    assert!(cfg.read_repo_config("repo/y").is_err());
    assert!(cfg.get_or_load_repo_config("repo/y").is_err());
    assert!(!cfg.repo_handles.read().unwrap().contains_key("repo/y"));
}

// A spec whose repo id is not the one the manifest gives its repo is refused,
// whether the repo is loaded or only read.
#[mononoke::test]
fn test_spec_with_another_repo_id_is_refused() {
    let x = valid_repo_spec_json(2, "repo/x");
    let cfg = batch_configs(
        vec![entry("repo/x", 1, "test/repos/x")],
        &[("test/repos/x", x.as_str())],
    );

    let errors = [
        cfg.get_or_load_repo_config("repo/x")
            .expect_err("a load refuses the spec"),
        cfg.read_repo_config("repo/x")
            .expect_err("a read refuses the spec"),
    ];
    for err in errors {
        assert!(
            err.chain().any(|cause| matches!(
                cause.downcast_ref::<ConfigurationError>(),
                Some(ConfigurationError::RepoIdMismatch {
                    manifest_repo_id,
                    spec_repo_id,
                    ..
                }) if manifest_repo_id.id() == 1 && spec_repo_id.id() == 2
            )),
            "{err:#}"
        );
    }
    assert!(!cfg.repo_configs.load().repos.contains_key("repo/x"));
}

// A repo still subscribed after the manifest dropped it is neither read nor
// loaded: a spec is parsed only as a manifest lists its repo.
#[mononoke::test]
fn test_subscribed_repo_the_manifest_dropped_is_refused() {
    let x = valid_repo_spec_json(1, "repo/x");
    let mut cfg = batch_configs(
        vec![entry("repo/x", 1, "test/repos/x")],
        &[("test/repos/x", x.as_str())],
    );
    cfg.load_repo_config_handle("repo/x")
        .expect("repo/x is subscribed");
    let dropped = TierManifest {
        storage: HashMap::from([(TEST_STORAGE.to_string(), test_raw_storage_config())]),
        ..Default::default()
    };
    cfg.manifest_source = Some(Arc::new(ManifestSource::tier(
        ConfigHandle::from_json(&serde_json::to_string(&dropped).unwrap()).unwrap(),
    )));

    let errors = [
        cfg.read_repo_config("repo/x")
            .expect_err("a read refuses the repo"),
        cfg.get_or_load_repo_config("repo/x")
            .expect_err("a load refuses the repo"),
    ];
    for err in errors {
        assert!(
            err.chain().any(|cause| matches!(
                cause.downcast_ref::<ConfigurationError>(),
                Some(ConfigurationError::RepoNotInManifest(name)) if name == "repo/x"
            )),
            "{err:#}"
        );
    }
}

// A scope of names narrows the manifest to the repos it names, and refuses a
// name no repo has.
#[mononoke::test]
fn test_scope_of_names() {
    let named = |names: &[&str]| {
        RepoScope::Named(Arc::new(
            names.iter().map(|name| name.to_string()).collect(),
        ))
    };
    let entries = || {
        vec![
            entry("repo/x", 1, "test/repos/x"),
            entry("repo/y", 2, "test/repos/y"),
            entry("repo/z", 3, "test/repos/z"),
        ]
    };
    let cfg = scoped_configs(entries(), &[], Some(named(&["repo/x", "repo/z"])));

    let mut served = cfg.enabled_repo_names();
    served.sort();
    assert_eq!(served, vec!["repo/x".to_string(), "repo/z".to_string()]);
    assert!(cfg.is_enabled("repo/z"));
    assert!(!cfg.is_enabled("repo/y"));

    let manifest = TierManifest {
        repos: entries(),
        ..Default::default()
    };
    let store = make_store(&[(
        "test/manifest",
        serde_json::to_string(&manifest).unwrap().as_str(),
    )]);
    let source = ManifestSource::tier(
        store
            .get_config_handle::<TierManifest>("test/manifest".to_string())
            .unwrap(),
    );
    let err = narrowed(source, Some(named(&["repo/x", "repo/w", "repo/v"])))
        .err()
        .expect("repo/w and repo/v are not configured");
    assert_eq!(
        err.to_string(),
        "The repo filter names repos that are not configured: repo/v, repo/w"
    );
}

// The enabled repos leave out disabled ones, which are still configured, both
// in a manifest and in static configs.
#[mononoke::test]
fn test_enabled_repo_names_leave_out_disabled_repos() {
    let cfg = batch_configs(
        vec![
            entry("repo/x", 1, "test/repos/x"),
            TierRepoEntry {
                enabled: Some(false),
                ..entry("repo/y", 2, "test/repos/y")
            },
        ],
        &[],
    );
    assert_eq!(cfg.enabled_repo_names(), vec!["repo/x".to_string()]);
    let mut configured = cfg.configured_repo_names();
    configured.sort();
    assert_eq!(configured, vec!["repo/x".to_string(), "repo/y".to_string()]);

    let config = |id: i32, enabled: bool| RepoConfig {
        repoid: RepositoryId::new(id),
        enabled,
        ..Default::default()
    };
    let cfg = MononokeConfigs::new_static(
        RepoConfigs::new(
            HashMap::from([
                ("repo/x".to_string(), config(1, true)),
                ("repo/y".to_string(), config(2, false)),
            ]),
            CommonConfig::default(),
        ),
        StorageConfigs {
            storage: HashMap::new(),
        },
    );
    assert_eq!(cfg.enabled_repo_names(), vec!["repo/x".to_string()]);
    let mut configured = cfg.configured_repo_names();
    configured.sort();
    assert_eq!(configured, vec!["repo/x".to_string(), "repo/y".to_string()]);
}

// Subscriptions should be the shallow repos of the manifest and the repos held;
// a stray subscription and a missing one both show as drift.
#[mononoke::test]
fn test_subscription_drift() {
    let specs: Vec<(String, String)> = ["a", "b", "c", "d"]
        .iter()
        .enumerate()
        .map(|(i, name)| {
            (
                format!("test/repos/{name}"),
                valid_repo_spec_json(i as i32 + 1, name),
            )
        })
        .collect();
    let paths: Vec<(&str, &str)> = specs
        .iter()
        .map(|(path, spec)| (path.as_str(), spec.as_str()))
        .collect();
    let shallow = |name: &str, id| TierRepoEntry {
        is_deep_sharded: false,
        ..entry(name, id, &format!("test/repos/{name}"))
    };
    let cfg = scoped_configs(
        vec![
            shallow("a", 1),
            shallow("b", 2),
            entry("c", 3, "test/repos/c"),
            entry("d", 4, "test/repos/d"),
        ],
        &paths,
        Some(RepoScope::Matching(Regex::new("^[acd]$").unwrap())),
    );
    for name in ["a", "c", "d"] {
        cfg.load_repo_config_handle(name).unwrap();
    }
    let held = HashSet::from(["c".to_string(), "gone".to_string()]);

    assert_eq!(
        cfg.subscription_drift(&held),
        Some(SubscriptionDrift {
            subscriptions: 3,
            missing: vec![],
            extra: vec!["d".to_string()],
        }),
        "d is deep-sharded and not held; b, and gone, held after it left the \
         manifest, have no spec to subscribe"
    );

    // Releasing d ends its subscription; a subscription to a that is lost,
    // as a bug might lose it, shows as missing.
    cfg.remove_repo_config_handle("d");
    cfg.repo_handles.write().unwrap().remove("a");
    assert_eq!(
        cfg.subscription_drift(&held),
        Some(SubscriptionDrift {
            subscriptions: 1,
            missing: vec!["a".to_string()],
            extra: vec![],
        }),
        "a is shallow and in the manifest"
    );
}

// Reading configs subscribes to nothing: a subscribed repo is read from the
// cache, another through a spec read that is not kept.
#[mononoke::test]
fn test_read_repo_configs_subscribes_nothing() {
    let x = valid_repo_spec_json(1, "repo/x");
    let y = valid_repo_spec_json(2, "repo/y");
    let cfg = batch_configs(
        vec![
            entry("repo/x", 1, "test/repos/x"),
            entry("repo/y", 2, "test/repos/y"),
        ],
        &[("test/repos/x", x.as_str()), ("test/repos/y", y.as_str())],
    );
    cfg.get_or_load_repo_config("repo/x").unwrap();

    let outcome = cfg.read_repo_configs_checked(&[
        "repo/x".to_string(),
        "repo/y".to_string(),
        "repo/z".to_string(),
    ]);
    let mut loaded: Vec<(String, i32)> = outcome
        .loaded
        .iter()
        .map(|(name, config)| (name.clone(), config.repoid.id()))
        .collect();
    loaded.sort();
    assert_eq!(
        loaded,
        vec![("repo/x".to_string(), 1), ("repo/y".to_string(), 2)]
    );
    assert_eq!(outcome.failed.len(), 1, "repo/z is not configured");
    let handles = cfg.repo_handles.read().unwrap();
    assert!(handles.contains_key("repo/x"));
    assert!(!handles.contains_key("repo/y"));
    assert!(!cfg.repo_configs.load().repos.contains_key("repo/y"));
}

// Releasing a deep-sharded repo, as ShardManager's drop does, ends its
// subscription; a repo the manifest sync subscribes keeps it, so a later change,
// such as re-enabling it, is still seen.
#[mononoke::test]
fn test_remove_repo_config_handle_keeps_synced_repos() {
    let deep = valid_repo_spec_json(1, "deep");
    let shallow = valid_repo_spec_json(2, "shallow");
    let cfg = batch_configs(
        vec![
            entry("deep", 1, "test/repos/deep"),
            TierRepoEntry {
                is_deep_sharded: false,
                ..entry("shallow", 2, "test/repos/shallow")
            },
        ],
        &[
            ("test/repos/deep", deep.as_str()),
            ("test/repos/shallow", shallow.as_str()),
        ],
    );
    cfg.get_or_load_repo_config("deep").unwrap();
    cfg.get_or_load_repo_config("shallow").unwrap();

    cfg.remove_repo_config_handle("deep");
    cfg.remove_repo_config_handle("shallow");

    let handles = cfg.repo_handles.read().unwrap();
    assert!(!handles.contains_key("deep"));
    assert!(!cfg.repo_configs.load().repos.contains_key("deep"));
    assert!(handles.contains_key("shallow"));
    assert!(cfg.repo_configs.load().repos.contains_key("shallow"));
}

// --- Forced refresh ---

/// Counts the updates a receiver is notified of.
#[derive(Default)]
struct CountingReceiver {
    bulk: std::sync::atomic::AtomicUsize,
    per_repo: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl ConfigUpdateReceiver for CountingReceiver {
    async fn apply_update(&self, _: Arc<RepoConfigs>, _: Arc<StorageConfigs>) -> Result<()> {
        self.bulk.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }

    async fn apply_repo_update(&self, _: &str, _: &RepoConfig) -> Result<()> {
        self.per_repo
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
}

impl CountingReceiver {
    fn counts(&self) -> (usize, usize) {
        (
            self.bulk.load(std::sync::atomic::Ordering::SeqCst),
            self.per_repo.load(std::sync::atomic::Ordering::SeqCst),
        )
    }
}

// A forced refresh applies spec and manifest edits without waiting for the
// poller, and notifies receivers before it returns.
#[mononoke::test]
fn test_refresh_now_applies_edits_before_returning() {
    let spec_path = "test/repos/good";
    let manifest = |trusted_tier: &str| {
        serde_json::to_string(&TierManifest {
            repos: vec![TierRepoEntry {
                is_deep_sharded: false,
                ..entry("good", 1, spec_path)
            }],
            storage: test_storage_map(),
            common: test_raw_common_config(trusted_tier),
            ..Default::default()
        })
        .unwrap()
    };
    let source = Arc::new(TestSource::new());
    source.insert_config(
        TEST_MANIFEST_PATH,
        &manifest("old_tier"),
        ModificationTime::UnixTimestamp(0),
    );
    source.insert_config(
        spec_path,
        &marked_repo_spec_json(1, "good", "old_acl"),
        ModificationTime::UnixTimestamp(0),
    );
    // Polled hourly, so only a forced refresh picks the edits up.
    let store = ConfigStore::new(source.clone(), Duration::from_secs(3600), None);
    let rt = test_runtime();
    let cfg = MononokeConfigs::new(TEST_TIER, None, &store, rt.handle().clone(), None)
        .expect("manifest mode must construct");
    let receiver = Arc::new(CountingReceiver::default());
    cfg.register_for_update(receiver.clone());
    let acl = |cfg: &MononokeConfigs| {
        cfg.repo_configs()
            .get("good")
            .and_then(|config| config.hipster_acl.clone())
    };
    let tier = |cfg: &MononokeConfigs| {
        cfg.repo_configs()
            .common
            .trusted_parties_hipster_tier
            .clone()
    };

    rt.block_on(cfg.refresh_now()).expect("refreshes");
    assert_eq!(
        acl(&cfg).as_deref(),
        Some("old_acl"),
        "the bootstrap is applied"
    );
    let (bulk, per_repo) = receiver.counts();

    for (path, content) in [
        (spec_path, marked_repo_spec_json(1, "good", "new_acl")),
        (TEST_MANIFEST_PATH, manifest("new_tier")),
    ] {
        source.insert_config(path, &content, ModificationTime::UnixTimestamp(1));
        source.insert_to_refresh(path.to_string());
    }
    assert_eq!(
        acl(&cfg).as_deref(),
        Some("old_acl"),
        "nothing polled the edits"
    );

    rt.block_on(cfg.refresh_now()).expect("refreshes");
    assert_eq!(acl(&cfg).as_deref(), Some("new_acl"));
    assert_eq!(tier(&cfg).as_deref(), Some("new_tier"));
    let (bulk_after, per_repo_after) = receiver.counts();
    assert!(bulk_after > bulk, "the manifest change was notified");
    assert!(per_repo_after > per_repo, "the spec change was notified");
}

// A forced refresh reports an edit it could not apply, and the previous
// config stays in use until the edit is fixed.
#[mononoke::test]
fn test_refresh_now_reports_an_edit_it_could_not_apply() {
    let spec_path = "test/repos/good";
    let source = Arc::new(TestSource::new());
    source.insert_config(
        TEST_MANIFEST_PATH,
        &serde_json::to_string(&TierManifest {
            repos: vec![TierRepoEntry {
                is_deep_sharded: false,
                ..entry("good", 1, spec_path)
            }],
            storage: test_storage_map(),
            common: test_raw_common_config("tier"),
            ..Default::default()
        })
        .unwrap(),
        ModificationTime::UnixTimestamp(0),
    );
    source.insert_config(
        spec_path,
        &marked_repo_spec_json(1, "good", "old_acl"),
        ModificationTime::UnixTimestamp(0),
    );
    // Polled hourly, so only a forced refresh picks the edits up.
    let store = ConfigStore::new(source.clone(), Duration::from_secs(3600), None);
    let rt = test_runtime();
    let cfg = MononokeConfigs::new(TEST_TIER, None, &store, rt.handle().clone(), None)
        .expect("manifest mode must construct");
    let acl = |cfg: &MononokeConfigs| {
        cfg.repo_configs()
            .get("good")
            .and_then(|config| config.hipster_acl.clone())
    };
    rt.block_on(cfg.refresh_now()).expect("refreshes");

    let mut broken: RepoSpec =
        serde_json::from_str(&marked_repo_spec_json(1, "good", "new_acl")).unwrap();
    broken.repo_config = Some(RawRepoConfig {
        storage_config: Some("no_such_storage".to_string()),
        ..Default::default()
    });
    source.insert_config(
        spec_path,
        &spec_json(&broken),
        ModificationTime::UnixTimestamp(1),
    );
    source.insert_to_refresh(spec_path.to_string());
    let error = rt
        .block_on(cfg.refresh_now())
        .expect_err("a spec naming a missing storage is rejected");
    assert!(
        format!("{error:#}").contains("The spec of good does not parse"),
        "the error names the spec: {error:#}"
    );
    assert_eq!(acl(&cfg).as_deref(), Some("old_acl"), "the old spec stays");

    source.insert_config(
        spec_path,
        &marked_repo_spec_json(1, "good", "fixed_acl"),
        ModificationTime::UnixTimestamp(2),
    );
    source.insert_to_refresh(spec_path.to_string());
    rt.block_on(cfg.refresh_now())
        .expect("the fixed spec applies");
    assert_eq!(acl(&cfg).as_deref(), Some("fixed_acl"));
}

#[mononoke::test]
fn test_refresh_now_of_static_configs_is_a_no_op() {
    test_runtime()
        .block_on(empty_configs().refresh_now())
        .expect("static configs have nothing to re-read");
}
