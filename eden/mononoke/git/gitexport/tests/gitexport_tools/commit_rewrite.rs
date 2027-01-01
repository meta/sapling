/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#![cfg(test)]
#![allow(non_snake_case)] // For test commits

use std::collections::HashMap;
use std::collections::VecDeque;
use std::str::FromStr;

use anyhow::Context;
use anyhow::Error;
use anyhow::Result;
use fbinit::FacebookInit;
use futures::future::try_join_all;
use gitexport_tools::GitExportGraphInfo;
use gitexport_tools::MASTER_BOOKMARK;
use gitexport_tools::build_partial_commit_graph_for_export;
use gitexport_tools::rewrite_partial_changesets;
use mononoke_api::BookmarkFreshness;
use mononoke_api::BookmarkKey;
use mononoke_api::ChangesetContext;
use mononoke_api::CoreContext;
use mononoke_api::MononokeError;
use mononoke_api::MononokeRepo;
use mononoke_api::Repo;
use mononoke_api::RepoContext;
use mononoke_macros::mononoke;
use mononoke_types::ChangesetId;
use mononoke_types::NonRootMPath;
use test_utils::GitExportTestRepoOptions;
use test_utils::build_test_repo;
use test_utils::get_relevant_changesets_from_ids;
use test_utils::repo_with_multiple_renamed_export_directories;
use test_utils::repo_with_renamed_export_path;
use test_utils::repo_with_transparent_merge;
use test_utils::repo_with_true_merge;

const IMPLICIT_DELETE_BUFFER_SIZE: usize = 100;

#[mononoke::fbinit_test]
async fn test_rewrite_partial_changesets(fb: FacebookInit) -> Result<(), Error> {
    let ctx = CoreContext::test_mock(fb);

    let test_data = build_test_repo(fb, &ctx, GitExportTestRepoOptions::default()).await?;
    let source_repo_ctx = test_data.repo_ctx;
    let changeset_ids = test_data.commit_id_map;
    let relevant_paths = test_data.relevant_paths;

    let export_dir = NonRootMPath::new(relevant_paths["export_dir"]).unwrap();
    let export_file = relevant_paths["export_file"];
    let second_export_dir = NonRootMPath::new(relevant_paths["second_export_dir"]).unwrap();
    let second_export_file = relevant_paths["second_export_file"];
    let file_in_second_export_dir = relevant_paths["file_in_second_export_dir"];

    let A = changeset_ids["A"];
    let C = changeset_ids["C"];
    let E = changeset_ids["E"];
    let F = changeset_ids["F"];
    let G = changeset_ids["G"];
    let I = changeset_ids["I"];
    let J = changeset_ids["J"];

    // Test that changesets are rewritten when relevant changesets are given
    // topologically sorted
    let relevant_changeset_ids: Vec<ChangesetId> = vec![A, C, E, F, G, I, J];

    let relevant_changesets: Vec<ChangesetContext<Repo>> =
        get_relevant_changesets_from_ids(&source_repo_ctx, relevant_changeset_ids).await?;

    let relevant_changeset_parents = HashMap::from([
        (A, vec![]),
        (C, vec![A]),
        (E, vec![C]),
        (F, vec![E]),
        (G, vec![F]),
        (I, vec![G]),
        (J, vec![I]),
    ]);

    let graph_info = GitExportGraphInfo {
        parents_map: relevant_changeset_parents,
        changesets: relevant_changesets.clone(),
    };
    let master_cs = source_repo_ctx
        .resolve_bookmark(
            &BookmarkKey::from_str(MASTER_BOOKMARK)?,
            BookmarkFreshness::MostRecent,
        )
        .await?
        .context("Couldn't find master bookmark in temporary repo.")?;

    let export_path_infos = vec![
        (export_dir.clone(), master_cs.clone()),
        (second_export_dir.clone(), master_cs),
    ];

    let temp_repo_ctx = rewrite_partial_changesets(
        fb,
        source_repo_ctx.clone(),
        graph_info,
        export_path_infos,
        IMPLICIT_DELETE_BUFFER_SIZE,
    )
    .await?;

    let expected_message_and_affected_files: Vec<(String, Vec<NonRootMPath>)> = vec![
        build_expected_tuple("A", vec![export_file]),
        build_expected_tuple("C", vec![export_file]),
        build_expected_tuple("E", vec![export_file]),
        build_expected_tuple("F", vec![file_in_second_export_dir]),
        build_expected_tuple("G", vec![export_file, file_in_second_export_dir]),
        build_expected_tuple("I", vec![second_export_file]),
        build_expected_tuple("J", vec![export_file]),
    ];

    check_expected_results(
        temp_repo_ctx,
        relevant_changesets,
        expected_message_and_affected_files,
    )
    .await
}

