/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use p4_types::Md5Digest;
use p4_types::SizeAndDigest;

use super::*;

fn numbered(depot_path: &str, action: Action, rev: u32) -> FileRevision {
    FileRevision {
        revision: rev,
        ..revision(depot_path, action)
    }
}

/// A revision described as `size` bytes that prints one byte less, with MD5s of `byte`s.
fn mismatched(size: u64, byte: u8) -> WithoutContent {
    WithoutContent::Mismatched {
        described: SizeAndDigest {
            size,
            digest: Md5Digest::new([byte; 16]),
        },
        printed: SizeAndDigest {
            size: size - 1,
            digest: Md5Digest::new([byte + 1; 16]),
        },
    }
}

#[mononoke::test]
fn test_mismatched_revisions_are_deletions_listed_with_what_was_described_and_printed() {
    let changelist = changelist(vec![
        numbered("//test1/z.lib", Action::Edit, 3),
        numbered("//test1/b.h5", Action::Branch, 1),
        numbered("//test1/c.txt", Action::Edit, 2),
        numbered("//test1/u.txt", Action::Edit, 5),
        numbered("//other/d.lib", Action::Edit, 4),
    ]);
    let contents = contents(&["//test1/z.lib", "//test1/b.h5", "//test1/c.txt"]);
    let copy_sources = HashMap::from([("//test1/b.h5".to_owned(), path_in_repo("c.txt"))]);
    let without_content = HashMap::from([
        ("//test1/z.lib".to_owned(), mismatched(700, 0xA0)),
        ("//test1/b.h5".to_owned(), mismatched(90, 0x10)),
        ("//test1/u.txt".to_owned(), WithoutContent::Unreadable),
        ("//other/d.lib".to_owned(), mismatched(5, 0x50)),
    ]);

    let bcs = changeset_without_contents(
        DEPOT,
        SERVER_ID,
        &changelist,
        Some(ONES_CSID),
        &contents,
        &copy_sources,
        &without_content,
    )
    .unwrap();

    assert_eq!(
        vec![
            ("b.h5".to_owned(), FileChange::Deletion),
            ("c.txt".to_owned(), tracked(FileType::Regular)),
            ("u.txt".to_owned(), FileChange::Deletion),
            ("z.lib".to_owned(), FileChange::Deletion),
        ],
        changes_of(&bcs),
        "mismatched revisions lose their content and copy source, even when given them"
    );
    let expected = "1\t90\t10101010101010101010101010101010\t89\t11111111111111111111111111111111\tb.h5\n\
                    3\t700\tA0A0A0A0A0A0A0A0A0A0A0A0A0A0A0A0\t699\tA1A1A1A1A1A1A1A1A1A1A1A1A1A1A1A1\tz.lib\n";
    assert_eq!(
        Some(expected.as_bytes()),
        extra(&bcs, MISMATCHED_REVS_EXTRA),
        "sorted by repo path, without the other depot's file or the unreadable one"
    );
    assert_eq!(
        Some(&b"5\tu.txt\n"[..]),
        extra(&bcs, UNREADABLE_REVS_EXTRA),
        "a mismatched revision is not listed as unreadable"
    );
    let revs = P4FileRevs::from_bcs(&bcs).unwrap();
    assert_eq!(Some(3), revs.revision(&path_in_repo("z.lib")).unwrap());
    assert_eq!(Some(1), revs.revision(&path_in_repo("b.h5")).unwrap());
}

#[mononoke::test]
fn test_without_mismatched_revisions_there_is_no_extra() {
    let changelist = changelist(vec![
        numbered("//test1/a.txt", Action::Edit, 2),
        numbered("//test1/u.txt", Action::Edit, 5),
    ]);
    let contents = contents(&["//test1/a.txt"]);
    let unreadable = HashMap::from([("//test1/u.txt".to_owned(), WithoutContent::Unreadable)]);
    let build = |without_content: &HashMap<String, WithoutContent>| {
        changeset_without_contents(
            DEPOT,
            SERVER_ID,
            &changelist,
            Some(ONES_CSID),
            &contents,
            &HashMap::new(),
            without_content,
        )
        .unwrap()
    };

    let none = build(&unreadable);
    let mut elsewhere = unreadable.clone();
    elsewhere.insert("//other/a.txt".to_owned(), mismatched(5, 0x50));
    elsewhere.insert("//test1/b.txt".to_owned(), mismatched(5, 0x50));
    let elsewhere = build(&elsewhere);

    assert_eq!(None, extra(&none, MISMATCHED_REVS_EXTRA));
    assert_eq!(
        none.get_changeset_id(),
        elsewhere.get_changeset_id(),
        "paths that are not the changelist's files in the depot change nothing"
    );
}

fn path_in_repo(path: &str) -> NonRootMPath {
    NonRootMPath::new(path).unwrap()
}
