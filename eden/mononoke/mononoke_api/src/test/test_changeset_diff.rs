/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::collections::BTreeMap;
use std::ops::Deref;
use std::str::FromStr;
use std::sync::Arc;

use anyhow::Context;
use anyhow::Error;
use anyhow::anyhow;
use counting_blob::BlobstoreCounters;
use counting_blob::CountingBlobstore;
use fbinit::FacebookInit;
use fixtures::ManyFilesDirs;
use fixtures::TestRepoFixture;
use futures::FutureExt;
use justknobs::test_helpers::JustKnobsInMemory;
use justknobs::test_helpers::KnobVal;
use justknobs::test_helpers::with_just_knobs_async;
use maplit::btreeset;
use maplit::hashmap;
use memblob::Memblob;
use mononoke_macros::mononoke;
use mononoke_types::ChangesetId;
use mononoke_types::DerivableType;
use mononoke_types::FileType;
use mononoke_types::GitLfs;
use mononoke_types::path::MPath;
use mutable_renames::MutableRenameEntry;
use pretty_assertions::assert_eq;
use source_control::PartialOptions;
use test_repo_factory::TestRepoFactory;
use tests_utils::CreateCommitContext;
use xdiff::CopyInfo;

use super::test_restricted_paths::create_enforced_test_changeset;
use crate::ChangesetContext;
use crate::ChangesetDiffItem;
use crate::ChangesetFileOrdering;
use crate::ChangesetPathDiffContext;
use crate::CoreContext;
use crate::HgChangesetId;
use crate::Mononoke;
use crate::MononokeError;
use crate::RepoContext;
use crate::RestrictedPathsPolicy;
use crate::repo::MononokeRepo;
use crate::repo::Repo;