#[mononoke::fbinit_test]
async fn test_rewriting_fails_with_irrelevant_changeset(fb: FacebookInit) -> Result<(), Error> {
    let ctx = CoreContext::test_mock(fb);

    let test_data = build_test_repo(fb, &ctx, GitExportTestRepoOptions::default()).await?;
    let source_repo_ctx = test_data.repo_ctx;
    let changeset_ids = test_data.commit_id_map;
    let relevant_paths = test_data.relevant_paths;

    let export_dir = NonRootMPath::new(relevant_paths["export_dir"]).unwrap();

    let A = changeset_ids["A"];
    let C = changeset_ids["C"];
    let D = changeset_ids["D"];
    let E = changeset_ids["E"];

    // Passing an irrelevant changeset in the list should result in an error
    let broken_changeset_list_ids: Vec<ChangesetId> = vec![A, C, D, E];

    let broken_changeset_list: Vec<ChangesetContext<Repo>> =
        get_relevant_changesets_from_ids(&source_repo_ctx, broken_changeset_list_ids).await?;

    let broken_changeset_parents =
        HashMap::from([(A, vec![]), (C, vec![A]), (D, vec![C]), (E, vec![D])]);

    let graph_info = GitExportGraphInfo {
        parents_map: broken_changeset_parents.clone(),
        changesets: broken_changeset_list,
    };

    let master_cs = source_repo_ctx
        .resolve_bookmark(
            &BookmarkKey::from_str(MASTER_BOOKMARK)?,
            BookmarkFreshness::MostRecent,
        )
        .await?
        .context("Couldn't find master bookmark in temporary repo.")?;

    let export_path_infos = vec![(export_dir.clone(), master_cs)];
    let error = rewrite_partial_changesets(
        fb,
        source_repo_ctx.clone(),
        graph_info,
        export_path_infos,
        IMPLICIT_DELETE_BUFFER_SIZE,
    )
    .await
    .unwrap_err();

    assert_eq!(error.to_string(), "No relevant file changes in changeset");

    Ok(())
}

/// When user manually specifies the old name of an export path along with
/// the commit where the rename happened as this paths head, the `copy_from`
/// values in the rewritten commits should be updated in the following way:
/// - To reference its new parent if this parent has the file being copied.
/// - Set to None if the new parent doesn't have the file being copied.
#[mononoke::fbinit_test]
async fn test_renamed_export_paths_are_followed_with_manual_input(fb: FacebookInit) -> Result<()> {
    let old_export_file = "foo/file.txt";
    let new_export_file = "bar/file.txt";

    let ctx = CoreContext::test_mock(fb);

    let test_data = repo_with_renamed_export_path(fb, &ctx).await?;
    let source_repo_ctx = test_data.repo_ctx;
    let changeset_ids = test_data.commit_id_map;
    let relevant_paths = test_data.relevant_paths;

    let old_export_dir = NonRootMPath::new(relevant_paths["old_export_dir"]).unwrap();
    let new_export_dir = NonRootMPath::new(relevant_paths["new_export_dir"]).unwrap();

    let A = changeset_ids["A"];
    let C = changeset_ids["C"];
    let E = changeset_ids["E"];
    let F = changeset_ids["F"];
    let G = changeset_ids["G"];

    let relevant_changeset_ids: Vec<ChangesetId> = vec![A, C, E, F, G];

    let relevant_changesets: Vec<ChangesetContext<Repo>> =
        get_relevant_changesets_from_ids(&source_repo_ctx, relevant_changeset_ids).await?;

    let relevant_changeset_parents = HashMap::from([
        (A, vec![]),
        (C, vec![A]),
        (E, vec![C]),
        (F, vec![E]),
        (G, vec![F]),
    ]);

    let graph_info = GitExportGraphInfo {
        parents_map: relevant_changeset_parents,
        changesets: relevant_changesets.clone(),
    };

    let master_cs = source_repo_ctx
        .resolve_bookmark(
            &BookmarkKey::from_str(MASTER_BOOKMARK)?,
            BookmarkFreshness::MostRecent,
        )
        .await?
        .context("Couldn't find master bookmark in source repo.")?;

    let rename_csc = source_repo_ctx
        .changeset(changeset_ids["E"])
        .await?
        .context("Failed to fetch changeset context from commit that renamed the export path.")?;

    let temp_repo_ctx = rewrite_partial_changesets(
        fb,
        source_repo_ctx.clone(),
        graph_info,
        vec![
            (new_export_dir.clone(), master_cs),
            (old_export_dir, rename_csc),
        ],
        IMPLICIT_DELETE_BUFFER_SIZE,
    )
    .await?;

    let expected_message_and_affected_files: Vec<(String, Vec<NonRootMPath>)> = vec![
        build_expected_tuple("A", vec![old_export_file]),
        build_expected_tuple("C", vec![old_export_file]),
        build_expected_tuple("E", vec![new_export_file, old_export_file]),
        build_expected_tuple("F", vec![new_export_file]),
        build_expected_tuple("G", vec![new_export_file]),
    ];
    check_expected_results(
        temp_repo_ctx,
        relevant_changesets,
        expected_message_and_affected_files,
    )
    .await

    // TODO: check copy_from field in `E` references `D`.
}

