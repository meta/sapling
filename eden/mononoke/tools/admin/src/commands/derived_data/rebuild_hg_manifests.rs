/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Rebuild the Hg trees of commits from their augmented manifests and compare
//! them with the stored ones. Nothing is written unless `--store-missing` is
//! given. It needs `--cache-mode` set to `disabled` or `local-only`, so that a
//! tree deleted from storage but still in the shared cache is not taken as
//! stored.

use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use blobstore::PutBehaviour;
use bonsai_git_mapping::BonsaiGitMapping;
use bonsai_globalrev_mapping::BonsaiGlobalrevMapping;
use bonsai_hg_mapping::BonsaiHgMapping;
use bonsai_hg_mapping::BonsaiHgMappingRef;
use bonsai_p4_mapping::BonsaiP4Mapping;
use bonsai_svnrev_mapping::BonsaiSvnrevMapping;
use clap::Args;
use clap::builder::RangedU64ValueParser;
use commit_id::parse_commit_id;
use context::CoreContext;
use environment::Caching;
use futures::StreamExt;
use futures::TryStreamExt;
use futures::stream;
use mercurial_derivation::rebuild_hg_manifests::HgTreeRebuilder;
use mercurial_derivation::rebuild_hg_manifests::RebuildAction;
use mercurial_derivation::rebuild_hg_manifests::TreeOutcome;
use mercurial_derivation::rebuild_hg_manifests::TreeScope;
use mercurial_derivation::rebuild_hg_manifests::commit_hg_roots;
use mononoke_app::MononokeApp;
use mononoke_app::args::RepoArgs;
use mononoke_types::ChangesetId;
use repo_blobstore::RepoBlobstore;
use repo_blobstore::RepoBlobstoreRef;
use restricted_paths::RestrictedPaths;
use restricted_paths::RestrictedPathsRef;

const MAX_CONCURRENT_RESOLVES: usize = 10;
const MAX_CONCURRENT_COMMITS: u64 = 16;

#[facet::container]
pub(super) struct Repo {
    #[facet]
    repo_blobstore: RepoBlobstore,
    #[facet]
    restricted_paths: RestrictedPaths,
    #[facet]
    bonsai_hg_mapping: dyn BonsaiHgMapping,
    #[facet]
    bonsai_git_mapping: dyn BonsaiGitMapping,
    #[facet]
    bonsai_globalrev_mapping: dyn BonsaiGlobalrevMapping,
    #[facet]
    bonsai_svnrev_mapping: dyn BonsaiSvnrevMapping,
    #[facet]
    bonsai_p4_mapping: dyn BonsaiP4Mapping,
}

#[derive(Args)]
pub(super) struct RebuildHgManifestsArgs {
    /// Commits to check, as Bonsai, Hg or other commit ids.
    #[clap(long = "commit-id", short = 'i')]
    commit_ids: Vec<String>,

    /// File with one commit id per line, checked after those given with
    /// `--commit-id`.
    #[clap(long)]
    commit_ids_file: Option<PathBuf>,

    /// Rebuild every tree of each commit, not only the trees that differ from
    /// the tree at the same path in every parent.
    #[clap(long)]
    whole_tree: bool,

    /// Store each rebuilt tree that has no stored Hg tree, and record the
    /// restriction of each consistent tree at a writable restriction root.
    /// While restricted-path recording is switched off, every tree at such a
    /// root except a differing one, which already fails the command, is
    /// reported, a missing one is not stored, and the command fails, so a rerun
    /// once recording is back on records and stores them.
    /// Without this, nothing is written. It also needs the default `IfAbsent`
    /// put behaviour, so that no stored tree is overwritten.
    #[clap(long)]
    store_missing: bool,

    /// How many commits to rebuild at once, each with up to 100 trees at
    /// once. Maximum: 16. Commits are reported as they finish, so the lines
    /// of different commits can interleave; each names its commit.
    #[clap(long, default_value_t = 4, value_parser = RangedU64ValueParser::<usize>::new().range(1..=MAX_CONCURRENT_COMMITS))]
    concurrency: usize,
}

pub(super) async fn rebuild_hg_manifests(
    ctx: &CoreContext,
    app: &MononokeApp,
    repo_args: &RepoArgs,
    args: RebuildHgManifestsArgs,
) -> Result<()> {
    if matches!(app.environment().caching, Caching::Enabled(_)) {
        bail!("this command needs --cache-mode=disabled or --cache-mode=local-only");
    }
    if args.store_missing && app.blobstore_options().put_behaviour != PutBehaviour::IfAbsent {
        bail!("--store-missing needs the IfAbsent put behaviour");
    }
    let repo: Repo = app.open_repo(repo_args).await?;
    rebuild_commits(ctx, &repo, args).await
}

