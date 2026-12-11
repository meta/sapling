/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Ephemeral Store

use std::num::NonZeroU32;
use std::num::NonZeroU64;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use blobstore::BlobExpiry;
use blobstore::BlobstoreEnumerableWithExpiry;
use blobstore_expiry::ExpiryUpdateCounts;
use blobstore_expiry::ExpiryUpdateRetry;
use chrono::Duration as ChronoDuration;
use context::CoreContext;
use context::PerfCounterType;
use derivative::Derivative;
use futures::Stream;
use futures::StreamExt;
use futures::stream;
use futures_lazy_shared::LazyShared;
use governor::Quota;
use governor::RateLimiter;
use mercurial_types::HgChangesetId;
use metaconfig_types::BubbleDeletionMode;
use mononoke_types::ChangesetId;
use mononoke_types::DateTime;
use mononoke_types::RepositoryId;
use mononoke_types::Timestamp;
use sql_ext::SqlConnections;
use sql_ext::Transaction;
use sql_ext::mononoke_queries;
use sql_query_config::SqlQueryConfig;
use stats::prelude::*;

use crate::bubble::Bubble;
use crate::bubble::BubbleId;
use crate::bubble::ExpiryStatus;
use crate::error::EphemeralBlobstoreError;
use crate::expiry::BLOB_EXPIRATION_GRACE;
use crate::expiry::blob_expiry_for;
use crate::expiry::new_bubble_is_ttl_bubble;
use crate::refresh::RefreshBlobExpiryOutcome;
use crate::unlink::UnlinkRetry;

mod hg_mapping;

pub(crate) use hg_mapping::SqlBubbleHgMapping;
pub(crate) use hg_mapping::leftover_ids;

define_stats! {
    prefix = "mononoke.ephemeral_blobstore.hg_mapping";
    hg_mapping_rows_deleted: timeseries(Sum),
}

