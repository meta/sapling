/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::collections::HashMap;

use anyhow::Context;
use anyhow::Error;
use anyhow::format_err;
use async_trait::async_trait;
use bookmarks_movement::BookmarkKindRestrictions;
use bytes::Bytes;
use edenapi_types::HgId;
use edenapi_types::LandStackData;
use edenapi_types::LandStackRequest;
use edenapi_types::LandStackResponse;
use futures::StreamExt;
use futures::stream;
use hooks::PushAuthoredBy;
use mercurial_types::HgChangesetId;
use mercurial_types::HgNodeHash;
use metaconfig_types::CommitIdentityScheme;
use mononoke_api::MononokeRepo;
use mononoke_api::PushrebaseOutcome;
use mononoke_api::Repo;
use mononoke_api::RepoContext;
use mononoke_api_hg::HgRepoContext;
use mononoke_types::ChangesetId;
use repo_identity::RepoIdentityRef;

use super::HandlerResult;
use super::SaplingRemoteApiHandler;
use super::SaplingRemoteApiMethod;
use super::handler::SaplingRemoteApiContext;
use crate::errors::SaplingRemoteApiServiceError;
use crate::errors::write_server_error;

/// Rebase a stack of commits onto a bookmark, and update the bookmark to the top of the newly-rebased stack.
pub struct LandStackHandler;

#[async_trait]
impl SaplingRemoteApiHandler for LandStackHandler {
    type Request = LandStackRequest;
    type Response = LandStackResponse;

    const HTTP_METHOD: http::Method = http::Method::POST;
    const API_METHOD: SaplingRemoteApiMethod = SaplingRemoteApiMethod::LandStack;
    const ENDPOINT: &'static str = "/land";

    async fn handler(
        ectx: SaplingRemoteApiContext<Self::PathExtractor, Self::QueryStringExtractor, Repo>,
        request: Self::Request,
    ) -> HandlerResult<'async_trait, Self::Response> {
        Ok(stream::once(land_stack_response(
            ectx.repo(),
            request.bookmark,
            request.head,
            request.base,
            request
                .pushvars
                .into_iter()
                .map(|p| (p.key, p.value.into()))
                .collect(),
        ))
        .boxed())
    }

    fn extract_in_band_error(response: &Self::Response) -> Option<anyhow::Error> {
        response
            .data
            .as_ref()
            .err()
            .map(|err| format_err!("{err:?}"))
    }
}

async fn land_stack_response<R: MononokeRepo>(
    repo: HgRepoContext<R>,
    bookmark: String,
    head_hgid: HgId,
    base_hgid: HgId,
    pushvars: HashMap<String, Bytes>,
) -> Result<LandStackResponse, Error> {
    Ok(LandStackResponse {
        data: land_stack(repo, bookmark, head_hgid, base_hgid, pushvars)
            .await
            .map_err(|e| write_server_error(&e)),
    })
}

async fn land_stack<R: MononokeRepo>(
    repo: HgRepoContext<R>,
    bookmark: String,
    head_hgid: HgId,
    base_hgid: HgId,
    pushvars: HashMap<String, Bytes>,
) -> Result<LandStackData, Error> {
    let repo = repo.repo_ctx();

    let head = HgChangesetId::new(HgNodeHash::from(head_hgid));
    let base = HgChangesetId::new(HgNodeHash::from(base_hgid));
    let (head, base) = futures::try_join!(
        async {
            anyhow::Ok(
                repo.changeset(head)
                    .await
                    .context("failed to resolve head")?
                    .ok_or(SaplingRemoteApiServiceError::HgIdNotFound(head_hgid))?
                    .id(),
            )
        },
        async {
            anyhow::Ok(
                repo.changeset(base)
                    .await
                    .context("failed to resolve base")?
                    .ok_or(SaplingRemoteApiServiceError::HgIdNotFound(base_hgid))?
                    .id(),
            )
        },
    )?;

    let force_local_pushrebase = justknobs::eval(
        "scm/mononoke:edenapi_force_local_pushrebase",
        None,
        Some(repo.repo().repo_identity().name()),
    );

    let pushrebase_outcome = repo
        .land_stack(
            bookmark,
            head,
            base,
            if pushvars.is_empty() {
                None
            } else {
                Some(&pushvars)
            },
            BookmarkKindRestrictions::AnyKind,
            PushAuthoredBy::User,
            force_local_pushrebase,
        )
        .await?;

    land_stack_data(repo, pushrebase_outcome).await
}

async fn land_stack_data<R: MononokeRepo>(
    repo: &RepoContext<R>,
    pushrebase_outcome: PushrebaseOutcome,
) -> Result<LandStackData, Error> {
    let new_head = pushrebase_outcome.head;
    let (old_ids, new_ids): (Vec<_>, Vec<_>) = pushrebase_outcome
        .rebased_changesets
        .iter()
        .map(|pair| (pair.id_old, pair.id_new))
        .unzip();

    let all_ids = std::iter::once(new_head)
        .chain(old_ids.iter().copied())
        .chain(new_ids.iter().copied())
        .collect();
    let all_hgids: HashMap<_, _> = repo
        .many_changeset_hg_ids(all_ids)
        .await?
        .into_iter()
        .collect();

    if artillery_http_ext::landed_commit_hashes_enabled(repo.name()) {
        artillery_http_ext::annotate_landed_commits(
            repo.ctx().fb,
            &landed_commit_hashes(
                &repo.config().default_commit_identity_scheme,
                &pushrebase_outcome,
                &all_hgids,
            ),
        );
    }

    let new_head_hgid = all_hgids
        .get(&new_head)
        .ok_or(SaplingRemoteApiServiceError::BonsaiChangesetToHgIdError(
            new_head,
        ))
        .context("failed to fetch hgid for new head")?
        .into_nodehash()
        .into();

    let old_hgids: Result<Vec<_>, _> = old_ids
        .iter()
        .map(|id| {
            all_hgids
                .get(id)
                .ok_or(SaplingRemoteApiServiceError::BonsaiChangesetToHgIdError(
                    *id,
                ))
                .context("failed to fetch hgids for old ids")
                .map(|id| id.into_nodehash().into())
        })
        .collect();

    let new_hgids: Result<Vec<_>, _> = new_ids
        .iter()
        .map(|id| {
            all_hgids
                .get(id)
                .ok_or(SaplingRemoteApiServiceError::BonsaiChangesetToHgIdError(
                    *id,
                ))
                .context("failed to fetch hgids for new ids")
                .map(|id| id.into_nodehash().into())
        })
        .collect();

    let old_to_new_hgids = old_hgids?.into_iter().zip(new_hgids?).collect();

    Ok(LandStackData {
        new_head: new_head_hgid,
        old_to_new_hgids,
    })
}

