/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::future::Future;
use std::sync::atomic::Ordering;
use std::time::Duration;

use justknobs::test_helpers::JustKnobsInMemory;
use justknobs::test_helpers::KnobVal;
use justknobs::test_helpers::with_just_knobs;
use maplit::btreemap;
use maplit::hashmap;
use metaconfig_types::P4ServerConfig;
use metaconfig_types::P4SourceConfig;
use metaconfig_types::RepoConfig;
use mononoke_macros::mononoke;
use p4_source::P4Auth;
use p4_source::P4Trust;
use p4_source::PathCharsets;
use p4_source::PathCharsetsError;
use stats_facebook::service_data::ServiceData;
use stats_facebook::service_data::get_service_data_singleton;
use tokio::time::Instant;

use super::*;
use crate::server::RepoClients;
use crate::sharded::BatchSize;
use crate::sharded::Client;
use crate::sharded::ConfiguredDepot;
use crate::sharded::ENTRY_RETRY_INTERVAL;
use crate::sharded::EntryLog;
use crate::sharded::EntryOutcome;
use crate::sharded::LastProgress;
use crate::sharded::Server;
use crate::sharded::configured_depot;
use crate::sharded::entry_log;
use crate::sharded::follow_entry;
use crate::sharded::import_enabled;
use crate::sharded::report_freshness;
use crate::sharded::retry_delay;
use crate::sharded::secs_since_success_key;
use crate::sharded::servers;

mod commit_before_failure_flag;
mod connect_retries_flag;
mod content_reuse_flag;
mod drop_revision_flag;
mod filelog_flags;
mod skip_mismatched_flag;
mod skip_unreadable_flag;
mod unreadable_revision_flag;

#[mononoke::test]
fn test_a_repo_gets_the_entry_of_the_server_its_config_names() {
    let config = |alias: &str| RepoConfig {
        p4_source: Some(P4SourceConfig {
            server_alias: alias.to_owned(),
            depot: "//project_test_stream/".to_owned(),
            path_charsets: None,
        }),
        ..Default::default()
    };
    let servers = hashmap! {
        "test1".to_owned() => "test1-port",
        "p4htl".to_owned() => "p4htl-port",
    };
    assert_eq!(
        configured_depot(&config("test1"), &servers),
        ConfiguredDepot::Depot {
            alias: "test1",
            depot: "//project_test_stream/".to_owned(),
            path_charsets: PathCharsets::default(),
            p4: &"test1-port",
        }
    );
    assert_eq!(
        configured_depot(&config("p4htl"), &servers),
        ConfiguredDepot::Depot {
            alias: "p4htl",
            depot: "//project_test_stream/".to_owned(),
            path_charsets: PathCharsets::default(),
            p4: &"p4htl-port",
        }
    );

    let unknown = ConfiguredDepot::UnknownServer {
        configured: "test1".to_owned(),
    };
    let other_server = hashmap! { "p4htl".to_owned() => "p4htl-port" };
    assert_eq!(configured_depot(&config("test1"), &other_server), unknown);
    assert_eq!(
        configured_depot(&config("test1"), &HashMap::<String, &str>::new()),
        unknown
    );
    assert_eq!(
        configured_depot(&RepoConfig::default(), &servers),
        ConfiguredDepot::NotAMirror
    );
}

#[mononoke::test]
fn test_a_repo_gets_the_path_charsets_its_config_lists() {
    let config = |labels: &[&str]| RepoConfig {
        p4_source: Some(P4SourceConfig {
            server_alias: "p4htl".to_owned(),
            depot: "//AR-G/".to_owned(),
            path_charsets: Some(labels.iter().map(|label| label.to_string()).collect()),
        }),
        ..Default::default()
    };
    let servers = hashmap! { "p4htl".to_owned() => "p4htl-port" };

    assert_eq!(
        configured_depot(&config(&["utf-8", "gbk", "cp1252"]), &servers),
        ConfiguredDepot::Depot {
            alias: "p4htl",
            depot: "//AR-G/".to_owned(),
            path_charsets: PathCharsets::new(&["utf-8", "gbk", "cp1252"]).unwrap(),
            p4: &"p4htl-port",
        }
    );
    assert_eq!(
        configured_depot(&config(&["utf-8", "klingon"]), &servers),
        ConfiguredDepot::InvalidCharsets(PathCharsetsError::Unknown("klingon".to_owned()))
    );
    assert_eq!(
        configured_depot(&config(&[]), &servers),
        ConfiguredDepot::InvalidCharsets(PathCharsetsError::Empty)
    );
}

