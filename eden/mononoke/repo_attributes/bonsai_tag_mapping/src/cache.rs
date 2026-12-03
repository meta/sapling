/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::collections::HashSet;
use std::sync::Arc;

use anyhow::Context;
use anyhow::Result;
use arc_swap::ArcSwap;
use async_trait::async_trait;
use cloned::cloned;
use context::CoreContext;
use mononoke_macros::mononoke;
use mononoke_types::ChangesetId;
use mononoke_types::RepositoryId;
use mononoke_types::hash::GitSha1;
use repo_event_publisher::TagUpdateReceiver;
use sql_ext::Transaction;
use stats::define_stats;
use stats::prelude::TimeseriesStatic;
use tokio::sync::broadcast::error::RecvError;
use tokio::task::JoinHandle;
use tracing::error;
use tracing::info;

use crate::BonsaiTagMapping;
use crate::BonsaiTagMappingEntry;
use crate::Freshness;

type Swappable<T> = Arc<ArcSwap<T>>;

define_stats! {
    prefix = "mononoke.tags_cache_update";
    update_failure_count: timeseries(Average, Sum, Count),
}

pub struct CachedBonsaiTagMapping {
    inner: Arc<dyn BonsaiTagMapping>,
    entries: Swappable<Vec<BonsaiTagMappingEntry>>,
    updater_task: JoinHandle<()>,
}

impl CachedBonsaiTagMapping {
    pub async fn new(
        ctx: &CoreContext,
        inner: Arc<dyn BonsaiTagMapping>,
        update_notification_receiver: TagUpdateReceiver,
    ) -> Result<Self> {
        let initial_entries = inner
            .get_all_entries(ctx)
            .await
            .context("Error while getting initial set of bonsai tag mapping entries")?;
        let entries = Arc::new(ArcSwap::from_pointee(initial_entries));
        let updater_task = mononoke::spawn_task({
            cloned!(entries, inner);
            let ctx = ctx.clone();
            update_cache(ctx, entries, inner, update_notification_receiver)
        });
        Ok(Self {
            inner,
            entries,
            updater_task,
        })
    }
}

async fn update_cache(
    ctx: CoreContext,
    entries: Swappable<Vec<BonsaiTagMappingEntry>>,
    bonsai_tag_mapping: Arc<dyn BonsaiTagMapping>,
    mut update_notification_receiver: TagUpdateReceiver,
) {
    loop {
        let fallible_notification = update_notification_receiver.recv().await;
        match fallible_notification {
            Ok(_) => {
                info!("Received update notification from scribe for updating tags cache");
                match bonsai_tag_mapping.get_all_entries(&ctx).await {
                    Ok(new_entries) => {
                        let new_entries = Arc::new(new_entries);
                        entries.store(new_entries);
                        info!(
                            "Successfully updated the cache with new entries from the inner bonsai tag mapping"
                        );
                    }
                    Err(e) => {
                        error!(
                            "Failure in updating the cache with new entries from the inner bonsai tag mapping: {:?}",
                            e
                        );
                        // TODO(rajshar): Add ODS based alerting for this if the number of errors is high
                        STATS::update_failure_count.add_value(1);
                    }
                }
            }
            Err(RecvError::Closed) => {
                info!(
                    "Bonsai tag mapping update notification channel closed. Stop listening on notifications"
                );
                break;
            }
            Err(e) => {
                error!(
                    "Failure in receiving notification from tags scribe category. Error: {:?}",
                    e
                );
                // TODO(rajshar): Add ODS based alerting for this if the number of errors is high
                STATS::update_failure_count.add_value(1);
            }
        }
    }
}

impl Drop for CachedBonsaiTagMapping {
    fn drop(&mut self) {
        // Need to abort the task before dropping the cache mapping
        self.updater_task.abort();
    }
}

#[async_trait]
impl BonsaiTagMapping for CachedBonsaiTagMapping {
    /// The repository for which this mapping has been created
    fn repo_id(&self) -> RepositoryId {
        self.inner.repo_id()
    }

    /// Fetch all the tag mapping entries for the given repo
    async fn get_all_entries(&self, ctx: &CoreContext) -> Result<Vec<BonsaiTagMappingEntry>> {
        if justknobs::eval("scm/mononoke:enable_bonsai_tag_mapping_caching", None, None) {
            Ok(self.entries.load_full().to_vec())
        } else {
            self.inner.get_all_entries(ctx).await
        }
    }

