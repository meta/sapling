/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::future::Future;
use std::hash::DefaultHasher;
use std::hash::Hash;
use std::hash::Hasher;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::Weak;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::task::Poll;
use std::time::Duration;
use std::time::Instant;

#[cfg(fbcode_build)]
use MononokeAppStats_ods3::Instrument_MononokeAppStats;
#[cfg(fbcode_build)]
use MononokeAppStats_ods3_types::MononokeAppStats;
use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::ensure;
use arc_swap::ArcSwap;
use async_trait::async_trait;
use config_reconcile::ConfigSource;
use config_reconcile::DesiredRepo;
use config_reconcile::ManifestEntry;
use config_reconcile::RepoGeneration;
use config_reconcile::RepoManager;
use config_reconcile::RepoState;
use config_reconcile::SharedGensSeen;
use config_reconcile::Splay;
use facet::AsyncBuildable;
use futures::FutureExt;
use futures::future::BoxFuture;
use futures::stream;
use futures::stream::StreamExt;
use futures::stream::TryStreamExt;
use itertools::Itertools;
use metaconfig_parser::ConfigFor;
use metaconfig_parser::RepoConfigs;
use metaconfig_parser::ServiceManifest;
use metaconfig_parser::SharedGenerations;
use metaconfig_parser::StorageConfigs;
use metaconfig_parser::spec_hash;
use metaconfig_types::CommitIdentityScheme;
use metaconfig_types::CommonConfig;
use metaconfig_types::CommonConfigRef;
use metaconfig_types::Redaction;
use metaconfig_types::RepoConfig;
use metaconfig_types::RepoConfigRef;
use metaconfig_types::RepoConfigSource;
use metaconfig_types::ShardedService;
use mononoke_api::Mononoke;
use mononoke_api::MononokeRepo;
use mononoke_configs::ConfigUpdateReceiver;
use mononoke_configs::MononokeConfigs;
use mononoke_macros::mononoke;
use mononoke_repos::MononokeRepos;
use mononoke_repos::RepoLoader;
use repo_factory::RepoFactory;
use repo_factory::RepoFactoryBuilder;
use repos::RepoSpec;
use scopeguard::ScopeGuard;
use serde::Serialize;
use serde_json::Value;
use stats::prelude::*;
use tokio::sync::Notify;
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;
use tokio_util::task::AbortOnDropHandle;
use tracing::debug;
use tracing::info;
use tracing::warn;

use crate::debug_socket::DebugCommands;
use crate::debug_socket::DebugRegistration;
use crate::debug_socket::ReloadError;

/// How many repos are built at once, at startup and per reconcile pass. Repo
/// construction is CPU-heavy, so this trades startup time against CPU spikes.
const REPOS_MANAGER_CONCURRENCY: usize = 30;

define_stats! {
    prefix = "mononoke.app";
    completion_duration_secs: timeseries(Average, Sum, Count),
    // Failed calls of add_repo or add_repo_for_service, one per call: a config
    // that does not load, or a build that fails, whether the call started the
    // build, joined it, or was served a failure held from it, or a repo removed
    // while it built. Through the Git server's rescue, the same failure also
    // counts in its repo_added_on_demand_failed.
    add_repo_failed: timeseries(Sum, Count),
    // The same failures for a repo registered unbuilt, when FactoryRepoLoader
    // builds it on its first request. Counted at most once per build attempt,
    // so a repo that never builds adds one per failed-build retry window.
    lazy_repo_build_failed: timeseries(Sum, Count),
    // Successful repo builds, aggregated over repos so idle repos add no series:
    // on first request via FactoryRepoLoader, and at assignment via add_repo.
    // Built repos reconcile unloaded because nothing used them for their idle
    // window (`LAZY_REPO_IDLE_UNLOAD_KNOB`).
    lazy_repo_unloaded: timeseries(Sum, Count),
    lazy_repo_build_duration_ms: histogram(250, 0, 120_000, Average, Count; P 50; P 90; P 99),
    add_repo_build_duration_ms: histogram(250, 0, 120_000, Average, Count; P 50; P 90; P 99),
    // A tier member a request asked for after startup, built on that request
    // (see `get_or_load_repo`), or that failed to load for it.
    repo_loaded_on_demand: timeseries(Rate, Sum),
    repo_load_on_demand_failed: timeseries(Rate, Sum),
    reconcile_applied: timeseries(Average, Sum, Count),
    // Repos reconcile would have rebuilt whose new config equals the one serving.
    reconcile_unchanged: timeseries(Average, Sum, Count),
    reconcile_dropped: timeseries(Average, Sum, Count),
    reconcile_failed_repos: timeseries(Average, Sum, Count),
    // Repo builds a reconcile pass gave up on after the build timeout.
    reconcile_build_timeouts: timeseries(Sum, Count),
    reconcile_tick_duration_ms: timeseries(Average, Sum, Count),
    // Loaded repos waiting for their splay offset after a shared-config change.
    // Sampled every pass, repeating the last count when a pass fails, so an
    // alert on it staying above zero catches repos that never rebuild.
    reconcile_deferred: timeseries(Average),
    tier_names_len: timeseries(Average),
    tier_names_manifest_len: timeseries(Average),
    // Per-task gauges, sampled on each reconcile tick: repos assigned to this
    // task (built or not) and those of them that are built.
    repos_assigned: timeseries(Average),
    repos_built: timeseries(Average),
    // Spec subscriptions held, and how many differ from those the task should
    // hold, sampled on each reconcile tick. An alert on drift staying above
    // zero, to catch a repo that misses edits to its spec, is planned in
    // T292398771.
    config_subscriptions: timeseries(Average),
    config_subscription_drift: timeseries(Average),
}

/// A manager of a MononokeRepos collection.
///
/// This allows repos to be added or removed from the MononokeRepos
/// collection.
///
/// Dropping the manager aborts the background config reconcile loop, and that
/// loop is the only path that rebuilds a served repo when its config changes.
/// A server must therefore keep its manager alive for as long as it serves
/// repos — in particular when it runs without ShardManager (e.g. locally),
/// where no `RepoShardedProcess` is constructed to hold it.
pub struct MononokeReposManager<Repo> {
    repos: Arc<MononokeRepos<Repo>>,
    configs: Arc<MononokeConfigs>,
    redaction_disabled: bool,
    // Builds the repos `add_repo` adds, through their slots.
    assignment_loader: Arc<FactoryRepoLoader<Repo>>,
    // Every repo of the manifest (name -> default identity scheme). Shared
    // with Mononoke<R> (read by list_repos) and with
    // MononokeConfigUpdateReceiver (which rebuilds it on each config update).
    repo_names_in_tier: Arc<ArcSwap<HashMap<String, CommitIdentityScheme>>>,
    // Holds all state a reconcile pass needs (per-repo state, spec-hash cache,
    // single-flight lock). Shared with the background loop.
    reconcile_driver: Arc<ReconcileDriver<Repo>>,
    // Background reconcile loop; aborted on Drop. None without split-loading.
    reconcile_loop_handle: Option<JoinHandle<()>>,
    // Keeps the `config` reload served while this manager lives.
    config_reload: Option<DebugRegistration>,
}

/// The repos a manager serves by itself: those reconcile builds and drops.
#[derive(Clone)]
pub(crate) enum ManagedRepos {
    /// Every repo of the job's manifest.
    Manifest,
    /// The repos the manager was opened for.
    Named(Arc<HashSet<String>>),
}

impl ManagedRepos {
    fn includes(&self, repo_name: &str) -> bool {
        match self {
            Self::Manifest => true,
            Self::Named(names) => names.contains(repo_name),
        }
    }
}

/// Ends the repo's config subscription if the repo is absent, atomically with
/// adds and removals: never the subscription of a repo added again meanwhile.
fn unsubscribe_if_absent<R>(repos: &MononokeRepos<R>, configs: &MononokeConfigs, repo_name: &str) {
    let handle = repos.if_absent(repo_name, || configs.remove_repo_config_handle(repo_name));
    // Dropped, which ends the subscription, once neither lock is held.
    drop(handle);
}

/// Whether `service` defers building this repo until its first request.
///
/// A deployment's service view says so in the repo's manifest entry, from the
/// repo's loading profile, for every task of the service. A tier manifest says
/// nothing, so the repo's config decides, and only a task under ShardManager
/// loads lazily. Anything short of an explicit `true` is eager.
fn lazy_for_service(
    entry_lazy_loading: Option<bool>,
    repo_config: &RepoConfig,
    service: Option<ShardedService>,
) -> bool {
    if let Some(lazy) = entry_lazy_loading {
        return lazy;
    }
    let Some(lazy_loading_config) = repo_config.lazy_loading_config.as_ref() else {
        return false;
    };

    match service {
        Some(service) => lazy_loading_config.sharded.get(&service) == Some(&true),
        None => lazy_loading_config.unsharded,
    }
}

/// Where a loader's builds come from, which decides what it records about
/// each build.
#[derive(Clone, Copy)]
enum BuildOrigin {
    /// A repo registered unbuilt, built on its first request.
    FirstRequest,
    /// A repo `add_repo` adds as it is assigned.
    Assignment,
    /// A repo the manager builds as it starts.
    Startup,
}