#[mononoke::fbinit_test]
async fn test_diff_with_moves(fb: FacebookInit) -> Result<(), Error> {
    let ctx = CoreContext::test_mock(fb);
    let repo: Repo = test_repo_factory::build_empty(fb).await?;
    let root = CreateCommitContext::new_root(&ctx, &repo)
        .add_file("file_to_move", "context1")
        .commit()
        .await?;

    let commit_with_move = CreateCommitContext::new(&ctx, &repo, vec![root])
        .add_file_with_copy_info("file_moved", "context", (root, "file_to_move"))
        .delete_file("file_to_move")
        .commit()
        .await?;

    let mononoke = Mononoke::new_test(vec![("test".to_string(), repo)]).await?;

    let repo = mononoke
        .repo(ctx.clone(), "test")
        .await?
        .expect("repo exists")
        .build()
        .await?;
    let commit_with_move_ctx = repo
        .changeset(commit_with_move)
        .await?
        .ok_or_else(|| anyhow!("commit not found"))?;
    let diff = commit_with_move_ctx
        .diff_unordered(
            &repo.changeset(root).await?.context("commit not found")?,
            true,  /* include_copies_renames */
            false, /* include_subtree_copies */
            None,  /* path_restrictions */
            btreeset! {ChangesetDiffItem::FILES},
            &RestrictedPathsPolicy::Strict,
        )
        .await?;

    assert_eq!(diff.len(), 1);
    match diff.first() {
        Some(diff) => {
            assert_eq!(diff.path(), &MPath::try_from("file_moved")?);
            assert_eq!(
                diff.get_new_content().expect("Should have new").path(),
                &MPath::try_from("file_moved")?
            );
            assert_eq!(
                diff.get_old_content().expect("Should have old").path(),
                &MPath::try_from("file_to_move")?
            );
            assert_eq!(diff.copy_info(), CopyInfo::Move);
        }
        None => {
            panic!("expected a diff");
        }
    }
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_diff_with_multiple_copies(fb: FacebookInit) -> Result<(), Error> {
    let ctx = CoreContext::test_mock(fb);
    let repo: Repo = test_repo_factory::build_empty(fb).await?;
    let root = CreateCommitContext::new_root(&ctx, &repo)
        .add_file("file_to_copy", "context1")
        .commit()
        .await?;

    let commit_with_copies = CreateCommitContext::new(&ctx, &repo, vec![root])
        .add_file_with_copy_info("copy_one", "context", (root, "file_to_copy"))
        .add_file_with_copy_info("copy_two", "context", (root, "file_to_copy"))
        .commit()
        .await?;

    let mononoke = Mononoke::new_test(vec![("test".to_string(), repo)]).await?;

    let repo = mononoke
        .repo(ctx.clone(), "test")
        .await?
        .expect("repo exists")
        .build()
        .await?;
    let commit_with_copies_ctx = repo
        .changeset(commit_with_copies)
        .await?
        .ok_or_else(|| anyhow!("commit not found"))?;
    let diff = commit_with_copies_ctx
        .diff_unordered(
            &repo.changeset(root).await?.context("commit not found")?,
            true,  /* include_copies_renames */
            false, /* include_subtree_copies */
            None,  /* path_restrictions */
            btreeset! {ChangesetDiffItem::FILES},
            &RestrictedPathsPolicy::Strict,
        )
        .await?;

    assert_eq!(diff.len(), 2);
    match diff.first() {
        Some(diff) => {
            assert_eq!(diff.path(), &MPath::try_from("copy_one")?);
            assert_eq!(
                diff.get_new_content().expect("Should have new").path(),
                &MPath::try_from("copy_one")?
            );
            assert_eq!(
                diff.get_old_content().expect("Should have old").path(),
                &MPath::try_from("file_to_copy")?
            );
            assert_eq!(diff.copy_info(), CopyInfo::Copy);
        }
        None => {
            panic!("expected a diff");
        }
    }
    match diff.get(1) {
        Some(diff) => {
            assert_eq!(diff.path(), &MPath::try_from("copy_two")?);
            assert_eq!(
                diff.get_new_content().expect("Should have new").path(),
                &MPath::try_from("copy_two")?
            );
            assert_eq!(
                diff.get_old_content().expect("Should have old").path(),
                &MPath::try_from("file_to_copy")?
            );
            assert_eq!(diff.copy_info(), CopyInfo::Copy);
        }
        None => {
            panic!("expected a second diff");
        }
    }
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_diff_with_multiple_moves(fb: FacebookInit) -> Result<(), Error> {
    let ctx = CoreContext::test_mock(fb);
    let repo: Repo = test_repo_factory::build_empty(fb).await?;
    let root = CreateCommitContext::new_root(&ctx, &repo)
        .add_file("file_to_move", "context1")
        .commit()
        .await?;

    let commit_with_moves = CreateCommitContext::new(&ctx, &repo, vec![root])
        .add_file_with_copy_info("copy_one", "context", (root, "file_to_move"))
        .add_file_with_copy_info("copy_two", "context", (root, "file_to_move"))
        .add_file_with_copy_info("copy_zzz", "context", (root, "file_to_move"))
        .delete_file("file_to_move")
        .commit()
        .await?;

    let mononoke = Mononoke::new_test(vec![("test".to_string(), repo)]).await?;

    let repo = mononoke
        .repo(ctx.clone(), "test")
        .await?
        .expect("repo exists")
        .build()
        .await?;
    let commit_with_moves_ctx = repo
        .changeset(commit_with_moves)
        .await?
        .ok_or_else(|| anyhow!("commit not found"))?;
    let diff = commit_with_moves_ctx
        .diff_unordered(
            &repo.changeset(root).await?.context("commit not found")?,
            true,  /* include_copies_renames */
            false, /* include_subtree_copies */
            None,  /* path_restrictions */
            btreeset! {ChangesetDiffItem::FILES},
            &RestrictedPathsPolicy::Strict,
        )
        .await?;

    assert_eq!(diff.len(), 3);
    // The first copy of the file becomes a move.
    match diff.first() {
        Some(diff) => {
            assert_eq!(diff.path(), &MPath::try_from("copy_one")?);
            assert_eq!(
                diff.get_new_content().expect("Should have new").path(),
                &MPath::try_from("copy_one")?
            );
            assert_eq!(
                diff.get_old_content().expect("Should have old").path(),
                &MPath::try_from("file_to_move")?
            );
            assert_eq!(diff.copy_info(), CopyInfo::Move);
        }
        None => {
            panic!("expected a diff");
        }
    }
    match diff.get(1) {
        Some(diff) => {
            assert_eq!(diff.path(), &MPath::try_from("copy_two")?);
            assert_eq!(
                diff.get_new_content().expect("Should have new").path(),
                &MPath::try_from("copy_two")?
            );
            assert_eq!(
                diff.get_old_content().expect("Should have old").path(),
                &MPath::try_from("file_to_move")?
            );
            assert_eq!(diff.copy_info(), CopyInfo::Copy);
        }
        None => {
            panic!("expected a second diff");
        }
    }
    match diff.get(2) {
        Some(diff) => {
            assert_eq!(diff.path(), &MPath::try_from("copy_zzz")?);
            assert_eq!(
                diff.get_new_content().expect("Should have new").path(),
                &MPath::try_from("copy_zzz")?
            );
            assert_eq!(
                diff.get_old_content().expect("Should have old").path(),
                &MPath::try_from("file_to_move")?
            );
            assert_eq!(diff.copy_info(), CopyInfo::Copy);
        }
        None => {
            panic!("expected a third diff");
        }
    }
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_diff_with_dirs(fb: FacebookInit) -> Result<(), Error> {
    let ctx = CoreContext::test_mock(fb);
    let mononoke = Mononoke::new_test(vec![(
        "test".to_string(),
        ManyFilesDirs::get_repo(fb).await,
    )])
    .await?;
    let repo = mononoke
        .repo(ctx, "test")
        .await?
        .expect("repo exists")
        .build()
        .await?;

    // Case one: dirs added
    let cs_id = HgChangesetId::from_str("d261bc7900818dea7c86935b3fb17a33b2e3a6b4")?;
    let cs = repo.changeset(cs_id).await?.expect("changeset exists");
    let other_cs_id = HgChangesetId::from_str("5a28e25f924a5d209b82ce0713d8d83e68982bc8")?;
    let other_cs = repo
        .changeset(other_cs_id)
        .await?
        .expect("other changeset exists");

    let mut diff: Vec<_> = cs
        .diff_unordered(
            &other_cs,
            false,
            false,
            None,
            btreeset! {ChangesetDiffItem::TREES},
            &RestrictedPathsPolicy::Strict,
        )
        .await?;
    diff.sort_by(|a, b| a.path().cmp(b.path()));
    assert_eq!(diff.len(), 6);
    match diff.first() {
        Some(diff) => {
            assert_eq!(diff.path(), &MPath::try_from("")?);
            assert_eq!(
                diff.get_new_content().unwrap().path(),
                &MPath::try_from("")?
            );
            assert_eq!(
                diff.get_old_content().unwrap().path(),
                &MPath::try_from("")?
            );
        }
        None => {
            panic!("expected a root dir diff");
        }
    }
    match diff.get(1) {
        Some(diff) => {
            assert_eq!(diff.path(), &MPath::try_from("dir1")?);
        }
        None => {
            panic!("expected a diff");
        }
    }

    // Case two: dir (with subdirs) replaced with file
    let cs_id = HgChangesetId::from_str("051946ed218061e925fb120dac02634f9ad40ae2")?;
    let cs = repo.changeset(cs_id).await?.expect("changeset exists");
    let other_cs_id = HgChangesetId::from_str("d261bc7900818dea7c86935b3fb17a33b2e3a6b4")?;
    let other_cs = repo
        .changeset(other_cs_id)
        .await?
        .expect("other changeset exists");

    // Added
    let mut diff: Vec<_> = cs
        .diff_unordered(
            &other_cs,
            false,
            false,
            None,
            btreeset! {ChangesetDiffItem::TREES},
            &RestrictedPathsPolicy::Strict,
        )
        .await?;
    diff.sort_by(|a, b| a.path().cmp(b.path()));
    assert_eq!(diff.len(), 5);
    match diff.first() {
        Some(diff) => {
            assert_eq!(diff.path(), &MPath::try_from("")?);
            assert_eq!(
                diff.get_new_content().unwrap().path(),
                &MPath::try_from("")?
            );
            assert_eq!(
                diff.get_old_content().unwrap().path(),
                &MPath::try_from("")?
            );
        }
        None => {
            panic!("expected a root dir diff");
        }
    }
    match diff.get(1) {
        Some(diff) => {
            assert_eq!(diff.path(), &MPath::try_from("dir1")?);
            assert!(diff.get_new_content().is_none());
            assert_eq!(
                diff.get_old_content().unwrap().path(),
                &MPath::try_from("dir1")?
            );
        }
        None => {
            panic!("expected a diff");
        }
    }

    Ok(())
}

fn check_diff_paths<R: MononokeRepo>(diff_ctxs: &[ChangesetPathDiffContext<R>], paths: &[&str]) {
    let diff_paths = diff_ctxs
        .iter()
        .map(|diff_ctx| {
            if let (Some(to), Some(from)) = (diff_ctx.get_new_content(), diff_ctx.get_old_content())
            {
                if diff_ctx.copy_info() == CopyInfo::None {
                    assert_eq!(
                        from.path(),
                        to.path(),
                        "paths for changed file do not match"
                    );
                } else {
                    assert_ne!(
                        from.path(),
                        to.path(),
                        "paths for copied or moved file should not match"
                    );
                }
            }
            diff_ctx.path().to_string()
        })
        .collect::<Vec<_>>();
    assert_eq!(diff_paths, paths,);
}

#[mononoke::fbinit_test]
async fn test_ordered_diff(fb: FacebookInit) -> Result<(), Error> {
    let ctx = CoreContext::test_mock(fb);
    let repo: Repo = test_repo_factory::build_empty(fb).await?;
    let root = CreateCommitContext::new_root(&ctx, &repo)
        .add_file("root", "root")
        .commit()
        .await?;

    // List of file names to test in repo order.  Note in particular that
    // "j.txt" is after "j/k" even though "." is before "/" in lexicographic
    // order, as we sort based on the directory name ("j").
    let file_list = [
        "!", "0", "1", "10", "2", "a/a/a/a", "a/a/a/b", "d/e", "d/g", "i", "j/k", "j.txt", "p",
        "r/s/t/u", "r/v", "r/w/x", "r/y", "z", "é",
    ];

    let mut commit = CreateCommitContext::new(&ctx, &repo, vec![root]);
    for file in file_list.iter() {
        commit = commit.add_file(*file, *file);
    }
    let commit = commit.commit().await?;

    let mononoke = Mononoke::new_test(vec![("test".to_string(), repo.clone())]).await?;

    let repo_ctx = mononoke
        .repo(ctx.clone(), "test")
        .await?
        .expect("repo exists")
        .build()
        .await?;
    let commit_ctx = repo_ctx
        .changeset(commit)
        .await?
        .ok_or_else(|| anyhow!("commit not found"))?;
    let root_ctx = &repo_ctx
        .changeset(root)
        .await?
        .context("commit not found")?;
    let diff = commit_ctx
        .diff(
            root_ctx,
            false, /* include_copies_renames */
            false, /* include_subtree_copies */
            None,  /* path_restrictions */
            btreeset! {ChangesetDiffItem::FILES},
            ChangesetFileOrdering::Ordered { after: None },
            None,
            &RestrictedPathsPolicy::Strict,
        )
        .await?;

    check_diff_paths(&diff, &file_list);

    // Test limits and continuation.
    let diff = commit_ctx
        .diff(
            root_ctx,
            false, /* include_copies_renames */
            false, /* include_subtree_copies */
            None,  /* path_restrictions */
            btreeset! {ChangesetDiffItem::FILES},
            ChangesetFileOrdering::Ordered { after: None },
            Some(8),
            &RestrictedPathsPolicy::Strict,
        )
        .await?;
    check_diff_paths(&diff, &file_list[..8]);
    let diff = commit_ctx
        .diff(
            root_ctx,
            false, /* include_copies_renames */
            false, /* include_subtree_copies */
            None,  /* path_restrictions */
            btreeset! {ChangesetDiffItem::FILES},
            ChangesetFileOrdering::Ordered {
                after: Some(file_list[7].try_into()?),
            },
            Some(8),
            &RestrictedPathsPolicy::Strict,
        )
        .await?;
    check_diff_paths(&diff, &file_list[8..16]);
    let diff = commit_ctx
        .diff(
            root_ctx,
            false, /* include_copies_renames */
            false, /* include_subtree_copies */
            None,  /* path_restrictions */
            btreeset! {ChangesetDiffItem::FILES},
            ChangesetFileOrdering::Ordered {
                after: Some(file_list[15].try_into()?),
            },
            Some(8),
            &RestrictedPathsPolicy::Strict,
        )
        .await?;
    check_diff_paths(&diff, &file_list[16..]);

    let mod_file_list = [
        "1", "d/e", "d/g", "i/ii", "j/k", "j.txt", "p", "r/v", "r/w/y", "z",
    ];
    let del_file_list = ["10", "i", "r/w/x", "r/y"];

    let mut all_file_list = mod_file_list
        .iter()
        .chain(del_file_list.iter())
        .map(Deref::deref)
        .collect::<Vec<_>>();
    all_file_list.sort_unstable();

    let mut commit2 = CreateCommitContext::new(&ctx, &repo, vec![commit]);
    for file in mod_file_list.iter() {
        commit2 = commit2.add_file(*file, "modified");
    }
    commit2 = commit2
        .add_file_with_copy_info("d/f", "copied", (commit, "d/g"))
        .add_file_with_copy_info("q/y", "moved", (commit, "r/y"));
    for file in del_file_list.iter() {
        commit2 = commit2.delete_file(*file);
    }
    let commit2 = commit2.commit().await?;

    let commit2_ctx = repo_ctx
        .changeset(commit2)
        .await?
        .ok_or_else(|| anyhow!("commit not found"))?;
    let diff = commit2_ctx
        .diff(
            &commit_ctx,
            true,  /* include_copies_renames */
            false, /* include_subtree_copies */
            None,  /* path_restrictions */
            btreeset! {ChangesetDiffItem::FILES},
            ChangesetFileOrdering::Ordered { after: None },
            None,
            &RestrictedPathsPolicy::Strict,
        )
        .await?;

    let all_file_list = [
        "1", "10", "d/e", "d/f", "d/g", "i", "i/ii", "j/k", "j.txt", "p", "q/y", "r/v", "r/w/x",
        "r/w/y", "z",
    ];
    check_diff_paths(&diff, &all_file_list);

    // Diff including trees.
    let diff = commit2_ctx
        .diff(
            &commit_ctx,
            true,  /* include_copies_renames */
            false, /* include_subtree_copies */
            None,  /* path_restrictions */
            btreeset! {ChangesetDiffItem::FILES, ChangesetDiffItem::TREES},
            ChangesetFileOrdering::Ordered { after: None },
            None,
            &RestrictedPathsPolicy::Strict,
        )
        .await?;

    // "i" is listed twice as a file that is deleted and a tree that is added
    let all_file_and_dir_list = [
        "", "1", "10", "d", "d/e", "d/f", "d/g", "i", "i", "i/ii", "j", "j/k", "j.txt", "p", "q",
        "q/y", "r", "r/v", "r/w", "r/w/x", "r/w/y", "z",
    ];
    check_diff_paths(&diff, &all_file_and_dir_list);

    // Diff over two commits of trees.
    let diff = commit2_ctx
        .diff(
            root_ctx,
            false, /* include_copies_renames */
            false, /* include_subtree_copies */
            None,  /* path_restrictions */
            btreeset! {ChangesetDiffItem::TREES},
            ChangesetFileOrdering::Ordered { after: None },
            None,
            &RestrictedPathsPolicy::Strict,
        )
        .await?;

    let all_changed_dirs_list = [
        "", "a", "a/a", "a/a/a", "d", "i", "j", "q", "r", "r/s", "r/s/t", "r/w",
    ];
    check_diff_paths(&diff, &all_changed_dirs_list);

    // Diff over two commits, filtered by prefix and with a limit.
    let path_restrictions = Some(vec![
        "1".try_into()?,
        "a/a".try_into()?,
        "q".try_into()?,
        "r/s".try_into()?,
    ]);
    let diff = commit2_ctx
        .diff(
            root_ctx,
            false, /* include_copies_renames */
            false, /* include_subtree_copies */
            path_restrictions.clone(),
            btreeset! {ChangesetDiffItem::FILES},
            ChangesetFileOrdering::Ordered { after: None },
            Some(3),
            &RestrictedPathsPolicy::Strict,
        )
        .await?;

    let filtered_changed_files_list = ["1", "a/a/a/a", "a/a/a/b", "q/y", "r/s/t/u"];
    check_diff_paths(&diff, &filtered_changed_files_list[..3]);

    let diff = commit2_ctx
        .diff(
            root_ctx,
            false, /* include_copies_renames */
            false, /* include_subtree_copies */
            path_restrictions,
            btreeset! {ChangesetDiffItem::FILES},
            ChangesetFileOrdering::Ordered {
                after: Some(filtered_changed_files_list[2].try_into()?),
            },
            Some(3),
            &RestrictedPathsPolicy::Strict,
        )
        .await?;

    check_diff_paths(&diff, &filtered_changed_files_list[3..]);
    Ok(())
}

async fn diff_page(
    new: &ChangesetContext<Repo>,
    old: &ChangesetContext<Repo>,
    (files, trees): (bool, bool),
    ordering: ChangesetFileOrdering,
    limit: Option<usize>,
    policy: &RestrictedPathsPolicy,
) -> Result<Vec<ChangesetPathDiffContext<Repo>>, Error> {
    let (f, t) = (ChangesetDiffItem::FILES, ChangesetDiffItem::TREES);
    let items = [files.then_some(f), trees.then_some(t)]
        .into_iter()
        .flatten()
        .collect();
    let diff = new.diff(old, false, false, None, items, ordering, limit, policy);
    Ok(diff.await?)
}

fn ordered_after(after: Option<MPath>) -> ChangesetFileOrdering {
    ChangesetFileOrdering::Ordered { after }
}

fn page_policy(ctx: &CoreContext, retain_omissions: bool) -> RestrictedPathsPolicy {
    if !retain_omissions {
        return RestrictedPathsPolicy::Strict;
    }
    let options = PartialOptions {
        include_omitted_paths: Some(true),
        ..Default::default()
    };
    RestrictedPathsPolicy::for_scs_request(ctx, "repo", Some(&options))
}

fn flat_paths<K>(paths: Option<BTreeMap<K, Vec<MPath>>>) -> Vec<MPath> {
    paths.unwrap_or_default().into_values().flatten().collect()
}

#[derive(Debug, Default, PartialEq)]
struct JoinedPages {
    entries: Vec<String>,
    omitted: Vec<MPath>,
    denials: usize,
}

// Join ordered pages as an SCS client does: a page's budget covers visible
// and retained omitted entries, and the next page starts after the last
// scanned path. Returns whether any page grew past `limit`, which only a page
// listing files and trees may do, by the second entry at `node`.
async fn join_pages(
    new: &ChangesetContext<Repo>,
    old: &ChangesetContext<Repo>,
    kinds: (bool, bool),
    limit: Option<usize>,
    retain_omissions: bool,
) -> Result<(JoinedPages, bool), Error> {
    let budget = limit.unwrap_or(usize::MAX);
    let (mut joined, mut grown, mut after) = (JoinedPages::default(), false, None);
    loop {
        let policy = page_policy(new.ctx(), retain_omissions);
        let ordering = ordered_after(after.clone());
        let page = diff_page(new, old, kinds, ordering, limit, &policy).await?;
        let scanned = page.len() + policy.omitted_entry_count().unwrap_or(0);
        let visible_last = page.last().map(|entry| entry.path().to_string());
        let last = policy.last_scanned_path(visible_last.as_deref());
        let last = last.map(MPath::new).transpose()?;
        if scanned > budget {
            assert_eq!(scanned, budget + 1, "a page grows by one entry");
            assert_eq!(kinds, (true, true), "only mixed pages grow");
            assert_eq!(last, Some(MPath::new("node")?), "only the pair grows");
            grown = true;
        }
        joined.entries.extend(page.iter().map(diff_test_key));
        joined.omitted.extend(flat_paths(policy.omitted_paths()));
        joined.denials += policy.omitted_count().unwrap_or(0);
        if scanned < budget {
            break;
        }
        assert!(last > after, "the cursor advances");
        after = last;
    }
    joined.omitted.sort();
    Ok((joined, grown))
}

// Joined ordered pages must equal the unpaged diff at every limit, in both
// directions, including where LFS-only entries merge in on either side of the
// node -> node/x replacement. Only pages listing files and trees grow, and
// some do. Unordered pages never grow.
#[mononoke::fbinit_test]
async fn test_ordered_diff_pages_keep_file_directory_pair(fb: FacebookInit) -> Result<(), Error> {
    let ctx = CoreContext::test_mock(fb);
    let repo = build_lfs_enabled_repo(fb).await?;
    let parent = CreateCommitContext::new_root(&ctx, &repo)
        .add_file("node", "old file")
        .add_file_with_type_and_lfs("b_lfs", "b", FileType::Regular, GitLfs::FullContent)
        .add_file_with_type_and_lfs("z_lfs", "z", FileType::Regular, GitLfs::FullContent)
        .commit()
        .await?;
    let child = CreateCommitContext::new(&ctx, &repo, vec![parent])
        .delete_file("node")
        .add_file("node/x", "new child")
        .add_file_with_type_and_lfs("b_lfs", "b", FileType::Regular, GitLfs::canonical_pointer())
        .add_file_with_type_and_lfs("z_lfs", "z", FileType::Regular, GitLfs::canonical_pointer())
        .commit()
        .await?;
    let repo_ctx = repo_ctx_for_test(&ctx, repo).await?;
    let parent = changeset_ctx(&repo_ctx, parent, "parent").await?;
    let child = changeset_ctx(&repo_ctx, child, "child").await?;
    let (strict, both) = (RestrictedPathsPolicy::Strict, (true, true));
    let full = diff_page(&child, &parent, both, ordered_after(None), None, &strict).await?;
    check_diff_paths(&full, &["", "b_lfs", "node", "node", "node/x", "z_lfs"]);
    // At limit 3 the ordered page ends on the replaced file and grows.
    let ordered = diff_page(&child, &parent, both, ordered_after(None), Some(3), &strict).await?;
    let unordered = ChangesetFileOrdering::Unordered;
    let unordered = diff_page(&child, &parent, both, unordered, Some(3), &strict).await?;
    assert_eq!(ordered.len(), 4, "the ordered page keeps the pair together");
    assert_eq!(
        unordered.len(),
        3,
        "the unordered page keeps its exact limit"
    );

    for (new, old) in [(&child, &parent), (&parent, &child)] {
        for kinds in [both, (true, false), (false, true)] {
            let (full, _) = join_pages(new, old, kinds, None, false).await?;
            let empty = diff_page(new, old, kinds, ordered_after(None), Some(0), &strict).await?;
            assert!(empty.is_empty(), "a zero limit returns nothing");
            let mut grown = false;
            for limit in 1..=full.entries.len() + 1 {
                let (joined, page_grew) = join_pages(new, old, kinds, Some(limit), false).await?;
                assert_eq!(joined, full, "limit={limit}, files/trees={kinds:?}");
                grown |= page_grew;
            }
            assert_eq!(grown, kinds == both, "files/trees={kinds:?}");
        }
    }
    Ok(())
}

// With omitted paths retained, a visible replaced file and its restricted
// directory finish on one page, and joined pages report each omission once.
#[mononoke::fbinit_test]
async fn test_ordered_diff_pages_retain_omissions(fb: FacebookInit) -> Result<(), Error> {
    let (repo_ctx, parent) = create_enforced_test_changeset(fb, vec!["node"]).await?;
    let ctx = repo_ctx.ctx();
    let child = CreateCommitContext::new(ctx, repo_ctx.repo(), vec![parent.id()])
        .delete_file("node")
        .add_file("node/x", "new child")
        .add_file("node/.slacl", "repo_region_acl = \"REPO_REGION:hidden\"\n")
        .commit()
        .await?;
    let child = changeset_ctx(&repo_ctx, child, "child").await?;
    let both = (true, true);

    for (new, old) in [(&child, &parent), (&parent, &child)] {
        let policy = page_policy(ctx, true);
        let full = diff_page(new, old, both, ordered_after(None), None, &policy).await?;
        check_diff_paths(&full, &["", "node"]);
        assert!(!full[1].is_tree(), "only the file side is visible");
        let scanned = full.len() + policy.omitted_entry_count().expect("partial policy");
        let (full, _) = join_pages(new, old, both, None, true).await?;
        assert!(
            full.omitted.contains(&MPath::new("node")?),
            "the directory is omitted"
        );
        let mut grown = false;
        for limit in 1..=scanned + 1 {
            let (joined, page_grew) = join_pages(new, old, both, Some(limit), true).await?;
            assert_eq!(joined, full, "limit={limit}");
            grown |= page_grew;
        }
        assert!(grown, "some page ends on the visible file");
    }
    Ok(())
}

// A full page reads the next path without authorizing it, so a strict page
// that stops before a restricted directory succeeds. A page that reaches the
// directory fails, which shows the restriction is enforced.
#[mononoke::fbinit_test]
async fn test_ordered_diff_pages_peek_before_authorizing(fb: FacebookInit) -> Result<(), Error> {
    let (repo_ctx, seed) = create_enforced_test_changeset(fb, vec![]).await?;
    let ctx = repo_ctx.ctx();
    let parent = CreateCommitContext::new(ctx, repo_ctx.repo(), vec![seed.id()])
        .add_file("m/c", "old")
        .commit()
        .await?;
    let child = CreateCommitContext::new(ctx, repo_ctx.repo(), vec![parent])
        .add_file("m/.slacl", "repo_region_acl = \"REPO_REGION:hidden\"\n")
        .add_file("m/c", "new")
        .commit()
        .await?;
    let parent = changeset_ctx(&repo_ctx, parent, "parent").await?;
    let child = changeset_ctx(&repo_ctx, child, "child").await?;
    let (strict, both) = (RestrictedPathsPolicy::Strict, (true, true));

    let first = diff_page(&child, &parent, both, ordered_after(None), Some(1), &strict).await?;
    check_diff_paths(&first, &[""]);
    let Err(denied) = diff_page(&child, &parent, both, ordered_after(None), Some(2), &strict).await
    else {
        panic!("a strict page reaching m must fail");
    };
    let error = denied.downcast_ref::<MononokeError>();
    let denial = error.and_then(MononokeError::restricted_paths_denial);
    assert!(
        denial.is_some(),
        "expected a restricted-path denial: {denied:#}"
    );
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_ordered_root_diff(fb: FacebookInit) -> Result<(), Error> {
    let ctx = CoreContext::test_mock(fb);
    let repo: Repo = test_repo_factory::build_empty(fb).await?;

    // List of file names to test in repo order.  Note in particular that
    // "j.txt" is after "j/k" even though "." is before "/" in lexicographic
    // order, as we sort based on the directory name ("j").
    let file_list = [
        "!", "0", "1", "10", "2", "a/a/a/a", "a/a/a/b", "d/e", "d/g", "i", "j/k", "j.txt", "p",
        "r/s/t/u", "r/v", "r/w/x", "r/y", "z", "é",
    ];

    let mut root = CreateCommitContext::new_root(&ctx, &repo);

    for file in file_list.iter() {
        root = root.add_file(*file, *file);
    }
    let commit = root.commit().await?;

    let mononoke = Mononoke::new_test(vec![("test".to_string(), repo.clone())]).await?;

    let repo_ctx = mononoke
        .repo(ctx.clone(), "test")
        .await?
        .expect("repo exists")
        .build()
        .await?;
    let commit_ctx = repo_ctx
        .changeset(commit)
        .await?
        .ok_or_else(|| anyhow!("commit not found"))?;

    let diff = commit_ctx
        .diff_root(
            None, /* path_restrictions */
            btreeset! {ChangesetDiffItem::FILES},
            ChangesetFileOrdering::Ordered { after: None },
            None, /* limit */
            &RestrictedPathsPolicy::Strict,
        )
        .await?;
    check_diff_paths(&diff, &file_list);

    // Test limits and continuation.
    let diff = commit_ctx
        .diff_root(
            None, /* path_restrictions */
            btreeset! {ChangesetDiffItem::FILES},
            ChangesetFileOrdering::Ordered { after: None },
            Some(8),
            &RestrictedPathsPolicy::Strict,
        )
        .await?;
    check_diff_paths(&diff, &file_list[..8]);

    let diff = commit_ctx
        .diff_root(
            None, /* path_restrictions */
            btreeset! {ChangesetDiffItem::FILES},
            ChangesetFileOrdering::Ordered {
                after: Some(file_list[7].try_into()?),
            },
            Some(8),
            &RestrictedPathsPolicy::Strict,
        )
        .await?;
    check_diff_paths(&diff, &file_list[8..16]);

    let diff = commit_ctx
        .diff_root(
            None, /* path_restrictions */
            btreeset! {ChangesetDiffItem::FILES},
            ChangesetFileOrdering::Ordered {
                after: Some(file_list[15].try_into()?),
            },
            Some(8),
            &RestrictedPathsPolicy::Strict,
        )
        .await?;
    check_diff_paths(&diff, &file_list[16..]);

    let path_restrictions = Some(vec![
        "1".try_into()?,
        "a/a".try_into()?,
        "q".try_into()?,
        "r/s".try_into()?,
    ]);
    let diff = commit_ctx
        .diff_root(
            path_restrictions.clone(),
            btreeset! {ChangesetDiffItem::FILES},
            ChangesetFileOrdering::Ordered { after: None },
            Some(3),
            &RestrictedPathsPolicy::Strict,
        )
        .await?;

    let filtered_changed_files_list = ["1", "a/a/a/a", "a/a/a/b", "q/y", "r/s/t/u"];
    check_diff_paths(&diff, &filtered_changed_files_list[..3]);

    let diff = commit_ctx
        .diff_root(
            None, /* path_restrictions */
            btreeset! {ChangesetDiffItem::FILES, ChangesetDiffItem::TREES},
            ChangesetFileOrdering::Ordered { after: None },
            None, /* limit */
            &RestrictedPathsPolicy::Strict,
        )
        .await?;

    let files_dirs_list = [
        "!", "0", "1", "10", "2", "a", "a/a", "a/a/a", "a/a/a/a", "a/a/a/b", "d", "d/e", "d/g",
        "i", "j", "j/k", "j.txt", "p", "r", "r/s", "r/s/t", "r/s/t/u", "r/v", "r/w", "r/w/x",
        "r/y", "z", "é",
    ];
    check_diff_paths(&diff, &files_dirs_list);

    let diff = commit_ctx
        .diff_root(
            None, /* path_restrictions */
            btreeset! {ChangesetDiffItem::TREES},
            ChangesetFileOrdering::Ordered { after: None },
            None, /* limit */
            &RestrictedPathsPolicy::Strict,
        )
        .await?;

    let dirs_list = ["a", "a/a", "a/a/a", "d", "j", "r", "r/s", "r/s/t", "r/w"];
    check_diff_paths(&diff, &dirs_list);

    // a non-root commit2
    let commit2 = CreateCommitContext::new(&ctx, &repo, vec![commit])
        .add_file("second_file", "second_file")
        .delete_file("!")
        .delete_file("0")
        .delete_file("j/k")
        .commit()
        .await?;

    // commit2
    let commit2_ctx = repo_ctx
        .changeset(commit2)
        .await?
        .ok_or_else(|| anyhow!("commit not found"))?;

    let diff = commit2_ctx
        .diff_root(
            None, /* path_restrictions */
            btreeset! {ChangesetDiffItem::FILES},
            ChangesetFileOrdering::Ordered { after: None },
            None,
            &RestrictedPathsPolicy::Strict,
        )
        .await?;

    let second_commit_files_list = [
        "1",
        "10",
        "2",
        "a/a/a/a",
        "a/a/a/b",
        "d/e",
        "d/g",
        "i",
        "j.txt",
        "p",
        "r/s/t/u",
        "r/v",
        "r/w/x",
        "r/y",
        "second_file",
        "z",
        "é",
    ];
    check_diff_paths(&diff, &second_commit_files_list);

    Ok(())
}

async fn build_lfs_enabled_repo(fb: FacebookInit) -> Result<Repo, Error> {
    Ok(test_repo_factory::TestRepoFactory::new(fb)?
        .with_config_override(|cfg| {
            cfg.git_configs.git_lfs_interpret_pointers = true;
        })
        .build()
        .await?)
}

async fn repo_ctx_for_test(ctx: &CoreContext, repo: Repo) -> Result<RepoContext<Repo>, Error> {
    Ok(RepoContext::new_test(ctx.clone(), Arc::new(repo)).await?)
}

async fn changeset_ctx(
    repo_ctx: &RepoContext<Repo>,
    changeset_id: ChangesetId,
    name: &str,
) -> Result<ChangesetContext<Repo>, Error> {
    repo_ctx
        .changeset(changeset_id)
        .await?
        .ok_or_else(|| anyhow!("{name} changeset not found"))
}

async fn build_lfs_flip_pair(
    ctx: &CoreContext,
    repo: &Repo,
    old_lfs: GitLfs,
    new_lfs: GitLfs,
) -> Result<(ChangesetId, ChangesetId), Error> {
    let parent = CreateCommitContext::new_root(ctx, repo)
        .add_file_with_type_and_lfs("binary_file", "shared blob", FileType::Regular, old_lfs)
        .commit()
        .await?;
    let child = CreateCommitContext::new(ctx, repo, vec![parent])
        .add_file_with_type_and_lfs("binary_file", "shared blob", FileType::Regular, new_lfs)
        .commit()
        .await?;

    Ok((parent, child))
}

async fn lfs_change_paths(
    changeset: &ChangesetContext<Repo>,
    other: &ChangesetContext<Repo>,
    path_restrictions: Option<Vec<MPath>>,
) -> Result<Vec<String>, Error> {
    let subtree_copy_sources = manifest::PathTree::default();
    let excluded_paths = std::collections::HashSet::new();
    Ok(changeset
        .get_potential_lfs_changes(
            other,
            &path_restrictions,
            &subtree_copy_sources,
            &excluded_paths,
            None,
            None,
            usize::MAX,
            &RestrictedPathsPolicy::Strict,
        )
        .await?
        .into_iter()
        .map(|diff| diff.path().to_string())
        .collect())
}

#[mononoke::fbinit_test]
async fn test_get_potential_lfs_changes_detects_lfs_flip(fb: FacebookInit) -> Result<(), Error> {
    let ctx = CoreContext::test_mock(fb);
    let repo: Repo = build_lfs_enabled_repo(fb).await?;
    let (parent, child) = build_lfs_flip_pair(
        &ctx,
        &repo,
        GitLfs::FullContent,
        GitLfs::canonical_pointer(),
    )
    .await?;

    let repo_ctx = repo_ctx_for_test(&ctx, repo).await?;
    let parent_ctx = changeset_ctx(&repo_ctx, parent, "parent").await?;
    let child_ctx = changeset_ctx(&repo_ctx, child, "child").await?;

    assert_eq!(
        lfs_change_paths(&child_ctx, &parent_ctx, None).await?,
        vec!["binary_file"],
    );

    Ok(())
}

#[mononoke::fbinit_test]
async fn test_get_potential_lfs_changes_detects_executable_lfs_flip(
    fb: FacebookInit,
) -> Result<(), Error> {
    let ctx = CoreContext::test_mock(fb);
    let repo: Repo = build_lfs_enabled_repo(fb).await?;
    let parent = CreateCommitContext::new_root(&ctx, &repo)
        .add_file_with_type_and_lfs(
            "binary_exe",
            "shared blob",
            FileType::Executable,
            GitLfs::FullContent,
        )
        .commit()
        .await?;
    let child = CreateCommitContext::new(&ctx, &repo, vec![parent])
        .add_file_with_type_and_lfs(
            "binary_exe",
            "shared blob",
            FileType::Executable,
            GitLfs::canonical_pointer(),
        )
        .commit()
        .await?;

    let repo_ctx = repo_ctx_for_test(&ctx, repo).await?;
    let parent_ctx = changeset_ctx(&repo_ctx, parent, "parent").await?;
    let child_ctx = changeset_ctx(&repo_ctx, child, "child").await?;

    assert_eq!(
        lfs_change_paths(&child_ctx, &parent_ctx, None).await?,
        vec!["binary_exe"],
    );

    Ok(())
}

#[mononoke::fbinit_test]
async fn test_get_potential_lfs_changes_detects_immediate_parent_de_lfs_flip(
    fb: FacebookInit,
) -> Result<(), Error> {
    let ctx = CoreContext::test_mock(fb);
    let repo: Repo = build_lfs_enabled_repo(fb).await?;
    let (parent, child) = build_lfs_flip_pair(
        &ctx,
        &repo,
        GitLfs::canonical_pointer(),
        GitLfs::FullContent,
    )
    .await?;

    let repo_ctx = repo_ctx_for_test(&ctx, repo).await?;
    let parent_ctx = changeset_ctx(&repo_ctx, parent, "parent").await?;
    let child_ctx = changeset_ctx(&repo_ctx, child, "child").await?;

    assert_eq!(
        lfs_change_paths(&child_ctx, &parent_ctx, None).await?,
        vec!["binary_file"],
    );

    Ok(())
}

#[mononoke::fbinit_test]
async fn test_get_potential_lfs_changes_detects_inherited_across_merge(
    fb: FacebookInit,
) -> Result<(), Error> {
    // The path's LFS state was set at root, then inherited unchanged across
    // a merge before the immediate parent. The supplement still detects the
    // renormalize-up flip: the candidate filter sees the LFS-pointer change
    // in the child's bonsai, and the manifest leaves match because LFS
    // pointers and raw blobs share the same effective content_id.
    let ctx = CoreContext::test_mock(fb);
    let repo: Repo = build_lfs_enabled_repo(fb).await?;

    let root = CreateCommitContext::new_root(&ctx, &repo)
        .add_file_with_type_and_lfs(
            "binary_file",
            "shared blob",
            FileType::Regular,
            GitLfs::FullContent,
        )
        .add_file("anchor", "root")
        .commit()
        .await?;
    let p0 = CreateCommitContext::new(&ctx, &repo, vec![root])
        .add_file("p0_marker", "p0")
        .commit()
        .await?;
    let p1 = CreateCommitContext::new(&ctx, &repo, vec![root])
        .add_file("p1_marker", "p1")
        .commit()
        .await?;
    let merge = CreateCommitContext::new(&ctx, &repo, vec![p0, p1])
        .add_file("merge_marker", "m")
        .commit()
        .await?;
    let child = CreateCommitContext::new(&ctx, &repo, vec![merge])
        .add_file_with_type_and_lfs(
            "binary_file",
            "shared blob",
            FileType::Regular,
            GitLfs::canonical_pointer(),
        )
        .commit()
        .await?;

    let repo_ctx = repo_ctx_for_test(&ctx, repo).await?;
    let merge_ctx = changeset_ctx(&repo_ctx, merge, "merge").await?;
    let child_ctx = changeset_ctx(&repo_ctx, child, "child").await?;

    assert_eq!(
        lfs_change_paths(&child_ctx, &merge_ctx, None).await?,
        vec!["binary_file"],
    );

    Ok(())
}

#[mononoke::fbinit_test]
async fn test_get_potential_lfs_changes_emits_re_recorded_state(
    fb: FacebookInit,
) -> Result<(), Error> {
    // Documents the producer-invariant assumption: if a commit synthetically
    // re-records a `Change` with the same content+type+LFS as the parent's
    // effective state, the supplement reports it as a flip. Real producers
    // (git import, Sapling commits, the renormalization tool) never emit
    // such no-op entries -- they only record actual changes -- so this case
    // is unreachable in production. If that invariant ever breaks, this
    // test will keep emitting and downstream consumers will see spurious
    // "changed" paths.
    let ctx = CoreContext::test_mock(fb);
    let repo: Repo = build_lfs_enabled_repo(fb).await?;
    let a = CreateCommitContext::new_root(&ctx, &repo)
        .add_file_with_type_and_lfs(
            "binary_file",
            "shared blob",
            FileType::Regular,
            GitLfs::canonical_pointer(),
        )
        .add_file("anchor", "a")
        .commit()
        .await?;
    let b = CreateCommitContext::new(&ctx, &repo, vec![a])
        .add_file("anchor", "b")
        .commit()
        .await?;
    let c = CreateCommitContext::new(&ctx, &repo, vec![b])
        .add_file_with_type_and_lfs(
            "binary_file",
            "shared blob",
            FileType::Regular,
            GitLfs::canonical_pointer(),
        )
        .commit()
        .await?;

    let repo_ctx = repo_ctx_for_test(&ctx, repo).await?;
    let b_ctx = changeset_ctx(&repo_ctx, b, "B").await?;
    let c_ctx = changeset_ctx(&repo_ctx, c, "C").await?;

    assert_eq!(
        lfs_change_paths(&c_ctx, &b_ctx, None).await?,
        vec!["binary_file"],
    );

    Ok(())
}

#[mononoke::fbinit_test]
async fn test_get_potential_lfs_changes_respects_path_restrictions(
    fb: FacebookInit,
) -> Result<(), Error> {
    let ctx = CoreContext::test_mock(fb);
    let repo: Repo = build_lfs_enabled_repo(fb).await?;
    let parent = CreateCommitContext::new_root(&ctx, &repo)
        .add_file_with_type_and_lfs(
            "included/lfs_file",
            "shared",
            FileType::Regular,
            GitLfs::FullContent,
        )
        .add_file_with_type_and_lfs(
            "excluded/lfs_file",
            "shared",
            FileType::Regular,
            GitLfs::FullContent,
        )
        .commit()
        .await?;
    let child = CreateCommitContext::new(&ctx, &repo, vec![parent])
        .add_file_with_type_and_lfs(
            "included/lfs_file",
            "shared",
            FileType::Regular,
            GitLfs::canonical_pointer(),
        )
        .add_file_with_type_and_lfs(
            "excluded/lfs_file",
            "shared",
            FileType::Regular,
            GitLfs::canonical_pointer(),
        )
        .commit()
        .await?;

    let repo_ctx = repo_ctx_for_test(&ctx, repo).await?;
    let parent_ctx = changeset_ctx(&repo_ctx, parent, "parent").await?;
    let child_ctx = changeset_ctx(&repo_ctx, child, "child").await?;

    let restrictions = Some(vec![MPath::try_from("included")?]);
    assert_eq!(
        lfs_change_paths(&child_ctx, &parent_ctx, restrictions).await?,
        vec!["included/lfs_file"],
    );

    Ok(())
}

#[mononoke::fbinit_test]
async fn test_get_potential_lfs_changes_returns_empty_when_repo_lfs_disabled(
    fb: FacebookInit,
) -> Result<(), Error> {
    let ctx = CoreContext::test_mock(fb);
    let repo: Repo = test_repo_factory::build_empty(fb).await?;
    let (parent, child) = build_lfs_flip_pair(
        &ctx,
        &repo,
        GitLfs::FullContent,
        GitLfs::canonical_pointer(),
    )
    .await?;

    let repo_ctx = repo_ctx_for_test(&ctx, repo).await?;
    let parent_ctx = changeset_ctx(&repo_ctx, parent, "parent").await?;
    let child_ctx = changeset_ctx(&repo_ctx, child, "child").await?;

    assert_eq!(
        lfs_change_paths(&child_ctx, &parent_ctx, None).await?,
        Vec::<String>::new(),
    );

    Ok(())
}

/// Build a fixture repo with both manifest-emitted changes (different
/// content at `a_changed` and `c_changed`) and an LFS-only flip
/// (`b_lfs_only`) between two commits.
async fn build_renormalize_with_content_changes(
    ctx: &CoreContext,
    repo: &Repo,
) -> Result<(ChangesetId, ChangesetId), Error> {
    let parent = CreateCommitContext::new_root(ctx, repo)
        .add_file_with_type_and_lfs(
            "a_changed",
            "content A1",
            FileType::Regular,
            GitLfs::FullContent,
        )
        .add_file_with_type_and_lfs(
            "b_lfs_only",
            "shared blob",
            FileType::Regular,
            GitLfs::FullContent,
        )
        .add_file_with_type_and_lfs(
            "c_changed",
            "content C1",
            FileType::Regular,
            GitLfs::FullContent,
        )
        .commit()
        .await?;
    let child = CreateCommitContext::new(ctx, repo, vec![parent])
        .add_file_with_type_and_lfs(
            "a_changed",
            "content A2",
            FileType::Regular,
            GitLfs::FullContent,
        )
        .add_file_with_type_and_lfs(
            "b_lfs_only",
            "shared blob",
            FileType::Regular,
            GitLfs::canonical_pointer(),
        )
        .add_file_with_type_and_lfs(
            "c_changed",
            "content C2",
            FileType::Regular,
            GitLfs::FullContent,
        )
        .commit()
        .await?;
    Ok((parent, child))
}

async fn diff_files_only(
    changeset: &ChangesetContext<Repo>,
    other: &ChangesetContext<Repo>,
    ordering: ChangesetFileOrdering,
) -> Result<Vec<ChangesetPathDiffContext<Repo>>, Error> {
    Ok(changeset
        .diff(
            other,
            false,
            false,
            None,
            btreeset! {ChangesetDiffItem::FILES},
            ordering,
            None,
            &RestrictedPathsPolicy::Strict,
        )
        .await?)
}

fn paths_of<R: MononokeRepo>(diffs: &[ChangesetPathDiffContext<R>]) -> Vec<String> {
    diffs.iter().map(|d| d.path().to_string()).collect()
}

#[mononoke::fbinit_test]
async fn test_diff_ordered_interleaves_supplement_with_manifest(
    fb: FacebookInit,
) -> Result<(), Error> {
    // Ordered diff over a fixture with two content-changed paths
    // (`a_changed`, `c_changed`) and one LFS-only flip in between
    // (`b_lfs_only`) must produce all three paths in sorted order. The
    // supplement path is invisible to the manifest walk and must be merged
    // in by `insert_sorted_results`.
    let ctx = CoreContext::test_mock(fb);
    let repo: Repo = build_lfs_enabled_repo(fb).await?;
    let (parent, child) = build_renormalize_with_content_changes(&ctx, &repo).await?;

    let repo_ctx = repo_ctx_for_test(&ctx, repo).await?;
    let parent_ctx = changeset_ctx(&repo_ctx, parent, "parent").await?;
    let child_ctx = changeset_ctx(&repo_ctx, child, "child").await?;

    let diff = diff_files_only(
        &child_ctx,
        &parent_ctx,
        ChangesetFileOrdering::Ordered { after: None },
    )
    .await?;
    assert_eq!(
        paths_of(&diff),
        vec!["a_changed", "b_lfs_only", "c_changed"],
    );

    Ok(())
}

#[mononoke::fbinit_test]
async fn test_diff_unordered_includes_supplement(fb: FacebookInit) -> Result<(), Error> {
    let ctx = CoreContext::test_mock(fb);
    let repo: Repo = build_lfs_enabled_repo(fb).await?;
    let (parent, child) = build_renormalize_with_content_changes(&ctx, &repo).await?;

    let repo_ctx = repo_ctx_for_test(&ctx, repo).await?;
    let parent_ctx = changeset_ctx(&repo_ctx, parent, "parent").await?;
    let child_ctx = changeset_ctx(&repo_ctx, child, "child").await?;

    let diff = diff_files_only(&child_ctx, &parent_ctx, ChangesetFileOrdering::Unordered).await?;
    let paths: std::collections::BTreeSet<String> = paths_of(&diff).into_iter().collect();
    assert_eq!(
        paths,
        ["a_changed", "b_lfs_only", "c_changed"]
            .into_iter()
            .map(String::from)
            .collect(),
    );

    Ok(())
}

#[mononoke::fbinit_test]
async fn test_diff_detects_git_lfs_only_change(fb: FacebookInit) -> Result<(), Error> {
    let ctx = CoreContext::test_mock(fb);
    let repo: Repo = build_lfs_enabled_repo(fb).await?;
    let (parent, child) = build_lfs_flip_pair(
        &ctx,
        &repo,
        GitLfs::FullContent,
        GitLfs::canonical_pointer(),
    )
    .await?;

    let repo_ctx = repo_ctx_for_test(&ctx, repo).await?;
    let parent_ctx = changeset_ctx(&repo_ctx, parent, "parent").await?;
    let child_ctx = changeset_ctx(&repo_ctx, child, "child").await?;

    let unordered =
        diff_files_only(&child_ctx, &parent_ctx, ChangesetFileOrdering::Unordered).await?;
    check_diff_paths(&unordered, &["binary_file"]);

    let ordered = diff_files_only(
        &child_ctx,
        &parent_ctx,
        ChangesetFileOrdering::Ordered { after: None },
    )
    .await?;
    check_diff_paths(&ordered, &["binary_file"]);

    Ok(())
}

#[mononoke::fbinit_test]
async fn test_diff_lfs_supplement_skipped_when_jk_disabled(fb: FacebookInit) -> Result<(), Error> {
    let ctx = CoreContext::test_mock(fb);
    let repo: Repo = build_lfs_enabled_repo(fb).await?;
    let (parent, child) = build_lfs_flip_pair(
        &ctx,
        &repo,
        GitLfs::FullContent,
        GitLfs::canonical_pointer(),
    )
    .await?;

    let repo_ctx = repo_ctx_for_test(&ctx, repo).await?;
    let parent_ctx = changeset_ctx(&repo_ctx, parent, "parent").await?;
    let child_ctx = changeset_ctx(&repo_ctx, child, "child").await?;

    let jk_off = JustKnobsInMemory::new(hashmap! {
        "scm/mononoke:changeset_diff_enable_bonsai_only_lfs".to_string()
            => KnobVal::Bool(false),
    });
    let diff = with_just_knobs_async(
        jk_off,
        diff_files_only(&child_ctx, &parent_ctx, ChangesetFileOrdering::Unordered).boxed(),
    )
    .await?;
    check_diff_paths(&diff, &[]);

    Ok(())
}

#[mononoke::fbinit_test]
async fn test_diff_lfs_supplement_skipped_when_repo_lfs_disabled(
    fb: FacebookInit,
) -> Result<(), Error> {
    let ctx = CoreContext::test_mock(fb);
    let repo: Repo = test_repo_factory::build_empty(fb).await?;
    let (parent, child) = build_lfs_flip_pair(
        &ctx,
        &repo,
        GitLfs::FullContent,
        GitLfs::canonical_pointer(),
    )
    .await?;

    let repo_ctx = repo_ctx_for_test(&ctx, repo).await?;
    let parent_ctx = changeset_ctx(&repo_ctx, parent, "parent").await?;
    let child_ctx = changeset_ctx(&repo_ctx, child, "child").await?;

    let diff = diff_files_only(&child_ctx, &parent_ctx, ChangesetFileOrdering::Unordered).await?;
    let paths: std::collections::BTreeSet<String> =
        diff.iter().map(|d| d.path().to_string()).collect();
    assert!(
        !paths.contains("binary_file"),
        "supplement must not fire when git_lfs_interpret_pointers=false (paths: {paths:?})",
    );

    Ok(())
}

#[mononoke::fbinit_test]
async fn test_diff_lfs_supplement_skipped_for_non_first_parent_compare(
    fb: FacebookInit,
) -> Result<(), Error> {
    let ctx = CoreContext::test_mock(fb);
    let repo: Repo = build_lfs_enabled_repo(fb).await?;

    // C-vs-A: a "skip-parent" compare where A is not the immediate parent.
    let a = CreateCommitContext::new_root(&ctx, &repo)
        .add_file_with_type_and_lfs(
            "binary_file",
            "shared blob",
            FileType::Regular,
            GitLfs::FullContent,
        )
        .add_file("anchor", "anchor")
        .commit()
        .await?;
    let b = CreateCommitContext::new(&ctx, &repo, vec![a])
        .add_file("anchor", "anchor_b")
        .commit()
        .await?;
    let c = CreateCommitContext::new(&ctx, &repo, vec![b])
        .add_file_with_type_and_lfs(
            "binary_file",
            "shared blob",
            FileType::Regular,
            GitLfs::canonical_pointer(),
        )
        .commit()
        .await?;

    // Merge against non-leftmost parent: M-vs-P1.
    let p0 = CreateCommitContext::new_root(&ctx, &repo)
        .add_file_with_type_and_lfs(
            "merge_target",
            "shared",
            FileType::Regular,
            GitLfs::FullContent,
        )
        .add_file("p0_marker", "p0")
        .commit()
        .await?;
    let p1 = CreateCommitContext::new_root(&ctx, &repo)
        .add_file_with_type_and_lfs(
            "merge_target",
            "shared",
            FileType::Regular,
            GitLfs::FullContent,
        )
        .add_file("p1_marker", "p1")
        .commit()
        .await?;
    let m = CreateCommitContext::new(&ctx, &repo, vec![p0, p1])
        .add_file_with_type_and_lfs(
            "merge_target",
            "shared",
            FileType::Regular,
            GitLfs::canonical_pointer(),
        )
        .commit()
        .await?;

    let repo_ctx = repo_ctx_for_test(&ctx, repo).await?;
    let a_ctx = changeset_ctx(&repo_ctx, a, "A").await?;
    let c_ctx = changeset_ctx(&repo_ctx, c, "C").await?;
    let p0_ctx = changeset_ctx(&repo_ctx, p0, "P0").await?;
    let p1_ctx = changeset_ctx(&repo_ctx, p1, "P1").await?;
    let m_ctx = changeset_ctx(&repo_ctx, m, "M").await?;

    let diff_c_vs_a = diff_files_only(&c_ctx, &a_ctx, ChangesetFileOrdering::Unordered).await?;
    let paths_c_vs_a: std::collections::BTreeSet<String> =
        diff_c_vs_a.iter().map(|d| d.path().to_string()).collect();
    assert!(
        !paths_c_vs_a.contains("binary_file"),
        "C vs A must not surface binary_file via the supplement (paths: {paths_c_vs_a:?})",
    );

    let diff_m_vs_p1 = diff_files_only(&m_ctx, &p1_ctx, ChangesetFileOrdering::Unordered).await?;
    let paths_m_vs_p1: std::collections::BTreeSet<String> =
        diff_m_vs_p1.iter().map(|d| d.path().to_string()).collect();
    assert!(
        !paths_m_vs_p1.contains("merge_target"),
        "M vs P1 (non-leftmost parent) must not surface merge_target via the supplement (paths: {paths_m_vs_p1:?})",
    );

    let diff_m_vs_p0 = diff_files_only(&m_ctx, &p0_ctx, ChangesetFileOrdering::Unordered).await?;
    let paths_m_vs_p0: std::collections::BTreeSet<String> =
        diff_m_vs_p0.iter().map(|d| d.path().to_string()).collect();
    assert!(
        paths_m_vs_p0.contains("merge_target"),
        "M vs P0 (first parent) must surface merge_target via the supplement (paths: {paths_m_vs_p0:?})",
    );

    Ok(())
}

/// Build a fixture with five paths between parent and child: `a`, `b`, `c`,
/// `d` (optional), `e` are content-changed, and `b` is *also* an LFS flip
/// (so manifest still emits it from content change, supplement filter
/// excludes it). Wait, no: we want a supplement-only path between content
/// changes. Use distinct paths: `a`, `c`, `d`, `e` are content-changed and
/// `b` is supplement-only (LFS flip with same content).
async fn build_renormalize_pair(
    ctx: &CoreContext,
    repo: &Repo,
    include_d: bool,
) -> Result<(ChangesetId, ChangesetId), Error> {
    let mut parent = CreateCommitContext::new_root(ctx, repo)
        .add_file_with_type_and_lfs("a", "a1", FileType::Regular, GitLfs::FullContent)
        .add_file_with_type_and_lfs("b", "shared", FileType::Regular, GitLfs::FullContent)
        .add_file_with_type_and_lfs("c", "c1", FileType::Regular, GitLfs::FullContent)
        .add_file_with_type_and_lfs("e", "e1", FileType::Regular, GitLfs::FullContent);
    if include_d {
        parent =
            parent.add_file_with_type_and_lfs("d", "d1", FileType::Regular, GitLfs::FullContent);
    }
    let parent = parent.commit().await?;

    let mut child = CreateCommitContext::new(ctx, repo, vec![parent])
        .add_file_with_type_and_lfs("a", "a2", FileType::Regular, GitLfs::FullContent)
        .add_file_with_type_and_lfs(
            "b",
            "shared",
            FileType::Regular,
            GitLfs::canonical_pointer(),
        )
        .add_file_with_type_and_lfs("c", "c2", FileType::Regular, GitLfs::FullContent)
        .add_file_with_type_and_lfs("e", "e2", FileType::Regular, GitLfs::FullContent);
    if include_d {
        child = child.add_file_with_type_and_lfs("d", "d2", FileType::Regular, GitLfs::FullContent);
    }
    let child = child.commit().await?;
    Ok((parent, child))
}

#[mononoke::fbinit_test]
async fn test_diff_ordered_renormalize_within_page_sort_order(
    fb: FacebookInit,
) -> Result<(), Error> {
    let ctx = CoreContext::test_mock(fb);
    let repo: Repo = build_lfs_enabled_repo(fb).await?;
    let (parent, child) = build_renormalize_pair(&ctx, &repo, false).await?;

    let repo_ctx = repo_ctx_for_test(&ctx, repo).await?;
    let parent_ctx = changeset_ctx(&repo_ctx, parent, "parent").await?;
    let child_ctx = changeset_ctx(&repo_ctx, child, "child").await?;

    let diff = diff_files_only(
        &child_ctx,
        &parent_ctx,
        ChangesetFileOrdering::Ordered { after: None },
    )
    .await?;
    check_diff_paths(&diff, &["a", "b", "c", "e"]);

    Ok(())
}

#[mononoke::fbinit_test]
async fn test_diff_ordered_renormalize_pagination_uses_supplement_cursor(
    fb: FacebookInit,
) -> Result<(), Error> {
    let ctx = CoreContext::test_mock(fb);
    let repo: Repo = build_lfs_enabled_repo(fb).await?;
    let (parent, child) = build_renormalize_pair(&ctx, &repo, true).await?;

    let repo_ctx = repo_ctx_for_test(&ctx, repo).await?;
    let parent_ctx = changeset_ctx(&repo_ctx, parent, "parent").await?;
    let child_ctx = changeset_ctx(&repo_ctx, child, "child").await?;

    let page1 = child_ctx
        .diff(
            &parent_ctx,
            false,
            false,
            None,
            btreeset! {ChangesetDiffItem::FILES},
            ChangesetFileOrdering::Ordered { after: None },
            Some(2),
            &RestrictedPathsPolicy::Strict,
        )
        .await?;
    check_diff_paths(&page1, &["a", "b"]);
    let page1_last = page1
        .last()
        .ok_or_else(|| anyhow!("page 1 must not be empty"))?
        .path()
        .clone();

    let page2 = child_ctx
        .diff(
            &parent_ctx,
            false,
            false,
            None,
            btreeset! {ChangesetDiffItem::FILES},
            ChangesetFileOrdering::Ordered {
                after: Some(page1_last),
            },
            Some(2),
            &RestrictedPathsPolicy::Strict,
        )
        .await?;
    check_diff_paths(&page2, &["c", "d"]);
    let page2_last = page2
        .last()
        .ok_or_else(|| anyhow!("page 2 must not be empty"))?
        .path()
        .clone();

    let page3 = child_ctx
        .diff(
            &parent_ctx,
            false,
            false,
            None,
            btreeset! {ChangesetDiffItem::FILES},
            ChangesetFileOrdering::Ordered {
                after: Some(page2_last),
            },
            Some(2),
            &RestrictedPathsPolicy::Strict,
        )
        .await?;
    check_diff_paths(&page3, &["e"]);

    Ok(())
}

/// Tiny deterministic xorshift RNG so any failure is reproducible by seed.
struct DiffTestRng(u64);
impl DiffTestRng {
    fn new(seed: u64) -> Self {
        DiffTestRng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next_u64() % n as u64) as usize
    }
}

const DIFF_TEST_NAMES: &[&str] = &["a", "b", "c", "d"];

fn diff_test_is_prefix(a: &[usize], b: &[usize]) -> bool {
    a.len() <= b.len() && a.iter().zip(b).all(|(x, y)| x == y)
}

/// A prefix-free set of paths (no path is an ancestor of another), so each
/// commit's file set is individually valid. Paths are index-vectors into
/// `DIFF_TEST_NAMES`.
fn diff_test_gen_paths(rng: &mut DiffTestRng, count: usize) -> Vec<Vec<usize>> {
    let mut result: Vec<Vec<usize>> = Vec::new();
    let mut attempts = 0;
    while result.len() < count && attempts < count * 30 {
        attempts += 1;
        let depth = 2 + rng.below(3); // 2..=4
        let candidate: Vec<usize> = (0..depth)
            .map(|_| rng.below(DIFF_TEST_NAMES.len()))
            .collect();
        if result
            .iter()
            .any(|p| diff_test_is_prefix(p, &candidate) || diff_test_is_prefix(&candidate, p))
        {
            continue;
        }
        result.push(candidate);
    }
    result
}

fn diff_test_path_str(p: &[usize]) -> String {
    p.iter()
        .map(|c| DIFF_TEST_NAMES[*c])
        .collect::<Vec<_>>()
        .join("/")
}

/// Build a parent and child commit from a seed, with a mix of modifications,
/// removals, additions (including whole added/removed subdirectories) and a
/// copy. Both commits draw from one prefix-free universe of paths, so the file
/// sets never disagree on whether a path is a file or a directory -- bonsai
/// forbids that combination in a single commit, and file<->dir transitions are
/// exercised through the public diff separately by the manifest crate's tests.
async fn diff_test_build_scenario(
    ctx: &CoreContext,
    repo: &Repo,
    seed: u64,
) -> Result<(ChangesetId, ChangesetId), Error> {
    let mut rng = DiffTestRng::new(seed);
    let universe_size = 16 + rng.below(10);
    let universe = diff_test_gen_paths(&mut rng, universe_size);

    // Partition the universe into parent/child membership.
    let mut parent_paths: Vec<&Vec<usize>> = Vec::new();
    let mut child_only: Vec<&Vec<usize>> = Vec::new();
    let mut in_both: Vec<&Vec<usize>> = Vec::new();
    for p in &universe {
        let in_parent = rng.below(3) != 0; // ~2/3
        let in_child = rng.below(3) != 0; // ~2/3
        if in_parent {
            parent_paths.push(p);
        }
        match (in_parent, in_child) {
            (true, true) => in_both.push(p),
            (false, true) => child_only.push(p),
            _ => {}
        }
    }
    if parent_paths.is_empty() {
        parent_paths.push(&universe[0]);
        in_both.push(&universe[0]);
    }

    let mut create = CreateCommitContext::new_root(ctx, repo);
    for (i, p) in parent_paths.iter().enumerate() {
        create = create.add_file(diff_test_path_str(p).as_str(), format!("v{i}"));
    }
    let parent = create.commit().await?;

    let mut create = CreateCommitContext::new(ctx, repo, vec![parent]);
    // Deletions: parent paths not in the child (all clean -- the universe is
    // prefix-free, so no path is an ancestor of another).
    for p in &parent_paths {
        if !in_both.contains(p) {
            create = create.delete_file(diff_test_path_str(p).as_str());
        }
    }
    // Modifications.
    for (i, p) in in_both.iter().enumerate() {
        if rng.below(2) == 0 {
            create = create.add_file(diff_test_path_str(p).as_str(), format!("mod{i}"));
        }
    }
    // Additions, one of them as a copy from an existing parent path.
    for (i, p) in child_only.iter().enumerate() {
        if i == 0 {
            let source = diff_test_path_str(parent_paths[i % parent_paths.len()]);
            create = create.add_file_with_copy_info(
                diff_test_path_str(p).as_str(),
                format!("copy{i}"),
                (parent, source.as_str()),
            );
        } else {
            create = create.add_file(diff_test_path_str(p).as_str(), format!("new{i}"));
        }
    }
    let child = create.commit().await?;
    Ok((parent, child))
}

/// A stable, backend-independent key for a diff entry.
fn diff_test_key<R: MononokeRepo>(diff: &ChangesetPathDiffContext<R>) -> String {
    format!(
        "{:?} tree={} copy={:?} new={:?} old={:?}",
        diff.path(),
        diff.is_tree(),
        diff.copy_info(),
        diff.get_new_content().map(|c| c.path().clone()),
        diff.get_old_content().map(|c| c.path().clone()),
    )
}

async fn diff_test_run(
    ctx: &CoreContext,
    repo: Arc<Repo>,
    parent: ChangesetId,
    child: ChangesetId,
    ordering: ChangesetFileOrdering,
) -> Result<Vec<String>, Error> {
    let repo_ctx = RepoContext::new_test(ctx.clone(), repo).await?;
    let child_ctx = repo_ctx
        .changeset(child)
        .await?
        .ok_or_else(|| anyhow!("child changeset not found"))?;
    let parent_ctx = repo_ctx
        .changeset(parent)
        .await?
        .ok_or_else(|| anyhow!("parent changeset not found"))?;
    let diff = child_ctx
        .diff(
            &parent_ctx,
            true, /* include_copies_renames */
            true, /* include_subtree_copies */
            None, /* path_restrictions */
            btreeset! { ChangesetDiffItem::TREES, ChangesetDiffItem::FILES },
            ordering,
            None, /* limit */
            &RestrictedPathsPolicy::Strict,
        )
        .await?;
    Ok(diff.iter().map(diff_test_key).collect())
}

#[mononoke::fbinit_test]
async fn test_content_manifest_diff_matches_across_orderings(
    fb: FacebookInit,
) -> Result<(), Error> {
    let ctx = CoreContext::test_mock(fb);

    for seed in 0..25u64 {
        let repo: Repo = TestRepoFactory::new(fb)?
            .with_config_override(|config| {
                for types in config.derived_data_config.available_configs.values_mut() {
                    types.types.remove(&DerivableType::Fsnodes);
                }
            })
            .build()
            .await?;
        let (parent, child) = diff_test_build_scenario(&ctx, &repo, seed).await?;
        let repo = Arc::new(repo);
        let mut unordered = diff_test_run(
            &ctx,
            repo.clone(),
            parent,
            child,
            ChangesetFileOrdering::Unordered,
        )
        .await?;
        let mut ordered = diff_test_run(
            &ctx,
            repo,
            parent,
            child,
            ChangesetFileOrdering::Ordered { after: None },
        )
        .await?;
        unordered.sort();
        ordered.sort();
        assert_eq!(
            ordered, unordered,
            "seed {seed}: ordered and unordered diffs disagree"
        );
    }

    Ok(())
}

/// The parts of a diff entry that copy detection can affect.
fn copy_diff_summary<R: MononokeRepo>(
    diff: &ChangesetPathDiffContext<R>,
) -> (String, CopyInfo, Option<String>, Option<String>) {
    (
        diff.path().to_string(),
        diff.copy_info(),
        diff.get_new_content().map(|c| c.path().to_string()),
        diff.get_old_content().map(|c| c.path().to_string()),
    )
}

async fn copy_aware_diff(
    changeset: &ChangesetContext<Repo>,
    parent: &ChangesetContext<Repo>,
    path_restrictions: Option<Vec<MPath>>,
    ordering: ChangesetFileOrdering,
    limit: Option<usize>,
) -> Result<Vec<ChangesetPathDiffContext<Repo>>, Error> {
    Ok(changeset
        .diff(
            parent,
            true, /* include_copies_renames */
            true, /* include_subtree_copies */
            path_restrictions,
            btreeset! {ChangesetDiffItem::FILES},
            ordering,
            limit,
            &RestrictedPathsPolicy::Strict,
        )
        .await?)
}

async fn add_mutable_rename(
    repo_ctx: &RepoContext<Repo>,
    src: (ChangesetId, &str),
    dst: (ChangesetId, &str),
) -> Result<(), Error> {
    let src_path = MPath::try_from(src.1)?;
    let src_unode = changeset_ctx(repo_ctx, src.0, "rename source")
        .await?
        .path_with_history(src_path.clone())
        .await?
        .unode_id()
        .await?
        .context("rename source has no unode")?;
    let rename_entry =
        MutableRenameEntry::new(dst.0, MPath::try_from(dst.1)?, src.0, src_path, src_unode)?;
    repo_ctx
        .mutable_renames()
        .add_or_overwrite_renames(repo_ctx.ctx(), repo_ctx.commit_graph(), vec![rename_entry])
        .await?;
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_restricted_copy_aware_diff_matches_filtered_full_diff(
    fb: FacebookInit,
) -> Result<(), Error> {
    let ctx = CoreContext::test_mock(fb);
    let repo: Repo = test_repo_factory::build_empty(fb).await?;
    let parent = CreateCommitContext::new_root(&ctx, &repo)
        .add_file("a/x", "x")
        .add_file("c/y", "y")
        .add_file("e/z", "z")
        .add_file("g/old", "old")
        .add_file("h/w", "w")
        .add_file("k/v", "v")
        .add_file("m/s", "s")
        .add_file("n/t1", "t1")
        .add_file("p/q", "q")
        .commit()
        .await?;
    let child = CreateCommitContext::new(&ctx, &repo, vec![parent])
        // Move.
        .add_file_with_copy_info("b/x", "x", (parent, "a/x"))
        .delete_file("a/x")
        // Copy.
        .add_file_with_copy_info("d/y", "y", (parent, "c/y"))
        // One source moved to two destinations: the first is a move, the
        // second a copy.
        .add_file_with_copy_info("f/z1", "z", (parent, "e/z"))
        .add_file_with_copy_info("f/z2", "z", (parent, "e/z"))
        .delete_file("e/z")
        // Move onto a path that existed in the parent: shown as a change,
        // and the source as removed.
        .add_file_with_copy_info("k/v", "w", (parent, "h/w"))
        .delete_file("h/w")
        // Move whose first destination existed in the parent: the second
        // destination becomes the move.
        .add_file_with_copy_info("n/t1", "s", (parent, "m/s"))
        .add_file_with_copy_info("n/t2", "s", (parent, "m/s"))
        .delete_file("m/s")
        // Plain add and delete, turned into a move by a mutable rename.
        .add_file("g/new", "old")
        .delete_file("g/old")
        // Unrelated change.
        .add_file("p/q", "q2")
        .commit()
        .await?;

    let repo_ctx = repo_ctx_for_test(&ctx, repo).await?;
    add_mutable_rename(&repo_ctx, (parent, "g/old"), (child, "g/new")).await?;
    let mut child_ctx = changeset_ctx(&repo_ctx, child, "child").await?;
    child_ctx
        .add_mutable_renames(vec![MPath::try_from("g/new")?].into_iter())
        .await?;
    let parent_ctx = changeset_ctx(&repo_ctx, parent, "parent").await?;

    let s = |p: &str| Some(p.to_string());
    let mut full: Vec<_> = copy_aware_diff(
        &child_ctx,
        &parent_ctx,
        None,
        ChangesetFileOrdering::Unordered,
        None,
    )
    .await?
    .iter()
    .map(copy_diff_summary)
    .collect();
    full.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        full,
        vec![
            ("b/x".to_string(), CopyInfo::Move, s("b/x"), s("a/x")),
            ("d/y".to_string(), CopyInfo::Copy, s("d/y"), s("c/y")),
            ("f/z1".to_string(), CopyInfo::Move, s("f/z1"), s("e/z")),
            ("f/z2".to_string(), CopyInfo::Copy, s("f/z2"), s("e/z")),
            ("g/new".to_string(), CopyInfo::Move, s("g/new"), s("g/old")),
            ("h/w".to_string(), CopyInfo::None, None, s("h/w")),
            ("k/v".to_string(), CopyInfo::None, s("k/v"), s("k/v")),
            ("n/t1".to_string(), CopyInfo::None, s("n/t1"), s("n/t1")),
            ("n/t2".to_string(), CopyInfo::Move, s("n/t2"), s("m/s")),
            ("p/q".to_string(), CopyInfo::None, s("p/q"), s("p/q")),
        ],
        "unrestricted diff of the fixture"
    );

    let restriction_sets: &[&[&str]] = &[
        // Old file paths.
        &["a/x"],
        &["c/y"],
        &["e/z"],
        &["g/old"],
        &["h/w"],
        &["m/s"],
        // New file paths.
        &["b/x"],
        &["d/y"],
        &["f/z1"],
        &["f/z2"],
        &["g/new"],
        &["k/v"],
        &["n/t1"],
        &["n/t2"],
        &["p/q"],
        // A directory containing only a source.
        &["a"],
        // Directories containing destinations.
        &["b"],
        &["f"],
        &["g"],
        &["n"],
        // Several restrictions at once.
        &["a/x", "f/z2"],
        &["b", "e/z", "n/t2"],
        // Unrelated path.
        &["zzz"],
    ];

    for (label, ordering) in [
        ("unordered", ChangesetFileOrdering::Unordered),
        ("ordered", ChangesetFileOrdering::Ordered { after: None }),
    ] {
        let full = copy_aware_diff(&child_ctx, &parent_ctx, None, ordering.clone(), None).await?;
        for restriction_set in restriction_sets {
            let restrictions = restriction_set
                .iter()
                .map(|p| MPath::try_from(*p))
                .collect::<Result<Vec<_>, _>>()?;
            let mut expected: Vec<_> = full
                .iter()
                .filter(|diff| restrictions.iter().any(|r| diff.path().is_related_to(r)))
                .map(copy_diff_summary)
                .collect();
            let mut actual: Vec<_> = copy_aware_diff(
                &child_ctx,
                &parent_ctx,
                Some(restrictions),
                ordering.clone(),
                None,
            )
            .await?
            .iter()
            .map(copy_diff_summary)
            .collect();
            if label == "unordered" {
                expected.sort_by(|a, b| a.0.cmp(&b.0));
                actual.sort_by(|a, b| a.0.cmp(&b.0));
            }
            assert_eq!(
                actual, expected,
                "{label} diff restricted to {restriction_set:?} differs from the filtered full diff"
            );
        }
    }

    Ok(())
}

/// Blobstore gets that copy detection adds to an ordered diff restricted to
/// the old path of one moved file, in a commit with `moves` moves.
///
/// Measured as gets with copies on minus gets with copies off, so the pruned
/// manifest diff (whose cost depends on the size of the root directory) is
/// not counted.
async fn restricted_diff_copy_detection_gets(fb: FacebookInit, moves: usize) -> Result<u64, Error> {
    let ctx = CoreContext::test_mock(fb);
    let counters = Arc::new(BlobstoreCounters::new());
    let repo: Repo = TestRepoFactory::new(fb)?
        .with_blobstore(Arc::new(CountingBlobstore::new(
            Memblob::default(),
            counters.clone(),
        )))
        .build()
        .await?;

    // Each move gets its own directory. A small directory's entries are
    // stored inline in its manifest blob, so moves within one directory
    // would load the same blob however many there are.
    let parent = (0..moves)
        .fold(CreateCommitContext::new_root(&ctx, &repo), |c, i| {
            c.add_file(format!("src_{i}/f").as_str(), format!("{i}"))
        })
        .commit()
        .await?;
    let child = (0..moves)
        .fold(
            CreateCommitContext::new(&ctx, &repo, vec![parent]),
            |c, i| {
                let src = format!("src_{i}/f");
                c.add_file_with_copy_info(
                    format!("dst_{i}/f").as_str(),
                    format!("{i}"),
                    (parent, src.as_str()),
                )
                .delete_file(src.as_str())
            },
        )
        .commit()
        .await?;

    let repo_ctx = repo_ctx_for_test(&ctx, repo).await?;
    let restrictions = vec![MPath::try_from("src_0/f")?];
    let ordering = ChangesetFileOrdering::Ordered { after: None };

    // Derive everything the diff needs, so that derivation is not counted.
    copy_aware_diff(
        &changeset_ctx(&repo_ctx, child, "child").await?,
        &changeset_ctx(&repo_ctx, parent, "parent").await?,
        Some(restrictions.clone()),
        ordering.clone(),
        Some(1000),
    )
    .await?;

    let mut gets = Vec::new();
    for include_copies_renames in [false, true] {
        let child_ctx = changeset_ctx(&repo_ctx, child, "child").await?;
        let parent_ctx = changeset_ctx(&repo_ctx, parent, "parent").await?;
        counters.reset();
        child_ctx
            .diff(
                &parent_ctx,
                include_copies_renames,
                true, /* include_subtree_copies */
                Some(restrictions.clone()),
                btreeset! {ChangesetDiffItem::FILES},
                ordering.clone(),
                Some(1000),
                &RestrictedPathsPolicy::Strict,
            )
            .await?;
        gets.push(counters.snapshot().gets);
    }
    let [without_copies, with_copies] = gets[..] else {
        unreachable!("measured with and without copies");
    };
    Ok(with_copies - without_copies)
}

#[mononoke::fbinit_test]
async fn test_restricted_diff_copy_detection_cost(fb: FacebookInit) -> Result<(), Error> {
    let small = restricted_diff_copy_detection_gets(fb, 10).await?;
    let large = restricted_diff_copy_detection_gets(fb, 200).await?;
    println!("copy detection gets: 10 moves = {small}, 200 moves = {large}");

    // Copy detection is limited to the requested paths, so moves outside
    // them add no work.
    assert_eq!(
        large, small,
        "copy detection gets should not depend on unrelated moves: 10 moves = {small}, 200 moves = {large}"
    );

    Ok(())
}