/// Outcome of extending a bubble's TTL
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExtendBubbleTtlOutcome {
    /// The bubble's TTL was extended to the new timestamp
    Extended(Timestamp),
    /// The bubble's TTL was not changed, current expiration timestamp
    NotChanged(Timestamp),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DeleteBubbleOutcome {
    pub keys_deleted: usize,
    pub keys_already_deleted: usize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DeleteBubblesPolicy {
    pub max_bubbles_per_sec: Option<NonZeroU32>,
    pub unlink_retry: Option<UnlinkRetry>,
}

/// Ephemeral Store.
#[derive(Derivative)]
#[derivative(Debug)]
struct RepoEphemeralStoreInner {
    /// The backing blobstore where blobs are stored, without any redaction
    /// or repo prefix wrappers.
    pub(crate) blobstore: Arc<dyn BlobstoreEnumerableWithExpiry>,

    #[derivative(Debug = "ignore")]
    /// Database used to manage the ephemeral store.
    pub(crate) connections: SqlConnections,

    /// Initial value of the lifespan for bubbles in this store, i.e. the
    /// amount of time they last from the call to create.
    pub(crate) initial_bubble_lifespan: ChronoDuration,

    /// Grace period after bubbles expire during which requests which have
    /// already opened a bubble can continue to access them.  The bubble
    /// contents will not be deleted until after the grace period.
    pub(crate) bubble_expiration_grace: ChronoDuration,

    pub(crate) blob_expiration_grace: ChronoDuration,

    /// The mode of deletion to be used when cleaning up expired bubbles.
    /// The value determines if the bubbles need to be simply marked as
    /// expired or actually deleted from the physical store.
    pub(crate) bubble_deletion_mode: BubbleDeletionMode,
}

/// Ephemeral Store
#[facet::facet]
#[derive(Debug, Clone)]
pub struct RepoEphemeralStore {
    /// Repo this belongs to
    repo_id: RepositoryId,
    inner: Option<Arc<RepoEphemeralStoreInner>>,
}

mononoke_queries! {
    write CreateBubble(
        created_at: Timestamp,
        expires_at: Timestamp,
        owner_identity: Option<&str>,
        is_ttl_bubble: bool,
    ) {
        none,
        "INSERT INTO ephemeral_bubbles (created_at, expires_at, owner_identity, is_ttl_bubble)
         VALUES ({created_at}, {expires_at}, {owner_identity}, {is_ttl_bubble})"
    }

    write AddBubbleLabels(
        values: (
            bubble_id: BubbleId,
            label: str,
    )) {
        insert_or_ignore,
        "{insert_or_ignore} INTO ephemeral_bubble_labels (bubble_id, label)
        VALUES {values}"
    }

    write DeleteBubbleLabels(
        id: BubbleId,
        >list labels: &str
    ) {
        none,
        "DELETE FROM ephemeral_bubble_labels WHERE
        bubble_id = {id} AND label IN {labels}"
    }

    write DeleteBubbleLabelsById(
        id: BubbleId,
    ) {
        none,
        "DELETE FROM ephemeral_bubble_labels WHERE
        bubble_id = {id}"
    }

    read SelectBubbleById(
        id: BubbleId,
    ) -> (Timestamp, ExpiryStatus, Option<String>, bool) {
        "SELECT expires_at, expired, owner_identity, is_ttl_bubble FROM ephemeral_bubbles
         WHERE id = {id}"
    }

    read SelectBubbleLabelsById(
        id: BubbleId,
    ) -> (String, ) {
        "SELECT label FROM ephemeral_bubble_labels
        WHERE bubble_id = {id}"
    }

    read SelectBubbleFromChangeset(
        repo_id: RepositoryId,
        cs_id: ChangesetId,
    ) -> (BubbleId,) {
        "SELECT M.bubble_id
        FROM ephemeral_bubble_changeset_mapping M
        JOIN ephemeral_bubbles B ON B.id = M.bubble_id
        WHERE M.repo_id = {repo_id} AND M.cs_id = {cs_id}
        ORDER BY
            B.expired ASC,
            EXISTS (SELECT 1 FROM ephemeral_bubble_labels L WHERE L.bubble_id = B.id) DESC,
            B.expires_at DESC,
            B.id DESC
        LIMIT 1"
    }

    read SelectBubblesFromChangeset(
        repo_id: RepositoryId,
        cs_id: ChangesetId,
    ) -> (BubbleId,) {
        "SELECT bubble_id
        FROM ephemeral_bubble_changeset_mapping
        WHERE repo_id = {repo_id} AND cs_id = {cs_id}"
    }

    cacheable read SelectBubbleByIdMaybeStale(
         id: BubbleId,
    ) -> (Timestamp, ExpiryStatus, Option<String>, bool) {
         "SELECT expires_at, expired, owner_identity, is_ttl_bubble FROM ephemeral_bubbles
         WHERE id={id}"
    }

    read SelectChangesetFromBubble(
        id: BubbleId,
    ) -> (ChangesetId,) {
        "SELECT cs_id
        FROM ephemeral_bubble_changeset_mapping
        WHERE bubble_id = {id}"
    }

    read SelectBubblesWithExpiry(
        expires_at: Timestamp,
        limit: u32,
    ) -> (BubbleId,) {
        "SELECT B.id
        FROM ephemeral_bubbles B
        WHERE B.expires_at < {expires_at} AND B.is_ttl_bubble = 0
        AND NOT EXISTS (SELECT id from ephemeral_bubble_labels L WHERE B.id = L.bubble_id LIMIT 1)
        LIMIT {limit}"
    }

    read SelectBubblesWithExpiryAndStatus(
        expires_at: Timestamp,
        limit: u32,
        expiry_status: ExpiryStatus,
    ) -> (BubbleId,) {
        "SELECT B.id
        FROM ephemeral_bubbles B
        WHERE B.expires_at < {expires_at} AND B.expired = {expiry_status} AND B.is_ttl_bubble = 0
        AND NOT EXISTS (SELECT id FROM ephemeral_bubble_labels L WHERE B.id = L.bubble_id LIMIT 1)
        LIMIT {limit}"
    }

    read SelectBlobRefreshRequests(
        requested_from: Timestamp,
        requested_before: Timestamp,
        after_id: u64,
        limit: u32,
    ) -> (BubbleId, Timestamp) {
        "SELECT id, blob_refresh_requested_at
        FROM ephemeral_bubbles
        WHERE blob_refresh_requested_at >= {requested_from}
        AND blob_refresh_requested_at < {requested_before}
        AND (blob_refresh_requested_at > {requested_from} OR id > {after_id})
        ORDER BY blob_refresh_requested_at, id
        LIMIT {limit}"
    }

    read SelectBlobRefreshRequestedAt(
        id: BubbleId,
    ) -> (Option<Timestamp>,) {
        "SELECT blob_refresh_requested_at FROM ephemeral_bubbles
        WHERE id = {id}"
    }

    write ClearBlobRefreshRequest(
        id: BubbleId,
        requested_at: Timestamp,
    ) {
        none,
        "UPDATE ephemeral_bubbles
        SET blob_refresh_requested_at = NULL
        WHERE id = {id} AND blob_refresh_requested_at = {requested_at}"
    }

    write UpdateExpired(
        expired: ExpiryStatus,
        id: BubbleId
    ) {
        none,
        "UPDATE ephemeral_bubbles
        SET expired={expired}
        WHERE id={id}"
    }

    write UpdateBubbleExpiration(
        expires_at: Timestamp,
        id: BubbleId
    ) {
        none,
        "UPDATE ephemeral_bubbles
        SET expires_at={expires_at}
        WHERE id={id} AND expired = 0"
    }

    write UpdateBubbleExpirationAndRequestBlobRefresh(
        expires_at: Timestamp,
        requested_at: Timestamp,
        id: BubbleId
    ) {
        none,
        "UPDATE ephemeral_bubbles
        SET expires_at={expires_at}, blob_refresh_requested_at={requested_at}
        WHERE id={id} AND expired = 0"
    }

    write RequestBlobRefresh(
        requested_at: Timestamp,
        id: BubbleId
    ) {
        none,
        "UPDATE ephemeral_bubbles
        SET blob_refresh_requested_at={requested_at}
        WHERE id={id} AND expired = 0"
    }

    write DeleteBubble(
        id: BubbleId,
    ) {
        none,
        "DELETE
        FROM ephemeral_bubbles
        WHERE id={id} AND expired"
    }

    write DeleteBubbleChangesetMapping(
        id: BubbleId,
    ) {
        none,
        "DELETE
        FROM ephemeral_bubble_changeset_mapping
        WHERE bubble_id IN (SELECT id FROM ephemeral_bubbles WHERE id = {id} AND expired)"
    }

    write DeleteBubbleChangesetParents(
        id: BubbleId,
    ) {
        none,
        "DELETE
        FROM ephemeral_bubble_changeset_parents
        WHERE bubble_id IN (SELECT id FROM ephemeral_bubbles WHERE id = {id} AND expired)"
    }

    write DeleteBubbleHgMapping(
        id: BubbleId,
    ) {
        none,
        "DELETE
        FROM ephemeral_bubble_hg_mapping
        WHERE bubble_id IN (SELECT id FROM ephemeral_bubbles WHERE id = {id} AND expired)"
    }

    write DeleteExpiredBubbleLabels(
        id: BubbleId,
    ) {
        none,
        "DELETE
        FROM ephemeral_bubble_labels
        WHERE bubble_id IN (SELECT id FROM ephemeral_bubbles WHERE id = {id} AND expired)"
    }
}

// Approximating a big duration to max chrono duration (~10^11 years) is good enough
fn to_chrono(duration: Duration) -> ChronoDuration {
    ChronoDuration::from_std(duration).unwrap_or(ChronoDuration::MAX)
}

async fn request_blob_refresh_in_transaction(
    txn: Transaction,
    bubble_id: BubbleId,
    request_blob_refresh: bool,
) -> Result<Transaction> {
    if !request_blob_refresh {
        return Ok(txn);
    }
    let (txn, _res) =
        RequestBlobRefresh::query_with_transaction(txn, &Timestamp::now(), &bubble_id).await?;
    Ok(txn)
}

impl RepoEphemeralStoreInner {
    async fn create_bubble(
        &self,
        ctx: &CoreContext,
        custom_duration: Option<Duration>,
        labels: Vec<String>,
    ) -> Result<Bubble> {
        let created_at = DateTime::now();
        let duration = match custom_duration {
            None => self.initial_bubble_lifespan,
            Some(duration) => to_chrono(duration),
        };
        let expires_at = created_at + duration;
        let is_ttl_bubble = new_bubble_is_ttl_bubble(ctx.metadata().unix_name());

        let txn = self
            .connections
            .write_connection
            .start_transaction(ctx.sql_query_telemetry())
            .await?;
        let (txn, res) = CreateBubble::query_with_transaction(
            txn,
            &Timestamp::from(created_at),
            &Timestamp::from(expires_at),
            &None,
            &is_ttl_bubble,
        )
        .await?;

        match res.last_insert_id() {
            Some(id) if res.affected_rows() == 1 => {
                let bubble_id = BubbleId::new(
                    std::num::NonZeroU64::new(id)
                        .ok_or(EphemeralBlobstoreError::CreateBubbleFailed)?,
                );
                if !labels.is_empty() {
                    let bubble_labels = labels
                        .iter()
                        .map(|label| (&bubble_id, label as &str))
                        .collect::<Vec<_>>();
                    let (txn, _res) =
                        AddBubbleLabels::query_with_transaction(txn, bubble_labels.as_slice())
                            .await?;
                    txn.commit().await?;
                } else {
                    txn.commit().await?;
                };
                ctx.perf_counters()
                    .increment_counter(PerfCounterType::SqlWrites);

                Ok(Bubble::new(
                    bubble_id,
                    expires_at + self.bubble_expiration_grace,
                    expires_at + self.blob_expiration_grace,
                    self.blobstore.clone(),
                    self.connections.clone(),
                    ExpiryStatus::Active,
                    is_ttl_bubble,
                    LazyShared::new_ready(Ok(labels)),
                ))
            }
            _ => Err(EphemeralBlobstoreError::CreateBubbleFailed.into()),
        }
    }

    /// Add labels to an existing bubble
    async fn add_bubble_labels(
        &self,
        ctx: &CoreContext,
        bubble_id: BubbleId,
        labels: Vec<String>,
    ) -> Result<()> {
        // Open the bubble to validate if the bubble exists and has not expired.
        let bubble = self.open_bubble(ctx, bubble_id).await?;
        let request_blob_refresh = self
            .blob_refresh_needed_on_label_change(ctx, &bubble, |current| {
                labels.iter().any(|label| !current.contains(label))
            })
            .await?;
        let bubble_labels = labels
            .iter()
            .map(|label| (&bubble_id, label.as_str()))
            .collect::<Vec<_>>();
        // The bubble exists, add labels to it.
        ctx.perf_counters()
            .increment_counter(PerfCounterType::SqlWrites);
        let txn = self
            .connections
            .write_connection
            .start_transaction(ctx.sql_query_telemetry())
            .await?;
        let (txn, _res) =
            AddBubbleLabels::query_with_transaction(txn, bubble_labels.as_slice()).await?;
        request_blob_refresh_in_transaction(txn, bubble_id, request_blob_refresh)
            .await?
            .commit()
            .await?;
        Ok(())
    }

    /// Remove labels associated with an existing bubble
    async fn remove_bubble_labels(
        &self,
        ctx: &CoreContext,
        bubble_id: BubbleId,
        labels: Vec<String>,
    ) -> Result<()> {
        // Open the bubble to validate if the bubble exists and has not expired.
        let bubble = self.open_bubble(ctx, bubble_id).await?;
        let request_blob_refresh = self
            .blob_refresh_needed_on_label_change(ctx, &bubble, |current| {
                if labels.is_empty() {
                    !current.is_empty()
                } else {
                    labels.iter().any(|label| current.contains(label))
                }
            })
            .await?;
        let labels = labels
            .iter()
            .map(|label| label.as_str())
            .collect::<Vec<_>>();
        let txn = self
            .connections
            .write_connection
            .start_transaction(ctx.sql_query_telemetry())
            .await?;
        // The bubble exists, remove labels from it.
        let txn = if labels.is_empty() {
            // No input labels were provided. In this case remove_labels should remove all
            // labels associated with the bubble.
            ctx.perf_counters()
                .increment_counter(PerfCounterType::SqlWrites);
            DeleteBubbleLabelsById::query_with_transaction(txn, &bubble.bubble_id())
                .await?
                .0
        } else {
            // Specific labels were provided as input. Only remove those labels.
            ctx.perf_counters()
                .increment_counter(PerfCounterType::SqlWrites);
            DeleteBubbleLabels::query_with_transaction(txn, &bubble.bubble_id(), labels.as_slice())
                .await?
                .0
        };
        request_blob_refresh_in_transaction(txn, bubble_id, request_blob_refresh)
            .await?
            .commit()
            .await?;
        Ok(())
    }

    /// Given a changeset ID, fetch the corresponding Bubble ID. If the
    /// changeset is in more than one bubble, the bubble that stays alive the
    /// longest is returned: bubbles not marked as expired first, then bubbles
    /// with labels (which do not expire by time), then the latest expiry
    /// time, then the highest bubble ID.
    async fn bubble_from_changeset(
        &self,
        ctx: &CoreContext,
        repo_id: &RepositoryId,
        cs_id: &ChangesetId,
    ) -> Result<Option<BubbleId>> {
        ctx.perf_counters()
            .increment_counter(PerfCounterType::SqlReadsReplica);
        let mut rows = SelectBubbleFromChangeset::query(
            &self.connections.read_connection,
            ctx.sql_query_telemetry(),
            repo_id,
            cs_id,
        )
        .await?;
        if rows.is_empty() {
            // The snapshot may have been written so recently that the replica
            // has not caught up yet.
            ctx.perf_counters()
                .increment_counter(PerfCounterType::SqlReadsMaster);
            rows = SelectBubbleFromChangeset::query(
                &self.connections.read_master_connection,
                ctx.sql_query_telemetry(),
                repo_id,
                cs_id,
            )
            .await?;
        }
        Ok(rows.into_iter().next().map(|b| b.0))
    }

    /// Given a changeset ID, fetch every bubble that contains it, in no
    /// particular order. Reads from the master, so that a caller that acts on
    /// the result, like a deletion, does not miss bubbles that have not yet
    /// replicated.
    async fn bubbles_from_changeset(
        &self,
        ctx: &CoreContext,
        repo_id: &RepositoryId,
        cs_id: &ChangesetId,
    ) -> Result<Vec<BubbleId>> {
        ctx.perf_counters()
            .increment_counter(PerfCounterType::SqlReadsMaster);
        let rows = SelectBubblesFromChangeset::query(
            &self.connections.read_master_connection,
            ctx.sql_query_telemetry(),
            repo_id,
            cs_id,
        )
        .await?;
        Ok(rows.into_iter().map(|b| b.0).collect())
    }

    async fn bubble_from_hg_changeset(
        &self,
        ctx: &CoreContext,
        repo_id: RepositoryId,
        hg_cs_id: HgChangesetId,
    ) -> Result<Option<BubbleId>> {
        let expires_after = Timestamp::from(DateTime::now() - self.bubble_expiration_grace);
        SqlBubbleHgMapping::new(self.connections.clone(), repo_id)
            .live_bubble_for_hg(ctx, hg_cs_id, expires_after)
            .await
    }

    /// Given a Bubble ID, fetch labels corresponding to that bubble.
    async fn labels_from_bubble(
        &self,
        ctx: &CoreContext,
        bubble_id: &BubbleId,
    ) -> Result<Vec<String>> {
        ctx.perf_counters()
            .increment_counter(PerfCounterType::SqlReadsReplica);
        let rows = SelectBubbleLabelsById::query(
            &self.connections.read_connection,
            ctx.sql_query_telemetry(),
            bubble_id,
        )
        .await?;
        Ok(rows.into_iter().map(|l| l.0).collect::<Vec<_>>())
    }

    /// Fetch every changeset in the bubble. Reads from the master, so that
    /// a caller that reports what a deletion of the bubble removes sees
    /// changesets that have not yet replicated.
    async fn changesets_from_bubble(
        &self,
        ctx: &CoreContext,
        bubble_id: &BubbleId,
    ) -> Result<Vec<ChangesetId>> {
        ctx.perf_counters()
            .increment_counter(PerfCounterType::SqlReadsMaster);
        let rows = SelectChangesetFromBubble::query(
            &self.connections.read_master_connection,
            ctx.sql_query_telemetry(),
            bubble_id,
        )
        .await?;
        Ok(rows.into_iter().map(|b| b.0).collect::<Vec<_>>())
    }

    /// Gets the vector of bubbles that are past their expiry period
    /// by at least a duration of expiry_offset + bubble_expiration_grace
    async fn get_expired_bubbles(
        &self,
        ctx: &CoreContext,
        expiry_offset: Duration,
        max_bubbles: u32,
    ) -> Result<Vec<BubbleId>> {
        let expiry_cutoff = DateTime::now() - to_chrono(expiry_offset);
        let rows = match self.bubble_deletion_mode {
            // If deletion mode is MarkOnly, we want to fetch only those
            // bubbles that are past expiry period but NOT marked as
            // expired yet (i.e. are active)
            BubbleDeletionMode::MarkOnly => {
                ctx.perf_counters()
                    .increment_counter(PerfCounterType::SqlWrites);
                SelectBubblesWithExpiryAndStatus::query(
                    &self.connections.write_connection,
                    ctx.sql_query_telemetry(),
                    &Timestamp::from(expiry_cutoff - self.bubble_expiration_grace),
                    &max_bubbles,
                    &ExpiryStatus::Active,
                )
                .await?
            }
            // If hard delete is required, we want to fetch bubbles regardless
            // of their expiry status as long as they are past expiry date.
            _ => {
                ctx.perf_counters()
                    .increment_counter(PerfCounterType::SqlWrites);
                SelectBubblesWithExpiry::query(
                    &self.connections.write_connection,
                    ctx.sql_query_telemetry(),
                    &Timestamp::from(expiry_cutoff - self.bubble_expiration_grace),
                    &max_bubbles,
                )
                .await?
            }
        };
        Ok(rows.into_iter().map(|b| b.0).collect::<Vec<_>>())
    }

    async fn bubbles_with_blob_refresh_requested(
        &self,
        ctx: &CoreContext,
        start: Timestamp,
        end: Timestamp,
        page_size: NonZeroU32,
    ) -> Result<Vec<BubbleId>> {
        let mut bubble_ids = Vec::new();
        let mut requested_from = start;
        let mut after_id = 0;
        loop {
            ctx.perf_counters()
                .increment_counter(PerfCounterType::SqlReadsReplica);
            let rows = SelectBlobRefreshRequests::query(
                &self.connections.read_connection,
                ctx.sql_query_telemetry(),
                &requested_from,
                &end,
                &after_id,
                &page_size.get(),
            )
            .await?;
            let is_last_page = rows.len() < usize::try_from(page_size.get())?;
            let Some(&(last_id, last_requested_at)) = rows.last() else {
                return Ok(bubble_ids);
            };
            bubble_ids.extend(rows.into_iter().map(|(bubble_id, _)| bubble_id));
            if is_last_page {
                return Ok(bubble_ids);
            }
            requested_from = last_requested_at;
            after_id = NonZeroU64::from(last_id).get();
        }
    }

    async fn keys_in_bubble(
        &self,
        ctx: &CoreContext,
        bubble_id: BubbleId,
        start_from: Option<String>,
        max: u32,
    ) -> Result<Vec<String>> {
        let bubble = self.open_bubble_raw(ctx, bubble_id, false).await?;
        bubble.keys_in_bubble(ctx, start_from, max).await
    }

    /// Method responsible for deleting the bubble and all the data contained within.
    /// Returns the number of blobs deleted from the bubble and the number of blobs
    /// that were already deleted.
    async fn delete_bubble(
        &self,
        ctx: &CoreContext,
        bubble_id: BubbleId,
        unlink_retry: Option<UnlinkRetry>,
    ) -> Result<DeleteBubbleOutcome> {
        // Step 0: Validate if bubble deletion is enabled.
        if let BubbleDeletionMode::Disabled = self.bubble_deletion_mode {
            return Err(EphemeralBlobstoreError::DeleteBubbleDisabled.into());
        }
        // Step 1: Mark the bubble as expired in the backing SQL Store.
        ctx.perf_counters()
            .increment_counter(PerfCounterType::SqlWrites);
        UpdateExpired::query(
            &self.connections.write_connection,
            ctx.sql_query_telemetry(),
            &ExpiryStatus::Expired,
            &bubble_id,
        )
        .await?;
        // If only marking is required, exit now.
        if let BubbleDeletionMode::MarkOnly = self.bubble_deletion_mode {
            return Ok(DeleteBubbleOutcome::default()); // Since 0 blob items were unlinked/removed.
        }
        // Step 2: Delete the blob content within the expired bubble.
        let bubble = self.open_bubble_raw(ctx, bubble_id, false).await?;
        let outcome = bubble.delete_blobs_in_bubble(ctx, unlink_retry).await?;

        // Step 3: Delete the metadata associated with the bubble from
        // the backing SQL store.
        ctx.perf_counters()
            .increment_counter(PerfCounterType::SqlWrites);
        DeleteBubbleChangesetMapping::query(
            &self.connections.write_connection,
            ctx.sql_query_telemetry(),
            &bubble_id,
        )
        .await?;
        ctx.perf_counters()
            .increment_counter(PerfCounterType::SqlWrites);
        DeleteBubbleChangesetParents::query(
            &self.connections.write_connection,
            ctx.sql_query_telemetry(),
            &bubble_id,
        )
        .await?;
        ctx.perf_counters()
            .increment_counter(PerfCounterType::SqlWrites);
        let hg_mapping_rows = DeleteBubbleHgMapping::query(
            &self.connections.write_connection,
            ctx.sql_query_telemetry(),
            &bubble_id,
        )
        .await?
        .affected_rows();
        STATS::hg_mapping_rows_deleted.add_value(hg_mapping_rows as i64);
        // When invoked through processes, this will always be a no-op. This is useful for
        // manually deleting a bubble regardless of its expiry status.
        ctx.perf_counters()
            .increment_counter(PerfCounterType::SqlWrites);
        DeleteExpiredBubbleLabels::query(
            &self.connections.write_connection,
            ctx.sql_query_telemetry(),
            &bubble_id,
        )
        .await?;

        // Step 4: Delete the bubble itself from the backing SQL store.
        ctx.perf_counters()
            .increment_counter(PerfCounterType::SqlWrites);
        DeleteBubble::query(
            &self.connections.write_connection,
            ctx.sql_query_telemetry(),
            &bubble_id,
        )
        .await?;
        Ok(outcome)
    }

    async fn open_bubble_raw(
        &self,
        ctx: &CoreContext,
        bubble_id: BubbleId,
        fail_on_expired: bool,
    ) -> Result<Bubble> {
        ctx.perf_counters()
            .increment_counter(PerfCounterType::SqlReadsReplica);
        let mut bubble_rows = SelectBubbleById::query(
            &self.connections.read_connection,
            ctx.sql_query_telemetry(),
            &bubble_id,
        )
        .await?;
        let found_on_replica = !bubble_rows.is_empty();

        if bubble_rows.is_empty() {
            // Perhaps the bubble hasn't showed up yet due to replication lag.
            // Let's retry on master just in case.
            ctx.perf_counters()
                .increment_counter(PerfCounterType::SqlReadsMaster);
            bubble_rows = SelectBubbleById::query(
                &self.connections.read_master_connection,
                ctx.sql_query_telemetry(),
                &bubble_id,
            )
            .await?;
            if bubble_rows.is_empty() {
                // S391328: Still no bubble.  Let's wait a short while and try
                // again.
                tokio::time::sleep(Duration::from_millis(500)).await;
                ctx.perf_counters()
                    .increment_counter(PerfCounterType::SqlReadsMaster);
                bubble_rows = SelectBubbleById::query(
                    &self.connections.read_master_connection,
                    ctx.sql_query_telemetry(),
                    &bubble_id,
                )
                .await?;
                if bubble_rows.is_empty() {
                    return Err(EphemeralBlobstoreError::NoSuchBubble(bubble_id).into());
                }
                let mut scuba = ctx.scuba().clone();
                ctx.perf_counters().insert_perf_counters(&mut scuba);
                scuba.log_with_msg("Bubble appeared after short wait", None);
            }
        }
        let (labels_connection, labels_reads) = if found_on_replica {
            (
                self.connections.read_connection.clone(),
                PerfCounterType::SqlReadsReplica,
            )
        } else {
            (
                self.connections.read_master_connection.clone(),
                PerfCounterType::SqlReadsMaster,
            )
        };
        let labels_future = {
            let ctx = ctx.clone();
            let bubble_id = bubble_id.clone();
            async move {
                ctx.perf_counters().increment_counter(labels_reads);
                let label_rows = SelectBubbleLabelsById::query(
                    &labels_connection,
                    ctx.sql_query_telemetry(),
                    &bubble_id,
                )
                .await
                .map_err(|_| EphemeralBlobstoreError::FetchBubbleLabelsFailed(bubble_id))?;
                let labels = label_rows.into_iter().map(|l| l.0).collect::<Vec<_>>();
                Ok(labels)
            }
        };
        let labels_lazy = LazyShared::new_future(labels_future);
        // TODO(mbthomas): check owner_identity
        let (expires_at, expiry_status, ref _owner_identity, is_ttl_bubble) = bubble_rows[0];
        let db_expires_at: DateTime = expires_at.into();
        let expires_at = db_expires_at + self.bubble_expiration_grace;
        let now = DateTime::now();

        // Check if the bubble has expired based on both the expiry_status and the actual expiration time
        if fail_on_expired {
            // If the bubble is marked as expired, it's definitely expired
            if expiry_status == ExpiryStatus::Expired {
                return Err(EphemeralBlobstoreError::NoSuchBubble(bubble_id).into());
            }

            // Even if not marked as expired, check if it has actually expired based on time
            // Note: expires_at from the database is the original expiration time without grace period
            // Only allow access if the bubble has labels (which would keep it alive past expiry)
            if now > expires_at {
                // Check if the bubble has labels that would keep it alive
                let labels = labels_lazy
                    .get_or_init(|| async { Ok(Vec::new()) })
                    .await
                    .map_err(|_| EphemeralBlobstoreError::NoSuchBubble(bubble_id))?;
                if labels.is_empty() {
                    return Err(EphemeralBlobstoreError::NoSuchBubble(bubble_id).into());
                }
            }
        }

        Ok(Bubble::new(
            bubble_id,
            expires_at,
            db_expires_at + self.blob_expiration_grace,
            self.blobstore.clone(),
            self.connections.clone(),
            expiry_status,
            is_ttl_bubble,
            labels_lazy,
        ))
    }

    async fn open_bubble(&self, ctx: &CoreContext, bubble_id: BubbleId) -> Result<Bubble> {
        self.open_bubble_raw(ctx, bubble_id, true).await
    }

    /// Extends the TTL of an ephemeral bubble.
    /// The lifetime remains unchanged if the specified duration is shorter than the current remaining lifetime.
    /// If no duration is provided, the lifetime resets to the greater of the default lifetime or the remaining lifetime.
    /// Returns an error if the bubble has expired.
    async fn extend_bubble_ttl(
        &self,
        ctx: &CoreContext,
        bubble_id: BubbleId,
        custom_duration: Option<Duration>,
    ) -> Result<ExtendBubbleTtlOutcome> {
        // First, get the current bubble information to check its current expiration
        // This will fail if the bubble has expired, which is the desired behavior
        let bubble = self.open_bubble_raw(ctx, bubble_id, true).await?;
        let current_expires_at = bubble.expires_at();

        // Note: We need to subtract the grace period because the database stores the original expiration time
        // without grace period, but bubble.expires_at() includes the grace period
        let db_current_expires_at = current_expires_at - self.bubble_expiration_grace;

        // Calculate the new expiration time
        let now = DateTime::now();
        let new_db_expires_at = match custom_duration {
            None => {
                // No duration provided: reset to the greater of default lifetime or remaining lifetime
                let default_expires_at = now + self.initial_bubble_lifespan;
                default_expires_at.max(db_current_expires_at)
            }
            Some(duration) => {
                // Only extend if the requested duration is longer than the current remaining lifetime
                let requested_expires_at = now + to_chrono(duration);
                // Only extend if the new expiration is later than the current one
                if requested_expires_at > db_current_expires_at {
                    requested_expires_at
                } else {
                    // Don't change the expiration if the requested duration is shorter
                    db_current_expires_at
                }
            }
        };

        // Only perform the database update if the new expiration time is different from the current one
        if new_db_expires_at != db_current_expires_at {
            let request_blob_refresh = self.blob_refresh_needed_on_extend(ctx, &bubble).await?;
            // This query will only update active bubbles (expired = 0)
            ctx.perf_counters()
                .increment_counter(PerfCounterType::SqlWrites);
            let result = if request_blob_refresh {
                UpdateBubbleExpirationAndRequestBlobRefresh::query(
                    &self.connections.write_connection,
                    ctx.sql_query_telemetry(),
                    &Timestamp::from(new_db_expires_at),
                    &Timestamp::from(now),
                    &bubble_id,
                )
                .await?
            } else {
                UpdateBubbleExpiration::query(
                    &self.connections.write_connection,
                    ctx.sql_query_telemetry(),
                    &Timestamp::from(new_db_expires_at),
                    &bubble_id,
                )
                .await?
            };

            // Check if any rows were actually updated
            if result.affected_rows() == 0 {
                // No rows were updated, which means the bubble was already expired/deleted
                return Err(EphemeralBlobstoreError::NoSuchBubble(bubble_id).into());
            }

            // TTL was extended
            Ok(ExtendBubbleTtlOutcome::Extended(Timestamp::from(
                new_db_expires_at,
            )))
        } else {
            // TTL was not changed
            Ok(ExtendBubbleTtlOutcome::NotChanged(Timestamp::from(
                db_current_expires_at,
            )))
        }
    }

    async fn blob_refresh_needed_on_extend(
        &self,
        ctx: &CoreContext,
        bubble: &Bubble,
    ) -> Result<bool> {
        if !bubble.blob_ttl_enabled() {
            return Ok(false);
        }
        Ok(self
            .read_bubble_labels_from_master(ctx, bubble.bubble_id())
            .await?
            .is_empty())
    }

    async fn blob_refresh_needed_on_label_change(
        &self,
        ctx: &CoreContext,
        bubble: &Bubble,
        changes_labels: impl FnOnce(&[String]) -> bool,
    ) -> Result<bool> {
        if !bubble.blob_ttl_enabled() {
            return Ok(false);
        }
        let current_labels = self
            .read_bubble_labels_from_master(ctx, bubble.bubble_id())
            .await?;
        Ok(changes_labels(&current_labels))
    }

    async fn read_bubble_labels_from_master(
        &self,
        ctx: &CoreContext,
        bubble_id: BubbleId,
    ) -> Result<Vec<String>> {
        ctx.perf_counters()
            .increment_counter(PerfCounterType::SqlReadsMaster);
        Ok(SelectBubbleLabelsById::query(
            &self.connections.read_master_connection,
            ctx.sql_query_telemetry(),
            &bubble_id,
        )
        .await?
        .into_iter()
        .map(|l| l.0)
        .collect())
    }

    async fn open_bubble_from_master(
        &self,
        ctx: &CoreContext,
        bubble_id: BubbleId,
    ) -> Result<Option<Bubble>> {
        ctx.perf_counters()
            .increment_counter(PerfCounterType::SqlReadsMaster);
        let bubble_rows = SelectBubbleById::query(
            &self.connections.read_master_connection,
            ctx.sql_query_telemetry(),
            &bubble_id,
        )
        .await?;
        let Some((db_expires_at, expiry_status, _owner_identity, is_ttl_bubble)) =
            bubble_rows.into_iter().next()
        else {
            return Ok(None);
        };
        let labels = self.read_bubble_labels_from_master(ctx, bubble_id).await?;
        Ok(Some(Bubble::new(
            bubble_id,
            DateTime::from(db_expires_at) + self.bubble_expiration_grace,
            DateTime::from(db_expires_at) + self.blob_expiration_grace,
            self.blobstore.clone(),
            self.connections.clone(),
            expiry_status,
            is_ttl_bubble,
            LazyShared::new_ready(Ok(labels)),
        )))
    }

    async fn refresh_blob_expiry(
        &self,
        ctx: &CoreContext,
        bubble_id: BubbleId,
        concurrency: NonZeroUsize,
        retry_policy: ExpiryUpdateRetry,
    ) -> Result<RefreshBlobExpiryOutcome> {
        let expire_now = BlobExpiry::AtUnixSeconds(DateTime::now().timestamp_secs());

        let Some(bubble) = self.open_bubble_from_master(ctx, bubble_id).await? else {
            let leftovers = Bubble::new(
                bubble_id,
                DateTime::now(),
                DateTime::now(),
                self.blobstore.clone(),
                self.connections.clone(),
                ExpiryStatus::Expired,
                false,
                LazyShared::new_ready(Ok(Vec::new())),
            );
            let ExpiryUpdateCounts {
                keys_updated,
                keys_absent,
            } = leftovers
                .set_expiry_of_all_keys(ctx, expire_now, concurrency, retry_policy)
                .await?;
            return Ok(RefreshBlobExpiryOutcome::BubbleMissing {
                keys_updated,
                keys_absent,
            });
        };
        if !bubble.blob_ttl_enabled() {
            return Ok(RefreshBlobExpiryOutcome::TtlDisabled);
        }
        if bubble.expired() == ExpiryStatus::Expired {
            let ExpiryUpdateCounts {
                keys_updated,
                keys_absent,
            } = bubble
                .set_expiry_of_all_keys(ctx, expire_now, concurrency, retry_policy)
                .await?;
            return Ok(RefreshBlobExpiryOutcome::BubbleExpired {
                keys_updated,
                keys_absent,
            });
        }

        let expiry = blob_expiry_for(bubble.blob_expires_at(), !bubble.labels().await?.is_empty());
        let ExpiryUpdateCounts {
            keys_updated,
            keys_absent,
        } = bubble
            .set_expiry_of_all_keys(ctx, expiry, concurrency, retry_policy)
            .await?;
        Ok(RefreshBlobExpiryOutcome::Refreshed {
            expiry,
            keys_updated,
            keys_absent,
        })
    }

    async fn refresh_requested_blob_expiry(
        &self,
        ctx: &CoreContext,
        bubble_id: BubbleId,
        concurrency: NonZeroUsize,
        retry_policy: ExpiryUpdateRetry,
    ) -> Result<Option<RefreshBlobExpiryOutcome>> {
        ctx.perf_counters()
            .increment_counter(PerfCounterType::SqlReadsMaster);
        let rows = SelectBlobRefreshRequestedAt::query(
            &self.connections.read_master_connection,
            ctx.sql_query_telemetry(),
            &bubble_id,
        )
        .await?;
        let Some((Some(requested_at),)) = rows.into_iter().next() else {
            return Ok(None);
        };
        let outcome = self
            .refresh_blob_expiry(ctx, bubble_id, concurrency, retry_policy)
            .await?;
        self.clear_blob_refresh_request(ctx, bubble_id, requested_at)
            .await?;
        Ok(Some(outcome))
    }

    async fn clear_blob_refresh_request(
        &self,
        ctx: &CoreContext,
        bubble_id: BubbleId,
        requested_at: Timestamp,
    ) -> Result<()> {
        ctx.perf_counters()
            .increment_counter(PerfCounterType::SqlWrites);
        ClearBlobRefreshRequest::query(
            &self.connections.write_connection,
            ctx.sql_query_telemetry(),
            &bubble_id,
            &requested_at,
        )
        .await?;
        Ok(())
    }
}

impl RepoEphemeralStore {
    pub(crate) fn new(
        repo_id: RepositoryId,
        connections: SqlConnections,
        blobstore: Arc<dyn BlobstoreEnumerableWithExpiry>,
        initial_bubble_lifespan: Duration,
        bubble_expiration_grace: Duration,
        bubble_deletion_mode: BubbleDeletionMode,
    ) -> Self {
        let bubble_expiration_grace = to_chrono(bubble_expiration_grace);
        Self {
            repo_id,
            inner: Some(Arc::new(RepoEphemeralStoreInner {
                blobstore,
                connections,
                initial_bubble_lifespan: to_chrono(initial_bubble_lifespan),
                bubble_expiration_grace,
                blob_expiration_grace: bubble_expiration_grace
                    .max(to_chrono(BLOB_EXPIRATION_GRACE)),
                bubble_deletion_mode,
            })),
        }
    }

    pub fn disabled(repo_id: RepositoryId) -> Self {
        Self {
            inner: None,
            repo_id,
        }
    }

    fn inner(&self) -> Result<&RepoEphemeralStoreInner, EphemeralBlobstoreError> {
        self.inner
            .as_deref()
            .ok_or(EphemeralBlobstoreError::NoEphemeralBlobstore(self.repo_id))
    }

    pub async fn create_bubble(
        &self,
        ctx: &CoreContext,
        custom_duration: Option<Duration>,
        labels: Vec<String>,
    ) -> Result<Bubble> {
        self.inner()?
            .create_bubble(ctx, custom_duration, labels)
            .await
    }

    /// Method responsible for deleting the bubble and all the data contained within.
    /// Returns the number of blobs deleted from the bubble and the number of blobs
    /// that were already deleted.
    /// NOTE: Deletes the bubble regardless of its expiry status. Make sure the bubble
    /// is suitable for deletion.
    pub async fn delete_bubble(
        &self,
        ctx: &CoreContext,
        bubble_id: BubbleId,
    ) -> Result<DeleteBubbleOutcome> {
        self.delete_bubble_with_retry(ctx, bubble_id, None).await
    }

    async fn delete_bubble_with_retry(
        &self,
        ctx: &CoreContext,
        bubble_id: BubbleId,
        unlink_retry: Option<UnlinkRetry>,
    ) -> Result<DeleteBubbleOutcome> {
        self.inner()?
            .delete_bubble(ctx, bubble_id, unlink_retry)
            .await
    }

    /// Deletes the given bubbles, running up to `concurrency` deletions at a time,
    /// and yields each bubble's outcome as soon as its deletion finishes.
    /// NOTE: Deletes the bubbles regardless of their expiry status. Make sure the
    /// bubbles are suitable for deletion.
    pub fn delete_bubbles(
        &self,
        ctx: &CoreContext,
        bubble_ids: Vec<BubbleId>,
        concurrency: usize,
        policy: DeleteBubblesPolicy,
    ) -> impl Stream<Item = (BubbleId, Result<DeleteBubbleOutcome>)> + Send + 'static {
        let store = self.clone();
        let ctx = ctx.clone();
        let rate_limiter = policy.max_bubbles_per_sec.map(|rate| {
            Arc::new(RateLimiter::direct(
                Quota::per_second(rate).allow_burst(NonZeroU32::MIN),
            ))
        });
        stream::iter(bubble_ids)
            .map(move |bubble_id| {
                let store = store.clone();
                let ctx = ctx.clone();
                let rate_limiter = rate_limiter.clone();
                async move {
                    if let Some(rate_limiter) = rate_limiter {
                        rate_limiter.until_ready().await;
                    }
                    let outcome = store
                        .delete_bubble_with_retry(&ctx, bubble_id, policy.unlink_retry)
                        .await;
                    (bubble_id, outcome)
                }
            })
            .buffer_unordered(concurrency)
    }

    /// Gets the vector of bubbles that are past their expiry period
    /// by at least a duration of expiry_offset + bubble_expiration_grace
    pub async fn get_expired_bubbles(
        &self,
        ctx: &CoreContext,
        expiry_offset: Duration,
        max_bubbles: u32,
    ) -> Result<Vec<BubbleId>> {
        self.inner()?
            .get_expired_bubbles(ctx, expiry_offset, max_bubbles)
            .await
    }

    pub async fn bubbles_with_blob_refresh_requested(
        &self,
        ctx: &CoreContext,
        start: Timestamp,
        end: Timestamp,
        page_size: NonZeroU32,
    ) -> Result<Vec<BubbleId>> {
        self.inner()?
            .bubbles_with_blob_refresh_requested(ctx, start, end, page_size)
            .await
    }

    /// Gets the blob keys stored within the bubble, optionally starting
    /// from 'start_from' and upto 'max' in count.
    pub async fn keys_in_bubble(
        &self,
        ctx: &CoreContext,
        bubble_id: BubbleId,
        start_from: Option<String>,
        max: u32,
    ) -> Result<Vec<String>> {
        self.inner()?
            .keys_in_bubble(ctx, bubble_id, start_from, max)
            .await
    }

    /// Open the bubble corresponding to the given bubble ID if the bubble
    /// exists and has not yet expired.
    pub async fn open_bubble(&self, ctx: &CoreContext, bubble_id: BubbleId) -> Result<Bubble> {
        self.inner()?.open_bubble(ctx, bubble_id).await
    }

    /// Open the bubble corresponding to the given bubble ID regardless
    /// of the expiry status or date.
    /// NOTE: To be used only for debugging, use open_bubble for other
    /// production use cases.
    pub async fn open_bubble_raw(&self, ctx: &CoreContext, bubble_id: BubbleId) -> Result<Bubble> {
        self.inner()?.open_bubble_raw(ctx, bubble_id, false).await
    }

    /// Given a changeset ID, fetch the corresponding bubble ID.
    pub async fn bubble_from_changeset(
        &self,
        ctx: &CoreContext,
        cs_id: &ChangesetId,
    ) -> Result<Option<BubbleId>> {
        self.inner()?
            .bubble_from_changeset(ctx, &self.repo_id, cs_id)
            .await
    }

    /// Given a changeset ID, fetch every bubble that contains it, in no
    /// particular order. Unlike `bubble_from_changeset`, this also returns
    /// bubbles that are marked as expired.
    pub async fn bubbles_from_changeset(
        &self,
        ctx: &CoreContext,
        cs_id: &ChangesetId,
    ) -> Result<Vec<BubbleId>> {
        self.inner()?
            .bubbles_from_changeset(ctx, &self.repo_id, cs_id)
            .await
    }

    pub async fn bubble_from_hg_changeset(
        &self,
        ctx: &CoreContext,
        hg_cs_id: HgChangesetId,
    ) -> Result<Option<BubbleId>> {
        self.inner()?
            .bubble_from_hg_changeset(ctx, self.repo_id, hg_cs_id)
            .await
    }

    /// Given a bubble ID, fetch the corresponding changeset ID within the
    /// repository associated with the bubble.
    pub async fn changesets_from_bubble(
        &self,
        ctx: &CoreContext,
        bubble_id: &BubbleId,
    ) -> Result<Vec<ChangesetId>> {
        self.inner()?.changesets_from_bubble(ctx, bubble_id).await
    }

    /// Associate the given labels with the bubble corresponding to the input
    /// bubble ID.
    pub async fn add_bubble_labels(
        &self,
        ctx: &CoreContext,
        bubble_id: BubbleId,
        labels: Vec<String>,
    ) -> Result<()> {
        self.inner()?
            .add_bubble_labels(ctx, bubble_id, labels)
            .await
    }

    /// Disassociate the given labels from the bubble corresponding to the input
    /// bubble ID.
    pub async fn remove_bubble_labels(
        &self,
        ctx: &CoreContext,
        bubble_id: BubbleId,
        labels: Vec<String>,
    ) -> Result<()> {
        self.inner()?
            .remove_bubble_labels(ctx, bubble_id, labels)
            .await
    }

    /// Given a bubble ID, fetches the labels corresponding to that bubble.
    pub async fn labels_from_bubble(
        &self,
        ctx: &CoreContext,
        bubble_id: &BubbleId,
    ) -> Result<Vec<String>> {
        self.inner()?.labels_from_bubble(ctx, bubble_id).await
    }

    /// Extends the TTL of an ephemeral bubble.
    /// The lifetime remains unchanged if the specified duration is shorter than the current remaining lifetime.
    /// If no duration is provided, the lifetime resets to the greater of the default lifetime or the remaining lifetime.
    pub async fn extend_bubble_ttl(
        &self,
        ctx: &CoreContext,
        bubble_id: BubbleId,
        custom_duration: Option<Duration>,
    ) -> Result<ExtendBubbleTtlOutcome> {
        self.inner()?
            .extend_bubble_ttl(ctx, bubble_id, custom_duration)
            .await
    }

    pub async fn refresh_blob_expiry(
        &self,
        ctx: &CoreContext,
        bubble_id: BubbleId,
        concurrency: NonZeroUsize,
        retry_policy: ExpiryUpdateRetry,
    ) -> Result<RefreshBlobExpiryOutcome> {
        self.inner()?
            .refresh_blob_expiry(ctx, bubble_id, concurrency, retry_policy)
            .await
    }

    pub async fn refresh_requested_blob_expiry(
        &self,
        ctx: &CoreContext,
        bubble_id: BubbleId,
        concurrency: NonZeroUsize,
        retry_policy: ExpiryUpdateRetry,
    ) -> Result<Option<RefreshBlobExpiryOutcome>> {
        self.inner()?
            .refresh_requested_blob_expiry(ctx, bubble_id, concurrency, retry_policy)
            .await
    }
}

#[cfg(test)]
mod test {
    use std::collections::HashMap;
    use std::fmt;
    use std::num::NonZeroUsize;
    use std::sync::Mutex;
    use std::time::Instant;

    use anyhow::anyhow;
    use async_trait::async_trait;
    use blobstore::BlobExpiry;
    use blobstore::Blobstore;
    use blobstore::BlobstoreBytes;
    use blobstore::BlobstoreEnumerableWithExpiry;
    use blobstore::BlobstoreEnumerationData;
    use blobstore::BlobstoreGetData;
    use blobstore::BlobstoreIsPresent;
    use blobstore::BlobstoreKeyParam;
    use blobstore::BlobstoreKeySource;
    use blobstore::BlobstoreWithExpiry;
    use blobstore::KeyedBlobstore;
    use blobstore::OverwriteStatus;
    use blobstore::PutBehaviour;
    use bonsai_hg_mapping::BonsaiHgMappingEntry;
    use bytes::Bytes;
    use context::CoreContext;
    use fbinit::FacebookInit;
    use filestore::FetchKey;
    use filestore::FilestoreConfig;
    use filestore::StoreRequest;
    use futures::FutureExt;
    use futures::TryStreamExt;
    use futures::future::try_join_all;
    use justknobs::test_helpers::JustKnobsInMemory;
    use justknobs::test_helpers::KnobVal;
    use justknobs::test_helpers::with_just_knobs_async;
    use maplit::hashset;
    use memblob::Memblob;
    use mercurial_types_mocks::nodehash as hg;
    use metaconfig_types::BubbleDeletionMode;
    use metaconfig_types::PackFormat;
    use mononoke_macros::mononoke;
    use mononoke_types::ContentId;
    use mononoke_types_mocks::changesetid as bonsai;
    use mononoke_types_mocks::changesetid::ONES_CSID;
    use mononoke_types_mocks::repo::REPO_ONE;
    use mononoke_types_mocks::repo::REPO_ZERO;
    use packblob::PackBlob;
    use repo_blobstore::RepoBlobstore;
    use scuba_ext::MononokeScubaSampleBuilder;
    use sql_construct::SqlConstruct;

    use super::*;
    use crate::builder::RepoEphemeralStoreBuilder;
    use crate::expiry::BLOB_TTL_ROLLOUT_JK;

    mononoke_queries! {
        read CountBubbleHgMappingRows(bubble_id: BubbleId) -> (u64) {
            "SELECT COUNT(*) FROM ephemeral_bubble_hg_mapping WHERE bubble_id = {bubble_id}"
        }

        write SetBlobRefreshRequestedAt(id: BubbleId, requested_at: Timestamp) {
            none,
            "UPDATE ephemeral_bubbles SET blob_refresh_requested_at = {requested_at} WHERE id = {id}"
        }
    }

    async fn seed_hg_mapping(
        ctx: &CoreContext,
        eph: &RepoEphemeralStore,
    ) -> Result<(BubbleId, BubbleId)> {
        let connections = &eph.inner()?.connections;
        let mapping = SqlBubbleHgMapping::new(connections.clone(), REPO_ZERO);
        let a = eph.create_bubble(ctx, None, vec![]).await?.bubble_id();
        let b = eph.create_bubble(ctx, None, vec![]).await?.bubble_id();
        mapping
            .add(
                ctx,
                a,
                &[
                    BonsaiHgMappingEntry {
                        hg_cs_id: hg::ONES_CSID,
                        bcs_id: bonsai::ONES_CSID,
                    },
                    BonsaiHgMappingEntry {
                        hg_cs_id: hg::TWOS_CSID,
                        bcs_id: bonsai::TWOS_CSID,
                    },
                ],
            )
            .await?;
        mapping
            .add(
                ctx,
                b,
                &[BonsaiHgMappingEntry {
                    hg_cs_id: hg::THREES_CSID,
                    bcs_id: bonsai::THREES_CSID,
                }],
            )
            .await?;
        Ok((a, b))
    }

    async fn bubble_with_hg(
        ctx: &CoreContext,
        eph: &RepoEphemeralStore,
        hg_cs_id: HgChangesetId,
        bcs_id: ChangesetId,
    ) -> Result<BubbleId> {
        let bubble_id = eph.create_bubble(ctx, None, vec![]).await?.bubble_id();
        SqlBubbleHgMapping::new(eph.inner()?.connections.clone(), REPO_ZERO)
            .add(ctx, bubble_id, &[BonsaiHgMappingEntry { hg_cs_id, bcs_id }])
            .await?;
        Ok(bubble_id)
    }

    #[mononoke::fbinit_test]
    async fn bubble_from_hg_changeset_test(fb: FacebookInit) -> Result<()> {
        let (ctx, _, _, eph) = bootstrap(
            fb,
            Duration::from_hours(24),
            Duration::from_hours(6),
            BubbleDeletionMode::MarkAndDelete,
        )?;
        let (a, b) = seed_hg_mapping(&ctx, &eph).await?;

        assert_eq!(
            eph.bubble_from_hg_changeset(&ctx, hg::TWOS_CSID).await?,
            Some(a),
            "an hg changeset is found in the bubble that holds it"
        );
        assert_eq!(
            eph.bubble_from_hg_changeset(&ctx, hg::THREES_CSID).await?,
            Some(b),
            "each hg changeset is found in its own bubble"
        );
        assert_eq!(
            eph.bubble_from_hg_changeset(&ctx, hg::FOURS_CSID).await?,
            None,
            "an hg changeset that is in no bubble is not found"
        );
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn bubble_from_hg_changeset_is_scoped_by_repo_test(fb: FacebookInit) -> Result<()> {
        let (ctx, _, _, eph) = bootstrap(
            fb,
            Duration::from_hours(24),
            Duration::from_hours(6),
            BubbleDeletionMode::MarkAndDelete,
        )?;
        let bubble_id = eph.create_bubble(&ctx, None, vec![]).await?.bubble_id();
        SqlBubbleHgMapping::new(eph.inner()?.connections.clone(), REPO_ONE)
            .add(
                &ctx,
                bubble_id,
                &[BonsaiHgMappingEntry {
                    hg_cs_id: hg::ONES_CSID,
                    bcs_id: bonsai::ONES_CSID,
                }],
            )
            .await?;

        assert_eq!(
            eph.bubble_from_hg_changeset(&ctx, hg::ONES_CSID).await?,
            None,
            "a row of another repo is not visible"
        );
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn bubble_from_hg_changeset_skips_expired_test(fb: FacebookInit) -> Result<()> {
        let grace = Duration::from_hours(6);
        let (ctx, _, _, eph) = bootstrap(
            fb,
            Duration::from_hours(24),
            grace,
            BubbleDeletionMode::MarkAndDelete,
        )?;
        let marked = bubble_with_hg(&ctx, &eph, hg::ONES_CSID, bonsai::ONES_CSID).await?;
        let timed_out = bubble_with_hg(&ctx, &eph, hg::TWOS_CSID, bonsai::TWOS_CSID).await?;
        let in_grace = bubble_with_hg(&ctx, &eph, hg::THREES_CSID, bonsai::THREES_CSID).await?;
        let labeled = bubble_with_hg(&ctx, &eph, hg::FOURS_CSID, bonsai::FOURS_CSID).await?;
        let labeled_marked = bubble_with_hg(&ctx, &eph, hg::FIVES_CSID, bonsai::FIVES_CSID).await?;
        for bubble_id in [labeled, labeled_marked] {
            eph.add_bubble_labels(&ctx, bubble_id, vec!["workspace".to_string()])
                .await?;
        }
        let connections = &eph.inner()?.connections;
        for bubble_id in [marked, labeled_marked] {
            UpdateExpired::query(
                &connections.write_connection,
                ctx.sql_query_telemetry(),
                &ExpiryStatus::Expired,
                &bubble_id,
            )
            .await?;
        }
        let past_grace =
            Timestamp::from(DateTime::now() - to_chrono(grace) - ChronoDuration::minutes(1));
        for bubble_id in [timed_out, labeled, labeled_marked] {
            UpdateBubbleExpiration::query(
                &connections.write_connection,
                ctx.sql_query_telemetry(),
                &past_grace,
                &bubble_id,
            )
            .await?;
        }
        UpdateBubbleExpiration::query(
            &connections.write_connection,
            ctx.sql_query_telemetry(),
            &Timestamp::from(DateTime::now() - ChronoDuration::minutes(1)),
            &in_grace,
        )
        .await?;

        assert_eq!(
            eph.bubble_from_hg_changeset(&ctx, hg::ONES_CSID).await?,
            None,
            "a bubble marked expired is skipped"
        );
        assert_eq!(
            eph.bubble_from_hg_changeset(&ctx, hg::TWOS_CSID).await?,
            None,
            "a bubble past its grace period is skipped"
        );
        assert_eq!(
            eph.bubble_from_hg_changeset(&ctx, hg::THREES_CSID).await?,
            Some(in_grace),
            "a bubble within its grace period is still found"
        );
        assert_eq!(
            eph.bubble_from_hg_changeset(&ctx, hg::FOURS_CSID).await?,
            Some(labeled),
            "a labeled bubble past its expiry is still alive"
        );
        assert_eq!(
            eph.bubble_from_hg_changeset(&ctx, hg::FIVES_CSID).await?,
            None,
            "a labeled bubble that is marked expired is skipped"
        );
        Ok(())
    }

    async fn count_hg_mapping_rows(
        ctx: &CoreContext,
        eph: &RepoEphemeralStore,
        bubble_id: BubbleId,
    ) -> Result<u64> {
        let rows = CountBubbleHgMappingRows::query(
            &eph.inner()?.connections.read_master_connection,
            ctx.sql_query_telemetry(),
            &bubble_id,
        )
        .await?;
        Ok(rows.first().map_or(0, |row| row.0))
    }

    #[mononoke::fbinit_test]
    async fn delete_bubble_clears_hg_mapping_test(fb: FacebookInit) -> Result<()> {
        let (ctx, _, _, eph) = bootstrap(
            fb,
            Duration::from_hours(24),
            Duration::from_hours(6),
            BubbleDeletionMode::MarkAndDelete,
        )?;
        let (a, b) = seed_hg_mapping(&ctx, &eph).await?;
        assert_eq!(count_hg_mapping_rows(&ctx, &eph, a).await?, 2);

        eph.delete_bubble(&ctx, a).await?;

        assert_eq!(
            count_hg_mapping_rows(&ctx, &eph, a).await?,
            0,
            "both rows of the deleted bubble are gone"
        );
        assert_eq!(
            count_hg_mapping_rows(&ctx, &eph, b).await?,
            1,
            "another bubble keeps its rows"
        );
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn mark_only_keeps_hg_mapping_test(fb: FacebookInit) -> Result<()> {
        let (ctx, _, _, eph) = bootstrap(
            fb,
            Duration::from_hours(24),
            Duration::from_hours(6),
            BubbleDeletionMode::MarkOnly,
        )?;
        let (a, _) = seed_hg_mapping(&ctx, &eph).await?;

        eph.delete_bubble(&ctx, a).await?;

        assert_eq!(
            count_hg_mapping_rows(&ctx, &eph, a).await?,
            2,
            "MarkOnly keeps the rows"
        );
        assert!(
            eph.open_bubble(&ctx, a).await.is_err(),
            "the rows are unreachable because the bubble is marked expired"
        );
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn delete_bubble_retry_is_safe_test(fb: FacebookInit) -> Result<()> {
        let initial = Duration::from_hours(24);
        let grace = Duration::from_hours(6);
        let (ctx, blobstore, _, mark_only) =
            bootstrap(fb, initial, grace, BubbleDeletionMode::MarkOnly)?;
        let (a, b) = seed_hg_mapping(&ctx, &mark_only).await?;
        let mark_and_delete = RepoEphemeralStore::new(
            REPO_ZERO,
            mark_only.inner()?.connections.clone(),
            blobstore,
            initial,
            grace,
            BubbleDeletionMode::MarkAndDelete,
        );

        mark_only.delete_bubble(&ctx, a).await?;
        mark_and_delete.delete_bubble(&ctx, a).await?;

        assert_eq!(count_hg_mapping_rows(&ctx, &mark_and_delete, a).await?, 0);
        assert_eq!(count_hg_mapping_rows(&ctx, &mark_and_delete, b).await?, 1);
        Ok(())
    }

    fn bootstrap(
        fb: FacebookInit,
        initial_lifespan: Duration,
        grace_period: Duration,
        deletion_mode: BubbleDeletionMode,
    ) -> Result<(
        CoreContext,
        Arc<dyn BlobstoreEnumerableWithExpiry>,
        RepoBlobstore,
        RepoEphemeralStore,
    )> {
        let ctx = CoreContext::test_mock(fb);
        // The ephemeral blobstore will normally be used stacked on top of
        // packblob, so use this in the test, too.
        let blobstore = Arc::new(PackBlob::new(
            Memblob::default(),
            PackFormat::ZstdIndividual(0),
        )) as Arc<dyn BlobstoreEnumerableWithExpiry>;
        let repo_blobstore = RepoBlobstore::new(
            Arc::new(Memblob::default()),
            None,
            REPO_ZERO,
            MononokeScubaSampleBuilder::with_discard(),
        );
        let eph = RepoEphemeralStoreBuilder::with_sqlite_in_memory()?.build_with_expiry(
            REPO_ZERO,
            blobstore.clone(),
            initial_lifespan,
            grace_period,
            deletion_mode,
        );
        Ok((ctx, blobstore, repo_blobstore, eph))
    }

    #[mononoke::fbinit_test]
    async fn basic_test(fb: FacebookInit) -> Result<()> {
        let initial = Duration::from_hours(30 * 24);
        let grace = Duration::from_hours(6);
        let (ctx, blobstore, repo_blobstore, eph) =
            bootstrap(fb, initial, grace, BubbleDeletionMode::MarkAndDelete)?;
        let key = "test_key".to_string();

        // Create a bubble and put data in it.
        let bubble1 = eph.create_bubble(&ctx, None, vec![]).await?;
        let bubble1_id = bubble1.bubble_id();
        let bubble1 = bubble1.wrap_repo_blobstore(repo_blobstore.clone());
        bubble1
            .put(&ctx, key.clone(), BlobstoreBytes::from_bytes("test data"))
            .await?;
        let data = bubble1.get(&ctx, &key).await?.unwrap().into_bytes();
        assert_eq!(data.as_bytes().as_ref(), b"test data");

        // Re-open the bubble and confirm we can read the data.
        let bubble1_read = eph
            .open_bubble(&ctx, bubble1_id)
            .await?
            .wrap_repo_blobstore(repo_blobstore.clone());
        let data = bubble1_read.get(&ctx, &key).await?.unwrap().into_bytes();
        assert_eq!(data.as_bytes().as_ref(), b"test data");

        // Enumerate the blobstore and check the key got its prefix.
        let enumerated = blobstore
            .enumerate(&ctx, &BlobstoreKeyParam::from(..))
            .await?;
        assert_eq!(
            enumerated.keys,
            hashset! { format!("eph{bubble1_id}.repo0000.{key}") }
        );

        // Create a new bubble and put data in it.
        let bubble2 = eph.create_bubble(&ctx, None, vec![]).await?;
        let bubble2_id = bubble2.bubble_id();
        let bubble2 = bubble2.wrap_repo_blobstore(repo_blobstore.clone());
        bubble2
            .put(
                &ctx,
                key.clone(),
                BlobstoreBytes::from_bytes("other test data"),
            )
            .await?;
        let data = bubble2.get(&ctx, &key).await?.unwrap().into_bytes();
        assert_eq!(data.as_bytes().as_ref(), b"other test data");

        let data = bubble1.get(&ctx, &key).await?.unwrap().into_bytes();
        assert_eq!(data.as_bytes().as_ref(), b"test data");

        // There should now be two separate keys.
        let enumerated = blobstore
            .enumerate(&ctx, &BlobstoreKeyParam::from(..))
            .await?;
        assert_eq!(
            enumerated.keys,
            hashset! {
                format!("eph{bubble1_id}.repo0000.{key}"),
                format!("eph{}.repo0000.{}", bubble2_id, key),
            }
        );
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn basic_test_with_labels(fb: FacebookInit) -> Result<()> {
        let initial = Duration::from_hours(30 * 24);
        let grace = Duration::from_hours(6);
        let (ctx, _, _, eph) = bootstrap(fb, initial, grace, BubbleDeletionMode::MarkAndDelete)?;
        let labels = vec!["workspace".to_string(), "debug_version".to_string()];
        // Create a bubble with labels associated to it.
        let bubble1 = eph.create_bubble(&ctx, None, labels.clone()).await?;
        // Verify all the labels are associated with the bubble.
        assert!(
            bubble1
                .labels()
                .await?
                .iter()
                .zip(&labels)
                .filter(|&(l, r)| l == r)
                .count()
                == labels.len()
        );
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn add_bubble_labels_test(fb: FacebookInit) -> Result<()> {
        let initial = Duration::from_hours(30 * 24);
        let grace = Duration::from_hours(6);
        let (ctx, _, _, eph) = bootstrap(fb, initial, grace, BubbleDeletionMode::MarkAndDelete)?;
        // Create a bubble with labels associated to it.
        let bubble = eph.create_bubble(&ctx, None, vec![]).await?;
        // Ensure that the bubble is created with no labels.
        assert!(bubble.labels().await?.is_empty());
        // Add labels to the newly created bubble.
        let labels = vec!["workspace".to_string(), "debug_version".to_string()];
        eph.add_bubble_labels(&ctx, bubble.bubble_id(), labels.clone())
            .await?;
        // Reopen bubble from the store and verify it has the added labels.
        let bubble_read = eph.open_bubble(&ctx, bubble.bubble_id()).await?;
        assert_eq!(bubble_read.labels().await?.len(), labels.len());
        assert!(
            bubble_read
                .labels()
                .await?
                .iter()
                .all(|label| labels.contains(label))
        );
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn add_duplicate_bubble_labels_test(fb: FacebookInit) -> Result<()> {
        let initial = Duration::from_hours(30 * 24);
        let grace = Duration::from_hours(6);
        let (ctx, _, _, eph) = bootstrap(fb, initial, grace, BubbleDeletionMode::MarkAndDelete)?;
        // Create a bubble with labels associated to it.
        let bubble = eph.create_bubble(&ctx, None, vec![]).await?;
        // Ensure that the bubble is created with no labels.
        assert!(bubble.labels().await?.is_empty());
        // Add unique + duplicate labels to the newly created bubble.
        let labels = vec![
            "workspace".to_string(),
            "debug_version".to_string(),
            "workspace".to_string(),
            "workspace".to_string(),
        ];
        eph.add_bubble_labels(&ctx, bubble.bubble_id(), labels)
            .await?;
        // Reopen bubble from the store and verify it has the added labels
        // and the labels are not duplicated.
        let unique_labels = ["workspace".to_string(), "debug_version".to_string()];
        let bubble_read = eph.open_bubble(&ctx, bubble.bubble_id()).await?;
        assert_eq!(bubble_read.labels().await?.len(), unique_labels.len());
        assert!(
            bubble_read
                .labels()
                .await?
                .iter()
                .all(|label| unique_labels.contains(label))
        );
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn add_empty_bubble_labels_test(fb: FacebookInit) -> Result<()> {
        let initial = Duration::from_hours(30 * 24);
        let grace = Duration::from_hours(6);
        let (ctx, _, _, eph) = bootstrap(fb, initial, grace, BubbleDeletionMode::MarkAndDelete)?;
        // Create a bubble with labels associated to it.
        let bubble = eph.create_bubble(&ctx, None, vec![]).await?;
        // Ensure that the bubble is created with no labels.
        assert!(bubble.labels().await?.is_empty());
        // Add an empty vec of labels.
        let labels = vec![];
        eph.add_bubble_labels(&ctx, bubble.bubble_id(), labels)
            .await?;
        // Reopen bubble from the store and verify it still doesn't
        // have any labels since we used an empty vec of labels as input.
        let bubble_read = eph.open_bubble(&ctx, bubble.bubble_id()).await?;
        assert!(bubble_read.labels().await?.is_empty());
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn empty_labels_from_bubble_test(fb: FacebookInit) -> Result<()> {
        let initial = Duration::from_hours(30 * 24);
        let grace = Duration::from_hours(6);
        let (ctx, _, _, eph) = bootstrap(fb, initial, grace, BubbleDeletionMode::MarkAndDelete)?;
        // Create a bubble with no labels associated to it.
        let bubble = eph.create_bubble(&ctx, None, vec![]).await?;
        // Fetch the labels associated with the newly created bubble.
        let id = bubble.bubble_id();
        let labels = eph.labels_from_bubble(&ctx, &id).await?;
        // Validate that no labels are associated with the bubble.
        assert!(labels.is_empty());
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn non_empty_labels_from_bubble_test(fb: FacebookInit) -> Result<()> {
        let initial = Duration::from_hours(30 * 24);
        let grace = Duration::from_hours(6);
        let (ctx, _, _, eph) = bootstrap(fb, initial, grace, BubbleDeletionMode::MarkAndDelete)?;
        let labels = vec!["workspace".to_string(), "debug".to_string()];
        // Create a bubble with some labels associated to it.
        let bubble = eph.create_bubble(&ctx, None, labels.clone()).await?;
        // Fetch the labels associated with the newly created bubble.
        let id = bubble.bubble_id();
        let returned_labels = eph.labels_from_bubble(&ctx, &id).await?;
        // Validate that the labels returned are the same as the stored labels.
        assert_eq!(returned_labels.len(), labels.len());
        assert!(returned_labels.iter().all(|label| labels.contains(label)));
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn added_removed_labels_from_bubble_test(fb: FacebookInit) -> Result<()> {
        let initial = Duration::from_hours(30 * 24);
        let grace = Duration::from_hours(6);
        let (ctx, _, _, eph) = bootstrap(fb, initial, grace, BubbleDeletionMode::MarkAndDelete)?;
        // Create a bubble with no labels associated to it.
        let bubble = eph.create_bubble(&ctx, None, vec![]).await?;
        // Add labels to the newly created bubble.
        let labels = vec!["workspace".to_string(), "debug_version".to_string()];
        eph.add_bubble_labels(&ctx, bubble.bubble_id(), labels.clone())
            .await?;
        // Fetch the labels associated with the bubble.
        let id = bubble.bubble_id();
        let returned_labels = eph.labels_from_bubble(&ctx, &id).await?;
        // Validate that the labels returned are the same as the added labels.
        assert_eq!(returned_labels.len(), labels.len());
        assert!(returned_labels.iter().all(|label| labels.contains(label)));
        // Remove all labels associated with the bubble.
        eph.remove_bubble_labels(&ctx, bubble.bubble_id(), labels)
            .await?;
        let returned_labels = eph.labels_from_bubble(&ctx, &id).await?;
        // Validate that no labels are returned since all labels were deleted.
        assert!(returned_labels.is_empty());
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn remove_bubble_labels_test(fb: FacebookInit) -> Result<()> {
        let initial = Duration::from_hours(30 * 24);
        let grace = Duration::from_hours(6);
        let (ctx, _, _, eph) = bootstrap(fb, initial, grace, BubbleDeletionMode::MarkAndDelete)?;
        let labels = vec!["workspace".to_string(), "debug_version".to_string()];
        // Create a bubble with labels associated to it.
        let bubble = eph.create_bubble(&ctx, None, labels.clone()).await?;
        // Reopen bubble and verify all the labels are associated with the bubble.
        let bubble_read = eph.open_bubble(&ctx, bubble.bubble_id()).await?;
        assert_eq!(bubble_read.labels().await?.len(), labels.len());
        assert!(
            bubble_read
                .labels()
                .await?
                .iter()
                .all(|label| labels.contains(label))
        );
        // Remove all labels associated with the bubble.
        eph.remove_bubble_labels(&ctx, bubble.bubble_id(), labels)
            .await?;
        // Reopen the bubble and validate that it has no labels associated with it.
        let bubble_read = eph.open_bubble(&ctx, bubble.bubble_id()).await?;
        assert!(bubble_read.labels().await?.is_empty());
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn partial_remove_bubble_labels_test(fb: FacebookInit) -> Result<()> {
        let initial = Duration::from_hours(30 * 24);
        let grace = Duration::from_hours(6);
        let (ctx, _, _, eph) = bootstrap(fb, initial, grace, BubbleDeletionMode::MarkAndDelete)?;
        // Create a bubble with labels associated to it.
        let bubble = eph
            .create_bubble(
                &ctx,
                None,
                vec!["workspace".to_string(), "debug_version".to_string()],
            )
            .await?;
        // Remove a subset of the labels associated with the bubble.
        eph.remove_bubble_labels(&ctx, bubble.bubble_id(), vec!["workspace".to_string()])
            .await?;
        // Reopen the bubble and validate it has the remaining labels associated with it.
        let bubble_read = eph.open_bubble(&ctx, bubble.bubble_id()).await?;
        assert_eq!(
            bubble_read.labels().await?,
            vec!["debug_version".to_string()]
        );
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn remove_absent_bubble_labels_test(fb: FacebookInit) -> Result<()> {
        let initial = Duration::from_hours(30 * 24);
        let grace = Duration::from_hours(6);
        let (ctx, _, _, eph) = bootstrap(fb, initial, grace, BubbleDeletionMode::MarkAndDelete)?;
        // Create a bubble with labels associated to it.
        let labels = vec!["workspace".to_string(), "debug_version".to_string()];
        let bubble = eph.create_bubble(&ctx, None, labels.clone()).await?;
        // Remove labels that are not part of the bubble. This should be a no-op
        // from the bubble's perspective.
        eph.remove_bubble_labels(
            &ctx,
            bubble.bubble_id(),
            vec!["some_random_label".to_string()],
        )
        .await?;
        // Reopen the bubble and validate it has the same labels as before since the
        // no existing labels were deleted.
        let bubble_read = eph.open_bubble(&ctx, bubble.bubble_id()).await?;
        assert_eq!(bubble_read.labels().await?.len(), labels.len());
        assert!(
            bubble_read
                .labels()
                .await?
                .iter()
                .all(|label| labels.contains(label))
        );
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn remove_duplicate_bubble_labels_test(fb: FacebookInit) -> Result<()> {
        let initial = Duration::from_hours(30 * 24);
        let grace = Duration::from_hours(6);
        let (ctx, _, _, eph) = bootstrap(fb, initial, grace, BubbleDeletionMode::MarkAndDelete)?;
        // Create a bubble with labels associated to it.
        let labels = vec!["workspace".to_string(), "debug_version".to_string()];
        let bubble = eph.create_bubble(&ctx, None, labels.clone()).await?;
        // Remove labels that are not part of the bubble. This should be a no-op
        // from the bubble's perspective.
        eph.remove_bubble_labels(
            &ctx,
            bubble.bubble_id(),
            vec![
                "workspace".to_string(),
                "workspace".to_string(),
                "workspace".to_string(),
            ],
        )
        .await?;
        // Reopen the bubble and validate it has only "debug_version" label since
        // the other label was deleted. Passing input vec with duplicate labels
        // should not have any other effect.
        let bubble_read = eph.open_bubble(&ctx, bubble.bubble_id()).await?;
        assert_eq!(
            bubble_read.labels().await?,
            vec!["debug_version".to_string()]
        );
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn remove_all_bubble_labels_without_input_test(fb: FacebookInit) -> Result<()> {
        let initial = Duration::from_hours(30 * 24);
        let grace = Duration::from_hours(6);
        let (ctx, _, _, eph) = bootstrap(fb, initial, grace, BubbleDeletionMode::MarkAndDelete)?;
        // Create a bubble with labels associated to it.
        let labels = vec!["workspace".to_string(), "debug_version".to_string()];
        let bubble = eph.create_bubble(&ctx, None, labels.clone()).await?;
        // Remove bubble labels without specifying the exact labels to remove.
        eph.remove_bubble_labels(&ctx, bubble.bubble_id(), Vec::new())
            .await?;
        // Reopen the bubble and validate that all the labels have been removed.
        // Calling remove_bubble_labels without any input labels should remove
        // all the associated labels.
        let bubble_read = eph.open_bubble(&ctx, bubble.bubble_id()).await?;
        assert_eq!(bubble_read.labels().await?, Vec::<String>::new());
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn remove_all_bubble_labels_with_empty_bubble_test(fb: FacebookInit) -> Result<()> {
        let initial = Duration::from_hours(30 * 24);
        let grace = Duration::from_hours(6);
        let (ctx, _, _, eph) = bootstrap(fb, initial, grace, BubbleDeletionMode::MarkAndDelete)?;
        // Create a bubble with no labels associated to it.
        let bubble = eph.create_bubble(&ctx, None, Vec::new()).await?;
        // Remove bubble labels without specifying the exact labels to remove.
        // Even though no labels are associated with the bubble, operation of
        // removing all labels still succeeds as a no-op.
        eph.remove_bubble_labels(&ctx, bubble.bubble_id(), Vec::new())
            .await?;
        // Reopen the bubble and validate that the state of labels is the
        // same as before
        let bubble_read = eph.open_bubble(&ctx, bubble.bubble_id()).await?;
        assert_eq!(bubble_read.labels().await?, Vec::<String>::new());
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn add_and_remove_bubble_labels_test(fb: FacebookInit) -> Result<()> {
        let initial = Duration::from_hours(30 * 24);
        let grace = Duration::from_hours(6);
        let (ctx, _, _, eph) = bootstrap(fb, initial, grace, BubbleDeletionMode::MarkAndDelete)?;
        // Create a bubble with labels associated to it.
        let bubble = eph.create_bubble(&ctx, None, vec![]).await?;
        // Ensure that the bubble is created with no labels.
        assert!(bubble.labels().await?.is_empty());
        // Add labels to the newly created bubble.
        let labels = vec![
            "workspace".to_string(),
            "debug_version".to_string(),
            "some_label".to_string(),
            "important_snapshot".to_string(),
        ];
        eph.add_bubble_labels(&ctx, bubble.bubble_id(), labels)
            .await?;
        // Remove a partial subset of the labels associated to the bubble.
        eph.remove_bubble_labels(
            &ctx,
            bubble.bubble_id(),
            vec!["workspace".to_string(), "debug_version".to_string()],
        )
        .await?;
        // Reopen the bubble and verify that it has the right set of labels after the
        // add and remove operation.
        let remaining_labels = ["some_label".to_string(), "important_snapshot".to_string()];
        let bubble_read = eph.open_bubble(&ctx, bubble.bubble_id()).await?;
        assert_eq!(bubble_read.labels().await?.len(), remaining_labels.len());
        assert!(
            bubble_read
                .labels()
                .await?
                .iter()
                .all(|label| remaining_labels.contains(label))
        );
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn create_and_fetch_labels_test(fb: FacebookInit) -> Result<()> {
        let initial = Duration::from_hours(30 * 24);
        let grace = Duration::from_hours(6);
        let (ctx, _, _, eph) = bootstrap(fb, initial, grace, BubbleDeletionMode::MarkAndDelete)?;
        let labels = vec!["workspace".to_string(), "debug_version".to_string()];
        // Create a bubble with labels associated to it.
        let bubble = eph.create_bubble(&ctx, None, labels.clone()).await?;
        // Re-opening the bubble from storage.
        let bubble_read = eph.open_bubble(&ctx, bubble.bubble_id()).await?;
        // Validate that the labels in the stored bubble and the retrieved bubble are the same.
        let bubble_labels = bubble.labels().await?;
        let bubble_read_labels = bubble_read.labels().await?;
        assert_eq!(bubble_labels.len(), bubble_read_labels.len());
        assert!(
            bubble_labels
                .iter()
                .all(|label| bubble_read_labels.contains(label))
        );
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn create_and_fetch_active_test(fb: FacebookInit) -> Result<()> {
        let initial = Duration::from_hours(30 * 24);
        let grace = Duration::from_hours(6);
        let (ctx, _, _, eph) = bootstrap(fb, initial, grace, BubbleDeletionMode::MarkAndDelete)?;
        let bubble1 = eph.create_bubble(&ctx, None, vec![]).await?;
        // Ensure a newly created bubble exists in Active status
        assert_eq!(bubble1.expired(), ExpiryStatus::Active);
        // Re-opening the bubble from storage returns the same status
        let bubble1_read = eph.open_bubble(&ctx, bubble1.bubble_id()).await?;
        assert_eq!(bubble1_read.expired(), bubble1.expired());
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn deletion_mode_disabled_test(fb: FacebookInit) -> Result<()> {
        let initial = Duration::from_hours(30 * 24);
        let grace = Duration::from_hours(6);
        // We want an ephemeral store where deletion is disabled.
        let (ctx, _, _, eph) = bootstrap(fb, initial, grace, BubbleDeletionMode::Disabled)?;
        // Create an empty bubble.
        let bubble1 = eph.create_bubble(&ctx, None, vec![]).await?;
        // Attempt to delete the bubble
        let res = eph.delete_bubble(&ctx, bubble1.bubble_id()).await;
        // Since the bubble is deleted, reopening the bubble should
        // throw the "no such bubble" error
        match res {
            Err(e) => match e.downcast_ref::<EphemeralBlobstoreError>() {
                Some(EphemeralBlobstoreError::DeleteBubbleDisabled) => Ok(()),
                _ => Err(anyhow!("Invalid error during bubble deletion")),
            },
            _ => Err(anyhow!(
                "Bubble deletion should be disabled but it is enabled"
            )),
        }
    }

    #[mononoke::fbinit_test]
    async fn deletion_mode_markonly_test(fb: FacebookInit) -> Result<()> {
        let initial = Duration::from_hours(30 * 24);
        let grace = Duration::from_hours(6);
        // We want an ephemeral store where deletion mode is mark only.
        let (ctx, blobstore, repo_blobstore, eph) =
            bootstrap(fb, initial, grace, BubbleDeletionMode::MarkOnly)?;
        // Create a bubble and add data to it.
        let bubble1 = eph.create_bubble(&ctx, None, vec![]).await?;
        let bubble1_repo = bubble1.wrap_repo_blobstore(repo_blobstore.clone());
        bubble1_repo
            .put(
                &ctx,
                String::from("test_key_1"),
                BlobstoreBytes::from_bytes("test data 1"),
            )
            .await?;
        // Add more data to it
        bubble1_repo
            .put(
                &ctx,
                String::from("test_key_2"),
                BlobstoreBytes::from_bytes("test data 2"),
            )
            .await?;
        // Enumerate the blobstore and check the required data is present.
        let enumerated = blobstore
            .enumerate(&ctx, &BlobstoreKeyParam::from(..))
            .await?;
        // Should contain two keys for now
        assert_eq!(enumerated.keys.len(), 2);
        // Delete the bubble
        let deleted = eph.delete_bubble(&ctx, bubble1.bubble_id()).await?;
        // Should be 0 since deletion mode is MarkOnly
        assert_eq!(deleted.keys_deleted, 0);
        // Even though the bubble hasn't been deleted from the backing physical store
        // it should appear as deleted to the user and hence not be accessible.
        let res = eph.open_bubble(&ctx, bubble1.bubble_id()).await;
        // Since the bubble is deleted, reopening the bubble should
        // throw the "no such bubble" error
        match res {
            Err(e) => match e.downcast_ref::<EphemeralBlobstoreError>() {
                Some(EphemeralBlobstoreError::NoSuchBubble(_)) => Ok(()),
                _ => Err(anyhow!("Invalid error post bubble deletion")),
            },
            _ => Err(anyhow!(
                "Bubble expected to be (soft) deleted but it still exists for the user"
            )),
        }
    }

    #[mononoke::fbinit_test]
    async fn delete_empty_bubble_test(fb: FacebookInit) -> Result<()> {
        let initial = Duration::from_hours(30 * 24);
        let grace = Duration::from_hours(6);
        let (ctx, _, _, eph) = bootstrap(fb, initial, grace, BubbleDeletionMode::MarkAndDelete)?;
        // Create an empty bubble.
        let bubble1 = eph.create_bubble(&ctx, None, vec![]).await?;
        // Delete the bubble
        let deleted = eph.delete_bubble(&ctx, bubble1.bubble_id()).await?;
        // Should be 0 since the bubble was empty
        assert_eq!(deleted.keys_deleted, 0);
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn delete_empty_bubble_with_label_test(fb: FacebookInit) -> Result<()> {
        let initial = Duration::from_hours(30 * 24);
        let grace = Duration::from_hours(6);
        let (ctx, _, _, eph) = bootstrap(fb, initial, grace, BubbleDeletionMode::MarkAndDelete)?;
        // Create an empty bubble with labels.
        let labels = vec!["workspace".to_string(), "test".to_string()];
        let bubble1 = eph.create_bubble(&ctx, None, labels).await?;
        // Delete the bubble
        let deleted = eph.delete_bubble(&ctx, bubble1.bubble_id()).await?;
        // Should be 0 since the bubble was empty
        assert_eq!(deleted.keys_deleted, 0);
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn delete_nonempty_bubble_test(fb: FacebookInit) -> Result<()> {
        let initial = Duration::from_hours(30 * 24);
        let grace = Duration::from_hours(6);
        let (ctx, blobstore, repo_blobstore, eph) =
            bootstrap(fb, initial, grace, BubbleDeletionMode::MarkAndDelete)?;
        // Create a bubble and add data to it.
        let bubble1 = eph.create_bubble(&ctx, None, vec![]).await?;
        let bubble1_repo = bubble1.wrap_repo_blobstore(repo_blobstore.clone());
        bubble1_repo
            .put(
                &ctx,
                String::from("test_key_1"),
                BlobstoreBytes::from_bytes("test data 1"),
            )
            .await?;
        // Add more data to it
        bubble1_repo
            .put(
                &ctx,
                String::from("test_key_2"),
                BlobstoreBytes::from_bytes("test data 2"),
            )
            .await?;
        // Add some more data to it
        bubble1_repo
            .put(
                &ctx,
                String::from("test_key_3"),
                BlobstoreBytes::from_bytes("test data 3"),
            )
            .await?;
        bubble1_repo
            .put(
                &ctx,
                String::from("test_key_4"),
                BlobstoreBytes::from_bytes("test data 4"),
            )
            .await?;
        // Enumerate the blobstore and check the required data is present.
        let enumerated = blobstore
            .enumerate(&ctx, &BlobstoreKeyParam::from(..))
            .await?;
        // Should contain four keys for now
        assert_eq!(enumerated.keys.len(), 4);
        // Delete the bubble
        let deleted = eph.delete_bubble(&ctx, bubble1.bubble_id()).await?;
        // Should be 4 based on the input data added
        assert_eq!(deleted.keys_deleted, 4);
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn delete_bubbles_test(fb: FacebookInit) -> Result<()> {
        let initial = Duration::from_hours(30 * 24);
        let grace = Duration::from_hours(6);
        let (ctx, blobstore, repo_blobstore, eph) =
            bootstrap(fb, initial, grace, BubbleDeletionMode::MarkAndDelete)?;
        let empty_bubble = eph.create_bubble(&ctx, None, vec![]).await?;
        let nonempty_bubble = eph.create_bubble(&ctx, None, vec![]).await?;
        let nonempty_repo = nonempty_bubble.wrap_repo_blobstore(repo_blobstore);
        for key in ["test_key_1", "test_key_2"] {
            nonempty_repo
                .put(
                    &ctx,
                    key.to_string(),
                    BlobstoreBytes::from_bytes("test data"),
                )
                .await?;
        }
        let missing_bubble = BubbleId::new(std::num::NonZeroU64::new(99999).unwrap());

        let mut results = eph
            .delete_bubbles(
                &ctx,
                vec![
                    empty_bubble.bubble_id(),
                    nonempty_bubble.bubble_id(),
                    missing_bubble,
                ],
                2,
                DeleteBubblesPolicy::default(),
            )
            .collect::<Vec<_>>()
            .await;
        results.sort_by_key(|(bubble_id, _)| *bubble_id);

        let [(_, empty), (_, nonempty), (_, missing)] = results.as_slice() else {
            panic!(
                "Every requested bubble should be reported, got {} results",
                results.len()
            );
        };
        assert!(
            matches!(empty, Ok(outcome) if outcome.keys_deleted == 0),
            "The empty bubble should be deleted without deleting any keys"
        );
        assert!(
            matches!(nonempty, Ok(outcome) if outcome.keys_deleted == 2),
            "Both keys of the non-empty bubble should be deleted"
        );
        assert!(
            missing.is_err(),
            "Deleting an unknown bubble should fail without affecting the others"
        );
        let enumerated = blobstore
            .enumerate(&ctx, &BlobstoreKeyParam::from(..))
            .await?;
        assert!(enumerated.keys.is_empty(), "No bubble data should remain");
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn reopen_deleted_bubble_test(fb: FacebookInit) -> Result<()> {
        let initial = Duration::from_hours(30 * 24);
        let grace = Duration::from_hours(6);
        let (ctx, _, repo_blobstore, eph) =
            bootstrap(fb, initial, grace, BubbleDeletionMode::MarkAndDelete)?;
        // Create a bubble and add data to it.
        let bubble1 = eph.create_bubble(&ctx, None, vec![]).await?;
        let bubble1_repo = bubble1.wrap_repo_blobstore(repo_blobstore.clone());
        bubble1_repo
            .put(
                &ctx,
                String::from("test_key_1"),
                BlobstoreBytes::from_bytes("test data 1"),
            )
            .await?;
        // Delete the bubble
        eph.delete_bubble(&ctx, bubble1.bubble_id()).await?;
        let res = eph.open_bubble(&ctx, bubble1.bubble_id()).await;
        // Since the bubble is deleted, reopening the bubble should
        // throw the "no such bubble" error
        match res {
            Err(e) => match e.downcast_ref::<EphemeralBlobstoreError>() {
                Some(EphemeralBlobstoreError::NoSuchBubble(_)) => Ok(()),
                _ => Err(anyhow!("Invalid error post bubble deletion")),
            },
            _ => Err(anyhow!("Bubble expected to be deleted but it still exists")),
        }
    }

    #[mononoke::fbinit_test]
    async fn get_expired_bubbles_test(fb: FacebookInit) -> Result<()> {
        // We want immediately expiring bubbles
        let initial = Duration::from_secs(0);
        let grace = Duration::from_secs(0);
        let (ctx, _, _, eph) = bootstrap(fb, initial, grace, BubbleDeletionMode::MarkAndDelete)?;
        // Create an empty bubble that would expire immediately.
        let bubble1 = eph.create_bubble(&ctx, None, vec![]).await?;
        // Validate bubble is created in active state
        assert_eq!(bubble1.expired(), ExpiryStatus::Active);
        // Create an empty bubble that won't expire anytime soon.
        let bubble2 = eph
            .create_bubble(&ctx, Some(Duration::from_secs(10000)), vec![])
            .await?;
        // Validate bubble is created in active state
        assert_eq!(bubble2.expired(), ExpiryStatus::Active);
        // Get expired bubbles
        let res = eph
            .get_expired_bubbles(&ctx, Duration::from_secs(0), 10)
            .await?;
        // Only one bubble should be returned since only one has expired so far
        assert_eq!(res.len(), 1);
        let res_bubble_id = res
            .first()
            .expect("Invalid number of expired bubbles")
            .clone();
        // The first bubble should be the only one that's expired
        assert_eq!(res_bubble_id, bubble1.bubble_id());
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn get_expired_bubbles_with_labels_test(fb: FacebookInit) -> Result<()> {
        // We want immediately expiring bubbles
        let initial = Duration::from_secs(0);
        let grace = Duration::from_secs(0);
        let (ctx, _, _, eph) = bootstrap(fb, initial, grace, BubbleDeletionMode::MarkAndDelete)?;
        // Create an empty bubble that would expire immediately but has labels
        // associated with it.
        let labels = vec!["workspace".to_string(), "test".to_string()];
        eph.create_bubble(&ctx, None, labels).await?;
        // Get expired bubbles
        let res = eph
            .get_expired_bubbles(&ctx, Duration::from_secs(0), 10)
            .await?;
        // Even though there exists one bubble beyond its expiry time, it should
        // not be returned since it has labels associated with it.
        assert_eq!(res.len(), 0);
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn get_expired_bubbles_with_removed_labels_test(fb: FacebookInit) -> Result<()> {
        // We want immediately expiring bubbles
        let initial = Duration::from_secs(0);
        let grace = Duration::from_secs(0);
        let (ctx, _, _, eph) = bootstrap(fb, initial, grace, BubbleDeletionMode::MarkAndDelete)?;
        // Create an empty bubble that would expire immediately but has labels
        // associated with it.
        let labels = vec!["workspace".to_string(), "test".to_string()];
        let bubble = eph.create_bubble(&ctx, None, labels.clone()).await?;
        // Get expired bubbles
        let res = eph
            .get_expired_bubbles(&ctx, Duration::from_secs(0), 10)
            .await?;
        // Even though there exists one bubble beyond its expiry time, it should
        // not be returned since it has labels associated with it.
        assert_eq!(res.len(), 0);
        // Remove the labels associated with the bubble.
        eph.remove_bubble_labels(&ctx, bubble.bubble_id(), labels)
            .await?;
        // Get expired bubbles
        let res = eph
            .get_expired_bubbles(&ctx, Duration::from_secs(0), 10)
            .await?;
        // Now that the labels are removed, we should get the above bubble as
        // an expired bubble.
        assert_eq!(res.len(), 1);
        let res_bubble_id = res.first().expect("Invalid number of expired bubbles");
        assert_eq!(res_bubble_id, &bubble.bubble_id());
        let reopened = eph
            .inner()?
            .open_bubble_raw(&ctx, bubble.bubble_id(), false)
            .await?;
        let error = reopened.get(&ctx, "test_key").await.unwrap_err();
        assert!(matches!(
            error.downcast_ref::<EphemeralBlobstoreError>(),
            Some(EphemeralBlobstoreError::BubbleExpired(_))
        ));
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn add_labels_to_expired_bubble_test(fb: FacebookInit) -> Result<()> {
        // We want immediately expiring bubbles
        let initial = Duration::from_secs(0);
        let grace = Duration::from_secs(0);
        // Create in MarkOnly mode since we want to soft delete to test expiration
        let (ctx, _, _, eph) = bootstrap(fb, initial, grace, BubbleDeletionMode::MarkOnly)?;
        // Create an empty bubble that would expire immediately.
        let bubble = eph.create_bubble(&ctx, None, vec![]).await?;
        // Mark bubble as expired (i.e. soft delete)
        eph.delete_bubble(&ctx, bubble.bubble_id()).await?;
        // Add new labels to the bubble. This operation should fail since adding or
        // removing labels from an expired bubble is not permitted.
        let res = eph
            .add_bubble_labels(
                &ctx,
                bubble.bubble_id(),
                vec!["workspace".to_string(), "test".to_string()],
            )
            .await;
        assert!(res.is_err());
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn remove_labels_from_expired_bubble_test(fb: FacebookInit) -> Result<()> {
        // We want immediately expiring bubbles
        let initial = Duration::from_secs(0);
        let grace = Duration::from_secs(0);
        // Create in MarkOnly mode since we want to soft delete to test expiration
        let (ctx, _, _, eph) = bootstrap(fb, initial, grace, BubbleDeletionMode::MarkOnly)?;
        // Create an empty bubble that would expire immediately.
        let bubble = eph.create_bubble(&ctx, None, vec![]).await?;
        // Mark bubble as expired (i.e. soft delete)
        eph.delete_bubble(&ctx, bubble.bubble_id()).await?;
        let res = eph
            .remove_bubble_labels(
                &ctx,
                bubble.bubble_id(),
                vec!["workspace".to_string(), "test".to_string()],
            )
            .await;
        assert!(res.is_err());
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn get_expired_bubbles_offset_test(fb: FacebookInit) -> Result<()> {
        // We want immediately expiring bubbles
        let initial = Duration::from_secs(0);
        let grace = Duration::from_secs(0);
        let (ctx, _, _, eph) = bootstrap(fb, initial, grace, BubbleDeletionMode::MarkAndDelete)?;
        // Create an empty bubble that would expire immediately.
        let bubble1 = eph.create_bubble(&ctx, None, vec![]).await?;
        // Validate bubble is created in active state
        assert_eq!(bubble1.expired(), ExpiryStatus::Active);
        // Create an empty bubble that won't expire anytime soon.
        let bubble2 = eph
            .create_bubble(&ctx, Some(Duration::from_secs(10000)), vec![])
            .await?;
        // Validate bubble is created in active state
        assert_eq!(bubble2.expired(), ExpiryStatus::Active);
        // Get expired bubbles
        let res = eph
            .get_expired_bubbles(&ctx, Duration::from_secs(1000), 10)
            .await?;
        // No items should be returned since there aren't any bubbles
        // that have been expired for at least the past 1000 seconds
        assert_eq!(res.len(), 0);
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn get_expired_bubbles_markonly_test(fb: FacebookInit) -> Result<()> {
        // We want immediately expiring bubbles
        let initial = Duration::from_secs(0);
        let grace = Duration::from_secs(0);
        // We want an ephemeral store that only marks the bubbles as expired.
        let (ctx, _, _, eph) = bootstrap(fb, initial, grace, BubbleDeletionMode::MarkOnly)?;
        // Create empty bubbles that would expire immediately.
        eph.create_bubble(&ctx, None, vec![]).await?;
        eph.create_bubble(&ctx, None, vec![]).await?;
        eph.create_bubble(&ctx, None, vec![]).await?;
        // Get expired bubbles
        let res = eph
            .get_expired_bubbles(&ctx, Duration::from_secs(0), 10)
            .await?;
        // All 3 bubbles qualify for expiry and currently have their
        // status as ACTIVE, hence should be present in res
        assert_eq!(res.len(), 3);
        // Delete the bubbles in mark-only mode
        for id in res.into_iter() {
            eph.delete_bubble(&ctx, id).await?;
        }
        // The bubbles should now be soft-deleted but still be present in the
        // backing table. However, get_expired_bubbles should not return those
        // bubbles since their status will be EXPIRED.
        let res = eph
            .get_expired_bubbles(&ctx, Duration::from_secs(0), 10)
            .await?;
        assert_eq!(res.len(), 0);
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn get_n_expired_bubbles_test(fb: FacebookInit) -> Result<()> {
        // We want immediately expiring bubbles
        let initial = Duration::from_secs(0);
        let grace = Duration::from_secs(0);
        let (ctx, _, _, eph) = bootstrap(fb, initial, grace, BubbleDeletionMode::MarkAndDelete)?;
        // Create empty bubbles that would expire immediately.
        eph.create_bubble(&ctx, None, vec![]).await?;
        eph.create_bubble(&ctx, None, vec![]).await?;
        eph.create_bubble(&ctx, None, vec![]).await?;
        eph.create_bubble(&ctx, None, vec![]).await?;
        eph.create_bubble(&ctx, None, vec![]).await?;
        // Get expired bubbles
        let res = eph
            .get_expired_bubbles(&ctx, Duration::from_secs(0), 2)
            .await?;
        // Only 2 bubbles should be returned given the input limit of 2
        assert_eq!(res.len(), 2);
        // Get expired bubbles
        let res = eph
            .get_expired_bubbles(&ctx, Duration::from_secs(0), 0)
            .await?;
        // No bubbles should be returned since limit is 0
        assert_eq!(res.len(), 0);
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn reopen_expired_bubble_test(fb: FacebookInit) -> Result<()> {
        // We want immediately expiring bubbles
        let initial = Duration::from_secs(0);
        let grace = Duration::from_secs(0);
        // Using MarkOnly mode since we want to mark the bubble as expired (Soft Delete)
        let (ctx, _, _, eph) = bootstrap(fb, initial, grace, BubbleDeletionMode::MarkOnly)?;
        // Create an empty bubble that would expire immediately.
        let bubble1 = eph.create_bubble(&ctx, None, vec![]).await?;
        // Mark the bubble as expired
        eph.delete_bubble(&ctx, bubble1.bubble_id()).await?;
        // Opening the expired bubble should give a
        // "No such bubble" error
        let res = eph.open_bubble(&ctx, bubble1.bubble_id()).await;
        match res {
            Err(e) => match e.downcast_ref::<EphemeralBlobstoreError>() {
                Some(EphemeralBlobstoreError::NoSuchBubble(_)) => Ok(()),
                _ => Err(anyhow!("Invalid error post bubble deletion")),
            },
            _ => Err(anyhow!("Bubble expected to be deleted but it still exists")),
        }
    }

    #[mononoke::fbinit_test]
    async fn reopen_expired_bubble_with_labels_test(fb: FacebookInit) -> Result<()> {
        // We want immediately expiring bubbles
        let initial = Duration::from_secs(0);
        let grace = Duration::from_secs(0);
        let (ctx, _, repo_blobstore, eph) =
            bootstrap(fb, initial, grace, BubbleDeletionMode::MarkAndDelete)?;
        // Create an empty bubble with labels that would expire immediately.
        let labels = vec!["workspace".to_string()];
        let bubble1 = eph.create_bubble(&ctx, None, labels).await?;
        let blobstore = bubble1.wrap_repo_blobstore(repo_blobstore.clone());
        blobstore
            .put(
                &ctx,
                "test_key".to_string(),
                BlobstoreBytes::from_bytes("test data"),
            )
            .await?;
        let opened_bubble = eph.open_bubble(&ctx, bubble1.bubble_id()).await?;
        // Bubble should be reopened successfully since even though its expired by time
        // ,having labels associated with it should mark it as active.
        assert_eq!(opened_bubble.bubble_id(), bubble1.bubble_id());
        assert_eq!(opened_bubble.labels().await?, bubble1.labels().await?);
        let blobstore = opened_bubble.wrap_repo_blobstore(repo_blobstore);
        assert!(matches!(
            blobstore.is_present(&ctx, "test_key").await?,
            BlobstoreIsPresent::Present
        ));
        let data = blobstore.get(&ctx, "test_key").await?.unwrap().into_bytes();
        assert_eq!(data.as_bytes().as_ref(), b"test data");
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn read_expired_bubble_without_labels_test(fb: FacebookInit) -> Result<()> {
        let (ctx, _, _, eph) = bootstrap(
            fb,
            Duration::ZERO,
            Duration::ZERO,
            BubbleDeletionMode::MarkOnly,
        )?;
        let bubble = eph.create_bubble(&ctx, None, vec![]).await?;
        let error = bubble.get(&ctx, "test_key").await.unwrap_err();
        assert!(matches!(
            error.downcast_ref::<EphemeralBlobstoreError>(),
            Some(EphemeralBlobstoreError::BubbleExpired(_))
        ));
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn read_marked_expired_bubble_with_labels_test(fb: FacebookInit) -> Result<()> {
        let (ctx, _, _, eph) = bootstrap(
            fb,
            Duration::from_hours(1),
            Duration::ZERO,
            BubbleDeletionMode::MarkOnly,
        )?;
        let bubble = eph
            .create_bubble(&ctx, None, vec!["workspace".to_string()])
            .await?;
        eph.delete_bubble(&ctx, bubble.bubble_id()).await?;
        let reopened = eph
            .inner()?
            .open_bubble_raw(&ctx, bubble.bubble_id(), false)
            .await?;
        assert_eq!(reopened.labels().await?, vec!["workspace".to_string()]);
        let error = reopened.get(&ctx, "test_key").await.unwrap_err();
        assert!(matches!(
            error.downcast_ref::<EphemeralBlobstoreError>(),
            Some(EphemeralBlobstoreError::BubbleExpired(_))
        ));
        Ok(())
    }

    // Tests for lifetime extension logic
    #[mononoke::fbinit_test]
    async fn extend_bubble_ttl_with_longer_duration_test(fb: FacebookInit) -> Result<()> {
        let initial = Duration::from_mins(1); // 1 minute initial lifespan
        let grace = Duration::from_secs(30);
        let (ctx, _, _, eph) = bootstrap(fb, initial, grace, BubbleDeletionMode::MarkAndDelete)?;

        // Create a bubble
        let bubble = eph.create_bubble(&ctx, None, vec![]).await?;
        let bubble_id = bubble.bubble_id();

        // Extend TTL with a longer duration (2 minutes)
        let result = eph
            .extend_bubble_ttl(&ctx, bubble_id, Some(Duration::from_mins(2)))
            .await?;

        // Should return Extended with the new timestamp
        match result {
            ExtendBubbleTtlOutcome::Extended(timestamp) => {
                // The new expiration should be approximately 2 minutes from now
                let now = DateTime::now();
                let expected_expiry = now + to_chrono(Duration::from_mins(2));
                let actual_expiry: DateTime = timestamp.into();

                // Allow for some time difference due to test execution time
                let actual_chrono = actual_expiry.into_chrono();
                let expected_chrono = expected_expiry.into_chrono();
                let diff_abs = if actual_chrono > expected_chrono {
                    actual_chrono - expected_chrono
                } else {
                    expected_chrono - actual_chrono
                };
                assert!(
                    diff_abs < to_chrono(Duration::from_secs(5)),
                    "Expiry time should be close to expected"
                );
            }
            ExtendBubbleTtlOutcome::NotChanged(_) => {
                return Err(anyhow!(
                    "Expected TTL to be extended but it was not changed"
                ));
            }
        }

        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn extend_bubble_ttl_with_shorter_duration_test(fb: FacebookInit) -> Result<()> {
        let initial = Duration::from_mins(2); // 2 minutes initial lifespan
        let grace = Duration::from_secs(30);
        let (ctx, _, _, eph) = bootstrap(fb, initial, grace, BubbleDeletionMode::MarkAndDelete)?;

        // Create a bubble
        let bubble = eph.create_bubble(&ctx, None, vec![]).await?;
        let bubble_id = bubble.bubble_id();
        // `Bubble::expires_at` includes the grace period; the stored expiry does not.
        let original_expiry = Timestamp::from(bubble.expires_at() - to_chrono(grace));

        // Try to extend TTL with a shorter duration (30 seconds)
        let result = eph
            .extend_bubble_ttl(&ctx, bubble_id, Some(Duration::from_secs(30)))
            .await?;

        // Should return NotChanged since the requested duration is shorter than remaining time
        match result {
            ExtendBubbleTtlOutcome::NotChanged(timestamp) => {
                assert_eq!(
                    timestamp, original_expiry,
                    "Expiry time should be the original expiry time"
                );
            }
            ExtendBubbleTtlOutcome::Extended(_) => {
                return Err(anyhow!(
                    "Expected TTL to remain unchanged but it was extended"
                ));
            }
        }

        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn extend_bubble_ttl_without_duration_test(fb: FacebookInit) -> Result<()> {
        let initial = Duration::from_mins(1); // 1 minute initial lifespan
        let grace = Duration::from_secs(30);
        let (ctx, _, _, eph) = bootstrap(fb, initial, grace, BubbleDeletionMode::MarkAndDelete)?;

        // Create a bubble
        let bubble = eph.create_bubble(&ctx, None, vec![]).await?;
        let bubble_id = bubble.bubble_id();

        // Wait a bit to let some time pass
        tokio::time::sleep(Duration::from_millis(100)).await;

        // Extend TTL without specifying duration (should reset to default or keep current, whichever is greater)
        let result = eph.extend_bubble_ttl(&ctx, bubble_id, None).await?;

        // Should return Extended since we're resetting to the default lifetime
        match result {
            ExtendBubbleTtlOutcome::Extended(timestamp) => {
                // The new expiration should be approximately 1 minute from now (default lifetime)
                let now = DateTime::now();
                let expected_expiry = now + to_chrono(Duration::from_mins(1));
                let actual_expiry: DateTime = timestamp.into();

                // Allow for some time difference due to test execution time
                let actual_chrono = actual_expiry.into_chrono();
                let expected_chrono = expected_expiry.into_chrono();
                let diff = if actual_chrono > expected_chrono {
                    actual_chrono - expected_chrono
                } else {
                    expected_chrono - actual_chrono
                };
                assert!(
                    diff < to_chrono(Duration::from_secs(5)),
                    "Expiry time should be close to expected"
                );
            }
            ExtendBubbleTtlOutcome::NotChanged(_) => {
                // This could happen if the remaining time is already greater than the default
                // This is also a valid outcome
            }
        }

        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn extend_bubble_ttl_expired_bubble_test(fb: FacebookInit) -> Result<()> {
        let initial = Duration::from_secs(0); // Immediately expiring bubble
        let grace = Duration::from_secs(0);
        let (ctx, _, _, eph) = bootstrap(fb, initial, grace, BubbleDeletionMode::MarkOnly)?;

        // Create a bubble that expires immediately
        let bubble = eph.create_bubble(&ctx, None, vec![]).await?;
        let bubble_id = bubble.bubble_id();

        // Mark the bubble as expired
        eph.delete_bubble(&ctx, bubble_id).await?;

        // Try to extend TTL of the expired bubble
        let result = eph
            .extend_bubble_ttl(&ctx, bubble_id, Some(Duration::from_mins(1)))
            .await;

        // Should return an error since the bubble is expired
        match result {
            Err(e) => match e.downcast_ref::<EphemeralBlobstoreError>() {
                Some(EphemeralBlobstoreError::NoSuchBubble(_)) => Ok(()),
                _ => Err(anyhow!(
                    "Expected NoSuchBubble error but got different error"
                )),
            },
            Ok(_) => Err(anyhow!(
                "Expected error when extending TTL of expired bubble"
            )),
        }
    }

    #[mononoke::fbinit_test]
    async fn extend_bubble_ttl_nonexistent_bubble_test(fb: FacebookInit) -> Result<()> {
        let initial = Duration::from_mins(1);
        let grace = Duration::from_secs(30);
        let (ctx, _, _, eph) = bootstrap(fb, initial, grace, BubbleDeletionMode::MarkAndDelete)?;

        // Try to extend TTL of a non-existent bubble
        let fake_bubble_id = BubbleId::new(std::num::NonZeroU64::new(99999).unwrap());
        let result = eph
            .extend_bubble_ttl(&ctx, fake_bubble_id, Some(Duration::from_mins(1)))
            .await;

        // Should return an error since the bubble doesn't exist
        match result {
            Err(e) => match e.downcast_ref::<EphemeralBlobstoreError>() {
                Some(EphemeralBlobstoreError::NoSuchBubble(_)) => Ok(()),
                _ => Err(anyhow!(
                    "Expected NoSuchBubble error but got different error"
                )),
            },
            Ok(_) => Err(anyhow!(
                "Expected error when extending TTL of non-existent bubble"
            )),
        }
    }

    #[mononoke::fbinit_test]
    async fn extend_bubble_ttl_with_labels_test(fb: FacebookInit) -> Result<()> {
        let initial = Duration::from_mins(1);
        let grace = Duration::from_secs(30);
        let (ctx, _, _, eph) = bootstrap(fb, initial, grace, BubbleDeletionMode::MarkAndDelete)?;

        // Create a bubble with labels
        let labels = vec!["test".to_string(), "workspace".to_string()];
        let bubble = eph.create_bubble(&ctx, None, labels.clone()).await?;
        let bubble_id = bubble.bubble_id();

        // Extend TTL with a longer duration
        let result = eph
            .extend_bubble_ttl(&ctx, bubble_id, Some(Duration::from_mins(2)))
            .await?;

        // Should return Extended
        match result {
            ExtendBubbleTtlOutcome::Extended(_) => {
                // Verify the bubble can still be opened and has the same labels
                let reopened_bubble = eph.open_bubble(&ctx, bubble_id).await?;
                assert_eq!(reopened_bubble.labels().await?, labels);
            }
            ExtendBubbleTtlOutcome::NotChanged(_) => {
                return Err(anyhow!("Expected TTL to be extended"));
            }
        }

        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn extend_bubble_ttl_multiple_times_test(fb: FacebookInit) -> Result<()> {
        let initial = Duration::from_mins(1);
        let grace = Duration::from_secs(30);
        let (ctx, _, _, eph) = bootstrap(fb, initial, grace, BubbleDeletionMode::MarkAndDelete)?;

        // Create a bubble
        let bubble = eph.create_bubble(&ctx, None, vec![]).await?;
        let bubble_id = bubble.bubble_id();

        // First extension
        let result1 = eph
            .extend_bubble_ttl(&ctx, bubble_id, Some(Duration::from_mins(2)))
            .await?;
        assert!(matches!(result1, ExtendBubbleTtlOutcome::Extended(_)));

        // Second extension with even longer duration
        let result2 = eph
            .extend_bubble_ttl(&ctx, bubble_id, Some(Duration::from_mins(3)))
            .await?;
        assert!(matches!(result2, ExtendBubbleTtlOutcome::Extended(_)));

        // Third extension with shorter duration (should not change)
        let result3 = eph
            .extend_bubble_ttl(&ctx, bubble_id, Some(Duration::from_mins(1)))
            .await?;
        assert!(matches!(result3, ExtendBubbleTtlOutcome::NotChanged(_)));

        // Forth extension with even shorter duration (should not change)
        let result4 = eph
            .extend_bubble_ttl(&ctx, bubble_id, Some(Duration::from_secs(0)))
            .await?;
        assert!(matches!(result4, ExtendBubbleTtlOutcome::NotChanged(_)));

        // Verify bubble is still accessible
        let reopened_bubble = eph.open_bubble(&ctx, bubble_id).await?;
        assert_eq!(reopened_bubble.bubble_id(), bubble_id);

        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn extend_bubble_ttl_outcome_timestamps_test(fb: FacebookInit) -> Result<()> {
        let initial = Duration::from_mins(1);
        let grace = Duration::from_secs(30);
        let (ctx, _, _, eph) = bootstrap(fb, initial, grace, BubbleDeletionMode::MarkAndDelete)?;

        // Create a bubble
        let bubble = eph.create_bubble(&ctx, None, vec![]).await?;
        let bubble_id = bubble.bubble_id();

        // Get the original expiration time (approximately)
        let now_before = DateTime::now();

        // Extend with a longer duration
        let result = eph
            .extend_bubble_ttl(&ctx, bubble_id, Some(Duration::from_mins(2)))
            .await?;

        match result {
            ExtendBubbleTtlOutcome::Extended(new_timestamp) => {
                let new_expiry: DateTime = new_timestamp.into();
                let expected_expiry = now_before + to_chrono(Duration::from_mins(2));

                // The new expiry should be approximately 2 minutes from the original time
                let new_expiry_chrono = new_expiry.into_chrono();
                let expected_expiry_chrono = expected_expiry.into_chrono();
                let diff = if new_expiry_chrono > expected_expiry_chrono {
                    new_expiry_chrono - expected_expiry_chrono
                } else {
                    expected_expiry_chrono - new_expiry_chrono
                };
                assert!(
                    diff < to_chrono(Duration::from_secs(5)),
                    "New expiry time should be close to expected"
                );
            }
            ExtendBubbleTtlOutcome::NotChanged(_) => {
                return Err(anyhow!("Expected TTL to be extended"));
            }
        }

        // Now try with a shorter duration
        let result2 = eph
            .extend_bubble_ttl(&ctx, bubble_id, Some(Duration::from_secs(30)))
            .await?;

        match result2 {
            ExtendBubbleTtlOutcome::NotChanged(unchanged_timestamp) => {
                // The timestamp should be the same as the previous extension
                if let ExtendBubbleTtlOutcome::Extended(prev_timestamp) = result {
                    assert_eq!(
                        unchanged_timestamp, prev_timestamp,
                        "Timestamp should remain the same when not extended"
                    );
                }
            }
            ExtendBubbleTtlOutcome::Extended(_) => {
                return Err(anyhow!("Expected TTL to remain unchanged"));
            }
        }

        Ok(())
    }

    #[derive(Debug)]
    enum UnlinkFault {
        KeyVanishesAfterListing,
        UnlinkFails,
        UnlinkFailsOnce,
        SetExpiryFails,
        SetExpiryAndIsPresentFail,
    }

    #[derive(Debug)]
    struct FaultyBlobstore {
        inner: Arc<dyn BlobstoreEnumerableWithExpiry>,
        fault: UnlinkFault,
        unlink_attempts: Mutex<HashMap<String, usize>>,
    }

    impl FaultyBlobstore {
        fn record_unlink_attempt(&self, key: &str) -> usize {
            let mut unlink_attempts = self.unlink_attempts.lock().expect("lock poisoned");
            let attempts = unlink_attempts.entry(key.to_string()).or_default();
            *attempts += 1;
            *attempts
        }

        fn max_unlink_attempts(&self) -> Option<usize> {
            self.unlink_attempts
                .lock()
                .expect("lock poisoned")
                .values()
                .copied()
                .max()
        }
    }

    impl fmt::Display for FaultyBlobstore {
        fn fmt(&self, fmt: &mut fmt::Formatter) -> fmt::Result {
            write!(fmt, "FaultyBlobstore<{}>", self.inner)
        }
    }

    #[async_trait]
    impl Blobstore for FaultyBlobstore {
        async fn get<'a>(
            &'a self,
            ctx: &'a CoreContext,
            key: &'a str,
        ) -> Result<Option<BlobstoreGetData>> {
            self.inner.get(ctx, key).await
        }

        async fn is_present<'a>(
            &'a self,
            ctx: &'a CoreContext,
            key: &'a str,
        ) -> Result<BlobstoreIsPresent> {
            match self.fault {
                UnlinkFault::SetExpiryAndIsPresentFail => {
                    Err(anyhow!("Injected is_present failure for {key}"))
                }
                _ => self.inner.is_present(ctx, key).await,
            }
        }

        async fn put_explicit<'a>(
            &'a self,
            ctx: &'a CoreContext,
            key: String,
            value: BlobstoreBytes,
            put_behaviour: PutBehaviour,
        ) -> Result<OverwriteStatus> {
            self.inner
                .put_explicit(ctx, key, value, put_behaviour)
                .await
        }

        async fn put_with_status<'a>(
            &'a self,
            ctx: &'a CoreContext,
            key: String,
            value: BlobstoreBytes,
        ) -> Result<OverwriteStatus> {
            self.inner.put_with_status(ctx, key, value).await
        }

        async fn unlink<'a>(&'a self, ctx: &'a CoreContext, key: &'a str) -> Result<()> {
            let attempt = self.record_unlink_attempt(key);
            match self.fault {
                UnlinkFault::KeyVanishesAfterListing
                | UnlinkFault::SetExpiryFails
                | UnlinkFault::SetExpiryAndIsPresentFail => self.inner.unlink(ctx, key).await,
                UnlinkFault::UnlinkFails => Err(anyhow!("Injected unlink failure for {key}")),
                UnlinkFault::UnlinkFailsOnce if attempt == 1 => {
                    Err(anyhow!("Injected first unlink failure for {key}"))
                }
                UnlinkFault::UnlinkFailsOnce => self.inner.unlink(ctx, key).await,
            }
        }
    }

    #[async_trait]
    impl BlobstoreWithExpiry for FaultyBlobstore {
        async fn put_with_expiry<'a>(
            &'a self,
            ctx: &'a CoreContext,
            key: String,
            value: BlobstoreBytes,
            put_behaviour: Option<PutBehaviour>,
            expiry: BlobExpiry,
        ) -> Result<OverwriteStatus> {
            self.inner
                .put_with_expiry(ctx, key, value, put_behaviour, expiry)
                .await
        }

        async fn set_expiry<'a>(
            &'a self,
            ctx: &'a CoreContext,
            key: &'a str,
            expiry: BlobExpiry,
        ) -> Result<()> {
            match self.fault {
                UnlinkFault::SetExpiryFails | UnlinkFault::SetExpiryAndIsPresentFail => {
                    Err(anyhow!("Injected expiry update failure for {key}"))
                }
                _ => self.inner.set_expiry(ctx, key, expiry).await,
            }
        }
    }

    #[async_trait]
    impl BlobstoreKeySource for FaultyBlobstore {
        async fn enumerate<'a>(
            &'a self,
            ctx: &'a CoreContext,
            range: &'a BlobstoreKeyParam,
        ) -> Result<BlobstoreEnumerationData> {
            let enumeration = self.inner.enumerate(ctx, range).await?;
            if let UnlinkFault::KeyVanishesAfterListing = self.fault
                && let Some(key) = enumeration.keys.iter().next()
            {
                self.inner.unlink(ctx, key).await?;
            }
            Ok(enumeration)
        }
    }

    async fn bubble_with_keys_in_faulty_store(
        fb: FacebookInit,
        fault: UnlinkFault,
    ) -> Result<(
        CoreContext,
        Arc<dyn BlobstoreEnumerableWithExpiry>,
        RepoEphemeralStore,
        BubbleId,
        Arc<FaultyBlobstore>,
    )> {
        let initial = Duration::from_hours(30 * 24);
        let grace = Duration::from_hours(6);
        let (ctx, blobstore, repo_blobstore, _) =
            bootstrap(fb, initial, grace, BubbleDeletionMode::MarkAndDelete)?;
        let faulty = Arc::new(FaultyBlobstore {
            inner: blobstore.clone(),
            fault,
            unlink_attempts: Mutex::new(HashMap::new()),
        });
        let eph = RepoEphemeralStoreBuilder::with_sqlite_in_memory()?.build_with_expiry(
            REPO_ZERO,
            faulty.clone(),
            initial,
            grace,
            BubbleDeletionMode::MarkAndDelete,
        );
        let bubble = eph.create_bubble(&ctx, None, vec![]).await?;
        let bubble_repo = bubble.wrap_repo_blobstore(repo_blobstore);
        for i in 1..=3 {
            bubble_repo
                .put(
                    &ctx,
                    format!("test_key_{i}"),
                    BlobstoreBytes::from_bytes(format!("test data {i}")),
                )
                .await?;
        }
        Ok((ctx, blobstore, eph, bubble.bubble_id(), faulty))
    }

    #[mononoke::fbinit_test]
    async fn delete_bubble_with_key_vanished_after_listing_test(fb: FacebookInit) -> Result<()> {
        let (ctx, blobstore, eph, bubble_id, _) =
            bubble_with_keys_in_faulty_store(fb, UnlinkFault::KeyVanishesAfterListing).await?;

        let deleted = eph.delete_bubble(&ctx, bubble_id).await?;

        assert_eq!(
            deleted,
            DeleteBubbleOutcome {
                keys_deleted: 2,
                keys_already_deleted: 1,
            },
            "The key that vanished after listing should be counted as already deleted"
        );
        let enumerated = blobstore
            .enumerate(&ctx, &BlobstoreKeyParam::from(..))
            .await?;
        assert!(
            enumerated.keys.is_empty(),
            "No keys should remain after deleting the bubble"
        );
        let err = eph
            .open_bubble(&ctx, bubble_id)
            .await
            .expect_err("Bubble should no longer exist after deletion");
        assert!(
            matches!(
                err.downcast_ref::<EphemeralBlobstoreError>(),
                Some(EphemeralBlobstoreError::NoSuchBubble(_))
            ),
            "Reopening a deleted bubble should fail with NoSuchBubble"
        );
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn delete_bubble_with_failing_unlink_test(fb: FacebookInit) -> Result<()> {
        let (ctx, blobstore, eph, bubble_id, faulty) =
            bubble_with_keys_in_faulty_store(fb, UnlinkFault::UnlinkFails).await?;

        let result = eph.delete_bubble(&ctx, bubble_id).await;

        assert!(
            result.is_err(),
            "Unlink failures for keys that are still present should fail the deletion"
        );
        assert_eq!(
            faulty.max_unlink_attempts(),
            Some(1),
            "Without a retry policy every key should be unlinked at most once"
        );
        let enumerated = blobstore
            .enumerate(&ctx, &BlobstoreKeyParam::from(..))
            .await?;
        assert_eq!(
            enumerated.keys.len(),
            3,
            "All keys should remain when unlinking them fails"
        );
        Ok(())
    }

    fn retrying_unlink_policy(max_attempts: usize) -> DeleteBubblesPolicy {
        DeleteBubblesPolicy {
            max_bubbles_per_sec: None,
            unlink_retry: Some(UnlinkRetry {
                max_attempts: NonZeroUsize::new(max_attempts)
                    .expect("max_attempts should be positive"),
                initial_delay: Duration::from_millis(1),
                max_delay: Duration::from_millis(10),
            }),
        }
    }

    #[mononoke::fbinit_test]
    async fn delete_bubbles_retries_failed_unlinks_test(fb: FacebookInit) -> Result<()> {
        let (ctx, blobstore, eph, bubble_id, faulty) =
            bubble_with_keys_in_faulty_store(fb, UnlinkFault::UnlinkFailsOnce).await?;

        let results = eph
            .delete_bubbles(&ctx, vec![bubble_id], 1, retrying_unlink_policy(3))
            .collect::<Vec<_>>()
            .await;

        let [(_, Ok(outcome))] = results.as_slice() else {
            panic!(
                "The bubble should be deleted once its failed unlinks are retried, got {results:?}"
            );
        };
        assert_eq!(
            *outcome,
            DeleteBubbleOutcome {
                keys_deleted: 3,
                keys_already_deleted: 0,
            },
            "Every key should be unlinked by its retry"
        );
        assert_eq!(
            faulty.max_unlink_attempts(),
            Some(2),
            "Each key should succeed on its second attempt"
        );
        let enumerated = blobstore
            .enumerate(&ctx, &BlobstoreKeyParam::from(..))
            .await?;
        assert!(
            enumerated.keys.is_empty(),
            "No keys should remain after the retries succeed"
        );
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn delete_bubbles_without_retry_fails_on_transient_unlink_failure_test(
        fb: FacebookInit,
    ) -> Result<()> {
        let (ctx, blobstore, eph, bubble_id, faulty) =
            bubble_with_keys_in_faulty_store(fb, UnlinkFault::UnlinkFailsOnce).await?;

        let results = eph
            .delete_bubbles(&ctx, vec![bubble_id], 1, DeleteBubblesPolicy::default())
            .collect::<Vec<_>>()
            .await;

        assert!(
            matches!(results.as_slice(), [(_, Err(_))]),
            "Without a retry policy a single unlink failure should fail the deletion, got {results:?}"
        );
        assert_eq!(
            faulty.max_unlink_attempts(),
            Some(1),
            "Without a retry policy no key should be unlinked twice"
        );
        let enumerated = blobstore
            .enumerate(&ctx, &BlobstoreKeyParam::from(..))
            .await?;
        assert!(
            !enumerated.keys.is_empty(),
            "Keys whose unlink failed should remain"
        );
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn delete_bubbles_gives_up_after_max_unlink_attempts_test(
        fb: FacebookInit,
    ) -> Result<()> {
        let (ctx, blobstore, eph, bubble_id, faulty) =
            bubble_with_keys_in_faulty_store(fb, UnlinkFault::UnlinkFails).await?;

        let results = eph
            .delete_bubbles(&ctx, vec![bubble_id], 1, retrying_unlink_policy(3))
            .collect::<Vec<_>>()
            .await;

        assert!(
            matches!(results.as_slice(), [(_, Err(_))]),
            "The deletion should fail once a key runs out of unlink attempts, got {results:?}"
        );
        assert_eq!(
            faulty.max_unlink_attempts(),
            Some(3),
            "No key should be unlinked more than the 3 allowed attempts"
        );
        let enumerated = blobstore
            .enumerate(&ctx, &BlobstoreKeyParam::from(..))
            .await?;
        assert_eq!(
            enumerated.keys.len(),
            3,
            "All keys should remain when every unlink attempt fails"
        );
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn delete_bubbles_respects_bubble_rate_limit_test(fb: FacebookInit) -> Result<()> {
        let initial = Duration::from_hours(30 * 24);
        let grace = Duration::from_hours(6);
        let (ctx, blobstore, repo_blobstore, eph) =
            bootstrap(fb, initial, grace, BubbleDeletionMode::MarkAndDelete)?;
        let bubble_ids = try_join_all((1..=5).map(|i| {
            let eph = &eph;
            let ctx = &ctx;
            let repo_blobstore = repo_blobstore.clone();
            async move {
                let bubble = eph.create_bubble(ctx, None, vec![]).await?;
                bubble
                    .wrap_repo_blobstore(repo_blobstore)
                    .put(
                        ctx,
                        format!("test_key_{i}"),
                        BlobstoreBytes::from_bytes(format!("test data {i}")),
                    )
                    .await?;
                anyhow::Ok(bubble.bubble_id())
            }
        }))
        .await?;
        let policy = DeleteBubblesPolicy {
            max_bubbles_per_sec: NonZeroU32::new(20),
            unlink_retry: None,
        };

        let started = Instant::now();
        let results = eph
            .delete_bubbles(&ctx, bubble_ids, 5, policy)
            .collect::<Vec<_>>()
            .await;
        let elapsed = started.elapsed();

        assert_eq!(
            results.len(),
            5,
            "Every requested bubble should be reported"
        );
        assert!(
            results
                .iter()
                .all(|(_, result)| matches!(result, Ok(outcome) if outcome.keys_deleted == 1)),
            "Every bubble should be deleted with its key under the rate limit, got {results:?}"
        );
        assert!(
            elapsed >= Duration::from_millis(190),
            "At 20 bubbles/s with a burst of 1, the 5th bubble cannot start before 200ms even with concurrency 5 (a burst of 2 would allow 150ms), took {elapsed:?}"
        );
        let enumerated = blobstore
            .enumerate(&ctx, &BlobstoreKeyParam::from(..))
            .await?;
        assert!(enumerated.keys.is_empty(), "No bubble data should remain");
        Ok(())
    }

    fn with_ttl_rollout<'a, T: 'a>(
        ttl_rollout: bool,
        fut: impl Future<Output = Result<T>> + Send + 'a,
    ) -> impl Future<Output = Result<T>> + 'a {
        with_just_knobs_async(
            JustKnobsInMemory::new(HashMap::from([(
                BLOB_TTL_ROLLOUT_JK.to_string(),
                KnobVal::Bool(ttl_rollout),
            )])),
            fut.boxed(),
        )
    }

    async fn is_ttl_bubble_in_db(
        ctx: &CoreContext,
        eph: &RepoEphemeralStore,
        bubble_id: BubbleId,
    ) -> Result<Option<bool>> {
        let rows = SelectBubbleById::query(
            &eph.inner()?.connections.read_master_connection,
            ctx.sql_query_telemetry(),
            &bubble_id,
        )
        .await?;
        Ok(rows.into_iter().next().map(|row| row.3))
    }

    async fn bubble_with_test_key(
        ctx: &CoreContext,
        eph: &RepoEphemeralStore,
        repo_blobstore: &RepoBlobstore,
    ) -> Result<BubbleId> {
        let bubble = eph.create_bubble(ctx, None, vec![]).await?;
        bubble
            .wrap_repo_blobstore(repo_blobstore.clone())
            .put(
                ctx,
                "test_key".to_string(),
                BlobstoreBytes::from_bytes("test data"),
            )
            .await?;
        Ok(bubble.bubble_id())
    }

    async fn expire_bubble_in_db(
        ctx: &CoreContext,
        eph: &RepoEphemeralStore,
        bubble_id: BubbleId,
    ) -> Result<()> {
        UpdateBubbleExpiration::query(
            &eph.inner()?.connections.write_connection,
            ctx.sql_query_telemetry(),
            &Timestamp::from(DateTime::now() - to_chrono(Duration::from_hours(24))),
            &bubble_id,
        )
        .await?;
        Ok(())
    }

    async fn delete_bubbles_with(
        ctx: &CoreContext,
        eph: &RepoEphemeralStore,
        bubble_ids: Vec<BubbleId>,
        policy: DeleteBubblesPolicy,
    ) -> Result<HashMap<BubbleId, DeleteBubbleOutcome>> {
        eph.delete_bubbles(ctx, bubble_ids, 2, policy)
            .map(|(bubble_id, result)| result.map(|outcome| (bubble_id, outcome)))
            .try_collect()
            .await
    }

    #[mononoke::fbinit_test]
    async fn get_expired_bubbles_skips_ttl_bubbles_test(fb: FacebookInit) -> Result<()> {
        for mode in [
            BubbleDeletionMode::MarkAndDelete,
            BubbleDeletionMode::MarkOnly,
        ] {
            let (ctx, _, _, eph) =
                bootstrap(fb, Duration::from_secs(0), Duration::from_secs(0), mode)?;
            let ttl_bubble_id = with_ttl_rollout(true, async {
                Ok(eph.create_bubble(&ctx, None, vec![]).await?.bubble_id())
            })
            .await?;
            let regular_bubble_id = with_ttl_rollout(false, async {
                Ok(eph.create_bubble(&ctx, None, vec![]).await?.bubble_id())
            })
            .await?;

            let expired = eph
                .get_expired_bubbles(&ctx, Duration::from_secs(0), 10)
                .await?;

            assert!(
                !expired.contains(&ttl_bubble_id),
                "GC should not list an expired TTL bubble in {mode:?} mode"
            );
            assert_eq!(
                expired,
                vec![regular_bubble_id],
                "GC should list the expired regular bubble in {mode:?} mode"
            );
        }
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn gc_leaves_expired_ttl_bubble_rows_and_blobs_test(fb: FacebookInit) -> Result<()> {
        let (ctx, blobstore, repo_blobstore, eph) = bootstrap(
            fb,
            Duration::from_hours(24),
            Duration::from_secs(0),
            BubbleDeletionMode::MarkAndDelete,
        )?;
        let bubble_id =
            with_ttl_rollout(true, bubble_with_test_key(&ctx, &eph, &repo_blobstore)).await?;
        expire_bubble_in_db(&ctx, &eph, bubble_id).await?;

        let expired = eph
            .get_expired_bubbles(&ctx, Duration::from_secs(0), 10)
            .await?;
        let outcomes =
            delete_bubbles_with(&ctx, &eph, expired, DeleteBubblesPolicy::default()).await?;

        assert!(
            outcomes.is_empty(),
            "GC should not delete the TTL bubble, got {outcomes:?}"
        );
        let bubble = eph.inner()?.open_bubble_raw(&ctx, bubble_id, false).await?;
        assert!(
            bubble.blob_ttl_enabled(),
            "The TTL bubble's row should still be there"
        );
        assert_eq!(
            bubble.expired(),
            ExpiryStatus::Active,
            "GC should not mark the TTL bubble as expired"
        );
        let enumerated = blobstore
            .enumerate(&ctx, &BlobstoreKeyParam::from(..))
            .await?;
        assert_eq!(
            enumerated.keys.len(),
            1,
            "The TTL bubble's blob should be left for Manifold to expire"
        );
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn admin_delete_removes_ttl_bubble_test(fb: FacebookInit) -> Result<()> {
        let (ctx, blobstore, repo_blobstore, eph) = bootstrap(
            fb,
            Duration::from_hours(24),
            Duration::from_hours(6),
            BubbleDeletionMode::MarkAndDelete,
        )?;
        let bubble_id =
            with_ttl_rollout(true, bubble_with_test_key(&ctx, &eph, &repo_blobstore)).await?;

        let outcome = eph.delete_bubble(&ctx, bubble_id).await?;

        assert_eq!(
            outcome,
            DeleteBubbleOutcome {
                keys_deleted: 1,
                keys_already_deleted: 0,
            },
            "Deleting a TTL bubble by id should unlink its blob"
        );
        let enumerated = blobstore
            .enumerate(&ctx, &BlobstoreKeyParam::from(..))
            .await?;
        assert!(enumerated.keys.is_empty(), "No bubble data should remain");
        let err = eph
            .open_bubble_raw(&ctx, bubble_id)
            .await
            .expect_err("The TTL bubble's rows should be deleted");
        assert!(
            matches!(
                err.downcast_ref::<EphemeralBlobstoreError>(),
                Some(EphemeralBlobstoreError::NoSuchBubble(_))
            ),
            "Opening the deleted TTL bubble should fail with NoSuchBubble, got {err:#}"
        );
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn create_bubble_marks_ttl_bubble_when_rollout_passes_test(
        fb: FacebookInit,
    ) -> Result<()> {
        let (ctx, _blobstore, _repo_blobstore, eph) = bootstrap(
            fb,
            Duration::from_hours(24),
            Duration::from_hours(6),
            BubbleDeletionMode::MarkAndDelete,
        )?;

        with_ttl_rollout(true, async {
            let bubble = eph.create_bubble(&ctx, None, vec![]).await?;
            let reopened = eph.open_bubble(&ctx, bubble.bubble_id()).await?;

            assert_eq!(
                is_ttl_bubble_in_db(&ctx, &eph, bubble.bubble_id()).await?,
                Some(true),
                "A bubble created while the rollout knob passes should be stored as a TTL bubble"
            );
            assert!(
                bubble.blob_ttl_enabled() && reopened.blob_ttl_enabled(),
                "Both the created and the reopened bubble should be TTL bubbles"
            );
            Ok(())
        })
        .await
    }

    #[mononoke::fbinit_test]
    async fn create_bubble_marks_regular_bubble_when_rollout_fails_test(
        fb: FacebookInit,
    ) -> Result<()> {
        let (ctx, _blobstore, _repo_blobstore, eph) = bootstrap(
            fb,
            Duration::from_hours(24),
            Duration::from_hours(6),
            BubbleDeletionMode::MarkAndDelete,
        )?;

        with_ttl_rollout(false, async {
            let bubble = eph.create_bubble(&ctx, None, vec![]).await?;
            let reopened = eph.open_bubble(&ctx, bubble.bubble_id()).await?;

            assert_eq!(
                is_ttl_bubble_in_db(&ctx, &eph, bubble.bubble_id()).await?,
                Some(false),
                "A bubble created while the rollout knob fails should be stored as a regular bubble"
            );
            assert!(
                !bubble.blob_ttl_enabled() && !reopened.blob_ttl_enabled(),
                "Both the created and the reopened bubble should be regular bubbles"
            );
            Ok(())
        })
        .await
    }

    #[mononoke::fbinit_test]
    async fn ttl_bubble_flag_ignores_later_rollout_changes_test(fb: FacebookInit) -> Result<()> {
        let (ctx, _blobstore, _repo_blobstore, eph) = bootstrap(
            fb,
            Duration::from_hours(24),
            Duration::from_hours(6),
            BubbleDeletionMode::MarkAndDelete,
        )?;
        let ttl_bubble_id = with_ttl_rollout(true, async {
            Ok(eph.create_bubble(&ctx, None, vec![]).await?.bubble_id())
        })
        .await?;
        let regular_bubble_id = with_ttl_rollout(false, async {
            Ok(eph.create_bubble(&ctx, None, vec![]).await?.bubble_id())
        })
        .await?;

        for rollout in [false, true] {
            with_ttl_rollout(rollout, async {
                assert!(
                    eph.open_bubble(&ctx, ttl_bubble_id)
                        .await?
                        .blob_ttl_enabled(),
                    "A TTL bubble should stay a TTL bubble with the rollout knob at {rollout}"
                );
                assert!(
                    !eph.open_bubble(&ctx, regular_bubble_id)
                        .await?
                        .blob_ttl_enabled(),
                    "A regular bubble should stay regular with the rollout knob at {rollout}"
                );
                Ok(())
            })
            .await?;
        }
        Ok(())
    }

    fn bootstrap_with_memblob(
        fb: FacebookInit,
        initial_lifespan: Duration,
        grace_period: Duration,
        deletion_mode: BubbleDeletionMode,
    ) -> Result<(CoreContext, Memblob, RepoBlobstore, RepoEphemeralStore)> {
        let ctx = CoreContext::test_mock(fb);
        let memblob = Memblob::default();
        let blobstore = Arc::new(PackBlob::new(
            memblob.clone(),
            PackFormat::ZstdIndividual(0),
        )) as Arc<dyn BlobstoreEnumerableWithExpiry>;
        let repo_blobstore = RepoBlobstore::new(
            Arc::new(Memblob::default()),
            None,
            REPO_ZERO,
            MononokeScubaSampleBuilder::with_discard(),
        );
        let eph = RepoEphemeralStoreBuilder::with_sqlite_in_memory()?.build_with_expiry(
            REPO_ZERO,
            blobstore,
            initial_lifespan,
            grace_period,
            deletion_mode,
        );
        Ok((ctx, memblob, repo_blobstore, eph))
    }

    fn physical_test_key(bubble_id: BubbleId) -> String {
        format!("eph{bubble_id}.repo0000.test_key.pack")
    }

    fn repo_test_key() -> String {
        format!("{}test_key", REPO_ZERO.prefix())
    }

    async fn put_test_key(
        ctx: &CoreContext,
        bubble: &Bubble,
        repo_blobstore: &RepoBlobstore,
    ) -> Result<()> {
        bubble
            .wrap_repo_blobstore(repo_blobstore.clone())
            .put(
                ctx,
                "test_key".to_string(),
                BlobstoreBytes::from_bytes("test data"),
            )
            .await
    }

    async fn store_test_file(
        ctx: &CoreContext,
        bubble: &Bubble,
        repo_blobstore: &RepoBlobstore,
    ) -> Result<ContentId> {
        let content = Bytes::from_static(b"test file content");
        let metadata = filestore::store(
            &bubble.wrap_repo_blobstore(repo_blobstore.clone()),
            FilestoreConfig::no_chunking_filestore(),
            ctx,
            &StoreRequest::new(u64::try_from(content.len())?),
            stream::once(async { Ok(content) }),
        )
        .await?;
        Ok(metadata.content_id)
    }

    async fn physical_keys_in_bubble(
        ctx: &CoreContext,
        memblob: &Memblob,
        bubble_id: BubbleId,
    ) -> Result<Vec<String>> {
        let prefix = bubble_id.prefix();
        let enumerated = memblob.enumerate(ctx, &BlobstoreKeyParam::from(..)).await?;
        Ok(enumerated
            .keys
            .into_iter()
            .filter(|key| key.starts_with(&prefix))
            .collect())
    }

    #[mononoke::fbinit_test]
    async fn ttl_bubble_put_stamps_expiry_test(fb: FacebookInit) -> Result<()> {
        let grace = Duration::from_hours(6);
        let (ctx, memblob, repo_blobstore, eph) = bootstrap_with_memblob(
            fb,
            Duration::from_hours(24),
            grace,
            BubbleDeletionMode::MarkAndDelete,
        )?;

        with_ttl_rollout(true, async {
            let bubble = eph.create_bubble(&ctx, None, vec![]).await?;

            put_test_key(&ctx, &bubble, &repo_blobstore).await?;

            let rows = SelectBubbleById::query(
                &eph.inner()?.connections.read_master_connection,
                ctx.sql_query_telemetry(),
                &bubble.bubble_id(),
            )
            .await?;
            let db_expires_at: DateTime = rows[0].0.into();
            assert_eq!(
                bubble.expires_at().timestamp_secs(),
                (db_expires_at + to_chrono(grace)).timestamp_secs(),
                "The bubble's expiry should be the DB expires_at plus the bubble grace"
            );
            assert_eq!(
                memblob.expiry(&physical_test_key(bubble.bubble_id())),
                Some(BlobExpiry::AtUnixSeconds(
                    (db_expires_at + to_chrono(BLOB_EXPIRATION_GRACE)).timestamp_secs()
                )),
                "A put into a TTL bubble should carry the DB expires_at plus the blob grace"
            );
            Ok(())
        })
        .await
    }

    #[mononoke::fbinit_test]
    async fn ttl_bubble_blob_grace_is_never_shorter_than_bubble_grace_test(
        fb: FacebookInit,
    ) -> Result<()> {
        let grace = BLOB_EXPIRATION_GRACE * 2;
        let (ctx, memblob, repo_blobstore, eph) = bootstrap_with_memblob(
            fb,
            Duration::from_hours(24),
            grace,
            BubbleDeletionMode::MarkAndDelete,
        )?;

        with_ttl_rollout(true, async {
            let bubble = eph.create_bubble(&ctx, None, vec![]).await?;

            put_test_key(&ctx, &bubble, &repo_blobstore).await?;

            assert_eq!(
                memblob.expiry(&physical_test_key(bubble.bubble_id())),
                Some(BlobExpiry::AtUnixSeconds(
                    bubble.expires_at().timestamp_secs()
                )),
                "With a bubble grace longer than the blob grace, blobs should expire with the bubble"
            );
            Ok(())
        })
        .await
    }

    #[mononoke::fbinit_test]
    async fn ttl_bubble_put_keeps_requested_lifespan_test(fb: FacebookInit) -> Result<()> {
        let (ctx, memblob, repo_blobstore, eph) = bootstrap_with_memblob(
            fb,
            Duration::from_hours(24),
            Duration::ZERO,
            BubbleDeletionMode::MarkAndDelete,
        )?;

        with_ttl_rollout(true, async {
            for lifespan in [Duration::from_secs(60), Duration::from_hours(400 * 24)] {
                let bubble = eph.create_bubble(&ctx, Some(lifespan), vec![]).await?;
                put_test_key(&ctx, &bubble, &repo_blobstore).await?;

                assert_eq!(
                    memblob.expiry(&physical_test_key(bubble.bubble_id())),
                    Some(BlobExpiry::AtUnixSeconds(
                        bubble.blob_expires_at().timestamp_secs()
                    )),
                    "A put into a bubble with a {lifespan:?} lifespan should carry the bubble's blob expiry unchanged"
                );
            }
            Ok(())
        })
        .await
    }

    #[mononoke::fbinit_test]
    async fn legacy_bubble_put_has_no_expiry_test(fb: FacebookInit) -> Result<()> {
        let (ctx, memblob, repo_blobstore, eph) = bootstrap_with_memblob(
            fb,
            Duration::from_hours(24),
            Duration::from_hours(6),
            BubbleDeletionMode::MarkAndDelete,
        )?;

        with_ttl_rollout(false, async {
            let bubble = eph.create_bubble(&ctx, None, vec![]).await?;

            put_test_key(&ctx, &bubble, &repo_blobstore).await?;

            assert_eq!(
                memblob.expiry(&physical_test_key(bubble.bubble_id())),
                None,
                "A put into a legacy bubble should carry no expiry"
            );
            Ok(())
        })
        .await
    }

    #[mononoke::fbinit_test]
    async fn labelled_bubble_put_never_expires_test(fb: FacebookInit) -> Result<()> {
        let (ctx, memblob, repo_blobstore, eph) = bootstrap_with_memblob(
            fb,
            Duration::from_hours(24),
            Duration::from_hours(6),
            BubbleDeletionMode::MarkAndDelete,
        )?;

        with_ttl_rollout(true, async {
            let bubble = eph
                .create_bubble(&ctx, None, vec!["keep".to_string()])
                .await?;

            put_test_key(&ctx, &bubble, &repo_blobstore).await?;

            assert_eq!(
                memblob.expiry(&physical_test_key(bubble.bubble_id())),
                Some(BlobExpiry::Never),
                "A put into a labelled TTL bubble should never expire"
            );
            Ok(())
        })
        .await
    }

    #[mononoke::fbinit_test]
    async fn labelled_bubble_put_never_expires_when_replica_lags_test(
        fb: FacebookInit,
    ) -> Result<()> {
        let initial = Duration::from_hours(24);
        let grace = Duration::from_hours(6);
        let mode = BubbleDeletionMode::MarkAndDelete;
        let (ctx, memblob, repo_blobstore, primary) =
            bootstrap_with_memblob(fb, initial, grace, mode)?;
        let (_, _, _, replica) = bootstrap_with_memblob(fb, initial, grace, mode)?;
        let primary_inner = primary.inner()?;
        let eph = RepoEphemeralStore::new(
            REPO_ZERO,
            SqlConnections {
                write_connection: primary_inner.connections.write_connection.clone(),
                read_master_connection: primary_inner.connections.read_master_connection.clone(),
                read_connection: replica.inner()?.connections.read_connection.clone(),
            },
            primary_inner.blobstore.clone(),
            initial,
            grace,
            mode,
        );

        with_ttl_rollout(true, async {
            let created = eph
                .create_bubble(&ctx, None, vec!["keep".to_string()])
                .await?;
            let bubble = eph.open_bubble(&ctx, created.bubble_id()).await?;

            put_test_key(&ctx, &bubble, &repo_blobstore).await?;

            assert_eq!(
                memblob.expiry(&physical_test_key(bubble.bubble_id())),
                Some(BlobExpiry::Never),
                "A labelled TTL bubble opened from the primary while the replica lags should never expire"
            );
            Ok(())
        })
        .await
    }

    #[mononoke::fbinit_test]
    async fn ttl_bubble_put_explicit_stamps_expiry_test(fb: FacebookInit) -> Result<()> {
        let (ctx, memblob, _, eph) = bootstrap_with_memblob(
            fb,
            Duration::from_hours(24),
            Duration::from_hours(6),
            BubbleDeletionMode::MarkAndDelete,
        )?;

        with_ttl_rollout(true, async {
            let bubble = eph.create_bubble(&ctx, None, vec![]).await?;

            bubble
                .put_explicit(
                    &ctx,
                    repo_test_key(),
                    BlobstoreBytes::from_bytes("test data"),
                    PutBehaviour::Overwrite,
                )
                .await?;

            assert_eq!(
                memblob.expiry(&physical_test_key(bubble.bubble_id())),
                Some(BlobExpiry::AtUnixSeconds(
                    bubble.blob_expires_at().timestamp_secs()
                )),
                "An explicit put into a TTL bubble should carry the bubble's blob expiry"
            );
            Ok(())
        })
        .await
    }

    #[mononoke::fbinit_test]
    async fn ttl_bubble_reput_keeps_first_expiry_test(fb: FacebookInit) -> Result<()> {
        let (ctx, memblob, repo_blobstore, eph) = bootstrap_with_memblob(
            fb,
            Duration::from_hours(24),
            Duration::from_hours(6),
            BubbleDeletionMode::MarkAndDelete,
        )?;

        with_ttl_rollout(true, async {
            let bubble = eph.create_bubble(&ctx, None, vec![]).await?;
            let first_expiry = bubble.blob_expires_at().timestamp_secs();
            put_test_key(&ctx, &bubble, &repo_blobstore).await?;
            eph.extend_bubble_ttl(&ctx, bubble.bubble_id(), Some(Duration::from_hours(48)))
                .await?;
            let reopened = eph.open_bubble(&ctx, bubble.bubble_id()).await?;
            assert!(
                reopened.blob_expires_at().timestamp_secs() > first_expiry,
                "The extended bubble should expire later than the first put's expiry"
            );

            let status = reopened
                .put_with_status(
                    &ctx,
                    repo_test_key(),
                    BlobstoreBytes::from_bytes("test data"),
                )
                .await?;

            assert_eq!(
                status,
                OverwriteStatus::Prevented,
                "The re-put should be prevented because the key already exists"
            );
            assert_eq!(
                memblob.expiry(&physical_test_key(bubble.bubble_id())),
                Some(BlobExpiry::AtUnixSeconds(first_expiry)),
                "A prevented re-put should keep the first put's expiry"
            );
            Ok(())
        })
        .await
    }

    #[mononoke::fbinit_test]
    async fn copy_file_to_ttl_bubble_uses_destination_expiry_test(fb: FacebookInit) -> Result<()> {
        let (ctx, memblob, repo_blobstore, eph) = bootstrap_with_memblob(
            fb,
            Duration::from_hours(24),
            Duration::from_hours(6),
            BubbleDeletionMode::MarkAndDelete,
        )?;

        with_ttl_rollout(true, async {
            let source = eph
                .create_bubble(&ctx, Some(Duration::from_hours(1)), vec![])
                .await?;
            let destination = eph
                .create_bubble(&ctx, Some(Duration::from_hours(48)), vec![])
                .await?;
            let content_id = store_test_file(&ctx, &source, &repo_blobstore).await?;

            let copied = source
                .copy_file_to_bubble(
                    &ctx,
                    REPO_ZERO,
                    repo_blobstore.clone(),
                    &destination,
                    FilestoreConfig::no_chunking_filestore(),
                    FetchKey::Canonical(content_id),
                )
                .await?;

            assert!(copied.is_some(), "The source file should be copied");
            let destination_keys =
                physical_keys_in_bubble(&ctx, &memblob, destination.bubble_id()).await?;
            assert!(
                !destination_keys.is_empty(),
                "The copy should write keys into the destination bubble"
            );
            let expected = Some(BlobExpiry::AtUnixSeconds(
                destination.blob_expires_at().timestamp_secs(),
            ));
            for key in destination_keys {
                assert_eq!(
                    memblob.expiry(&key),
                    expected,
                    "Copied key {key} should carry the destination bubble's expiry"
                );
            }
            Ok(())
        })
        .await
    }

    #[mononoke::fbinit_test]
    async fn copy_file_to_legacy_bubble_skips_destination_lookup_test(
        fb: FacebookInit,
    ) -> Result<()> {
        let (ctx, _, repo_blobstore, eph) = bootstrap_with_memblob(
            fb,
            Duration::from_hours(24),
            Duration::from_hours(6),
            BubbleDeletionMode::MarkAndDelete,
        )?;

        with_ttl_rollout(false, async {
            let source = eph.create_bubble(&ctx, None, vec![]).await?;
            let destination = eph.create_bubble(&ctx, None, vec![]).await?;
            let content_id = store_test_file(&ctx, &source, &repo_blobstore).await?;
            let sql_reads = || {
                ctx.perf_counters()
                    .get_counter(PerfCounterType::SqlReadsReplica)
                    + ctx
                        .perf_counters()
                        .get_counter(PerfCounterType::SqlReadsMaster)
            };
            let reads_before = sql_reads();

            source
                .copy_file_to_bubble(
                    &ctx,
                    REPO_ZERO,
                    repo_blobstore.clone(),
                    &destination,
                    FilestoreConfig::no_chunking_filestore(),
                    FetchKey::Canonical(content_id),
                )
                .await?;

            assert_eq!(
                sql_reads(),
                reads_before,
                "A copy into a legacy bubble should not read the destination bubble from SQL"
            );
            Ok(())
        })
        .await
    }

    #[mononoke::fbinit_test]
    async fn copy_file_to_legacy_bubble_keeps_raw_copy_test(fb: FacebookInit) -> Result<()> {
        let (ctx, memblob, repo_blobstore, eph) = bootstrap_with_memblob(
            fb,
            Duration::from_hours(24),
            Duration::from_hours(6),
            BubbleDeletionMode::MarkAndDelete,
        )?;

        with_ttl_rollout(false, async {
            let source = eph.create_bubble(&ctx, None, vec![]).await?;
            let destination = eph.create_bubble(&ctx, None, vec![]).await?;
            let content_id = store_test_file(&ctx, &source, &repo_blobstore).await?;

            let copied = source
                .copy_file_to_bubble(
                    &ctx,
                    REPO_ZERO,
                    repo_blobstore.clone(),
                    &destination,
                    FilestoreConfig::no_chunking_filestore(),
                    FetchKey::Canonical(content_id),
                )
                .await?;

            assert!(copied.is_some(), "The source file should be copied");
            let destination_keys =
                physical_keys_in_bubble(&ctx, &memblob, destination.bubble_id()).await?;
            assert!(
                !destination_keys.is_empty(),
                "The copy should write keys into the destination bubble"
            );
            for key in destination_keys {
                assert_eq!(
                    memblob.expiry(&key),
                    None,
                    "Copied key {key} in a legacy bubble should carry no expiry"
                );
            }
            Ok(())
        })
        .await
    }

    async fn put_test_keys(
        ctx: &CoreContext,
        bubble: &Bubble,
        repo_blobstore: &RepoBlobstore,
        count: usize,
    ) -> Result<()> {
        let bubble_repo = bubble.wrap_repo_blobstore(repo_blobstore.clone());
        for i in 1..=count {
            bubble_repo
                .put(
                    ctx,
                    format!("test_key_{i}"),
                    BlobstoreBytes::from_bytes(format!("test data {i}")),
                )
                .await?;
        }
        Ok(())
    }

    async fn expiries_in_bubble(
        ctx: &CoreContext,
        memblob: &Memblob,
        bubble_id: BubbleId,
    ) -> Result<Vec<Option<BlobExpiry>>> {
        Ok(physical_keys_in_bubble(ctx, memblob, bubble_id)
            .await?
            .iter()
            .map(|key| memblob.expiry(key))
            .collect())
    }

    async fn refresh(
        ctx: &CoreContext,
        eph: &RepoEphemeralStore,
        bubble_id: BubbleId,
    ) -> Result<RefreshBlobExpiryOutcome> {
        eph.refresh_blob_expiry(
            ctx,
            bubble_id,
            NonZeroUsize::new(10).expect("10 is non-zero"),
            ExpiryUpdateRetry::default(),
        )
        .await
    }

    #[mononoke::fbinit_test]
    async fn refresh_blob_expiry_applies_db_expiry_test(fb: FacebookInit) -> Result<()> {
        let (ctx, memblob, repo_blobstore, eph) = bootstrap_with_memblob(
            fb,
            Duration::from_hours(1),
            Duration::from_hours(6),
            BubbleDeletionMode::MarkAndDelete,
        )?;

        with_ttl_rollout(true, async {
            let bubble = eph.create_bubble(&ctx, None, vec![]).await?;
            put_test_keys(&ctx, &bubble, &repo_blobstore, 3).await?;
            eph.extend_bubble_ttl(&ctx, bubble.bubble_id(), Some(Duration::from_hours(2)))
                .await?;
            let reopened = eph.open_bubble(&ctx, bubble.bubble_id()).await?;
            let expected = BlobExpiry::AtUnixSeconds(reopened.blob_expires_at().timestamp_secs());

            let outcome = refresh(&ctx, &eph, bubble.bubble_id()).await?;

            assert_eq!(
                outcome,
                RefreshBlobExpiryOutcome::Refreshed {
                    expiry: expected,
                    keys_updated: 3,
                    keys_absent: 0,
                },
                "The refresh should apply the DB expiry plus grace to every key"
            );
            assert_eq!(
                expiries_in_bubble(&ctx, &memblob, bubble.bubble_id()).await?,
                vec![Some(expected); 3],
                "Every key should carry the extended expiry"
            );
            Ok(())
        })
        .await
    }

    #[mononoke::fbinit_test]
    async fn refresh_blob_expiry_twice_keeps_expiry_test(fb: FacebookInit) -> Result<()> {
        let (ctx, memblob, repo_blobstore, eph) = bootstrap_with_memblob(
            fb,
            Duration::from_hours(24),
            Duration::from_hours(6),
            BubbleDeletionMode::MarkAndDelete,
        )?;

        with_ttl_rollout(true, async {
            let bubble = eph.create_bubble(&ctx, None, vec![]).await?;
            put_test_keys(&ctx, &bubble, &repo_blobstore, 3).await?;
            eph.extend_bubble_ttl(&ctx, bubble.bubble_id(), Some(Duration::from_hours(48)))
                .await?;
            let reopened = eph.open_bubble(&ctx, bubble.bubble_id()).await?;
            let expected = BlobExpiry::AtUnixSeconds(reopened.blob_expires_at().timestamp_secs());

            let first = refresh(&ctx, &eph, bubble.bubble_id()).await?;
            tokio::time::sleep(Duration::from_millis(1100)).await;
            let second = refresh(&ctx, &eph, bubble.bubble_id()).await?;

            let refreshed = RefreshBlobExpiryOutcome::Refreshed {
                expiry: expected,
                keys_updated: 3,
                keys_absent: 0,
            };
            assert_eq!(
                (first, second),
                (refreshed, refreshed),
                "Both refreshes should apply the same expiry, taken from the DB rather than from the time of the refresh"
            );
            assert_eq!(
                expiries_in_bubble(&ctx, &memblob, bubble.bubble_id()).await?,
                vec![Some(expected); 3],
                "Refreshing again should leave every key at the expiry of the first refresh"
            );
            Ok(())
        })
        .await
    }

    #[mononoke::fbinit_test]
    async fn refresh_blob_expiry_labelled_bubble_never_expires_test(
        fb: FacebookInit,
    ) -> Result<()> {
        let (ctx, memblob, repo_blobstore, eph) = bootstrap_with_memblob(
            fb,
            Duration::from_hours(24),
            Duration::from_hours(6),
            BubbleDeletionMode::MarkAndDelete,
        )?;

        with_ttl_rollout(true, async {
            let bubble = eph.create_bubble(&ctx, None, vec![]).await?;
            put_test_keys(&ctx, &bubble, &repo_blobstore, 3).await?;
            eph.add_bubble_labels(&ctx, bubble.bubble_id(), vec!["keep".to_string()])
                .await?;

            let outcome = refresh(&ctx, &eph, bubble.bubble_id()).await?;

            assert_eq!(
                outcome,
                RefreshBlobExpiryOutcome::Refreshed {
                    expiry: BlobExpiry::Never,
                    keys_updated: 3,
                    keys_absent: 0,
                },
                "A labelled bubble's keys should be refreshed to never expire"
            );
            assert_eq!(
                expiries_in_bubble(&ctx, &memblob, bubble.bubble_id()).await?,
                vec![Some(BlobExpiry::Never); 3],
                "Every key of a labelled bubble should never expire"
            );
            Ok(())
        })
        .await
    }

    #[mononoke::fbinit_test]
    async fn refresh_after_label_removal_on_long_expired_bubble_test(
        fb: FacebookInit,
    ) -> Result<()> {
        let (ctx, memblob, repo_blobstore, eph) = bootstrap_with_memblob(
            fb,
            Duration::from_secs(1),
            Duration::ZERO,
            BubbleDeletionMode::MarkAndDelete,
        )?;

        with_ttl_rollout(true, async {
            let bubble = eph
                .create_bubble(&ctx, None, vec!["keep".to_string()])
                .await?;
            put_test_keys(&ctx, &bubble, &repo_blobstore, 3).await?;
            tokio::time::sleep(Duration::from_secs(2)).await;
            eph.remove_bubble_labels(&ctx, bubble.bubble_id(), vec!["keep".to_string()])
                .await?;
            let reopened = eph.open_bubble_raw(&ctx, bubble.bubble_id()).await?;
            assert!(
                reopened.expires_at().timestamp_secs() < DateTime::now().timestamp_secs(),
                "The bubble's DB expiry should already be in the past"
            );
            let blob_expiry = reopened.blob_expires_at().timestamp_secs();

            let outcome = refresh(&ctx, &eph, bubble.bubble_id()).await?;

            assert_eq!(
                outcome,
                RefreshBlobExpiryOutcome::Refreshed {
                    expiry: BlobExpiry::AtUnixSeconds(blob_expiry),
                    keys_updated: 3,
                    keys_absent: 0,
                },
                "Removing the last label from a long-expired bubble should still refresh its keys"
            );
            assert_eq!(
                expiries_in_bubble(&ctx, &memblob, bubble.bubble_id()).await?,
                vec![Some(BlobExpiry::AtUnixSeconds(blob_expiry)); 3],
                "Every key should get the DB expiry plus the blob grace, so Manifold removes it a blob grace after the bubble expired"
            );
            Ok(())
        })
        .await
    }

    async fn delete_bubble_rows_only(
        ctx: &CoreContext,
        eph: &RepoEphemeralStore,
        bubble_id: BubbleId,
    ) -> Result<()> {
        let connections = &eph.inner()?.connections;
        UpdateExpired::query(
            &connections.write_connection,
            ctx.sql_query_telemetry(),
            &ExpiryStatus::Expired,
            &bubble_id,
        )
        .await?;
        DeleteBubble::query(
            &connections.write_connection,
            ctx.sql_query_telemetry(),
            &bubble_id,
        )
        .await?;
        Ok(())
    }

    fn all_expire_between(expiries: &[Option<BlobExpiry>], earliest: i64, latest: i64) -> bool {
        expiries.iter().all(|expiry| {
            matches!(expiry, Some(BlobExpiry::AtUnixSeconds(at)) if (earliest..=latest).contains(at))
        })
    }

    #[mononoke::fbinit_test]
    async fn refresh_blob_expiry_missing_bubble_without_leftovers_test(
        fb: FacebookInit,
    ) -> Result<()> {
        let (ctx, _, repo_blobstore, eph) = bootstrap_with_memblob(
            fb,
            Duration::from_hours(24),
            Duration::from_hours(6),
            BubbleDeletionMode::MarkAndDelete,
        )?;

        with_ttl_rollout(true, async {
            let bubble = eph.create_bubble(&ctx, None, vec![]).await?;
            put_test_keys(&ctx, &bubble, &repo_blobstore, 3).await?;
            eph.delete_bubble(&ctx, bubble.bubble_id()).await?;

            let outcome = refresh(&ctx, &eph, bubble.bubble_id()).await?;

            assert_eq!(
                outcome,
                RefreshBlobExpiryOutcome::BubbleMissing {
                    keys_updated: 0,
                    keys_absent: 0,
                },
                "Refreshing a deleted bubble whose blobs were unlinked should touch nothing"
            );
            Ok(())
        })
        .await
    }

    #[mononoke::fbinit_test]
    async fn refresh_blob_expiry_expires_leftovers_of_missing_bubble_test(
        fb: FacebookInit,
    ) -> Result<()> {
        let (ctx, memblob, repo_blobstore, eph) = bootstrap_with_memblob(
            fb,
            Duration::from_hours(24),
            Duration::from_hours(6),
            BubbleDeletionMode::MarkAndDelete,
        )?;

        with_ttl_rollout(true, async {
            let bubble = eph
                .create_bubble(&ctx, None, vec!["keep".to_string()])
                .await?;
            put_test_keys(&ctx, &bubble, &repo_blobstore, 3).await?;
            eph.remove_bubble_labels(&ctx, bubble.bubble_id(), vec![])
                .await?;
            delete_bubble_rows_only(&ctx, &eph, bubble.bubble_id()).await?;
            let earliest = DateTime::now().timestamp_secs();

            let outcome = refresh(&ctx, &eph, bubble.bubble_id()).await?;

            let latest = DateTime::now().timestamp_secs();
            assert_eq!(
                outcome,
                RefreshBlobExpiryOutcome::BubbleMissing {
                    keys_updated: 3,
                    keys_absent: 0,
                },
                "Refreshing a bubble whose rows are gone should expire its leftover keys"
            );
            let expiries = expiries_in_bubble(&ctx, &memblob, bubble.bubble_id()).await?;
            assert!(
                expiries.len() == 3 && all_expire_between(&expiries, earliest, latest),
                "Every leftover key of a missing bubble should expire now, got {expiries:?}"
            );
            Ok(())
        })
        .await
    }

    #[mononoke::fbinit_test]
    async fn refresh_blob_expiry_expires_leftovers_of_expired_bubble_test(
        fb: FacebookInit,
    ) -> Result<()> {
        let (ctx, memblob, repo_blobstore, eph) = bootstrap_with_memblob(
            fb,
            Duration::from_hours(1),
            Duration::from_hours(6),
            BubbleDeletionMode::MarkOnly,
        )?;

        with_ttl_rollout(true, async {
            let bubble = eph
                .create_bubble(&ctx, None, vec!["keep".to_string()])
                .await?;
            put_test_keys(&ctx, &bubble, &repo_blobstore, 3).await?;
            eph.remove_bubble_labels(&ctx, bubble.bubble_id(), vec![])
                .await?;
            eph.delete_bubble(&ctx, bubble.bubble_id()).await?;
            let earliest = DateTime::now().timestamp_secs();

            let outcome = refresh(&ctx, &eph, bubble.bubble_id()).await?;

            let latest = DateTime::now().timestamp_secs();
            assert_eq!(
                outcome,
                RefreshBlobExpiryOutcome::BubbleExpired {
                    keys_updated: 3,
                    keys_absent: 0,
                },
                "Refreshing a bubble marked as expired should expire its leftover keys"
            );
            let expiries = expiries_in_bubble(&ctx, &memblob, bubble.bubble_id()).await?;
            assert!(
                expiries.len() == 3 && all_expire_between(&expiries, earliest, latest),
                "Every key of an expired bubble should expire now, got {expiries:?}"
            );
            Ok(())
        })
        .await
    }

    #[mononoke::fbinit_test]
    async fn refresh_blob_expiry_skips_legacy_bubble_test(fb: FacebookInit) -> Result<()> {
        let (ctx, memblob, repo_blobstore, eph) = bootstrap_with_memblob(
            fb,
            Duration::from_hours(24),
            Duration::from_hours(6),
            BubbleDeletionMode::MarkAndDelete,
        )?;

        with_ttl_rollout(false, async {
            let bubble = eph.create_bubble(&ctx, None, vec![]).await?;
            put_test_keys(&ctx, &bubble, &repo_blobstore, 3).await?;

            let outcome = refresh(&ctx, &eph, bubble.bubble_id()).await?;

            assert_eq!(
                outcome,
                RefreshBlobExpiryOutcome::TtlDisabled,
                "Refreshing a legacy bubble should be a no-op"
            );
            assert_eq!(
                expiries_in_bubble(&ctx, &memblob, bubble.bubble_id()).await?,
                vec![None; 3],
                "The keys of a legacy bubble should keep carrying no expiry"
            );
            Ok(())
        })
        .await
    }

    #[mononoke::fbinit_test]
    async fn refresh_blob_expiry_skips_expired_legacy_bubble_test(fb: FacebookInit) -> Result<()> {
        let (ctx, memblob, repo_blobstore, eph) = bootstrap_with_memblob(
            fb,
            Duration::from_hours(24),
            Duration::from_hours(6),
            BubbleDeletionMode::MarkOnly,
        )?;

        with_ttl_rollout(false, async {
            let bubble = eph.create_bubble(&ctx, None, vec![]).await?;
            put_test_keys(&ctx, &bubble, &repo_blobstore, 3).await?;
            eph.delete_bubble(&ctx, bubble.bubble_id()).await?;

            let outcome = refresh(&ctx, &eph, bubble.bubble_id()).await?;

            assert_eq!(
                outcome,
                RefreshBlobExpiryOutcome::TtlDisabled,
                "Refreshing a legacy bubble marked as expired should be a no-op"
            );
            assert_eq!(
                expiries_in_bubble(&ctx, &memblob, bubble.bubble_id()).await?,
                vec![None; 3],
                "The keys of an expired legacy bubble should keep carrying no expiry"
            );
            Ok(())
        })
        .await
    }

    #[mononoke::fbinit_test]
    async fn refresh_blob_expiry_counts_vanished_key_test(fb: FacebookInit) -> Result<()> {
        let (ctx, _, eph, bubble_id, _) = with_ttl_rollout(
            true,
            bubble_with_keys_in_faulty_store(fb, UnlinkFault::KeyVanishesAfterListing),
        )
        .await?;

        with_ttl_rollout(true, async {
            let expected = BlobExpiry::AtUnixSeconds(
                eph.open_bubble_raw(&ctx, bubble_id)
                    .await?
                    .blob_expires_at()
                    .timestamp_secs(),
            );

            let outcome = refresh(&ctx, &eph, bubble_id).await?;

            assert_eq!(
                outcome,
                RefreshBlobExpiryOutcome::Refreshed {
                    expiry: expected,
                    keys_updated: 2,
                    keys_absent: 1,
                },
                "A key that vanished after listing should be counted as absent"
            );
            Ok(())
        })
        .await
    }

    #[mononoke::fbinit_test]
    async fn refresh_blob_expiry_fails_when_present_key_update_fails_test(
        fb: FacebookInit,
    ) -> Result<()> {
        let (ctx, _, eph, bubble_id, _) = with_ttl_rollout(
            true,
            bubble_with_keys_in_faulty_store(fb, UnlinkFault::SetExpiryFails),
        )
        .await?;
        let bubble = eph.open_bubble(&ctx, bubble_id).await?;
        let expected = BlobExpiry::AtUnixSeconds(bubble.blob_expires_at().timestamp_secs());

        let result = with_ttl_rollout(true, refresh(&ctx, &eph, bubble_id)).await;

        let err = result.expect_err(
            "A failed expiry update on a key that is still present should fail the refresh",
        );
        let message = format!("{err:#}");
        assert!(
            message.contains(&format!("bubble {bubble_id}"))
                && message.contains("key repo0000.test_key_")
                && message.contains(&format!("{expected:?}")),
            "The error should name the bubble, the key and the target expiry, got {err:#}"
        );
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn refresh_blob_expiry_keeps_is_present_error_test(fb: FacebookInit) -> Result<()> {
        let (ctx, _, eph, bubble_id, _) = with_ttl_rollout(
            true,
            bubble_with_keys_in_faulty_store(fb, UnlinkFault::SetExpiryAndIsPresentFail),
        )
        .await?;

        let result = with_ttl_rollout(true, refresh(&ctx, &eph, bubble_id)).await;

        let err = result.expect_err("A failed expiry update and presence check should fail");
        let message = format!("{err:#}");
        assert!(
            message.contains("Injected is_present failure")
                && message.contains("Injected expiry update failure"),
            "The error should keep both the expiry update and presence check failures, got {message}"
        );
        Ok(())
    }

    async fn request_blob_refresh_at(
        ctx: &CoreContext,
        eph: &RepoEphemeralStore,
        bubble_id: BubbleId,
        requested_at_secs: i64,
    ) -> Result<()> {
        SetBlobRefreshRequestedAt::query(
            &eph.inner()?.connections.write_connection,
            ctx.sql_query_telemetry(),
            &bubble_id,
            &Timestamp::from_timestamp_secs(requested_at_secs),
        )
        .await?;
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn bubbles_with_blob_refresh_requested_pages_through_window_test(
        fb: FacebookInit,
    ) -> Result<()> {
        let (ctx, _, _, eph) = bootstrap(
            fb,
            Duration::from_hours(24),
            Duration::from_hours(6),
            BubbleDeletionMode::MarkAndDelete,
        )?;
        let mut bubble_ids = Vec::new();
        for _ in 0..8 {
            bubble_ids.push(eph.create_bubble(&ctx, None, vec![]).await?.bubble_id());
        }
        let requested_at_secs = [99, 100, 150, 150, 150, 199, 200];
        for (bubble_id, secs) in bubble_ids.iter().zip(requested_at_secs) {
            request_blob_refresh_at(&ctx, &eph, *bubble_id, secs).await?;
        }

        for page_size in [1, 2, 3, 5, 100] {
            let selected = eph
                .bubbles_with_blob_refresh_requested(
                    &ctx,
                    Timestamp::from_timestamp_secs(100),
                    Timestamp::from_timestamp_secs(200),
                    NonZeroU32::new(page_size).expect("page sizes are non-zero"),
                )
                .await?;
            assert_eq!(
                selected,
                bubble_ids[1..6].to_vec(),
                "With pages of {page_size}, every bubble requested from the window start up to but excluding its end should be returned once, ordered by request time and then id; bubbles requested before or at the end of the window, or never, should not"
            );
        }
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn bubbles_with_blob_refresh_requested_includes_expired_bubbles_test(
        fb: FacebookInit,
    ) -> Result<()> {
        let (ctx, _, _, eph) = bootstrap(
            fb,
            Duration::from_hours(24),
            Duration::from_hours(6),
            BubbleDeletionMode::MarkOnly,
        )?;
        let bubble_id = eph.create_bubble(&ctx, None, vec![]).await?.bubble_id();
        request_blob_refresh_at(&ctx, &eph, bubble_id, 150).await?;
        eph.delete_bubble(&ctx, bubble_id).await?;

        let selected = eph
            .bubbles_with_blob_refresh_requested(
                &ctx,
                Timestamp::from_timestamp_secs(100),
                Timestamp::from_timestamp_secs(200),
                NonZeroU32::new(10).expect("10 is non-zero"),
            )
            .await?;

        assert_eq!(
            selected,
            vec![bubble_id],
            "A bubble that expired after its refresh was requested should still be returned, so its blobs are expired too"
        );
        Ok(())
    }

    async fn blob_refresh_requested_at(
        ctx: &CoreContext,
        eph: &RepoEphemeralStore,
        bubble_id: BubbleId,
    ) -> Result<Option<Timestamp>> {
        let rows = SelectBlobRefreshRequestedAt::query(
            &eph.inner()?.connections.read_master_connection,
            ctx.sql_query_telemetry(),
            &bubble_id,
        )
        .await?;
        Ok(rows.into_iter().next().and_then(|row| row.0))
    }

    async fn refresh_requested(
        ctx: &CoreContext,
        eph: &RepoEphemeralStore,
        bubble_id: BubbleId,
    ) -> Result<Option<RefreshBlobExpiryOutcome>> {
        eph.refresh_requested_blob_expiry(
            ctx,
            bubble_id,
            NonZeroUsize::new(10).expect("10 is non-zero"),
            ExpiryUpdateRetry::default(),
        )
        .await
    }

    #[mononoke::fbinit_test]
    async fn refresh_requested_blob_expiry_clears_request_test(fb: FacebookInit) -> Result<()> {
        let (ctx, memblob, repo_blobstore, eph) = bootstrap_with_memblob(
            fb,
            Duration::from_hours(24),
            Duration::from_hours(6),
            BubbleDeletionMode::MarkAndDelete,
        )?;

        with_ttl_rollout(true, async {
            let bubble = eph.create_bubble(&ctx, None, vec![]).await?;
            put_test_keys(&ctx, &bubble, &repo_blobstore, 3).await?;
            eph.extend_bubble_ttl(&ctx, bubble.bubble_id(), Some(Duration::from_hours(48)))
                .await?;
            request_blob_refresh_at(&ctx, &eph, bubble.bubble_id(), 150).await?;
            let reopened = eph.open_bubble(&ctx, bubble.bubble_id()).await?;
            let expected = BlobExpiry::AtUnixSeconds(reopened.blob_expires_at().timestamp_secs());

            let outcome = refresh_requested(&ctx, &eph, bubble.bubble_id()).await?;

            assert_eq!(
                outcome,
                Some(RefreshBlobExpiryOutcome::Refreshed {
                    expiry: expected,
                    keys_updated: 3,
                    keys_absent: 0,
                }),
                "A requested refresh should update every key"
            );
            assert_eq!(
                expiries_in_bubble(&ctx, &memblob, bubble.bubble_id()).await?,
                vec![Some(expected); 3],
                "Every key should carry the extended expiry"
            );
            assert_eq!(
                blob_refresh_requested_at(&ctx, &eph, bubble.bubble_id()).await?,
                None,
                "The request should be cleared once the refresh succeeded"
            );
            assert!(
                eph.bubbles_with_blob_refresh_requested(
                    &ctx,
                    Timestamp::from_timestamp_secs(100),
                    Timestamp::from_timestamp_secs(200),
                    NonZeroU32::new(10).expect("10 is non-zero"),
                )
                .await?
                .is_empty(),
                "A later run over the same window should not pick the refreshed bubble again"
            );
            Ok(())
        })
        .await
    }

    #[mononoke::fbinit_test]
    async fn refresh_requested_blob_expiry_skips_unrequested_bubble_test(
        fb: FacebookInit,
    ) -> Result<()> {
        let (ctx, memblob, repo_blobstore, eph) = bootstrap_with_memblob(
            fb,
            Duration::from_hours(24),
            Duration::from_hours(6),
            BubbleDeletionMode::MarkAndDelete,
        )?;

        with_ttl_rollout(true, async {
            let bubble = eph.create_bubble(&ctx, None, vec![]).await?;
            put_test_keys(&ctx, &bubble, &repo_blobstore, 3).await?;
            let written = BlobExpiry::AtUnixSeconds(bubble.blob_expires_at().timestamp_secs());
            eph.extend_bubble_ttl(&ctx, bubble.bubble_id(), Some(Duration::from_hours(48)))
                .await?;
            let requested_at = blob_refresh_requested_at(&ctx, &eph, bubble.bubble_id())
                .await?
                .ok_or_else(|| anyhow!("The extend should have requested a blob refresh"))?;
            eph.inner()?
                .clear_blob_refresh_request(&ctx, bubble.bubble_id(), requested_at)
                .await?;

            let outcome = refresh_requested(&ctx, &eph, bubble.bubble_id()).await?;

            assert_eq!(
                outcome, None,
                "A bubble without a pending request, for example one an earlier run already refreshed, should be skipped"
            );
            assert_eq!(
                expiries_in_bubble(&ctx, &memblob, bubble.bubble_id()).await?,
                vec![Some(written); 3],
                "A skipped bubble's keys should keep the expiry they were written with"
            );
            Ok(())
        })
        .await
    }

    #[mononoke::fbinit_test]
    async fn clear_blob_refresh_request_keeps_newer_request_test(fb: FacebookInit) -> Result<()> {
        let (ctx, _, _, eph) = bootstrap(
            fb,
            Duration::from_hours(24),
            Duration::from_hours(6),
            BubbleDeletionMode::MarkAndDelete,
        )?;
        let bubble_id = eph.create_bubble(&ctx, None, vec![]).await?.bubble_id();
        request_blob_refresh_at(&ctx, &eph, bubble_id, 150).await?;

        eph.inner()?
            .clear_blob_refresh_request(&ctx, bubble_id, Timestamp::from_timestamp_secs(140))
            .await?;

        assert_eq!(
            blob_refresh_requested_at(&ctx, &eph, bubble_id).await?,
            Some(Timestamp::from_timestamp_secs(150)),
            "Clearing with the time of an older request should leave a request made while a refresh was running pending for the next run"
        );

        eph.inner()?
            .clear_blob_refresh_request(&ctx, bubble_id, Timestamp::from_timestamp_secs(150))
            .await?;

        assert_eq!(
            blob_refresh_requested_at(&ctx, &eph, bubble_id).await?,
            None,
            "Clearing with the time that was read should clear the request"
        );
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn refresh_requested_blob_expiry_skips_missing_bubble_test(
        fb: FacebookInit,
    ) -> Result<()> {
        let (ctx, _, _, eph) = bootstrap(
            fb,
            Duration::from_hours(24),
            Duration::from_hours(6),
            BubbleDeletionMode::MarkAndDelete,
        )?;
        let missing =
            BubbleId::try_from(1_000_000_i64).map_err(|()| anyhow!("Invalid bubble id"))?;

        let outcome = refresh_requested(&ctx, &eph, missing).await?;

        assert_eq!(
            outcome, None,
            "A bubble whose row is gone has no request to act on; GC removes the row only after deleting its blobs"
        );
        Ok(())
    }

    fn bootstrap_for_refresh_requests(
        fb: FacebookInit,
    ) -> Result<(CoreContext, RepoEphemeralStore)> {
        let (ctx, _, _, eph) = bootstrap(
            fb,
            Duration::from_mins(1),
            Duration::from_secs(30),
            BubbleDeletionMode::MarkAndDelete,
        )?;
        Ok((ctx, eph))
    }

    #[mononoke::fbinit_test]
    async fn extend_ttl_bubble_requests_blob_refresh_test(fb: FacebookInit) -> Result<()> {
        let (ctx, eph) = bootstrap_for_refresh_requests(fb)?;

        with_ttl_rollout(true, async {
            let bubble_id = eph.create_bubble(&ctx, None, vec![]).await?.bubble_id();
            assert_eq!(
                blob_refresh_requested_at(&ctx, &eph, bubble_id).await?,
                None,
                "A new bubble should not request a blob refresh"
            );

            let before = Timestamp::now();
            let outcome = eph
                .extend_bubble_ttl(&ctx, bubble_id, Some(Duration::from_mins(2)))
                .await?;
            let after = Timestamp::now();

            assert!(
                matches!(outcome, ExtendBubbleTtlOutcome::Extended(_)),
                "The extend should move the expiry, got {outcome:?}"
            );
            let requested_at = blob_refresh_requested_at(&ctx, &eph, bubble_id)
                .await?
                .ok_or_else(|| anyhow!("Extending a TTL bubble should request a blob refresh"))?;
            assert!(
                before <= requested_at && requested_at <= after,
                "The request should carry the time of the extend, got {requested_at:?} outside {before:?}..={after:?}"
            );
            assert_eq!(
                eph.bubbles_with_blob_refresh_requested(
                    &ctx,
                    before,
                    Timestamp::from_timestamp_nanos(after.timestamp_nanos() + 1),
                    NonZeroU32::new(10).expect("10 is non-zero"),
                )
                .await?,
                vec![bubble_id],
                "The extended bubble should be picked up by a window around the extend"
            );
            Ok(())
        })
        .await
    }

    #[mononoke::fbinit_test]
    async fn extend_without_expiry_change_requests_no_blob_refresh_test(
        fb: FacebookInit,
    ) -> Result<()> {
        let (ctx, eph) = bootstrap_for_refresh_requests(fb)?;

        with_ttl_rollout(true, async {
            let bubble_id = eph.create_bubble(&ctx, None, vec![]).await?.bubble_id();

            let outcome = eph
                .extend_bubble_ttl(&ctx, bubble_id, Some(Duration::from_secs(10)))
                .await?;

            assert!(
                matches!(outcome, ExtendBubbleTtlOutcome::NotChanged(_)),
                "A shorter duration should leave the expiry unchanged, got {outcome:?}"
            );
            assert_eq!(
                blob_refresh_requested_at(&ctx, &eph, bubble_id).await?,
                None,
                "An extend that does not move the expiry should not request a blob refresh"
            );
            Ok(())
        })
        .await
    }

    #[mononoke::fbinit_test]
    async fn extend_labelled_ttl_bubble_requests_no_blob_refresh_test(
        fb: FacebookInit,
    ) -> Result<()> {
        let (ctx, eph) = bootstrap_for_refresh_requests(fb)?;

        with_ttl_rollout(true, async {
            let bubble_id = eph
                .create_bubble(&ctx, None, vec!["keep".to_string()])
                .await?
                .bubble_id();

            eph.extend_bubble_ttl(&ctx, bubble_id, Some(Duration::from_mins(2)))
                .await?;

            assert_eq!(
                blob_refresh_requested_at(&ctx, &eph, bubble_id).await?,
                None,
                "The blobs of a labelled bubble never expire, so extending it should not request a blob refresh"
            );
            Ok(())
        })
        .await
    }

    #[mononoke::fbinit_test]
    async fn extend_regular_bubble_requests_no_blob_refresh_test(fb: FacebookInit) -> Result<()> {
        let (ctx, eph) = bootstrap_for_refresh_requests(fb)?;

        with_ttl_rollout(false, async {
            let bubble_id = eph.create_bubble(&ctx, None, vec![]).await?.bubble_id();

            eph.extend_bubble_ttl(&ctx, bubble_id, Some(Duration::from_mins(2)))
                .await?;

            assert_eq!(
                blob_refresh_requested_at(&ctx, &eph, bubble_id).await?,
                None,
                "The blobs of a regular bubble carry no expiry, so extending it should not request a blob refresh"
            );
            Ok(())
        })
        .await
    }

    #[mononoke::fbinit_test]
    async fn label_changes_request_blob_refresh_test(fb: FacebookInit) -> Result<()> {
        let (ctx, eph) = bootstrap_for_refresh_requests(fb)?;
        let cases: [(&str, bool, &[&str], bool, &[&str], bool); 8] = [
            ("adding a new label", true, &[], true, &["a"], true),
            ("adding another new label", true, &["a"], true, &["b"], true),
            (
                "adding a label the bubble has",
                true,
                &["a"],
                true,
                &["a"],
                false,
            ),
            (
                "removing a label the bubble has",
                true,
                &["a"],
                false,
                &["a"],
                true,
            ),
            (
                "removing a label the bubble lacks",
                true,
                &["a"],
                false,
                &["b"],
                false,
            ),
            (
                "removing all labels of a labelled bubble",
                true,
                &["a"],
                false,
                &[],
                true,
            ),
            (
                "removing all labels of an unlabelled bubble",
                true,
                &[],
                false,
                &[],
                false,
            ),
            (
                "adding a label to a regular bubble",
                false,
                &[],
                true,
                &["a"],
                false,
            ),
        ];

        for (description, ttl_bubble, initial, add, change, expect_request) in cases {
            let requested_at = with_ttl_rollout(ttl_bubble, async {
                let to_strings = |labels: &[&str]| -> Vec<String> {
                    labels.iter().map(|label| label.to_string()).collect()
                };
                let bubble_id = eph
                    .create_bubble(&ctx, None, to_strings(initial))
                    .await?
                    .bubble_id();
                if add {
                    eph.add_bubble_labels(&ctx, bubble_id, to_strings(change))
                        .await?;
                } else {
                    eph.remove_bubble_labels(&ctx, bubble_id, to_strings(change))
                        .await?;
                }
                blob_refresh_requested_at(&ctx, &eph, bubble_id).await
            })
            .await?;

            assert_eq!(
                requested_at.is_some(),
                expect_request,
                "{description} should {}request a blob refresh",
                if expect_request { "" } else { "not " }
            );
        }
        Ok(())
    }

    mononoke_queries! {
        write InsertBubbleChangeset(
            repo_id: RepositoryId,
            cs_id: ChangesetId,
            bubble_id: BubbleId,
        ) {
            none,
            "INSERT INTO ephemeral_bubble_changeset_mapping (repo_id, cs_id, bubble_id, gen)
             VALUES ({repo_id}, {cs_id}, {bubble_id}, 1)"
        }
    }

    #[mononoke::fbinit_test]
    async fn bubble_from_changeset_reads_primary_when_replica_lags(fb: FacebookInit) -> Result<()> {
        // Given a store whose replica has not yet seen a snapshot that was
        // just written to the primary
        let initial = Duration::from_hours(30 * 24);
        let grace = Duration::from_hours(6);
        let mode = BubbleDeletionMode::MarkAndDelete;
        let (ctx, blobstore, _, primary) = bootstrap(fb, initial, grace, mode)?;
        let (_, _, _, replica) = bootstrap(fb, initial, grace, mode)?;
        let primary_connections = &primary.inner()?.connections;
        let eph = RepoEphemeralStore::new(
            REPO_ZERO,
            SqlConnections {
                write_connection: primary_connections.write_connection.clone(),
                read_master_connection: primary_connections.read_master_connection.clone(),
                read_connection: replica.inner()?.connections.read_connection.clone(),
            },
            blobstore,
            initial,
            grace,
            mode,
        );
        let bubble = eph.create_bubble(&ctx, None, vec![]).await?;
        InsertBubbleChangeset::query(
            &primary_connections.write_connection,
            ctx.sql_query_telemetry(),
            &REPO_ZERO,
            &ONES_CSID,
            &bubble.bubble_id(),
        )
        .await?;

        // When the snapshot's bubble is looked up
        let found = eph.bubble_from_changeset(&ctx, &ONES_CSID).await?;

        // Then it is found on the primary
        assert_eq!(found, Some(bubble.bubble_id()));
        Ok(())
    }
}
