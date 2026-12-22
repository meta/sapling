/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Repos the manifest does not list, found by name as their entity in the
//! `mononoke_repos` CPEntity tenant, at [`RepoEntityId::config_path`].
//! Meta-only: nothing outside Meta serves CPEntity paths.
//!
//! The entity is read through Configerator like a spec: Falcon pushes each
//! change and the proxy serves it from its cache, so nothing polls. Only
//! Configerator serves CPEntity paths, so it is read from there even when
//! specs come from files.

use cached_config::ConfigStore;
use metaconfig_parser::configerator_repo_spec_handle;
use metaconfig_repo_entity::RepoEntityId;

use super::RepoSpecHandle;
use super::SpecSource;
use super::serves_unlisted;

/// Subscribes to the entity of the repo called `name` in `config_store`, the
/// Configerator store, if the entity serves `tier`. Callers read it only while
/// the knob is on for `name`. A missing entity registers no subscription, and
/// a rejected one unsubscribes on drop.
pub(crate) fn find_unlisted(
    config_store: &ConfigStore,
    tier: &str,
    name: &str,
) -> Option<RepoSpecHandle> {
    let path = RepoEntityId::new(name).config_path();
    let handle = configerator_repo_spec_handle(&path, config_store).ok()?;
    serves_unlisted(&handle.get(), name, tier).then_some(RepoSpecHandle {
        config_path: path,
        handle,
        source: SpecSource::CpEntity,
    })
}

#[cfg(test)]
pub(crate) mod tests;
