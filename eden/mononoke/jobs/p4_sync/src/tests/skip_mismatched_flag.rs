/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use super::*;

#[mononoke::test]
fn test_skip_mismatched_revisions_names_its_own_servers() {
    let args = P4SyncArgs::try_parse_from([
        "p4_sync",
        "--exit-file",
        "/exit",
        "--p4-binary",
        "/mononoke/p4",
        "--skip-mismatched-revisions",
        "p4main",
        "--skip-unreadable-revisions",
        "p4main",
        "--skip-unreadable-revisions",
        "other",
        "--skip-mismatched-revisions",
        "test1",
    ])
    .unwrap_or_else(|error| panic!("{error}"));

    assert_eq!(vec!["p4main", "test1"], args.skip_mismatched_servers);
    assert_eq!(vec!["p4main", "other"], args.skip_unreadable_servers);
}
