/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Arc;

use bonsai_git_mapping::BonsaiGitMapping;
use bonsai_hg_mapping::BonsaiHgMapping;
use commit_cloud::CommitCloud;
use commit_cloud::ctx::CommitCloudContext;
use commit_cloud::sql::builder::SqlCommitCloudBuilder;
use commit_cloud::sql::ops::Insert;
use commit_cloud::sql::ops::SqlCommitCloud;
use commit_cloud_types::CommitCloudError;
use commit_cloud_types::CommitCloudUserError;
use commit_cloud_types::ReferencesData;
use commit_cloud_types::UpdateReferencesParams;
use commit_cloud_types::WorkspaceRemoteBookmark;
use commit_cloud_types::changeset::CloudChangesetId;
use context::CoreContext;
use fbinit::FacebookInit;
use metaconfig_types::CommitCloudConfig;
use mononoke_macros::mononoke;
use mononoke_types::sha1_hash;
use mononoke_types::sha1_hash::Sha1;
use permission_checker::dummy::DummyAclProvider;
use repo_derived_data::RepoDerivedData;
use sql_construct::SqlConstruct;

const WORKSPACE: &str = "user/test/default";
const REPO: &str = "test_repo";

#[facet::container]
struct TestRepo {
    #[facet]
    bonsai_hg_mapping: dyn BonsaiHgMapping,

    #[facet]
    bonsai_git_mapping: dyn BonsaiGitMapping,

    #[facet]
    repo_derived_data: RepoDerivedData,
}

async fn commit_cloud(ctx: &CoreContext, storage: SqlCommitCloud) -> anyhow::Result<CommitCloud> {
    let repo: TestRepo = test_repo_factory::build_empty(ctx.fb).await?;
    Ok(CommitCloud::new(
        storage,
        repo.bonsai_hg_mapping,
        repo.bonsai_git_mapping,
        repo.repo_derived_data,
        ctx.clone(),
        DummyAclProvider::new(ctx.fb)?,
        Arc::new(CommitCloudConfig {
            disable_interngraph_notification: true,
            ..Default::default()
        }),
    ))
}

fn commit(n: u8) -> CloudChangesetId {
    CloudChangesetId(Sha1::from_str(&format!("{n:02x}").repeat(20)).expect("valid sha1"))
}

fn remote_bookmark(name: &str, commit: CloudChangesetId) -> WorkspaceRemoteBookmark {
    WorkspaceRemoteBookmark::new("remote".to_string(), name.to_string(), commit)
        .expect("valid remote bookmark")
}

fn update(version: u64) -> UpdateReferencesParams {
    UpdateReferencesParams {
        workspace: WORKSPACE.to_string(),
        reponame: REPO.to_string(),
        version,
        removed_heads: Vec::new(),
        new_heads: Vec::new(),
        updated_bookmarks: HashMap::new(),
        removed_bookmarks: Vec::new(),
        updated_remote_bookmarks: None,
        removed_remote_bookmarks: None,
        new_snapshots: Vec::new(),
        removed_snapshots: Vec::new(),
        client_info: None,
    }
}

fn remote_bookmarks(references: &ReferencesData) -> Vec<(String, CloudChangesetId)> {
    let mut bookmarks = references
        .remote_bookmarks
        .as_ref()
        .expect("references should include remote bookmarks")
        .iter()
        .map(|b| (b.full_name(), *b.commit()))
        .collect::<Vec<_>>();
    bookmarks.sort_by(|a, b| a.0.cmp(&b.0));
    bookmarks
}

