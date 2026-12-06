/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::collections::hash_map;
use std::future::Future;
use std::iter::once;
use std::time::Duration;

use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use async_trait::async_trait;
use context::CoreContext;
use context::PerfCounterType;
use futures::stream;
use futures::stream::StreamExt;
use futures::stream::TryStreamExt;
use futures_retry::retry;
use itertools::Itertools;
use mercurial_types::HgChangesetId;
use mononoke_types::RepositoryId;
use sql_ext::Connection;
use sql_ext::SqlConnections;
use sql_ext::Transaction;
use sql_ext::mononoke_queries;
use tracing::debug;

use crate::HgMutationStore;
use crate::entry::HgMutationEntry;

#[cfg(test)]
mod tests;

/// To avoid overloading the database with too many changesets in a single
/// select, we chunk selects of chains to this size.
const SELECT_CHAIN_CHUNK_SIZE: usize = 10;

/// Most keys looked up in one select when checking which rows are stored.
const SELECT_STORED_CHUNK_SIZE: usize = 500;

/// Keys of the rows an upload stores, sorted and without duplicates.
struct StoredRowKeys {
    changesets: Vec<HgChangesetId>,
    entries: Vec<HgChangesetId>,
    preds: Vec<HgChangesetId>,
    splits: Vec<HgChangesetId>,
}

/// The rows for some keys that are already stored.
struct StoredRows {
    changesets: HashSet<HgChangesetId>,
    entries: HashSet<HgChangesetId>,
    /// Successor and sequence number of each stored predecessor row.
    preds: HashSet<(HgChangesetId, u64)>,
    /// Successor and sequence number of each stored split row.
    splits: HashSet<(HgChangesetId, u64)>,
}

pub struct SqlHgMutationStore {
    repo_id: RepositoryId,
    connections: SqlConnections,
    mutation_chain_limit: usize,
}

/// Convenience alias for the type of each row returned from the entries queries.
type EntryRow = (
    HgChangesetId, // Successor
    u64,           // Predecessor Count
    u64,           // Predecessor Index
    HgChangesetId, // Predecessor
    u64,           // Split Count
    String,        // Op
    String,        // User
    i64,           // Timestamp
    i32,           // Time Zone
    String,        // Extras
);

impl SqlHgMutationStore {
    pub fn new(
        repo_id: RepositoryId,
        connections: SqlConnections,
        mutation_chain_limit: usize,
    ) -> Self {
        Self {
            repo_id,
            connections,
            mutation_chain_limit,
        }
    }

