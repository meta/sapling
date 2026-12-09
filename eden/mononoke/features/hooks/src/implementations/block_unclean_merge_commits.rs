/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::collections::HashMap;

use anyhow::Context;
use anyhow::Error;
use anyhow::Result;
use anyhow::anyhow;
use async_trait::async_trait;
use bookmarks::BookmarkKey;
use commit_graph::CommitGraphArc;
use content_manifest_derivation::RootContentManifestId;
use context::CoreContext;
use derivation_queue_thrift::DerivationPriority;
use futures::stream;
use futures::stream::TryStreamExt;
use itertools::Itertools;
use manifest::ManifestOps;
use metaconfig_types::HookConfig;
use mononoke_types::BonsaiChangeset;
use mononoke_types::ChangesetId;
use mononoke_types::ContentManifestId;
use mononoke_types::FileChange;
use mononoke_types::NonRootMPath;
use regex::Regex;
use repo_blobstore::RepoBlobstoreArc;
use repo_derived_data::RepoDerivedDataRef;
use serde::Deserialize;

use crate::ChangesetHook;
use crate::CrossRepoPushSource;
use crate::HookExecution;
use crate::HookRepo;
use crate::PushAuthoredBy;
use crate::Pushvars;
use crate::hook_messages::HookMessages;
use crate::hook_messages::hook_messages;

