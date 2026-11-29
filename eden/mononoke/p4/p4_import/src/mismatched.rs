/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Revisions whose print runs clean but returns other content than describe's digest is of.
//! One is imported without content only if the caller asked for that and every one of
//! `PRINTS` prints of it returned the same content; anything else fails its changelist.

use std::time::Duration;

use p4_types::ContentMismatch;
use p4_types::FileRevision;
use p4_types::SizeAndDigest;

/// Prints of a revision, the first included, that must each return the same content, not
/// describe's, before the revision is imported without content.
pub(crate) const PRINTS: u32 = 3;

/// Imports any revision whose print runs clean but returns other content than describe's
/// digest is of, without content, once it has been printed `PRINTS` times, each read to its
/// end, and every print returned the same length and MD5. Only that: a revision one of whose
/// prints verifies is never skipped, and a print that fails any other way, or returns yet
/// another content, fails the changelist. A transfer cut short fails its print, so a clean
/// print that repeats byte for byte is what the server has for the revision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SkipMismatched {
    /// The wait before each print after the first.
    pub reprint_delay: Duration,
}

impl Default for SkipMismatched {
    fn default() -> Self {
        Self {
            reprint_delay: Duration::from_secs(1),
        }
    }
}

/// The mismatch that `error`, from printing and storing `revision`, reports for that
/// revision against the size and digest describe gave for it. One that names another
/// revision, was checked against other values, or whose MD5 is describe's, is not one.
pub(crate) fn content_mismatch<'a>(
    error: &'a anyhow::Error,
    revision: &FileRevision,
) -> Option<&'a ContentMismatch> {
    let described = SizeAndDigest {
        size: revision.size?,
        digest: revision.digest?,
    };
    error
        .downcast_ref::<ContentMismatch>()
        .or_else(|| {
            error
                .chain()
                .find_map(|cause| cause.downcast_ref::<ContentMismatch>())
        })
        .filter(|mismatch| {
            mismatch.depot_path == revision.depot_path
                && mismatch.revision == revision.revision
                && mismatch.described == described
                && mismatch.printed.digest != described.digest
        })
}
