/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

pub(crate) const BLOB_TTL_ROLLOUT_JK: &str = "scm/mononoke:ephemeral_store_blob_ttl_rollout";

pub(crate) fn new_bubble_is_ttl_bubble(unix_name: Option<&str>) -> bool {
    justknobs::eval(BLOB_TTL_ROLLOUT_JK, None, unix_name)
}