/// Builds a repo with `RepoFactory` from its resolved config, for one
/// [`BuildOrigin`].
///
/// Holds its collection only weakly, as the collection holds it. A build that
/// ends, completed or dropped, with its repo absent from it ends the
/// subscription its config read took: removing a repo does not stop its build,
/// which can read the config, and subscribe, after the removal ended the
/// subscription.
///
/// `build_permits` caps the builds this loader runs at once, for first
/// requests and Multi-Repo Land, or for assignments, which include the Git
/// server's rescue and gitimport: a ceiling against bursts, not a throttle.
/// Startup takes none, as `build_startup_repos` runs
/// `REPOS_MANAGER_CONCURRENCY` builds at a time. The first two origins each have
/// their own, but only for the builds their callers start: a caller that finds
/// a build in flight joins it, whichever origin started it, so a first request
/// for a repo whose assignment build waits for a permit waits for that build.
/// Only a build holds a permit and no build loads another repo, so it cannot
/// deadlock.
struct FactoryRepoLoader<Repo> {
    configs: Arc<MononokeConfigs>,
    repo_factory: Arc<RepoFactory>,
    redaction_disabled: bool,
    build_permits: Option<Arc<Semaphore>>,
    repos: Weak<MononokeRepos<Repo>>,
    origin: BuildOrigin,
}

#[async_trait]
impl<Repo> RepoLoader<Repo> for FactoryRepoLoader<Repo>
where
    Repo: for<'builder> AsyncBuildable<'builder, RepoFactoryBuilder<'builder>>
        + Send
        + Sync
        + 'static,
{
    fn load(&self, repo_name: String) -> BoxFuture<'static, Result<Repo>> {
        let configs = self.configs.clone();
        let repo_factory = self.repo_factory.clone();
        let redaction_disabled = self.redaction_disabled;
        let build_permits = self.build_permits.clone();
        let repos = self.repos.clone();
        let origin = self.origin;
        async move {
            let _unsubscribe = scopeguard::guard((), |()| {
                if let Some(repos) = repos.upgrade() {
                    unsubscribe_if_absent(&repos, &configs, &repo_name);
                }
            });
            let _permit = match build_permits {
                Some(build_permits) => Some(build_permits.acquire_owned().await?),
                None => None,
            };
            let start = Instant::now();
            let result: Result<Repo> = async {
                // Startup builds the repos it was opened for, as it always did,
                // disabled or not.
                let allow_disabled_repos = matches!(origin, BuildOrigin::Startup);
                // A repo can be disabled after its placeholder was registered.
                ensure!(
                    allow_disabled_repos || !configs.is_disabled(&repo_name),
                    "Repo {repo_name} is disabled"
                );
                // get_or_load_repo_config_and_source subscribes the per-repo
                // ConfigHandle internally.
                let (mut repo_config, source) =
                    configs.get_or_load_repo_config_and_source(&repo_name)?;
                ensure!(
                    allow_disabled_repos || repo_config.enabled,
                    "Repo {repo_name} is disabled"
                );
                if redaction_disabled {
                    repo_config.redaction = Redaction::Disabled;
                }
                let common_config = configs.repo_configs().common.clone();
                Ok(repo_factory
                    .build(repo_name.clone(), repo_config, common_config, source)
                    .await?)
            }
            .await;
            let elapsed = start.elapsed();

            // Once per build attempt this loader runs, timed from its permit.
            match origin {
                BuildOrigin::FirstRequest => {
                    let mut scuba = repo_factory.env.scuba_sample_builder.clone();
                    scuba
                        .add("repo", repo_name.as_str())
                        .add("repo_build_duration_ms", elapsed.as_millis() as i64);
                    match &result {
                        Ok(_) => {
                            STATS::lazy_repo_build_duration_ms
                                .add_value(elapsed.as_millis() as i64);
                            info!(
                                "Built repo on first request: {} in {:?}",
                                repo_name, elapsed
                            );
                            scuba.log_with_msg("Lazy repo built", None);
                        }
                        Err(e) => {
                            STATS::lazy_repo_build_failed.add_value(1);
                            scuba.log_with_msg("Lazy repo build failed", format!("{e:#}"));
                        }
                    }
                }
                // `add_repo` counts its failures itself: one per failed call.
                BuildOrigin::Assignment => match &result {
                    Ok(_) => {
                        STATS::add_repo_build_duration_ms.add_value(elapsed.as_millis() as i64);
                    }
                    Err(e) => warn!("Assigned repo {} did not build: {:#}", repo_name, e),
                },
                // `build_startup_repos` records startup builds itself.
                BuildOrigin::Startup => {}
            }
            result
        }
        .boxed()
    }

    /// A repo the manifest does not list that is found by name, as
    /// `get_or_load_repo` finds it. A listed repo is served only once the
    /// manifest or ShardManager adds it.
    async fn find(&self, repo_name: &str) -> Result<Option<i32>> {
        Ok(self
            .configs
            .find_unlisted_repo(repo_name)
            .await?
            .filter(|repo_config| repo_config.enabled)
            .map(|repo_config| repo_config.repoid.id()))
    }
}

const LAZY_REPO_BUILD_CONCURRENCY_KNOB: &str = "scm/mononoke:lazy_repo_build_concurrency";

impl<Repo> MononokeReposManager<Repo> {
    // Create a new `MononokeReposManager`.
    // Unlike `new_with_redaction_disabled`, we don't expose the mechanism to access redacted blobs
    // through this API.
    // This should be your goto constructor for this struct except if you have a specific reason
    // for needing to disable redaction.
    #[allow(unused)]
    pub(crate) async fn new<Names>(
        configs: Arc<MononokeConfigs>,
        repo_factory: Arc<RepoFactory>,
        service_name: Option<ShardedService>,
        repo_names: Names,
        managed: ManagedRepos,
    ) -> Result<Self>
    where
        Names: IntoIterator<Item = String>,
        Repo: for<'builder> AsyncBuildable<'builder, RepoFactoryBuilder<'builder>>
            + RepoConfigRef
            + CommonConfigRef
            + Send
            + Sync
            + 'static,
    {
        Self::new_with_redaction_disabled(
            configs,
            repo_factory,
            service_name,
            repo_names,
            false,
            managed,
        )
        .await
    }

    pub(crate) async fn new_with_redaction_disabled<Names>(
        configs: Arc<MononokeConfigs>,
        repo_factory: Arc<RepoFactory>,
        // Reconcile derives deep-sharding from the manifest; the service only
        // picks a killswitch for its reconcile passes.
        service_name: Option<ShardedService>,
        repo_names: Names,
        redaction_disabled: bool,
        managed: ManagedRepos,
    ) -> Result<Self>
    where
        Names: IntoIterator<Item = String>,
        Repo: for<'builder> AsyncBuildable<'builder, RepoFactoryBuilder<'builder>>
            + RepoConfigRef
            + CommonConfigRef
            + Send
            + Sync
            + 'static,
    {
        // Read once, so a change needs a restart; floored so 0 cannot block all builds.
        let build_concurrency =
            justknobs::get_as::<usize>(LAZY_REPO_BUILD_CONCURRENCY_KNOB, None).max(1);
        let loader = |origin, build_permits, repos| FactoryRepoLoader {
            configs: configs.clone(),
            repo_factory: repo_factory.clone(),
            redaction_disabled,
            build_permits,
            origin,
            repos,
        };
        let repos = Arc::new_cyclic(|repos| {
            MononokeRepos::new_lazy(Arc::new(loader(
                BuildOrigin::FirstRequest,
                Some(Arc::new(Semaphore::new(build_concurrency))),
                repos.clone(),
            )))
        });
        let assignment_loader = Arc::new(loader(
            BuildOrigin::Assignment,
            Some(Arc::new(Semaphore::new(build_concurrency))),
            Arc::downgrade(&repos),
        ));
        // Bounded by `REPOS_MANAGER_CONCURRENCY` rather than by the knob, so a
        // knob set below it does not slow every restart. No collection: its
        // builds are added only once they all succeed, so a build ending with
        // its repo absent must keep the subscription it took.
        let startup_loader = loader(BuildOrigin::Startup, None, Weak::new());
        let repo_names_in_tier = Arc::new(ArcSwap::from_pointee(match configs.manifest() {
            Some(manifest) => repo_names_from_manifest(&manifest),
            // Static configs, which never change.
            None => build_repo_names_in_tier(configs.repo_configs().iter()),
        }));
        let reconcile_driver = Arc::new(ReconcileDriver {
            configs: configs.clone(),
            repo_factory,
            repos: repos.clone(),
            redaction_disabled,
            reconcile_state: Arc::new(ArcSwap::from_pointee(ReconcileState::default())),
            splay_state: Mutex::new(SplayState::default()),
            spec_hash_cache: Arc::new(Mutex::new(HashMap::new())),
            reconcile_lock: Arc::new(tokio::sync::Mutex::new(())),
            managed,
            killswitch: reconcile_killswitch(service_name.as_ref()),
            config_changes: Arc::new(AtomicU64::new(0)),
        });
        let mut mgr = MononokeReposManager {
            repos,
            configs,
            redaction_disabled,
            assignment_loader,
            repo_names_in_tier: repo_names_in_tier.clone(),
            reconcile_driver,
            reconcile_loop_handle: None,
            config_reload: None,
        };
        mgr.populate_repos(repo_names, &startup_loader).await?;
        let update_receiver = Arc::new(MononokeConfigUpdateReceiver::new(
            repo_names_in_tier,
            Arc::downgrade(&mgr.configs),
        ));
        mgr.configs
            .register_for_update(update_receiver.clone() as Arc<dyn ConfigUpdateReceiver>);
        // A manifest change while the repos were built notified no receiver.
        update_receiver.refresh();

        // Split-loaded services drive reconcile from a background loop, woken by
        // a receiver on every config change plus a periodic backstop.
        if mgr.configs.manifest().is_some() {
            let trigger = Arc::new(Notify::new());
            mgr.configs.register_for_update(Arc::new(ReconcileTrigger {
                notify: trigger.clone(),
                changes: mgr.reconcile_driver.config_changes.clone(),
            }) as Arc<dyn ConfigUpdateReceiver>);
            mgr.reconcile_loop_handle =
                Some(spawn_reconcile_loop(mgr.reconcile_driver.clone(), trigger));
        }

        Ok(mgr)
    }