    /// Store new mutation entries in the mutation store.
    ///
    /// Stores the mutation entries in the store, and records that
    /// entries for the changesets in `changeset_ids` have been stored.
    ///
    /// Initial commits are not expected to have entries, but we still
    /// need to record that they have been stored.
    ///
    /// Uploads carry the whole history of their commits, so most rows are
    /// usually stored already. Only the missing rows are written, and every
    /// one of them must be inserted. In a multi-row `INSERT IGNORE`, MyRocks
    /// can silently drop the rows after an ignored duplicate when another
    /// session inserts into the table at the same time: the statement reuses
    /// an auto-increment value that session has taken (T298413868).
    async fn store(
        &self,
        ctx: &CoreContext,
        new_changeset_ids: HashSet<HgChangesetId>,
        entries: Vec<HgMutationEntry>,
    ) -> Result<()> {
        let mut db_csets = Vec::new();
        let mut db_entries = Vec::new();
        let mut db_preds = Vec::new();
        let mut db_splits = Vec::new();
        for changeset_id in new_changeset_ids.iter() {
            db_csets.push((&self.repo_id, changeset_id));
        }
        for entry in entries.iter() {
            db_entries.push((
                &self.repo_id,
                entry.successor(),
                entry.predecessors().len() as u64,
                entry.split().len() as u64,
                entry.op(),
                entry.user(),
                entry.timestamp(),
                entry.timezone(),
                entry.extra_json()?,
            ));
            for (index, predecessor) in entry.predecessors().enumerate() {
                db_preds.push((&self.repo_id, entry.successor(), index as u64, predecessor));
            }
            for (index, split_successor) in entry.split().enumerate() {
                db_splits.push((
                    &self.repo_id,
                    entry.successor(),
                    index as u64,
                    split_successor,
                ));
            }
        }

        // Sort the entries so that they are inserted in a stable
        // order.  This prevents deadlocks where one transaction is
        // adding commits "A, B, C" and gains the lock on A while
        // another transaction is adding "C, D, A" and gains the lock
        // on C.
        db_csets.sort_unstable();
        db_entries.sort_unstable();
        db_preds.sort_unstable();
        db_splits.sort_unstable();

        // Keep the first row for each key, as `INSERT IGNORE` would: a
        // repeated key would insert once and fail `check_inserted`.
        db_entries.dedup_by(|a, b| a.1 == b.1);
        db_preds.dedup_by(|a, b| (a.1, a.2) == (b.1, b.2));
        db_splits.dedup_by(|a, b| (a.1, a.2) == (b.1, b.2));

        let keys = StoredRowKeys {
            changesets: db_csets.iter().map(|(_, cs)| **cs).collect(),
            entries: db_entries.iter().map(|entry| *entry.1).collect(),
            preds: db_preds.iter().map(|pred| *pred.1).dedup().collect(),
            splits: db_splits.iter().map(|split| *split.1).dedup().collect(),
        };

        // Convert the numbers to references.
        let ref_db_entries: Vec<_> = db_entries
            .iter()
            .map(
                |&(
                    repo_id,
                    successor,
                    ref extra_pred_count,
                    ref split_count,
                    op,
                    user,
                    ref time,
                    ref tz,
                    ref extra,
                )| {
                    (
                        repo_id,
                        successor,
                        extra_pred_count,
                        split_count,
                        op,
                        user,
                        time,
                        tz,
                        extra.as_str(),
                    )
                },
            )
            .collect();
        let ref_db_preds: Vec<_> = db_preds
            .iter()
            .map(|&(repo_id, successor, ref index, predecessor)| {
                (repo_id, successor, index, predecessor)
            })
            .collect();
        let ref_db_splits: Vec<_> = db_splits
            .iter()
            .map(|&(repo_id, successor, ref index, split_successor)| {
                (repo_id, successor, index, split_successor)
            })
            .collect();

        ctx.perf_counters()
            .add_to_counter(PerfCounterType::SqlWrites, 4);

        let write_only_missing_rows = justknobs::eval(
            "scm/mononoke:enable_hg_mutation_store_write_only_missing_rows",
            None,
            None,
        );

        let (added, count) = retry(
            |_| async {
                let txn = self
                    .connections
                    .write_connection
                    .start_transaction(ctx.sql_query_telemetry())
                    .await?;
                if !write_only_missing_rows {
                    let (txn, _) =
                        AddChangesets::query_with_transaction(txn, db_csets.as_slice()).await?;
                    let (txn, _) =
                        AddEntries::query_with_transaction(txn, ref_db_entries.as_slice()).await?;
                    let (txn, _) =
                        AddPreds::query_with_transaction(txn, ref_db_preds.as_slice()).await?;
                    let (txn, _) =
                        AddSplits::query_with_transaction(txn, ref_db_splits.as_slice()).await?;
                    txn.commit().await?;
                    return anyhow::Ok(ref_db_entries.len());
                }
                let (txn, stored) = self.stored_rows(ctx, txn, &keys).await?;

                let new_csets: Vec<_> = db_csets
                    .iter()
                    .filter(|(_, changeset_id)| !stored.changesets.contains(*changeset_id))
                    .copied()
                    .collect();
                let new_entries: Vec<_> = ref_db_entries
                    .iter()
                    .filter(|entry| !stored.entries.contains(entry.1))
                    .copied()
                    .collect();
                let new_preds: Vec<_> = ref_db_preds
                    .iter()
                    .filter(|&&(_, successor, seq, _)| !stored.preds.contains(&(*successor, *seq)))
                    .copied()
                    .collect();
                let new_splits: Vec<_> = ref_db_splits
                    .iter()
                    .filter(|&&(_, successor, seq, _)| !stored.splits.contains(&(*successor, *seq)))
                    .copied()
                    .collect();

                let (txn, res) =
                    AddChangesets::query_with_transaction(txn, new_csets.as_slice()).await?;
                check_inserted(
                    "hg_mutation_changesets",
                    new_csets.len(),
                    res.affected_rows(),
                )?;
                let (txn, res) =
                    AddEntries::query_with_transaction(txn, new_entries.as_slice()).await?;
                check_inserted("hg_mutation_info", new_entries.len(), res.affected_rows())?;
                let (txn, res) =
                    AddPreds::query_with_transaction(txn, new_preds.as_slice()).await?;
                check_inserted("hg_mutation_preds", new_preds.len(), res.affected_rows())?;
                let (txn, res) =
                    AddSplits::query_with_transaction(txn, new_splits.as_slice()).await?;
                check_inserted("hg_mutation_splits", new_splits.len(), res.affected_rows())?;
                txn.commit().await?;

                anyhow::Ok(new_entries.len())
            },
            Duration::from_secs(3),
        )
        .exponential_backoff(1.2)
        .jitter(Duration::from_secs(1))
        .max_attempts(3)
        .await
        .with_context(|| {
            format!(
                "Failed to store {} mutation entries for repo {}",
                db_entries.len(),
                self.repo_id
            )
        })?;

        debug!(
            "Mutation store added {added} of {} entries for {} changesets after {count} attempts",
            db_entries.len(),
            db_csets.len()
        );
        ctx.perf_counters()
            .add_to_counter(PerfCounterType::HgMutationStoreNumAdded, added as i64);

        Ok(())
    }

