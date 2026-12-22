/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! `MononokeConfigs` — the per-service entry point for fetching repo configs
//! and registering for config-update notifications.
//!
//! Internal organization:
//! - [`ConfigUpdateReceiver`] trait is in `receiver`
//! - The unified watcher task (single tokio task that owns the config source —
//!   the tier manifest or deployment — plus the per-repo control channel and
//!   per-repo wait fan-in) is in `watcher`
//! - Where the repo list comes from, a tier manifest or one service's view of a
//!   deployment, is in `manifest_source`
//! - Where each repo's spec comes from, and whether that source keeps the repo
//!   served, is in `spec_provider`
//!
//! `MononokeConfigs` itself owns the `ArcSwap` state and the task handles.

mod manifest_source;
mod receiver;
mod spec_provider;
mod watcher;

use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::RwLock;
use std::time::Duration;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use arc_swap::ArcSwap;
use cached_config::ConfigStore;
use cached_config::ConfigVersionInfo;
use cloned::cloned;
use metaconfig_parser::ConfigFor;
use metaconfig_parser::ConfigRoot;
use metaconfig_parser::DeploymentLocation;
use metaconfig_parser::RepoConfigEntry;
use metaconfig_parser::RepoConfigs;
use metaconfig_parser::ServiceManifest;
use metaconfig_parser::StorageConfigs;
use metaconfig_parser::configerator_manifest_handle;
use metaconfig_parser::deployment_config_handle;
use metaconfig_types::RepoConfig;
use metaconfig_types::RepoConfigSource;
use mononoke_macros::mononoke;
use mononoke_types::RepositoryId;
use regex::Regex;
use repos::MononokeService;
use repos::RepoSpec;
use stats::prelude::*;
use tokio::runtime::Handle;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tracing::error;
use tracing::info;
use tracing::warn;

use crate::manifest_source::ManifestSource;
pub use crate::receiver::ConfigUpdateReceiver;
pub use crate::spec_provider::RepoSpecHandle;
use crate::spec_provider::find_unlisted;
use crate::spec_provider::unlisted_repos_enabled;
use crate::watcher::ConfigSource;
use crate::watcher::RepoHandleEvent;
use crate::watcher::liveness_updater;
use crate::watcher::move_repo_handles;
use crate::watcher::unified_config_watcher;

/// The configerator path of a tier's manifest.
pub fn tier_manifest_path(tier: &str) -> String {
    format!("scm/mononoke/repos/tiers/{tier}_manifest")
}

/// How often configs read from files on disk are checked for changes.
const FILE_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// Shorthand for a value swapped atomically via `arc_swap`. Used for the
/// stateful slots inside `MononokeConfigs` that receivers read.
pub(crate) type Swappable<T> = Arc<ArcSwap<T>>;

define_stats! {
    prefix = "mononoke.config_refresh";
    refresh_failure_count: timeseries(Average, Sum, Count),
    refresh_success_count: timeseries(Average, Sum, Count),
    liveness_count: timeseries(Average, Sum, Count),
    spurious_reload_suppressed: timeseries(Average, Sum, Count),
    merge_skipped_no_handle: timeseries(Average, Sum, Count),
    bulk_reload_spec_reused: timeseries(Sum),
    bulk_reload_spec_parsed: timeseries(Sum),
    per_repo_refresh_count: timeseries(Average, Sum, Count),
    per_repo_refresh_failure_count: timeseries(Average, Sum, Count),
    ensure_repo_handle_success_count: timeseries(Average, Sum, Count),
    ensure_repo_handle_failure_count: timeseries(Average, Sum, Count),
    manifest_common_parse_failure: timeseries(Average, Sum, Count),
    repo_spec_moved_count: timeseries(Sum),
    repo_spec_move_failure_count: timeseries(Sum),
    // Presence-keyed: emitted once per task on the manifest-backed path.
    tier_blob_skipped: timeseries(Average, Sum, Count),
}

/// The configs read for several repos, keeping each repo whose config failed
/// to parse, so callers can fail closed instead of silently serving fewer repos.
pub struct BatchLoadOutcome {
    /// Repos whose config was read.
    pub loaded: Vec<(String, RepoConfig)>,
    /// Repos whose `RepoSpec` failed to parse, with the parse error.
    pub failed: Vec<(String, anyhow::Error)>,
}

/// How this job's spec subscriptions compare with those it should hold.
#[derive(Debug, PartialEq, Eq)]
pub struct SubscriptionDrift {
    /// The subscriptions it holds.
    pub subscriptions: usize,
    /// Repos it should be subscribed to and is not, sorted.
    pub missing: Vec<String>,
    /// Repos it is subscribed to and should not be, sorted.
    pub extra: Vec<String>,
}

/// The `RepoSpec` subscriptions, by repo name.
pub(crate) type RepoHandles = RwLock<HashMap<String, RepoSpecHandle>>;

/// The repos a job serves: those its `--filter-repos` matches, or those its
/// `--filter-repo-name` names. Its manifest lists no others.
#[derive(Clone, Debug)]
pub enum RepoScope {
    /// The repos whose names match.
    Matching(Regex),
    /// The repos with these names.
    Named(Arc<HashSet<String>>),
}