#[mononoke::test]
fn test_a_flag_wins_over_the_tiers_entry_and_an_alias_without_one_takes_its_entry() {
    let entry = |host: &str| P4ServerConfig {
        host: host.to_owned(),
        ..Default::default()
    };
    let tier = btreemap! {
        "test1".to_owned() => entry("test1-host"),
        "p4main".to_owned() => entry("p4main-host"),
    };
    let flags = hashmap! {
        "test1".to_owned() => "test1-port",
        "p4htl".to_owned() => "p4htl-port",
    };
    assert_eq!(
        servers(&tier, &flags),
        hashmap! {
            "test1".to_owned() => Server::Flag(&flags["test1"]),
            "p4main".to_owned() => Server::Tier(&tier["p4main"]),
            "p4htl".to_owned() => Server::Flag(&flags["p4htl"]),
        },
        "test1 has both so its flag wins; p4main has only an entry, p4htl only a flag"
    );
}

#[mononoke::test]
fn test_an_alias_with_neither_a_flag_nor_an_entry_is_an_unknown_server() {
    let config = RepoConfig {
        p4_source: Some(P4SourceConfig {
            server_alias: "test1".to_owned(),
            depot: "//project_test_stream/".to_owned(),
            path_charsets: None,
        }),
        ..Default::default()
    };
    let tier = btreemap! { "p4main".to_owned() => P4ServerConfig::default() };
    let flags = hashmap! { "p4htl".to_owned() => "p4htl-port" };
    assert_eq!(
        configured_depot(&config, &servers(&tier, &flags)),
        ConfiguredDepot::UnknownServer {
            configured: "test1".to_owned(),
        }
    );
}

fn server(alias: &str) -> P4Server {
    P4Server {
        alias: alias.to_owned(),
        port: "ssl6:[2001:db8::1]:1818".to_owned(),
        fingerprint: "AB:CD".to_owned(),
        ticket_file: PathBuf::from(format!("/run/secrets/p4ticket-{alias}")),
    }
}

#[mononoke::test]
fn test_p4_server_flag_is_alias_port_fingerprint_and_ticket_file() {
    assert_eq!(
        parse_server("test1=ssl6:[2001:db8::1]:1818,AB:CD,/run/secrets/p4ticket-test1").unwrap(),
        server("test1")
    );
    for malformed in [
        "test1",
        "test1=ssl6:host:1818",
        "test1=ssl6:host:1818,AB:CD",
        "=ssl6:host:1818,AB:CD,/ticket",
        "test1=,AB:CD,/ticket",
        "test1=ssl6:host:1818,,/ticket",
        "test1=ssl6:host:1818,AB:CD,",
    ] {
        assert!(
            parse_server(malformed).is_err(),
            "{malformed:?} should be rejected"
        );
    }
}

#[mononoke::test]
fn test_each_server_is_given_once() {
    let servers = by_alias(vec![server("test1"), server("p4htl")]).unwrap();
    assert_eq!(servers.len(), 2);
    assert_eq!(servers["p4htl"], server("p4htl"));

    let error = by_alias(vec![server("test1"), server("p4htl"), server("test1")]).unwrap_err();
    assert!(error.to_string().contains("test1"), "{error}");
}