    /// Fetch the tag mapping entries corresponding to the input changeset ids
    /// for the given repo
    async fn get_entries_by_changesets(
        &self,
        ctx: &CoreContext,
        changeset_ids: Vec<ChangesetId>,
    ) -> Result<Vec<BonsaiTagMappingEntry>> {
        if justknobs::eval("scm/mononoke:enable_bonsai_tag_mapping_caching", None, None) {
            let changeset_ids = changeset_ids.into_iter().collect::<HashSet<_>>();
            Ok(self
                .entries
                .load()
                .iter()
                .filter(|&entry| changeset_ids.contains(&entry.changeset_id))
                .cloned()
                .collect())
        } else {
            self.inner
                .get_entries_by_changesets(ctx, changeset_ids)
                .await
        }
    }

    /// Fetch the tag mapping entry corresponding to the tag name in the
    /// given repo, if one exists
    async fn get_entry_by_tag_name(
        &self,
        ctx: &CoreContext,
        tag_name: String,
        freshness: Freshness,
    ) -> Result<Option<BonsaiTagMappingEntry>> {
        match freshness {
            // If the caller wants the latest view of data, we delegate to the inner bonsai tag mapping
            // instead of relying on the cache
            Freshness::Latest => {
                self.inner
                    .get_entry_by_tag_name(ctx, tag_name, freshness)
                    .await
            }
            Freshness::MaybeStale => {
                if justknobs::eval("scm/mononoke:enable_bonsai_tag_mapping_caching", None, None) {
                    let entry = self
                        .entries
                        .load()
                        .iter()
                        .find(|&entry| entry.tag_name == tag_name)
                        .cloned();
                    Ok(entry)
                } else {
                    self.inner
                        .get_entry_by_tag_name(ctx, tag_name, freshness)
                        .await
                }
            }
        }
    }

    /// Fetch the tag mapping entries corresponding to the input tag hashes
    async fn get_entries_by_tag_hashes(
        &self,
        ctx: &CoreContext,
        tag_hashes: Vec<GitSha1>,
    ) -> Result<Vec<BonsaiTagMappingEntry>> {
        if justknobs::eval("scm/mononoke:enable_bonsai_tag_mapping_caching", None, None) {
            let tag_hashes = tag_hashes.into_iter().collect::<HashSet<_>>();
            Ok(self
                .entries
                .load()
                .iter()
                .filter(|&entry| tag_hashes.contains(&entry.tag_hash))
                .cloned()
                .collect())
        } else {
            self.inner.get_entries_by_tag_hashes(ctx, tag_hashes).await
        }
    }

    /// Fetch the tag mapping entries corresponding to the input tag names
    /// for the given repo in a single call, instead of one lookup per name
    async fn get_entries_by_tag_names(
        &self,
        ctx: &CoreContext,
        tag_names: Vec<String>,
    ) -> Result<Vec<BonsaiTagMappingEntry>> {
        if justknobs::eval("scm/mononoke:enable_bonsai_tag_mapping_caching", None, None) {
            let tag_names = tag_names.into_iter().collect::<HashSet<_>>();
            Ok(self
                .entries
                .load()
                .iter()
                .filter(|&entry| tag_names.contains(&entry.tag_name))
                .cloned()
                .collect())
        } else {
            self.inner.get_entries_by_tag_names(ctx, tag_names).await
        }
    }

    /// Add new tag name to bonsai changeset mappings
    async fn add_or_update_mappings(
        &self,
        ctx: &CoreContext,
        entries: Vec<BonsaiTagMappingEntry>,
    ) -> Result<()> {
        // Writes are directly delegated to inner bonsai tag mapping
        self.inner.add_or_update_mappings(ctx, entries).await
    }

    /// Delete existing bonsai tag mappings based on the input tag names
    async fn delete_mappings_by_name(
        &self,
        ctx: &CoreContext,
        tag_names: Vec<String>,
    ) -> Result<()> {
        // Writes are directly delegated to inner bonsai tag mapping
        self.inner.delete_mappings_by_name(ctx, tag_names).await
    }

    async fn add_or_update_mappings_in_transaction(
        &self,
        ctx: &CoreContext,
        entries: Vec<BonsaiTagMappingEntry>,
        transaction: Transaction,
    ) -> Result<Transaction> {
        // Delegated to inner; cache refreshes via scribe after the commit.
        self.inner
            .add_or_update_mappings_in_transaction(ctx, entries, transaction)
            .await
    }

    async fn delete_mappings_by_name_in_transaction(
        &self,
        ctx: &CoreContext,
        tag_names: Vec<String>,
        transaction: Transaction,
    ) -> Result<Transaction> {
        self.inner
            .delete_mappings_by_name_in_transaction(ctx, tag_names, transaction)
            .await
    }
}
