/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Samples configured per-repo values (mutable counters, bookmark-update-log
//! tips) and emits them as ODS gauges, plus a heartbeat.
//!
//! The selection comes from a central Configerator file (see
//! `scm/mononoke/repo_state_logger/repo_state_logger`), re-read every iteration so config
//! edits apply without a restart. Repos are selected by ID; emitted series use
//! the repo's canonical name. `--source` offers the same selection as CLI args
//! for tests and manual runs.
//!
//! With `--sharded-service-name`/`--sharded-scope-name`, the job joins
//! ShardManager and samples only its assigned repo shards: each repo is
//! sampled by exactly one single-primary task, and a dead task or region
//! fails over automatically. Without those flags it samples the whole
//! selection standalone (tests, manual runs, the single-replica AWS pod).

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use async_trait::async_trait;
use bookmarks::BookmarkKey;
use bookmarks::BookmarkUpdateLog;
use bookmarks::BookmarkUpdateLogRef;
use bookmarks::Freshness;
use cached_config::ConfigHandle;
use clap::Parser;
use cmdlib_caching::CacheMode;
use context::CoreContext;
use executor_lib::RepoShardedProcess;
use executor_lib::RepoShardedProcessExecutor;
use executor_lib::args::ShardedExecutorArgs;
use fbinit::FacebookInit;
use futures::TryStreamExt;
use futures::stream::StreamExt;
use futures::stream::{self};
use mononoke_app::MononokeApp;
use mononoke_app::MononokeAppBuilder;
use mononoke_app::args::SourceRepoArgs;
use mononoke_app::monitoring::AliveService;
use mononoke_app::monitoring::MonitoringAppExtension;
use mononoke_types::RepositoryId;
use mutable_counters::MutableCounters;
use mutable_counters::MutableCountersRef;
use repo_identity::RepoIdentity;
use repo_identity::RepoIdentityRef;
use repo_state_logger::RepoStateLoggerConfig;
use repo_state_logger::ValueSource;
use sharding_ext::RepoShard;
use stats::define_stats;
use stats::prelude::*;
use tokio::sync::watch;
use tokio::time::Instant;
use tokio::time::Interval;
use tokio::time::MissedTickBehavior;
use tokio::time::interval_at;

/// Window of the exported `.avg.60` values (`define_stats!` timeseries default).
const EXPORT_WINDOW: Duration = Duration::from_secs(60);

/// Floor for the sampling interval, no matter what the config says: half an
/// export window, so the config can still ask for two sweeps per window.
const MIN_POLL_INTERVAL: Duration = Duration::from_secs(EXPORT_WINDOW.as_secs() / 2);
const _: () = assert!(
    MIN_POLL_INTERVAL.as_secs() > 0 && MIN_POLL_INTERVAL.as_secs() * 2 <= EXPORT_WINDOW.as_secs()
);

/// Max concurrent storage reads while sampling or opening repos. Each read is
/// a cheap indexed lookup, so this bound only bites at hundreds of sources —
/// growing the selection (e.g. per-repo values across the fleet) never needs
/// a code change.
const MAX_CONCURRENT_REQUESTS: usize = 16;

/// Seconds ShardManager waits for a dropped shard's sweep loop to notice
/// cancellation before force-terminating it. stop() signals promptly, so this
/// only bounds pathological hangs (at most one in-flight sweep).
const SM_CLEANUP_TIMEOUT_SECS: u64 = 60;

/// Upper bound for one sample. A read that hangs (e.g. on a stuck DB
/// connection) would otherwise hold up the whole sweep: no heartbeat and no
/// values until the read returns, which can take hours.
const SAMPLE_TIMEOUT: Duration = Duration::from_secs(30);

define_stats! {
    prefix = "mononoke.repo_state_logger";
    sampled_value: dynamic_timeseries("{}", (key: String); Average),
    heartbeat: timeseries(Average),
    sample_errors: counter(),
    sample_timeouts: counter(),
    missing_values: counter(),
}

#[facet::container]
#[derive(Clone)]
pub struct Repo {
    #[facet]
    repo_identity: RepoIdentity,
    #[facet]
    mutable_counters: dyn MutableCounters,
    #[facet]
    bookmark_update_log: dyn BookmarkUpdateLog,
}

#[derive(Parser)]
struct LoggerArgs {
    /// Configerator path of the selection config,
    /// e.g. scm/mononoke/repo_state_logger/repo_state_logger
    #[clap(long)]
    selection_config: Option<String>,
    /// Source specs `repo:counter:<name>` or `repo:bookmark_tip:<name>`, where
    /// `repo` is a repo name or a numeric repo ID.
    /// Used only when --selection-config is absent.
    #[clap(long)]
    source: Vec<String>,
    /// Sample once and exit.
    #[clap(long)]
    once: bool,
    /// Join ShardManager and sample only assigned repo shards (single
    /// primary per repo, automatic failover). Absent = standalone.
    #[clap(flatten)]
    sharded_executor_args: ShardedExecutorArgs,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Source {
    Counter { name: String },
    BookmarkTip { name: String },
}

/// How a repo is selected: by stable ID (config mode) or by name (CLI only).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum RepoSelector {
    Id(RepositoryId),
    Name(String),
}

impl fmt::Display for RepoSelector {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            RepoSelector::Id(id) => write!(f, "{id}"),
            RepoSelector::Name(name) => write!(f, "{name}"),
        }
    }
}