#[mononoke::fbinit_test]
fn test_every_ticket_file_must_exist_at_startup(fb: FacebookInit) {
    let secrets = tempfile::tempdir().unwrap();
    let with_ticket = |alias: &str| P4Server {
        ticket_file: secrets.path().join(format!("p4ticket-{alias}")),
        ..server(alias)
    };
    std::fs::write(with_ticket("test1").ticket_file, "ticket").unwrap();
    let scuba = MononokeScubaSampleBuilder::with_discard();
    let binary = Path::new("/mononoke/p4");

    let keychain = Arc::new(Keychain(fb));
    let clients = p4_clients(
        vec![with_ticket("test1")],
        binary,
        "user",
        keychain.clone(),
        &scuba,
    )
    .unwrap();
    assert_eq!(clients.len(), 1);
    assert!(clients.contains_key("test1"));

    let error = p4_clients(
        vec![with_ticket("test1"), with_ticket("p4htl")],
        binary,
        "user",
        keychain,
        &scuba,
    )
    .unwrap_err();
    let message = error.to_string();
    assert!(message.contains("--p4-server p4htl"), "{message}");
    assert!(message.contains("p4ticket-p4htl"), "{message}");
    assert!(message.contains("does not exist"), "{message}");
}

#[mononoke::fbinit_test]
fn test_a_server_gets_p4imports_flags_with_its_own_port_fingerprint_and_ticket(fb: FacebookInit) {
    let config = server("p4htl")
        .p4_args(Path::new("/mononoke/p4"), "svc-scm-p4mirror")
        .config(Arc::new(Keychain(fb)))
        .unwrap();
    assert_eq!(config.binary, PathBuf::from("/mononoke/p4"));
    assert_eq!(config.port, "ssl6:[2001:db8::1]:1818");
    assert_eq!(config.user, "svc-scm-p4mirror");
    assert_eq!(config.trust, P4Trust::Fingerprint("AB:CD".to_owned()));
    assert!(
        matches!(config.auth, P4Auth::Ticket(_)),
        "expected a ticket, got {:?}",
        config.auth
    );
}

#[mononoke::test]
fn test_retry_delay_doubles_up_to_a_minute() {
    let delays: Vec<_> = (1..=6).map(retry_delay).collect();
    let secs = |s| Duration::from_secs(s);
    assert_eq!(
        delays,
        [secs(5), secs(10), secs(20), secs(40), secs(60), secs(60)]
    );
    assert_eq!(
        retry_delay(u32::MAX),
        secs(60),
        "no overflow on a long outage"
    );
}

#[mononoke::test]
fn test_idle_interval_must_be_at_least_a_second() {
    assert_eq!(parse_secs("30").unwrap(), Duration::from_secs(30));
    assert!(
        parse_secs("0").is_err(),
        "a zero wait would poll in a tight loop"
    );
}

/// The job's import options with `flags` after the flags it requires.
fn import_options(flags: &[&str]) -> ImportOptions {
    let required = [
        "--exit-file",
        "/exit",
        "--p4-binary",
        "/mononoke/p4",
        "--p4-user",
        "svc-scm-p4mirror",
        "--p4-server",
        "test1=ssl6:[2001:db8::1]:1818,AB:CD,/run/secrets/p4ticket-test1",
    ];
    let argv = ["p4_sync"]
        .into_iter()
        .chain(required)
        .chain(flags.iter().copied());
    let args = P4SyncArgs::try_parse_from(argv).unwrap_or_else(|error| panic!("{error}"));
    args.import_args.import_options()
}

/// The options the import flags set.
fn tuning(options: &ImportOptions) -> (usize, usize, Duration) {
    (
        options.changelist_lookahead,
        options.file_concurrency,
        options.max_build_time,
    )
}

/// Without the import flags, the job imports as `ImportOptions::default()` says.
#[mononoke::test]
fn test_unset_import_flags_take_the_import_options_defaults() {
    let options = import_options(&[]);
    assert_eq!(tuning(&options), tuning(&ImportOptions::default()));
}

