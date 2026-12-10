/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use bookmarks_types::BookmarkKey;
use bookmarks_types::BookmarkKind;
use context::CoreContext;

use super::CommitInfo;

pub(super) fn extract_external_id(_message: &str) -> Option<u64> {
    None
}

pub(super) fn annotate_external_ids(
    _ctx: &CoreContext,
    _repo_name: &str,
    _bookmark: Option<(&BookmarkKey, BookmarkKind)>,
    _commit_infos: &[CommitInfo],
) {
}
