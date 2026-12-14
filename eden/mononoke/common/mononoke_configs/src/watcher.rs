/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! `unified_config_watcher` + its supporting helpers.
//!
//! The watcher is a single tokio task that owns three event sources:
//!
//! 1. **Config source** [`ConfigSource`] — fires on tier manifest or
//!    deployment changes (repo add/remove, sharding mode flips)
//! 2. **Per-repo control channel** `mpsc::UnboundedReceiver<RepoHandleEvent>` —
//!    notifies the loop when a new per-repo `ConfigHandle<RepoSpec>` is installed
//!    by `load_repo_config_handle` / `ensure_repo_config_handle` (ShardManager
//!    on_add_shard, loads on request)
//! 3. **Per-repo wait fan-in** `FuturesUnordered<wait_one>` — one in-flight
//!    future per per-repo watcher; fires when a repo's RepoSpec content changes
//!
//! All three arms feed a single `tokio::select!` so config-application work
//! serializes within one task.

use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::hash_map::Entry;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use anyhow::anyhow;
use cached_config::ConfigStore;
use cached_config::ConfigUpdateWatcher;
use futures::future::join_all;
use futures::stream::FuturesUnordered;
use futures::stream::StreamExt;
use metaconfig_parser::ConfigFor;
use metaconfig_parser::RepoConfigEntry;
use metaconfig_parser::RepoConfigs;
use metaconfig_parser::ServiceManifest;
use metaconfig_parser::SharedGenerations;
use metaconfig_parser::StorageConfigs;
use metaconfig_types::CommonConfig;
use metaconfig_types::RepoConfig;
use metaconfig_types::RepoConfigSource;
use repos::MononokeService;
use repos::RepoSpec;
use repos::TierRepoEntry;
use stats::prelude::*;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tracing::debug;
use tracing::error;
use tracing::info;
use tracing::warn;

use crate::RepoHandles;
use crate::STATS;
use crate::Swappable;
use crate::manifest_source::ManifestSource;
use crate::receiver::ConfigUpdateReceiver;
use crate::source_of;
use crate::spec_provider::RepoSpecHandle;

const LIVENESS_INTERVAL: Duration = Duration::from_secs(300);

/// Kill switch for reusing unchanged `RepoSpec` parses in the bulk manifest pass.
const INCREMENTAL_RELOAD_KNOB: &str = "scm/mononoke:incremental_manifest_reload";

/// Kill switch for moving a repo's subscription when its spec moves to another
/// config path.
const FOLLOW_MOVED_SPECS_KNOB: &str = "scm/mononoke:configs_follow_moved_repo_specs";

/// Result of awaiting one per-repo watcher fire. Owns the watcher so the
/// caller can re-push a fresh wait future for it without re-subscribing.
type PerRepoWaitResult = (String, Result<Arc<RepoSpec>>, ConfigUpdateWatcher<RepoSpec>);

/// Boxed `wait_one` future. Trait-object form because `FuturesUnordered`
/// can't be generic over a concrete async-fn type.
type PerRepoFuture = Pin<Box<dyn std::future::Future<Output = PerRepoWaitResult> + Send>>;

/// Notification sent to `unified_config_watcher` when a new per-repo handle
/// is registered. Removal is implicit (the watcher's `wait_for_next` returns
/// `Err` when the handle is dropped — see comment on `handle_per_repo_fire`).
pub(crate) enum RepoHandleEvent {
    Added(String, ConfigUpdateWatcher<RepoSpec>),
    /// Apply whatever the config handles hold now, then acknowledge, so a
    /// caller that forced a re-read knows it has been applied, or why some
    /// of it was not.
    Flush(oneshot::Sender<Result<()>>),
}

/// Where the watcher sources bulk config from: the manifest (a tier's, or a
/// service's view of a deployment) is authoritative; `tier` resolves
/// `tier_overrides`.
pub(crate) struct ConfigSource {
    pub(crate) manifest: Arc<ManifestSource>,
    pub(crate) tier: String,
    /// The service whose per-service settings resolve repo configs.
    pub(crate) service: Option<MononokeService>,
}

impl ConfigSource {
    fn config_for(&self) -> ConfigFor {
        ConfigFor {
            tier: self.tier.clone(),
            service: self.service,
        }
    }
}

/// Background task that periodically bumps the `liveness_count` stat so
/// monitoring can detect a hung config-update task. Spawned alongside
/// `unified_config_watcher` in `MononokeConfigs::new`.
pub(crate) async fn liveness_updater() {
    loop {
        STATS::liveness_count.add_value(1);
        tokio::time::sleep(LIVENESS_INTERVAL).await;
    }
}

/// Spurious-reload dedup; `None` (nothing applied yet) counts as changed.
fn content_changed<T: PartialEq>(prev: &Option<Arc<T>>, current: &Arc<T>) -> bool {
    match prev {
        Some(p) => **p != **current,
        None => true,
    }
}

/// Per-repo analogue of [`content_changed`]: did the `RepoSpec` change from the
/// last-applied content? `None` (nothing recorded yet) counts as changed.
fn spec_content_changed(prev: Option<&Arc<RepoSpec>>, current: &RepoSpec) -> bool {
    match prev {
        Some(p) => **p != *current,
        None => true,
    }
}