    /// Find which rows for the given keys are already stored.
    async fn stored_rows(
        &self,
        ctx: &CoreContext,
        txn: Transaction,
        keys: &StoredRowKeys,
    ) -> Result<(Transaction, StoredRows)> {
        let repo_id = &self.repo_id;
        let (txn, changesets) = query_in_chunks(ctx, txn, &keys.changesets, |txn, chunk| {
            SelectStoredChangesets::query_with_transaction(txn, repo_id, chunk)
        })
        .await?;
        let (txn, entries) = query_in_chunks(ctx, txn, &keys.entries, |txn, chunk| {
            SelectStoredEntries::query_with_transaction(txn, repo_id, chunk)
        })
        .await?;
        let (txn, preds) = query_in_chunks(ctx, txn, &keys.preds, |txn, chunk| {
            SelectStoredPreds::query_with_transaction(txn, repo_id, chunk)
        })
        .await?;
        let (txn, splits) = query_in_chunks(ctx, txn, &keys.splits, |txn, chunk| {
            SelectStoredSplits::query_with_transaction(txn, repo_id, chunk)
        })
        .await?;

        let stored = StoredRows {
            changesets: changesets.into_iter().map(|(cs,)| cs).collect(),
            entries: entries.into_iter().map(|(successor,)| successor).collect(),
            preds: preds.into_iter().collect(),
            splits: splits.into_iter().collect(),
        };
        Ok((txn, stored))
    }