fn landed_commit_hashes(
    repo_scheme: &CommitIdentityScheme,
    outcome: &PushrebaseOutcome,
    hg_ids: &HashMap<ChangesetId, HgChangesetId>,
) -> Vec<(String, String)> {
    if *repo_scheme == CommitIdentityScheme::GIT {
        return Vec::new();
    }
    outcome
        .rebased_changesets
        .iter()
        .filter_map(|pair| {
            Some((
                pair.id_new.to_string(),
                hg_ids.get(&pair.id_new)?.to_string(),
            ))
        })
        .collect()
}

#[cfg(all(test, fbcode_build))]
mod tests {
    use std::sync::Arc;

    use bookmarks::BookmarkUpdateLogId;
    use context::CoreContext;
    use fbinit::FacebookInit;
    use justknobs::test_helpers::JustKnobsInMemory;
    use justknobs::test_helpers::KnobVal;
    use justknobs::test_helpers::with_just_knobs_async;
    use maplit::hashmap;
    use mononoke_macros::mononoke;
    use pushrebase::PushrebaseChangesetPair;
    use pushrebase::PushrebaseDistance;
    use pushrebase::PushrebaseRetryNum;
    use tests_utils::drawdag::create_from_dag;

    use super::*;

    #[mononoke::fbinit_test]
    async fn a_land_reply_is_unchanged_and_carries_each_landed_commits_own_hg_hash(
        fb: FacebookInit,
    ) -> Result<(), Error> {
        let ctx = CoreContext::test_mock(fb);
        let repo: Repo = test_repo_factory::build_empty(fb).await?;
        let dag = create_from_dag(&ctx, &repo, "A-B-C\nA-D-E").await?;
        let repo = RepoContext::new_test(ctx, Arc::new(repo)).await?;
        let landed = [dag["B"], dag["C"]];
        let outcome = PushrebaseOutcome {
            old_bookmark_value: Some(dag["A"]),
            head: dag["C"],
            retry_num: PushrebaseRetryNum(0),
            rebased_changesets: vec![
                PushrebaseChangesetPair {
                    id_old: dag["D"],
                    id_new: dag["B"],
                },
                PushrebaseChangesetPair {
                    id_old: dag["E"],
                    id_new: dag["C"],
                },
            ],
            pushrebase_distance: PushrebaseDistance(1),
            log_id: BookmarkUpdateLogId(1),
            merge_resolved_paths: None,
            merge_summary: None,
        };
        let respond = |knob: bool| {
            with_just_knobs_async(
                JustKnobsInMemory::new(hashmap! {
                    "scm/artillery:log_landed_commit_hash".to_owned() => KnobVal::Bool(knob),
                }),
                Box::pin(land_stack_data(&repo, outcome.clone())),
            )
        };

        let untraced = respond(true).await?;
        let mut inbound = tracer::parse_traceparent_to_context(
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
        )
        .expect("a well-formed traceparent should parse");
        tracer::add_policy_to_context(inbound.pin_mut(), "mononoke_scm");
        let _trace = tracer::Tracer::new(fb, "mononoke_scm")
            .continue_managed_trace(&inbound)
            .expect("continuation bypasses sampling, so it must succeed");
        let off = respond(false).await?;
        let on = respond(true).await?;
        assert_eq!(off, untraced, "switch off returns master's reply");
        assert_eq!(on, untraced, "switch on returns the same reply");

        let hg_ids: HashMap<_, _> = repo
            .many_changeset_hg_ids(vec![dag["B"], dag["C"], dag["D"], dag["E"]])
            .await?
            .into_iter()
            .collect();
        assert_eq!(
            landed_commit_hashes(&CommitIdentityScheme::HG, &outcome, &hg_ids),
            landed
                .iter()
                .map(|cs_id| (cs_id.to_string(), hg_ids[cs_id].to_string()))
                .collect::<Vec<_>>(),
            "each landed commit with its own hg hash, keyed by the landed id, never the pre-land draft's"
        );
        assert_eq!(
            on.old_to_new_hgids
                .values()
                .map(|hgid| hgid.to_hex())
                .collect::<std::collections::BTreeSet<_>>(),
            landed
                .iter()
                .map(|cs_id| hg_ids[cs_id].to_string())
                .collect(),
            "the hashes are the landed ones the reply returns"
        );
        assert!(
            landed_commit_hashes(&CommitIdentityScheme::GIT, &outcome, &hg_ids).is_empty(),
            "a git repo's hash is its git sha1, which this reply does not carry"
        );
        Ok(())
    }
}