/// Awaits the next event from the per-repo control channel. If split-loading
/// is disabled (rx is None) this parks forever, mirroring `wait_for_handle`.
async fn wait_for_event(
    rx: &mut Option<mpsc::UnboundedReceiver<RepoHandleEvent>>,
) -> Option<RepoHandleEvent> {
    match rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

/// Awaits the next item from a stream, parking forever when the stream is
/// empty or terminated. Keeps the per-repo `FuturesUnordered` arm of the
/// `select!` valid before any per-repo watchers have been registered.
async fn next_or_pending<S>(stream: &mut S) -> S::Item
where
    S: futures::Stream + Unpin,
{
    match stream.next().await {
        Some(item) => item,
        None => std::future::pending().await,
    }
}

/// One per-repo wait. Takes ownership of the watcher and returns it alongside
/// the wait result so the caller can re-push the next wait into a
/// `FuturesUnordered` without re-creating the underlying subscription.
async fn wait_one(
    repo_name: String,
    mut watcher: ConfigUpdateWatcher<RepoSpec>,
) -> PerRepoWaitResult {
    let result = watcher.wait_for_next().await;
    (repo_name, result, watcher)
}

/// Register a per-repo watcher, seeding `prev_specs` with the repo's current
/// content so even a one-shot spurious version bump is deduped on its first fire.
fn push_per_repo_watcher(
    name: String,
    watcher: ConfigUpdateWatcher<RepoSpec>,
    repo_handles: &RepoHandles,
    prev_specs: &mut HashMap<String, Arc<RepoSpec>>,
    per_repo_wait_futures: &mut FuturesUnordered<PerRepoFuture>,
) {
    match repo_handles.read() {
        Ok(handles) => {
            if let Some(subscription) = handles.get(&name) {
                prev_specs.insert(name.clone(), subscription.handle.get());
            }
        }
        Err(e) => error!("repo_handles lock poisoned seeding prev_spec for {name}: {e}"),
    }
    per_repo_wait_futures.push(Box::pin(wait_one(name, watcher)));
}

/// Free function (not an inline async block) so the compiler infers a concrete
/// future type. Required to avoid an "implementation of FnOnce is not general
/// enough" HRTB error when used inside a `FuturesUnordered` over a
/// `Vec<Arc<dyn ConfigUpdateReceiver>>` whose `dyn Trait` lifetime variance
/// trips the closure-bound inference inside a spawned `'static` task.
async fn dispatch_apply_repo_update(
    receiver: Arc<dyn ConfigUpdateReceiver>,
    repo_name: String,
    repo_config: RepoConfig,
) -> Result<()> {
    receiver.apply_repo_update(&repo_name, &repo_config).await
}

/// Applies a per-repo config update, the config and where it came from,
/// atomically against the bulk `RepoConfigs` Arc and the receiver-side state.
///
/// **Ordering matters**: the bulk Arc is patched FIRST so receivers that read
/// `MononokeConfigs::repo_configs()` during `apply_repo_update` see the new
/// state for `repo_name`. The trait comment on
/// `ConfigUpdateReceiver::apply_repo_update` documents this ordering invariant
/// ("the caller must have already swapped in the new config").
///
/// Returns `true` iff every receiver's `apply_repo_update` succeeded. The
/// caller increments the per-refresh success/failure stats so per-refresh
/// counts stay mutually exclusive even when N receivers fail on one refresh.
async fn apply_per_repo_update(
    repo_name: &str,
    new_config: RepoConfig,
    source: RepoConfigSource,
    repo_configs: &Swappable<RepoConfigs>,
    update_receivers: &Swappable<Vec<Arc<dyn ConfigUpdateReceiver>>>,
) -> Result<()> {
    // (a) Patch the bulk RepoConfigs Arc via rcu. The closure runs at least
    // once and re-runs on any concurrent writer's CAS failure, so this is
    // safe against the other rcu writer (`get_or_load_repo_config`) without
    // any lock.
    repo_configs.rcu(|current| {
        let mut next = (**current).clone();
        // Via insert_repo to keep repos_by_id consistent (and Arc-wrap).
        next.insert_repo(
            repo_name.to_owned(),
            RepoConfigEntry {
                config: new_config.clone(),
                source: source.clone(),
            },
        );
        next
    });

    // (b) Call apply_repo_update on each receiver concurrently via
    // FuturesUnordered. In practice there are typically 1-2 receivers; the
    // unbounded fan-out is safe because the receiver count is governed by
    // `register_for_update` call sites in each service binary (not by repo
    // count or request volume).
    // Snapshot receivers to an owned Vec so each future owns its Arc rather
    // than borrowing into the unified_config_watcher task's frame.
    let mut futs: FuturesUnordered<_> = update_receivers
        .load()
        .iter()
        .cloned()
        .map(|r| dispatch_apply_repo_update(r, repo_name.to_owned(), new_config.clone()))
        .collect();
    let mut first_failure = None;
    while let Some(result) = futs.next().await {
        if let Err(e) = result {
            error!("apply_repo_update for repo {repo_name} failed on a receiver: {e:?}");
            first_failure.get_or_insert(e);
        }
    }
    match first_failure {
        None => Ok(()),
        Some(e) => Err(e.context(format!(
            "The config of {repo_name} was applied, but a receiver failed to act on it"
        ))),
    }
}

/// Unified config watcher: monitors the tier manifest and a dynamic set of
/// per-repo `ConfigHandle<RepoSpec>` watchers via `tokio::select!`, applying
/// changes exactly once.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn unified_config_watcher(
    config_source: ConfigSource,
    repo_handles: Arc<RepoHandles>,
    config_store: ConfigStore,
    repo_configs: Swappable<RepoConfigs>,
    storage_configs: Swappable<StorageConfigs>,
    update_receivers: Swappable<Vec<Arc<dyn ConfigUpdateReceiver>>>,
    mut repo_handle_event_rx: Option<mpsc::UnboundedReceiver<RepoHandleEvent>>,
) {
    let mut manifest_watcher = match config_source.manifest.watcher() {
        Ok(watcher) => watcher,
        Err(e) => {
            error!("Failed to create manifest watcher, unified_config_watcher exiting: {e:?}");
            return;
        }
    };

    let mut state = ReloadState::default();

    // Last-applied RepoSpec per repo; lets the per-repo arm skip spurious
    // identical-content reloads. Seeded at registration.
    let mut prev_specs: HashMap<String, Arc<RepoSpec>> = HashMap::new();

    // Per-repo watcher set, fed by the control-channel arm and sync_repo_handles.
    let mut per_repo_wait_futures: FuturesUnordered<PerRepoFuture> = FuturesUnordered::new();

    // Bootstrap: seeds `prev_manifest` (per-repo fires defer until set) + subscribes manifest repos.
    run_reload_pass(
        &config_source,
        &repo_handles,
        &config_store,
        &repo_configs,
        &storage_configs,
        &update_receivers,
        &mut state,
        &mut prev_specs,
        &mut per_repo_wait_futures,
    )
    .await;

    loop {
        tokio::select! {
            result = manifest_watcher.wait_for_next() => {
                if let Err(e) = result {
                    error!("Error waiting for manifest config update: {e:?}");
                    continue;
                }
            }
            event = wait_for_event(&mut repo_handle_event_rx) => {
                match event {
                    Some(RepoHandleEvent::Added(name, watcher)) => {
                        debug!("Registering per-repo watcher for {name}");
                        push_per_repo_watcher(
                            name,
                            watcher,
                            &repo_handles,
                            &mut prev_specs,
                            &mut per_repo_wait_futures,
                        );
                    }
                    Some(RepoHandleEvent::Flush(applied)) => {
                        // Applies what the handles hold now instead of waiting
                        // for their watchers to fire, so the acknowledgement
                        // follows every change the caller's re-read found.
                        let mut rejected = run_reload_pass(
                            &config_source,
                            &repo_handles,
                            &config_store,
                            &repo_configs,
                            &storage_configs,
                            &update_receivers,
                            &mut state,
                            &mut prev_specs,
                            &mut per_repo_wait_futures,
                        )
                        .await;
                        // A receiver that failed on the manifest in use
                        // still holds an older config.
                        rejected.extend(
                            state
                                .receiver_failures
                                .iter()
                                .map(|failure| anyhow!("{failure}")),
                        );
                        // As each watcher firing would, drop the repos whose
                        // spec no longer serves this tier before applying the rest.
                        if drop_repos_that_stopped_serving(
                            &config_source.tier,
                            state.prev_manifest.as_deref(),
                            &repo_handles,
                            &repo_configs,
                            &mut prev_specs,
                        ) {
                            rejected.extend(
                                notify_receivers(
                                    repo_configs.load_full(),
                                    &storage_configs,
                                    &update_receivers,
                                    false,
                                )
                                .await,
                            );
                        }
                        rejected.extend(
                            apply_repo_specs(
                                &repo_handles,
                                &config_source.config_for(),
                                state.prev_manifest.as_deref(),
                                &repo_configs,
                                &update_receivers,
                                &mut prev_specs,
                            )
                            .await,
                        );
                        // The caller may have stopped waiting.
                        let _ = applied.send(flush_result(rejected));
                    }
                    None => {
                        // Sender side dropped — disable this arm so wait_for_event parks.
                        repo_handle_event_rx = None;
                    }
                }
                continue;
            }
            (name, result, watcher) = next_or_pending(&mut per_repo_wait_futures) => {
                if drop_repo_that_stopped_serving(
                    &name,
                    &config_source.tier,
                    state.prev_manifest.as_deref(),
                    &repo_handles,
                    &repo_configs,
                ) {
                    prev_specs.remove(&name);
                    notify_receivers(repo_configs.load_full(), &storage_configs, &update_receivers, false).await;
                    continue;
                }
                handle_per_repo_fire(
                    name,
                    result,
                    watcher,
                    &repo_handles,
                    Some(config_source.config_for()),
                    state.prev_manifest.as_deref(),
                    &repo_configs,
                    &update_receivers,
                    &mut per_repo_wait_futures,
                    &mut prev_specs,
                ).await;
                continue;
            }
        }

        run_reload_pass(
            &config_source,
            &repo_handles,
            &config_store,
            &repo_configs,
            &storage_configs,
            &update_receivers,
            &mut state,
            &mut prev_specs,
            &mut per_repo_wait_futures,
        )
        .await;
    }
}