hook_messages! {
    /// Messages of the `block_unclean_merge_commits` hook.
    pub(crate) struct BlockUncleanMergeCommitsMessages for "block_unclean_merge_commits" {
        /// A merge with resolved conflicts, pushed to a bookmark matching
        /// `only_check_branches_matching_regex`.
        unclean_merge_on_bookmark(
            /// The `only_check_branches_matching_regex` regex.
            regex,
        ) = "The bookmark matching regex ${regex} can't have merge commits with conflicts, even if they have been resolved";
        /// A merge with resolved conflicts.
        unclean_merge() = "The repo can't have merge commits with conflicts, even if they have been resolved";
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct BlockUncleanMergeCommitsConfig {
    #[serde(default, with = "serde_regex")]
    only_check_branches_matching_regex: Option<Regex>,
}

#[derive(Clone, Debug)]
pub struct BlockUncleanMergeCommitsHook {
    config: BlockUncleanMergeCommitsConfig,
    messages: BlockUncleanMergeCommitsMessages,
}

impl BlockUncleanMergeCommitsHook {
    pub fn new(config: &HookConfig) -> Result<Self> {
        Ok(Self {
            messages: BlockUncleanMergeCommitsMessages::new(config),
            ..Self::with_config(config.parse_options()?)?
        })
    }

    pub fn with_config(config: BlockUncleanMergeCommitsConfig) -> Result<Self> {
        Ok(Self {
            config,
            messages: BlockUncleanMergeCommitsMessages::default(),
        })
    }
}

#[async_trait]
impl ChangesetHook for BlockUncleanMergeCommitsHook {
    async fn run<'this: 'cs, 'ctx: 'this, 'cs, 'repo: 'cs>(
        &'this self,
        ctx: &'ctx CoreContext,
        hook_repo: &'repo HookRepo,
        bookmark: &BookmarkKey,
        changeset: &'cs BonsaiChangeset,
        _cross_repo_push_source: CrossRepoPushSource,
        _push_authored_by: PushAuthoredBy,
        _maybe_pushvars: Option<&'cs Pushvars>,
    ) -> Result<HookExecution, Error> {
        if bookmark.is_tag() {
            return Ok(HookExecution::accepted());
        }

        if !changeset.is_merge() {
            return Ok(HookExecution::accepted());
        }

        let fail_message = if let Some(regex) = &self.config.only_check_branches_matching_regex {
            if !regex.is_match(bookmark.as_str()) {
                return Ok(HookExecution::accepted());
            } else {
                self.messages.unclean_merge_on_bookmark(regex)
            }
        } else {
            self.messages.unclean_merge()
        };

        let parent_root_manifests: HashMap<ChangesetId, ContentManifestId> =
            stream::iter(changeset.parents().map(|p| {
                Ok(async move {
                    let root = hook_repo
                        .repo_derived_data()
                        .derive::<RootContentManifestId>(ctx, p, DerivationPriority::LOW)
                        .await
                        .with_context(|| "Can't lookup RootContentManifestId for ChangesetId")?
                        .into_content_manifest_id();
                    Ok::<_, anyhow::Error>((p, root))
                })
            }))
            .try_buffered(5)
            .try_collect()
            .await?;

        for (path, file_change) in changeset.file_changes() {
            if !is_file_change_clean(
                ctx,
                path,
                file_change,
                changeset,
                hook_repo,
                &parent_root_manifests,
            )
            .await?
            {
                return Ok(HookExecution::rejected(fail_message.into_rejection("Merge commits with conflicts, even if resolved are not allowed. If you think this is a false-positive, please add '@allow-unclean-merges' as a standalone line to the commit message")));
            }
        }

        Ok(HookExecution::accepted())
    }
}

async fn is_file_change_clean(
    ctx: &CoreContext,
    path: &NonRootMPath,
    file_change: &FileChange,
    changeset: &BonsaiChangeset,
    hook_repo: &HookRepo,
    parent_root_manifests: &HashMap<ChangesetId, ContentManifestId>,
) -> Result<bool> {
    match file_change {
        FileChange::Change(_) | FileChange::UntrackedChange(_) => {
            is_file_change_change_clean(
                ctx,
                path,
                file_change,
                changeset,
                hook_repo,
                parent_root_manifests,
            )
            .await
        }
        FileChange::Deletion | FileChange::UntrackedDeletion => {
            is_file_change_deletion_clean(ctx, path, changeset, hook_repo, parent_root_manifests)
                .await
        }
    }
}

async fn is_file_change_change_clean(
    ctx: &CoreContext,
    path: &NonRootMPath,
    file_change: &FileChange,
    changeset: &BonsaiChangeset,
    hook_repo: &HookRepo,
    parent_root_manifests: &HashMap<ChangesetId, ContentManifestId>,
) -> Result<bool> {
    let mut parents_with_different_content = 0;
    for parent in changeset.parents() {
        let parent_root_manifest = parent_root_manifests
            .get(&parent)
            .ok_or_else(|| anyhow!("Can't find previously stored root manifest"))?;
        if !change_the_same_in_parent(ctx, path, file_change, parent_root_manifest, hook_repo)
            .await?
        {
            parents_with_different_content += 1;
        }

        if parents_with_different_content > 1 {
            return Ok(false);
        }
    }

    // All parents have the same content or just one.
    Ok(true)
}

async fn is_file_change_deletion_clean(
    ctx: &CoreContext,
    path: &NonRootMPath,
    changeset: &BonsaiChangeset,
    hook_repo: &HookRepo,
    parent_root_manifests: &HashMap<ChangesetId, ContentManifestId>,
) -> Result<bool> {
    // Here, git straight up refuses to merge many branches if there are conflicts.
    if changeset.parents().count() > 2 {
        return Ok(false);
    }

    let (parent1, parent2) = changeset
        .parents()
        .collect_tuple()
        .ok_or_else(|| anyhow!("More than 2 expected parents"))?;

    let parent1_entry = parent_root_manifests
        .get(&parent1)
        .ok_or_else(|| anyhow!("Can't find previously stored root manifest"))?
        .find_entry(
            ctx.clone(),
            hook_repo.repo_blobstore_arc(),
            path.clone().into(),
        )
        .await?;

    let parent2_entry = parent_root_manifests
        .get(&parent2)
        .ok_or_else(|| anyhow!("Can't find previously stored root manifest"))?
        .find_entry(
            ctx.clone(),
            hook_repo.repo_blobstore_arc(),
            path.clone().into(),
        )
        .await?;

    match (parent1_entry.clone(), parent2_entry.clone()) {
        (Some(p1_e), Some(p2_e)) => Ok(p1_e == p2_e),
        (None, None) => Ok(true),
        _ => {
            let commit_graph = hook_repo.commit_graph_arc();
            let first_lcs_cs_id = if let Some(lcs_cs_id) = commit_graph
                .common_base(ctx, parent1, parent2)
                .await?
                .first()
            {
                lcs_cs_id.clone()
            } else {
                return Ok(false);
            };

            let lca_root_manifest = hook_repo
                .repo_derived_data()
                .derive::<RootContentManifestId>(ctx, first_lcs_cs_id, DerivationPriority::LOW)
                .await
                .with_context(|| "Can't lookup RootContentManifestId for ChangesetId")?
                .into_content_manifest_id();

            let lca_entry = lca_root_manifest
                .find_entry(
                    ctx.clone(),
                    hook_repo.repo_blobstore_arc(),
                    path.clone().into(),
                )
                .await?;

            let non_empty_parent = parent1_entry
                .xor(parent2_entry)
                .ok_or_else(|| anyhow!("Exactly one parent has to be non-empty"))?;

            if let Some(lca_e) = lca_entry {
                Ok(lca_e == non_empty_parent)
            } else {
                Ok(false)
            }
        }
    }
}

async fn change_the_same_in_parent(
    ctx: &CoreContext,
    child_path: &NonRootMPath,
    child_file_change: &FileChange,
    parent_root_manifest: &ContentManifestId,
    hook_repo: &HookRepo,
) -> Result<bool> {
    let parent_entry = if let Some(entry) = parent_root_manifest
        .find_entry(
            ctx.clone(),
            hook_repo.repo_blobstore_arc(),
            child_path.clone().into(),
        )
        .await?
    {
        entry
    } else {
        return Ok(false);
    };

    let Some(parent_manifest_file) = parent_entry.into_leaf() else {
        // In the child this was a file.
        return Ok(false);
    };

    Ok(child_file_change.content_id() == Some(parent_manifest_file.content_id))
}