#[mononoke::fbinit_test]
async fn test_updated_remote_bookmark_without_commit_is_rejected(
    fb: FacebookInit,
) -> anyhow::Result<()> {
    let ctx = CoreContext::test_mock(fb);
    let cc_ctx = CommitCloudContext::new(WORKSPACE, REPO)?;
    let cc = commit_cloud(&ctx, SqlCommitCloudBuilder::with_sqlite_in_memory()?.new()).await?;

    cc.update_references(
        &cc_ctx,
        &UpdateReferencesParams {
            updated_remote_bookmarks: Some(vec![remote_bookmark("master", commit(1))]),
            ..update(0)
        },
    )
    .await?;

    // A request that leaves out a remote bookmark's commit arrives with the
    // null ID.
    let result = cc
        .update_references(
            &cc_ctx,
            &UpdateReferencesParams {
                updated_remote_bookmarks: Some(vec![remote_bookmark("master", commit(0))]),
                ..update(1)
            },
        )
        .await;
    assert!(
        matches!(
            result,
            Err(CommitCloudError::UserError(
                CommitCloudUserError::RemoteBookmarkWithoutCommit(..)
            ))
        ),
        "an updated remote bookmark without a commit should be rejected, got {:?}",
        result.err()
    );

    let stored = cc.get_references(&cc_ctx, 0).await?;
    assert_eq!(stored.version, 1, "the rejected update shouldn't write");
    assert_eq!(
        remote_bookmarks(&stored),
        vec![("remote/master".to_string(), commit(1))]
    );

    // Removals are matched by name, so they still work without a commit.
    cc.update_references(
        &cc_ctx,
        &UpdateReferencesParams {
            removed_remote_bookmarks: Some(vec![remote_bookmark("master", commit(0))]),
            ..update(1)
        },
    )
    .await?;
    let stored = cc.get_references(&cc_ctx, 0).await?;
    assert_eq!(stored.version, 2);
    assert!(
        stored
            .remote_bookmarks
            .as_deref()
            .unwrap_or_default()
            .is_empty(),
        "the removal should apply"
    );

    Ok(())
}

#[mononoke::fbinit_test]
async fn test_updated_remote_bookmarks_replace_stored_ones(fb: FacebookInit) -> anyhow::Result<()> {
    let ctx = CoreContext::test_mock(fb);
    let cc_ctx = CommitCloudContext::new(WORKSPACE, REPO)?;
    let cc = commit_cloud(&ctx, SqlCommitCloudBuilder::with_sqlite_in_memory()?.new()).await?;

    cc.update_references(
        &cc_ctx,
        &UpdateReferencesParams {
            updated_remote_bookmarks: Some(vec![
                remote_bookmark("master", commit(1)),
                remote_bookmark("stable", commit(2)),
                remote_bookmark("release", commit(3)),
            ]),
            ..update(0)
        },
    )
    .await?;

    // A client whose last sync didn't record `stable` and `release` lists
    // them as updated without removing them first.
    cc.update_references(
        &cc_ctx,
        &UpdateReferencesParams {
            removed_remote_bookmarks: Some(vec![remote_bookmark("master", commit(0))]),
            updated_remote_bookmarks: Some(vec![
                remote_bookmark("master", commit(4)),
                remote_bookmark("stable", commit(2)),
                remote_bookmark("release", commit(5)),
            ]),
            ..update(1)
        },
    )
    .await?;

    let stored = cc.get_references(&cc_ctx, 0).await?;
    assert_eq!(stored.version, 2);
    assert_eq!(
        remote_bookmarks(&stored),
        vec![
            ("remote/master".to_string(), commit(4)),
            ("remote/release".to_string(), commit(5)),
            ("remote/stable".to_string(), commit(2)),
        ]
    );

    Ok(())
}

#[mononoke::fbinit_test]
async fn test_rollback_skips_stored_remote_bookmarks_without_commit(
    fb: FacebookInit,
) -> anyhow::Result<()> {
    let ctx = CoreContext::test_mock(fb);
    let cc_ctx = CommitCloudContext::new(WORKSPACE, REPO)?;
    let sql = SqlCommitCloudBuilder::with_sqlite_in_memory()?.new();
    let cc = commit_cloud(&ctx, SqlCommitCloud::new(sql.connections.clone())).await?;

    let mut first = update(0);
    first.updated_bookmarks = HashMap::from([("first".to_string(), commit(1))]);
    cc.update_references(&cc_ctx, &first).await?;

    // Updates could store a remote bookmark without a commit before they were
    // checked, so version 1's history entry gets one.
    let txn = sql
        .connections
        .write_connection
        .start_transaction(ctx.sql_query_telemetry())
        .await?;
    let txn = sql
        .insert(
            txn,
            REPO.to_string(),
            WORKSPACE.to_string(),
            remote_bookmark("broken", CloudChangesetId(sha1_hash::NULL)),
        )
        .await?;
    txn.commit().await?;

    let mut second = update(1);
    second.updated_bookmarks = HashMap::from([("second".to_string(), commit(2))]);
    cc.update_references(&cc_ctx, &second).await?;

    cc.rollback_workspace(&cc_ctx, 1).await?;

    let stored = cc.get_references(&cc_ctx, 0).await?;
    assert_eq!(stored.version, 3, "the rollback should write version 3");
    assert_eq!(
        remote_bookmarks(&stored),
        Vec::<(String, CloudChangesetId)>::new(),
        "the rollback shouldn't restore a remote bookmark without a commit"
    );

    Ok(())
}