/// State one reload pass hands to the next; extracted so `run_reload_pass` is unit-testable.
#[derive(Default)]
struct ReloadState {
    /// Last applied manifest; advanced only by a fully successful pass.
    prev_manifest: Option<Arc<ServiceManifest>>,
    /// Reused on equal re-parse to keep pointer identity stable.
    cached_manifest_storage: Option<Arc<StorageConfigs>>,
    /// Parse results from the last committed manifest pass, each valid against the shared configs
    /// its spec names in `prev_manifest`.
    parsed_specs: HashMap<String, ParsedSpec>,
    /// How receivers failed on `prev_manifest`. Every flush reports these
    /// until a later manifest reaches every receiver, as passes skip a
    /// manifest already committed.
    receiver_failures: Vec<String>,
}

/// A `RepoSpec` and the `RepoConfig` it parsed into, so an unchanged spec skips the re-parse.
#[derive(Clone)]
struct ParsedSpec {
    spec: Arc<RepoSpec>,
    /// The manifest entry the spec was parsed for.
    manifest_entry: TierRepoEntry,
    entry: Arc<RepoConfigEntry>,
}

/// One reload pass; everything fallible returns before the commit. Returns
/// what it rejected and keeps receiver failures in `state`, all already
/// logged: only a flush reports them to a caller.
#[expect(
    clippy::too_many_arguments,
    reason = "pass body extracted from the watcher loop for testability; \
              the arguments are the loop's captured environment"
)]
async fn run_reload_pass(
    config_source: &ConfigSource,
    repo_handles: &RepoHandles,
    config_store: &ConfigStore,
    repo_configs: &Swappable<RepoConfigs>,
    storage_configs: &Swappable<StorageConfigs>,
    update_receivers: &Swappable<Vec<Arc<dyn ConfigUpdateReceiver>>>,
    state: &mut ReloadState,
    prev_specs: &mut HashMap<String, Arc<RepoSpec>>,
    per_repo_wait_futures: &mut FuturesUnordered<PerRepoFuture>,
) -> Vec<anyhow::Error> {
    run_manifest_reload_pass(
        &config_source.manifest,
        config_source.config_for(),
        repo_handles,
        config_store,
        repo_configs,
        storage_configs,
        update_receivers,
        state,
        prev_specs,
        per_repo_wait_futures,
    )
    .await
}

