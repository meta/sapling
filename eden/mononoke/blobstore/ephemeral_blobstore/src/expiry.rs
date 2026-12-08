/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::time::Duration;

use blobstore::BlobExpiry;
use mononoke_types::DateTime;

pub(crate) const BLOB_TTL_ROLLOUT_JK: &str = "scm/mononoke:ephemeral_store_blob_ttl_rollout";

pub(crate) const BLOB_EXPIRATION_GRACE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

pub(crate) fn new_bubble_is_ttl_bubble(unix_name: Option<&str>) -> bool {
    justknobs::eval(BLOB_TTL_ROLLOUT_JK, None, unix_name)
}

pub(crate) fn blob_expiry_for(expires_at: DateTime, has_labels: bool) -> BlobExpiry {
    if has_labels {
        BlobExpiry::Never
    } else {
        BlobExpiry::AtUnixSeconds(expires_at.timestamp_secs())
    }
}
