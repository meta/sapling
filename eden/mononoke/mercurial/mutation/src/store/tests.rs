/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::collections::HashSet;

use anyhow::Result;
use context::CoreContext;
use context::PerfCounterType;
use fbinit::FacebookInit;
use mercurial_types::HgChangesetId;
use mercurial_types_mocks::nodehash::make_hg_cs_id;
use mononoke_macros::mononoke;
use mononoke_types::RepositoryId;
use mononoke_types_mocks::repo::REPO_ZERO;
use sql_construct::SqlConstruct;
use sql_ext::mononoke_queries;

use super::SelectBySuccessorChainFollowingSplits;
use super::SqlHgMutationStore;
use crate::HgMutationEntry;
use crate::HgMutationStore;
use crate::SqlHgMutationStoreBuilder;

async fn check_split_fold_query_rows(ctx: &CoreContext, store: &SqlHgMutationStore) -> Result<()> {
    let entries = (0..6)
        .flat_map(|round| {
            let predecessor = make_hg_cs_id(round * 4);
            let first = make_hg_cs_id(round * 4 + 1);
            let second = make_hg_cs_id(round * 4 + 2);
            let head = make_hg_cs_id(round * 4 + 3);
            let folded = make_hg_cs_id(round * 4 + 4);
            [
                HgMutationEntry::new(
                    head,
                    vec![predecessor],
                    vec![first, second],
                    "split".to_owned(),
                    "test".to_owned(),
                    0,
                    0,
                    vec![],
                ),
                HgMutationEntry::new(
                    folded,
                    vec![first, second, head],
                    vec![],
                    "fold".to_owned(),
                    "test".to_owned(),
                    0,
                    0,
                    vec![],
                ),
            ]
        })
        .collect();
    let predecessor = make_hg_cs_id(24);
    store
        .add_entries(ctx, (0..=24).map(make_hg_cs_id).collect(), entries)
        .await?;
    let rows = SelectBySuccessorChainFollowingSplits::query(
        &store.connections.read_connection,
        ctx.sql_query_telemetry(),
        &store.repo_id,
        &store.mutation_chain_limit,
        &predecessor,
    )
    .await?;
    assert_eq!(
        rows.len(),
        24,
        "six splits plus six three-input folds have 24 predecessor rows"
    );
    Ok(())
}

#[mononoke::fbinit_test]
async fn split_query_error_preserves_requested_commit_context(fb: FacebookInit) -> Result<()> {
    let ctx = CoreContext::test_mock(fb);
    let changeset_id = make_hg_cs_id(3);
    let complete = SqlHgMutationStoreBuilder::with_sqlite_in_memory()?.with_repo_id(REPO_ZERO);
    assert!(
        complete
            .all_predecessors_following_splits(&ctx, changeset_id)
            .await?
            .is_empty()
    );

    let sqlite = sql::rusqlite::Connection::open_in_memory()?;
    // Replica selection must succeed before the missing mutation table fails the query.
    sqlite.execute_batch(
        "CREATE TABLE hg_mutation_changesets (repo_id INTEGER, changeset_id BLOB)",
    )?;
    let connection = sql_ext::Connection {
        inner: sql::Connection::with_sqlite(sqlite),
        shard_name: "private-sqlite-error".to_owned(),
    };
    let store = SqlHgMutationStore::new(
        REPO_ZERO,
        sql_ext::SqlConnections {
            read_connection: connection.clone(),
            read_master_connection: connection.clone(),
            write_connection: connection,
        },
        20,
    );
    let error = store
        .all_predecessors_following_splits(&ctx, changeset_id)
        .await
        .expect_err("missing mutation schema cannot return a successful empty history");
    assert_eq!(
        error.to_string(),
        format!("Error fetching split mutation chain for: {changeset_id}")
    );
    let error_chain = format!("{error:#}");
    assert!(
        error_chain.contains("SelectBySuccessorChainFollowingSplitsImpl")
            && error_chain.contains("no such table: hg_mutation_"),
        "the split query's missing-schema error must remain in the chain: {error_chain}"
    );
    Ok(())
}

