/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::collections::BTreeSet;

use bookmarks_movement::BookmarkKindRestrictions;
use bookmarks_movement::HookRejection;
use bookmarks_movement::describe_hook_rejections;
use borrowed::borrowed;
use context::CoreContext;
use futures_watchdog::WatchdogExt;
use hooks::PushAuthoredBy;
use metaconfig_types::CommitIdentityScheme;
use mononoke_api::ChangesetSpecifier;
use mononoke_api::MononokeError;
use mononoke_api::PushrebaseOutcome;
use mononoke_api::Repo;
use mononoke_api::RepoContext;
use pushrebase::PushrebaseConflict;
use repo_identity::RepoIdentityRef;
use scs_errors::LoggableError;
use scs_errors::Status;
use service::RepoLandStackExn;
use source_control as thrift;
use source_control_services::errors::source_control_service as service;

use crate::from_request::FromRequest;
use crate::from_request::convert_pushvars;
use crate::into_response::AsyncIntoResponseWith;
use crate::into_response::IntoResponse;
use crate::source_control_impl::SourceControlServiceImpl;

pub(crate) struct LandStackError(pub(crate) scs_errors::ScsError);

impl From<scs_errors::ScsError> for LandStackError {
    fn from(e: scs_errors::ScsError) -> Self {
        Self(e)
    }
}
impl From<scs_errors::ServiceError> for LandStackError {
    fn from(e: scs_errors::ServiceError) -> Self {
        Self(e.into())
    }
}
impl From<MononokeError> for LandStackError {
    fn from(e: MononokeError) -> Self {
        Self(e.into())
    }
}
impl From<thrift::RequestError> for LandStackError {
    fn from(e: thrift::RequestError) -> Self {
        Self(e.into())
    }
}

fn reason_rejections(rejections: &Vec<HookRejection>) -> String {
    format!(
        "Hooks failed:\n{}",
        describe_hook_rejections(rejections.as_slice())
    )
}

fn reason_conflicts(conflicts: &Vec<PushrebaseConflict>) -> String {
    format!("Conflicts while pushrebasing: {conflicts:?}")
}

fn convert_rejection(rejection: HookRejection) -> thrift::HookRejection {
    thrift::HookRejection {
        hook_name: rejection.hook_name,
        cs_id: Vec::from(rejection.cs_id.as_ref()),
        reason: thrift::HookOutcomeRejected {
            description: rejection.reason.description.to_string(),
            long_description: rejection.reason.long_description,
            message_name: rejection
                .reason
                .message
                .as_ref()
                .map(|message| message.name.clone()),
            message_params: rejection
                .reason
                .message
                .map(|message| message.params.into_iter().collect()),
            ..Default::default()
        },
        ..Default::default()
    }
}

impl From<LandStackError> for RepoLandStackExn {
    fn from(e: LandStackError) -> RepoLandStackExn {
        match e.0 {
            scs_errors::ScsError::Mononoke {
                error: MononokeError::HookFailure(rejections),
                context: None,
            } => RepoLandStackExn::hook_rejections(thrift::HookRejectionsException {
                reason: reason_rejections(&rejections),
                rejections: rejections.into_iter().map(convert_rejection).collect(),
                ..Default::default()
            }),
            scs_errors::ScsError::Mononoke {
                error: MononokeError::PushrebaseConflicts(conflicts),
                context: None,
            } => RepoLandStackExn::pushrebase_conflicts(thrift::PushrebaseConflictsException {
                reason: reason_conflicts(&conflicts),
                conflicts: conflicts
                    .into_iter()
                    .map(IntoResponse::into_response)
                    .collect(),
                ..Default::default()
            }),
            other => scs_errors::ServiceError::from(other).into(),
        }
    }
}

impl LoggableError for LandStackError {
    fn status_and_description(&self) -> (Status, String) {
        match &self.0 {
            scs_errors::ScsError::Mononoke {
                error: MononokeError::HookFailure(rejections),
                context: None,
            } => (Status::RequestError, reason_rejections(rejections)),
            scs_errors::ScsError::Mononoke {
                error: MononokeError::PushrebaseConflicts(conflicts),
                context: None,
            } => (Status::RequestError, reason_conflicts(conflicts)),
            scs_errors::ScsError::Service(error) => error.status_and_description(),
            scs_errors::ScsError::Mononoke { error, context } => {
                let service = scs_errors::ServiceError::from(error.clone());
                match context {
                    Some(c) => service.context(c).status_and_description(),
                    None => service.status_and_description(),
                }
            }
        }
    }
}