#[derive(Debug, Clone)]
struct SampledRepo {
    repo: RepoSelector,
    sources: Vec<Source>,
}

fn validate_args(args: &LoggerArgs) -> Result<()> {
    if args.selection_config.is_some() == !args.source.is_empty() {
        anyhow::bail!("pass exactly one of --selection-config or --source");
    }
    if args.sharded_executor_args.is_sharded() {
        if args.selection_config.is_none() {
            anyhow::bail!("sharded mode requires --selection-config");
        }
        if args.once {
            anyhow::bail!("--once cannot be combined with sharded mode");
        }
    }
    Ok(())
}

fn parse_source_spec(spec: &str) -> Result<(RepoSelector, Source)> {
    let parts: Vec<&str> = spec.split(':').collect();
    let [repo, kind, name] = parts.as_slice() else {
        return Err(anyhow!(
            "invalid source spec {spec:?}: want repo:counter:<name> or repo:bookmark_tip:<name>"
        ));
    };
    if repo.is_empty() || name.is_empty() {
        return Err(anyhow!(
            "invalid source spec {spec:?}: repo and name must be non-empty"
        ));
    }
    // A numeric repo segment selects by ID (the config-mode form); anything
    // else selects by name.
    let repo = match repo.parse::<RepositoryId>() {
        Ok(id) => RepoSelector::Id(id),
        Err(_) => RepoSelector::Name(repo.to_string()),
    };
    let source = match *kind {
        "counter" => Source::Counter {
            name: name.to_string(),
        },
        "bookmark_tip" => Source::BookmarkTip {
            name: name.to_string(),
        },
        _ => {
            return Err(anyhow!(
                "invalid source spec {spec:?}: unknown kind {kind:?}"
            ));
        }
    };
    Ok((repo, source))
}

/// Stats key segment for one source. Segments keep alphanumerics and
/// underscores only, so repo names like `aosp/foo` cannot break the key.
fn stats_key(repo: &str, source: &Source) -> String {
    let (kind, name) = match source {
        Source::Counter { name } => ("counter", name),
        Source::BookmarkTip { name } => ("bookmark_tip", name),
    };
    let repo = sanitize_segment(repo);
    let name = sanitize_segment(name);
    format!("{repo}.{kind}_{name}")
}

