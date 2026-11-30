/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::time::Duration;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use async_trait::async_trait;
use scs_client_raw::ScsClient;
use scs_client_raw::thrift;
use tokio::time::Instant;

use crate::ScscApp;

const LAND_POLL_INTERVAL: Duration = Duration::from_secs(3);
const LAND_DEADLINE: Duration = Duration::from_mins(60);
const MAX_CONSECUTIVE_FAILURES: u32 = 5;
const LOAD_CHECK_INTERVAL: Duration = Duration::from_secs(60);
/// Each SCS task reports only the engines it has loaded itself, so one
/// positive answer does not mean the tier serves the engine.
const LOADED_STREAK: u32 = 3;

#[derive(clap::Parser)]
/// Register an org's own storage engine via the SCS create_org_storage_config
/// API, land it and wait until SCS serves it (admin-only)
pub(super) struct CommandArgs {
    /// Repo portal org slug; the engine is named org_<org>
    #[clap(long)]
    org: String,
    /// Manifold bucket the org owns
    #[clap(long)]
    manifold_bucket: String,
    /// XDB shard the org owns (xdb.<name>)
    #[clap(long)]
    xdb_shard: String,
    /// Minutes to wait, once the engine has landed, for SCS to load it
    #[clap(long, default_value_t = 60, value_parser = clap::value_parser!(u64).range(1..))]
    load_timeout_mins: u64,
}

fn build_params(args: &CommandArgs) -> thrift::CreateOrgStorageConfigParams {
    thrift::CreateOrgStorageConfigParams {
        org: args.org.clone(),
        manifold_bucket: args.manifold_bucket.clone(),
        xdb_shard: args.xdb_shard.clone(),
        ..Default::default()
    }
}

#[derive(Debug, PartialEq)]
enum Created {
    AlreadyLanded,
    Mutation(i64),
}

fn created(token: &thrift::CreateOrgStorageConfigToken) -> Result<Created> {
    match (token.already_landed, token.mutation_id) {
        (true, None) => Ok(Created::AlreadyLanded),
        (false, Some(mutation_id)) => Ok(Created::Mutation(mutation_id)),
        (already_landed, mutation_id) => bail!(
            "create_org_storage_config returned an inconsistent token: \
             already_landed={already_landed}, mutation_id={mutation_id:?}"
        ),
    }
}

#[derive(Debug, PartialEq)]
enum LandProgress {
    InProgress,
    Landed,
}

fn land_progress(
    mutation_id: i64,
    response: thrift::OrgStorageConfigPollResponse,
) -> Result<LandProgress> {
    let details = || {
        let message = response
            .message
            .clone()
            .unwrap_or_else(|| "no details provided".to_string());
        match &response.error_type {
            Some(error_type) => format!("{error_type}: {message}"),
            None => message,
        }
    };
    match response.state {
        thrift::OrgStorageConfigMutationState::IN_PROGRESS => Ok(LandProgress::InProgress),
        thrift::OrgStorageConfigMutationState::LANDED => Ok(LandProgress::Landed),
        thrift::OrgStorageConfigMutationState::FAILED => {
            bail!("Landing mutation {mutation_id} failed: {}", details())
        }
        thrift::OrgStorageConfigMutationState::ABORTED => {
            bail!("Landing mutation {mutation_id} was aborted: {}", details())
        }
        state => bail!("Landing mutation {mutation_id} returned unexpected state: {state:?}"),
    }
}

fn next_streak(streak: u32, response: &thrift::OrgStorageConfigResponse) -> u32 {
    if response.storage_config.is_some() {
        streak + 1
    } else {
        0
    }
}

/// The SCS calls this command makes.
#[async_trait(?Send)]
trait OrgStorageApi {
    async fn create(
        &mut self,
        params: &thrift::CreateOrgStorageConfigParams,
    ) -> Result<thrift::CreateOrgStorageConfigToken>;
    async fn poll(&mut self, mutation_id: i64) -> Result<thrift::OrgStorageConfigPollResponse>;
    async fn read(&mut self, org: &str) -> Result<thrift::OrgStorageConfigResponse>;
}