    /// The repo collection that is being managed.
    pub fn repos(&self) -> &Arc<MononokeRepos<Repo>> {
        &self.repos
    }

    pub fn configs(&self) -> Arc<MononokeConfigs> {
        self.configs.clone()
    }

    /// Return a repo config for a named repo.  This reads from the main
    /// configuration, so doesn't need to be a currently managed repo.
    pub fn repo_config(&self, repo_name: &str) -> Result<RepoConfig> {
        self.repo_config_and_source(repo_name)
            .map(|(config, _)| config)
    }

    /// The config of an enabled repo, refusing a disabled one before subscribing
    /// to its spec.
    fn enabled_repo_config_and_source(
        &self,
        repo_name: &str,
    ) -> Result<(RepoConfig, RepoConfigSource)> {
        ensure!(
            !self.configs.is_disabled(repo_name),
            "Repo {repo_name} is disabled"
        );
        let (config, source) = self.repo_config_and_source(repo_name)?;
        // Static configs have no manifest entry to check first.
        ensure!(config.enabled, "Repo {repo_name} is disabled");
        Ok((config, source))
    }

    /// [`Self::repo_config`] with where the config came from.
    fn repo_config_and_source(&self, repo_name: &str) -> Result<(RepoConfig, RepoConfigSource)> {
        let (mut repo_config, source) =
            self.configs.get_or_load_repo_config_and_source(repo_name)?;
        if self.redaction_disabled {
            repo_config.redaction = Redaction::Disabled;
        }
        Ok((repo_config, source))
    }

    /// Add a repo to the managed repo collection, building it through its
    /// slot unless it is built already, and keep it built.
    pub async fn add_repo(&self, repo_name: &str) -> Result<Arc<Repo>>
    where
        Repo: for<'builder> AsyncBuildable<'builder, RepoFactoryBuilder<'builder>>
            + Send
            + Sync
            + 'static,
    {
        // A failed or cancelled add that leaves the repo absent ends the
        // subscription it took.
        let unsubscribe = scopeguard::guard((), |()| {
            unsubscribe_if_absent(&self.repos, &self.configs, repo_name)
        });
        // get_or_load_repo_config_and_source (called via
        // repo_config_and_source) subscribes the per-repo ConfigHandle
        // internally.
        let (repo_config, source) = self
            .enabled_repo_config_and_source(repo_name)
            .inspect_err(|_| STATS::add_repo_failed.add_value(1))?;
        if !justknobs::eval("scm/mononoke:enable_add_repo_through_slot", None, None) {
            let repo_id = repo_config.repoid.id();
            let common_config = self.configs.repo_configs().common.clone();
            let start = Instant::now();
            let repo = self
                .assignment_loader
                .repo_factory
                .build(repo_name.to_string(), repo_config, common_config, source)
                .await
                .inspect_err(|_| STATS::add_repo_failed.add_value(1))?;
            STATS::add_repo_build_duration_ms.add_value(start.elapsed().as_millis() as i64);
            self.repos.add(repo_name, repo_id, repo);
            ScopeGuard::into_inner(unsubscribe);
            return self
                .repos
                .get_by_name(repo_name)
                .ok_or_else(|| anyhow!("Couldn't retrieve added repo {repo_name}"));
        }
        let repo = self
            .repos
            .add_eager_repo(
                repo_name,
                repo_config.repoid.id(),
                self.assignment_loader.clone(),
            )
            .await
            .inspect_err(|_| STATS::add_repo_failed.add_value(1))?;
        ScopeGuard::into_inner(unsubscribe);
        Ok(repo)
    }

    /// Register a repo as assigned to this service without building it.
    ///
    /// The repo id comes from the tier manifest rather than from the resolved
    /// config, so this needs no `RepoFactory` and no second parse.
    ///
    /// Prefer [`Self::add_repo_for_service`], which decides between this and
    /// [`Self::add_repo`] from the repo's config. Reaching for this directly
    /// opts a repo into lazy loading whatever its config says.
    pub fn add_lazy_repo(&self, repo_name: &str) -> Result<()> {
        let manifest = self
            .configs
            .manifest()
            .context("add_lazy_repo: no tier manifest, so split-loading is off")?;
        let entry = manifest.repo(repo_name).with_context(|| {
            format!("add_lazy_repo: repo {repo_name} is not in the tier manifest")
        })?;
        self.repos.add_lazy_repo(repo_name, entry.repo_id);
        Ok(())
    }

    /// Whether the job's manifest says this job loads `repo_name` lazily: only
    /// a deployment's service view says.
    fn manifest_lazy_loading(&self, repo_name: &str) -> Option<bool> {
        self.configs.manifest()?.repo(repo_name)?.lazy_loading
    }

    /// Register a repo that has just been assigned to `service`, building it
    /// now unless its config defers the build to the repo's first request.
    ///
    /// Resolving the config here means the eager path resolves it twice, but
    /// `get_or_load_repo_config_and_source` serves the second from its cache.
    pub async fn add_repo_for_service(
        &self,
        repo_name: &str,
        service: Option<ShardedService>,
    ) -> Result<()>
    where
        Repo: for<'builder> AsyncBuildable<'builder, RepoFactoryBuilder<'builder>>
            + Send
            + Sync
            + 'static,
    {
        let unsubscribe = scopeguard::guard((), |()| {
            unsubscribe_if_absent(&self.repos, &self.configs, repo_name)
        });
        let (repo_config, _) = self
            .enabled_repo_config_and_source(repo_name)
            .inspect_err(|_| STATS::add_repo_failed.add_value(1))?;
        if lazy_for_service(self.manifest_lazy_loading(repo_name), &repo_config, service) {
            self.add_lazy_repo(repo_name)
                .inspect_err(|_| STATS::add_repo_failed.add_value(1))?;
        } else {
            self.add_repo(repo_name).await?;
        }
        ScopeGuard::into_inner(unsubscribe);
        Ok(())
    }

    /// Remove a repo from the managed repo collection.
    pub fn remove_repo(&self, repo_name: &str) {
        self.repos.remove(repo_name);
        unsubscribe_if_absent(&self.repos, &self.configs, repo_name);
    }

    /// The repo, built on this request if it joined the tier after startup.
    ///
    /// Request-time counterpart of the ShardManager assignment path, for a
    /// service that opened its whole tier: a name that is in the live tier
    /// manifest but not in the collection is registered as a placeholder and
    /// built through the collection's loader. The slot provides single-flight,
    /// cancellation safety and the failed-build hold; eager startup is
    /// unchanged, and placeholders exist only for names a request asked for.
    ///
    /// `None` when the repo is not served: outside the job's manifest (no
    /// config is read for it), disabled, or the collection has no loader. A disabled repo that is already loaded
    /// is still returned. A config that does not load, or a failed build, is
    /// this call's error.
    pub async fn get_or_load_repo(&self, repo_name: &str) -> Result<Option<Arc<Repo>>>
    where
        Repo: Send + Sync + 'static,
    {
        get_or_load_repo_in(&self.repos, &self.configs, repo_name).await
    }

    /// Run one reconciliation pass now. Delegates to the driver.
    pub async fn reconcile(&self) -> Result<()>
    where
        Repo: for<'builder> AsyncBuildable<'builder, RepoFactoryBuilder<'builder>>
            + RepoConfigRef
            + CommonConfigRef
            + Send
            + Sync
            + 'static,
    {
        self.reconcile_driver.pass().await
    }

    /// Serves the `config` reload on `commands` while this manager lives, if
    /// it reconciles config changes in the background.
    pub(crate) fn serve_config_reload(&mut self, commands: &DebugCommands) -> Result<()>
    where
        Repo: for<'builder> AsyncBuildable<'builder, RepoFactoryBuilder<'builder>>
            + RepoConfigRef
            + CommonConfigRef
            + Send
            + Sync
            + 'static,
    {
        if self.reconcile_loop_handle.is_none() {
            return Ok(());
        }
        let driver = self.reconcile_driver.clone();
        self.config_reload = Some(commands.register_reload("config", move || {
            let driver = driver.clone();
            async move { driver.reload().await }
        })?);
        Ok(())
    }

