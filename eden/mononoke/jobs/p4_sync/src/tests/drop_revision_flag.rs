/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use super::*;

#[mononoke::test]
fn test_drop_revision_flag_repeats_and_names_itself_in_errors() {
    let argv = |extra: &[&'static str]| {
        [
            "p4_sync",
            "--exit-file",
            "/exit",
            "--p4-binary",
            "/mononoke/p4",
        ]
        .into_iter()
        .chain(extra.iter().copied())
        .collect::<Vec<_>>()
    };

    let args = P4SyncArgs::try_parse_from(argv(&[
        "--drop-revision",
        "p4main:7://depot/X.DSN/a.DSN#1",
        "--drop-revision",
        "p4main:9://depot/X.DSN/a.DSN#2",
    ]))
    .unwrap_or_else(|error| panic!("{error}"));
    let dropped: Vec<_> = args
        .drop_revisions
        .iter()
        .map(|flag| {
            (
                flag.alias.as_str(),
                flag.revision.change,
                flag.revision.revision,
            )
        })
        .collect();
    assert_eq!(vec![("p4main", 7, 1), ("p4main", 9, 2)], dropped);
    assert!(args.unreadable_revisions.is_empty());

    let error = parse_drop_revision("p4main:7://depot/X.DSN/a.DSN").unwrap_err();
    assert!(error.to_string().starts_with("--drop-revision"), "{error}");
}
