/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Where a repo's `RepoSpec` comes from. Each subscribed spec records the
//! source it was found in, and that source decides whether the repo stays
//! served, so the rest of the crate never asks where a spec came from.

use anyhow::Context;
use anyhow::Result;
use cached_config::ConfigHandle;
use cached_config::ConfigStore;
use metaconfig_parser::ServiceManifest;
use metaconfig_parser::configerator_repo_spec_handle;
use metaconfig_types::RepoConfig;
use repos::RepoSpec;
use repos::TierRepoEntry;

/// Where a repo's spec was found.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SpecSource {
    /// The manifest lists the repo, with the path of its spec in the repo
    /// config store. The repo is served while the manifest lists it.
    Listed,
}

impl SpecSource {
    /// The config of the repo called `name` from `spec` on `tier`, resolved
    /// with `manifest`'s storage configs and presets. A listed repo must match
    /// its manifest entry.
    pub(crate) fn repo_config(
        self,
        manifest: &ServiceManifest,
        name: &str,
        spec: RepoSpec,
        tier: &str,
    ) -> Result<RepoConfig> {
        match self {
            SpecSource::Listed => manifest.repo_config(name, spec, tier),
        }
    }
}

/// A subscription to one repo's `RepoSpec`, the config path it reads, and
/// the source it was found in.
#[derive(Clone)]
pub(crate) struct RepoSpecHandle {
    pub(crate) config_path: String,
    pub(crate) handle: ConfigHandle<RepoSpec>,
    pub(crate) source: SpecSource,
}

impl RepoSpecHandle {
    /// Subscribes to the spec of a repo the manifest lists.
    pub(crate) fn listed(entry: &TierRepoEntry, store: &ConfigStore) -> Result<Self> {
        let handle =
            configerator_repo_spec_handle(&entry.config_path, store).with_context(|| {
                format!(
                    "failed to subscribe to repo {} (config_path={})",
                    entry.repo_name, entry.config_path
                )
            })?;
        Ok(Self {
            config_path: entry.config_path.clone(),
            handle,
            source: SpecSource::Listed,
        })
    }

    /// Whether the repo called `name` stays served under `manifest`.
    pub(crate) fn keeps(&self, name: &str, manifest: &ServiceManifest) -> bool {
        match self.source {
            SpecSource::Listed => manifest.repo(name).is_some(),
        }
    }
}

#[cfg(fbcode_build)]
mod facebook;