    async fn populate_repos<Names>(
        &self,
        repo_names: Names,
        startup_loader: &dyn RepoLoader<Repo>,
    ) -> Result<()>
    where
        Names: IntoIterator<Item = String>,
        Repo: Send + Sync + 'static,
    {
        let (lazy_names, eager_names): (Vec<_>, Vec<_>) = repo_names
            .into_iter()
            .unique()
            .partition(|repo_name| self.manifest_lazy_loading(repo_name) == Some(true));
        self.repos
            .populate(build_startup_repos(&self.configs, eager_names, startup_loader).await?);
        // `populate` replaces the collection, so lazy repos join after it.
        for repo_name in &lazy_names {
            self.add_lazy_repo(repo_name)?;
        }
        Ok(())
    }
}

/// Builds the repos a manager starts with, with `loader`. Resolves every config
/// first, so one that does not resolve fails the startup before any build, then
/// builds `REPOS_MANAGER_CONCURRENCY` at a time. A build that fails stops the
/// builds still running.
async fn build_startup_repos<Repo>(
    configs: &MononokeConfigs,
    repo_names: impl IntoIterator<Item = String>,
    loader: &dyn RepoLoader<Repo>,
) -> Result<Vec<(i32, String, Repo)>>
where
    Repo: Send + 'static,
{
    let repo_ids = repo_names
        .into_iter()
        .unique()
        .map(|repo_name| {
            // Subscribes the per-repo ConfigHandle internally.
            let (repo_config, _) = configs.get_or_load_repo_config_and_source(&repo_name)?;
            anyhow::Ok((repo_config.repoid.id(), repo_name))
        })
        .collect::<Result<Vec<_>>>()?;
    let total = repo_ids.len();
    let completed = Arc::new(AtomicUsize::new(0));
    stream::iter(repo_ids)
        .map(|(repo_id, repo_name)| {
            let build = loader.load(repo_name.clone());
            let completed = completed.clone();
            AbortOnDropHandle::new(mononoke::spawn_task(async move {
                #[cfg(fbcode_build)]
                let start = Instant::now();
                info!("Initializing repo: {}", &repo_name);
                let repo = build
                    .await
                    .with_context(|| format!("Failed to initialize repo '{repo_name}'"))?;
                let n = completed.fetch_add(1, Ordering::Relaxed) + 1;
                info!("Initialized repo: {} ({}/{})", &repo_name, n, total);
                #[cfg(fbcode_build)]
                let instrument = Instrument_MononokeAppStats::new();
                #[cfg(fbcode_build)]
                instrument.observe(MononokeAppStats {
                    repo_name: Some(repo_name.to_string()),
                    initialization_time_millisecs: Some(start.elapsed().as_millis() as f64),
                    ..Default::default()
                });

                anyhow::Ok((repo_id, repo_name, repo))
            }))
        })
        .buffer_unordered(REPOS_MANAGER_CONCURRENCY)
        .map(|r| anyhow::Ok(r??))
        .try_collect()
        .await
}

/// Memoize a per-name hash of an `Arc<T>`. Returns the cached hash only when the
/// live `Arc` is pointer-identical to the one hashed last time — a re-serialize
/// optimization; `compute` stays the drift signal, `ptr_eq` never is. On a pointer
/// miss, recompute via `compute`; on `Ok` cache `(spec.clone(), hash)` and return
/// it, on `Err` return `None` (matching the caller's `.ok()?`). Stores the `Arc`
/// itself (not a raw pointer) so a reused address can't false-match via `ptr_eq`
/// (ABA).
fn memoized_spec_hash<T>(
    cache: &Mutex<HashMap<String, (Arc<T>, u64)>>,
    name: &str,
    spec: &Arc<T>,
    compute: impl FnOnce(&T) -> Result<u64>,
) -> Option<u64> {
    let mut cache = cache.lock().expect("spec_hash_cache poisoned");
    if let Some((cached_spec, hash)) = cache.get(name) {
        if Arc::ptr_eq(cached_spec, spec) {
            return Some(*hash);
        }
    }
    let hash = compute(spec).ok()?;
    cache.insert(name.to_string(), (spec.clone(), hash));
    Some(hash)
}

/// Drop cache entries whose name is absent from `live`. Called once per pass (there
/// is no end-of-pass hook on `ConfigSource`) to evict repos removed from the
/// manifest.
fn retain_live_cache_entries<T>(
    cache: &Mutex<HashMap<String, (Arc<T>, u64)>>,
    live: &HashSet<&str>,
) {
    let mut cache = cache.lock().expect("spec_hash_cache poisoned");
    cache.retain(|name, _| live.contains(name.as_str()));
}

/// Body of [`MononokeReposManager::get_or_load_repo`], over the pieces it
/// needs, so the decision is testable without a `RepoFactory`.
pub(crate) async fn get_or_load_repo_in<R>(
    repos: &MononokeRepos<R>,
    configs: &MononokeConfigs,
    repo_name: &str,
) -> Result<Option<Arc<R>>>
where
    R: Send + Sync + 'static,
{
    if let Some(repo) = repos.get_by_name(repo_name) {
        return Ok(Some(repo));
    }
    if !repos.loads_on_demand() {
        return Ok(None);
    }
    // Tier membership is the authorisation boundary: outside the manifest,
    // only the entity of a repo the knob finds by name is read, and only if it
    // serves this tier. Misses are rare, so no cache.
    let listed = configs.manifest().and_then(|manifest| {
        manifest
            .repo(repo_name)
            .map(|entry| entry.enabled != Some(false))
    });
    let repo_config = match listed {
        // A repo the manifest marks disabled is not served, so its spec isn't read.
        Some(false) => return Ok(None),
        Some(true) => configs.get_or_load_repo_config(repo_name),
        None => match configs.find_unlisted_repo(repo_name).await.transpose() {
            Some(repo_config) => repo_config,
            None => return Ok(None),
        },
    };
    let repo_config = match repo_config {
        Ok(repo_config) => repo_config,
        Err(e) => {
            STATS::repo_load_on_demand_failed.add_value(1);
            warn!(
                "Tier repo {} has a spec source but its config did not load: {:#}",
                repo_name, e
            );
            return Err(e).with_context(|| format!("loading config for tier repo {repo_name}"));
        }
    };
    if !repo_config.enabled {
        return Ok(None);
    }

    // No-op if a concurrent request or the reconcile loop got there first. A
    // listed repo's config has its manifest entry's id.
    repos.add_lazy_repo(repo_name, repo_config.repoid.id());
    match repos.get(repo_name).await {
        Ok(Some(repo)) => {
            STATS::repo_loaded_on_demand.add_value(1);
            info!("Loaded tier repo on demand: {}", repo_name);
            Ok(Some(repo))
        }
        Ok(None) => Ok(None),
        Err(e) => {
            STATS::repo_load_on_demand_failed.add_value(1);
            warn!("Tier repo {} did not build on demand: {:#}", repo_name, e);
            Err(e.context(format!("loading tier repo {repo_name} on demand")))
        }
    }
}

/// What a repo's shared generation covers: the shared configs its spec names,
/// and the common config's repo settings, which every repo is built with.
struct SharedInputs {
    shared: SharedGenerations,
    common: CommonConfig,
    common_gen: u64,
}

impl SharedInputs {
    fn new(shared: SharedGenerations, common: CommonConfig) -> Self {
        let mut hasher = DefaultHasher::new();
        common.repo_settings().hash(&mut hasher);
        Self {
            shared,
            common_gen: hasher.finish(),
            common,
        }
    }

    fn of_repo(&self, spec: &RepoSpec, tier: &str) -> u64 {
        let mut hasher = DefaultHasher::new();
        (self.shared.of_repo(spec, tier), self.common_gen).hash(&mut hasher);
        hasher.finish()
    }
}

/// Adapts `MononokeConfigs` to the `config_reconcile::ConfigSource` trait.
struct ReconcileConfigSource {
    configs: Arc<MononokeConfigs>,
    tier: String,
    shared: Arc<SharedInputs>,
    /// The repos the manager serves by itself.
    managed: ManagedRepos,
    // Memoizes spec_hash keyed by the RepoSpec Arc identity. See ReconcileDriver.
    spec_hash_cache: Arc<Mutex<HashMap<String, (Arc<RepoSpec>, u64)>>>,
}

impl ConfigSource for ReconcileConfigSource {
    /// The manifest's repos, and the repos found by name that the knob still
    /// finds. Reconcile builds and drops only the manager's; any other repo
    /// loaded on request is kept up to date like a deep-sharded one: rebuilt on
    /// change and kept when disabled, but dropped when it leaves this list.
    /// Reconcile never builds one.
    fn manifest(&self) -> Vec<ManifestEntry> {
        let listed = self.configs.manifest().map_or_else(Vec::new, |m| {
            m.repos()
                .iter()
                .map(|e| ManifestEntry {
                    name: e.repo_name.clone(),
                    is_deep_sharded: e.is_deep_sharded || !self.managed.includes(&e.repo_name),
                })
                .collect()
        });
        let found = self
            .configs
            .found_unlisted_repo_names()
            .into_iter()
            .map(|name| ManifestEntry {
                name,
                is_deep_sharded: true,
            });
        listed.into_iter().chain(found).collect()
    }