    /// Get an appropriate read connection for querying mutation information
    /// about some changesets.
    ///
    /// Checks if mutation information for all of the given changesets have been
    /// replicated to the read-only replica.  If so, returns a read connection
    /// to the replica.  If not all mutation information has been replicated, or
    /// if no mutation information for the changesets exists, returns a read
    /// connection to the master.
    ///
    /// Note that this only guarantees that mutation information for this
    /// commit and all of its predecessors are present.  For checking the
    /// successors of a commit, the replica may still lag behind.
    async fn read_connection_for_changesets(
        &self,
        ctx: &CoreContext,
        changeset_ids: &HashSet<HgChangesetId>,
    ) -> Result<(&Connection, PerfCounterType)> {
        // Check if the replica is up-to-date with respect to all changesets we
        // are interested in.
        let changeset_ids: Vec<_> = changeset_ids.iter().collect();
        if changeset_ids.is_empty() {
            // There are no interesting changesets, so just use the replica.
            return Ok((
                &self.connections.read_connection,
                PerfCounterType::SqlReadsReplica,
            ));
        }

        ctx.perf_counters()
            .increment_counter(PerfCounterType::SqlReadsReplica);
        let count = CountChangesets::query(
            &self.connections.read_connection,
            ctx.sql_query_telemetry(),
            &self.repo_id,
            changeset_ids.as_slice(),
        )
        .await?;

        if let Some((count,)) = count.into_iter().next() {
            if count as usize == changeset_ids.len() {
                // The replica knows all of the changesets, so use it.
                return Ok((
                    &self.connections.read_connection,
                    PerfCounterType::SqlReadsReplica,
                ));
            }
        }
        // The replica doesn't know all of the changesets, use the connection to
        // the master.
        Ok((
            &self.connections.read_master_connection,
            PerfCounterType::SqlReadsMaster,
        ))
    }

    /// Collect entries from the database into an entry set.
    async fn collect_entries<I>(
        &self,
        ctx: &CoreContext,
        connection: &Connection,
        sql_perf_counter: PerfCounterType,
        batch: MutationEntryRead<I>,
    ) -> Result<HashMap<HgChangesetId, HgMutationEntry>>
    where
        I: IntoIterator<Item = EntryRow>,
    {
        let MutationEntryRead {
            rows,
            follow_splits,
        } = batch;
        let mut entries = HashMap::new();
        let mut to_fetch_split = Vec::new();
        let mut split_counts = HashMap::new();
        for (
            successor,
            pred_count,
            p_seq,
            p_predecessor,
            split_count,
            op,
            user,
            timestamp,
            tz,
            extra,
        ) in rows
        {
            if p_seq >= pred_count {
                continue;
            }
            let entry = match entries.entry(successor) {
                hash_map::Entry::Occupied(entry) => entry.into_mut(),
                hash_map::Entry::Vacant(entry) => {
                    let successor = entry.key().clone();
                    if split_count > 0 {
                        to_fetch_split.push(successor.clone());
                        if follow_splits {
                            split_counts.insert(successor, split_count);
                        }
                    }
                    entry.insert(HgMutationEntry::new(
                        successor,
                        Vec::with_capacity(pred_count as usize),
                        Vec::with_capacity(split_count as usize),
                        op,
                        user,
                        timestamp,
                        tz,
                        serde_json::from_str(&extra)?,
                    ))
                }
            };
            entry
                .add_predecessor(p_seq, p_predecessor)
                .with_context(|| {
                    format!("Failed to collect predecessor {p_seq} for {successor}")
                })?;
        }
        if !to_fetch_split.is_empty() {
            ctx.perf_counters().increment_counter(sql_perf_counter);
            let rows = SelectSplitsBySuccessor::query(
                connection,
                ctx.sql_query_telemetry(),
                &self.repo_id,
                to_fetch_split.as_slice(),
            )
            .await?;
            for (successor, seq, split_successor) in rows {
                if follow_splits
                    && !split_counts
                        .get(&successor)
                        .is_some_and(|count| seq < *count)
                {
                    continue;
                }
                if let Some(entry) = entries.get_mut(&successor) {
                    entry.add_split(seq, split_successor).with_context(|| {
                        format!("Failed to collect split successor {seq} for {successor}")
                    })?;
                }
            }
        }
        Ok(entries)
    }