/// Each import flag sets its own option and leaves the other two at their defaults.
#[mononoke::test]
fn test_each_import_flag_sets_its_import_option() {
    let (lookahead, concurrency, build_time) = tuning(&ImportOptions::default());
    assert_eq!(
        tuning(&import_options(&["--changelist-lookahead", "5"])),
        (5, concurrency, build_time)
    );
    assert_eq!(
        tuning(&import_options(&["--file-concurrency", "4"])),
        (lookahead, 4, build_time)
    );
    assert_eq!(
        tuning(&import_options(&["--max-batch-build-secs", "90"])),
        (lookahead, concurrency, Duration::from_secs(90))
    );
}

#[mononoke::test]
fn test_import_follows_the_enabled_knob() {
    let knob = |on| {
        JustKnobsInMemory::new(hashmap! {
            "scm/mononoke:p4_sync_enabled".to_owned() => KnobVal::Bool(on),
        })
    };
    assert!(with_just_knobs(knob(true), || import_enabled("p4/test1")));
    assert!(!with_just_knobs(knob(false), || import_enabled("p4/test1")));
}

#[mononoke::test]
fn test_batch_size_halves_on_failure_and_doubles_back() {
    let mut size = BatchSize::new(NonZeroUsize::new(100).unwrap());
    let mut sizes = vec![size.get()];
    for _ in 0..8 {
        size.failed();
        sizes.push(size.get());
    }
    assert_eq!(sizes, [100, 50, 25, 12, 6, 3, 1, 1, 1]);

    let mut sizes = vec![];
    for _ in 0..8 {
        size.succeeded();
        sizes.push(size.get());
    }
    assert_eq!(sizes, [2, 4, 8, 16, 32, 64, 100, 100]);
}

#[mononoke::test]
fn test_stuck_after_failing_alone_three_times_in_a_row() {
    let mut size = BatchSize::new(NonZeroUsize::new(4).unwrap());
    // 4 -> 2 -> 1: halving, not yet alone.
    size.failed();
    size.failed();
    assert_eq!(size.get(), 1);
    assert!(!size.stuck());
    size.failed();
    size.failed();
    assert!(!size.stuck());
    size.failed();
    assert!(size.stuck());

    // A success clears it, and the count starts again.
    size.succeeded();
    assert!(!size.stuck());
    size.failed();
    size.failed();
    size.failed();
    assert!(!size.stuck());
}

fn reported(fb: FacebookInit, repo: &str) -> Option<i64> {
    get_service_data_singleton(fb).get_counter(&secs_since_success_key(repo))
}

/// Runs `work` beside the reporter and reads the counter `after` in, while both still run.
async fn reported_after(
    fb: FacebookInit,
    repo: &str,
    last_progress: &LastProgress,
    work: impl Future<Output = ()>,
    after: Duration,
) -> Option<i64> {
    let read = async {
        tokio::time::sleep(after).await;
        reported(fb, repo)
    };
    tokio::select! {
        _ = report_freshness(fb, repo, last_progress, work) => panic!("work ended early"),
        value = read => value,
    }
}

#[mononoke::fbinit_test]
async fn test_a_wedged_batch_shows_as_a_growing_value_until_the_shard_stops(fb: FacebookInit) {
    tokio::time::pause();
    let last_progress = LastProgress::new(Instant::now());
    let wedged = std::future::pending::<()>();
    assert_eq!(
        reported_after(
            fb,
            "wedged",
            &last_progress,
            wedged,
            Duration::from_secs(1801)
        )
        .await,
        Some(1800)
    );
    assert_eq!(
        reported(fb, "wedged"),
        None,
        "a stopped shard must not leave a value behind"
    );
}

#[mononoke::fbinit_test]
async fn test_a_held_shard_grows_from_its_start(fb: FacebookInit) {
    tokio::time::pause();
    let last_progress = LastProgress::new(Instant::now());
    // A pass every 30 s, none of them a success.
    let held = async {
        loop {
            tokio::time::sleep(Duration::from_secs(30)).await;
        }
    };
    assert_eq!(
        reported_after(fb, "held", &last_progress, held, Duration::from_secs(3601)).await,
        Some(3600)
    );
}