/// See docs from `repo_with_multiple_renamed_export_directories` for details
/// about this test case.
#[mononoke::fbinit_test]
async fn test_multiple_renamed_export_directories(fb: FacebookInit) -> Result<()> {
    let new_bar_file = "bar/file.txt";
    let new_foo_file = "foo/file.txt";

    let ctx = CoreContext::test_mock(fb);

    let test_data = repo_with_multiple_renamed_export_directories(fb, &ctx).await?;
    let source_repo_ctx = test_data.repo_ctx;
    let changeset_ids = test_data.commit_id_map;
    let relevant_paths = test_data.relevant_paths;

    let new_bar = NonRootMPath::new(relevant_paths["new_bar_dir"]).unwrap();
    let new_foo = NonRootMPath::new(relevant_paths["new_foo_dir"]).unwrap();

    let B = changeset_ids["B"];
    let D = changeset_ids["D"];

    let relevant_changeset_ids: Vec<ChangesetId> = vec![B, D];

    let relevant_changesets: Vec<ChangesetContext<Repo>> =
        get_relevant_changesets_from_ids(&source_repo_ctx, relevant_changeset_ids).await?;

    let relevant_changeset_parents = HashMap::from([(B, vec![]), (D, vec![B])]);

    let graph_info = GitExportGraphInfo {
        parents_map: relevant_changeset_parents,
        changesets: relevant_changesets.clone(),
    };

    let master_cs = source_repo_ctx
        .resolve_bookmark(
            &BookmarkKey::from_str(MASTER_BOOKMARK)?,
            BookmarkFreshness::MostRecent,
        )
        .await?
        .context("Couldn't find master bookmark in source repo.")?;

    let temp_repo_ctx = rewrite_partial_changesets(
        fb,
        source_repo_ctx.clone(),
        graph_info,
        vec![
            (new_bar.clone(), master_cs.clone()),
            (new_foo.clone(), master_cs),
        ],
        IMPLICIT_DELETE_BUFFER_SIZE,
    )
    .await?;

    // TODO: check copy_from information doesn't reference the previous commit
    let expected_message_and_affected_files: Vec<(String, Vec<NonRootMPath>)> = vec![
        build_expected_tuple("B", vec![new_bar_file]),
        build_expected_tuple("D", vec![new_foo_file]),
    ];

    check_expected_results(
        temp_repo_ctx,
        relevant_changesets,
        expected_message_and_affected_files,
    )
    .await
}