impl RepoScope {
    /// Whether the repo named `repo_name` is in scope.
    pub(crate) fn includes(&self, repo_name: &str) -> bool {
        match self {
            Self::Matching(regex) => regex.is_match(repo_name),
            Self::Named(names) => names.contains(repo_name),
        }
    }

    /// Fails if the scope names a repo that `manifest` lacks.
    fn check_named(&self, manifest: &ServiceManifest) -> Result<()> {
        let Self::Named(names) = self else {
            return Ok(());
        };
        let mut unknown: Vec<&str> = names
            .iter()
            .filter(|name| manifest.repo(name).is_none())
            .map(String::as_str)
            .collect();
        unknown.sort();
        anyhow::ensure!(
            unknown.is_empty(),
            "The repo filter names repos that are not configured: {}",
            unknown.join(", ")
        );
        Ok(())
    }
}

/// `source`, narrowed to the repos `scope` includes when there is a scope.
/// Fails if `scope` names a repo the manifest lacks.
fn narrowed(source: ManifestSource, scope: Option<RepoScope>) -> Result<ManifestSource> {
    let Some(scope) = scope else {
        return Ok(source);
    };
    scope.check_named(&source.get())?;
    Ok(source.narrowed(scope))
}

/// Configuration provider and update notifier for all of Mononoke services
/// and jobs. The configurations provided by this struct are always up-to-date
/// with its source.
pub struct MononokeConfigs {
    repo_configs: Swappable<RepoConfigs>,
    storage_configs: Swappable<StorageConfigs>,
    update_receivers: Swappable<Vec<Arc<dyn ConfigUpdateReceiver>>>,
    maybe_config_updater: Option<JoinHandle<()>>,
    maybe_liveness_updater: Option<JoinHandle<()>>,
    // Per-repo split-loading fields
    manifest_source: Option<Arc<ManifestSource>>,
    repo_handles: Arc<RepoHandles>,
    config_store: Option<ConfigStore>,
    /// The store specs are read from: `config_store`, or a file store over a
    /// `--config` directory.
    repo_config_store: Option<ConfigStore>,
    /// The tier whose `tier_overrides` resolve repo configs: the tier, or the
    /// service's legacy tier when configs come from a deployment.
    tier_name: Option<String>,
    /// The service whose per-service settings resolve repo configs.
    settings_service: Option<MononokeService>,
    /// Sender side of the control channel that notifies `unified_config_watcher`
    /// when a new per-repo `ConfigUpdateWatcher<RepoSpec>` has been created
    /// (via sync_repo_handles or load_repo_config_handle) so it can be added
    /// to the watcher's `FuturesUnordered` set. `None` when split-loading is
    /// disabled.
    repo_handle_event_tx: Option<mpsc::UnboundedSender<RepoHandleEvent>>,
}

impl MononokeConfigs {
    /// Create a new instance of MononokeConfigs for `tier`, read through
    /// `config_store`: `scm/mononoke/repos/tiers/<tier>_manifest` plus the
    /// per-repo `RepoSpec` each manifest entry names, all watched for changes.
    /// With `repo_scope`, the manifest lists only the repos in it.
    /// Per-service settings resolve for `service`, the one the program declares.
    pub fn new(
        tier: &str,
        service: Option<MononokeService>,
        config_store: &ConfigStore,
        runtime_handle: Handle,
        repo_scope: Option<RepoScope>,
    ) -> Result<Self> {
        let manifest_handle =
            configerator_manifest_handle(&tier_manifest_path(tier), config_store)?;
        Self::from_source(
            narrowed(ManifestSource::tier(manifest_handle), repo_scope)?,
            tier.to_owned(),
            service,
            config_store,
            config_store.clone(),
            runtime_handle,
        )
    }

    /// Create a new instance of MononokeConfigs for the deployment at
    /// `location`, as `service` sees it: the repos that service serves, with
    /// their `RepoSpec`s from the same root, all watched for changes. With
    /// `repo_scope`, the manifest lists only the repos in it.
    pub fn new_from_deployment(
        location: &DeploymentLocation,
        service: MononokeService,
        config_store: &ConfigStore,
        runtime_handle: Handle,
        repo_scope: Option<RepoScope>,
    ) -> Result<Self> {
        let repo_config_store = match &location.root {
            ConfigRoot::ConfigStore => config_store.clone(),
            ConfigRoot::Directory(dir) => ConfigStore::file(
                true,
                dir.clone(),
                ConfigRoot::DIRECTORY_EXTENSION.to_owned(),
                FILE_POLL_INTERVAL,
            ),
        };
        let handle = deployment_config_handle(&location.config_path(), &repo_config_store)
            .with_context(|| format!("Failed to read the deployment at {location}"))?;
        let source = ManifestSource::deployment(handle, location.clone(), service)
            .with_context(|| format!("Failed to load the deployment at {location}"))?;
        let source = narrowed(source, repo_scope)?;
        let (service, tier) = source
            .deployment_service()
            .map(|(service, tier)| (service, tier.to_owned()))
            .context("A deployment source has a service")?;
        info!(
            "Loading the deployment at {location} as {service}, with repo configs resolved for \
             tier {tier}",
        );
        Self::from_source(
            source,
            tier,
            Some(service),
            config_store,
            repo_config_store,
            runtime_handle,
        )
    }