#[mononoke::fbinit_test]
async fn split_fold_query_deduplicates_before_returning_rows(fb: FacebookInit) -> Result<()> {
    let ctx = CoreContext::test_mock(fb);
    let store = SqlHgMutationStoreBuilder::with_sqlite_in_memory()?.with_repo_id(REPO_ZERO);
    check_split_fold_query_rows(&ctx, &store).await
}

mononoke_queries! {
    write DeletePreds(repo_id: RepositoryId, >list successor: HgChangesetId) {
        none,
        "DELETE FROM hg_mutation_preds WHERE repo_id = {repo_id} AND successor IN {successor}"
    }
}

fn amend(predecessor: u64, successor: u64) -> HgMutationEntry {
    HgMutationEntry::new(
        make_hg_cs_id(successor),
        vec![make_hg_cs_id(predecessor)],
        vec![],
        "amend".to_owned(),
        "test".to_owned(),
        0,
        0,
        vec![],
    )
}

async fn history_len(ctx: &CoreContext, store: &SqlHgMutationStore, head: u64) -> Result<usize> {
    let head = make_hg_cs_id(head);
    let history = store
        .all_predecessors_by_changeset(ctx, HashSet::from([head]))
        .await?;
    Ok(history.get(&head).map_or(0, Vec::len))
}

#[mononoke::fbinit_test]
async fn add_entries_writes_only_new_entries(fb: FacebookInit) -> Result<()> {
    let ctx = CoreContext::test_mock(fb);
    let store = SqlHgMutationStoreBuilder::with_sqlite_in_memory()?.with_repo_id(REPO_ZERO);
    let history = vec![amend(1, 2), amend(2, 3)];
    store
        .add_entries(&ctx, (1..=3).map(make_hg_cs_id).collect(), history.clone())
        .await?;

    let mut rewritten = history;
    rewritten.push(amend(3, 4));
    store
        .add_entries(&ctx, HashSet::from([make_hg_cs_id(4)]), rewritten)
        .await?;

    assert_eq!(
        ctx.perf_counters()
            .get_counter(PerfCounterType::HgMutationStoreNumAdded),
        3,
        "the second upload adds only the entry for commit 4"
    );
    assert_eq!(history_len(&ctx, &store, 4).await?, 3);
    Ok(())
}

#[mononoke::fbinit_test]
async fn add_entries_restores_lost_predecessor_rows(fb: FacebookInit) -> Result<()> {
    let ctx = CoreContext::test_mock(fb);
    let store = SqlHgMutationStoreBuilder::with_sqlite_in_memory()?.with_repo_id(REPO_ZERO);
    let history = vec![amend(1, 2), amend(2, 3)];
    store
        .add_entries(&ctx, (1..=3).map(make_hg_cs_id).collect(), history.clone())
        .await?;

    DeletePreds::query(
        &store.connections.write_connection,
        ctx.sql_query_telemetry(),
        &store.repo_id,
        &[make_hg_cs_id(2)],
    )
    .await?;
    assert_eq!(
        history_len(&ctx, &store, 3).await?,
        1,
        "without its predecessor row, the entry for commit 2 is not found"
    );

    store
        .add_entries(&ctx, HashSet::from([make_hg_cs_id(3)]), history)
        .await?;
    assert_eq!(
        history_len(&ctx, &store, 3).await?,
        2,
        "an upload carrying the history again restores the entry"
    );
    Ok(())
}

#[mononoke::fbinit_test]
async fn add_entries_accepts_repeated_entries(fb: FacebookInit) -> Result<()> {
    let ctx = CoreContext::test_mock(fb);
    let store = SqlHgMutationStoreBuilder::with_sqlite_in_memory()?.with_repo_id(REPO_ZERO);
    store
        .add_entries(
            &ctx,
            (1..=3).map(make_hg_cs_id).collect(),
            vec![amend(1, 2), amend(1, 2), amend(2, 3)],
        )
        .await?;

    assert_eq!(
        ctx.perf_counters()
            .get_counter(PerfCounterType::HgMutationStoreNumAdded),
        2,
        "the repeated entry is stored once"
    );
    assert_eq!(history_len(&ctx, &store, 3).await?, 2);
    Ok(())
}