/// Name the land on Mononoke's own service block, so a trace rooted here says
/// which land produced it.
///
/// Pushvar names are recorded without their values: the values are opaque
/// binary chosen by the caller, so only the names are safe to put on a trace.
fn annotate_land_block(repo: &thrift::RepoSpecifier, params: &thrift::RepoLandStackParams) {
    let pushvar_names = params
        .pushvars
        .as_ref()
        .map(|pushvars| pushvars.keys().cloned().collect::<Vec<_>>().join(","))
        .unwrap_or_default();

    tracing::event!(
        target: artillery_http_ext::TRACING_TARGET,
        tracing::Level::INFO,
        artillery.action = artillery_http_ext::LOG_TO_REQUEST_BLOCK,
        land.repo = repo.name.as_str(),
        land.bookmark = params.bookmark.as_str(),
        land.authored_by = if params.service_identity.is_some() {
            "service"
        } else {
            "user"
        },
        land.service_identity = params.service_identity.as_deref().unwrap_or_default(),
        land.pushvar_names = pushvar_names.as_str(),
    );
}

async fn land_response(
    repo: &RepoContext<Repo>,
    outcome: PushrebaseOutcome,
    identity_schemes: BTreeSet<thrift::CommitIdentityScheme>,
    old_identity_schemes: Option<BTreeSet<thrift::CommitIdentityScheme>>,
) -> Result<thrift::PushrebaseOutcome, scs_errors::ServiceError> {
    let landed =
        artillery_http_ext::landed_commit_hashes_enabled(repo.name()).then(|| outcome.clone());
    let response = outcome
        .into_response_with(&(repo.clone(), identity_schemes, old_identity_schemes))
        .await?;
    if let Some(landed) = landed {
        artillery_http_ext::annotate_landed_commits(
            repo.ctx().fb,
            &landed_commit_hashes(
                &landed,
                &response,
                &repo.config().default_commit_identity_scheme,
            ),
        );
    }
    Ok(response)
}

fn landed_commit_hashes(
    landed: &PushrebaseOutcome,
    reply: &thrift::PushrebaseOutcome,
    repo_scheme: &CommitIdentityScheme,
) -> Vec<(String, String)> {
    let scheme = match repo_scheme {
        CommitIdentityScheme::GIT => thrift::CommitIdentityScheme::GIT,
        _ => thrift::CommitIdentityScheme::HG,
    };
    landed
        .rebased_changesets
        .iter()
        .zip(&reply.rebased_commits)
        .filter_map(|(pair, commit)| match commit.new_ids.get(&scheme)? {
            thrift::CommitId::hg(hash) | thrift::CommitId::git(hash) => {
                Some((pair.id_new.to_string(), faster_hex::hex_string(hash)))
            }
            _ => None,
        })
        .collect()
}

