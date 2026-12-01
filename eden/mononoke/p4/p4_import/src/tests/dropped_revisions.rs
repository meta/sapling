/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use super::unreadable_revisions::approving;
use super::unreadable_revisions::file_at;
use super::unreadable_revisions::prints;
use super::*;

/// A file `X.DSN`, then two short-lived files under it as if it were a directory, which
/// Perforce allows, then an edit of the file.
fn files_under_a_file() -> FakeSource {
    FakeSource::default()
        .with_changelist(
            1271416,
            &[("//test1/X.DSN", 1, Action::Add, Some(b"one\n"))],
        )
        .with_changelist(
            1271423,
            &[("//test1/X.DSN/a.DSN", 1, Action::Branch, Some(b"one\n"))],
        )
        .with_changelist(
            1271424,
            &[("//test1/X.DSN/b.DSN", 1, Action::Branch, Some(b"one\n"))],
        )
        .with_changelist(1271425, &[("//test1/X.DSN/a.DSN", 2, Action::Delete, None)])
        .with_changelist(1271426, &[("//test1/X.DSN/b.DSN", 2, Action::Delete, None)])
        .with_changelist(
            1384873,
            &[("//test1/X.DSN", 2, Action::Edit, Some(b"two\n"))],
        )
        .with_branch("//test1/X.DSN/a.DSN", "//test1/X.DSN")
        .with_branch("//test1/X.DSN/b.DSN", "//test1/X.DSN")
}

const CHANGES: [u64; 6] = [1271416, 1271423, 1271424, 1271425, 1271426, 1384873];

const DROPPED: [(u64, &str, u32); 4] = [
    (1271423, "//test1/X.DSN/a.DSN", 1),
    (1271424, "//test1/X.DSN/b.DSN", 1),
    (1271425, "//test1/X.DSN/a.DSN", 2),
    (1271426, "//test1/X.DSN/b.DSN", 2),
];

fn dropping(entries: &[(u64, &str, u32)]) -> ImportOptions {
    ImportOptions {
        dropped_revisions: approving(entries).unreadable_revisions,
        ..Default::default()
    }
}

#[mononoke::fbinit_test]
async fn test_files_under_a_file_fail_derivation_unless_dropped(fb: FacebookInit) -> Result<()> {
    let ctx = CoreContext::test_mock(fb);
    let repo: TestRepo = test_repo_factory::build_empty(fb).await?;
    let master = BookmarkKey::new("master")?;
    let source = files_under_a_file();
    let (first, rest) = CHANGES.split_first().unwrap();

    let batch = import_changelists(
        &ctx,
        &repo,
        &source,
        DEPOT,
        &master,
        &[*first],
        &ImportOptions::default(),
    )
    .await?;
    let base = batch.changelists[0].cs_id;
    assert_eq!(Some(base), bookmark_target(&ctx, &repo, &master).await?);

    let error = import_changelists(
        &ctx,
        &repo,
        &source,
        DEPOT,
        &master,
        rest,
        &ImportOptions::default(),
    )
    .await
    .unwrap_err();

    // Several derived types derive concurrently and each reports the clash in its own words.
    assert!(format!("{error:#}").contains("X.DSN"), "{error:#}");
    assert_eq!(Some(base), bookmark_target(&ctx, &repo, &master).await?);
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_dropped_revisions_have_no_file_change_and_are_reported(
    fb: FacebookInit,
) -> Result<()> {
    let (ctx, dir) = scuba_logging_context(fb)?;
    let repo: TestRepo = test_repo_factory::build_empty(fb).await?;
    let master = BookmarkKey::new("master")?;
    let source = files_under_a_file();

    let batch = import_changelists(
        &ctx,
        &repo,
        &source,
        DEPOT,
        &master,
        &CHANGES,
        &dropping(&DROPPED),
    )
    .await?;

    let imported: Vec<_> = batch.changelists.iter().map(|i| i.change).collect();
    assert_eq!(CHANGES.to_vec(), imported);
    let head = batch.changelists[5].cs_id;
    assert_eq!(Some(head), bookmark_target(&ctx, &repo, &master).await?);
    for imported in &batch.changelists[1..5] {
        let changeset = imported.cs_id.load(&ctx, repo.repo_blobstore()).await?;
        assert_eq!(0, changeset.file_changes().count(), "{}", imported.change);
        assert_eq!(0, imported.unreadable_revisions, "{}", imported.change);
        let file = file_at(&ctx, &repo, imported.cs_id, "X.DSN").await?;
        assert!(file.is_some(), "X.DSN stays a file at {}", imported.change);
    }
    let changeset = head.load(&ctx, repo.repo_blobstore()).await?;
    assert_eq!(
        vec![("X.DSN".to_owned(), Some(Bytes::from_static(b"two\n")), None)],
        files(&ctx, &repo, &changeset).await?
    );
    for copy in ["X.DSN/a.DSN", "X.DSN/b.DSN"] {
        assert_eq!(None, file_at(&ctx, &repo, head, copy).await?, "{copy}");
    }
    assert_eq!(2, prints(&source), "only X.DSN#1 and #2 are printed");

    let rows = scuba_rows(&dir, "P4 revision skipped")?;
    let columns: Vec<_> = rows
        .iter()
        .map(|row| {
            (
                row["p4_change"].clone(),
                row["revision"].clone(),
                row["depot_path"].clone(),
                row["skip_reason"].clone(),
            )
        })
        .collect();
    let expected: Vec<_> = DROPPED
        .iter()
        .map(|&(change, depot_path, revision)| {
            (
                Value::from(change),
                Value::from(revision),
                Value::from(depot_path),
                Value::from("dropped_approved"),
            )
        })
        .collect();
    assert_eq!(expected, columns);
    Ok(())
}