struct Scs<'a> {
    app: &'a ScscApp,
    poll_conn: Option<ScsClient>,
}

#[async_trait(?Send)]
impl OrgStorageApi for Scs<'_> {
    async fn create(
        &mut self,
        params: &thrift::CreateOrgStorageConfigParams,
    ) -> Result<thrift::CreateOrgStorageConfigToken> {
        Ok(self
            .app
            .get_connection(None)
            .await?
            .create_org_storage_config(params)
            .await?)
    }

    async fn poll(&mut self, mutation_id: i64) -> Result<thrift::OrgStorageConfigPollResponse> {
        let conn = match self.poll_conn.take() {
            Some(conn) => conn,
            None => self.app.get_connection(None).await?,
        };
        let params = thrift::OrgStorageConfigPollParams {
            mutation_id,
            ..Default::default()
        };
        // A connection that failed a poll is dropped here, so the next
        // attempt reconnects.
        let response = conn.org_storage_config_poll(&params).await?;
        self.poll_conn = Some(conn);
        Ok(response)
    }

    async fn read(&mut self, org: &str) -> Result<thrift::OrgStorageConfigResponse> {
        let params = thrift::OrgStorageConfigParams {
            org: org.to_string(),
            ..Default::default()
        };
        // A new connection per read, so that the answers come from
        // independently chosen tasks.
        Ok(self
            .app
            .get_connection(None)
            .await?
            .org_storage_config(&params)
            .await?)
    }
}

async fn land(api: &mut impl OrgStorageApi, org: &str, mutation_id: i64) -> Result<()> {
    let deadline = Instant::now() + LAND_DEADLINE;
    let mut failures = 0;
    // The poll is what starts the land: stopping early leaves the mutation
    // prepared and unlanded.
    loop {
        match api.poll(mutation_id).await {
            Ok(response) => {
                failures = 0;
                if land_progress(mutation_id, response)? == LandProgress::Landed {
                    return Ok(());
                }
            }
            Err(e) => {
                failures += 1;
                if failures >= MAX_CONSECUTIVE_FAILURES {
                    return Err(e.context(format!(
                        "Polling mutation {mutation_id} failed {failures} times in a row; it may \
                         be prepared but not landed. Check whether SCS serves the engine with \
                         `scsc org-storage-config --org {org}`"
                    )));
                }
                eprintln!(
                    "Polling mutation {mutation_id} failed ({failures}/\
                     {MAX_CONSECUTIVE_FAILURES}), retrying: {e:#}"
                );
            }
        }
        if Instant::now() + LAND_POLL_INTERVAL > deadline {
            bail!(
                "Mutation {mutation_id} has not landed after {} minutes. Follow it in \
                 Configerator, and check whether SCS serves the engine with \
                 `scsc org-storage-config --org {org}`",
                LAND_DEADLINE.as_secs() / 60
            );
        }
        tokio::time::sleep(LAND_POLL_INTERVAL).await;
    }
}