    fn desired(&self, name: &str) -> Option<DesiredRepo> {
        let (spec, _) = self.configs.live_repo_spec(name)?;

        // Reuse the cached hash when the live RepoSpec Arc is pointer-identical to
        // the one we hashed last time (ConfigHandle::get() is pointer-stable while
        // unchanged), else recompute. spec_hash stays the drift signal — pointer
        // identity only decides whether to re-serialize.
        let hash = memoized_spec_hash(&self.spec_hash_cache, name, &spec, spec_hash)?;

        Some(DesiredRepo {
            enabled: spec.enabled,
            spec_hash: hash,
            shared_gen: self.shared.of_repo(&spec, &self.tier),
        })
    }
}

/// Adapts `MononokeConfigs` + `RepoFactory` + `MononokeRepos` to the
/// `config_reconcile::RepoManager` trait: builds a repo from its live config,
/// then installs it only where nothing else holds it (`rebuild_if_present`,
/// `add_if_absent`).
struct ReconcileRepoManager<Repo> {
    configs: Arc<MononokeConfigs>,
    repo_factory: Arc<RepoFactory>,
    repos: Arc<MononokeRepos<Repo>>,
    tier: String,
    shared: Arc<SharedInputs>,
    redaction_disabled: bool,
    /// How long one repo build may take before the pass gives up on it.
    build_timeout: Duration,
    /// Rebuilds skipped this pass because the config was unchanged.
    unchanged: AtomicUsize,
}

#[async_trait]
impl<Repo> RepoManager for ReconcileRepoManager<Repo>
where
    Repo: for<'builder> AsyncBuildable<'builder, RepoFactoryBuilder<'builder>>
        + RepoConfigRef
        + CommonConfigRef
        + Send
        + Sync
        + 'static,
{
    fn loaded_names(&self) -> HashSet<String> {
        self.repos.iter_loaded_names().collect()
    }

    async fn build_and_apply(&self, name: &str, deep: bool) -> Result<Option<RepoGeneration>> {
        // Taken before the config is read, so a repo this replaces was built
        // from a config no newer than the one read below.
        let serving = self.repos.peek_by_name(name);
        // Left to build on its first request.
        if serving.is_none() && (deep || self.repos.contains(name)) {
            return Ok(None);
        }
        let (spec, source) = self
            .configs
            .live_repo_spec(name)
            .context("reconcile: no live RepoSpec (unsubscribed or unreadable)")?;
        let spec_hash = spec_hash(&spec)?;
        let shared_gen = self.shared.of_repo(&spec, &self.tier);
        let manifest = self.configs.manifest().context("reconcile: no manifest")?;
        let mut repo_config = manifest.repo_config(
            name,
            Arc::unwrap_or_clone(spec),
            ConfigFor {
                tier: self.tier.clone(),
                service: self.configs.settings_service(),
            },
        )?;
        if self.redaction_disabled {
            repo_config.redaction = Redaction::Disabled;
        }
        let generation = RepoGeneration {
            spec_hash,
            shared_gen,
        };
        let unchanged = serving.as_ref().is_some_and(|serving| {
            *serving.repo_config() == repo_config
                && serving.common_config().repo_settings() == self.shared.common.repo_settings()
        });
        let present = if unchanged {
            self.unchanged.fetch_add(1, Ordering::Relaxed);
            true
        } else {
            let repo_id = repo_config.repoid.id();
            let build = self.repo_factory.build(
                name.to_string(),
                repo_config,
                self.shared.common.clone(),
                source,
            );
            let build = build_within(name, self.build_timeout, build);
            match serving {
                // Lands only while the slot still serves the repo compared
                // above: not after ShardManager dropped the repo, nor over a
                // repo it was assigned again or built again on request with.
                Some(serving) => self
                    .repos
                    .rebuild_if_present(name, &serving, build)
                    .await?
                    .is_some(),
                // Never over a slot registered during the build, such as by a
                // request-time load.
                None => self.repos.add_if_absent(name, repo_id, build.await?),
            }
        };
        // A repo that left this job, or was registered here, during the build
        // records nothing.
        Ok(present.then_some(generation))
    }

    fn drop_repo(&self, name: &str) {
        self.repos.remove(name);
        unsubscribe_if_absent(&self.repos, &self.configs, name);
    }
}

/// Holds all state a reconciliation pass needs and runs one pass via `pass()`.
/// Shared (via `Arc`) between the background loop and the public `reconcile`
/// entry point. Owns the per-repo reconcile state, the spec-hash cache (perf),
/// and the single-flight lock.
struct ReconcileDriver<Repo> {
    configs: Arc<MononokeConfigs>,
    repo_factory: Arc<RepoFactory>,
    repos: Arc<MononokeRepos<Repo>>,
    redaction_disabled: bool,
    // Per-repo reconcile state (loaded generation or last failure), keyed by
    // name. Empty until reconcile runs; driven by the config_reconcile crate.
    reconcile_state: Arc<ArcSwap<ReconcileState>>,
    // Carried between passes so rebuilds after a shared-config change keep
    // their offsets, and so the loop wakes when the next one is due.
    splay_state: Mutex<SplayState>,
    // Memoizes spec_hash keyed by RepoSpec Arc identity so an unchanged repo is
    // not re-serialized every pass. Stores the Arc itself (not a raw pointer) to
    // pin the allocation, so Arc::ptr_eq can't false-match a reused address (ABA).
    spec_hash_cache: Arc<Mutex<HashMap<String, (Arc<RepoSpec>, u64)>>>,
    // Single-flight guard: only one pass runs at a time.
    reconcile_lock: Arc<tokio::sync::Mutex<()>>,
    // The repos reconcile builds and drops.
    managed: ManagedRepos,
    // A boolean knob that, while true, makes every pass a no-op, so the
    // service stops applying config changes without a restart.
    killswitch: Option<&'static str>,
    // Config changes applied so far, counted by `ReconcileTrigger`, so a reload
    // can tell whether one arrived while its pass ran.
    config_changes: Arc<AtomicU64>,
}

/// What the last reconcile pass left. Stored as one value so a reader sees
/// every failed repo with its error.
#[derive(Default)]
struct ReconcileState {
    repos: HashMap<String, RepoState>,
    /// Why each repo held as failed last failed to build.
    build_errors: HashMap<String, String>,
}

/// Stops the LFS server applying repo config changes while it is true.
const LFS_RECONCILE_KILLSWITCH_KNOB: &str = "scm/mononoke:lfs_server_disable_config_reconcile";

/// The killswitch for `service`'s reconcile passes, for services that have
/// one.
fn reconcile_killswitch(service: Option<&ShardedService>) -> Option<&'static str> {
    match service? {
        ShardedService::LargeFilesService => Some(LFS_RECONCILE_KILLSWITCH_KNOB),
        _ => None,
    }
}

/// What one reconcile pass leaves for the next about a splayed shared-config change.
#[derive(Default)]
struct SplayState {
    shared_gens_seen: SharedGensSeen,
    next_due: Option<Instant>,
    deferred: usize,
}

/// What a reconcile pass does when another is running.
#[derive(Clone, Copy)]
enum WhenRunning {
    /// Skip, as the background loop does. It loses no change to a reload's
    /// pass: a reload runs another pass if a change arrived while its pass ran.
    Skip,
    /// Wait for it, then run, as a reload does: the running pass may have
    /// started before the change the reload waits for.
    Wait,
}

/// Single-flight guard: run `body` under `lock` iff it is free (`try_lock`), else
/// skip (never queue) and return `None`. The tokio Mutex is await-safe, so the
/// guard is intentionally held across `body`'s await.
async fn run_exclusive<F, Fut, T>(lock: &tokio::sync::Mutex<()>, body: F) -> Option<T>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = T>,
{
    let Ok(_guard) = lock.try_lock() else {
        return None;
    };
    Some(body().await)
}