/// Manifest-authoritative pass: a parse failure aborts before any state
/// mutation (keep-last-known-good; the retry survives the content dedup).
#[expect(
    clippy::too_many_arguments,
    reason = "pass body extracted from the watcher loop for testability; \
              the arguments are the loop's captured environment"
)]
async fn run_manifest_reload_pass(
    manifest_source: &ManifestSource,
    config_for: ConfigFor,
    repo_handles: &RepoHandles,
    config_store: &ConfigStore,
    repo_configs: &Swappable<RepoConfigs>,
    storage_configs: &Swappable<StorageConfigs>,
    update_receivers: &Swappable<Vec<Arc<dyn ConfigUpdateReceiver>>>,
    state: &mut ReloadState,
    prev_specs: &mut HashMap<String, Arc<RepoSpec>>,
    per_repo_wait_futures: &mut FuturesUnordered<PerRepoFuture>,
) -> Vec<anyhow::Error> {
    let current_manifest = manifest_source.get();
    if !content_changed(&state.prev_manifest, &current_manifest) {
        STATS::spurious_reload_suppressed.add_value(1);
        debug!("Config version bumped but content identical, skipping reload");
        return Vec::new();
    }

    // The first pass only seeds state; a real change is worth an info line.
    let bootstrap = state.prev_manifest.is_none();
    if bootstrap {
        debug!("Seeding manifest state");
    } else {
        info!("Manifest config content changed, applying update");
    }

    // Parse first: fail closed before any state mutation.
    let (common, storage) = match current_manifest.parse_common_and_storage() {
        Ok(parsed) => parsed,
        Err(e) => {
            error!(
                "Failed to parse common/storage from the manifest, \
                 keeping last known good config: {e:?}"
            );
            STATS::manifest_common_parse_failure.add_value(1);
            STATS::refresh_failure_count.add_value(1);
            return vec![
                e.context("The manifest does not parse, so the previous config stays in use"),
            ];
        }
    };

    match sync_repo_handles(
        &current_manifest,
        &config_for.tier,
        repo_handles,
        config_store,
        bootstrap,
    ) {
        Ok(new_watchers) => {
            // Register new watchers so per-repo changes propagate without a bulk reload.
            for (name, watcher) in new_watchers {
                push_per_repo_watcher(
                    name,
                    watcher,
                    repo_handles,
                    prev_specs,
                    per_repo_wait_futures,
                );
            }
        }
        Err(e) => {
            // Don't advance prev_manifest: transient failures retry on the next fire.
            error!("Failed to sync repo handles: {e:?}");
            STATS::refresh_failure_count.add_value(1);
            return vec![e.context(
                "Failed to subscribe to the manifest's repos, so the previous config stays in use",
            )];
        }
    }

    // Reuse the previous Arc on equal content to keep pointer identity stable.
    let storage = match state.cached_manifest_storage.take() {
        Some(cached) if *cached == storage => cached,
        _ => Arc::new(storage),
    };
    state.cached_manifest_storage = Some(storage.clone());

    // Rebuilt every pass so repos that left the manifest or failed to parse drop out.
    let mut parsed_specs = HashMap::with_capacity(current_manifest.repos().len());
    let mut rejected = Vec::new();

    // Scoped so the repo_handles read guard is dropped before any await below.
    let (merged, handle_names) = {
        let handles = match repo_handles.read() {
            Ok(h) => h,
            Err(e) => {
                error!("Failed to read repo handles lock: {e:?}");
                STATS::refresh_failure_count.add_value(1);
                return vec![anyhow!("The repo handles lock is poisoned: {e}")];
            }
        };
        // Served snapshot for per-repo keep-last-known-good below.
        let served = repo_configs.load_full();
        // A parse depends on its spec and the shared configs the spec names, so it
        // stays valid while the spec and its shared generation are unchanged.
        let shared_generations = if justknobs::eval(INCREMENTAL_RELOAD_KNOB, None, None) {
            state.prev_manifest.as_ref().and_then(|prev| {
                match (
                    SharedGenerations::new(&prev.storage, prev.presets.as_ref()),
                    SharedGenerations::new(
                        &current_manifest.storage,
                        current_manifest.presets.as_ref(),
                    ),
                ) {
                    (Ok(before), Ok(after)) => Some((before, after)),
                    (Err(e), _) | (_, Err(e)) => {
                        warn!("Failed to hash shared configs, so parsing every repo again: {e:?}");
                        None
                    }
                }
            })
        } else {
            None
        };
        let mut repos = RepoConfigs::new(HashMap::new(), CommonConfig::default()).repos;
        for entry in current_manifest.repos() {
            if let Some(subscription) = handles.get(&entry.repo_name) {
                let (spec, version_info) = subscription.handle.get_with_version();
                // The previous parse, if the shared configs its spec names are unchanged.
                let previous = shared_generations.as_ref().and_then(|(before, after)| {
                    state.parsed_specs.get(&entry.repo_name).filter(|parsed| {
                        before.of_repo(&parsed.spec, &config_for.tier)
                            == after.of_repo(&parsed.spec, &config_for.tier)
                    })
                });
                // Reuse only a parse that is still the one served: the per-repo path and on-demand
                // loads replace served configs without going through this cache.
                let reusable = previous.filter(|parsed| {
                    (Arc::ptr_eq(&parsed.spec, &spec) || *parsed.spec == *spec)
                        && parsed.manifest_entry == *entry
                        && served
                            .repos
                            .get(&entry.repo_name)
                            .is_some_and(|served| Arc::ptr_eq(served, &parsed.entry))
                });
                if let Some(parsed) = reusable {
                    STATS::bulk_reload_spec_reused.add_value(1);
                    repos.insert(entry.repo_name.clone(), parsed.entry.clone());
                    // Hold the live Arc, not the old one, so a no-op version bump does not pin a duplicate.
                    parsed_specs.insert(
                        entry.repo_name.clone(),
                        ParsedSpec {
                            spec,
                            manifest_entry: entry.clone(),
                            entry: parsed.entry.clone(),
                        },
                    );
                    continue;
                }
                STATS::bulk_reload_spec_parsed.add_value(1);
                match current_manifest.repo_config(
                    &entry.repo_name,
                    RepoSpec::clone(&spec),
                    config_for.clone(),
                ) {
                    Ok(config) => {
                        let parsed_entry = Arc::new(RepoConfigEntry {
                            config,
                            source: source_of(version_info),
                        });
                        repos.insert(entry.repo_name.clone(), parsed_entry.clone());
                        parsed_specs.insert(
                            entry.repo_name.clone(),
                            ParsedSpec {
                                spec,
                                manifest_entry: entry.clone(),
                                entry: parsed_entry,
                            },
                        );
                    }
                    Err(e) => {
                        error!("Keeping the last served config, if any: {e:?}");
                        STATS::per_repo_refresh_failure_count.add_value(1);
                        rejected.push(e.context(format!(
                            "The spec of {} does not parse, so its previous config stays in use",
                            entry.repo_name
                        )));
                        // Keep-last-known-good: never drop a served repo on a transient failure.
                        if let Some(served_entry) = served.repos.get(&entry.repo_name) {
                            repos.insert(entry.repo_name.clone(), served_entry.clone());
                        }
                        // Carry the last good parse so a spec fixed back to it is not re-parsed.
                        if let Some(parsed) = previous {
                            parsed_specs.insert(entry.repo_name.clone(), parsed.clone());
                        }
                    }
                }
            } else {
                STATS::merge_skipped_no_handle.add_value(1);
            }
        }
        // from_arc_map rebuilds repos_by_id from the merged map.
        let handle_names: HashSet<String> = handles.keys().cloned().collect();
        (RepoConfigs::from_arc_map(repos, common), handle_names)
    };

    // Commit only now: everything above can `return`.
    // rcu overlay, not a blind store: keep repos rcu-inserted by concurrent
    // loads after the merge snapshot, and repos the manifest does not list
    // whose handle sync_repo_handles kept, unchanged; other non-members drop.
    repo_configs.rcu(|current| {
        let mut repos = merged.repos.clone();
        for (name, entry) in current.repos.iter() {
            if (current_manifest.repo(name).is_some() || handle_names.contains(name))
                && !repos.contains_key(name)
            {
                repos.insert(name.clone(), entry.clone());
            }
        }
        RepoConfigs::from_arc_map(repos, merged.common.clone())
    });
    state.prev_manifest = Some(current_manifest);
    state.parsed_specs = parsed_specs;
    storage_configs.store(storage);
    state.receiver_failures = notify_receivers(
        repo_configs.load_full(),
        storage_configs,
        update_receivers,
        bootstrap,
    )
    .await
    .iter()
    .map(|failure| format!("{failure:#}"))
    .collect();
    rejected
}