#[mononoke::fbinit_test]
async fn test_a_success_or_a_switched_off_pass_resets_it(fb: FacebookInit) {
    tokio::time::pause();
    let last_progress = LastProgress::new(Instant::now());
    // Failing for 30 min, then one success.
    let recovers = async {
        tokio::time::sleep(Duration::from_secs(1800)).await;
        last_progress.succeeded(Instant::now());
        std::future::pending::<()>().await
    };
    assert_eq!(
        reported_after(
            fb,
            "recovers",
            &last_progress,
            recovers,
            Duration::from_secs(1831)
        )
        .await,
        Some(30)
    );

    let last_progress = LastProgress::new(Instant::now());
    // Switched off by JK: each idle pass counts as a success.
    let switched_off = async {
        loop {
            last_progress.succeeded(Instant::now());
            tokio::time::sleep(Duration::from_secs(30)).await;
        }
    };
    let value = reported_after(
        fb,
        "switched_off",
        &last_progress,
        switched_off,
        Duration::from_secs(3601),
    )
    .await;
    assert!(
        matches!(value, Some(0..=30)),
        "never more than one idle pass old, got {value:?}"
    );
}

#[mononoke::fbinit_test]
async fn test_steps_inside_a_long_batch_keep_it_low(fb: FacebookInit) {
    tokio::time::pause();
    let last_progress = LastProgress::new(Instant::now());
    let steps = last_progress.steps();
    // A 2 h batch that never finishes, storing a file every 7 s.
    let long_batch = async {
        loop {
            tokio::time::sleep(Duration::from_secs(7)).await;
            steps.fetch_add(1, Ordering::Relaxed);
        }
    };
    assert_eq!(
        reported_after(
            fb,
            "long_batch",
            &last_progress,
            long_batch,
            Duration::from_secs(7201)
        )
        .await,
        Some(0)
    );
}

#[mononoke::fbinit_test]
async fn test_retries_that_fail_where_the_first_attempt_did_still_grow(fb: FacebookInit) {
    tokio::time::pause();
    let last_progress = LastProgress::new(Instant::now());
    let steps = last_progress.steps();
    // Every minute, an attempt that takes 10 steps in 10 s, then fails.
    let failing = async {
        loop {
            for _ in 0..10 {
                tokio::time::sleep(Duration::from_secs(1)).await;
                steps.fetch_add(1, Ordering::Relaxed);
            }
            last_progress.failed(Instant::now());
            tokio::time::sleep(Duration::from_secs(50)).await;
        }
    };
    assert_eq!(
        reported_after(
            fb,
            "failing",
            &last_progress,
            failing,
            Duration::from_secs(3601)
        )
        .await,
        Some(3590),
        "only the first attempt's steps, at 10 s, were new"
    );

    let last_progress = LastProgress::new(Instant::now());
    let steps = last_progress.steps();
    // Each attempt gets one step further than the one before, then fails.
    let getting_further = async {
        let mut attempt = 0;
        loop {
            attempt += 1;
            steps.fetch_add(attempt, Ordering::Relaxed);
            tokio::time::sleep(Duration::from_secs(10)).await;
            last_progress.failed(Instant::now());
            tokio::time::sleep(Duration::from_secs(50)).await;
        }
    };
    let value = reported_after(
        fb,
        "getting_further",
        &last_progress,
        getting_further,
        Duration::from_secs(3601),
    )
    .await;
    assert!(
        matches!(value, Some(0..=60)),
        "never more than one attempt old, got {value:?}"
    );
}

fn htl_entry(host: &str) -> P4ServerConfig {
    P4ServerConfig {
        host: host.to_owned(),
        fingerprint: "AB:CD".to_owned(),
        user: "svc-scm-p4mirror".to_owned(),
        ticket_secret: "SCM_P4MIRROR_P4TICKET_HTL".to_owned(),
    }
}