    /// Fetch all predecessor entries for the entries in the entry set.
    async fn fetch_all_predecessors(
        &self,
        ctx: &CoreContext,
        connection: &Connection,
        sql_perf_counter: PerfCounterType,
        changesets: &HashSet<HgChangesetId>,
    ) -> Result<HashMap<HgChangesetId, HgMutationEntry>> {
        let chunks = changesets
            .iter()
            .chunks(SELECT_CHAIN_CHUNK_SIZE)
            .into_iter()
            .map(|chunk| chunk.copied().collect::<Vec<_>>())
            .collect::<Vec<_>>();

        let rows = stream::iter(chunks.into_iter().map(|changesets| async move {
            ctx.perf_counters().increment_counter(sql_perf_counter);
            SelectBySuccessorChain::query(
                connection,
                ctx.sql_query_telemetry(),
                &self.repo_id,
                &self.mutation_chain_limit,
                &changesets,
            )
            .await
            .with_context(|| format!("Error fetching mutation chains for: {changesets:?}"))
        }))
        .buffered(10)
        .try_collect::<Vec<_>>()
        .await?;

        let entries = self
            .collect_entries(
                ctx,
                connection,
                sql_perf_counter,
                MutationEntryRead {
                    rows: rows.into_iter().flatten(),
                    follow_splits: false,
                },
            )
            .await?;

        Ok(entries)
    }
}

#[async_trait]
impl HgMutationStore for SqlHgMutationStore {
    fn repo_id(&self) -> RepositoryId {
        self.repo_id
    }

    async fn add_entries(
        &self,
        ctx: &CoreContext,
        new_changeset_ids: HashSet<HgChangesetId>,
        mut entries: Vec<HgMutationEntry>,
    ) -> Result<()> {
        if new_changeset_ids.is_empty() {
            // Nothing to do.
            return Ok(());
        }

        entries.retain(|entry| {
            // Filter out entries that are self-referential (these are
            // revive obsmarkers incorrectly converted to mutation entries).
            let successor = entry.successor();
            let self_referential = entry
                .predecessors()
                .any(|predecessor| predecessor == successor);
            !self_referential
        });

        // Store the new entries.
        self.store(ctx, new_changeset_ids, entries).await?;
        Ok(())
    }

    /// Get all predecessor information for the given changeset id, keyed by
    /// the successor changeset id.
    ///
    /// Returns all entries that describe the mutation history of the commits.
    /// keyed by the successor changeset ids.
    async fn all_predecessors_by_changeset(
        &self,
        ctx: &CoreContext,
        changeset_ids: HashSet<HgChangesetId>,
    ) -> Result<HashMap<HgChangesetId, Vec<HgMutationEntry>>> {
        if changeset_ids.is_empty() {
            // Nothing to fetch
            return Ok(HashMap::new());
        }

        let (connection, sql_perf_counter) = self
            .read_connection_for_changesets(ctx, &changeset_ids)
            .await?;
        let entries = self
            .fetch_all_predecessors(ctx, connection, sql_perf_counter, &changeset_ids)
            .await?;
        let changeset_count = changeset_ids.len();
        debug!(
            "Mutation store fetched {} entries for {} changesets",
            entries.len(),
            changeset_count,
        );
        ctx.perf_counters().add_to_counter(
            PerfCounterType::HgMutationStoreNumFetched,
            entries.len() as i64,
        );
        Ok(group_entries_by_successor(changeset_ids, entries))
    }
    async fn all_predecessors_following_splits(
        &self,
        ctx: &CoreContext,
        changeset_id: HgChangesetId,
    ) -> Result<Vec<HgMutationEntry>> {
        let changesets = HashSet::from([changeset_id]);
        let (connection, sql_perf_counter) = self
            .read_connection_for_changesets(ctx, &changesets)
            .await?;
        ctx.perf_counters().increment_counter(sql_perf_counter);
        let rows = SelectBySuccessorChainFollowingSplits::query(
            connection,
            ctx.sql_query_telemetry(),
            &self.repo_id,
            &self.mutation_chain_limit,
            &changeset_id,
        )
        .await
        .with_context(|| format!("Error fetching split mutation chain for: {changeset_id}"))?;
        let entries = self
            .collect_entries(
                ctx,
                connection,
                sql_perf_counter,
                MutationEntryRead {
                    rows,
                    follow_splits: true,
                },
            )
            .await?;
        ctx.perf_counters().add_to_counter(
            PerfCounterType::HgMutationStoreNumFetched,
            entries.len() as i64,
        );
        Ok(group_entries_following_splits(changeset_id, entries))
    }
}