async fn check_expected_results<R: MononokeRepo>(
    temp_repo_ctx: RepoContext<R>,
    // All the changesets that should be exported
    relevant_changesets: Vec<ChangesetContext<R>>,
    // Topologically sorted list of the messages and affected files expected
    // in the changesets in the temporary repo
    expected_message_and_affected_files: Vec<(String, Vec<NonRootMPath>)>,
) -> Result<()> {
    let temp_repo_master_csc = temp_repo_ctx
        .resolve_bookmark(
            &BookmarkKey::from_str(MASTER_BOOKMARK)?,
            BookmarkFreshness::MostRecent,
        )
        .await?
        .context("Couldn't find master bookmark in temporary repo.")?;

    let mut parents_to_check: VecDeque<ChangesetId> = VecDeque::from([temp_repo_master_csc.id()]);
    let mut target_css = vec![];

    while let Some(changeset_id) = parents_to_check.pop_front() {
        let changeset = temp_repo_ctx
            .changeset(changeset_id)
            .await?
            .context("Changeset not found in target repo")?;

        changeset
            .parents()
            .await?
            .into_iter()
            .for_each(|parent| parents_to_check.push_back(parent));

        target_css.push(changeset);
    }

    // Order the changesets topologically
    target_css.reverse();

    assert_eq!(
        try_join_all(target_css.iter().map(ChangesetContext::message)).await?,
        try_join_all(relevant_changesets.iter().map(ChangesetContext::message)).await?
    );

    async fn get_msg_and_files_changed<R: MononokeRepo>(
        cs: &ChangesetContext<R>,
        file_filter: Box<dyn Fn(&NonRootMPath) -> bool>,
    ) -> Result<(String, Vec<NonRootMPath>), MononokeError> {
        let msg = cs.message().await?;
        let fcs = cs.file_changes().await?;

        let files_changed: Vec<NonRootMPath> = fcs
            .into_keys()
            .filter(file_filter)
            .collect::<Vec<NonRootMPath>>();

        Ok((msg, files_changed))
    }

    let result = try_join_all(
        target_css
            .iter()
            .map(|cs| get_msg_and_files_changed(cs, Box::new(|_p| true))),
    )
    .await?;

    assert_eq!(result.len(), expected_message_and_affected_files.len());

    for (i, expected_tuple) in expected_message_and_affected_files.into_iter().enumerate() {
        assert_eq!(result[i], expected_tuple);
    }

    Ok(())
}

fn build_expected_tuple(msg: &str, fpaths: Vec<&str>) -> (String, Vec<NonRootMPath>) {
    (
        String::from(msg),
        fpaths
            .iter()
            .map(|p| NonRootMPath::new(p).unwrap())
            .collect::<Vec<_>>(),
    )
}

/// End-to-end test: build partial graph and rewrite changesets for a repo
/// with a transparent merge commit (only one branch modified the export path).
/// Verifies the full pipeline produces correct linear output.
#[mononoke::fbinit_test]
async fn test_end_to_end_with_transparent_merge(fb: FacebookInit) -> Result<()> {
    let ctx = CoreContext::test_mock(fb);

    let test_data = repo_with_transparent_merge(fb, &ctx).await?;
    let source_repo_ctx = test_data.repo_ctx;
    let relevant_paths = test_data.relevant_paths;

    let export_dir = NonRootMPath::new(relevant_paths["export_dir"]).unwrap();
    let export_file = relevant_paths["export_file"];

    let master_cs = source_repo_ctx
        .resolve_bookmark(
            &BookmarkKey::from_str(MASTER_BOOKMARK)?,
            BookmarkFreshness::MostRecent,
        )
        .await?
        .context("Couldn't find master bookmark in source repo.")?;

    // Step 1: Build partial commit graph (this exercises merge handling)
    let graph_info =
        build_partial_commit_graph_for_export(vec![(export_dir.clone(), master_cs.clone())], None)
            .await?;

    // Should have 3 changesets: A, C, D (B and E only touch internal files)
    assert_eq!(graph_info.changesets.len(), 3);

    // Step 2: Rewrite changesets to temporary repo
    let temp_repo_ctx = rewrite_partial_changesets(
        fb,
        source_repo_ctx,
        graph_info,
        vec![(export_dir, master_cs)],
        IMPLICIT_DELETE_BUFFER_SIZE,
    )
    .await?;

    // Step 3: Verify the rewritten repo has correct linear history
    let temp_master = temp_repo_ctx
        .resolve_bookmark(
            &BookmarkKey::from_str(MASTER_BOOKMARK)?,
            BookmarkFreshness::MostRecent,
        )
        .await?
        .context("Couldn't find master bookmark in temp repo.")?;

    // Walk the history and verify messages and files
    let mut cs = temp_master;
    let mut messages = vec![];
    loop {
        let msg = cs.message().await?;
        let files: Vec<String> = cs
            .file_changes()
            .await?
            .into_keys()
            .map(|p| p.to_string())
            .collect();
        messages.push((msg, files));
        let parents = cs.parents().await?;
        if parents.is_empty() {
            break;
        }
        assert_eq!(
            parents.len(),
            1,
            "Rewritten repo should have linear history"
        );
        cs = temp_repo_ctx
            .changeset(parents[0])
            .await?
            .context("Parent not found")?;
    }

    // Reverse to get oldest-first
    messages.reverse();

    assert_eq!(messages.len(), 3);
    // All commits should only touch the export file
    for (_msg, files) in &messages {
        assert_eq!(files, &[export_file.to_string()]);
    }

    Ok(())
}