/// Fan the committed bulk update out to receivers and bump the refresh stats.
async fn notify_receivers(
    new_configs: Arc<RepoConfigs>,
    storage_configs: &Swappable<StorageConfigs>,
    update_receivers: &Swappable<Vec<Arc<dyn ConfigUpdateReceiver>>>,
    bootstrap: bool,
) -> Vec<anyhow::Error> {
    let current_storage = storage_configs.load_full();
    let receivers = update_receivers.load();
    let results = join_all(
        receivers
            .iter()
            .map(|r| r.apply_update(new_configs.clone(), current_storage.clone())),
    )
    .await;
    let failures: Vec<anyhow::Error> = results
        .into_iter()
        .enumerate()
        .filter_map(|(i, result)| {
            let e = result.err()?;
            error!("Config update receiver {i} failed: {e:?}");
            Some(e.context("The config update was applied, but a receiver failed to act on it"))
        })
        .collect();
    if !failures.is_empty() {
        STATS::refresh_failure_count.add_value(1);
    } else {
        if bootstrap {
            debug!("Seeded config state");
        } else {
            info!("Successfully applied config update");
        }
        STATS::refresh_success_count.add_value(1);
        // Keep the timeseries alive for OneDetection alerting
        STATS::refresh_failure_count.add_value(0);
    }
    failures
}