fn sanitize_segment(segment: &str) -> String {
    segment
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn clamp_poll_interval(config: &RepoStateLoggerConfig) -> Duration {
    let secs = u64::try_from(config.poll_interval_secs).unwrap_or(0);
    Duration::from_secs(secs).max(MIN_POLL_INTERVAL)
}

fn source_from_value(source: &ValueSource, repo_id: i64) -> Option<Source> {
    match source {
        ValueSource::counter(counter) => Some(Source::Counter {
            name: counter.counter_name.clone(),
        }),
        ValueSource::bookmark_tip(tip) => Some(Source::BookmarkTip {
            name: tip.bookmark.clone(),
        }),
        _ => {
            tracing::warn!(
                repo_id,
                "skipping unsupported value source variant (newer config?)"
            );
            STATS::sample_errors.increment_value(1);
            None
        }
    }
}

/// Sources configured for one repo ID. Empty when the repo is absent from the
/// selection (a shard with nothing to sample idles until stopped).
fn sources_for_repo(config: &RepoStateLoggerConfig, repo_id: RepositoryId) -> Vec<Source> {
    let key = i64::from(repo_id.id());
    config
        .repos
        .get(&key)
        .map(|selection| {
            selection
                .sources
                .iter()
                .filter_map(|source| source_from_value(source, key))
                .collect()
        })
        .unwrap_or_default()
}

fn selection_from_config(config: &RepoStateLoggerConfig) -> Vec<SampledRepo> {
    config
        .repos
        .iter()
        .filter_map(|(repo, selection)| {
            // Config keys are i64 to survive the repo-ID format change;
            // RepositoryId is still i32, so reject out-of-range keys.
            let Ok(id) = i32::try_from(*repo) else {
                tracing::warn!(
                    repo_id = *repo,
                    "skipping repo ID outside i32 range (newer format?)"
                );
                STATS::sample_errors.increment_value(1);
                return None;
            };
            let sources = selection
                .sources
                .iter()
                .filter_map(|source| source_from_value(source, *repo))
                .collect();
            Some(SampledRepo {
                repo: RepoSelector::Id(RepositoryId::new(id)),
                sources,
            })
        })
        .collect()
}

fn selection_from_sources(specs: &[String]) -> Result<Vec<SampledRepo>> {
    let mut by_repo: HashMap<RepoSelector, Vec<Source>> = HashMap::new();
    for spec in specs {
        let (repo, source) = parse_source_spec(spec)?;
        by_repo.entry(repo).or_default().push(source);
    }
    Ok(by_repo
        .into_iter()
        .map(|(repo, sources)| SampledRepo { repo, sources })
        .collect())
}

async fn sample_counter(ctx: &CoreContext, repo: &Repo, counter_name: &str) -> Result<Option<i64>> {
    repo.mutable_counters()
        .get_counter(ctx, counter_name)
        .await
        .with_context(|| format!("reading counter {counter_name:?}"))
}

async fn sample_bookmark_tip(
    ctx: &CoreContext,
    repo: &Repo,
    bookmark: &str,
) -> Result<Option<i64>> {
    let key =
        BookmarkKey::new(bookmark).with_context(|| format!("invalid bookmark {bookmark:?}"))?;
    let mut entries = repo.bookmark_update_log().list_bookmark_log_entries(
        ctx.clone(),
        key,
        1,
        None,
        Freshness::MostRecent,
    );
    match entries
        .try_next()
        .await
        .with_context(|| format!("reading log tip of bookmark {bookmark:?}"))?
    {
        Some((id, _, _, _)) => Ok(Some(i64::try_from(id).unwrap_or(i64::MAX))),
        None => Ok(None),
    }
}

async fn sample_source(ctx: &CoreContext, repo: &Repo, source: &Source) -> Result<Option<i64>> {
    match source {
        Source::Counter { name } => sample_counter(ctx, repo, name).await,
        Source::BookmarkTip { name } => sample_bookmark_tip(ctx, repo, name).await,
    }
}

#[derive(Debug)]
enum SampleOutcome {
    Value(i64),
    Missing,
    Failed(anyhow::Error),
    TimedOut,
}

/// Awaits one sample for at most `limit`.
async fn bounded_sample(
    sample: impl Future<Output = Result<Option<i64>>>,
    limit: Duration,
) -> SampleOutcome {
    match tokio::time::timeout(limit, sample).await {
        Ok(Ok(Some(value))) => SampleOutcome::Value(value),
        Ok(Ok(None)) => SampleOutcome::Missing,
        Ok(Err(e)) => SampleOutcome::Failed(e),
        Err(_) => SampleOutcome::TimedOut,
    }
}

/// Samples one source and emits the result (value, missing, error or
/// timeout count). Shared by the standalone sweep and the sharded per-repo
/// sweep loop.
async fn sample_and_emit(ctx: &CoreContext, repo: &Repo, name: &str, source: &Source) {
    let key = stats_key(name, source);
    match bounded_sample(sample_source(ctx, repo, source), SAMPLE_TIMEOUT).await {
        SampleOutcome::Value(value) => {
            tracing::info!(repo = name, key, value, "sampled");
            STATS::sampled_value.add_value(value, (key,));
        }
        SampleOutcome::Missing => {
            tracing::info!(repo = name, key, "no value (absent counter or bookmark)");
            STATS::missing_values.increment_value(1);
        }
        SampleOutcome::Failed(e) => {
            tracing::warn!(repo = name, key, "sample failed: {e:?}");
            STATS::sample_errors.increment_value(1);
        }
        SampleOutcome::TimedOut => {
            tracing::warn!(
                repo = name,
                key,
                "sample timed out after {SAMPLE_TIMEOUT:?}"
            );
            STATS::sample_errors.increment_value(1);
            STATS::sample_timeouts.increment_value(1);
        }
    }
}

/// Samples one repo's sources. A sharded executor holds a single repo with a
/// handful of sources, so a plain sequential loop is enough here.
async fn sample_repo_sources(ctx: &CoreContext, repo: &Repo, name: &str, sources: &[Source]) {
    for source in sources {
        sample_and_emit(ctx, repo, name, source).await;
    }
}

/// Samples every source once, concurrently. Per-source failures are logged and
/// counted, never fatal: one bad repo or counter must not silence the rest.
async fn sample_all(
    ctx: &CoreContext,
    repos: &HashMap<RepoSelector, Repo>,
    selection: &[SampledRepo],
) {
    // (canonical name, repo, source) triples for every selectable source.
    // Series carry the canonical name no matter how the repo was selected.
    let samples = selection.iter().filter_map(|sampled| {
        let repo = repos.get(&sampled.repo)?;
        let name = repo.repo_identity().name();
        Some(
            sampled
                .sources
                .iter()
                .map(move |source| (name, repo, source)),
        )
    });
    stream::iter(samples.flatten())
        .map(|(name, repo, source)| sample_and_emit(ctx, repo, name, source))
        .buffer_unordered(MAX_CONCURRENT_REQUESTS)
        .for_each(|()| async {})
        .await;
    STATS::heartbeat.add_value(1);
}

async fn async_main(app: MononokeApp) -> Result<()> {
    let args: LoggerArgs = app.args()?;
    validate_args(&args)?;
    if args.sharded_executor_args.is_sharded() {
        return run_sharded(app, &args).await;
    }
    let ctx = CoreContext::new(app.fb);

    let config_handle = match &args.selection_config {
        Some(path) => Some(
            app.config_store()
                .get_config_handle::<RepoStateLoggerConfig>(path.clone())
                .with_context(|| format!("loading logger config {path:?}"))?,
        ),
        None => None,
    };
    // CLI mode uses the floor; config mode re-reads the period every sweep.
    let cli_selection = if config_handle.is_none() {
        Some(selection_from_sources(&args.source)?)
    } else {
        None
    };

    let mut repos: HashMap<RepoSelector, Repo> = HashMap::new();
    let mut schedule = SweepSchedule::default();
    loop {
        // Config and period are re-read every sweep, so edits apply to the
        // next sweep and slot without a restart.
        let (period, selection) = if let Some(handle) = &config_handle {
            let config = handle.get();
            (clamp_poll_interval(&config), selection_from_config(&config))
        } else {
            (MIN_POLL_INTERVAL, cli_selection.clone().unwrap_or_default())
        };

        let unopened: Vec<&SampledRepo> = selection
            .iter()
            .filter(|sampled| !repos.contains_key(&sampled.repo))
            .collect();
        let opened: Vec<(RepoSelector, Repo)> = stream::iter(unopened)
            .map(|sampled| async {
                let repo_args = match &sampled.repo {
                    RepoSelector::Id(id) => SourceRepoArgs::with_id(id.id()),
                    RepoSelector::Name(name) => SourceRepoArgs::with_name(name.clone()),
                };
                match app.open_repo::<Repo>(&repo_args).await {
                    Ok(repo) => Some((sampled.repo.clone(), repo)),
                    Err(e) => {
                        tracing::warn!(repo = %sampled.repo, "cannot open repo: {e:?}");
                        STATS::sample_errors.increment_value(1);
                        None
                    }
                }
            })
            .buffer_unordered(MAX_CONCURRENT_REQUESTS)
            .filter_map(|opened| async { opened })
            .collect()
            .await;
        for (selector, repo) in opened {
            repos.insert(selector, repo);
        }

        sample_all(&ctx, &repos, &selection).await;

        // --once samples a single sweep and exits.
        if args.once {
            return Ok(());
        }
        schedule.next_slot(period).await;
    }
}

/// Fixed-rate sweep schedule aligned to the wall clock. Sweeps start in the
/// middle of each `period` counted from the Unix epoch: with a 60 s period,
/// one sweep per wall-clock minute at :30, half a minute away from the minute
/// boundary (a 30 s period gives two, at :15 and :45). A sweep's duration
/// never shifts the next start. A sweep that overruns its slot is followed by
/// one catch-up sweep straight away and the slots it missed are skipped, so
/// an overrun can still leave a minute without a sweep.
#[derive(Default)]
struct SweepSchedule {
    interval: Option<Interval>,
}

impl SweepSchedule {
    /// Starts a new grid on the first call and whenever `period` changes, then
    /// waits for the grid's next slot. A new grid never starts in the current
    /// period, so its first slot comes more than half a period after the sweep
    /// that just ran (the startup sweep, or the last one on the old period).
    async fn next_slot(&mut self, period: Duration) {
        let interval = match self.interval.take() {
            Some(interval) if interval.period() == period => interval,
            _ => {
                // A wall clock set before the epoch only loses the alignment.
                let since_epoch = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default();
                slot_interval(since_epoch, period)
            }
        };
        self.interval.insert(interval).tick().await;
    }
}

/// Interval ticking `period` apart on period middles, from the first slot of a
/// grid started at `since_epoch` (the current wall-clock time).
fn slot_interval(since_epoch: Duration, period: Duration) -> Interval {
    let first = Instant::now() + delay_to_first_slot(since_epoch, period);
    let mut interval = interval_at(first, period);
    interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
    interval
}

/// Delay from `since_epoch` to the first slot of a grid started then: the
/// middle of the period after the one holding `since_epoch`. The delay is more
/// than half a period and at most one and a half periods.
fn delay_to_first_slot(since_epoch: Duration, period: Duration) -> Duration {
    let period = period.as_nanos();
    let delay = period - since_epoch.as_nanos() % period + period / 2;
    // Saturates only for periods of centuries.
    Duration::from_nanos(u64::try_from(delay).unwrap_or(u64::MAX))
}

/// Returns false at `schedule`'s next slot of `period`, or true as soon as
/// `cancel` fires or its sender is dropped; a pending cancel wins over a slot
/// that is already due, so a stopped shard never starts another sweep.
async fn next_slot_or_cancelled(
    schedule: &mut SweepSchedule,
    period: Duration,
    cancel: &mut watch::Receiver<bool>,
) -> bool {
    tokio::select! {
        biased;
        _ = cancel.changed() => true,
        () = schedule.next_slot(period) => false,
    }
}

/// ShardManager process: sets up one sampling executor per assigned repo shard.
/// Holds no repo-specific state itself (one instance serves all shards).
struct RepoSamplerProcess {
    app: MononokeApp,
    selection_config: String,
}

#[async_trait]
impl RepoShardedProcess for RepoSamplerProcess {
    async fn setup(&self, repo: &RepoShard) -> anyhow::Result<Arc<dyn RepoShardedProcessExecutor>> {
        // Shards are named by repo; the selection is keyed by ID, so open the
        // repo first and resolve its ID for the selection lookup.
        let repo_name = repo.repo_name.clone();
        let repo_args = SourceRepoArgs::with_name(repo_name.clone());
        let repo: Repo = self
            .app
            .open_repo::<Repo>(&repo_args)
            .await
            .with_context(|| format!("opening repo for shard {repo_name}"))?;
        let repo_id = repo.repo_identity().id();
        let name = repo.repo_identity().name().to_string();
        let config_handle = self
            .app
            .config_store()
            .get_config_handle::<RepoStateLoggerConfig>(self.selection_config.clone())
            .with_context(|| format!("loading logger config {:?}", self.selection_config))?;
        let (cancel, _) = watch::channel(false);
        tracing::info!(shard = repo_name, repo_id = %repo_id, "shard assigned");
        Ok(Arc::new(RepoSamplerExecutor {
            repo,
            repo_id,
            name,
            ctx: CoreContext::new(self.app.fb),
            config_handle,
            cancel,
        }))
    }
}

/// Samples one assigned repo once per poll-period slot until stopped. A repo
/// absent from the selection idles (waits slot to slot, no sampling) until
/// the shard is dropped or the selection covers it.
struct RepoSamplerExecutor {
    repo: Repo,
    repo_id: RepositoryId,
    name: String,
    ctx: CoreContext,
    config_handle: ConfigHandle<RepoStateLoggerConfig>,
    cancel: watch::Sender<bool>,
}

#[async_trait]
impl RepoShardedProcessExecutor for RepoSamplerExecutor {
    async fn execute(&self) -> Result<()> {
        let mut cancel = self.cancel.subscribe();
        // A stop() landing before this subscribe() never fires changed()
        // (subscribe marks the current value seen), so check the flag first:
        // otherwise a quick shard drop silently degrades to a 60s force-abort.
        if *cancel.borrow() {
            return Ok(());
        }
        let mut schedule = SweepSchedule::default();
        loop {
            let config = self.config_handle.get();
            let period = clamp_poll_interval(&config);
            let sources = sources_for_repo(&config, self.repo_id);
            if !sources.is_empty() {
                sample_repo_sources(&self.ctx, &self.repo, &self.name, &sources).await;
                STATS::heartbeat.add_value(1);
            }
            if next_slot_or_cancelled(&mut schedule, period, &mut cancel).await {
                return Ok(());
            }
        }
    }

    async fn stop(&self) -> Result<()> {
        // Never blocks or errors: wakes the wait for the next slot (or no-ops
        // when the loop already exited).
        self.cancel.send_replace(true);
        Ok(())
    }
}

async fn run_sharded(app: MononokeApp, args: &LoggerArgs) -> Result<()> {
    let process = Arc::new(RepoSamplerProcess {
        app,
        selection_config: args
            .selection_config
            .clone()
            .expect("sharded mode requires --selection-config (checked by validate_args)"),
    });
    let sharded_args = args.sharded_executor_args.clone();
    if let Some(executor) = sharded_args.build_executor(
        process.app.fb,
        process.app.runtime().clone(),
        || process.clone(),
        true, // shard-level healing: restart this repo's loop if it dies
        SM_CLEANUP_TIMEOUT_SECS,
    )? {
        tracing::info!("Running sharded sampling loop");
        // Never sent: the loop runs until the task dies. Kept alive so the
        // receiver never resolves (a dropped sender would end execution).
        let (sender, receiver) = tokio::sync::oneshot::channel::<bool>();
        executor.block_and_execute(receiver).await?;
        drop(sender);
    } else {
        // Unreachable: async_main only reaches here when is_sharded().
        anyhow::bail!("sharded executor unavailable despite sharded args");
    }
    Ok(())
}

#[fbinit::main]
fn main(fb: FacebookInit) -> Result<()> {
    // The sampler reads a handful of values a minute; skip cachelib entirely
    // rather than paying for (and initializing) the default gigabyte cache.
    // Pass --cache-mode explicitly to override.
    let app = MononokeAppBuilder::new(fb)
        .with_arg_defaults(CacheMode::Disabled)
        .with_app_extension(MonitoringAppExtension {})
        .build::<LoggerArgs>()?;
    app.run_with_monitoring_and_logging(async_main, "repo_state_logger", AliveService)
}

#[cfg(test)]
mod tests {
    use mononoke_macros::mononoke;
    use repo_state_logger::LatestBookmarkUpdateLogId;
    use repo_state_logger::MutableCounterValue;
    use repo_state_logger::RepoSelection;

    use super::*;

    #[mononoke::test]
    async fn bounded_sample_times_out_a_hung_read() {
        let outcome = bounded_sample(std::future::pending(), Duration::from_millis(10)).await;
        assert!(
            matches!(outcome, SampleOutcome::TimedOut),
            "a read that never returns must time out, got {outcome:?}"
        );
    }

    #[mononoke::test]
    async fn bounded_sample_passes_through_results_within_the_limit() {
        let limit = Duration::from_secs(5);
        assert!(matches!(
            bounded_sample(async { Ok(Some(42)) }, limit).await,
            SampleOutcome::Value(42)
        ));
        assert!(matches!(
            bounded_sample(async { Ok(None) }, limit).await,
            SampleOutcome::Missing
        ));
        assert!(matches!(
            bounded_sample(async { Err(anyhow!("db error")) }, limit).await,
            SampleOutcome::Failed(_)
        ));
    }

    #[mononoke::test]
    fn parses_counter_spec() {
        let (repo, source) =
            parse_source_spec("opsfiles:counter:modern_sync").expect("valid counter spec parses");
        assert_eq!(repo, RepoSelector::Name("opsfiles".to_string()));
        assert_eq!(
            source,
            Source::Counter {
                name: "modern_sync".to_string()
            }
        );
    }

    #[mononoke::test]
    fn parses_bookmark_tip_spec() {
        let (repo, source) =
            parse_source_spec("fbsource:bookmark_tip:master").expect("valid bookmark spec parses");
        assert_eq!(repo, RepoSelector::Name("fbsource".to_string()));
        assert_eq!(
            source,
            Source::BookmarkTip {
                name: "master".to_string()
            }
        );
    }

    #[mononoke::test]
    fn parses_numeric_id_spec() {
        let (repo, source) =
            parse_source_spec("2100:counter:modern_sync").expect("numeric repo selects by ID");
        assert_eq!(repo, RepoSelector::Id(RepositoryId::new(2100)));
        assert_eq!(
            source,
            Source::Counter {
                name: "modern_sync".to_string()
            }
        );
    }

    #[mononoke::test]
    fn rejects_malformed_specs() {
        for spec in [
            "opsfiles:counter",
            "opsfiles:counter:a:b",
            "opsfiles:gauge:modern_sync",
            ":counter:modern_sync",
            "opsfiles:counter:",
            "just-a-string",
            "",
        ] {
            assert!(
                parse_source_spec(spec).is_err(),
                "spec {spec:?} must be rejected"
            );
        }
    }

    #[mononoke::test]
    fn keys_encode_repo_kind_and_name() {
        assert_eq!(
            stats_key(
                "opsfiles",
                &Source::Counter {
                    name: "modern_sync".to_string()
                }
            ),
            "opsfiles.counter_modern_sync"
        );
        assert_eq!(
            stats_key(
                "fbsource",
                &Source::BookmarkTip {
                    name: "master".to_string()
                }
            ),
            "fbsource.bookmark_tip_master"
        );
    }

    #[mononoke::test]
    fn keys_sanitize_special_characters() {
        assert_eq!(
            stats_key(
                "aosp/platform/vendor",
                &Source::Counter {
                    name: "weird.name:x".to_string()
                }
            ),
            "aosp_platform_vendor.counter_weird_name_x"
        );
    }

    #[mononoke::test]
    fn selection_from_config_keys_repos_by_id() {
        let config = RepoStateLoggerConfig {
            poll_interval_secs: 60,
            repos: [(
                2100,
                RepoSelection {
                    sources: vec![
                        ValueSource::counter(MutableCounterValue {
                            counter_name: "modern_sync".to_string(),
                            ..Default::default()
                        }),
                        ValueSource::bookmark_tip(LatestBookmarkUpdateLogId {
                            bookmark: "master".to_string(),
                            ..Default::default()
                        }),
                    ],
                    ..Default::default()
                },
            )]
            .into_iter()
            .collect(),
            ..Default::default()
        };
        let selection = selection_from_config(&config);
        assert_eq!(selection.len(), 1);
        assert_eq!(selection[0].repo, RepoSelector::Id(RepositoryId::new(2100)));
        assert_eq!(
            selection[0].sources,
            vec![
                Source::Counter {
                    name: "modern_sync".to_string()
                },
                Source::BookmarkTip {
                    name: "master".to_string()
                },
            ]
        );
    }

    #[mononoke::test]
    fn selection_from_config_skips_out_of_range_ids() {
        let config = RepoStateLoggerConfig {
            poll_interval_secs: 60,
            repos: [
                (
                    2100i64,
                    RepoSelection {
                        sources: vec![],
                        ..Default::default()
                    },
                ),
                (
                    i64::from(i32::MAX) + 1,
                    RepoSelection {
                        sources: vec![],
                        ..Default::default()
                    },
                ),
            ]
            .into_iter()
            .collect(),
            ..Default::default()
        };
        let selection = selection_from_config(&config);
        assert_eq!(selection.len(), 1);
        assert_eq!(selection[0].repo, RepoSelector::Id(RepositoryId::new(2100)));
    }

    #[mononoke::test]
    fn poll_interval_clamps_to_floor() {
        let config = |secs| RepoStateLoggerConfig {
            poll_interval_secs: secs,
            repos: Default::default(),
            ..Default::default()
        };
        assert_eq!(clamp_poll_interval(&config(0)), MIN_POLL_INTERVAL);
        assert_eq!(clamp_poll_interval(&config(-5)), MIN_POLL_INTERVAL);
        assert_eq!(clamp_poll_interval(&config(10)), MIN_POLL_INTERVAL);
        assert_eq!(clamp_poll_interval(&config(30)), Duration::from_secs(30));
        assert_eq!(clamp_poll_interval(&config(300)), Duration::from_secs(300));
    }

    fn test_args(
        selection_config: Option<&str>,
        source: &[&str],
        once: bool,
        sharded: bool,
    ) -> LoggerArgs {
        LoggerArgs {
            selection_config: selection_config.map(str::to_string),
            source: source.iter().map(|s| s.to_string()).collect(),
            once,
            sharded_executor_args: ShardedExecutorArgs {
                sharded_service_name: sharded.then(|| "svc".to_string()),
                sharded_scope_name: sharded.then(|| "scope".to_string()),
                local_shardmanager_path: None,
            },
        }
    }

    #[mononoke::test]
    fn args_require_exactly_one_selection() {
        assert!(validate_args(&test_args(Some("cfg"), &[], false, false)).is_ok());
        assert!(validate_args(&test_args(None, &["a:b:c"], false, false)).is_ok());
        assert!(validate_args(&test_args(Some("cfg"), &["a:b:c"], false, false)).is_err());
        assert!(validate_args(&test_args(None, &[], false, false)).is_err());
    }

    #[mononoke::test]
    fn sharded_mode_requires_config_and_rejects_once() {
        assert!(validate_args(&test_args(Some("cfg"), &[], false, true)).is_ok());
        assert!(validate_args(&test_args(None, &["a:b:c"], false, true)).is_err());
        assert!(validate_args(&test_args(Some("cfg"), &[], true, true)).is_err());
    }

    #[mononoke::test]
    async fn next_slot_or_cancelled_returns_promptly_on_cancel() {
        let (cancel, _) = watch::channel(false);
        let mut waiter = cancel.subscribe();
        cancel.send_replace(true);
        // An hour-long period must still return immediately once cancelled.
        let mut schedule = SweepSchedule::default();
        let cancelled =
            next_slot_or_cancelled(&mut schedule, Duration::from_secs(3600), &mut waiter).await;
        assert!(cancelled, "cancelled wait must report true");
    }

    #[mononoke::test]
    async fn next_slot_or_cancelled_waits_for_the_slot() {
        tokio::time::pause();
        let (cancel, _) = watch::channel(false);
        let mut waiter = cancel.subscribe();
        let mut schedule = SweepSchedule::default();
        let cancelled =
            next_slot_or_cancelled(&mut schedule, Duration::from_secs(60), &mut waiter).await;
        assert!(!cancelled, "uninterrupted wait must report false");
    }

    #[mononoke::test]
    async fn cancel_wins_over_a_catch_up_slot_that_is_already_due() {
        tokio::time::pause();
        let period = Duration::from_secs(60);
        // Repeated because an unbiased select would pick either branch at
        // random when both are ready.
        for _ in 0..32 {
            let mut schedule = SweepSchedule::default();
            schedule.next_slot(period).await;
            // A sweep overran its slot, so the catch-up tick is already due...
            tokio::time::advance(period * 2).await;
            // ...when the shard is stopped.
            let (cancel, _) = watch::channel(false);
            let mut waiter = cancel.subscribe();
            cancel.send_replace(true);
            assert!(
                next_slot_or_cancelled(&mut schedule, period, &mut waiter).await,
                "a stopped shard must not run the catch-up sweep"
            );
        }
    }

    /// A whole number of minutes since the epoch: a period boundary for both
    /// 30 s and 60 s periods.
    const BOUNDARY: Duration = Duration::from_secs(60 * 1_000_000);

    #[mononoke::test]
    fn first_slot_with_60s_period_is_next_minutes_half_minute() {
        let period = Duration::from_secs(60);
        let secs = Duration::from_secs;
        let ms = Duration::from_millis;
        assert_eq!(
            delay_to_first_slot(BOUNDARY, period),
            secs(90),
            "on a minute boundary the first slot is :30 of the next minute, 90 s away"
        );
        assert_eq!(
            delay_to_first_slot(BOUNDARY + secs(30) - ms(1), period),
            secs(60) + ms(1),
            "1 ms before :30 the first slot is not this minute's :30 but the next one's"
        );
        assert_eq!(
            delay_to_first_slot(BOUNDARY + secs(30), period),
            secs(60),
            "exactly on :30 the first slot is the next minute's :30"
        );
        assert_eq!(
            delay_to_first_slot(BOUNDARY + secs(30) + ms(120), period),
            secs(60) - ms(120),
            "just after :30 the first slot is the next minute's :30"
        );
        assert_eq!(
            delay_to_first_slot(BOUNDARY + secs(60) - ms(1), period),
            secs(30) + ms(1),
            "1 ms before the next minute, its :30 is just over half a minute away"
        );
        assert_eq!(
            delay_to_first_slot(Duration::ZERO, period),
            secs(90),
            "the grid is anchored to the epoch"
        );
    }

    #[mononoke::test]
    fn first_slot_with_30s_period_is_next_periods_middle() {
        let period = Duration::from_secs(30);
        let secs = Duration::from_secs;
        let ms = Duration::from_millis;
        assert_eq!(
            delay_to_first_slot(BOUNDARY, period),
            secs(45),
            "on a minute boundary the first slot is :45, not :15"
        );
        assert_eq!(
            delay_to_first_slot(BOUNDARY + secs(15), period),
            secs(30),
            "exactly on :15 the first slot is :45"
        );
        assert_eq!(
            delay_to_first_slot(BOUNDARY + secs(15) + ms(120), period),
            secs(30) - ms(120),
            "just after :15 the first slot is :45"
        );
        assert_eq!(
            delay_to_first_slot(BOUNDARY + secs(30), period),
            secs(45),
            "on the half-minute boundary the first slot is :15 of the next minute"
        );
    }

    #[mononoke::test]
    fn first_slot_is_the_middle_of_the_next_period() {
        for period_secs in [30, 45, 60, 300] {
            let period = Duration::from_secs(period_secs);
            for offset_ms in (0..period_secs * 1000).step_by(250) {
                let now = BOUNDARY * 5 + Duration::from_millis(offset_ms);
                let delay = delay_to_first_slot(now, period);
                assert!(
                    delay > period / 2 && delay <= period * 3 / 2,
                    "period {period:?}, now {now:?}: delay {delay:?} must be in (period/2, 3*period/2]"
                );
                let (now, slot, period) =
                    (now.as_nanos(), (now + delay).as_nanos(), period.as_nanos());
                assert_eq!(
                    slot % period,
                    period / 2,
                    "period {period}ns, now {now}ns: the slot must be mid-period"
                );
                assert_eq!(
                    slot / period,
                    now / period + 1,
                    "period {period}ns, now {now}ns: the slot must be in the next period"
                );
            }
        }
    }

    /// Asserts that `actual` is `expected`, give or take the timer's
    /// millisecond resolution.
    fn assert_elapsed(actual: Duration, expected: Duration, what: &str) {
        assert!(
            actual.abs_diff(expected) < Duration::from_millis(5),
            "{what}: elapsed {actual:?}, expected {expected:?}"
        );
    }

    #[mononoke::test]
    async fn slow_sweep_skips_missed_slots_instead_of_replaying_them() {
        tokio::time::pause();
        let secs = Duration::from_secs;
        let start = Instant::now();
        // 40 s past a minute boundary, so the first slot (:30 of the next
        // minute) is 50 s away.
        let mut interval = slot_interval(BOUNDARY + secs(40), secs(60));

        interval.tick().await;
        assert_elapsed(start.elapsed(), secs(50), "the first tick lands on :30");

        // A sweep from :30 to :40 two minutes later misses two slots.
        tokio::time::advance(secs(130)).await;
        interval.tick().await;
        assert_elapsed(
            start.elapsed(),
            secs(180),
            "one catch-up tick fires as soon as the slow sweep ends",
        );

        interval.tick().await;
        assert_elapsed(
            start.elapsed(),
            secs(230),
            "the next tick is back on :30: the second missed slot does not fire too",
        );

        interval.tick().await;
        assert_elapsed(start.elapsed(), secs(290), "then one tick per minute");
    }

    #[mononoke::test]
    async fn schedule_keeps_a_fixed_rate_and_realigns_when_the_period_changes() {
        tokio::time::pause();
        let mut schedule = SweepSchedule::default();
        let start = Instant::now();
        schedule.next_slot(Duration::from_secs(60)).await;
        let first = Instant::now();
        assert!(
            first - start > Duration::from_secs(30),
            "a new grid's first slot is more than half a period after the sweep that just ran"
        );

        // Time spent sweeping does not push the next slot back.
        tokio::time::advance(Duration::from_secs(5)).await;
        schedule.next_slot(Duration::from_secs(60)).await;
        assert_elapsed(
            first.elapsed(),
            Duration::from_secs(60),
            "slots stay one period apart however long the sweep took",
        );

        let before_change = Instant::now();
        schedule.next_slot(Duration::from_secs(30)).await;
        assert_eq!(
            schedule.interval.as_ref().map(Interval::period),
            Some(Duration::from_secs(30)),
            "a changed period starts a new grid"
        );
        let wait = before_change.elapsed();
        assert!(
            wait > Duration::from_secs(15)
                && wait <= Duration::from_secs(45) + Duration::from_millis(5),
            "the new grid's first slot is between half and one and a half new periods away, got {wait:?}"
        );
    }
}