/// Group entries into groups of predecessors of the given changeset ids.
pub(crate) fn group_entries_by_successor(
    successor_ids: HashSet<HgChangesetId>,
    all_entries: HashMap<HgChangesetId, HgMutationEntry>,
) -> HashMap<HgChangesetId, Vec<HgMutationEntry>> {
    let mut mutation_history = HashMap::new();
    for successor_id in successor_ids {
        let mut entries = Vec::new();
        let mut processed = HashSet::new();
        let mut changeset_ids = vec![successor_id];
        while let Some(changeset_id) = changeset_ids.pop() {
            // See if we have an entry for this changeset_id.
            if let Some(entry) = all_entries.get(&changeset_id).cloned() {
                // Add all of this entry's predecessors to the queue of
                // additional changesets we will need to process.  Push
                // predecessors in reverse order so that we process them in
                // forwards order.
                for predecessor_id in entry.predecessors().rev() {
                    // Only enqueue the predecessor if:
                    // 1. There is an entry for it
                    if all_entries.contains_key(predecessor_id)
                        // 2. AND we haven't already processed this predecessor
                        && !processed.contains(predecessor_id)
                        // 3. AND its not the same as the successor
                        && successor_id != *predecessor_id
                    {
                        changeset_ids.push(predecessor_id.clone());
                    }
                }
                entries.push(entry);
            }
            processed.insert(changeset_id);
        }
        mutation_history.insert(successor_id, entries);
    }
    mutation_history
}

struct MutationEntryRead<I> {
    rows: I,
    follow_splits: bool,
}

fn group_entries_following_splits(
    successor_id: HgChangesetId,
    all_entries: HashMap<HgChangesetId, HgMutationEntry>,
) -> Vec<HgMutationEntry> {
    let mut split_heads = all_entries
        .values()
        .flat_map(|entry| entry.split().map(|member| (*member, *entry.successor())))
        .into_group_map();
    for heads in split_heads.values_mut() {
        heads.sort_unstable();
    }
    let mut entries = Vec::new();
    let mut processed = HashSet::new();
    let mut changeset_ids = VecDeque::from([successor_id]);
    while let Some(changeset_id) = changeset_ids.pop_front() {
        let entry_ids = once(changeset_id).chain(
            split_heads
                .get(&changeset_id)
                .into_iter()
                .flatten()
                .copied(),
        );
        for entry_id in entry_ids {
            if !processed.insert(entry_id) {
                continue;
            }
            let Some(entry) = all_entries.get(&entry_id) else {
                continue;
            };
            changeset_ids.extend(entry.predecessors().copied());
            entries.push(entry.clone());
        }
    }
    entries
}

/// Run a select over `keys` in chunks within a transaction.
async fn query_in_chunks<'a, K, R, Fut>(
    ctx: &CoreContext,
    mut txn: Transaction,
    keys: &'a [K],
    query: impl Fn(Transaction, &'a [K]) -> Fut,
) -> Result<(Transaction, Vec<R>)>
where
    Fut: Future<Output = Result<(Transaction, Vec<R>)>>,
{
    let mut rows = Vec::new();
    for chunk in keys.chunks(SELECT_STORED_CHUNK_SIZE) {
        ctx.perf_counters()
            .increment_counter(PerfCounterType::SqlReadsMaster);
        let (next_txn, chunk_rows) = query(txn, chunk).await?;
        txn = next_txn;
        rows.extend(chunk_rows);
    }
    Ok((txn, rows))
}

/// Every row the store writes was found missing, so each must be inserted.
/// A shortfall means another writer stored some of them first, or the
/// database dropped some; failing the attempt makes the retry write the rest.
fn check_inserted(table: &str, expected: usize, inserted: u64) -> Result<()> {
    ensure!(
        inserted == expected as u64,
        "Inserted {inserted} of {expected} new rows into {table}"
    );
    Ok(())
}

