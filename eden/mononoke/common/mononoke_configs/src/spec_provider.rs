/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Where a repo's `RepoSpec` comes from. Each subscribed spec records the
//! source it was found in, and that source decides whether the repo stays
//! served, so the rest of the crate never asks where a spec came from.
//!
//! Only the manifest's source is here. A source that finds repos the
//! manifest does not list, by name, lives in `facebook`; outside fbcode,
//! `oss` has none.

#[cfg(fbcode_build)]
pub(crate) mod facebook;
#[cfg(not(fbcode_build))]
mod oss;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use cached_config::ConfigHandle;
use cached_config::ConfigStore;
use metaconfig_parser::ConfigFor;
use metaconfig_parser::ServiceManifest;
use metaconfig_parser::configerator_repo_spec_handle;
use metaconfig_parser::parse_repo_spec;
use metaconfig_types::RepoConfig;
use repos::RepoSpec;
use repos::TierRepoEntry;

#[cfg(fbcode_build)]
pub(crate) use self::facebook::find_unlisted;
#[cfg(not(fbcode_build))]
pub(crate) use self::oss::find_unlisted;

/// Per repo name prefix (switch = the repo's name, or its part before one of
/// its `/`s): find a repo the manifest does not list by name. On for
/// `cpentity`, it finds `cpentity/test1`; a repo it is not on for is never
/// looked up.
pub(crate) const RESOLVE_UNLISTED_REPOS_KNOB: &str = "scm/mononoke:resolve_unlisted_repos_by_name";

/// Whether the repo called `name` is found by name when the manifest does not
/// list it.
pub(crate) fn unlisted_repos_enabled(name: &str) -> bool {
    name_prefixes(name)
        .any(|prefix| justknobs::eval(RESOLVE_UNLISTED_REPOS_KNOB, None, Some(prefix)))
}

/// The switch values the knob is evaluated with for `name`: `a`, `a/b` and
/// `a/b/c` for `a/b/c`.
fn name_prefixes(name: &str) -> impl Iterator<Item = &str> {
    name.match_indices('/')
        .map(|(end, _)| &name[..end])
        .chain([name])
}

/// Whether `spec` lets a task on `tier` serve the repo called `name` without
/// a manifest entry.
pub(crate) fn serves_unlisted(spec: &RepoSpec, name: &str, tier: &str) -> bool {
    spec.enabled && spec.repo_name == name && spec.tiers.iter().any(|t| t == tier)
}

/// The manifest entry of the repo with `repo_id`, which a repo found by name
/// must not take: both would share that id's storage.
fn listed_with_id(manifest: &ServiceManifest, repo_id: i32) -> Option<&TierRepoEntry> {
    manifest
        .repos()
        .iter()
        .find(|entry| entry.repo_id == repo_id)
}

/// Where a repo's spec was found.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SpecSource {
    /// The manifest lists the repo, with the path of its spec in the repo
    /// config store. The repo is served while the manifest lists it.
    Listed,
    /// The manifest does not list the repo: it was found by name as its entity
    /// in the `mononoke_repos` CPEntity tenant.
    #[cfg(fbcode_build)]
    CpEntity,
}

impl SpecSource {
    /// Whether the source found the repo by name, so its spec decides whether
    /// it is served. A listed repo stays until a manifest pass drops it.
    pub(crate) fn decided_by_spec(self) -> bool {
        match self {
            SpecSource::Listed => false,
            #[cfg(fbcode_build)]
            SpecSource::CpEntity => true,
        }
    }

    /// The config of the repo called `name` from `spec` for `config_for`, resolved
    /// with `manifest`'s storage configs and presets. A repo the manifest lists
    /// must match its manifest entry, whatever source found it; a repo found by
    /// name and not listed has none, and must not take the repo id of a repo
    /// the manifest lists.
    pub(crate) fn repo_config(
        self,
        manifest: &ServiceManifest,
        name: &str,
        spec: RepoSpec,
        config_for: ConfigFor,
    ) -> Result<RepoConfig> {
        if !self.decided_by_spec() || manifest.repo(name).is_some() {
            return manifest.repo_config(name, spec, config_for);
        }
        let config = parse_repo_spec(
            spec,
            config_for,
            &manifest.storage,
            manifest.presets.as_ref(),
        )
        .with_context(|| format!("Failed to parse RepoSpec for repo {name}"))?;
        if let Some(listed) = listed_with_id(manifest, config.repoid.id()) {
            bail!(
                "Repo {name} has repo id {}, which the manifest lists for repo {}",
                config.repoid,
                listed.repo_name
            );
        }
        Ok(config)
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

    /// Whether the repo called `name` stays served on `tier` under `manifest`:
    /// while the manifest lists it, and a repo found by name also while the
    /// knob is on for it, its spec serves `tier` and the manifest lists no repo
    /// with its repo id. Once the manifest lists a
    /// repo found by name, `move_repo_handles` moves its handle to the spec the
    /// manifest names, as it moves any spec.
    pub(crate) fn keeps(&self, name: &str, manifest: &ServiceManifest, tier: &str) -> bool {
        if manifest.repo(name).is_some() {
            return true;
        }
        let spec = self.handle.get();
        self.source.decided_by_spec()
            && unlisted_repos_enabled(name)
            && serves_unlisted(&spec, name, tier)
            && listed_with_id(manifest, spec.repo_id).is_none()
    }
}

#[cfg(test)]
mod tests {
    use mononoke_macros::mononoke;

    use super::name_prefixes;

    #[mononoke::test]
    fn test_name_prefixes() {
        assert_eq!(name_prefixes("repo").collect::<Vec<_>>(), ["repo"]);
        assert_eq!(
            name_prefixes("cpentity/test1").collect::<Vec<_>>(),
            ["cpentity", "cpentity/test1"],
        );
        assert_eq!(
            name_prefixes("a/b/c").collect::<Vec<_>>(),
            ["a", "a/b", "a/b/c"],
        );
    }
}