    fn from_source(
        source: ManifestSource,
        tier: String,
        settings_service: Option<MononokeService>,
        config_store: &ConfigStore,
        repo_config_store: ConfigStore,
        runtime_handle: Handle,
    ) -> Result<Self> {
        let update_receivers = Arc::new(ArcSwap::from_pointee(vec![]));

        // The manifest is the sole source of common/storage; fail closed at startup.
        let manifest = source.get();
        let (common, storage) = manifest
            .parse_common_and_storage()
            .context("common/storage could not be parsed from the manifest; refusing to start")?;
        STATS::tier_blob_skipped.add_value(1);
        // Repos load on demand.
        let storage_configs = Arc::new(ArcSwap::from_pointee(storage));
        let repo_configs = Arc::new(ArcSwap::from_pointee(RepoConfigs::new(
            HashMap::new(),
            common,
        )));
        let source = Arc::new(source);

        let repo_handles = Arc::new(RwLock::new(HashMap::new()));

        // Control channel for the per-repo arm of unified_config_watcher: a
        // single registration channel avoids the duplicate-registration race a
        // seed loop would have.
        let (repo_handle_event_tx, repo_handle_event_rx) = mpsc::unbounded_channel();
        let repo_handle_event_tx = Some(repo_handle_event_tx);

        let config_source = ConfigSource {
            manifest: source.clone(),
            tier: tier.clone(),
            service: settings_service,
        };

        let maybe_liveness_updater = Some(runtime_handle.spawn(liveness_updater()));

        let maybe_config_updater = {
            cloned!(
                repo_handles,
                repo_configs,
                storage_configs,
                update_receivers,
                repo_config_store,
            );
            Some(runtime_handle.spawn(unified_config_watcher(
                config_source,
                repo_handles,
                repo_config_store,
                repo_configs,
                storage_configs,
                update_receivers,
                Some(repo_handle_event_rx),
            )))
        };

        Ok(Self {
            repo_configs,
            storage_configs,
            update_receivers,
            maybe_config_updater,
            maybe_liveness_updater,
            manifest_source: Some(source),
            repo_handles,
            config_store: Some(config_store.clone()),
            repo_config_store: Some(repo_config_store),
            tier_name: Some(tier),
            settings_service,
            repo_handle_event_tx,
        })
    }