async fn rebuild_commits(
    ctx: &CoreContext,
    repo: &Repo,
    args: RebuildHgManifestsArgs,
) -> Result<()> {
    let mut commit_ids = args.commit_ids;
    if let Some(path) = &args.commit_ids_file {
        let text = tokio::fs::read_to_string(path)
            .await
            .with_context(|| format!("reading {}", path.display()))?;
        commit_ids.extend(
            text.lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(String::from),
        );
    }
    let cs_ids: Vec<ChangesetId> = stream::iter(&commit_ids)
        .map(|commit_id| async move {
            parse_commit_id(ctx, repo, commit_id)
                .await
                .with_context(|| format!("resolving commit id {commit_id:?}"))
        })
        .buffered(MAX_CONCURRENT_RESOLVES)
        .try_collect()
        .await?;
    if cs_ids.is_empty() {
        bail!("no commits given");
    }
    let scope = if args.whole_tree {
        TreeScope::Whole
    } else {
        TreeScope::NewInCommit
    };
    let action = if args.store_missing {
        RebuildAction::StoreMissing
    } else {
        RebuildAction::Compare
    };

    let rebuilder = &HgTreeRebuilder::new(
        repo.repo_blobstore().clone(),
        repo.restricted_paths().config_based().clone(),
    );
    let (wrong, failed) = stream::iter(cs_ids)
        .map(|cs_id| async move {
            let result = rebuild_commit(ctx, repo, rebuilder, cs_id, scope, action).await;
            (cs_id, result)
        })
        .buffer_unordered(args.concurrency)
        .fold((0, 0), |(wrong, failed), (cs_id, result)| async move {
            match result {
                Ok(counts) => {
                    println!("{cs_id}: {counts:?}");
                    let commit_wrong = [
                        TreeOutcome::Missing,
                        TreeOutcome::Different,
                        TreeOutcome::Inconsistent,
                        TreeOutcome::RestrictionNotRecorded,
                    ]
                    .iter()
                    .filter_map(|outcome| counts.get(outcome))
                    .sum::<usize>();
                    (wrong + commit_wrong, failed)
                }
                Err(err) => {
                    println!("{cs_id}: failed: {err:#}");
                    (wrong, failed + 1)
                }
            }
        })
        .await;

    if wrong > 0 || failed > 0 {
        bail!(
            "{wrong} rebuilt trees are missing, differ from the stored ones or from their own records, or could not have their restriction recorded, and {failed} commits failed"
        );
    }
    Ok(())
}