impl<Repo> ReconcileDriver<Repo>
where
    Repo: for<'builder> AsyncBuildable<'builder, RepoFactoryBuilder<'builder>>
        + RepoConfigRef
        + CommonConfigRef
        + Send
        + Sync
        + 'static,
{
    /// One reconciliation pass, shared by the background loop and `reconcile`.
    /// No-op when there is no tier/manifest.
    async fn pass(&self) -> Result<()> {
        self.pass_unless_running(WhenRunning::Skip).await
    }

    /// One reconciliation pass, which skips or waits for one already running.
    async fn pass_unless_running(&self, when_running: WhenRunning) -> Result<()> {
        // Needs a tier + manifest to parse specs and know membership.
        let Some(tier) = self.configs.tier_name().map(str::to_owned) else {
            return Ok(());
        };
        if self.configs.manifest().is_none() {
            return Ok(());
        }
        // Read on every pass, so switching it applies without a restart.
        if let Some(knob) = self.killswitch
            && justknobs::eval(knob, None, None)
        {
            return Ok(());
        }

        // Single-flight: the loop and a reload can contend, and the loop skips
        // a pass while another runs. The tokio Mutex is await-safe, so the
        // guard is held across the whole pass.
        let body = move || async move {
            // Includes moves a manifest change could not make because the spec
            // was not yet at its new path.
            match self.configs.follow_moved_repo_specs() {
                Ok(moved) if !moved.is_empty() => {
                    info!(
                        "reconcile: followed the moved specs of {}",
                        moved.join(", ")
                    );
                }
                Ok(_) => {}
                Err(e) => warn!("reconcile: failed to follow moved specs: {e:?}"),
            }
            // And subscriptions a manifest change could not make because the
            // spec was not yet readable.
            let subscribed = self.configs.subscribe_missing_repo_specs();
            if !subscribed.is_empty() {
                info!(
                    "reconcile: subscribed to the specs of {}",
                    subscribed.join(", ")
                );
            }

            let manifest = self
                .configs
                .manifest()
                .context("reconcile: no manifest for shared generations")?;
            let shared = Arc::new(SharedInputs::new(
                SharedGenerations::new(&manifest.storage, manifest.presets.as_ref())?,
                self.configs.repo_configs().common.clone(),
            ));
            let config = ReconcileConfigSource {
                configs: self.configs.clone(),
                tier: tier.clone(),
                shared: shared.clone(),
                managed: self.managed.clone(),
                spec_hash_cache: self.spec_hash_cache.clone(),
            };
            let manager = ReconcileRepoManager {
                configs: self.configs.clone(),
                repo_factory: self.repo_factory.clone(),
                repos: self.repos.clone(),
                tier,
                shared,
                redaction_disabled: self.redaction_disabled,
                build_timeout: Duration::from_secs(justknobs::get_as::<u64>(
                    RECONCILE_BUILD_TIMEOUT_KNOB,
                    None,
                )),
                unchanged: AtomicUsize::new(0),
            };
            let current = self.reconcile_state.load_full();
            let current = &current.repos;
            let splay = Splay {
                window: Duration::from_secs(justknobs::get_as::<u64>(RELOAD_SPLAY_KNOB, None)),
                now: Instant::now(),
            };
            let shared_gens_seen = self
                .splay_state
                .lock()
                .expect("splay_state poisoned")
                .shared_gens_seen
                .clone();
            let outcome = match config_reconcile::reconcile(
                &config,
                &manager,
                current,
                REPOS_MANAGER_CONCURRENCY,
                splay,
                shared_gens_seen,
            )
            .await
            {
                Ok(outcome) => outcome,
                Err(e) => {
                    // The splay state stays as it was for the next pass.
                    let deferred = self
                        .splay_state
                        .lock()
                        .expect("splay_state poisoned")
                        .deferred;
                    STATS::reconcile_deferred.add_value(deferred as i64);
                    return Err(e);
                }
            };

            // Reconcile counts a skipped rebuild as applied; it built nothing.
            let unchanged = manager.unchanged.load(Ordering::Relaxed);
            let rebuilt = outcome.rebuilt.saturating_sub(unchanged);
            // A pass that applies nothing is routine: the first one after
            // startup usually finds every repo unchanged.
            if outcome.built + rebuilt + outcome.dropped > 0 || !outcome.failed.is_empty() {
                info!(
                    "reconcile: built={} rebuilt={} unchanged={} dropped={} failed={} deferred={}",
                    outcome.built,
                    rebuilt,
                    unchanged,
                    outcome.dropped,
                    outcome.failed.len(),
                    outcome.deferred,
                );
            } else if unchanged > 0 || outcome.deferred > 0 {
                debug!(
                    "reconcile: no changes applied (unchanged={} deferred={})",
                    unchanged, outcome.deferred,
                );
            }
            STATS::reconcile_applied.add_value((outcome.built + rebuilt) as i64);
            STATS::reconcile_unchanged.add_value(unchanged as i64);
            STATS::reconcile_dropped.add_value(outcome.dropped as i64);
            STATS::reconcile_failed_repos.add_value(outcome.failed.len() as i64);
            STATS::reconcile_deferred.add_value(outcome.deferred as i64);
            *self.splay_state.lock().expect("splay_state poisoned") = SplayState {
                shared_gens_seen: outcome.shared_gens_seen,
                next_due: outcome.next_due,
                deferred: outcome.deferred,
            };
            let mut build_errors = self.reconcile_state.load().build_errors.clone();
            build_errors.retain(|name, _| {
                matches!(outcome.next_state.get(name), Some(RepoState::Failed { .. }))
            });
            build_errors.extend(
                outcome
                    .failed
                    .iter()
                    .map(|(name, e)| (name.clone(), format!("{e:#}"))),
            );
            self.reconcile_state.store(Arc::new(ReconcileState {
                repos: outcome.next_state,
                build_errors,
            }));
            self.unload_idle_repos();
            self.remove_unfound_repos();

            // Evict spec-hash cache entries for repos no longer in the manifest.
            // Done here (once per pass) because ConfigSource has no end-of-pass
            // hook. The std Mutex is acquired after all awaits, not across one.
            if let Some(manifest) = self.configs.manifest() {
                let live: HashSet<&str> = manifest
                    .repos()
                    .iter()
                    .map(|e| e.repo_name.as_str())
                    .collect();
                retain_live_cache_entries(&self.spec_hash_cache, &live);
            }

            Ok(())
        };
        match when_running {
            // A held lock means "skip this pass", which is a success (Ok(())).
            WhenRunning::Skip => run_exclusive(&self.reconcile_lock, body)
                .await
                .unwrap_or(Ok(())),
            WhenRunning::Wait => {
                let _guard = self.reconcile_lock.lock().await;
                body().await
            }
        }
    }

    /// Unloads the built deep-sharded repos, and repos the manifest does not
    /// list, that nothing has used for their idle window. The next request
    /// builds them again. Shallow members are skipped, so they stay built.
    fn unload_idle_repos(&self) {
        let Some(manifest) = self.configs.manifest() else {
            return;
        };
        let now = Instant::now();
        for name in self.repos.iter_loaded_names() {
            if manifest
                .repo(&name)
                .is_some_and(|entry| !entry.is_deep_sharded)
            {
                continue;
            }
            let window = justknobs::get_as::<u64>(LAZY_REPO_IDLE_UNLOAD_KNOB, Some(name.as_str()));
            if window == 0
                || !self
                    .repos
                    .unload_if_idle(&name, Duration::from_secs(window), now)
            {
                continue;
            }
            STATS::lazy_repo_unloaded.add_value(1);
            info!("Unloaded idle lazy repo: {}", name);
            let mut scuba = self.repo_factory.env.scuba_sample_builder.clone();
            scuba.add("repo", name.as_str());
            scuba.log_with_msg("Lazy repo unloaded", None);
        }
    }

    /// Removes the repos the manifest does not list that are no longer found
    /// by name ([`MononokeConfigs::found_unlisted_repo_names`]), built or not,
    /// with their subscriptions: their next request finds nothing instead of
    /// building them again.
    fn remove_unfound_repos(&self) {
        let Some(manifest) = self.configs.manifest() else {
            return;
        };
        // Names before the found list: a request subscribes a repo before it
        // adds its slot, so a slot listed here is found below unless the repo
        // went away.
        let names: Vec<String> = self.repos.iter_names().collect();
        let found: HashSet<String> = self
            .configs
            .found_unlisted_repo_names()
            .into_iter()
            .collect();
        for name in names
            .iter()
            .filter(|name| manifest.repo(name).is_none() && !found.contains(*name))
        {
            self.repos.remove(name);
            unsubscribe_if_absent(&self.repos, &self.configs, name);
            info!("Removed repo no longer found by name: {}", name);
        }
    }

    /// Re-reads the configs now, then reconciles until a pass completes with
    /// no config change arriving while it ran and no splayed rebuild waiting.
    /// Repos built only on request stay unbuilt, and a repo whose build failed
    /// is reported, not waited for.
    async fn reload(&self) -> Result<Value, ReloadError> {
        if let Some(knob) = self.killswitch
            && justknobs::eval(knob, None, None)
        {
            return Err(anyhow!("Repo config reloading is switched off by {knob}").into());
        }
        let rejected = reload_passes(|| self.reload_pass()).await?;
        let (repos, failed) = self.reloaded_repos();
        let state = serde_json::to_value(ReloadedRepos { repos })
            .context("Failed to serialize the repo states")?;
        let failed =
            (!failed.is_empty()).then(|| anyhow!("Repos failed to build: {}", failed.join(", ")));
        match (rejected, failed) {
            (None, None) => Ok(state),
            (Some(error), None) | (None, Some(error)) => Err(ReloadError::with_state(error, state)),
            (Some(rejected), Some(failed)) => Err(ReloadError::with_state(
                rejected.context(format!("{failed:#}")),
                state,
            )),
        }
    }

    /// One pass of a reload. Unlike the background loop's, it waits for a
    /// pass that is running instead of skipping.
    async fn reload_pass(&self) -> Result<ReloadPass> {
        // An edit the config watcher rejected is reported once reconcile has
        // applied the rest.
        let rejected = self.configs.refresh_now().await.err();
        let seen = self.config_changes.load(Ordering::SeqCst);
        if let Err(error) = self.pass_unless_running(WhenRunning::Wait).await {
            return Err(with_rejections(
                error,
                rejected.iter().map(|e| format!("{e:#}")),
            ));
        }
        let next_due = self
            .splay_state
            .lock()
            .expect("splay_state poisoned")
            .next_due;
        Ok(ReloadPass {
            changed: self.config_changes.load(Ordering::SeqCst) != seen,
            next_due,
            rejected,
        })
    }

    /// Every repo the manifest lists or this manager holds, as reconcile left
    /// it, and the names of those whose last build failed.
    fn reloaded_repos(&self) -> (BTreeMap<String, RepoReport>, Vec<String>) {
        let snapshot = self.reconcile_state.load_full();
        let (state, build_errors) = (&snapshot.repos, &snapshot.build_errors);
        let loaded: HashSet<String> = self.repos.iter_loaded_names().collect();
        let listed: Vec<String> = self.configs.manifest().map_or_else(Vec::new, |manifest| {
            manifest
                .repos()
                .iter()
                .map(|entry| entry.repo_name.clone())
                .collect()
        });
        let names: BTreeSet<String> = listed
            .into_iter()
            .chain(loaded.iter().cloned())
            .chain(state.keys().cloned())
            .collect();
        let repos: BTreeMap<String, RepoReport> = names
            .into_iter()
            .map(|name| {
                let report = match state.get(&name) {
                    Some(RepoState::Failed { serving, .. }) => RepoReport::Failed {
                        serving: serving.map(GenerationReport::from),
                        // Stored with the state by the pass that failed it.
                        error: build_errors
                            .get(&name)
                            .cloned()
                            .unwrap_or_else(|| "the build failed".to_owned()),
                    },
                    loaded_state if loaded.contains(&name) => RepoReport::Built {
                        generation: match loaded_state {
                            Some(RepoState::Loaded { generation }) => {
                                Some(GenerationReport::from(*generation))
                            }
                            _ => None,
                        },
                    },
                    _ if self.is_disabled(&name) => RepoReport::Disabled,
                    _ => RepoReport::NotBuilt,
                };
                (name, report)
            })
            .collect();
        let failed = repos
            .iter()
            .filter(|(_, report)| matches!(report, RepoReport::Failed { .. }))
            .map(|(name, _)| name.clone())
            .collect();
        (repos, failed)
    }

    /// Whether the manifest or the repo's spec disables it.
    fn is_disabled(&self, name: &str) -> bool {
        self.configs.is_disabled(name)
            || self
                .configs
                .live_repo_spec(name)
                .is_some_and(|(spec, _)| !spec.enabled)
    }
}