/// Body of the per-repo `select!` arm — extracted so the main loop reads as
/// straight-line orchestration rather than nested control flow.
///
/// Pure with respect to global state (everything is passed by argument) so
/// the per-repo dispatch logic can be unit-tested directly without spinning
/// up the watcher's full `select!` loop. See `tests::handle_per_repo_fire_*`.
///
/// `Err` = the watch Sender dropped (repo removed, or a duplicate handle lost
/// an insert race): the watcher is dead, don't re-push. Never transient.
#[allow(clippy::too_many_arguments)]
async fn handle_per_repo_fire(
    name: String,
    result: Result<Arc<RepoSpec>>,
    watcher: ConfigUpdateWatcher<RepoSpec>,
    repo_handles: &RepoHandles,
    config_for: Option<ConfigFor>,
    prev_manifest: Option<&ServiceManifest>,
    repo_configs: &Swappable<RepoConfigs>,
    update_receivers: &Swappable<Vec<Arc<dyn ConfigUpdateReceiver>>>,
    per_repo_wait_futures: &mut FuturesUnordered<PerRepoFuture>,
    prev_specs: &mut HashMap<String, Arc<RepoSpec>>,
) {
    // Handle removed concurrently by remove_repo_config_handle (which drops
    // the ConfigHandle, closing the watcher channel). Don't re-push.
    let subscription = match repo_handles.read() {
        Ok(h) => h.get(&name).cloned(),
        Err(e) => {
            error!("repo_handles lock poisoned dispatching per-repo update for {name}: {e:?}");
            STATS::per_repo_refresh_failure_count.add_value(1);
            return;
        }
    };
    let Some(subscription) = subscription else {
        debug!("Per-repo watcher fired for absent repo {name}, dropping");
        prev_specs.remove(&name);
        return;
    };

    if let Err(e) = result {
        // Dead watcher; a live handle may remain (checked above), so leave its dedup seed.
        debug!("Per-repo watcher for {name} closed: {e:?}");
        return;
    }

    // A rejected spec is logged where it is rejected.
    if let SpecUpdate::Unchanged = apply_repo_spec(
        &name,
        &subscription,
        config_for,
        prev_manifest,
        repo_configs,
        update_receivers,
        prev_specs,
    )
    .await
    {
        STATS::spurious_reload_suppressed.add_value(1);
        debug!("Per-repo config content unchanged for {name}, skipping reload");
    }
    // Re-push so we observe the next update for this watcher.
    per_repo_wait_futures.push(Box::pin(wait_one(name, watcher)));
}

/// Applies the spec of every subscribed repo whose content differs from the
/// last applied, as its watcher firing would.
async fn apply_repo_specs(
    repo_handles: &RepoHandles,
    config_for: &ConfigFor,
    prev_manifest: Option<&ServiceManifest>,
    repo_configs: &Swappable<RepoConfigs>,
    update_receivers: &Swappable<Vec<Arc<dyn ConfigUpdateReceiver>>>,
    prev_specs: &mut HashMap<String, Arc<RepoSpec>>,
) -> Vec<anyhow::Error> {
    let handles: Vec<(String, RepoSpecHandle)> = match repo_handles.read() {
        Ok(handles) => handles
            .iter()
            .map(|(name, subscription)| (name.clone(), subscription.clone()))
            .collect(),
        Err(e) => {
            error!("repo_handles lock poisoned applying repo specs: {e:?}");
            return vec![anyhow!("The repo handles lock is poisoned: {e}")];
        }
    };
    let mut rejected = Vec::new();
    for (name, subscription) in handles {
        if let SpecUpdate::Rejected(e) = apply_repo_spec(
            &name,
            &subscription,
            Some(config_for.clone()),
            prev_manifest,
            repo_configs,
            update_receivers,
            prev_specs,
        )
        .await
        {
            rejected.push(e);
        }
    }
    rejected
}

/// What applying a repo's current spec did.
enum SpecUpdate {
    /// Its content is the one last applied.
    Unchanged,
    /// Applied, or left for the bulk pass that applies the manifest naming it.
    Handled,
    /// Not applied, or applied with a receiver failing on it. Already logged.
    Rejected(anyhow::Error),
}

/// What a flush acknowledges: the changes it could not apply, if any.
fn flush_result(rejected: Vec<anyhow::Error>) -> Result<()> {
    if rejected.is_empty() {
        return Ok(());
    }
    let reasons: Vec<String> = rejected.iter().map(|e| format!("{e:#}")).collect();
    Err(anyhow!(
        "Config changes were rejected or not fully applied: {}",
        reasons.join("; ")
    ))
}