fn log(previous: &mut EntryOutcome, outcome: EntryOutcome) -> Option<EntryLog> {
    entry_log(previous, outcome, "p4/htl", "p4htl", "ssl6:[::1]:1818")
}

fn rejected(host: &str) -> EntryOutcome {
    EntryOutcome::Rejected {
        entry: htl_entry(host),
        err: "untrusted".to_owned(),
    }
}

#[mononoke::test]
fn test_an_entry_is_logged_once_per_transition() {
    let mut previous = EntryOutcome::Same;
    assert_eq!(log(&mut previous, EntryOutcome::Same), None);

    assert_eq!(
        log(
            &mut previous,
            EntryOutcome::Followed {
                fields: vec!["fingerprint", "ticket_secret"]
            }
        ),
        Some(EntryLog::Info(
            "p4/htl: p4_servers[p4htl] changed (fingerprint, ticket_secret); now reading ssl6:[::1]:1818"
                .to_owned()
        ))
    );
    assert_eq!(log(&mut previous, EntryOutcome::Same), None);

    let Some(EntryLog::Error(gone)) = log(&mut previous, EntryOutcome::Gone) else {
        panic!("a gone entry is an error");
    };
    assert!(gone.contains("keeps reading ssl6:[::1]:1818"), "{gone}");
    assert!(gone.contains("held as UnknownServer"), "{gone}");
    assert_eq!(log(&mut previous, EntryOutcome::Gone), None);

    let Some(EntryLog::Error(message)) = log(&mut previous, rejected("::2")) else {
        panic!("a rejected entry is an error");
    };
    assert!(message.contains("p4_servers[p4htl]"), "{message}");
    assert!(message.contains("host ::2 fingerprint AB:CD"), "{message}");
    assert!(message.contains("retrying every 60s"), "{message}");
    assert_eq!(log(&mut previous, EntryOutcome::Waiting), None);
    assert_eq!(log(&mut previous, rejected("::2")), None);

    assert!(matches!(
        log(&mut previous, EntryOutcome::RebuildFailed {
            entry: htl_entry("127.0.0.1"),
            err: "cannot resolve".to_owned(),
        }),
        Some(EntryLog::Error(message)) if message.contains("cannot resolve")
    ));
    assert_eq!(log(&mut previous, EntryOutcome::Waiting), None);
    assert!(matches!(
        log(&mut previous, EntryOutcome::Same),
        Some(EntryLog::Info(message)) if message.contains("is back to the entry")
    ));
    assert_eq!(log(&mut previous, EntryOutcome::Same), None);
}

#[mononoke::test]
fn test_a_refused_entry_is_logged_once_however_it_fails() {
    let mut previous = EntryOutcome::Same;
    assert!(log(&mut previous, rejected("::2")).is_some());
    let rebuild_failed = EntryOutcome::RebuildFailed {
        entry: htl_entry("::2"),
        err: "cannot resolve".to_owned(),
    };
    assert_eq!(log(&mut previous, rebuild_failed), None);

    let Some(EntryLog::Error(message)) = log(&mut previous, rejected("::3")) else {
        panic!("a second, different refused entry is logged too");
    };
    assert!(message.contains("host ::3"), "{message}");
}

fn repo_clients(fb: FacebookInit) -> RepoClients {
    RepoClients {
        binary: PathBuf::from("/mononoke/p4"),
        keychain: Arc::new(Keychain(fb)),
        scuba: MononokeScubaSampleBuilder::with_discard(),
        path_charsets: PathCharsets::default(),
        connect_retries: 0,
    }
}

const OLD_PORT: &str = "ssl6:[::1]:1818";
const NEW_PORT: &str = "ssl6:[::2]:1818";

async fn client_for(clients: &RepoClients, entry: &P4ServerConfig) -> Client {
    Client::new(clients.for_entry(entry).await.unwrap(), Some(entry.clone()))
}