/// What one reload pass found.
struct ReloadPass {
    /// A config change was applied while the pass ran.
    changed: bool,
    /// When the next splayed rebuild is due, if one is waiting.
    next_due: Option<Instant>,
    /// Why the config watcher rejected an edit the pass re-read, if it did.
    rejected: Option<anyhow::Error>,
}

/// Runs `pass` until one finds that no config change arrived while it ran
/// and no splayed rebuild is waiting, sleeping until a waiting one is due.
/// Returns every edit a pass rejected.
async fn reload_passes<F, Fut>(mut pass: F) -> Result<Option<anyhow::Error>>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<ReloadPass>>,
{
    // A rejection can show in one pass only, such as a receiver failing on a
    // manifest that later passes see as applied, so keep each one.
    let mut rejected: Vec<String> = Vec::new();
    // Waiting for splayed rebuilds is bounded by the splay window, so only
    // passes a config change arrived during count towards giving up.
    let mut changed_passes = 0;
    while changed_passes < RELOAD_MAX_PASSES {
        let ReloadPass {
            changed,
            next_due,
            rejected: this_pass,
        } = pass()
            .await
            .map_err(|error| with_rejections(error, rejected.iter().cloned()))?;
        if let Some(error) = this_pass.map(|e| format!("{e:#}")) {
            if !rejected.contains(&error) {
                rejected.push(error);
            }
        }
        match (changed, next_due) {
            (true, _) => changed_passes += 1,
            (false, Some(due)) => tokio::time::sleep_until(due.into()).await,
            (false, None) => {
                return Ok((!rejected.is_empty()).then(|| anyhow!("{}", rejected.join("; "))));
            }
        }
    }
    Err(with_rejections(
        anyhow!("The configs kept changing during {RELOAD_MAX_PASSES} reconcile passes"),
        rejected.into_iter(),
    ))
}

/// How many reconcile passes with a config change arriving during them a
/// reload runs before it gives up.
const RELOAD_MAX_PASSES: usize = 20;

/// `error`, noting the edits the config watcher rejected before it, which a
/// failed pass would otherwise drop.
fn with_rejections(error: anyhow::Error, rejected: impl Iterator<Item = String>) -> anyhow::Error {
    let rejected: Vec<String> = rejected.collect();
    if rejected.is_empty() {
        return error;
    }
    error.context(format!(
        "Reconcile failed after the config watcher rejected: {}",
        rejected.join("; ")
    ))
}

/// The state a `config` reload reports.
#[derive(Serialize)]
struct ReloadedRepos {
    repos: BTreeMap<String, RepoReport>,
}

/// A repo as a `config` reload reports it: `{"state": ..., ...}`, with the
/// generation it serves (as reconcile recorded it at build time) flattened in.
#[derive(Debug, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum RepoReport {
    /// Built and serving.
    Built {
        #[serde(flatten)]
        generation: Option<GenerationReport>,
    },
    /// Disabled, so not served.
    Disabled,
    /// Its last build failed; the next pass retries it. A rebuild that
    /// failed keeps serving the earlier build.
    Failed {
        #[serde(flatten)]
        serving: Option<GenerationReport>,
        error: String,
    },
    /// Not built here: it builds on its first request, or another job serves it.
    NotBuilt,
}

/// A generation's hashes in hex.
#[derive(Debug, Serialize)]
struct GenerationReport {
    spec_hash: String,
    shared_gen: String,
}

impl From<RepoGeneration> for GenerationReport {
    fn from(generation: RepoGeneration) -> Self {
        Self {
            spec_hash: format!("{:016x}", generation.spec_hash),
            shared_gen: format!("{:016x}", generation.shared_gen),
        }
    }
}

/// Seconds a built deep-sharded repo may go unused before reconcile unloads
/// it, read per repo with the repo name as switch value; 0 keeps it built.
/// Shallow and eager repos stay built whatever it says.
const LAZY_REPO_IDLE_UNLOAD_KNOB: &str = "scm/mononoke:lazy_repo_idle_unload_secs";

/// Spreads rebuilds after a shared-config change over this many seconds.
const RELOAD_SPLAY_KNOB: &str = "scm/mononoke:common_config_reload_splay_secs";

/// Seconds a reconcile pass waits for one repo build.
const RECONCILE_BUILD_TIMEOUT_KNOB: &str = "scm/mononoke:config_reconcile_build_timeout_secs";

/// Awaits a repo build for at most `timeout`, so a build that never finishes
/// can't stop the reconcile loop. A build given up on is dropped, which is safe
/// because nothing is applied until it finishes; the next pass retries it.
async fn build_within<T, E: Into<anyhow::Error>>(
    name: &str,
    timeout: Duration,
    build: impl Future<Output = Result<T, E>>,
) -> Result<T> {
    let mut build = std::pin::pin!(build);
    if let Ok(result) = tokio::time::timeout(timeout, build.as_mut()).await {
        return result.map_err(Into::into);
    }
    let (poll, waiting_at) = poll_traced(build.as_mut()).await;
    if let Poll::Ready(result) = poll {
        return result.map_err(Into::into);
    }
    STATS::reconcile_build_timeouts.add_value(1);
    warn!(
        "reconcile: gave up building {name} after {timeout:?}; the next pass retries it. \
         The build was waiting at:\n{waiting_at}"
    );
    Err(anyhow!(
        "reconcile: building {name} took longer than {timeout:?}"
    ))
}

/// Polls `fut` once, and returns the poll with where `fut` waits.
#[cfg(all(
    fbcode_build,
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
async fn poll_traced<F: Future>(mut fut: Pin<&mut F>) -> (Poll<F::Output>, String) {
    use tokio::runtime::dump::Trace;

    let (poll, trace) = Trace::root(std::future::poll_fn(|cx| {
        Poll::Ready(Trace::capture(|| fut.as_mut().poll(cx)))
    }))
    .await;
    // Resolving symbols parses debuginfo, which can take seconds.
    let waiting_at = mononoke::spawn_blocking(move || trace.to_string())
        .await
        .unwrap_or_else(|e| format!("(could not resolve the trace: {e})"));
    (poll, waiting_at)
}

/// Polls `fut` once. Tracing where it waits needs Tokio's task dumps, which
/// only fbcode builds for Linux on x86_64 and aarch64 have.
#[cfg(not(all(
    fbcode_build,
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
async fn poll_traced<F: Future>(mut fut: Pin<&mut F>) -> (Poll<F::Output>, String) {
    let poll = std::future::poll_fn(|cx| Poll::Ready(fut.as_mut().poll(cx))).await;
    (poll, "(no task trace in this build)".to_string())
}

/// Wake policy (pure): the backstop, or sooner if a splayed rebuild comes due.
/// Floored at 1s: a failed or skipped pass leaves `next_due` as it was, so a due
/// time already past must not spin the loop.
fn next_wake(backstop: Duration, until_next_due: Option<Duration>) -> Duration {
    until_next_due.map_or(backstop, |due| {
        backstop.min(due.max(Duration::from_secs(1)))
    })
}

/// Interval policy (pure): the tunable value floored at 1s, so a 0 can't spin
/// the loop.
fn tick_interval_secs(knob_secs: u64) -> u64 {
    knob_secs.max(1)
}

