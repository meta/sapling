/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::collections::BTreeSet;

use artillery_http_ext::LandFailure;
use artillery_http_ext::LandFailureReason;
use artillery_http_ext::LandOperation;
use bookmarks_movement::BookmarkKindRestrictions;
use bookmarks_movement::HookRejection;
use bookmarks_movement::describe_hook_rejections;
use borrowed::borrowed;
use context::CoreContext;
use fbinit::FacebookInit;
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

fn annotate_land_failure(fb: FacebookInit, repo: &str, error: &scs_errors::ScsError) -> bool {
    artillery_http_ext::annotate_land_failure(fb, repo, land_failure(error))
}

pub(super) fn annotate_bookmark_failure(
    fb: FacebookInit,
    operation: LandOperation,
    repo: &str,
    error: &MononokeError,
) -> bool {
    artillery_http_ext::annotate_land_failure(fb, repo, error.land_failure(operation))
}

/// A `MononokeError` is named by its variant, a request error by its kind.
fn land_failure(error: &scs_errors::ScsError) -> LandFailure<'_> {
    match error {
        scs_errors::ScsError::Mononoke { error, .. } => {
            error.land_failure(LandOperation::LandStack)
        }
        scs_errors::ScsError::Service(scs_errors::ServiceError::Request(error)) => {
            LandFailure::new(
                LandOperation::LandStack,
                request_failure_reason(error.kind),
                "RequestError",
            )
        }
        // Neither boundary produces another service error.
        scs_errors::ScsError::Service(_) => LandFailure::new(
            LandOperation::LandStack,
            LandFailureReason::InternalError,
            "InternalError",
        ),
    }
}