/// A probe that only the clients at `working` ports pass.
fn passing_at(
    working: &'static [&'static str],
) -> impl Fn(P4Cli) -> std::future::Ready<Result<()>> {
    move |p4| {
        std::future::ready(if working.contains(&p4.port()) {
            Ok(())
        } else {
            Err(anyhow::anyhow!("untrusted at {}", p4.port()))
        })
    }
}

/// A probe for a pass that must not get as far as building a client.
fn never_probed(_: P4Cli) -> std::future::Ready<Result<()>> {
    panic!("probed while it should wait")
}

#[mononoke::fbinit_test]
async fn test_a_changed_entry_is_followed_once_its_client_passes_the_probe(fb: FacebookInit) {
    let clients = repo_clients(fb);
    let old = htl_entry("::1");
    let new = P4ServerConfig {
        fingerprint: "EF:01".to_owned(),
        ..htl_entry("::2")
    };
    let mut client = client_for(&clients, &old).await;
    let now = Instant::now();

    let outcome = follow_entry(&mut client, Some(&old), &clients, never_probed, now, false).await;
    assert!(matches!(outcome, EntryOutcome::Same), "{outcome:?}");

    let outcome = follow_entry(
        &mut client,
        Some(&new),
        &clients,
        passing_at(&[NEW_PORT]),
        now,
        false,
    )
    .await;
    assert!(
        matches!(&outcome, EntryOutcome::Followed { fields } if *fields == ["host", "fingerprint"]),
        "{outcome:?}"
    );
    assert_eq!(client.p4.port(), NEW_PORT);
    assert_eq!(client.entry, Some(new));
}

#[mononoke::fbinit_test]
async fn test_a_new_client_failing_the_probe_is_dropped_while_the_old_one_works(fb: FacebookInit) {
    let clients = repo_clients(fb);
    let old = htl_entry("::1");
    let new = htl_entry("::2");
    let mut client = client_for(&clients, &old).await;
    let now = Instant::now();

    let outcome = follow_entry(
        &mut client,
        Some(&new),
        &clients,
        passing_at(&[OLD_PORT]),
        now,
        false,
    )
    .await;
    assert!(
        matches!(&outcome, EntryOutcome::Rejected { entry, err } if *entry == new && err.contains(NEW_PORT)),
        "{outcome:?}"
    );
    assert_eq!(client.p4.port(), OLD_PORT);
    assert_eq!(client.entry, Some(old.clone()));

    // Neither works: the server has moved on, so the new entry is the one to read.
    let later = now + ENTRY_RETRY_INTERVAL;
    let outcome = follow_entry(
        &mut client,
        Some(&new),
        &clients,
        passing_at(&[]),
        later,
        false,
    )
    .await;
    assert!(
        matches!(outcome, EntryOutcome::Followed { .. }),
        "{outcome:?}"
    );
    assert_eq!(client.p4.port(), NEW_PORT);
    assert_eq!(client.entry, Some(new));
}