/// Backstop interval.
fn reconcile_tick_interval() -> Duration {
    Duration::from_secs(tick_interval_secs(justknobs::get_as::<u64>(
        "scm/mononoke:config_reconcile_tick_interval_secs",
        None,
    )))
}

/// Loop mechanics for the reconcile background task: run `pass` immediately, then
/// forever wake on either a `trigger` notification or the backstop
/// `sleep(next_interval())` and run `pass` again. `next_interval` is injected (not
/// read from justknobs here) so tests can drive the loop without registered knobs.
async fn reconcile_loop<F, Fut>(
    pass: F,
    trigger: Arc<Notify>,
    mut next_interval: impl FnMut() -> Duration,
) where
    F: Fn() -> Fut,
    Fut: Future<Output = ()>,
{
    loop {
        pass().await;
        tokio::select! {
            _ = trigger.notified() => {}
            _ = tokio::time::sleep(next_interval()) => {}
        }
    }
}

/// Spawn the background reconcile loop. Owns an Arc to the driver (task is
/// `'static`); aborted on Drop. Runs one pass immediately, then again on each
/// wake — a config-change trigger, the backstop, or a splayed rebuild coming due.
fn spawn_reconcile_loop<Repo>(
    driver: Arc<ReconcileDriver<Repo>>,
    trigger: Arc<Notify>,
) -> JoinHandle<()>
where
    Repo: for<'builder> AsyncBuildable<'builder, RepoFactoryBuilder<'builder>>
        + RepoConfigRef
        + CommonConfigRef
        + Send
        + Sync
        + 'static,
{
    let wake_driver = driver.clone();
    mononoke::spawn_task(reconcile_loop(
        move || {
            let driver = driver.clone();
            async move {
                // Time the whole pass; keep the metric emission adjacent to the pass.
                let start = Instant::now();
                if let Err(e) = driver.pass().await {
                    warn!("reconcile pass failed: {e:#}");
                }
                STATS::reconcile_tick_duration_ms
                    .add_value(start.elapsed().as_millis().try_into().unwrap_or(i64::MAX));
                let assigned: HashSet<String> = driver.repos.iter_names().collect();
                STATS::repos_assigned.add_value(assigned.len() as i64);
                STATS::repos_built.add_value(driver.repos.iter_loaded_names().count() as i64);
                report_subscription_drift(&driver.configs, &assigned);
            }
        },
        trigger,
        move || {
            let next_due = wake_driver
                .splay_state
                .lock()
                .expect("splay_state poisoned")
                .next_due;
            next_wake(
                reconcile_tick_interval(),
                next_due.map(|due| due.saturating_duration_since(Instant::now())),
            )
        },
    ))
}

/// A `ConfigUpdateReceiver` that wakes the reconcile loop on any config change
/// (bulk or per-repo), and counts the change for a reload. `notify_one`
/// coalesces changes into one wake.
struct ReconcileTrigger {
    notify: Arc<Notify>,
    changes: Arc<AtomicU64>,
}

#[async_trait]
impl ConfigUpdateReceiver for ReconcileTrigger {
    async fn apply_update(
        &self,
        _repo_configs: Arc<RepoConfigs>,
        _storage_configs: Arc<StorageConfigs>,
    ) -> Result<()> {
        self.changes.fetch_add(1, Ordering::SeqCst);
        self.notify.notify_one();
        Ok(())
    }

    async fn apply_repo_update(&self, _repo_name: &str, _repo_config: &RepoConfig) -> Result<()> {
        self.changes.fetch_add(1, Ordering::SeqCst);
        self.notify.notify_one();
        Ok(())
    }
}

impl<Repo> Drop for MononokeReposManager<Repo> {
    fn drop(&mut self) {
        // Stop the loop; otherwise it would run forever on a torn-down manager.
        if let Some(handle) = self.reconcile_loop_handle.as_ref() {
            handle.abort();
            debug!("Config reconcile loop stopped: repos manager dropped");
        }
    }
}

impl<R> MononokeReposManager<R> {
    pub fn make_mononoke_api(&self) -> Result<Mononoke<R>> {
        Mononoke::new(self.repos.clone(), self.repo_names_in_tier.clone())
    }
}

/// Records how the task's spec subscriptions differ from those it should hold,
/// with the repos it has assigned, and warns about the repos that differ.
fn report_subscription_drift(configs: &MononokeConfigs, assigned: &HashSet<String>) {
    let Some(drift) = configs.subscription_drift(assigned) else {
        return;
    };
    STATS::config_subscriptions.add_value(drift.subscriptions as i64);
    STATS::config_subscription_drift.add_value((drift.missing.len() + drift.extra.len()) as i64);
    if !drift.missing.is_empty() || !drift.extra.is_empty() {
        warn!(
            "Spec subscriptions differ from the repos this task serves: missing {:?}, extra {:?}",
            &drift.missing[..drift.missing.len().min(10)],
            &drift.extra[..drift.extra.len().min(10)],
        );
    }
}

/// The (name -> default identity scheme) map of static configs, which have no
/// manifest, leaving out disabled repos.
fn build_repo_names_in_tier<'a, I>(configs: I) -> HashMap<String, CommitIdentityScheme>
where
    I: IntoIterator<Item = (&'a String, &'a RepoConfig)>,
{
    configs
        .into_iter()
        .filter(|(_, config)| config.enabled)
        .map(|(name, config)| (name.clone(), config.default_commit_identity_scheme.clone()))
        .collect()
}

const GIT_SPEC_PATH_SEGMENT: &str = "/repos/git/";
const HG_SPEC_PATH_SEGMENT: &str = "/repos/hg/";
const P4_SPEC_PATH_SEGMENT: &str = "/repos/p4/";

/// The identity scheme of a manifest entry, from where its spec lives.
/// Configerator keeps Git repo specs under `repos/git/`, Mercurial repo
/// specs under `repos/hg/` and Perforce mirror specs under `repos/p4/`, with
/// no exceptions in the tree (10,051 and 52 entries in the SCS manifest on
/// 2026-10-05). Anything else is `UNKNOWN`: it is still listed, but never
/// matches a scheme filter.
fn scheme_from_config_path(config_path: &str) -> CommitIdentityScheme {
    if config_path.contains(GIT_SPEC_PATH_SEGMENT) {
        CommitIdentityScheme::GIT
    } else if config_path.contains(HG_SPEC_PATH_SEGMENT) {
        CommitIdentityScheme::HG
    } else if config_path.contains(P4_SPEC_PATH_SEGMENT) {
        CommitIdentityScheme::P4
    } else {
        CommitIdentityScheme::UNKNOWN
    }
}

/// Tier-wide (name -> scheme) map as a pure function of the manifest: every
/// entry its spec does not disable, no spec reads, no per-task state. The manifest is what the tier
/// serves, so the map is complete by construction and cannot shrink with what
/// this task happens to have cached.
fn repo_names_from_manifest(manifest: &ServiceManifest) -> HashMap<String, CommitIdentityScheme> {
    manifest
        .repos()
        .iter()
        .filter(|entry| entry.enabled != Some(false))
        .map(|entry| {
            (
                entry.repo_name.clone(),
                scheme_from_config_path(&entry.config_path),
            )
        })
        .collect()
}

/// A `ConfigUpdateReceiver` that rebuilds the tier-wide repo names map from the
/// manifest on every config change. Repo (re)building is owned by the
/// reconcile loop; reconcile does not maintain this map, so it lives here.
pub struct MononokeConfigUpdateReceiver {
    // Shared with MononokeReposManager and Mononoke<R>, so `list_repos` sees
    // newly-added repos without waiting for a process restart.
    repo_names_in_tier: Arc<ArcSwap<HashMap<String, CommitIdentityScheme>>>,
    // Weak: MononokeConfigs owns the receiver list.
    configs: Weak<MononokeConfigs>,
    // Held while the map is rebuilt, so an older manifest can't be stored over a
    // newer one.
    refresh_lock: Mutex<()>,
}

impl MononokeConfigUpdateReceiver {
    fn new(
        repo_names_in_tier: Arc<ArcSwap<HashMap<String, CommitIdentityScheme>>>,
        configs: Weak<MononokeConfigs>,
    ) -> Self {
        Self {
            repo_names_in_tier,
            configs,
            refresh_lock: Mutex::new(()),
        }
    }

    /// Rebuilds the map from the configs' manifest, and returns its repo count.
    /// Static configs have no manifest and never change. The handle always
    /// holds the last good manifest, so a manifest is never lost.
    fn refresh(&self) -> Option<usize> {
        let _guard = self.refresh_lock.lock().expect("refresh_lock poisoned");
        let manifest = self.configs.upgrade().and_then(|c| c.manifest())?;
        self.repo_names_in_tier
            .store(Arc::new(repo_names_from_manifest(&manifest)));
        Some(manifest.repos().len())
    }
}

#[async_trait]
impl ConfigUpdateReceiver for MononokeConfigUpdateReceiver {
    async fn apply_update(&self, _: Arc<RepoConfigs>, _: Arc<StorageConfigs>) -> Result<()> {
        if let Some(repos) = self.refresh() {
            STATS::tier_names_manifest_len.add_value(repos as i64);
        }
        STATS::tier_names_len.add_value(self.repo_names_in_tier.load().len() as i64);
        Ok(())
    }
}

#[cfg(test)]
mod tests;