/// Applies the spec `name`'s `subscription` holds now.
async fn apply_repo_spec(
    name: &str,
    subscription: &RepoSpecHandle,
    config_for: Option<ConfigFor>,
    prev_manifest: Option<&ServiceManifest>,
    repo_configs: &Swappable<RepoConfigs>,
    update_receivers: &Swappable<Vec<Arc<dyn ConfigUpdateReceiver>>>,
    prev_specs: &mut HashMap<String, Arc<RepoSpec>>,
) -> SpecUpdate {
    // One snapshot of the repo's current handle gives the spec and its version,
    // at least as new as the fire. A fire from a handle the repo no longer reads
    // (its spec moved) can't bring back the old spec.
    let (spec, version_info) = subscription.handle.get_with_version();

    // Skip spurious version bumps: identical RepoSpec content -> no parse/rebuild
    // (repo_factory::build re-preloads the commit graph). Raw compare.
    if !spec_content_changed(prev_specs.get(name), &spec) {
        // Repoint at the new Arc (same content) to release the old allocation
        // and keep sharing storage with the live handle instead of pinning a dup.
        prev_specs.insert(name.to_owned(), spec);
        return SpecUpdate::Unchanged;
    }

    let Some(config_for) = config_for else {
        error!(
            "Per-repo watcher fired with no service or tier to resolve configs for (repo {name}); skipping"
        );
        STATS::per_repo_refresh_failure_count.add_value(1);
        return SpecUpdate::Rejected(anyhow!(
            "No tier is set to apply the spec of {name} against"
        ));
    };
    let Some(manifest_for_storage) = prev_manifest else {
        // Manifest watcher hasn't fired yet — we have no storage_config to use
        // when parsing. Skip; the next manifest fire will trigger a bulk reload
        // that picks up the new spec.
        debug!(
            "Per-repo watcher fired for {name} before manifest_watcher; deferring to bulk reload"
        );
        return SpecUpdate::Handled;
    };
    if !subscription.source.decided_by_spec() && manifest_for_storage.repo(name).is_none() {
        // Subscribed from a newer manifest whose bulk pass hasn't committed, so
        // there is no entry to check the spec's repo id against. The bulk pass
        // that commits it reloads the spec. A repo found by name has no entry,
        // and no bulk pass reloads it.
        debug!(
            "Per-repo watcher fired for {name}, which the applied manifest lacks; deferring to bulk reload"
        );
        return SpecUpdate::Handled;
    }

    // Cheap Arc clone; repo_config consumes the original below.
    let applied_spec = spec.clone();
    let new_config = match subscription.source.repo_config(
        manifest_for_storage,
        name,
        Arc::unwrap_or_clone(spec),
        config_for,
    ) {
        Ok(c) => c,
        Err(e) => {
            error!("Per-repo config refresh failed: {e:?}");
            STATS::per_repo_refresh_failure_count.add_value(1);
            return SpecUpdate::Rejected(e.context(format!(
                "The spec of {name} does not parse, so its previous config stays in use"
            )));
        }
    };
    // Version reflects the last content-changing parse: spurious bumps are deduped above.
    let source = source_of(version_info);

    info!("Per-repo config refresh: {name}");
    let applied =
        apply_per_repo_update(name, new_config, source, repo_configs, update_receivers).await;
    if let Err(e) = applied {
        STATS::per_repo_refresh_failure_count.add_value(1);
        return SpecUpdate::Rejected(e);
    }
    STATS::per_repo_refresh_count.add_value(1);
    // Record applied content for dedup, but only once a receiver exists to act
    // on it. The watcher runs before receivers register at startup; advancing
    // then would dedup away the healing reload that fires once they do, leaving
    // the repo on stale config. Failures don't advance either, so they retry.
    if !update_receivers.load().is_empty() {
        prev_specs.insert(name.to_owned(), applied_spec);
    }
    SpecUpdate::Handled
}

/// Drops `name` when its source decides by its spec and the spec, or the
/// knob for `name`, no longer lets this task on `tier` serve it, so a spec
/// change takes it off this tier without waiting for a manifest change.
/// Returns whether it dropped the repo.
fn drop_repo_that_stopped_serving(
    name: &str,
    tier: &str,
    manifest: Option<&ServiceManifest>,
    repo_handles: &RepoHandles,
    repo_configs: &Swappable<RepoConfigs>,
) -> bool {
    // A repo the manifest lists is the manifest pass's to replace or drop.
    let Some(manifest) = manifest.filter(|manifest| manifest.repo(name).is_none()) else {
        return false;
    };
    let Ok(mut handles) = repo_handles.write() else {
        return false;
    };
    if handles
        .get(name)
        .is_none_or(|handle| !handle.source.decided_by_spec() || handle.keeps(name, manifest, tier))
    {
        return false;
    }
    handles.remove(name);
    drop(handles);
    info!("Spec of {name} no longer serves tier {tier}, dropping it");
    repo_configs.rcu(|current| {
        let mut next = (**current).clone();
        next.remove_repo(name);
        next
    });
    true
}

/// Runs [`drop_repo_that_stopped_serving`] for every subscribed repo, and
/// forgets the applied spec of each one it drops. Returns whether it dropped
/// any.
fn drop_repos_that_stopped_serving(
    tier: &str,
    manifest: Option<&ServiceManifest>,
    repo_handles: &RepoHandles,
    repo_configs: &Swappable<RepoConfigs>,
    prev_specs: &mut HashMap<String, Arc<RepoSpec>>,
) -> bool {
    // A poisoned lock is reported by the specs pass that follows.
    let Ok(names) = repo_handles
        .read()
        .map(|handles| handles.keys().cloned().collect::<Vec<_>>())
    else {
        return false;
    };
    let dropped: Vec<String> = names
        .into_iter()
        .filter(|name| {
            drop_repo_that_stopped_serving(name, tier, manifest, repo_handles, repo_configs)
        })
        .collect();
    for name in &dropped {
        prev_specs.remove(name);
    }
    !dropped.is_empty()
}