async fn wait_until_loaded(
    api: &mut impl OrgStorageApi,
    org: &str,
    timeout: Duration,
) -> Result<String> {
    let deadline = Instant::now() + timeout;
    let mut streak = 0;
    let mut failures = 0;
    loop {
        match api.read(org).await {
            Ok(response) => {
                failures = 0;
                streak = next_streak(streak, &response);
                let manifest_version = response.manifest_version.as_deref().unwrap_or("unknown");
                match &response.storage_config {
                    Some(engine) if streak >= LOADED_STREAK => return Ok(engine.clone()),
                    Some(engine) => eprintln!(
                        "{engine} loaded by an SCS task (manifest version {manifest_version}), \
                         {streak}/{LOADED_STREAK} consecutive answers."
                    ),
                    None => eprintln!(
                        "Engine for org {org} not loaded by an SCS task yet (manifest version \
                         {manifest_version})."
                    ),
                }
            }
            Err(e) => {
                failures += 1;
                streak = 0;
                if failures >= MAX_CONSECUTIVE_FAILURES {
                    return Err(e.context(format!(
                        "Reading the storage engine for org {org} failed {failures} times in a \
                         row. The engine has already landed; rerun this command to keep waiting"
                    )));
                }
                eprintln!(
                    "Reading the storage engine for org {org} failed ({failures}/\
                     {MAX_CONSECUTIVE_FAILURES}), retrying: {e:#}"
                );
            }
        }
        // A streak in progress may finish past the deadline: that takes at
        // most LOADED_STREAK - 1 more checks, since a negative answer resets
        // it and ends the wait.
        if streak == 0 && Instant::now() + LOAD_CHECK_INTERVAL > deadline {
            bail!(
                "The storage engine for org {org} has landed, but SCS did not serve it within \
                 {} minutes; rerun this command to keep waiting.",
                timeout.as_secs() / 60
            );
        }
        tokio::time::sleep(LOAD_CHECK_INTERVAL).await;
    }
}

async fn register(api: &mut impl OrgStorageApi, args: &CommandArgs) -> Result<String> {
    let token = api.create(&build_params(args)).await.with_context(|| {
        format!(
            "Creating the storage engine for org {} failed; rerunning this command is safe. \
             Create lands nothing by itself: a mutation an interrupted call may have prepared \
             lands only once polled, and a file already landed with the same bucket and shard \
             is reported as already landed",
            args.org
        )
    })?;
    match created(&token)? {
        Created::AlreadyLanded => {
            eprintln!(
                "Storage engine for org {} is already landed with this bucket and shard.",
                args.org
            );
        }
        Created::Mutation(mutation_id) => {
            eprintln!(
                "Landing storage engine for org {} (mutation {mutation_id}).",
                args.org
            );
            land(api, &args.org, mutation_id).await?;
            eprintln!("Mutation {mutation_id} landed.");
        }
    }
    eprintln!("Waiting for SCS to load the storage engine.");
    wait_until_loaded(api, &args.org, Duration::from_mins(args.load_timeout_mins)).await
}