impl SourceControlServiceImpl {
    pub(crate) async fn repo_land_stack(
        &self,
        ctx: CoreContext,
        repo: thrift::RepoSpecifier,
        params: thrift::RepoLandStackParams,
    ) -> Result<thrift::RepoLandStackResponse, LandStackError> {
        annotate_land_block(&repo, &params);

        let push_authored_by = if params.service_identity.is_some() {
            PushAuthoredBy::Service
        } else {
            PushAuthoredBy::User
        };
        let repo = self
            .repo_for_service_typed(ctx.clone(), &repo, params.service_identity)
            .watched()
            .await?;
        borrowed!(params.head, params.base);
        let head = repo
            .changeset(ChangesetSpecifier::from_request(head)?)
            .watched()
            .await
            .map_err(|e| scs_errors::ScsError::with_context(e, "failed to resolve head commit"))?
            .ok_or_else(|| scs_errors::commit_not_found(head.to_string()))?;
        let base = repo
            .changeset(ChangesetSpecifier::from_request(base)?)
            .watched()
            .await
            .map_err(|e| scs_errors::ScsError::with_context(e, "failed to resolve base commit"))?
            .ok_or_else(|| scs_errors::commit_not_found(base.to_string()))?;
        let pushvars = convert_pushvars(params.pushvars);
        let bookmark_restrictions =
            BookmarkKindRestrictions::from_request(&params.bookmark_restrictions)?;
        // default to true since scs_server has a permission issue to use land_service for now
        let force_local_pushrebase = justknobs::eval(
            "scm/mononoke:scs_force_local_pushrebase",
            None,
            Some(repo.repo().repo_identity().name()),
        );

        let outcome = repo
            .land_stack(
                &params.bookmark,
                head.id(),
                base.id(),
                pushvars.as_ref(),
                bookmark_restrictions,
                push_authored_by,
                force_local_pushrebase,
            )
            .watched()
            .await?;
        let pushrebase_outcome = land_response(
            &repo,
            outcome,
            params.identity_schemes,
            params.old_identity_schemes,
        )
        .watched()
        .await?;

        // Recorded after the land rather than with the request attributes: how
        // far the stack moved and how often it had to retry are the shape of a
        // slow land, and neither is known until the pushrebase returns.
        tracing::event!(
            target: artillery_http_ext::TRACING_TARGET,
            tracing::Level::INFO,
            artillery.action = artillery_http_ext::LOG_TO_REQUEST_BLOCK,
            land.rebased_commits = pushrebase_outcome.rebased_commits.len(),
            land.pushrebase_distance = pushrebase_outcome.pushrebase_distance,
            land.retry_num = pushrebase_outcome.retry_num,
        );

        Ok(thrift::RepoLandStackResponse {
            pushrebase_outcome,
            ..Default::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use anyhow::Result;
    use bookmarks::BookmarkUpdateLogId;
    use maplit::btreemap;
    use mononoke_macros::mononoke;
    use mononoke_types::ChangesetId;
    use pushrebase::PushrebaseChangesetPair;
    use pushrebase::PushrebaseDistance;
    use pushrebase::PushrebaseRetryNum;

    use super::*;

    const HG: thrift::CommitIdentityScheme = thrift::CommitIdentityScheme::HG;
    const GIT: thrift::CommitIdentityScheme = thrift::CommitIdentityScheme::GIT;
    const BONSAI: thrift::CommitIdentityScheme = thrift::CommitIdentityScheme::BONSAI;

    fn landed(pairs: &[(ChangesetId, ChangesetId)]) -> PushrebaseOutcome {
        PushrebaseOutcome {
            old_bookmark_value: None,
            head: pairs.last().expect("a land has a commit").1,
            retry_num: PushrebaseRetryNum(0),
            rebased_changesets: pairs
                .iter()
                .map(|&(id_old, id_new)| PushrebaseChangesetPair { id_old, id_new })
                .collect(),
            pushrebase_distance: PushrebaseDistance(1),
            log_id: BookmarkUpdateLogId(1),
            merge_resolved_paths: None,
            merge_summary: None,
        }
    }

    fn rebased_commit(
        new_ids: BTreeMap<thrift::CommitIdentityScheme, thrift::CommitId>,
    ) -> thrift::PushrebaseRebasedCommit {
        thrift::PushrebaseRebasedCommit {
            new_ids,
            ..Default::default()
        }
    }

    #[mononoke::test]
    fn each_landed_commit_gets_its_repo_hash_from_the_reply() -> Result<()> {
        let id = |b: u8| ChangesetId::from_bytes([b; 32]).expect("32 bytes is a changeset id");
        let outcome = landed(&[1u8, 2, 3].map(|b| (id(b + 10), id(b))));
        let reply = thrift::PushrebaseOutcome {
            rebased_commits: vec![
                rebased_commit(btreemap! {
                    HG => thrift::CommitId::hg(vec![0xaa; 20]),
                    GIT => thrift::CommitId::git(vec![0xbb; 20]),
                }),
                rebased_commit(btreemap! { HG => thrift::CommitId::hg(vec![0xcc; 20]) }),
                rebased_commit(btreemap! { BONSAI => thrift::CommitId::bonsai(vec![3; 32]) }),
            ],
            ..Default::default()
        };
        assert_eq!(
            landed_commit_hashes(&outcome, &reply, &CommitIdentityScheme::HG),
            vec![
                (id(1).to_string(), "aa".repeat(20)),
                (id(2).to_string(), "cc".repeat(20)),
            ],
            "an hg repo gets the landed commit's hg hash, keyed by the landed id, never the draft's; a reply with no hash yet gets none"
        );
        assert_eq!(
            landed_commit_hashes(&outcome, &reply, &CommitIdentityScheme::GIT),
            vec![(id(1).to_string(), "bb".repeat(20))],
            "a git repo gets only the git sha1, never the hg hash"
        );
        Ok(())
    }

    #[cfg(fbcode_build)]
    #[mononoke::fbinit_test]
    async fn a_land_reply_is_unchanged_and_carries_each_landed_commits_own_hg_hash(
        fb: fbinit::FacebookInit,
    ) -> Result<()> {
        use std::collections::HashMap;
        use std::sync::Arc;

        use anyhow::anyhow;
        use justknobs::test_helpers::JustKnobsInMemory;
        use justknobs::test_helpers::KnobVal;
        use justknobs::test_helpers::with_just_knobs_async;
        use maplit::btreeset;
        use maplit::hashmap;
        use tests_utils::drawdag::create_from_dag;

        let ctx = CoreContext::test_mock(fb);
        let repo: Repo = test_repo_factory::build_empty(fb).await?;
        let dag = create_from_dag(&ctx, &repo, "A-B-C\nA-D-E").await?;
        let repo = RepoContext::new_test(ctx, Arc::new(repo)).await?;
        let outcome = landed(&[(dag["D"], dag["B"]), (dag["E"], dag["C"])]);
        let master = outcome
            .clone()
            .into_response_with(&(repo.clone(), btreeset! {HG}, None))
            .await
            .map_err(|e| anyhow!("{e:?}"))?;
        let respond = |knob: bool, outcome: PushrebaseOutcome| {
            with_just_knobs_async(
                JustKnobsInMemory::new(hashmap! {
                    "scm/artillery:log_landed_commit_hash".to_owned() => KnobVal::Bool(knob),
                }),
                Box::pin(land_response(&repo, outcome, btreeset! {HG}, None)),
            )
        };

        let untraced = respond(true, outcome.clone())
            .await
            .map_err(|e| anyhow!("{e:?}"))?;
        let mut inbound = tracer::parse_traceparent_to_context(
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
        )
        .expect("a well-formed traceparent should parse");
        tracer::add_policy_to_context(inbound.pin_mut(), "mononoke_scm");
        let _trace = tracer::Tracer::new(fb, "mononoke_scm")
            .continue_managed_trace(&inbound)
            .expect("continuation bypasses sampling, so it must succeed");
        let off = respond(false, outcome.clone())
            .await
            .map_err(|e| anyhow!("{e:?}"))?;
        let on = respond(true, outcome.clone())
            .await
            .map_err(|e| anyhow!("{e:?}"))?;
        assert_eq!(
            (&untraced, &off, &on),
            (&master, &master, &master),
            "untraced, switch off and switch on all return master's reply"
        );

        let hg: HashMap<_, _> = repo
            .many_changeset_hg_ids(vec![dag["B"], dag["C"], dag["D"], dag["E"]])
            .await?
            .into_iter()
            .collect();
        assert_eq!(
            landed_commit_hashes(&outcome, &on, &CommitIdentityScheme::HG),
            [dag["B"], dag["C"]]
                .iter()
                .map(|cs_id| (cs_id.to_string(), hg[cs_id].to_string()))
                .collect::<Vec<_>>(),
            "each landed commit with its own hg hash, keyed by the landed id, never the pre-land draft's"
        );
        Ok(())
    }

    #[mononoke::test]
    fn coarse_land_stack_error_replies() {
        let denied = LandStackError(scs_errors::ScsError::with_context(
            MononokeError::AuthorizationError("denied".into()),
            "failed to resolve head commit",
        ));
        assert!(
            matches!(RepoLandStackExn::from(denied), RepoLandStackExn::request_error(e) if e.reason.contains("failed to resolve head commit"))
        );
        let hook = LandStackError::from(MononokeError::HookFailure(vec![]));
        assert!(matches!(
            RepoLandStackExn::from(hook),
            RepoLandStackExn::hook_rejections(_)
        ));
        let service = LandStackError::from(scs_errors::commit_not_found("head".into()));
        assert!(matches!(
            RepoLandStackExn::from(service),
            RepoLandStackExn::request_error(_)
        ));
    }
}