fn request_failure_reason(kind: thrift::RequestErrorKind) -> LandFailureReason {
    match kind {
        thrift::RequestErrorKind::INVALID_REQUEST => LandFailureReason::InvalidRequest,
        thrift::RequestErrorKind::REPO_NOT_FOUND => LandFailureReason::RepoNotFound,
        thrift::RequestErrorKind::COMMIT_NOT_FOUND => LandFailureReason::CommitNotFound,
        thrift::RequestErrorKind::NOT_AVAILABLE => LandFailureReason::NotAvailable,
        // Kinds neither boundary produces.
        _ => LandFailureReason::Unknown,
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
        let fb = ctx.fb;

        let push_authored_by = if params.service_identity.is_some() {
            PushAuthoredBy::Service
        } else {
            PushAuthoredBy::User
        };
        let repo = self
            .repo_for_service_typed(ctx.clone(), &repo, params.service_identity)
            .watched()
            .await
            .inspect_err(|error| {
                annotate_land_failure(fb, &repo.name, error);
            })?;
        borrowed!(params.head, params.base);
        let (bookmark, restrictions) = (&params.bookmark, &params.bookmark_restrictions);
        let pushvars = convert_pushvars(params.pushvars);
        // One block, so a failed land is recorded once and an error building the reply never is.
        let outcome = async {
            let head = repo
                .changeset(ChangesetSpecifier::from_request(head)?)
                .watched()
                .await
                .map_err(|e| {
                    scs_errors::ScsError::with_context(e, "failed to resolve head commit")
                })?
                .ok_or_else(|| scs_errors::commit_not_found(head.to_string()))?;
            let base = repo
                .changeset(ChangesetSpecifier::from_request(base)?)
                .watched()
                .await
                .map_err(|e| {
                    scs_errors::ScsError::with_context(e, "failed to resolve base commit")
                })?
                .ok_or_else(|| scs_errors::commit_not_found(base.to_string()))?;
            let bookmark_restrictions = BookmarkKindRestrictions::from_request(restrictions)?;
            // default to true since scs_server has a permission issue to use land_service for now
            let force_local_pushrebase = justknobs::eval(
                "scm/mononoke:scs_force_local_pushrebase",
                None,
                Some(repo.repo().repo_identity().name()),
            );

            let outcome = repo
                .land_stack(
                    bookmark,
                    head.id(),
                    base.id(),
                    pushvars.as_ref(),
                    bookmark_restrictions,
                    push_authored_by,
                    force_local_pushrebase,
                )
                .watched()
                .await?;
            Ok::<_, scs_errors::ScsError>(outcome)
        }
        .await
        .inspect_err(|error| {
            annotate_land_failure(fb, repo.name(), error);
        })?;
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

    fn rejection(hook_name: &str) -> HookRejection {
        HookRejection {
            hook_name: hook_name.to_owned(),
            cs_id: ChangesetId::from_bytes([1; 32]).expect("32 bytes is a changeset id"),
            reason: hooks::HookRejectionInfo::new("rejected"),
        }
    }

    fn restricted_path_denial() -> Result<MononokeError> {
        use mononoke_types::MPath;
        use mononoke_types::NonRootMPath;
        use restricted_paths::DenyingRestriction;
        use restricted_paths::PermissionRequestGroup;
        use restricted_paths::RestrictedPathAccess;
        use restricted_paths::RestrictedPathsAuthorizationError;

        let acl: PermissionRequestGroup = "REPO_REGION:acl".parse()?;
        Ok(MononokeError::RestrictedPathsAuthorizationError(
            RestrictedPathsAuthorizationError::new(
                RestrictedPathAccess::Path(MPath::new("restricted/file")?),
                DenyingRestriction {
                    restriction_root: Some(NonRootMPath::new("restricted")?),
                    repo_region_acl: acl.clone(),
                    permission_request_group: acl,
                },
                None,
            ),
        ))
    }

    #[mononoke::test]
    fn a_mononoke_error_is_named_by_its_variant_with_or_without_context() -> Result<()> {
        let denied = || MononokeError::AuthorizationError("denied".to_owned());
        let named_denied = LandFailure::new(
            LandOperation::LandStack,
            LandFailureReason::PermissionDenied,
            "AuthorizationError",
        );
        for error in [
            scs_errors::ScsError::mononoke(denied()),
            scs_errors::ScsError::with_context(denied(), "failed to resolve head commit"),
            scs_errors::ScsError::with_context(denied(), "failed to resolve base commit"),
        ] {
            assert_eq!(land_failure(&error), named_denied);
        }
        assert_eq!(
            land_failure(&scs_errors::ScsError::mononoke(MononokeError::HookFailure(
                vec![
                    rejection("limit_filesize"),
                    rejection("block_agentic_pushes")
                ]
            ))),
            LandFailure::hook_rejected(
                LandOperation::LandStack,
                "HookFailure",
                ["limit_filesize", "block_agentic_pushes"]
            )
        );
        assert_eq!(
            land_failure(&scs_errors::ScsError::mononoke(
                MononokeError::PushrebaseConflicts(vec![])
            )),
            LandFailure::new(
                LandOperation::LandStack,
                LandFailureReason::PushrebaseConflict,
                "PushrebaseConflicts"
            )
        );
        assert_eq!(
            land_failure(&scs_errors::ScsError::mononoke(restricted_path_denial()?)),
            LandFailure::new(
                LandOperation::LandStack,
                LandFailureReason::PermissionDenied,
                "RestrictedPathsAuthorizationError"
            )
        );
        Ok(())
    }

    #[mononoke::test]
    fn a_failure_the_client_gets_as_a_request_error_is_named_by_its_kind() {
        let assert_named = |error: thrift::RequestError, reason| {
            assert_eq!(
                land_failure(&scs_errors::ScsError::from(error)),
                LandFailure::new(LandOperation::LandStack, reason, "RequestError")
            )
        };
        assert_named(
            scs_errors::invalid_request("service_identity is not accepted by OSS builds"),
            LandFailureReason::InvalidRequest,
        );
        assert_named(
            scs_errors::not_available("SCS requests to repository 'repo' are disabled".to_owned()),
            LandFailureReason::NotAvailable,
        );
        assert_named(
            scs_errors::repo_not_found("repo=repo".to_owned()),
            LandFailureReason::RepoNotFound,
        );
        let Err(invalid_id) =
            ChangesetSpecifier::from_request(&thrift::CommitId::bonsai(vec![0; 31]))
        else {
            panic!("a 31-byte bonsai id does not parse")
        };
        assert_named(invalid_id, LandFailureReason::InvalidRequest);
        assert_named(
            scs_errors::commit_not_found("head".to_owned()),
            LandFailureReason::CommitNotFound,
        );
        let Err(unknown_restrictions) =
            BookmarkKindRestrictions::from_request(&thrift::BookmarkKindRestrictions(99))
        else {
            panic!("an unknown bookmark kind restriction is refused")
        };
        assert_named(unknown_restrictions, LandFailureReason::InvalidRequest);
        assert_eq!(
            land_failure(&scs_errors::ScsError::Service(
                scs_errors::internal_error("unexpected").into()
            )),
            LandFailure::new(
                LandOperation::LandStack,
                LandFailureReason::InternalError,
                "InternalError"
            )
        );
    }

    #[cfg(fbcode_build)]
    #[mononoke::fbinit_test]
    fn a_land_failure_is_written_only_on_a_traced_request_with_the_switch_on(
        fb: fbinit::FacebookInit,
    ) {
        use justknobs::test_helpers::JustKnobsInMemory;
        use justknobs::test_helpers::KnobVal;
        use justknobs::test_helpers::with_just_knobs;
        use maplit::hashmap;

        let repository_error =
            scs_errors::ScsError::from(scs_errors::repo_not_found("repo=repo".to_owned()));
        let land_error =
            scs_errors::ScsError::mononoke(MononokeError::HookFailure(vec![rejection(
                "limit_filesize",
            )]));
        let bookmark_error = MononokeError::HookFailure(vec![rejection("limit_filesize")]);
        let annotate = |knob: bool| {
            with_just_knobs(
                JustKnobsInMemory::new(hashmap! {
                    "scm/artillery:log_land_failure_reason".to_owned() => KnobVal::Bool(knob),
                }),
                || {
                    (
                        annotate_land_failure(fb, "repo", &repository_error),
                        annotate_land_failure(fb, "repo", &land_error),
                        annotate_bookmark_failure(
                            fb,
                            LandOperation::MoveBookmark,
                            "repo",
                            &bookmark_error,
                        ),
                    )
                },
            )
        };
        assert_eq!(
            annotate(true),
            (false, false, false),
            "an untraced request gets nothing"
        );

        let inbound = tracer::parse_traceparent_to_context(
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
        )
        .expect("a well-formed traceparent should parse");
        let _trace = tracer::Tracer::new(fb, "mononoke_scm")
            .continue_managed_trace(&inbound)
            .expect("continuation bypasses sampling, so it must succeed");
        assert_eq!(
            annotate(false),
            (false, false, false),
            "switch off writes nothing"
        );
        assert_eq!(
            annotate(true),
            (true, true, true),
            "a traced land or bookmark write gets the failure, whatever the caller's custom-instrumentation flag"
        );
    }
}
