/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::collections::VecDeque;

use md5::Digest;
use md5::Md5;
use p4_types::ContentMismatch;
use p4_types::Md5Digest;
use p4_types::SizeAndDigest;

use super::content_reuse::with_revisions;
use super::unreadable_revisions::extra;
use super::*;
use crate::mismatched::content_mismatch;

/// What describe's size and digest of `//test1/a.bin#2` are of.
const DESCRIBED: &[u8] = b"two\0bytes more\n";
/// `DESCRIBED` two bytes short, as a damaged archive prints it.
const SHORT: &[u8] = b"two\0bytes mor";
/// As long as `SHORT`, but other bytes.
const OTHER_SHORT: &[u8] = b"two\0bytes mo\n";
/// As long as `DESCRIBED`, but other bytes.
const SAME_SIZE: &[u8] = b"two\0bytes less\n";
const LONG: &[u8] = b"two\0bytes more\n\n";
const A_BIN_2: &str = "//test1/a.bin#2";

fn digest(content: &[u8]) -> Md5Digest {
    Md5Digest::new(Md5::digest(content).into())
}

fn size_and_digest(content: &[u8]) -> SizeAndDigest {
    SizeAndDigest {
        size: content.len() as u64,
        digest: digest(content),
    }
}

/// What a print of a revision does.
enum Print {
    /// p4 exits 0 with nothing on stderr, having printed these bytes.
    Clean(&'static [u8]),
    /// p4 cannot connect.
    ConnectionReset,
    /// p4 prints these bytes and then loses its connection.
    CutShort(&'static [u8]),
    /// The server says it has no archive of the revision.
    ArchiveMissing,
}

/// A source whose prints of a `path#rev` do what is queued for it, one entry per print, and
/// print `inner`'s content of it once the queue is empty. A clean print is checked against
/// describe's size and digest as the CLI source checks it: content with another MD5 is
/// followed by an error with a `ContentMismatch`.
struct Checked {
    inner: FakeSource,
    queued: Mutex<HashMap<String, VecDeque<Print>>>,
    /// The `path#rev` of each print, in order.
    printed: Mutex<Vec<String>>,
}

impl Checked {
    fn new(inner: FakeSource) -> Self {
        Self {
            inner,
            queued: Mutex::default(),
            printed: Mutex::default(),
        }
    }

    fn first(self, key: &str, prints: impl IntoIterator<Item = Print>) -> Self {
        self.queued
            .lock()
            .unwrap()
            .insert(key.to_owned(), prints.into_iter().collect());
        self
    }

    fn prints_of(&self, key: &str) -> usize {
        let printed = self.printed.lock().unwrap();
        printed.iter().filter(|printed| *printed == key).count()
    }
}

#[async_trait]
impl ChangeSource for Checked {
    async fn server_info(&self) -> Result<ServerInfo> {
        self.inner.server_info().await
    }

    async fn latest_change(&self) -> Result<u64> {
        self.inner.latest_change().await
    }

    async fn depots(&self) -> Result<Vec<Depot>> {
        self.inner.depots().await
    }

    async fn submitted_changes(
        &self,
        depot_root: &str,
        after: Option<u64>,
        upto: u64,
        limit: usize,
    ) -> Result<Vec<u64>> {
        self.inner
            .submitted_changes(depot_root, after, upto, limit)
            .await
    }

    async fn describe(&self, change: u64) -> Result<Changelist> {
        self.inner.describe(change).await
    }

    async fn print(&self, file: &FileRevision) -> Result<BoxStream<'static, Result<Bytes>>> {
        self.printed.lock().unwrap().push(key(file));
        let queued = self
            .queued
            .lock()
            .unwrap()
            .get_mut(&key(file))
            .and_then(VecDeque::pop_front);
        let content = match queued {
            Some(Print::Clean(content)) => content,
            Some(Print::ConnectionReset) => return Err(anyhow!("connection reset")),
            Some(Print::CutShort(content)) => {
                let cut = [
                    Ok(Bytes::from_static(content)),
                    Err(anyhow!("TCP receive failed")),
                ];
                return Ok(stream::iter(cut).boxed());
            }
            Some(Print::ArchiveMissing) => {
                return Err(ArchiveUnreadable {
                    depot_path: file.depot_path.clone(),
                    revision: file.revision,
                    missing: true,
                }
                .into());
            }
            None => self
                .inner
                .contents
                .get(&key(file))
                .copied()
                .ok_or_else(|| anyhow!("unexpected print of {}", key(file)))?,
        };
        let described = SizeAndDigest {
            size: file.size.context("describe gave no size")?,
            digest: file.digest.context("describe gave no digest")?,
        };
        let printed = size_and_digest(content);
        let mut items = vec![Ok(Bytes::from_static(content))];
        if printed.digest != described.digest {
            let mismatch = ContentMismatch {
                depot_path: file.depot_path.clone(),
                revision: file.revision,
                described,
                printed,
            };
            items.push(Err(anyhow!("p4 printed other content").context(mismatch)));
        }
        Ok(stream::iter(items).boxed())
    }

    async fn integrations(
        &self,
        files: &[&FileRevision],
    ) -> Result<HashMap<String, Vec<Integration>>> {
        self.inner.integrations(files).await
    }
}

/// 7 adds `a.bin` and `keep.txt`, and 9 edits `a.bin` to `DESCRIBED` and adds `b.txt`. Every
/// revision prints what describe says.
fn add_and_edit_of_a_bin() -> FakeSource {
    let source = with_revisions(
        FakeSource::default(),
        7,
        &[
            ("//test1/a.bin", 1, Action::Add, "binary+Sw", b"one\n"),
            ("//test1/keep.txt", 1, Action::Add, "text", b"keep\n"),
        ],
    );
    with_revisions(
        source,
        9,
        &[
            ("//test1/a.bin", 2, Action::Edit, "binary+Sw", DESCRIBED),
            ("//test1/b.txt", 1, Action::Add, "text", b"b\n"),
        ],
    )
}

/// `add_and_edit_of_a_bin`, and 11 edits `a.bin` again.
fn edits_of_a_bin() -> FakeSource {
    with_revisions(
        add_and_edit_of_a_bin(),
        11,
        &[("//test1/a.bin", 3, Action::Edit, "binary+Sw", b"three\n")],
    )
}

/// `source` whose prints of `key` return `content`, whatever describe says of it.
fn printing(mut source: FakeSource, key: &str, content: &'static [u8]) -> FakeSource {
    source.contents.insert(key.to_owned(), content);
    source
}

/// Skips a mismatched revision after re-prints that follow each other at once.
fn skipping_mismatched() -> ImportOptions {
    ImportOptions {
        skip_mismatched: Some(SkipMismatched {
            reprint_delay: Duration::ZERO,
        }),
        ..Default::default()
    }
}

/// Skips an unreadable revision after five retries that follow each other at once.
fn skip_unreadable() -> Option<SkipUnreadable> {
    Some(SkipUnreadable {
        retries: 5,
        first_retry_delay: Duration::ZERO,
    })
}

fn mismatch_of(error: &anyhow::Error) -> Option<&ContentMismatch> {
    error.downcast_ref().or_else(|| {
        error
            .chain()
            .find_map(|cause| cause.downcast_ref::<ContentMismatch>())
    })
}

/// The `MISMATCHED_REVS_EXTRA` line of a revision described as `DESCRIBED` that prints
/// `printed`.
fn mismatched_line(revision: u32, path: &str, printed: &[u8]) -> String {
    format!(
        "{revision}\t{}\t{}\t{}\t{}\t{path}\n",
        DESCRIBED.len(),
        digest(DESCRIBED),
        printed.len(),
        digest(printed),
    )
}

#[mononoke::fbinit_test]
async fn test_a_revision_printing_the_same_other_content_every_time_is_skipped_and_recorded(
    fb: FacebookInit,
) -> Result<()> {
    // The filestore stops reading content once it is longer than described, and the first
    // try prints it again to measure it.
    for (printed, prints) in [(SHORT, 3), (SAME_SIZE, 3), (LONG, 4)] {
        let (ctx, dir) = scuba_logging_context(fb)?;
        let repo: TestRepo = test_repo_factory::build_empty(fb).await?;
        let master = BookmarkKey::new("master")?;
        let source = Checked::new(printing(edits_of_a_bin(), A_BIN_2, printed));

        let batch = import_changelists(
            &ctx,
            &repo,
            &source,
            DEPOT,
            &master,
            &[7, 9, 11],
            &skipping_mismatched(),
        )
        .await?;

        assert_eq!(prints, source.prints_of(A_BIN_2), "{printed:?}");
        let [_, skipped, edit] = &batch.changelists[..] else {
            panic!("three changelists expected: {batch:?}");
        };
        assert_eq!(
            Some(edit.cs_id),
            bookmark_target(&ctx, &repo, &master).await?
        );
        assert_eq!(
            (1, 0),
            (skipped.mismatched_revisions, skipped.unreadable_revisions)
        );
        let changeset = skipped.cs_id.load(&ctx, repo.repo_blobstore()).await?;
        assert_eq!(
            vec![
                ("a.bin".to_owned(), None, None),
                ("b.txt".to_owned(), Some(Bytes::from_static(b"b\n")), None),
            ],
            files(&ctx, &repo, &changeset).await?,
            "a.bin is deleted, not given what printed, and b.txt is imported"
        );
        assert_eq!(
            Some(mismatched_line(2, "a.bin", printed).as_bytes()),
            extra(&changeset, p4_transform::MISMATCHED_REVS_EXTRA),
            "{printed:?}"
        );
        assert_eq!(None, extra(&changeset, p4_transform::UNREADABLE_REVS_EXTRA));
        let revs = mononoke_types::P4FileRevs::from_bcs(&changeset).context("no p4-file-revs")?;
        assert_eq!(Some(2), revs.revision(&path("a.bin"))?);

        let changeset = edit.cs_id.load(&ctx, repo.repo_blobstore()).await?;
        assert_eq!(
            vec![(
                "a.bin".to_owned(),
                Some(Bytes::from_static(b"three\n")),
                None
            )],
            files(&ctx, &repo, &changeset).await?,
            "the next edit brings a.bin back"
        );

        let rows = scuba_rows(&dir, "P4 revision skipped")?;
        let [row] = &rows[..] else {
            panic!("one skipped revision expected: {rows:?}");
        };
        assert_eq!(row["p4_change"], 9);
        assert_eq!(row["changeset_id"], skipped.cs_id.to_string());
        assert_eq!(row["depot_path"], "//test1/a.bin");
        assert_eq!(row["revision"], 2);
        assert_eq!(row["skip_reason"], "content_mismatch");
        assert_eq!(row["described_size"], DESCRIBED.len());
        assert_eq!(row["described_digest"], digest(DESCRIBED).to_string());
        assert_eq!(row["printed_size"], printed.len());
        assert_eq!(row["printed_digest"], digest(printed).to_string());

        let rows = scuba_rows(&dir, "P4 changelist imported")?;
        let columns: Vec<_> = rows
            .iter()
            .map(|row| {
                (
                    row["p4_change"].clone(),
                    row.get("mismatched_revisions").cloned(),
                    row.get("unreadable_revisions").cloned(),
                )
            })
            .collect();
        assert_eq!(
            vec![
                (Value::from(7), None, None),
                (Value::from(9), Some(Value::from(1)), None),
                (Value::from(11), None, None),
            ],
            columns
        );
    }
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_a_mismatched_revision_fails_its_changelist_unless_asked_to_skip_it(
    fb: FacebookInit,
) -> Result<()> {
    let approving_it = HashSet::from([UnreadableRevision {
        change: 9,
        depot_path: "//test1/a.bin".to_owned(),
        revision: 2,
    }]);
    for options in [
        ImportOptions::default(),
        // What skips an unreadable revision does not skip a mismatched one.
        ImportOptions {
            skip_unreadable: skip_unreadable(),
            ..Default::default()
        },
        ImportOptions {
            unreadable_revisions: Arc::new(approving_it),
            ..Default::default()
        },
        ImportOptions {
            content_reuse: ContentReuse::On,
            skip_unreadable: skip_unreadable(),
            ..Default::default()
        },
    ] {
        let (ctx, dir) = scuba_logging_context(fb)?;
        let repo: TestRepo = test_repo_factory::build_empty(fb).await?;
        let master = BookmarkKey::new("master")?;
        let source = Checked::new(printing(edits_of_a_bin(), A_BIN_2, SHORT));

        let error = import_changelists(&ctx, &repo, &source, DEPOT, &master, &[7, 9], &options)
            .await
            .unwrap_err();

        assert_eq!(
            Some(size_and_digest(SHORT)),
            mismatch_of(&error).map(|mismatch| mismatch.printed),
            "{error:#}"
        );
        assert_eq!(1, source.prints_of(A_BIN_2), "it is not printed again");
        assert_eq!(None, bookmark_target(&ctx, &repo, &master).await?);
        assert_eq!(
            Vec::<Value>::new(),
            scuba_rows(&dir, "P4 revision skipped")?
        );
    }
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_a_reprint_of_yet_another_content_fails_the_changelist(
    fb: FacebookInit,
) -> Result<()> {
    // Another length, and the same length with another MD5; on either re-print.
    for prints in [
        vec![Print::Clean(SHORT), Print::Clean(LONG)],
        vec![Print::Clean(SHORT), Print::Clean(OTHER_SHORT)],
        vec![
            Print::Clean(SHORT),
            Print::Clean(SHORT),
            Print::Clean(OTHER_SHORT),
        ],
    ] {
        let ctx = CoreContext::test_mock(fb);
        let repo: TestRepo = test_repo_factory::build_empty(fb).await?;
        let master = BookmarkKey::new("master")?;
        let printed = prints.len();
        // Every print after these returns the first content again.
        let source =
            Checked::new(printing(edits_of_a_bin(), A_BIN_2, SHORT)).first(A_BIN_2, prints);

        let error = import_changelists(
            &ctx,
            &repo,
            &source,
            DEPOT,
            &master,
            &[7, 9],
            &skipping_mismatched(),
        )
        .await
        .unwrap_err();

        let text = format!("{error:#}");
        assert!(
            text.contains(&format!(
                "an earlier print of //test1/a.bin#2 returned {} bytes with MD5 {}",
                SHORT.len(),
                digest(SHORT)
            )),
            "{text}"
        );
        assert_eq!(
            printed,
            source.prints_of(A_BIN_2),
            "not printed again after the print that differs"
        );
        assert_eq!(None, bookmark_target(&ctx, &repo, &master).await?);
    }
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_a_reprint_that_verifies_is_imported_as_usual(fb: FacebookInit) -> Result<()> {
    for mismatches in [1, 2] {
        let (ctx, dir) = scuba_logging_context(fb)?;
        let repo: TestRepo = test_repo_factory::build_empty(fb).await?;
        let master = BookmarkKey::new("master")?;
        let source = Checked::new(edits_of_a_bin())
            .first(A_BIN_2, (0..mismatches).map(|_| Print::Clean(SHORT)));

        let batch = import_changelists(
            &ctx,
            &repo,
            &source,
            DEPOT,
            &master,
            &[7, 9],
            &skipping_mismatched(),
        )
        .await?;

        assert_eq!(
            mismatches + 2,
            source.prints_of(A_BIN_2),
            "the mismatches, the print that verifies, and the print that is stored"
        );
        let edit = &batch.changelists[1];
        assert_eq!(
            (0, 0),
            (edit.mismatched_revisions, edit.unreadable_revisions)
        );
        let changeset = edit.cs_id.load(&ctx, repo.repo_blobstore()).await?;
        assert_eq!(
            vec![
                (
                    "a.bin".to_owned(),
                    Some(Bytes::from_static(DESCRIBED)),
                    None
                ),
                ("b.txt".to_owned(), Some(Bytes::from_static(b"b\n")), None),
            ],
            files(&ctx, &repo, &changeset).await?
        );
        assert_eq!(None, extra(&changeset, p4_transform::MISMATCHED_REVS_EXTRA));
        assert_eq!(
            Vec::<Value>::new(),
            scuba_rows(&dir, "P4 revision skipped")?
        );
    }
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_a_print_that_fails_any_other_way_is_never_skipped(fb: FacebookInit) -> Result<()> {
    // The failure is the last of each: on the first print, and on either re-print.
    for prints in [
        vec![Print::ConnectionReset],
        vec![Print::CutShort(SHORT)],
        vec![Print::ArchiveMissing],
        vec![Print::Clean(SHORT), Print::ConnectionReset],
        vec![Print::Clean(SHORT), Print::CutShort(SHORT)],
        vec![Print::Clean(SHORT), Print::ArchiveMissing],
        vec![
            Print::Clean(SHORT),
            Print::Clean(SHORT),
            Print::ConnectionReset,
        ],
        vec![
            Print::Clean(SHORT),
            Print::Clean(SHORT),
            Print::CutShort(SHORT),
        ],
        // Storing after a re-print that verified.
        vec![
            Print::Clean(SHORT),
            Print::Clean(DESCRIBED),
            Print::ConnectionReset,
        ],
    ] {
        let (ctx, dir) = scuba_logging_context(fb)?;
        let repo: TestRepo = test_repo_factory::build_empty(fb).await?;
        let master = BookmarkKey::new("master")?;
        let printed = prints.len();
        // Every print after these returns the same other content.
        let source =
            Checked::new(printing(edits_of_a_bin(), A_BIN_2, SHORT)).first(A_BIN_2, prints);

        let result = import_changelists(
            &ctx,
            &repo,
            &source,
            DEPOT,
            &master,
            &[7, 9],
            &skipping_mismatched(),
        )
        .await;

        assert!(result.is_err(), "{printed} prints: {result:?}");
        assert_eq!(
            printed,
            source.prints_of(A_BIN_2),
            "not printed again after that failure"
        );
        assert_eq!(None, bookmark_target(&ctx, &repo, &master).await?);
        assert_eq!(
            Vec::<Value>::new(),
            scuba_rows(&dir, "P4 revision skipped")?
        );
    }
    Ok(())
}

/// With both skips on, as in production: neither counts the other's failures as its own.
#[mononoke::fbinit_test]
async fn test_a_revision_both_missing_and_mismatched_is_skipped_as_neither(
    fb: FacebookInit,
) -> Result<()> {
    for (prints, expected_prints) in [
        // A missing archive on a re-print is not retried into an unreadable revision.
        (vec![Print::Clean(SHORT), Print::ArchiveMissing], 2),
        // A mismatch on a retry of a missing archive is not re-printed into a mismatched one.
        (vec![Print::ArchiveMissing, Print::Clean(SHORT)], 2),
        // Nor is a missing archive when storing after a re-print that verified.
        (
            vec![
                Print::Clean(SHORT),
                Print::Clean(DESCRIBED),
                Print::ArchiveMissing,
            ],
            3,
        ),
    ] {
        let (ctx, dir) = scuba_logging_context(fb)?;
        let repo: TestRepo = test_repo_factory::build_empty(fb).await?;
        let master = BookmarkKey::new("master")?;
        // Every print after these returns the same other content.
        let source =
            Checked::new(printing(edits_of_a_bin(), A_BIN_2, SHORT)).first(A_BIN_2, prints);
        let options = ImportOptions {
            skip_unreadable: skip_unreadable(),
            ..skipping_mismatched()
        };

        let result =
            import_changelists(&ctx, &repo, &source, DEPOT, &master, &[7, 9], &options).await;

        assert!(result.is_err(), "{result:?}");
        assert_eq!(expected_prints, source.prints_of(A_BIN_2));
        assert_eq!(None, bookmark_target(&ctx, &repo, &master).await?);
        assert_eq!(
            Vec::<Value>::new(),
            scuba_rows(&dir, "P4 revision skipped")?
        );
    }
    Ok(())
}

#[mononoke::test]
fn test_only_a_mismatch_of_the_revision_against_its_describe_counts() {
    let revision = FileRevision {
        revision: 2,
        size: Some(DESCRIBED.len() as u64),
        digest: Some(digest(DESCRIBED)),
        ..revision("//test1/a.bin", Action::Edit, "binary+Sw", None)
    };
    let mismatch = ContentMismatch {
        depot_path: "//test1/a.bin".to_owned(),
        revision: 2,
        described: size_and_digest(DESCRIBED),
        printed: size_and_digest(SHORT),
    };
    let error = |mismatch: &ContentMismatch| {
        anyhow!("p4 printed other content")
            .context(mismatch.clone())
            .context("storing //test1/a.bin#2")
    };

    assert_eq!(
        Some(&mismatch),
        content_mismatch(&error(&mismatch), &revision)
    );
    for other in [
        ContentMismatch {
            depot_path: "//test1/b.bin".to_owned(),
            ..mismatch.clone()
        },
        ContentMismatch {
            revision: 3,
            ..mismatch.clone()
        },
        // Checked against another size or digest than describe gave for the revision.
        ContentMismatch {
            described: size_and_digest(SAME_SIZE),
            ..mismatch.clone()
        },
        ContentMismatch {
            described: SizeAndDigest {
                size: 1,
                ..mismatch.described
            },
            ..mismatch.clone()
        },
        // The printed content's MD5 is describe's: only the size is stale.
        ContentMismatch {
            printed: SizeAndDigest {
                size: SHORT.len() as u64,
                ..mismatch.described
            },
            ..mismatch.clone()
        },
    ] {
        assert_eq!(
            None,
            content_mismatch(&error(&other), &revision),
            "{other:?}"
        );
    }
    let without_digest = FileRevision {
        digest: None,
        ..revision.clone()
    };
    assert_eq!(None, content_mismatch(&error(&mismatch), &without_digest));
    assert_eq!(
        None,
        content_mismatch(&anyhow!("connection reset"), &revision)
    );
}

/// 7 adds `a.bin` and `keep.txt`; 9 edits `a.bin`, whose prints return `SHORT`, and adds
/// `b.txt`; 11 branches `c.bin` from `a.bin`, a lazy copy whose prints return `SHORT` too,
/// and `d.txt` from `keep.txt`; 13 edits `a.bin` again.
fn mismatched_edit_and_its_branch() -> FakeSource {
    let source = with_revisions(
        add_and_edit_of_a_bin(),
        11,
        &[
            ("//test1/c.bin", 1, Action::Branch, "binary+Sw", DESCRIBED),
            ("//test1/d.txt", 1, Action::Branch, "text", b"keep\n"),
        ],
    )
    .with_branch("//test1/c.bin", "//test1/a.bin")
    .with_branch("//test1/d.txt", "//test1/keep.txt");
    let source = with_revisions(
        source,
        13,
        &[("//test1/a.bin", 3, Action::Edit, "binary+Sw", b"three\n")],
    );
    let source = printing(source, A_BIN_2, SHORT);
    printing(source, "//test1/c.bin#1", SHORT)
}

/// The options the job runs with in production, with re-prints and retries at once.
fn production_options() -> ImportOptions {
    ImportOptions {
        fetch_during_build: true,
        index_built_files: true,
        content_reuse: ContentReuse::On,
        copy_sources_with_uploads: true,
        changelist_lookahead: 4,
        skip_unreadable: skip_unreadable(),
        ..skipping_mismatched()
    }
}

#[mononoke::fbinit_test]
async fn test_fetched_ahead_with_the_production_options_a_mismatched_revision_and_its_copy_are_skipped(
    fb: FacebookInit,
) -> Result<()> {
    let (ctx, dir) = scuba_logging_context(fb)?;
    let repo: TestRepo = test_repo_factory::build_empty(fb).await?;
    let master = BookmarkKey::new("master")?;
    let source = Checked::new(mismatched_edit_and_its_branch());

    let batch = import_changelists(
        &ctx,
        &repo,
        &source,
        DEPOT,
        &master,
        &[7, 9, 11, 13],
        &production_options(),
    )
    .await?;

    let mismatched: Vec<_> = batch
        .changelists
        .iter()
        .map(|imported| imported.mismatched_revisions)
        .collect();
    assert_eq!(vec![0, 1, 1, 0], mismatched);
    assert_eq!(3, source.prints_of(A_BIN_2));
    assert_eq!(3, source.prints_of("//test1/c.bin#1"));

    let edit = &batch.changelists[1];
    let changeset = edit.cs_id.load(&ctx, repo.repo_blobstore()).await?;
    assert_eq!(
        Some(mismatched_line(2, "a.bin", SHORT).as_bytes()),
        extra(&changeset, p4_transform::MISMATCHED_REVS_EXTRA)
    );

    let branches = &batch.changelists[2];
    let changeset = branches.cs_id.load(&ctx, repo.repo_blobstore()).await?;
    assert_eq!(
        vec![
            ("c.bin".to_owned(), None, None),
            (
                "d.txt".to_owned(),
                Some(Bytes::from_static(b"keep\n")),
                Some((path("keep.txt"), edit.cs_id)),
            ),
        ],
        files(&ctx, &repo, &changeset).await?,
        "the copy of the mismatched revision is deleted too, and the other branch is a copy"
    );
    assert_eq!(
        Some(mismatched_line(1, "c.bin", SHORT).as_bytes()),
        extra(&changeset, p4_transform::MISMATCHED_REVS_EXTRA)
    );
    assert_eq!(0, branches.dropped_copy_sources);

    let rows = scuba_rows(&dir, "P4 revision skipped")?;
    let skipped: Vec<_> = rows
        .iter()
        .map(|row| {
            (
                row["p4_change"].clone(),
                row["depot_path"].clone(),
                row["skip_reason"].clone(),
            )
        })
        .collect();
    assert_eq!(
        vec![
            (
                Value::from(9),
                Value::from("//test1/a.bin"),
                Value::from("content_mismatch")
            ),
            (
                Value::from(11),
                Value::from("//test1/c.bin"),
                Value::from("content_mismatch")
            ),
        ],
        skipped
    );
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_the_changesets_are_the_same_fetched_ahead_or_not(fb: FacebookInit) -> Result<()> {
    let ctx = CoreContext::test_mock(fb);
    let ids = |built: Vec<BuiltChangeset>| -> Vec<ChangesetId> {
        built
            .iter()
            .map(|built| built.changeset.get_changeset_id())
            .collect()
    };
    let changes = [7, 9, 11, 13];

    let repo: TestRepo = test_repo_factory::build_empty(fb).await?;
    let source = Checked::new(mismatched_edit_and_its_branch());
    let ahead = production_options();
    let ahead = build_changesets(&ctx, &repo, &source, DEPOT, None, &changes, &ahead).await?;

    let repo: TestRepo = test_repo_factory::build_empty(fb).await?;
    let source = Checked::new(mismatched_edit_and_its_branch());
    let one_at_a_time = ImportOptions {
        changelist_lookahead: 1,
        file_concurrency: 1,
        ..skipping_mismatched()
    };
    let one_at_a_time =
        build_changesets(&ctx, &repo, &source, DEPOT, None, &changes, &one_at_a_time).await?;

    assert_eq!(4, ahead.len());
    assert_eq!(ids(one_at_a_time), ids(ahead));
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_fetched_ahead_a_mismatched_revision_fails_its_changelist_without_the_flag(
    fb: FacebookInit,
) -> Result<()> {
    let ctx = CoreContext::test_mock(fb);
    let repo: TestRepo = test_repo_factory::build_empty(fb).await?;
    let source = Checked::new(mismatched_edit_and_its_branch());
    let options = ImportOptions {
        skip_mismatched: None,
        ..production_options()
    };

    let error = build_changesets(&ctx, &repo, &source, DEPOT, None, &[7, 9, 11, 13], &options)
        .await
        .unwrap_err();

    let text = format!("{error:#}");
    assert!(
        text.starts_with("building changelist 9: storing //test1/a.bin#2: "),
        "{text}"
    );
    assert!(mismatch_of(&error).is_some(), "{text}");
    assert_eq!(1, source.prints_of(A_BIN_2));
    Ok(())
}

/// A batch whose build budget runs out drops the fetches in flight: a revision that was
/// waiting to be printed again is neither printed again nor skipped.
#[mononoke::fbinit_test]
async fn test_a_batch_cut_while_a_revision_waits_for_its_reprint_skips_nothing(
    fb: FacebookInit,
) -> Result<()> {
    let ctx = CoreContext::test_mock(fb);
    let repo: TestRepo = test_repo_factory::build_empty(fb).await?;
    tokio::time::pause();
    let day = Duration::from_secs(24 * 60 * 60);
    let source = Checked::new(FakeSource {
        slow_describes: HashMap::from([(7, Duration::from_secs(601))]),
        ..printing(edits_of_a_bin(), A_BIN_2, SHORT)
    });
    let options = ImportOptions {
        fetch_during_build: true,
        changelist_lookahead: 2,
        max_build_time: Duration::from_secs(600),
        skip_mismatched: Some(SkipMismatched { reprint_delay: day }),
        ..Default::default()
    };

    let started = tokio::time::Instant::now();
    let built = build_changesets(&ctx, &repo, &source, DEPOT, None, &[7, 9, 11], &options).await?;

    let changes: Vec<_> = built.iter().map(|built| built.change).collect();
    assert_eq!(vec![7], changes);
    assert_eq!(Vec::<SkippedRevision>::new(), built[0].skipped_revisions);
    assert_eq!(1, source.prints_of(A_BIN_2), "printed once, then dropped");
    assert!(
        started.elapsed() < Duration::from_secs(700),
        "waited for the re-print: {:?}",
        started.elapsed()
    );
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_a_mismatched_copy_of_stored_content_is_reused_not_skipped(
    fb: FacebookInit,
) -> Result<()> {
    let ctx = CoreContext::test_mock(fb);
    let repo: TestRepo = test_repo_factory::build_empty(fb).await?;
    let source = with_revisions(
        FakeSource::default(),
        7,
        &[("//test1/a.bin", 1, Action::Add, "binary+Sw", DESCRIBED)],
    );
    let source = with_revisions(
        source,
        9,
        &[("//test1/b.bin", 1, Action::Branch, "binary+Sw", DESCRIBED)],
    )
    .with_branch("//test1/b.bin", "//test1/a.bin");
    // The branch's own prints return other content, but describe's is a.bin's, stored by then.
    let source = Checked::new(printing(source, "//test1/b.bin#1", SHORT));
    let options = ImportOptions {
        content_reuse: ContentReuse::On,
        changelist_lookahead: 1,
        ..skipping_mismatched()
    };

    let built = build_changesets(&ctx, &repo, &source, DEPOT, None, &[7, 9], &options).await?;

    assert_eq!(0, source.prints_of("//test1/b.bin#1"));
    assert_eq!(Vec::<SkippedRevision>::new(), built[1].skipped_revisions);
    let branch = files(&ctx, &repo, &built[1].changeset).await?;
    assert_eq!(
        vec![("b.bin".to_owned(), Some(Bytes::from_static(DESCRIBED)))],
        branch
            .into_iter()
            .map(|(path, content, _)| (path, content))
            .collect::<Vec<_>>()
    );
    Ok(())
}

/// With changelists fetched ahead, the copy is looked up, and found mismatched, before the
/// revision it copies has been stored: by the time it is built that content is there.
#[mononoke::fbinit_test]
async fn test_a_mismatched_copy_fetched_before_its_source_is_stored_is_reused_not_skipped(
    fb: FacebookInit,
) -> Result<()> {
    let ctx = CoreContext::test_mock(fb);
    let repo: TestRepo = test_repo_factory::build_empty(fb).await?;
    tokio::time::pause();
    let source = with_revisions(
        FakeSource::default(),
        7,
        &[("//test1/a.bin", 1, Action::Add, "binary+Sw", DESCRIBED)],
    );
    let source = with_revisions(
        source,
        9,
        &[("//test1/b.bin", 1, Action::Branch, "binary+Sw", DESCRIBED)],
    )
    .with_branch("//test1/b.bin", "//test1/a.bin");
    // 9 is fetched, and its branch printed, while 7 is still being described.
    let source = Checked::new(FakeSource {
        slow_describes: HashMap::from([(7, Duration::from_secs(10))]),
        ..printing(source, "//test1/b.bin#1", SHORT)
    });

    let built = build_changesets(
        &ctx,
        &repo,
        &source,
        DEPOT,
        None,
        &[7, 9],
        &production_options(),
    )
    .await?;

    assert_eq!(
        3,
        source.prints_of("//test1/b.bin#1"),
        "its record was not there when it was fetched"
    );
    let [add, branch] = &built[..] else {
        panic!("two changesets expected: {built:?}");
    };
    assert_eq!(Vec::<SkippedRevision>::new(), branch.skipped_revisions);
    assert_eq!(
        vec![(
            "b.bin".to_owned(),
            Some(Bytes::from_static(DESCRIBED)),
            Some((path("a.bin"), add.changeset.get_changeset_id())),
        )],
        files(&ctx, &repo, &branch.changeset).await?
    );
    assert_eq!(
        None,
        extra(&branch.changeset, p4_transform::MISMATCHED_REVS_EXTRA)
    );
    assert_eq!(1, branch.timings.content_reuse.reused_files);
    Ok(())
}

/// Describe's size is stale: the first print returns the content its MD5 is of, and is
/// stored again at its own size, which prints again. A server that then returns other
/// content, however often, has answered in two ways.
#[mononoke::fbinit_test]
async fn test_a_revision_one_of_whose_prints_verified_is_not_skipped(
    fb: FacebookInit,
) -> Result<()> {
    let (ctx, dir) = scuba_logging_context(fb)?;
    let repo: TestRepo = test_repo_factory::build_empty(fb).await?;
    let master = BookmarkKey::new("master")?;
    let mut history = printing(edits_of_a_bin(), A_BIN_2, SHORT);
    let edit = history.changelists.get_mut(&9).unwrap();
    let a_bin = edit
        .files
        .iter_mut()
        .find(|file| file.depot_path == "//test1/a.bin")
        .unwrap();
    a_bin.size = Some(20);
    let source = Checked::new(history).first(A_BIN_2, [Print::Clean(DESCRIBED)]);

    let error = import_changelists(
        &ctx,
        &repo,
        &source,
        DEPOT,
        &master,
        &[7, 9],
        &skipping_mismatched(),
    )
    .await
    .unwrap_err();

    assert_eq!(
        Some(size_and_digest(SHORT)),
        mismatch_of(&error).map(|mismatch| mismatch.printed),
        "{error:#}"
    );
    assert_eq!(
        2,
        source.prints_of(A_BIN_2),
        "the print that verified and the one that did not: it is not printed again"
    );
    assert_eq!(None, bookmark_target(&ctx, &repo, &master).await?);
    assert_eq!(
        Vec::<Value>::new(),
        scuba_rows(&dir, "P4 revision skipped")?
    );
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_skipping_changes_no_changeset_of_a_history_that_verifies(
    fb: FacebookInit,
) -> Result<()> {
    let ctx = CoreContext::test_mock(fb);
    let repo: TestRepo = test_repo_factory::build_empty(fb).await?;
    let ids = |built: Vec<BuiltChangeset>| -> Vec<ChangesetId> {
        built
            .iter()
            .map(|built| built.changeset.get_changeset_id())
            .collect()
    };
    let source = Checked::new(edits_of_a_bin());
    let changes = [7, 9, 11];

    let without = ImportOptions::default();
    let without = build_changesets(&ctx, &repo, &source, DEPOT, None, &changes, &without).await?;
    let with = skipping_mismatched();
    let with = build_changesets(&ctx, &repo, &source, DEPOT, None, &changes, &with).await?;

    assert_eq!(3, with.len());
    assert_eq!(ids(without), ids(with));
    Ok(())
}
