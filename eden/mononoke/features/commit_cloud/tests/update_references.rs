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
use commit_cloud::references::history::WorkspaceHistory;
use commit_cloud::sql::builder::SqlCommitCloudBuilder;
use commit_cloud::sql::history_ops::GetOutput;
use commit_cloud::sql::history_ops::GetType;
use commit_cloud::sql::ops::Freshness;
use commit_cloud::sql::ops::GenericGet;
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
use futures::FutureExt;
use justknobs::test_helpers::JustKnobsInMemory;
use justknobs::test_helpers::KnobVal;
use justknobs::test_helpers::with_just_knobs_async;
use metaconfig_types::CommitCloudConfig;
use mononoke_macros::mononoke;
use mononoke_types::sha1_hash;
use mononoke_types::sha1_hash::Sha1;
use permission_checker::dummy::DummyAclProvider;
use repo_derived_data::RepoDerivedData;
use sql_construct::SqlConstruct;
use sql_ext::SqlConnections;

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

fn add_bookmark(version: u64, name: &str, commit: CloudChangesetId) -> UpdateReferencesParams {
    UpdateReferencesParams {
        updated_bookmarks: HashMap::from([(name.to_string(), commit)]),
        ..update(version)
    }
}

fn bookmark_names(references: &ReferencesData) -> Vec<String> {
    let mut names = references
        .bookmarks
        .as_ref()
        .expect("references should include bookmarks")
        .keys()
        .cloned()
        .collect::<Vec<_>>();
    names.sort();
    names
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

/// Returns a store on a primary at version 2, with bookmarks `first` and
/// `second`, and one that reads from a replica that has only seen version 1.
async fn lagging_replica(
    ctx: &CoreContext,
    cc_ctx: &CommitCloudContext,
) -> anyhow::Result<(CommitCloud, CommitCloud)> {
    let primary = SqlCommitCloudBuilder::with_sqlite_in_memory()?.new();
    let replica = SqlCommitCloudBuilder::with_sqlite_in_memory()?.new();

    let on_primary = commit_cloud(ctx, SqlCommitCloud::new(primary.connections.clone())).await?;
    on_primary
        .update_references(cc_ctx, &add_bookmark(0, "first", commit(1)))
        .await?;
    on_primary
        .update_references(cc_ctx, &add_bookmark(1, "second", commit(2)))
        .await?;
    commit_cloud(ctx, SqlCommitCloud::new(replica.connections.clone()))
        .await?
        .update_references(cc_ctx, &add_bookmark(0, "first", commit(1)))
        .await?;

    let lagging = commit_cloud(
        ctx,
        SqlCommitCloud::new(SqlConnections {
            write_connection: primary.connections.write_connection.clone(),
            read_master_connection: primary.connections.read_master_connection.clone(),
            read_connection: replica.connections.read_connection.clone(),
        }),
    )
    .await?;
    Ok((on_primary, lagging))
}

#[mononoke::fbinit_test]
async fn test_update_behind_the_primary_gets_the_latest_references(
    fb: FacebookInit,
) -> anyhow::Result<()> {
    let ctx = CoreContext::test_mock(fb);
    let cc_ctx = CommitCloudContext::new(WORKSPACE, REPO)?;
    let (on_primary, lagging) = lagging_replica(&ctx, &cc_ctx).await?;

    // Version 1 looks like the latest on the replica, but writing version 2
    // fails on the primary, so the client gets version 2's references to
    // merge, as for any update based on a stale version.
    let reply = lagging
        .update_references(&cc_ctx, &add_bookmark(1, "third", commit(3)))
        .await?;
    assert_eq!(
        reply.version, 2,
        "the reply should carry the latest version"
    );
    assert_eq!(bookmark_names(&reply), vec!["first", "second"]);

    let stored = on_primary.get_references(&cc_ctx, 0).await?;
    assert_eq!(
        stored.version, 2,
        "the failed update shouldn't write a version"
    );
    assert_eq!(bookmark_names(&stored), vec!["first", "second"]);

    Ok(())
}

#[mononoke::fbinit_test]
async fn test_request_ahead_of_the_replica_reads_the_primary(
    fb: FacebookInit,
) -> anyhow::Result<()> {
    let ctx = CoreContext::test_mock(fb);
    let cc_ctx = CommitCloudContext::new(WORKSPACE, REPO)?;
    let (on_primary, lagging) = lagging_replica(&ctx, &cc_ctx).await?;

    // A client that synced version 2 from the primary asks again before the
    // replica has caught up. The replica's latest version is 1, older than
    // the client's, so the version is read from the primary.
    let reply = lagging.get_references(&cc_ctx, 2).await?;
    assert_eq!(reply.version, 2, "the client should be up to date");
    assert!(
        reply.bookmarks.is_none(),
        "an up-to-date client should get no references"
    );

    let reply = lagging
        .update_references(&cc_ctx, &add_bookmark(2, "third", commit(3)))
        .await?;
    assert_eq!(reply.version, 3, "the update should write version 3");
    let stored = on_primary.get_references(&cc_ctx, 0).await?;
    assert_eq!(bookmark_names(&stored), vec!["first", "second", "third"]);

    // Writing version 3 saves version 2 in the history. It must come from the
    // primary: the replica's references are version 1's.
    let history = GenericGet::<WorkspaceHistory>::get(
        &on_primary.storage,
        &ctx,
        Freshness::MostRecent,
        REPO.to_string(),
        WORKSPACE.to_string(),
        GetType::GetHistoryVersion { version: 2 },
    )
    .await?;
    let [GetOutput::WorkspaceHistory(version_2)] = history.as_slice() else {
        panic!("the history should have exactly one entry for version 2");
    };
    let mut names = version_2
        .local_bookmarks
        .iter()
        .map(|bookmark| bookmark.name().clone())
        .collect::<Vec<_>>();
    names.sort();
    assert_eq!(names, vec!["first", "second"]);

    // A version newer than the primary's is still rejected.
    assert!(
        lagging.get_references(&cc_ctx, 4).await.is_err(),
        "a version the workspace never had should be rejected"
    );

    Ok(())
}

#[mononoke::fbinit_test]
async fn test_lost_race_is_an_error_while_the_knob_is_off(fb: FacebookInit) -> anyhow::Result<()> {
    let ctx = CoreContext::test_mock(fb);
    let cc_ctx = CommitCloudContext::new(WORKSPACE, REPO)?;
    let (on_primary, lagging) = lagging_replica(&ctx, &cc_ctx).await?;

    let knobs = JustKnobsInMemory::new(HashMap::from([
        (
            "scm/mononoke:commitcloud_lost_race_stale_reply".to_string(),
            KnobVal::Bool(false),
        ),
        (
            "scm/mononoke:commitcloud_write_head_author_date".to_string(),
            KnobVal::Bool(true),
        ),
        (
            "scm/mononoke:commitcloud_read_head_author_date".to_string(),
            KnobVal::Bool(true),
        ),
    ]));
    let result = with_just_knobs_async(
        knobs,
        lagging
            .update_references(&cc_ctx, &add_bookmark(1, "third", commit(3)))
            .boxed(),
    )
    .await;
    assert!(
        result.is_err(),
        "with the knob off, an update that loses the race should fail as before"
    );

    let stored = on_primary.get_references(&cc_ctx, 0).await?;
    assert_eq!(stored.version, 2, "the failed update shouldn't write");

    Ok(())
}

/// Returns a store on a primary at version 3, with bookmarks `first`, `second`
/// and `third`, one that reads from a replica that has only seen version 2,
/// and one whose primary reads see version 2 but whose other reads see
/// version 3, as when another update writes version 3 between a rollback's
/// read and its update.
async fn primary_moved_on(
    ctx: &CoreContext,
    cc_ctx: &CommitCloudContext,
) -> anyhow::Result<(CommitCloud, CommitCloud, CommitCloud)> {
    let primary = SqlCommitCloudBuilder::with_sqlite_in_memory()?.new();
    let replica = SqlCommitCloudBuilder::with_sqlite_in_memory()?.new();

    let on_primary = commit_cloud(ctx, SqlCommitCloud::new(primary.connections.clone())).await?;
    let on_replica = commit_cloud(ctx, SqlCommitCloud::new(replica.connections.clone())).await?;
    for (version, name) in [(0, "first"), (1, "second")] {
        let update = add_bookmark(version, name, commit(version as u8 + 1));
        on_primary.update_references(cc_ctx, &update).await?;
        on_replica.update_references(cc_ctx, &update).await?;
    }
    on_primary
        .update_references(cc_ctx, &add_bookmark(2, "third", commit(3)))
        .await?;

    let lagging = commit_cloud(
        ctx,
        SqlCommitCloud::new(SqlConnections {
            write_connection: primary.connections.write_connection.clone(),
            read_master_connection: primary.connections.read_master_connection.clone(),
            read_connection: replica.connections.read_connection.clone(),
        }),
    )
    .await?;
    let raced = commit_cloud(
        ctx,
        SqlCommitCloud::new(SqlConnections {
            write_connection: primary.connections.write_connection.clone(),
            read_master_connection: replica.connections.read_master_connection.clone(),
            read_connection: primary.connections.read_connection.clone(),
        }),
    )
    .await?;
    Ok((on_primary, lagging, raced))
}

#[mononoke::fbinit_test]
async fn test_rollback_reads_the_latest_version_from_the_primary(
    fb: FacebookInit,
) -> anyhow::Result<()> {
    let ctx = CoreContext::test_mock(fb);
    let cc_ctx = CommitCloudContext::new(WORKSPACE, REPO)?;
    let (on_primary, lagging, _) = primary_moved_on(&ctx, &cc_ctx).await?;

    // `sl cloud rollback` syncs just before, so the replica may not have the
    // latest version yet. The rollback must still base its update on it.
    lagging.rollback_workspace(&cc_ctx, 1).await?;

    let stored = on_primary.get_references(&cc_ctx, 0).await?;
    assert_eq!(stored.version, 4, "the rollback should write version 4");
    assert_eq!(bookmark_names(&stored), vec!["first"]);

    Ok(())
}

#[mononoke::fbinit_test]
async fn test_rollback_reads_the_restored_version_from_the_primary(
    fb: FacebookInit,
) -> anyhow::Result<()> {
    let ctx = CoreContext::test_mock(fb);
    let cc_ctx = CommitCloudContext::new(WORKSPACE, REPO)?;
    let (on_primary, lagging, _) = primary_moved_on(&ctx, &cc_ctx).await?;

    // Writing version 3 saved version 2 in the history, which only the
    // primary has. A rollback to it must find it there.
    lagging.rollback_workspace(&cc_ctx, 2).await?;

    let stored = on_primary.get_references(&cc_ctx, 0).await?;
    assert_eq!(stored.version, 4, "the rollback should write version 4");
    assert_eq!(bookmark_names(&stored), vec!["first", "second"]);

    Ok(())
}

#[mononoke::fbinit_test]
async fn test_rollback_fails_if_the_workspace_moves_on(fb: FacebookInit) -> anyhow::Result<()> {
    let ctx = CoreContext::test_mock(fb);
    let cc_ctx = CommitCloudContext::new(WORKSPACE, REPO)?;
    let (on_primary, _, raced) = primary_moved_on(&ctx, &cc_ctx).await?;

    // The rollback reads version 2, then its update finds version 3, which
    // another update wrote in between, and is refused. The rollback must not
    // report success.
    let result = raced.rollback_workspace(&cc_ctx, 1).await;
    let error = result.expect_err("a rollback whose update was refused should fail");
    assert!(
        error.to_string().contains("during the rollback"),
        "the rollback should say the workspace changed, got {error}"
    );

    let stored = on_primary.get_references(&cc_ctx, 0).await?;
    assert_eq!(stored.version, 3, "nothing should be rolled back");
    assert_eq!(bookmark_names(&stored), vec!["first", "second", "third"]);

    Ok(())
}

#[mononoke::fbinit_test]
async fn test_request_ahead_of_the_replica_is_refused_only_with_the_knob_on(
    fb: FacebookInit,
) -> anyhow::Result<()> {
    let ctx = CoreContext::test_mock(fb);
    let cc_ctx = CommitCloudContext::new(WORKSPACE, REPO)?;
    let (on_primary, lagging) = lagging_replica(&ctx, &cc_ctx).await?;
    on_primary
        .update_references(&cc_ctx, &add_bookmark(2, "third", commit(3)))
        .await?;

    // A client that synced version 2 updates after another wrote version 3,
    // while the replica is still at version 1.
    let ahead = add_bookmark(2, "fourth", commit(4));

    let knobs = |enabled| {
        JustKnobsInMemory::new(HashMap::from([
            (
                "scm/mononoke:commitcloud_lost_race_stale_reply".to_string(),
                KnobVal::Bool(enabled),
            ),
            (
                "scm/mononoke:commitcloud_write_head_author_date".to_string(),
                KnobVal::Bool(true),
            ),
            (
                "scm/mononoke:commitcloud_read_head_author_date".to_string(),
                KnobVal::Bool(true),
            ),
        ]))
    };

    let result = with_just_knobs_async(
        knobs(false),
        lagging.update_references(&cc_ctx, &ahead).boxed(),
    )
    .await;
    assert!(
        result.is_err(),
        "with the knob off, a client older than the refused reply must get an error, as before"
    );

    let reply = with_just_knobs_async(
        knobs(true),
        lagging.update_references(&cc_ctx, &ahead).boxed(),
    )
    .await?;
    assert_eq!(reply.version, 3, "with the knob on, the update is refused");
    assert_eq!(bookmark_names(&reply), vec!["first", "second", "third"]);

    let stored = on_primary.get_references(&cc_ctx, 0).await?;
    assert_eq!(stored.version, 3, "neither update should write");

    Ok(())
}

#[mononoke::fbinit_test]
async fn test_failed_update_of_the_latest_version_fails(fb: FacebookInit) -> anyhow::Result<()> {
    let ctx = CoreContext::test_mock(fb);
    let cc_ctx = CommitCloudContext::new(WORKSPACE, REPO)?;
    let cc = commit_cloud(&ctx, SqlCommitCloudBuilder::with_sqlite_in_memory()?.new()).await?;

    let add_head = |version| UpdateReferencesParams {
        new_heads: vec![commit(1)],
        ..update(version)
    };
    cc.update_references(&cc_ctx, &add_head(0)).await?;

    // Adding the same head again violates the unique key on heads. The
    // workspace is still at the version the update was based on, so the
    // error is returned.
    let result = cc.update_references(&cc_ctx, &add_head(1)).await;
    assert!(
        result.is_err(),
        "a failed update of the latest version should fail"
    );
    assert_eq!(cc.get_references(&cc_ctx, 0).await?.version, 1);

    Ok(())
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