/// Rebuild one commit's trees, printing each that is not identical, and count
/// the outcomes.
async fn rebuild_commit(
    ctx: &CoreContext,
    repo: &Repo,
    rebuilder: &HgTreeRebuilder<RepoBlobstore>,
    cs_id: ChangesetId,
    scope: TreeScope,
    action: RebuildAction,
) -> Result<BTreeMap<TreeOutcome, usize>> {
    let roots =
        commit_hg_roots(ctx, repo.repo_blobstore(), repo.bonsai_hg_mapping(), cs_id).await?;
    rebuilder
        .rebuild(ctx, roots, scope, action)
        .try_fold(BTreeMap::new(), |mut counts, tree| {
            if tree.outcome != TreeOutcome::Identical {
                println!(
                    "{cs_id} {:?} {} {:?}",
                    tree.path.to_string(),
                    tree.tree,
                    tree.outcome
                );
            }
            *counts.entry(tree.outcome).or_insert(0usize) += 1;
            async move { Ok(counts) }
        })
        .await
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use blobstore::BlobstoreGetData;
    use blobstore::KeyedBlobstore;
    use blobstore::Loadable;
    use bookmarks::Bookmarks;
    use bytes::Bytes;
    use clap::Parser;
    use commit_graph::CommitGraph;
    use commit_graph::CommitGraphWriter;
    use fbinit::FacebookInit;
    use filestore::FilestoreConfig;
    use manifest::ManifestOps;
    use mercurial_derivation::DeriveHgChangeset;
    use mercurial_types::HgManifestId;
    use mononoke_macros::mononoke;
    use repo_derived_data::RepoDerivedData;
    use repo_identity::RepoIdentity;
    use tests_utils::CreateCommitContext;

    use super::*;

    #[facet::container]
    struct TestRepo {
        #[delegate(
            RepoBlobstore,
            RestrictedPaths,
            dyn BonsaiHgMapping,
            dyn BonsaiGitMapping,
            dyn BonsaiGlobalrevMapping,
            dyn BonsaiSvnrevMapping,
            dyn BonsaiP4Mapping,
        )]
        repo: Repo,

        #[facet]
        bookmarks: dyn Bookmarks,

        #[facet]
        commit_graph: CommitGraph,

        #[facet]
        commit_graph_writer: dyn CommitGraphWriter,

        #[facet]
        filestore_config: FilestoreConfig,

        #[facet]
        repo_derived_data: RepoDerivedData,

        #[facet]
        repo_identity: RepoIdentity,
    }

    #[derive(Parser)]
    struct ArgsParser {
        #[clap(flatten)]
        args: RebuildHgManifestsArgs,
    }

    async fn run(ctx: &CoreContext, repo: &TestRepo, args: &[&str]) -> Result<()> {
        let args = ArgsParser::try_parse_from(
            ["rebuild-hg-manifests"]
                .into_iter()
                .chain(args.iter().copied()),
        )?
        .args;
        rebuild_commits(ctx, &repo.repo, args).await
    }

    /// The bytes of every stored Hg tree of `cs_ids`, by tree id.
    async fn stored_trees(
        ctx: &CoreContext,
        repo: &TestRepo,
        cs_ids: &[ChangesetId],
    ) -> Result<BTreeMap<HgManifestId, Bytes>> {
        let mut trees = BTreeMap::new();
        for cs_id in cs_ids {
            let root = repo
                .derive_hg_changeset(ctx, *cs_id)
                .await?
                .load(ctx, repo.repo_blobstore())
                .await?
                .manifestid();
            let ids: Vec<HgManifestId> = root
                .list_tree_entries(ctx.clone(), repo.repo_blobstore().clone())
                .map_ok(|(_path, tree)| tree)
                .try_collect()
                .await?;
            for tree in ids {
                let bytes = repo
                    .repo_blobstore()
                    .get(ctx, &tree.blobstore_key())
                    .await?
                    .with_context(|| format!("tree {tree} should be stored"))?
                    .into_raw_bytes();
                trees.insert(tree, bytes);
            }
        }
        Ok(trees)
    }

    async fn unlink(
        ctx: &CoreContext,
        repo: &TestRepo,
        trees: &BTreeMap<HgManifestId, Bytes>,
    ) -> Result<()> {
        for tree in trees.keys() {
            repo.repo_blobstore()
                .unlink(ctx, &tree.blobstore_key())
                .await?;
        }
        Ok(())
    }

    async fn stored_bytes(
        ctx: &CoreContext,
        repo: &TestRepo,
        trees: &BTreeMap<HgManifestId, Bytes>,
    ) -> Result<BTreeMap<HgManifestId, Option<Bytes>>> {
        let mut stored = BTreeMap::new();
        for tree in trees.keys() {
            let bytes = repo
                .repo_blobstore()
                .get(ctx, &tree.blobstore_key())
                .await?
                .map(BlobstoreGetData::into_raw_bytes);
            stored.insert(*tree, bytes);
        }
        Ok(stored)
    }

    fn ids(cs_ids: &[ChangesetId]) -> Vec<String> {
        cs_ids
            .iter()
            .flat_map(|cs_id| ["-i".to_string(), cs_id.to_string()])
            .collect()
    }

    #[mononoke::test]
    fn concurrency_is_bounded() {
        for (value, ok) in [("0", false), ("1", true), ("4", true), ("1000", false)] {
            let parsed =
                ArgsParser::try_parse_from(["rebuild-hg-manifests", "--concurrency", value]);
            assert_eq!(parsed.is_ok(), ok, "--concurrency {value}");
        }
    }

    /// What it tests: rebuilding several commits at once stores the same Hg
    /// trees as rebuilding them one at a time, the trees derivation wrote,
    /// including a tree two commits both have as new.
    #[mononoke::fbinit_test]
    async fn several_commits_at_once_store_the_same_trees(fb: FacebookInit) -> Result<()> {
        // Given: a stack, a revert whose tree also appears in an earlier
        // commit, and a merge, with every one of their Hg trees removed.
        let ctx = CoreContext::test_mock(fb);
        let repo: TestRepo = test_repo_factory::build_empty(fb).await?;
        let root = CreateCommitContext::new_root(&ctx, &repo)
            .add_file("a/x", "x")
            .add_file("b/y", "y")
            .add_file("c/z", "z")
            .commit()
            .await?;
        let first = CreateCommitContext::new(&ctx, &repo, vec![root])
            .add_file("a/x", "changed")
            .add_file("d/w", "w")
            .commit()
            .await?;
        let second = CreateCommitContext::new(&ctx, &repo, vec![first])
            .add_file("b/y", "changed")
            .commit()
            .await?;
        let revert = CreateCommitContext::new(&ctx, &repo, vec![second])
            .add_file("a/x", "x")
            .commit()
            .await?;
        let side = CreateCommitContext::new(&ctx, &repo, vec![root])
            .add_file("e/v", "v")
            .commit()
            .await?;
        let merge = CreateCommitContext::new(&ctx, &repo, vec![revert, side])
            .add_file("b/y", "changed")
            .add_file("c/z", "merged")
            .commit()
            .await?;
        let cs_ids = [root, first, second, revert, side, merge];
        let derived = stored_trees(&ctx, &repo, &cs_ids).await?;
        let expected: BTreeMap<_, _> = derived
            .iter()
            .map(|(tree, bytes)| (*tree, Some(bytes.clone())))
            .collect();
        let commits = ids(&cs_ids);

        for concurrency in ["4", "1"] {
            unlink(&ctx, &repo, &derived).await?;

            // When: storing the missing trees, with this many commits at once.
            let args: Vec<&str> = commits
                .iter()
                .map(String::as_str)
                .chain(["--store-missing", "--concurrency", concurrency])
                .collect();
            run(&ctx, &repo, &args).await?;

            // Then: every tree is stored again with the bytes derivation wrote.
            assert_eq!(
                stored_bytes(&ctx, &repo, &derived).await?,
                expected,
                "--concurrency {concurrency}"
            );
        }
        Ok(())
    }

    /// What it tests: comparing fails the run when a tree is missing, as
    /// the rollback runbook relies on, and passes when every tree is stored.
    #[mononoke::fbinit_test]
    async fn compare_fails_on_missing_trees(fb: FacebookInit) -> Result<()> {
        // Given: a commit with every Hg tree stored.
        let ctx = CoreContext::test_mock(fb);
        let repo: TestRepo = test_repo_factory::build_empty(fb).await?;
        let root = CreateCommitContext::new_root(&ctx, &repo)
            .add_file("a/x", "x")
            .commit()
            .await?;
        let trees = stored_trees(&ctx, &repo, &[root]).await?;
        let commits = ids(&[root]);
        let args: Vec<&str> = commits.iter().map(String::as_str).collect();

        // When and then: comparing passes while every tree is stored.
        run(&ctx, &repo, &args).await?;

        // When: comparing after its trees are removed.
        unlink(&ctx, &repo, &trees).await?;
        let result = run(&ctx, &repo, &args).await;

        // Then: the run fails, counting both missing trees, and stores none.
        let err = result.expect_err("missing trees should fail a compare run");
        assert!(
            format!("{err:#}").starts_with("2 rebuilt trees"),
            "the root and `a` are missing: {err:#}"
        );
        assert!(
            stored_bytes(&ctx, &repo, &trees)
                .await?
                .values()
                .all(Option::is_none),
            "comparing writes nothing"
        );
        Ok(())
    }

    /// What it tests: with several commits at once, a commit that fails
    /// still fails the run, and the other commits are still rebuilt.
    #[mononoke::fbinit_test]
    async fn failed_commit_fails_the_run(fb: FacebookInit) -> Result<()> {
        // Given: two commits whose Hg trees were removed, and one with no Hg
        // changeset, which cannot be rebuilt.
        let ctx = CoreContext::test_mock(fb);
        let repo: TestRepo = test_repo_factory::build_empty(fb).await?;
        let root = CreateCommitContext::new_root(&ctx, &repo)
            .add_file("a/x", "x")
            .commit()
            .await?;
        let derived_child = CreateCommitContext::new(&ctx, &repo, vec![root])
            .add_file("b/y", "y")
            .commit()
            .await?;
        let trees = stored_trees(&ctx, &repo, &[root, derived_child]).await?;
        let underived = CreateCommitContext::new(&ctx, &repo, vec![root])
            .add_file("c/z", "z")
            .commit()
            .await?;
        let commits = ids(&[root, underived, derived_child]);

        for concurrency in ["4", "1"] {
            unlink(&ctx, &repo, &trees).await?;

            // When: storing the missing trees.
            let args: Vec<&str> = commits
                .iter()
                .map(String::as_str)
                .chain(["--store-missing", "--concurrency", concurrency])
                .collect();
            let result = run(&ctx, &repo, &args).await;

            // Then: the run fails, counting the one failed commit, and the
            // other commits' trees are stored again.
            let err = result.expect_err("a failed commit should fail the run");
            assert!(
                format!("{err:#}").contains("and 1 commits failed"),
                "--concurrency {concurrency}: {err:#}"
            );
            assert!(
                stored_bytes(&ctx, &repo, &trees)
                    .await?
                    .values()
                    .all(Option::is_some),
                "--concurrency {concurrency}: the other commits' trees should be stored"
            );
        }
        Ok(())
    }
}