pub(super) async fn run(app: ScscApp, args: CommandArgs) -> Result<()> {
    let mut api = Scs {
        app: &app,
        poll_conn: None,
    };
    let engine = register(&mut api, &args).await?;
    eprintln!("Storage engine {engine} is served by SCS.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use anyhow::anyhow;
    use clap::Parser;
    use mononoke_macros::mononoke;

    use super::*;

    /// Answers each call from its queue; an empty poll queue answers
    /// `IN_PROGRESS` and an empty read queue answers "not loaded".
    #[derive(Default)]
    struct FakeScs {
        token: thrift::CreateOrgStorageConfigToken,
        create_fails: bool,
        polls: VecDeque<Result<thrift::OrgStorageConfigPollResponse>>,
        reads: VecDeque<Result<Option<&'static str>>>,
        poll_calls: usize,
        read_calls: usize,
    }

    #[async_trait(?Send)]
    impl OrgStorageApi for FakeScs {
        async fn create(
            &mut self,
            params: &thrift::CreateOrgStorageConfigParams,
        ) -> Result<thrift::CreateOrgStorageConfigToken> {
            assert_eq!(params.org, "wiki", "the request carries the --org flag");
            if self.create_fails {
                return Err(anyhow!("ORG_STORAGE_REFUSED:caller"));
            }
            Ok(self.token.clone())
        }

        async fn poll(&mut self, mutation_id: i64) -> Result<thrift::OrgStorageConfigPollResponse> {
            assert_eq!(mutation_id, 7, "the poll follows the token's mutation");
            self.poll_calls += 1;
            self.polls.pop_front().unwrap_or_else(|| {
                Ok(poll_response(
                    thrift::OrgStorageConfigMutationState::IN_PROGRESS,
                    None,
                    None,
                ))
            })
        }

        async fn read(&mut self, org: &str) -> Result<thrift::OrgStorageConfigResponse> {
            assert_eq!(org, "wiki");
            self.read_calls += 1;
            self.reads.pop_front().unwrap_or(Ok(None)).map(loaded)
        }
    }

    fn mutation_token() -> thrift::CreateOrgStorageConfigToken {
        thrift::CreateOrgStorageConfigToken {
            mutation_id: Some(7),
            already_landed: false,
            ..Default::default()
        }
    }

    fn in_progress() -> Result<thrift::OrgStorageConfigPollResponse> {
        Ok(poll_response(
            thrift::OrgStorageConfigMutationState::IN_PROGRESS,
            None,
            None,
        ))
    }

    fn landed() -> Result<thrift::OrgStorageConfigPollResponse> {
        Ok(poll_response(
            thrift::OrgStorageConfigMutationState::LANDED,
            None,
            None,
        ))
    }

    fn rpc_error() -> Result<thrift::OrgStorageConfigPollResponse> {
        Err(anyhow!("connection reset"))
    }

    fn answers<const N: usize>(
        answers: [Option<&'static str>; N],
    ) -> VecDeque<Result<Option<&'static str>>> {
        answers.into_iter().map(Ok).collect()
    }

    fn args_with_timeout(load_timeout_mins: &str) -> CommandArgs {
        CommandArgs::try_parse_from([
            "create-org-storage-config",
            "--org",
            "wiki",
            "--manifold-bucket",
            "wiki_mononoke",
            "--xdb-shard",
            "xdb.wiki_mononoke",
            "--load-timeout-mins",
            load_timeout_mins,
        ])
        .expect("valid flags")
    }

    fn poll_response(
        state: thrift::OrgStorageConfigMutationState,
        message: Option<&str>,
        error_type: Option<&str>,
    ) -> thrift::OrgStorageConfigPollResponse {
        thrift::OrgStorageConfigPollResponse {
            state,
            message: message.map(String::from),
            error_type: error_type.map(String::from),
            ..Default::default()
        }
    }

    fn loaded(storage_config: Option<&str>) -> thrift::OrgStorageConfigResponse {
        thrift::OrgStorageConfigResponse {
            storage_config: storage_config.map(String::from),
            manifest_version: Some("42".to_string()),
            ..Default::default()
        }
    }

    #[mononoke::test]
    fn test_flags_parse_into_request() {
        let args = CommandArgs::try_parse_from([
            "create-org-storage-config",
            "--org",
            "wiki",
            "--manifold-bucket",
            "wiki_mononoke",
            "--xdb-shard",
            "xdb.wiki_mononoke",
        ])
        .expect("all required flags given");
        assert_eq!(
            args.load_timeout_mins, 60,
            "load timeout should default to an hour"
        );
        let params = build_params(&args);
        assert_eq!(params.org, "wiki");
        assert_eq!(params.manifold_bucket, "wiki_mononoke");
        assert_eq!(params.xdb_shard, "xdb.wiki_mononoke");
    }

    #[mononoke::test]
    fn test_every_storage_flag_is_required() {
        for missing in ["--org", "--manifold-bucket", "--xdb-shard"] {
            let argv = [
                ("--org", "wiki"),
                ("--manifold-bucket", "wiki_mononoke"),
                ("--xdb-shard", "xdb.wiki_mononoke"),
            ]
            .into_iter()
            .filter(|(flag, _)| *flag != missing)
            .flat_map(|(flag, value)| [flag, value]);
            assert!(
                CommandArgs::try_parse_from(
                    std::iter::once("create-org-storage-config").chain(argv)
                )
                .is_err(),
                "parsing should fail without {missing}"
            );
        }
    }

    #[mononoke::test]
    fn test_token_mapping() {
        let token = |already_landed, mutation_id| thrift::CreateOrgStorageConfigToken {
            already_landed,
            mutation_id,
            ..Default::default()
        };
        assert_eq!(created(&token(true, None)).unwrap(), Created::AlreadyLanded);
        assert_eq!(
            created(&token(false, Some(7))).unwrap(),
            Created::Mutation(7)
        );
        assert!(
            created(&token(false, None)).is_err(),
            "a token with nothing landed and nothing to poll is an error"
        );
        assert!(
            created(&token(true, Some(7))).is_err(),
            "a token both already landed and with a mutation is an error"
        );
    }

    #[mononoke::test]
    fn test_poll_states_map_to_progress() {
        assert_eq!(
            land_progress(
                1,
                poll_response(
                    thrift::OrgStorageConfigMutationState::IN_PROGRESS,
                    None,
                    None
                )
            )
            .unwrap(),
            LandProgress::InProgress
        );
        assert_eq!(
            land_progress(
                1,
                poll_response(thrift::OrgStorageConfigMutationState::LANDED, None, None)
            )
            .unwrap(),
            LandProgress::Landed
        );
    }

    #[mononoke::test]
    fn test_failed_poll_reports_error_type_and_message() {
        let err = land_progress(
            5,
            poll_response(
                thrift::OrgStorageConfigMutationState::FAILED,
                Some("shard unknown"),
                Some("VALIDATION_ERROR"),
            ),
        )
        .unwrap_err()
        .to_string();
        assert_eq!(
            err,
            "Landing mutation 5 failed: VALIDATION_ERROR: shard unknown"
        );
    }

    #[mononoke::test]
    fn test_aborted_and_unknown_polls_are_errors() {
        let aborted = land_progress(
            5,
            poll_response(thrift::OrgStorageConfigMutationState::ABORTED, None, None),
        )
        .unwrap_err()
        .to_string();
        assert_eq!(
            aborted,
            "Landing mutation 5 was aborted: no details provided"
        );
        assert!(
            land_progress(
                5,
                poll_response(thrift::OrgStorageConfigMutationState::UNKNOWN, None, None)
            )
            .is_err(),
            "UNKNOWN must not be treated as progress"
        );
    }

    #[mononoke::test]
    fn test_streak_counts_consecutive_positive_answers() {
        let streak = [Some("org_wiki"), Some("org_wiki"), None, Some("org_wiki")]
            .into_iter()
            .fold(0, |streak, answer| next_streak(streak, &loaded(answer)));
        assert_eq!(
            streak, 1,
            "a negative answer resets the streak, so only the last answer counts"
        );
        assert_eq!(next_streak(2, &loaded(Some("org_wiki"))), LOADED_STREAK);
    }

    #[mononoke::test]
    fn test_load_timeout_must_be_positive() {
        assert_eq!(args_with_timeout("1").load_timeout_mins, 1);
        assert!(
            CommandArgs::try_parse_from([
                "create-org-storage-config",
                "--org",
                "wiki",
                "--manifold-bucket",
                "b",
                "--xdb-shard",
                "xdb.b_shard",
                "--load-timeout-mins",
                "0",
            ])
            .is_err(),
            "a zero load timeout is rejected"
        );
    }

    #[mononoke::test]
    async fn test_create_polls_until_landed_then_waits_for_streak() {
        tokio::time::pause();
        let start = Instant::now();
        let mut scs = FakeScs {
            token: mutation_token(),
            polls: VecDeque::from([in_progress(), landed()]),
            reads: answers([None, Some("org_wiki"), Some("org_wiki"), Some("org_wiki")]),
            ..Default::default()
        };
        let engine = register(&mut scs, &args_with_timeout("60"))
            .await
            .expect("the engine lands and is served");
        assert_eq!(engine, "org_wiki");
        assert_eq!(scs.poll_calls, 2, "polling stops at LANDED");
        assert_eq!(
            scs.read_calls, 4,
            "one negative answer, then three consecutive positive ones"
        );
        let expected = LAND_POLL_INTERVAL + 3 * LOAD_CHECK_INTERVAL;
        assert!(
            (expected..expected + Duration::from_secs(1)).contains(&start.elapsed()),
            "one sleep between the two polls, three between the four reads: {:?}",
            start.elapsed()
        );
    }

    #[mononoke::test]
    async fn test_already_landed_skips_polling() {
        tokio::time::pause();
        let mut scs = FakeScs {
            token: thrift::CreateOrgStorageConfigToken {
                mutation_id: None,
                already_landed: true,
                ..Default::default()
            },
            reads: answers([Some("org_wiki"), Some("org_wiki"), Some("org_wiki")]),
            ..Default::default()
        };
        register(&mut scs, &args_with_timeout("60"))
            .await
            .expect("an already landed engine only needs the wait");
        assert_eq!(scs.poll_calls, 0, "nothing to poll when already landed");
        assert_eq!(scs.read_calls, 3);
    }

    #[mononoke::test]
    async fn test_poll_errors_are_retried_and_the_count_resets() {
        tokio::time::pause();
        let mut scs = FakeScs {
            polls: [rpc_error, rpc_error, rpc_error, rpc_error, in_progress]
                .into_iter()
                .chain([rpc_error, rpc_error, rpc_error, rpc_error, landed])
                .map(|answer| answer())
                .collect(),
            ..Default::default()
        };
        land(&mut scs, "wiki", 7)
            .await
            .expect("four failures in a row stay under the limit, and a success resets it");
        assert_eq!(scs.poll_calls, 10);
    }

    #[mononoke::test]
    async fn test_poll_gives_up_after_consecutive_failures() {
        tokio::time::pause();
        let mut scs = FakeScs {
            polls: (0..MAX_CONSECUTIVE_FAILURES)
                .map(|_| rpc_error())
                .chain([landed()])
                .collect(),
            ..Default::default()
        };
        let err = format!(
            "{:#}",
            land(&mut scs, "wiki", 7)
                .await
                .expect_err("five failures in a row stop the command")
        );
        assert_eq!(scs.poll_calls, 5, "no poll after the fifth failure");
        assert!(
            err.starts_with("Polling mutation 7 failed 5 times in a row")
                && err.contains("scsc org-storage-config --org wiki")
                && err.ends_with("connection reset"),
            "the error names the mutation, the check and the cause: {err}"
        );
    }

    #[mononoke::test]
    async fn test_failed_mutation_is_not_retried() {
        tokio::time::pause();
        let mut scs = FakeScs {
            polls: VecDeque::from([Ok(poll_response(
                thrift::OrgStorageConfigMutationState::FAILED,
                Some("shard unknown"),
                None,
            ))]),
            ..Default::default()
        };
        assert!(land(&mut scs, "wiki", 7).await.is_err());
        assert_eq!(scs.poll_calls, 1, "a terminal state ends the land at once");
    }

    #[mononoke::test]
    async fn test_land_deadline() {
        tokio::time::pause();
        let start = Instant::now();
        let mut scs = FakeScs::default();
        let err = land(&mut scs, "wiki", 7)
            .await
            .expect_err("a land still in progress after an hour stops the command")
            .to_string();
        assert!(
            start.elapsed() <= LAND_DEADLINE
                && start.elapsed() > LAND_DEADLINE - LAND_POLL_INTERVAL,
            "the command polls until the deadline, then stops: {:?}",
            start.elapsed()
        );
        assert!(
            err.starts_with("Mutation 7 has not landed after 60 minutes")
                && err.contains("scsc org-storage-config --org wiki"),
            "the error names the mutation and the check: {err}"
        );
    }

    #[mononoke::test]
    async fn test_load_timeout() {
        tokio::time::pause();
        let start = Instant::now();
        let mut scs = FakeScs::default();
        let err = wait_until_loaded(&mut scs, "wiki", Duration::from_mins(5))
            .await
            .expect_err("an engine never served stops the wait")
            .to_string();
        assert_eq!(
            scs.read_calls, 5,
            "a read every minute until the next would come after the deadline"
        );
        assert!(
            (Duration::from_mins(4)..Duration::from_mins(5)).contains(&start.elapsed()),
            "the wait stops before the deadline once no read fits: {:?}",
            start.elapsed()
        );
        assert!(
            err.contains("did not serve it within 5 minutes"),
            "unexpected error: {err}"
        );
    }

    #[mononoke::test]
    async fn test_shortest_load_timeout_can_succeed() {
        tokio::time::pause();
        let mut scs = FakeScs {
            reads: answers([None, Some("org_wiki"), Some("org_wiki"), Some("org_wiki")]),
            ..Default::default()
        };
        let engine = wait_until_loaded(&mut scs, "wiki", Duration::from_mins(1))
            .await
            .expect("a streak that starts before the deadline may finish after it");
        assert_eq!(engine, "org_wiki");
        assert_eq!(scs.read_calls, 4);
    }

    #[mononoke::test]
    async fn test_negative_answer_past_deadline_ends_the_wait() {
        tokio::time::pause();
        let mut scs = FakeScs {
            reads: answers([Some("org_wiki"), Some("org_wiki"), None, Some("org_wiki")]),
            ..Default::default()
        };
        assert!(
            wait_until_loaded(&mut scs, "wiki", Duration::from_mins(1))
                .await
                .is_err(),
            "a broken streak past the deadline does not get another chance"
        );
        assert_eq!(scs.read_calls, 3);
    }

    #[mononoke::test]
    async fn test_read_errors_are_retried_and_reset_the_streak() {
        tokio::time::pause();
        let mut scs = FakeScs {
            reads: VecDeque::from([
                Ok(Some("org_wiki")),
                Err(anyhow!("connection reset")),
                Ok(Some("org_wiki")),
                Ok(Some("org_wiki")),
                Ok(Some("org_wiki")),
            ]),
            ..Default::default()
        };
        let engine = wait_until_loaded(&mut scs, "wiki", Duration::from_mins(60))
            .await
            .expect("a transient read failure does not end the wait");
        assert_eq!(engine, "org_wiki");
        assert_eq!(
            scs.read_calls, 5,
            "the failure counts as a negative answer, so three positive ones follow it"
        );
    }

    #[mononoke::test]
    async fn test_read_gives_up_after_consecutive_failures() {
        tokio::time::pause();
        let mut scs = FakeScs {
            reads: (0..MAX_CONSECUTIVE_FAILURES)
                .map(|_| Err(anyhow!("connection reset")))
                .chain([Ok(Some("org_wiki"))])
                .collect(),
            ..Default::default()
        };
        let err = format!(
            "{:#}",
            wait_until_loaded(&mut scs, "wiki", Duration::from_mins(60))
                .await
                .expect_err("five read failures in a row stop the wait")
        );
        assert_eq!(scs.read_calls, 5, "no read after the fifth failure");
        assert!(
            err.starts_with("Reading the storage engine for org wiki failed 5 times in a row")
                && err.contains("already landed; rerun this command to keep waiting")
                && err.ends_with("connection reset"),
            "the error names the org, says the engine landed, and keeps the cause: {err}"
        );
    }

    #[mononoke::test]
    async fn test_create_error_names_the_org_and_the_rerun() {
        tokio::time::pause();
        let mut scs = FakeScs {
            create_fails: true,
            ..Default::default()
        };
        let err = format!(
            "{:#}",
            register(&mut scs, &args_with_timeout("60"))
                .await
                .expect_err("a refused create stops the command")
        );
        assert!(
            err.starts_with(
                "Creating the storage engine for org wiki failed; rerunning this command is safe."
            ) && err.ends_with("ORG_STORAGE_REFUSED:caller"),
            "the error names the org, the rerun and the cause: {err}"
        );
        assert_eq!(
            (scs.poll_calls, scs.read_calls),
            (0, 0),
            "nothing is polled or read after a failed create"
        );
    }
}