/// End-to-end test: build partial graph and rewrite changesets for a repo
/// with a true merge commit (both branches modified the export path).
/// Verifies the full pipeline produces a merge commit in the output.
#[mononoke::fbinit_test]
async fn test_end_to_end_with_true_merge(fb: FacebookInit) -> Result<()> {
    let ctx = CoreContext::test_mock(fb);

    let test_data = repo_with_true_merge(fb, &ctx).await?;
    let source_repo_ctx = test_data.repo_ctx;
    let changeset_ids = test_data.commit_id_map;
    let relevant_paths = test_data.relevant_paths;

    let export_dir = NonRootMPath::new(relevant_paths["export_dir"]).unwrap();
    let export_file = relevant_paths["export_file"];

    let C = changeset_ids["C"];

    let master_cs = source_repo_ctx
        .resolve_bookmark(
            &BookmarkKey::from_str(MASTER_BOOKMARK)?,
            BookmarkFreshness::MostRecent,
        )
        .await?
        .context("Couldn't find master bookmark in source repo.")?;

    // Step 1: Build partial commit graph
    let graph_info =
        build_partial_commit_graph_for_export(vec![(export_dir.clone(), master_cs.clone())], None)
            .await?;

    // Should have 4 changesets: A, E, C, D
    assert_eq!(graph_info.changesets.len(), 4);

    // C should have 2 parents in the partial graph
    let c_parents = &graph_info.parents_map[&C];
    assert_eq!(c_parents.len(), 2, "C should have 2 parents: {c_parents:?}");

    // Step 2: Rewrite changesets to temporary repo
    let temp_repo_ctx = rewrite_partial_changesets(
        fb,
        source_repo_ctx,
        graph_info,
        vec![(export_dir, master_cs)],
        IMPLICIT_DELETE_BUFFER_SIZE,
    )
    .await?;

    // Step 3: Verify the rewritten repo has a merge commit
    let temp_master = temp_repo_ctx
        .resolve_bookmark(
            &BookmarkKey::from_str(MASTER_BOOKMARK)?,
            BookmarkFreshness::MostRecent,
        )
        .await?
        .context("Couldn't find master bookmark in temp repo.")?;

    // Walk backwards from master. D is the head (linear), C is the merge.
    let d_cs = temp_master;
    let d_msg = d_cs.message().await?;
    assert_eq!(d_msg, "D");

    let d_parents = d_cs.parents().await?;
    assert_eq!(d_parents.len(), 1, "D should have 1 parent");

    let c_cs = temp_repo_ctx
        .changeset(d_parents[0])
        .await?
        .context("C not found")?;
    let c_msg = c_cs.message().await?;
    assert_eq!(c_msg, "C");

    // C should be a merge commit in the rewritten repo
    let c_rewritten_parents = c_cs.parents().await?;
    assert_eq!(
        c_rewritten_parents.len(),
        2,
        "Rewritten C should be a merge commit with 2 parents"
    );

    // Verify both parents of C have the export file
    for parent_id in &c_rewritten_parents {
        let parent_cs = temp_repo_ctx
            .changeset(*parent_id)
            .await?
            .context("Parent of C not found")?;
        let files: Vec<String> = parent_cs
            .file_changes()
            .await?
            .into_keys()
            .map(|p| p.to_string())
            .collect();
        assert!(
            files.contains(&export_file.to_string()),
            "Parent {:?} should touch export file, got: {:?}",
            parent_cs.message().await?,
            files
        );
    }

    Ok(())
}