    /// Creates an instance backed by fixed in-memory configurations.
    pub fn new_static(repo_configs: RepoConfigs, storage_configs: StorageConfigs) -> Self {
        Self {
            repo_configs: Arc::new(ArcSwap::from_pointee(repo_configs)),
            storage_configs: Arc::new(ArcSwap::from_pointee(storage_configs)),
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

    /// Compares this job's subscriptions with those it should hold: one for
    /// each shallow manifest repo, and one for each manifest repo `held` names
    /// (a held repo that left the manifest has no spec to follow). A difference
    /// that lasts is a repo that misses edits to its spec, or one subscribed for
    /// nothing. `None` without a manifest.
    pub fn subscription_drift(&self, held: &HashSet<String>) -> Option<SubscriptionDrift> {
        let manifest = self.manifest()?;
        let subscribed: HashSet<String> = match self.repo_handles.read() {
            Ok(handles) => handles.keys().cloned().collect(),
            Err(e) => {
                error!("repo_handles lock poisoned while checking subscriptions: {e}");
                return None;
            }
        };
        let mut expected: HashSet<String> = held
            .iter()
            .filter(|name| manifest.repo(name).is_some())
            .cloned()
            .collect();
        expected.extend(
            manifest
                .repos()
                .iter()
                .filter(|entry| !entry.is_deep_sharded)
                .map(|entry| entry.repo_name.clone()),
        );
        let sorted = |names: HashSet<&String>| {
            let mut names: Vec<String> = names.into_iter().cloned().collect();
            names.sort();
            names
        };
        Some(SubscriptionDrift {
            subscriptions: subscribed.len(),
            missing: sorted(expected.difference(&subscribed).collect()),
            extra: sorted(subscribed.difference(&expected).collect()),
        })
    }

    /// Whether `repo_name` is configured and enabled, whether or not it is
    /// loaded here.
    pub fn is_enabled(&self, repo_name: &str) -> bool {
        match self.manifest_enabled(repo_name) {
            Some(enabled) => enabled,
            None => self
                .repo_configs
                .load()
                .get(repo_name)
                .is_some_and(|config| config.enabled),
        }
    }

    /// Whether the manifest records `repo_name` as disabled.
    pub fn is_disabled(&self, repo_name: &str) -> bool {
        self.manifest_enabled(repo_name) == Some(false)
    }

    /// Whether the manifest's entry for `repo_name` is enabled; `None` if the
    /// manifest has no entry for it, or there is no manifest.
    fn manifest_enabled(&self, repo_name: &str) -> Option<bool> {
        self.manifest()?
            .repo(repo_name)
            .map(|entry| entry.enabled != Some(false))
    }

    /// The latest repo configs fetched from the underlying configuration store.
    pub fn repo_configs(&self) -> Arc<RepoConfigs> {
        // Load full since there could be lots of calls to repo_configs.
        self.repo_configs.load_full()
    }

    /// The latest storage configs fetched from the underlying configuration store.
    pub fn storage_configs(&self) -> Arc<StorageConfigs> {
        // Load full since there could be lots of calls to storage_configs.
        self.storage_configs.load_full()
    }

    /// Returns the ConfigStore, if available (configerator-backed configs only).
    pub fn config_store(&self) -> Option<&ConfigStore> {
        self.config_store.as_ref()
    }

    /// The store in which a manifest entry's `config_path` names its spec.
    pub fn repo_config_store(&self) -> Option<&ConfigStore> {
        self.repo_config_store.as_ref()
    }

    /// The deployment this job's current manifest came from and where it was
    /// read from; `None` when configs come from a tier.
    pub fn deployment(&self) -> Option<(DeploymentLocation, Arc<repos::Deployment>)> {
        self.manifest_source
            .as_ref()
            .and_then(|source| source.applied_deployment())
    }

    /// The current manifest: the tier's, or this service's view of the
    /// deployment. `None` for static configs.
    pub fn manifest(&self) -> Option<Arc<ServiceManifest>> {
        self.manifest_source.as_ref().map(|source| source.get())
    }

    /// The service whose view of a deployment this job loaded; `None` when
    /// configs come from a tier.
    pub fn service(&self) -> Option<MononokeService> {
        self.manifest_source
            .as_ref()
            .and_then(|source| source.deployment_service())
            .map(|(service, _)| service)
    }

    /// Configerator version of the config this task's manifest came from. A
    /// refused deployment change is not reported.
    pub fn manifest_version(&self) -> Option<String> {
        self.manifest_source
            .as_ref()
            .and_then(|source| source.version())
    }

    /// The tier whose `tier_overrides` resolve repo configs: for a deployment,
    /// the service's legacy tier.
    pub fn tier_name(&self) -> Option<&str> {
        self.tier_name.as_deref()
    }

    /// The service whose per-service settings resolve repo configs: the
    /// deployment service, or the service the program declares.
    pub fn settings_service(&self) -> Option<MononokeService> {
        self.settings_service
    }

    /// The live per-repo `RepoSpec` read straight from its subscribed config
    /// handle (bypassing the bulk config cache), so the reconcile controller sees
    /// current desired state for drift detection, with where that spec came
    /// from, for a repo built from it. Returns `None` when the repo has no
    /// subscribed handle (not split-loaded, or not yet subscribed) — callers
    /// must treat that as "unknown", never "drop".
    pub fn live_repo_spec(&self, repo_name: &str) -> Option<(Arc<RepoSpec>, RepoConfigSource)> {
        self.repo_handles
            .read()
            .ok()?
            .get(repo_name)
            .map(|subscription| {
                let (spec, version_info) = subscription.handle.get_with_version();
                (spec, source_of(version_info))
            })
    }

    /// Where the config of a repo in [`Self::repo_configs`] came from.
    pub fn repo_config_source(&self, repo_name: &str) -> RepoConfigSource {
        self.repo_configs
            .load()
            .get_with_source(repo_name)
            .map(|(_, source)| source.clone())
            .unwrap_or_default()
    }

    /// Re-reads this job's configs now instead of at the next poll, and returns
    /// once every change read has been applied and its receivers notified, or
    /// with an error naming the changes that were rejected.
    /// For tools and tests that wait for an edit to take effect; static
    /// configs have nothing to re-read.
    pub async fn refresh_now(&self) -> Result<()> {
        let (Some(store), Some(events)) = (
            self.repo_config_store.clone(),
            self.repo_handle_event_tx.as_ref(),
        ) else {
            return Ok(());
        };
        // The store holds the manifest's handle for as long as this job runs,
        // so the update never waits for a first handle to be registered.
        mononoke::spawn_blocking(move || store.force_update_configs())
            .await
            .context("Failed to re-read the configs")?;
        let (applied_tx, applied_rx) = oneshot::channel();
        events
            .send(RepoHandleEvent::Flush(applied_tx))
            .map_err(|_| anyhow!("The config watcher has stopped"))?;
        applied_rx
            .await
            .context("The config watcher stopped before applying the configs")?
    }

    /// Register an instance of ConfigUpdateReceiver to receive notifications of updates to
    /// the underlying configs which can then be used to perform further actions. Note that
    /// the operation performed by the ConfigUpdateReceiver should not be too long running.
    ///
    /// Thread-safe: uses `rcu` so concurrent registrations from multiple
    /// services don't lose entries to a load-modify-store race.
    pub fn register_for_update(&self, update_receiver: Arc<dyn ConfigUpdateReceiver>) {
        self.update_receivers.rcu(|current| {
            let mut next: Vec<Arc<dyn ConfigUpdateReceiver>> = (**current).clone();
            next.push(update_receiver.clone());
            next
        });
    }

    /// Ends the subscription of a repo the job no longer holds, unless the
    /// manifest sync subscribes it, so a later change such as re-enabling it is
    /// seen. Returns the removed handle, whose drop ends the subscription, so a
    /// caller holding a lock can drop it once it has released the lock.
    /// No-op if no handle is held.
    pub fn remove_repo_config_handle(&self, repo_name: &str) -> Option<RepoSpecHandle> {
        if self.syncs_repo(repo_name) {
            return None;
        }
        let handle = match self.repo_handles.write() {
            Ok(mut handles) => handles.remove(repo_name),
            Err(e) => {
                error!("repo_handles lock poisoned while removing {repo_name}: {e}");
                None
            }
        };
        // Evict the cached config only with the handle, so a later get_or_load
        // re-parses from a fresh handle instead of serving stale config
        // (S685134); a static config has no handle and stays.
        if handle.is_some() {
            info!("Removed config handle for repo: {repo_name}");
            if self.repo_configs.load().repos.contains_key(repo_name) {
                self.repo_configs.rcu(|current| {
                    let mut next = (**current).clone();
                    next.remove_repo(repo_name);
                    next
                });
            }
        }
        handle
    }

    /// Whether the manifest sync keeps `repo_name` subscribed: it is in the
    /// manifest and not deep-sharded.
    fn syncs_repo(&self, repo_name: &str) -> bool {
        let Some(manifest) = self.manifest() else {
            return false;
        };
        manifest
            .repo(repo_name)
            .is_some_and(|entry| !entry.is_deep_sharded)
    }

    /// Moves each subscribed repo whose manifest entry names another spec path
    /// to that path, as a manifest change does. A spec not yet readable at its
    /// new path is retried by the next call. Returns the repos that moved.
    pub fn follow_moved_repo_specs(&self) -> Result<Vec<String>> {
        let (Some(manifest_source), Some(config_store)) = (
            self.manifest_source.as_ref(),
            self.repo_config_store.as_ref(),
        ) else {
            return Ok(Vec::new());
        };
        let moved = move_repo_handles(&manifest_source.get(), &self.repo_handles, config_store)?;
        let mut names = Vec::with_capacity(moved.len());
        for (repo_name, watcher) in moved {
            if let (Some(watcher), Some(tx)) = (watcher, self.repo_handle_event_tx.as_ref()) {
                if let Err(e) = tx.send(RepoHandleEvent::Added(repo_name.clone(), watcher)) {
                    warn!("Failed to send Added event for {repo_name}: {e}");
                }
            }
            if self.repo_configs.load().repos.contains_key(&repo_name) {
                match self.load_and_parse_repo_config(&repo_name) {
                    Ok((config, source)) => {
                        self.repo_configs.rcu(|current| {
                            let mut next = (**current).clone();
                            next.insert_repo(
                                repo_name.clone(),
                                RepoConfigEntry {
                                    config: config.clone(),
                                    source: source.clone(),
                                },
                            );
                            next
                        });
                    }
                    Err(e) => {
                        STATS::repo_spec_move_failure_count.add_value(1);
                        error!(
                            "Failed to parse the moved spec of repo {repo_name}, \
                             keeping its cached config: {e:?}"
                        )
                    }
                }
            }
            names.push(repo_name);
        }
        Ok(names)
    }

    /// Subscribes each repo the manifest sync keeps subscribed but that has no
    /// subscription, such as one whose spec wasn't readable when the manifest
    /// first listed it. Returns the repos it subscribed.
    pub fn subscribe_missing_repo_specs(&self) -> Vec<String> {
        let Some(manifest) = self.manifest() else {
            return Vec::new();
        };
        let held: HashSet<String> = match self.repo_handles.read() {
            Ok(handles) => handles.keys().cloned().collect(),
            Err(e) => {
                warn!("repo_handles lock poisoned: {e}");
                return Vec::new();
            }
        };
        manifest
            .repos()
            .iter()
            .filter(|entry| !entry.is_deep_sharded && !held.contains(&entry.repo_name))
            .filter_map(
                |entry| match self.ensure_repo_config_handle(&entry.repo_name) {
                    Ok(()) => Some(entry.repo_name.clone()),
                    Err(e) => {
                        warn!(
                            "Failed to subscribe to the spec of {}: {e:#}",
                            entry.repo_name
                        );
                        None
                    }
                },
            )
            .collect()
    }

    /// Subscribes to a repo's spec, as [`Self::ensure_repo_config_handle`]
    /// does, failing if the repo is not in the manifest. Reached from
    /// ShardManager on_add_shard via `repos_manager::add_repo` ->
    /// `get_or_load_repo_config_and_source`; nothing in the sharding layer
    /// calls it directly.
    pub fn load_repo_config_handle(&self, repo_name: &str) -> Result<()> {
        self.manifest_source
            .as_ref()
            .context("No manifest handle available")?;
        self.ensure_repo_config_handle(repo_name)?;
        anyhow::ensure!(
            self.repo_handles
                .read()
                .map_err(|e| anyhow!("repo_handles lock poisoned: {e}"))?
                .contains_key(repo_name),
            "Repo {repo_name} is not in the manifest, or its subscription was removed concurrently"
        );
        Ok(())
    }

    /// Subscribes to the spec of the repo called `name`, from the first
    /// source that has it. `None` when no source has it, and when there is
    /// no manifest (a static config).
    fn find_spec(&self, name: &str) -> Result<Option<RepoSpecHandle>> {
        let Some(manifest_source) = self.manifest_source.as_ref() else {
            return Ok(None);
        };
        let manifest = manifest_source.get();
        let Some(entry) = manifest.repo(name) else {
            let (Some(config_store), Some(tier)) =
                (self.config_store.as_ref(), self.tier_name.as_deref())
            else {
                return Ok(None);
            };
            if !unlisted_repos_enabled(name) {
                return Ok(None);
            }
            return Ok(find_unlisted(config_store, tier, name));
        };
        let config_store = self
            .repo_config_store
            .as_ref()
            .context("No config store available")?;
        RepoSpecHandle::listed(entry, config_store).map(Some)
    }

    /// The config of the repo called `name`, which the manifest does not
    /// list, if a source finds it by name: the knob is on for `name` and its
    /// entity serves this tier. Subscribes to its spec if so. With the knob off
    /// for `name`, or the manifest listing it, nothing is read.
    ///
    /// The entity is read on a blocking thread: Configerator fetches a path on
    /// its first read, and a missing entity keeps no subscription, so each
    /// call for it fetches again.
    pub async fn find_unlisted_repo(&self, name: &str) -> Result<Option<RepoConfig>> {
        if !self.has_repo_handle(name)? {
            let (Some(manifest), Some(config_store), Some(tier)) = (
                self.manifest(),
                self.config_store.clone(),
                self.tier_name.clone(),
            ) else {
                return Ok(None);
            };
            if manifest.repo(name).is_some() || !unlisted_repos_enabled(name) {
                return Ok(None);
            }
            let entity_name = name.to_owned();
            let Some(handle) =
                mononoke::spawn_blocking(move || find_unlisted(&config_store, &tier, &entity_name))
                    .await?
            else {
                return Ok(None);
            };
            self.add_repo_handle(name, handle)?;
        }
        let found = self
            .repo_handles
            .read()
            .map_err(|e| anyhow!("repo_handles lock poisoned: {e}"))?
            .get(name)
            .is_some_and(|subscription| subscription.source.decided_by_spec());
        if !found {
            return Ok(None);
        }
        self.get_or_load_repo_config(name).map(Some)
    }

    /// The repos found by name ([`Self::find_unlisted_repo`]) that the
    /// manifest does not list, that are still subscribed and that the knob
    /// still finds. A repo leaves once the manifest lists it, once its entity
    /// stops serving this tier, which ends its subscription, or once the knob
    /// is off for it.
    pub fn found_unlisted_repo_names(&self) -> Vec<String> {
        let manifest = self.manifest();
        let listed = |name: &str| manifest.as_ref().is_some_and(|m| m.repo(name).is_some());
        match self.repo_handles.read() {
            Ok(handles) => handles
                .iter()
                .filter(|(name, subscription)| {
                    subscription.source.decided_by_spec()
                        && !listed(name)
                        && unlisted_repos_enabled(name)
                })
                .map(|(name, _)| name.clone())
                .collect(),
            Err(e) => {
                warn!("repo_handles lock poisoned: {e}");
                Vec::new()
            }
        }
    }

    /// Idempotent best-effort subscription of a per-repo `ConfigHandle`.
    /// No-op when already registered, when there is no manifest, or when no
    /// spec source has the repo (a static config). Subscription failure of a
    /// listed repo is the only `Err` path. Closes the gap that caused
    /// S678887.
    pub fn ensure_repo_config_handle(&self, repo_name: &str) -> Result<()> {
        if self.has_repo_handle(repo_name)? {
            return Ok(());
        }

        let Some(handle) = self
            .find_spec(repo_name)
            .inspect_err(|_| {
                STATS::ensure_repo_handle_failure_count.add_value(1);
            })
            .context("ensure_repo_config_handle")?
        else {
            return Ok(());
        };
        self.add_repo_handle(repo_name, handle)
    }

    fn has_repo_handle(&self, repo_name: &str) -> Result<bool> {
        Ok(self
            .repo_handles
            .read()
            .map_err(|e| anyhow!("repo_handles lock poisoned: {e}"))?
            .contains_key(repo_name))
    }

    /// Keeps `handle` as the subscription of `repo_name`, unless a concurrent
    /// caller kept one first.
    fn add_repo_handle(&self, repo_name: &str, handle: RepoSpecHandle) -> Result<()> {
        let watcher = handle.handle.watcher();

        // Check-under-write-lock: if a concurrent caller won the race,
        // drop our handle — its configerator subscription cancels on Drop.
        let inserted = {
            let mut handles = self
                .repo_handles
                .write()
                .map_err(|e| anyhow!("repo_handles lock poisoned: {e}"))?;
            if handles.contains_key(repo_name) {
                false
            } else {
                handles.insert(repo_name.to_owned(), handle);
                true
            }
        };

        if inserted {
            STATS::ensure_repo_handle_success_count.add_value(1);
            // Send Added AFTER insert so handle_per_repo_fire's still_present check passes.
            match watcher {
                Ok(w) => {
                    if let Some(tx) = self.repo_handle_event_tx.as_ref() {
                        if let Err(e) = tx.send(RepoHandleEvent::Added(repo_name.to_owned(), w)) {
                            warn!("Failed to send Added event for {repo_name}: {e}");
                        }
                    }
                }
                Err(e) => {
                    warn!(
                        "Failed to create watcher for {repo_name}, per-repo hot-reload \
                         disabled until restart: {e:?}"
                    );
                }
            }
        }
        Ok(())
    }

    /// Load a repo config on-demand. Checks the repo_configs cache first,
    /// falls back to loading from the TierManifest via ConfigHandle.
    pub fn get_or_load_repo_config(&self, repo_name: &str) -> Result<RepoConfig> {
        self.get_or_load_repo_config_and_source(repo_name)
            .map(|(config, _)| config)
    }

    /// [`Self::get_or_load_repo_config`] with where the config came from, both
    /// from the same snapshot.
    ///
    /// Thread-safe: uses `ArcSwap::rcu` for write serialization. The closure
    /// inside `rcu` runs at least once (possibly multiple times on CAS retry),
    /// so the expensive work — ConfigHandle subscription, RepoSpec parsing —
    /// happens once OUTSIDE the closure.
    pub fn get_or_load_repo_config_and_source(
        &self,
        repo_name: &str,
    ) -> Result<(RepoConfig, RepoConfigSource)> {
        // Subscribe before the cache lookup, so a cached repo is always
        // subscribed. S678887.
        self.ensure_repo_config_handle(repo_name)?;
        // Fast path: lock-free read from cache (static configs and repos
        // loaded before)
        if let Some((config, source)) = self.repo_configs.load().get_with_source(repo_name) {
            return Ok((config.clone(), source.clone()));
        }

        // Slow path: load from the manifest. Without a manifest or a config
        // store this fails, and the error is returned.
        let (repo_config, source) = self.load_and_parse_repo_config(repo_name)?;

        // Insert into cache via rcu. The closure is idempotent: on CAS retry
        // it re-runs against a fresher snapshot, and if a concurrent writer
        // (per-repo refresh, another get_or_load) already inserted this repo,
        // we keep their entry to avoid a redundant clone+store.
        self.repo_configs.rcu(|current| {
            let mut next = (**current).clone();
            if !next.repos.contains_key(repo_name) {
                next.insert_repo(
                    repo_name.to_owned(),
                    RepoConfigEntry {
                        config: repo_config.clone(),
                        source: source.clone(),
                    },
                );
            }
            next
        });

        // All paths leave the cache containing some entry for repo_name with
        // the same value (configs for one repo at one snapshot are
        // deterministic). Return what we parsed.
        Ok((repo_config, source))
    }

    /// Subscribe to a repo's ConfigHandle and parse its RepoSpec into a RepoConfig,
    /// with where it came from, for get_or_load_repo_config_and_source.
    fn load_and_parse_repo_config(
        &self,
        repo_name: &str,
    ) -> Result<(RepoConfig, RepoConfigSource)> {
        self.load_repo_config_handle(repo_name)?;
        let subscription = self
            .repo_handles
            .read()
            .map_err(|e| anyhow!("repo_handles lock poisoned: {e}"))?
            .get(repo_name)
            .context("handle not found after load")?
            .clone();
        let manifest = self
            .manifest()
            .context("manifest handle required for split-loading")?;
        self.parse_repo_spec_handle(&manifest, repo_name, &subscription)
    }

    /// Parses the spec `subscription` holds now for `repo_name`, resolved with
    /// `manifest`, with where it came from.
    fn parse_repo_spec_handle(
        &self,
        manifest: &ServiceManifest,
        repo_name: &str,
        subscription: &RepoSpecHandle,
    ) -> Result<(RepoConfig, RepoConfigSource)> {
        let (repo_spec, version_info) = subscription.handle.get_with_version();
        let tier = self
            .tier_name
            .as_deref()
            .context("tier_name required for split-loading")?;
        let repo_config = subscription.source.repo_config(
            manifest,
            repo_name,
            Arc::unwrap_or_clone(repo_spec),
            ConfigFor {
                tier: tier.to_owned(),
                service: self.settings_service,
            },
        )?;
        // Provenance comes only from the ConfigHandle accessor, never from thrift RepoSpec fields.
        Ok((repo_config, source_of(version_info)))
    }

    /// Reads and parses `repo_name`'s config without subscribing to its spec or
    /// caching the result, so a job can read a repo it does not hold. A repo
    /// that is subscribed is read from the cache, or else through its
    /// subscription; a static config comes from the cache.
    pub fn read_repo_config(&self, repo_name: &str) -> Result<RepoConfig> {
        self.read_repo_config_in_stages(self.manifest().as_deref(), repo_name)?
    }

    /// [`Self::read_repo_config`] as `manifest` lists the repo, failing in the
    /// outer `Result` when the spec can't be fetched and in the inner one when
    /// it doesn't parse.
    fn read_repo_config_in_stages(
        &self,
        manifest: Option<&ServiceManifest>,
        repo_name: &str,
    ) -> Result<Result<RepoConfig>> {
        let subscribed = self
            .repo_handles
            .read()
            .map_err(|e| anyhow!("repo_handles lock poisoned: {e}"))?
            .get(repo_name)
            .cloned();
        if let Some(subscription) = subscribed {
            if let Some(config) = self.repo_configs.load().get(repo_name) {
                return Ok(Ok(config.clone()));
            }
            let manifest = manifest.context("manifest handle required for split-loading")?;
            return Ok(self
                .parse_repo_spec_handle(manifest, repo_name, &subscription)
                .map(|(config, _)| config));
        }
        let listed = manifest.and_then(|manifest| Some((manifest, manifest.repo(repo_name)?)));
        let Some((manifest, entry)) = listed else {
            return self
                .repo_configs
                .load()
                .get(repo_name)
                .cloned()
                .map(Ok)
                .with_context(|| format!("Repo {repo_name} is not configured"));
        };
        let config_store = self
            .repo_config_store
            .as_ref()
            .context("No config store available")?;
        let subscription = RepoSpecHandle::listed(entry, config_store)?;
        Ok(self
            .parse_repo_spec_handle(manifest, repo_name, &subscription)
            .map(|(config, _)| config))
    }

    /// Reads the configs of `repo_names` as [`Self::read_repo_config`] does,
    /// without subscribing to any, keeping each failure.
    pub fn read_repo_configs_checked(&self, repo_names: &[String]) -> BatchLoadOutcome {
        let mut outcome = BatchLoadOutcome {
            loaded: Vec::new(),
            failed: Vec::new(),
        };
        for name in repo_names {
            match self.read_repo_config(name) {
                Ok(config) => outcome.loaded.push((name.clone(), config)),
                Err(e) => outcome.failed.push((name.clone(), e)),
            }
        }
        outcome
    }

    /// Every configured repo: those in the manifest, or the static configs
    /// when there is no manifest.
    pub fn configured_repo_names(&self) -> Vec<String> {
        self.configured_repo_names_in(self.manifest().as_deref())
    }

    /// [`Self::configured_repo_names`], as `manifest` lists them.
    fn configured_repo_names_in(&self, manifest: Option<&ServiceManifest>) -> Vec<String> {
        match manifest {
            Some(manifest) => manifest
                .repos()
                .iter()
                .map(|entry| entry.repo_name.clone())
                .collect(),
            None => self.repo_configs.load().repos.keys().cloned().collect(),
        }
    }

    /// The configured repos that are not disabled, deep-sharded ones included.
    pub fn enabled_repo_names(&self) -> Vec<String> {
        match self.manifest() {
            Some(manifest) => manifest
                .repos()
                .iter()
                .filter(|entry| entry.enabled != Some(false))
                .map(|entry| entry.repo_name.clone())
                .collect(),
            None => self
                .repo_configs
                .load()
                .repos
                .iter()
                .filter(|(_, entry)| entry.config.enabled)
                .map(|(name, _)| name.clone())
                .collect(),
        }
    }

    /// Reads every configured repo's config, including repos this job does not
    /// hold, as [`Self::read_repo_config`] does. Fails if a spec can't be
    /// fetched; repos whose spec fails to parse are logged and left out.
    pub fn read_all_repo_configs(&self) -> Result<Vec<(String, RepoConfig)>> {
        // The repos are listed and read from one manifest, so one it drops
        // meanwhile isn't a failure.
        let manifest = self.manifest();
        let mut configs = Vec::new();
        for name in self.configured_repo_names_in(manifest.as_deref()) {
            let read = self
                .read_repo_config_in_stages(manifest.as_deref(), &name)
                .with_context(|| format!("Failed to fetch the spec of repo {name}"))?;
            match read {
                Ok(config) => configs.push((name, config)),
                Err(e) => warn!("Failed to parse the config of repo {name}: {e:#}"),
            }
        }
        Ok(configs)
    }

    /// Ids of every configured repo, sorted: those in the manifest, or the
    /// static configs when there is no manifest. Reads no specs, so the result
    /// does not depend on which specs this task has loaded or could parse.
    pub fn configured_repo_ids(&self) -> Vec<RepositoryId> {
        let ids: BTreeSet<RepositoryId> = match self.manifest() {
            Some(manifest) => manifest
                .repos()
                .iter()
                .map(|entry| RepositoryId::new(entry.repo_id))
                .collect(),
            None => self
                .repo_configs
                .load()
                .iter()
                .map(|(_, config)| config.repoid)
                .collect(),
        };
        ids.into_iter().collect()
    }

    /// Load a repo config by repository ID. O(1) cache lookup via repos_by_id
    /// index, falls back to searching the manifest by repo_id.
    pub fn get_or_load_repo_config_by_id(&self, repo_id: i32) -> Result<(String, RepoConfig)> {
        // Fast path: O(1) lookup via repos_by_id index
        let current = self.repo_configs.load_full();
        if let Some((name, config)) = current.get_repo_config_by_raw_id(repo_id) {
            let name = name.clone();
            // See get_or_load_repo_config_and_source — S678887.
            self.ensure_repo_config_handle(&name)?;
            return Ok((name, config.clone()));
        }

        // Slow path: search manifest for repo_id.
        // If no manifest is available (e.g. integration tests, file-backed configs),
        // fall back to the original "unknown repoid" error.
        let manifest = match self.manifest_source.as_ref() {
            Some(source) => source.get(),
            None => anyhow::bail!("unknown repoid: RepositoryId({repo_id})"),
        };
        let entry = manifest
            .repos()
            .iter()
            .find(|e| e.repo_id == repo_id)
            .ok_or_else(|| anyhow!("unknown repoid: RepositoryId({repo_id})"))?;
        let config = self.get_or_load_repo_config(&entry.repo_name)?;
        Ok((entry.repo_name.clone(), config))
    }
}

impl Drop for MononokeConfigs {
    // If MononokeConfigs is getting dropped, then we need to terminate the updater
    // process as well.
    fn drop(&mut self) {
        // If the updater process exists, abort it.
        if let Some(updater_handle) = self.maybe_config_updater.as_ref() {
            updater_handle.abort();
        }
        // If the liveness updater process exists, abort it.
        if let Some(liveness_updater) = self.maybe_liveness_updater.as_ref() {
            liveness_updater.abort();
        }
    }
}

/// Where a config parsed from a config handle's current snapshot came from.
pub(crate) fn source_of(version_info: Option<ConfigVersionInfo>) -> RepoConfigSource {
    RepoConfigSource {
        version: version_info.map(|info| info.version),
        mutation_id: None,
    }
}

#[cfg(test)]
mod tests;