/// Adds preload handles for new non-deep-sharded entries; removes handles
/// whose source no longer keeps the repo; and moves a handle whose entry names a
/// new spec path (see [`move_repo_handles`]). The add/remove filters are
/// asymmetric on purpose: deep-sharded repos are loaded on-demand by
/// ShardManager via `load_repo_config_handle` and must survive manifest
/// refreshes.
///
/// Returns the list of `(name, watcher)` pairs that were just installed, so
/// the caller (`unified_config_watcher`) can register them with its per-repo
/// `FuturesUnordered` set. Watchers for repos that produced an `Err` from
/// `handle.watcher()` (i.e. static configs in test fixtures) log a warning
/// and are skipped — they have no live channel to observe anyway, but the
/// dataloss is observable in production via the warn log.
pub(crate) fn sync_repo_handles(
    manifest: &ServiceManifest,
    tier: &str,
    repo_handles: &RepoHandles,
    config_store: &ConfigStore,
    bootstrap: bool,
) -> Result<Vec<(String, ConfigUpdateWatcher<RepoSpec>)>> {
    let moved = move_repo_handles(manifest, repo_handles, config_store)?;

    let (current_repos, to_remove) = {
        let handles = repo_handles
            .read()
            .map_err(|e| anyhow!("repo_handles lock poisoned: {e}"))?;
        let current_repos: HashSet<String> = handles.keys().cloned().collect();
        (
            current_repos,
            compute_handles_to_remove(&handles, manifest, tier),
        )
    };

    let new_handles: Vec<_> = manifest
        .repos()
        .iter()
        .filter(|entry| !entry.is_deep_sharded && !current_repos.contains(&entry.repo_name))
        .filter_map(|entry| match RepoSpecHandle::listed(entry, config_store) {
            Ok(handle) => {
                if bootstrap {
                    debug!("Added config handle for repo: {}", entry.repo_name);
                } else {
                    info!("Added config handle for new repo: {}", entry.repo_name);
                }
                Some((entry.repo_name.clone(), handle))
            }
            Err(e) => {
                error!("Failed to load config for {}: {e:?}", entry.repo_name);
                STATS::refresh_failure_count.add_value(1);
                None
            }
        })
        .collect();

    // Derive watchers BEFORE handing handle ownership to the HashMap. Log
    // any watcher() failure since it disables per-repo hot-reload for that
    // repo until the next manifest refresh re-adds it.
    let new_watchers: Vec<_> = new_handles
        .iter()
        .filter_map(|(name, subscription)| match subscription.handle.watcher() {
            Ok(w) => Some((name.clone(), w)),
            Err(e) => {
                warn!(
                    "sync_repo_handles: failed to create watcher for {name}, \
                     per-repo hot-reload disabled until next manifest refresh: {e:?}",
                );
                None
            }
        })
        .collect();

    // A concurrent ensure/load insert wins; our duplicate handle+watcher drop, never registered.
    let mut installed_watchers = if !new_handles.is_empty() || !to_remove.is_empty() {
        let mut handles = repo_handles
            .write()
            .map_err(|e| anyhow!("repo_handles lock poisoned: {e}"))?;
        let mut installed: HashSet<String> = HashSet::new();
        for (name, subscription) in new_handles {
            if let Entry::Vacant(entry) = handles.entry(name) {
                installed.insert(entry.key().clone());
                entry.insert(subscription);
            }
        }
        for repo_name in &to_remove {
            handles.remove(repo_name);
            info!("Removed config handle for repo: {repo_name}");
        }
        new_watchers
            .into_iter()
            .filter(|(name, _)| installed.contains(name))
            .collect()
    } else {
        new_watchers
    };
    installed_watchers.extend(
        moved
            .into_iter()
            .filter_map(|(name, watcher)| watcher.map(|watcher| (name, watcher))),
    );

    Ok(installed_watchers)
}

/// Moves the handle of each subscribed repo whose manifest entry names another
/// spec path. The new spec is read first, so a repo whose spec is not there yet
/// keeps its old handle. Returns the moved repos, with the new handle's watcher
/// where it has one.
pub(crate) fn move_repo_handles(
    manifest: &ServiceManifest,
    repo_handles: &RepoHandles,
    config_store: &ConfigStore,
) -> Result<Vec<(String, Option<ConfigUpdateWatcher<RepoSpec>>)>> {
    let moved_entries: Vec<_> = {
        let handles = repo_handles
            .read()
            .map_err(|e| anyhow!("repo_handles lock poisoned: {e}"))?;
        manifest
            .repos()
            .iter()
            .filter_map(|entry| {
                let subscription = handles.get(&entry.repo_name)?;
                (subscription.config_path != entry.config_path)
                    .then(|| (entry, subscription.config_path.clone()))
            })
            .collect()
    };
    // The knob is read only when a spec has moved, which is rare.
    if moved_entries.is_empty() || !justknobs::eval(FOLLOW_MOVED_SPECS_KNOB, None, None) {
        return Ok(Vec::new());
    }

    let new_handles: Vec<_> = moved_entries
        .into_iter()
        .filter_map(
            |(entry, old_path)| match RepoSpecHandle::listed(entry, config_store) {
                Ok(subscription) => Some((entry.repo_name.clone(), old_path, subscription)),
                Err(e) => {
                    warn!(
                        "The spec of repo {} moved from {old_path} to {}, which cannot be read; \
                         keeping the old spec: {e:?}",
                        entry.repo_name, entry.config_path,
                    );
                    STATS::repo_spec_move_failure_count.add_value(1);
                    None
                }
            },
        )
        .collect();

    let mut handles = repo_handles
        .write()
        .map_err(|e| anyhow!("repo_handles lock poisoned: {e}"))?;
    let mut moved = Vec::with_capacity(new_handles.len());
    for (name, old_path, subscription) in new_handles {
        // A handle removed or replaced since the read above is left alone.
        let Some(current) = handles.get_mut(&name) else {
            continue;
        };
        if current.config_path != old_path {
            continue;
        }
        let watcher = match subscription.handle.watcher() {
            Ok(watcher) => Some(watcher),
            Err(e) => {
                warn!("Failed to create a watcher for the moved spec of repo {name}: {e:?}");
                None
            }
        };
        info!(
            "Repo {name} now reads its spec from {} instead of {old_path}",
            subscription.config_path
        );
        STATS::repo_spec_moved_count.add_value(1);
        *current = subscription;
        moved.push((name, watcher));
    }
    Ok(moved)
}

/// Names of the `handles` whose source no longer keeps the repo on `tier`
/// under `manifest`. Pure helper extracted to make the diff testable without
/// a `ConfigStore`.
fn compute_handles_to_remove(
    handles: &HashMap<String, RepoSpecHandle>,
    manifest: &ServiceManifest,
    tier: &str,
) -> Vec<String> {
    handles
        .iter()
        .filter(|(name, handle)| !handle.keeps(name, manifest, tier))
        .map(|(name, _)| name.clone())
        .collect()
}

#[cfg(test)]
mod tests;