mononoke_queries! {
    write AddChangesets(
        values: (
            repo_id: RepositoryId,
            changeset_id: HgChangesetId,
        )
    ) {
        insert_or_ignore,
        "{insert_or_ignore} INTO hg_mutation_changesets (
            repo_id,
            changeset_id
        ) VALUES {values}"
    }

    write AddEntries(
        values: (
            repo_id: RepositoryId,
            successor: HgChangesetId,
            pred_count: u64,
            split_count: u64,
            op: str,
            user: str,
            timestamp: i64,
            tz: i32,
            extra: str,
        )
    ) {
        insert_or_ignore,
        "{insert_or_ignore} INTO hg_mutation_info (
            repo_id,
            successor,
            pred_count,
            split_count,
            op,
            user,
            timestamp,
            tz,
            extra
        ) VALUES {values}"
    }

    write AddPreds(
        values: (
            repo_id: RepositoryId,
            successor: HgChangesetId,
            seq: u64,
            predecessor: HgChangesetId,
        )
    ) {
        insert_or_ignore,
        "{insert_or_ignore} INTO hg_mutation_preds (
            repo_id,
            successor,
            seq,
            predecessor
        ) VALUES {values}"
    }

    write AddSplits(
        values: (
            repo_id: RepositoryId,
            successor: HgChangesetId,
            seq: u64,
            split_successor: HgChangesetId,
        )
    ) {
        insert_or_ignore,
        "{insert_or_ignore} INTO hg_mutation_splits (
            repo_id,
            successor,
            seq,
            split_successor
        ) VALUES {values}"
    }

    read CountChangesets(repo_id: RepositoryId, >list cs_id: &HgChangesetId) -> (i64) {
        "SELECT
            COUNT(*)
        FROM
            hg_mutation_changesets
        WHERE repo_id = {repo_id} AND changeset_id IN {cs_id}"
    }

    read SelectStoredChangesets(repo_id: RepositoryId, >list cs_id: HgChangesetId) -> (HgChangesetId) {
        "SELECT changeset_id
        FROM hg_mutation_changesets
        WHERE repo_id = {repo_id} AND changeset_id IN {cs_id}"
    }

    read SelectStoredEntries(repo_id: RepositoryId, >list cs_id: HgChangesetId) -> (HgChangesetId) {
        "SELECT successor
        FROM hg_mutation_info
        WHERE repo_id = {repo_id} AND successor IN {cs_id}"
    }

    read SelectStoredPreds(repo_id: RepositoryId, >list cs_id: HgChangesetId) -> (HgChangesetId, u64) {
        "SELECT successor, seq
        FROM hg_mutation_preds
        WHERE repo_id = {repo_id} AND successor IN {cs_id}"
    }

    read SelectStoredSplits(repo_id: RepositoryId, >list cs_id: HgChangesetId) -> (HgChangesetId, u64) {
        "SELECT successor, seq
        FROM hg_mutation_splits
        WHERE repo_id = {repo_id} AND successor IN {cs_id}"
    }

    read SelectBySuccessor(repo_id: RepositoryId, >list cs_id: HgChangesetId) -> (
        HgChangesetId,
        u64,
        u64,
        HgChangesetId,
        u64,
        String,
        String,
        i64,
        i32,
        String
    ) {
        "SELECT
            m.successor,
            m.pred_count, p.seq, p.predecessor,
            m.split_count,
            m.op, m.user, m.timestamp, m.tz, m.extra
        FROM
            hg_mutation_info m JOIN hg_mutation_preds p
            ON m.repo_id = p.repo_id AND m.successor = p.successor
        WHERE m.repo_id = {repo_id} AND m.successor IN {cs_id}
        ORDER BY m.successor, p.seq ASC"
    }

    read SelectBySuccessorChain(repo_id: RepositoryId, mut_lim: usize, >list cs_id: HgChangesetId) -> (
        HgChangesetId,
        u64,
        u64,
        HgChangesetId,
        u64,
        String,
        String,
        i64,
        i32,
        String
    ) {
        "WITH RECURSIVE mp AS (
            SELECT
                m.successor,
                m.pred_count, p.seq, p.predecessor,
                m.split_count,
                m.op, m.user, m.timestamp, m.tz, m.extra,
                1 AS step
            FROM
                hg_mutation_info m JOIN hg_mutation_preds p
                ON m.repo_id = p.repo_id AND m.successor = p.successor
            WHERE m.repo_id = {repo_id} AND m.successor IN {cs_id}
            UNION ALL
            SELECT
                m.successor,
                m.pred_count, p.seq, p.predecessor,
                m.split_count,
                m.op, m.user, m.timestamp, m.tz, m.extra,
                mp.step + 1
            FROM
                mp INNER JOIN hg_mutation_info m
                ON m.successor = mp.predecessor
                JOIN hg_mutation_preds p
                ON m.repo_id = p.repo_id AND m.successor = p.successor
            WHERE m.repo_id = {repo_id} AND mp.step < {mut_lim}
        )
        SELECT
            mp.successor,
            mp.pred_count, mp.seq, mp.predecessor,
            mp.split_count,
            mp.op, mp.user, mp.timestamp, mp.tz, mp.extra
        FROM mp
        ORDER BY mp.successor, mp.seq ASC"
    }

    read SelectBySuccessorChainFollowingSplits(repo_id: RepositoryId, mut_lim: usize, cs_id: HgChangesetId) -> (
        HgChangesetId,
        u64,
        u64,
        HgChangesetId,
        u64,
        String,
        String,
        i64,
        i32,
        String
    ) {
        "WITH RECURSIVE mp AS (
            SELECT
                m.successor, 1 AS step
            FROM
                hg_mutation_info m
            WHERE m.repo_id = {repo_id} AND m.successor = {cs_id}
            UNION
            SELECT
                m.successor, 1 AS step
            FROM
                hg_mutation_splits s
                JOIN hg_mutation_info m
                    ON m.repo_id = s.repo_id AND m.successor = s.successor
            WHERE s.repo_id = {repo_id} AND s.split_successor = {cs_id}
                AND s.seq < m.split_count
            UNION
            SELECT
                p.predecessor AS successor, mp.step + 1
            FROM
                mp
                JOIN hg_mutation_info m
                    ON m.repo_id = {repo_id} AND m.successor = mp.successor
                JOIN hg_mutation_preds p
                    ON p.repo_id = m.repo_id AND p.successor = m.successor
            WHERE p.seq < m.pred_count AND mp.step < {mut_lim}
            UNION
            SELECT
                s.successor, mp.step + 1
            FROM
                mp
                JOIN hg_mutation_info m
                    ON m.repo_id = {repo_id} AND m.successor = mp.successor
                JOIN hg_mutation_preds p
                    ON p.repo_id = m.repo_id AND p.successor = m.successor
                JOIN hg_mutation_splits s
                    ON s.repo_id = p.repo_id AND s.split_successor = p.predecessor
                JOIN hg_mutation_info split_head
                    ON split_head.repo_id = s.repo_id AND split_head.successor = s.successor
            WHERE p.seq < m.pred_count AND s.seq < split_head.split_count
                AND mp.step < {mut_lim}
        )
        SELECT
            m.successor,
            m.pred_count, p.seq, p.predecessor,
            m.split_count,
            m.op, m.user, m.timestamp, m.tz, m.extra
        FROM
            (SELECT DISTINCT successor FROM mp) mp
            JOIN hg_mutation_info m
                ON m.repo_id = {repo_id} AND m.successor = mp.successor
            JOIN hg_mutation_preds p
                ON p.repo_id = m.repo_id AND p.successor = m.successor
        ORDER BY m.successor, p.seq ASC"
    }

    read SelectSplitsBySuccessor(repo_id: RepositoryId, >list cs_id: HgChangesetId) -> (
        HgChangesetId,
        u64,
        HgChangesetId,
    ) {
        "SELECT successor, seq, split_successor
        FROM hg_mutation_splits
        WHERE repo_id = {repo_id} AND successor IN {cs_id}
        ORDER BY successor, seq ASC"
    }
}