#[mononoke::fbinit_test]
async fn test_a_refused_entry_is_tried_again_only_after_the_retry_interval(fb: FacebookInit) {
    let clients = repo_clients(fb);
    let old = htl_entry("::1");
    let new = htl_entry("::2");
    let mut client = client_for(&clients, &old).await;
    let refused_at = Instant::now();

    let outcome = follow_entry(
        &mut client,
        Some(&new),
        &clients,
        passing_at(&[OLD_PORT]),
        refused_at,
        false,
    )
    .await;
    assert!(
        matches!(outcome, EntryOutcome::Rejected { .. }),
        "{outcome:?}"
    );

    let soon = refused_at + ENTRY_RETRY_INTERVAL - Duration::from_secs(1);
    let outcome = follow_entry(&mut client, Some(&new), &clients, never_probed, soon, false).await;
    assert!(matches!(outcome, EntryOutcome::Waiting), "{outcome:?}");

    let other = P4ServerConfig {
        fingerprint: "EF:01".to_owned(),
        ..htl_entry("::2")
    };
    let outcome = follow_entry(
        &mut client,
        Some(&other),
        &clients,
        passing_at(&[OLD_PORT]),
        soon,
        false,
    )
    .await;
    assert!(
        matches!(&outcome, EntryOutcome::Rejected { entry, .. } if *entry == other),
        "a different entry is tried at once: {outcome:?}"
    );

    let retry_at = soon + ENTRY_RETRY_INTERVAL;
    let outcome = follow_entry(
        &mut client,
        Some(&other),
        &clients,
        passing_at(&[NEW_PORT]),
        retry_at,
        false,
    )
    .await;
    assert!(
        matches!(outcome, EntryOutcome::Followed { .. }),
        "{outcome:?}"
    );
    assert_eq!(client.p4.port(), NEW_PORT);
}

#[mononoke::fbinit_test]
async fn test_a_refused_entry_is_tried_at_once_while_the_old_client_fails(fb: FacebookInit) {
    let clients = repo_clients(fb);
    let old = htl_entry("::1");
    let new = htl_entry("::2");
    let mut client = client_for(&clients, &old).await;
    let now = Instant::now();

    let outcome = follow_entry(
        &mut client,
        Some(&new),
        &clients,
        passing_at(&[OLD_PORT]),
        now,
        false,
    )
    .await;
    assert!(
        matches!(outcome, EntryOutcome::Rejected { .. }),
        "{outcome:?}"
    );

    // The server has rotated since: the old client fails now, and the batch with it.
    let soon = now + Duration::from_secs(1);
    let outcome = follow_entry(
        &mut client,
        Some(&new),
        &clients,
        passing_at(&[NEW_PORT]),
        soon,
        true,
    )
    .await;
    assert!(
        matches!(outcome, EntryOutcome::Followed { .. }),
        "{outcome:?}"
    );
    assert_eq!(client.p4.port(), NEW_PORT);
}

#[mononoke::fbinit_test]
async fn test_a_failed_rebuild_or_a_gone_entry_keeps_the_old_client(fb: FacebookInit) {
    let clients = repo_clients(fb);
    let old = htl_entry("::1");
    let mut client = client_for(&clients, &old).await;
    let now = Instant::now();

    let no_ipv6 = htl_entry("127.0.0.1");
    let outcome = follow_entry(
        &mut client,
        Some(&no_ipv6),
        &clients,
        never_probed,
        now,
        false,
    )
    .await;
    assert!(
        matches!(&outcome, EntryOutcome::RebuildFailed { err, .. } if err.contains("no IPv6 address")),
        "{outcome:?}"
    );
    assert_eq!(client.p4.port(), OLD_PORT);
    assert_eq!(client.entry, Some(old.clone()));
    let outcome = follow_entry(
        &mut client,
        Some(&no_ipv6),
        &clients,
        never_probed,
        now,
        false,
    )
    .await;
    assert!(matches!(outcome, EntryOutcome::Waiting), "{outcome:?}");

    let outcome = follow_entry(&mut client, None, &clients, never_probed, now, false).await;
    assert!(matches!(outcome, EntryOutcome::Gone), "{outcome:?}");
    assert_eq!(client.p4.port(), OLD_PORT);
    assert_eq!(client.entry, Some(old));
}

#[mononoke::fbinit_test]
async fn test_a_p4_server_flags_client_never_changes(fb: FacebookInit) {
    let clients = repo_clients(fb);
    let mut client = Client {
        entry: None,
        ..client_for(&clients, &htl_entry("::1")).await
    };
    let outcome = follow_entry(
        &mut client,
        None,
        &clients,
        never_probed,
        Instant::now(),
        false,
    )
    .await;
    assert!(matches!(outcome, EntryOutcome::Same), "{outcome:?}");
    assert_eq!(client.p4.port(), OLD_PORT);
}
