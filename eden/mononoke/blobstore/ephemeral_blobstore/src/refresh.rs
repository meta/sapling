/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use blobstore::BlobExpiry;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshBlobExpiryOutcome {
    Refreshed {
        expiry: BlobExpiry,
        keys_updated: usize,
        keys_absent: usize,
    },
    BubbleMissing {
        keys_updated: usize,
        keys_absent: usize,
    },
    BubbleExpired {
        keys_updated: usize,
        keys_absent: usize,
    },
    TtlDisabled,
}
