/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! No source finds repos the manifest does not list outside fbcode.

use cached_config::ConfigStore;

use super::RepoSpecHandle;

pub(crate) fn find_unlisted(
    _config_store: &ConfigStore,
    _tier: &str,
    _name: &str,
) -> Option<RepoSpecHandle> {
    None
}
