/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

mod bypass;

use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::hash_map::Entry;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use anyhow::Error;
use async_trait::async_trait;
use bookmarks_types::BookmarkKey;
use context::CoreContext;
use fbinit::FacebookInit;
use maplit::btreemap;
use maplit::hashmap;
use maplit::hashset;
use metaconfig_types::BookmarkOrRegex;
use metaconfig_types::BookmarkPattern;
use metaconfig_types::BookmarkRuleMatcher;
use metaconfig_types::ComparableRegex;
use metaconfig_types::HookBypassActor;
use metaconfig_types::HookBypassCondition;
use metaconfig_types::HookConfig;
use metaconfig_types::HookManagerParams;
use mononoke_macros::mononoke;
use mononoke_types::BasicFileChange;
use mononoke_types::BonsaiChangeset;
use mononoke_types::BonsaiChangesetMut;
use mononoke_types::ChangesetId;
use mononoke_types::ContentId;
use mononoke_types::DateTime;
use mononoke_types::FileChange;
use mononoke_types::FileType;
use mononoke_types::GitLfs;
use mononoke_types::NonRootMPath;
use mononoke_types_mocks::contentid::FIVES_CTID;
use mononoke_types_mocks::contentid::FOURS_CTID;
use mononoke_types_mocks::contentid::ONES_CTID;
use mononoke_types_mocks::contentid::SIXES_CTID;
use mononoke_types_mocks::contentid::THREES_CTID;
use mononoke_types_mocks::contentid::TWOS_CTID;
use permission_checker::AlwaysMember;
use permission_checker::ArcMembershipChecker;
use permission_checker::InternalAclProvider;
use permission_checker::MemberAllowlist;
use permission_checker::MembershipChecker;
use permission_checker::MononokeIdentity;
use permission_checker::MononokeIdentitySet;
use permission_checker::NeverMember;
use repo_permission_checker::NeverAllowRepoPermissionChecker;
use scuba::ScubaValue;
use scuba_ext::MononokeScubaSampleBuilder;
use sorted_vector_map::sorted_vector_map;

use crate::BypassCheckers;
use crate::BypassDecision;
use crate::BypassIdentitySource;
use crate::ChangesetHook;
use crate::CheckedBypassIdentities;
use crate::CrossRepoPushSource;
use crate::FileHook;
use crate::HookExecution;
use crate::HookExecutionPurpose;
use crate::HookManager;
use crate::HookOutcome;
use crate::HookRejectionInfo;
use crate::HookRepo;
use crate::HookRunSummary;
use crate::LogOnlyRejections;
use crate::MAX_REJECTIONS_PER_HOOK;
use crate::PushAuthoredBy;
use crate::Pushvars;

#[derive(Clone, Debug)]
struct FnChangesetHook {
    f: fn() -> HookExecution,
}

impl FnChangesetHook {
    fn new(f: fn() -> HookExecution) -> FnChangesetHook {
        FnChangesetHook { f }
    }
}

#[async_trait]
impl ChangesetHook for FnChangesetHook {
    async fn run<'this: 'cs, 'ctx: 'this, 'cs, 'repo: 'cs>(
        &'this self,
        _ctx: &'ctx CoreContext,
        _repo: &'repo HookRepo,
        _bookmark: &BookmarkKey,
        _changeset: &'cs BonsaiChangeset,
        _cross_repo_push_source: CrossRepoPushSource,
        _push_authored_by: PushAuthoredBy,
        _maybe_pushvars: Option<&'cs Pushvars>,
    ) -> Result<HookExecution, Error> {
        Ok((self.f)())
    }
}

fn always_accepting_changeset_hook() -> Box<dyn ChangesetHook> {
    let f: fn() -> HookExecution = || HookExecution::accepted();
    Box::new(FnChangesetHook::new(f))
}

fn always_rejecting_changeset_hook() -> Box<dyn ChangesetHook> {
    let f: fn() -> HookExecution = default_rejection;
    Box::new(FnChangesetHook::new(f))
}

struct DryRunAwareChangesetHook;

#[async_trait]
impl ChangesetHook for DryRunAwareChangesetHook {
    async fn run<'this: 'cs, 'ctx: 'this, 'cs, 'repo: 'cs>(
        &'this self,
        _ctx: &'ctx CoreContext,
        _repo: &'repo HookRepo,
        _bookmark: &BookmarkKey,
        _changeset: &'cs BonsaiChangeset,
        _cross_repo_push_source: CrossRepoPushSource,
        _push_authored_by: PushAuthoredBy,
        _maybe_pushvars: Option<&'cs Pushvars>,
    ) -> Result<HookExecution, Error> {
        Ok(default_rejection())
    }

    async fn run_with_purpose<'this: 'cs, 'ctx: 'this, 'cs, 'repo: 'cs>(
        &'this self,
        _ctx: &'ctx CoreContext,
        _repo: &'repo HookRepo,
        _bookmark: &BookmarkKey,
        _changeset: &'cs BonsaiChangeset,
        _cross_repo_push_source: CrossRepoPushSource,
        _push_authored_by: PushAuthoredBy,
        purpose: HookExecutionPurpose,
        _maybe_pushvars: Option<&'cs Pushvars>,
    ) -> Result<HookExecution, Error> {
        assert_eq!(purpose, HookExecutionPurpose::DryRun);
        Ok(HookExecution::accepted())
    }
}

#[derive(Clone, Debug)]
struct ContentIdMatchingChangesetHook {
    expected_content_ids: HashMap<NonRootMPath, Option<ContentId>>,
}

#[async_trait]
impl ChangesetHook for ContentIdMatchingChangesetHook {
    async fn run<'this: 'cs, 'ctx: 'this, 'cs, 'repo: 'cs>(
        &'this self,
        _ctx: &'ctx CoreContext,
        _repo: &'repo HookRepo,
        _bookmark: &BookmarkKey,
        changeset: &'cs BonsaiChangeset,
        _cross_repo_push_source: CrossRepoPushSource,
        _push_authored_by: PushAuthoredBy,
        _maybe_pushvars: Option<&'cs Pushvars>,
    ) -> Result<HookExecution, Error> {
        for (path, change) in changeset.simplified_file_changes() {
            // If we have a change to a path, but no expected change, fail
            let expected_content = match self.expected_content_ids.get(path) {
                Some(expected) => expected,
                None => return Ok(default_rejection()),
            };

            if change.map(|change| change.content_id()) != *expected_content {
                return Ok(default_rejection());
            }
        }

        Ok(HookExecution::accepted())
    }
}

fn content_id_matching_changeset_hook(
    expected_content_ids: HashMap<NonRootMPath, Option<ContentId>>,
) -> Box<dyn ChangesetHook> {
    Box::new(ContentIdMatchingChangesetHook {
        expected_content_ids,
    })
}

#[derive(Clone, Debug)]
struct FnFileHook {
    f: fn() -> HookExecution,
}

impl FnFileHook {
    fn new(f: fn() -> HookExecution) -> FnFileHook {
        FnFileHook { f }
    }
}

#[async_trait]
impl FileHook for FnFileHook {
    async fn run<'this: 'change, 'ctx: 'this, 'change, 'repo: 'change, 'path: 'change>(
        &'this self,
        _ctx: &'ctx CoreContext,
        _repo: &'repo HookRepo,
        _change: Option<&'change BasicFileChange>,
        _path: &'path NonRootMPath,
        _cross_repo_push_source: CrossRepoPushSource,
        _push_authored_by: PushAuthoredBy,
    ) -> Result<HookExecution, Error> {
        Ok((self.f)())
    }
}

fn always_accepting_file_hook() -> Box<dyn FileHook> {
    let f: fn() -> HookExecution = || HookExecution::accepted();
    Box::new(FnFileHook::new(f))
}

fn always_rejecting_file_hook() -> Box<dyn FileHook> {
    let f: fn() -> HookExecution = default_rejection;
    Box::new(FnFileHook::new(f))
}

#[derive(Clone, Debug)]
struct PathMatchingFileHook {
    paths: HashSet<NonRootMPath>,
}

#[async_trait]
impl FileHook for PathMatchingFileHook {
    async fn run<'this: 'change, 'ctx: 'this, 'change, 'repo: 'change, 'path: 'change>(
        &'this self,
        _ctx: &'ctx CoreContext,
        _repo: &'repo HookRepo,
        _change: Option<&'change BasicFileChange>,
        path: &'path NonRootMPath,
        _cross_repo_push_source: CrossRepoPushSource,
        _push_authored_by: PushAuthoredBy,
    ) -> Result<HookExecution, Error> {
        Ok(if self.paths.contains(path) {
            HookExecution::accepted()
        } else {
            default_rejection()
        })
    }
}

fn path_matching_file_hook(paths: HashSet<NonRootMPath>) -> Box<dyn FileHook> {
    Box::new(PathMatchingFileHook { paths })
}

#[derive(Clone, Debug)]
struct ContentIdMatchingFileHook {
    expected_content_id: Option<ContentId>,
}

#[async_trait]
impl FileHook for ContentIdMatchingFileHook {
    async fn run<'this: 'change, 'ctx: 'this, 'change, 'repo: 'change, 'path: 'change>(
        &'this self,
        _ctx: &'ctx CoreContext,
        _repo: &'repo HookRepo,
        change: Option<&'change BasicFileChange>,
        _path: &'path NonRootMPath,
        _cross_repo_push_source: CrossRepoPushSource,
        _push_authored_by: PushAuthoredBy,
    ) -> Result<HookExecution, Error> {
        if change.map(|change| change.content_id()) == self.expected_content_id {
            Ok(HookExecution::accepted())
        } else {
            Ok(default_rejection())
        }
    }
}

fn content_id_matching_file_hook(expected_content_id: Option<ContentId>) -> Box<dyn FileHook> {
    Box::new(ContentIdMatchingFileHook {
        expected_content_id,
    })
}

#[derive(Clone, Debug)]
struct IsSymLinkMatchingFileHook {
    is_symlink: bool,
}

#[async_trait]
impl FileHook for IsSymLinkMatchingFileHook {
    async fn run<'this: 'change, 'ctx: 'this, 'change, 'repo: 'change, 'path: 'change>(
        &'this self,
        _ctx: &'ctx CoreContext,
        _repo: &'repo HookRepo,
        change: Option<&'change BasicFileChange>,
        _path: &'path NonRootMPath,
        _cross_repo_push_source: CrossRepoPushSource,
        _push_authored_by: PushAuthoredBy,
    ) -> Result<HookExecution, Error> {
        let is_symlink = match change {
            Some(change) => change.file_type() == FileType::Symlink,
            None => false,
        };
        Ok(if self.is_symlink == is_symlink {
            HookExecution::accepted()
        } else {
            default_rejection()
        })
    }
}

fn is_symlink_matching_file_hook(is_symlink: bool) -> Box<dyn FileHook> {
    Box::new(IsSymLinkMatchingFileHook { is_symlink })
}

tokio::task_local! {
    /// The file-hook runs that exist at once in the task it is set for.
    static LIVE_RUNS: Arc<LiveRuns>;
}

#[derive(Default)]
struct LiveRuns {
    live: AtomicUsize,
    peak: AtomicUsize,
}

struct LiveRun(Arc<LiveRuns>);

impl Drop for LiveRun {
    fn drop(&mut self) {
        self.0.live.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Counts `run` in the current task's `LIVE_RUNS` from its creation until it
/// is dropped.
pub(crate) fn track_live_run<F: Future>(run: F) -> impl Future<Output = F::Output> {
    let guard = LIVE_RUNS
        .try_with(|runs| {
            let live = runs.live.fetch_add(1, Ordering::SeqCst) + 1;
            runs.peak.fetch_max(live, Ordering::SeqCst);
            LiveRun(runs.clone())
        })
        .ok();
    async move {
        let _guard = guard;
        run.await
    }
}

async fn setup_hook_manager(
    fb: FacebookInit,
    bookmarks: HashMap<String, Vec<String>>,
    regexes: HashMap<String, Vec<String>>,
) -> HookManager {
    let ctx = CoreContext::test_mock(fb);
    let repo = test_repo_factory::build_empty(ctx.fb)
        .await
        .expect("Failed to construct repo");

    let mut hook_manager = HookManager::new(
        ctx.fb,
        &InternalAclProvider::default(),
        repo,
        HookManagerParams {
            disable_acl_checker: true,
            ..Default::default()
        },
        Arc::new(NeverAllowRepoPermissionChecker {}),
        MononokeScubaSampleBuilder::with_discard(),
        "zoo".to_string(),
    )
    .await
    .expect("Failed to construct HookManager");

    for (bookmark_name, hook_names) in bookmarks {
        hook_manager
            .set_hooks_for_bookmark(BookmarkKey::new(bookmark_name).unwrap().into(), hook_names);
    }
    for (regx, hook_names) in regexes {
        hook_manager
            .set_hooks_for_bookmark(ComparableRegex::new(&regx).unwrap().into(), hook_names);
    }
    hook_manager
}

fn default_rejection() -> HookExecution {
    HookExecution::rejected(HookRejectionInfo::new_long("desc", "long_desc".to_string()))
}

fn to_mpath(string: &str) -> NonRootMPath {
    NonRootMPath::new(string).unwrap()
}

fn default_changeset() -> BonsaiChangeset {
    BonsaiChangesetMut {
        author: "Jeremy Fitzhardinge <jsgf@fb.com>".to_string(),
        author_date: DateTime::from_timestamp(1584887580, 0).expect("Getting timestamp"),
        message: "This is a commit message".to_string(),
        file_changes: sorted_vector_map!{
            to_mpath("dir1/subdir1/subsubdir1/file_1") => FileChange::tracked(ONES_CTID, FileType::Symlink, 15, None, GitLfs::FullContent),
            to_mpath("dir1/subdir1/subsubdir2/file_1") => FileChange::tracked(TWOS_CTID, FileType::Regular, 17, None, GitLfs::FullContent),
            to_mpath("dir1/subdir1/subsubdir2/file_2") => FileChange::tracked(THREES_CTID, FileType::Regular, 2, None, GitLfs::FullContent),
        },
        ..Default::default()
    }.freeze().expect("Created changeset")
}

async fn run_changeset_hooks(
    ctx: CoreContext,
    bookmark_name: &str,
    hooks: HashMap<String, Box<dyn ChangesetHook>>,
    bookmarks: HashMap<String, Vec<String>>,
    regexes: HashMap<String, Vec<String>>,
    expected: HashMap<String, HookExecution>,
) {
    let mut hook_manager = setup_hook_manager(ctx.fb, bookmarks, regexes).await;
    for (hook_name, hook) in hooks {
        hook_manager.register_changeset_hook(
            &hook_name,
            hook,
            Default::default(),
            BypassCheckers::new(),
        );
    }

    let changeset = default_changeset();
    let res = hook_manager
        .run_changesets_hooks_for_bookmark::<Vec<HookOutcome>>(
            &ctx,
            &[changeset],
            &BookmarkKey::new(bookmark_name).unwrap(),
            None,
            CrossRepoPushSource::NativeToThisRepo,
            PushAuthoredBy::User,
            HookExecutionPurpose::LandAttempt,
            None,
            LogOnlyRejections::Suppress,
        )
        .await
        .unwrap();
    let map: HashMap<String, HookExecution> = res
        .into_iter()
        .map(|outcome| (outcome.get_hook_name().to_string(), outcome.into()))
        .collect();
    assert_eq!(expected, map);
}

async fn run_file_hooks(
    ctx: CoreContext,
    bookmark_name: &str,
    hooks: HashMap<String, Box<dyn FileHook>>,
    bookmarks: HashMap<String, Vec<String>>,
    regexes: HashMap<String, Vec<String>>,
    expected: HashMap<String, HashMap<String, HookExecution>>,
) {
    let cs = default_changeset();
    let mut hook_manager = setup_hook_manager(ctx.fb, bookmarks, regexes).await;
    for (hook_name, hook) in hooks {
        hook_manager.register_file_hook(
            &hook_name,
            hook,
            Default::default(),
            BypassCheckers::new(),
        );
    }
    let res = hook_manager
        .run_changesets_hooks_for_bookmark::<Vec<HookOutcome>>(
            &ctx,
            &[cs],
            &BookmarkKey::new(bookmark_name).unwrap(),
            None,
            CrossRepoPushSource::NativeToThisRepo,
            PushAuthoredBy::User,
            HookExecutionPurpose::LandAttempt,
            None,
            LogOnlyRejections::Suppress,
        )
        .await
        .unwrap();
    let map: HashMap<String, HashMap<String, HookExecution>> =
        res.into_iter().fold(HashMap::new(), |mut m, outcome| {
            let path = outcome.get_file_path().expect("Changeset hook").to_string();
            match m.entry(outcome.get_hook_name().to_string()) {
                Entry::Vacant(v) => v.insert(HashMap::new()).insert(path, outcome.into()),
                Entry::Occupied(mut v) => v.get_mut().insert(path, outcome.into()),
            };
            m
        });
    assert_eq!(expected, map);
}

#[mononoke::fbinit_test]
async fn test_bookmark_rules(fb: FacebookInit) {
    let mut hook_manager = setup_hook_manager(
        fb,
        hashmap! {"master".to_string() => vec!["shared".to_string()]},
        hashmap! {},
    )
    .await;
    hook_manager.set_hooks_for_bookmark(
        BookmarkOrRegex::Rule(BookmarkRuleMatcher {
            includes: vec![BookmarkPattern::full_match_regex(".*").unwrap()],
            excludes: vec![BookmarkPattern::full_match_regex("scratch/.*").unwrap()],
        }),
        vec!["shared".to_string(), "protected".to_string()],
    );
    let hooks = |name: &str| {
        hook_manager
            .hooks_for_bookmark(&BookmarkKey::new(name).unwrap())
            .collect::<Vec<_>>()
    };

    assert_eq!(hooks("master"), vec!["shared", "protected"]);
    assert_eq!(hooks("release"), vec!["shared", "protected"]);
    assert!(hooks("scratch/x").is_empty());
    // Exclude regexes match whole names too.
    assert_eq!(hooks("my/scratch/x"), vec!["shared", "protected"]);
    assert!(hook_manager.hooks_exist_for_bookmark(&BookmarkKey::new("release").unwrap()));
    assert!(!hook_manager.hooks_exist_for_bookmark(&BookmarkKey::new("scratch/x").unwrap()));
}

#[mononoke::fbinit_test]
async fn test_changeset_hook_accepted(fb: FacebookInit) {
    let ctx = CoreContext::test_mock(fb);
    let hooks: HashMap<String, Box<dyn ChangesetHook>> = hashmap! {
        "hook1".to_string() => always_accepting_changeset_hook()
    };
    let bookmarks = hashmap! {
        "bm1".to_string() => vec!["hook1".to_string()]
    };
    let regexes = hashmap! {};
    let expected = hashmap! {
        "hook1".to_string() => HookExecution::accepted()
    };
    run_changeset_hooks(ctx, "bm1", hooks, bookmarks, regexes, expected).await;
}

#[mononoke::fbinit_test]
async fn test_changeset_hook_receives_execution_purpose(fb: FacebookInit) {
    let ctx = CoreContext::test_mock(fb);
    let mut hook_manager = setup_hook_manager(fb, hashmap! {}, hashmap! {}).await;
    hook_manager.register_changeset_hook(
        "hook1",
        Box::new(DryRunAwareChangesetHook),
        Default::default(),
        BypassCheckers::new(),
    );
    let bookmark = BookmarkKey::new("bm1").unwrap();
    hook_manager.set_hooks_for_bookmark(bookmark.clone().into(), vec!["hook1".to_string()]);

    let outcomes = hook_manager
        .run_changesets_hooks_for_bookmark::<Vec<HookOutcome>>(
            &ctx,
            &[default_changeset()],
            &bookmark,
            None,
            CrossRepoPushSource::NativeToThisRepo,
            PushAuthoredBy::User,
            HookExecutionPurpose::DryRun,
            None,
            LogOnlyRejections::Suppress,
        )
        .await
        .unwrap();

    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0].get_execution(), &HookExecution::accepted());
}

#[mononoke::fbinit_test]
async fn test_changeset_hook_rejected(fb: FacebookInit) {
    let ctx = CoreContext::test_mock(fb);
    let hooks: HashMap<String, Box<dyn ChangesetHook>> = hashmap! {
        "hook1".to_string() => always_rejecting_changeset_hook()
    };
    let bookmarks = hashmap! {
        "bm1".to_string() => vec!["hook1".to_string()]
    };
    let regexes = hashmap! {};
    let expected = hashmap! {
        "hook1".to_string() => default_rejection()
    };
    run_changeset_hooks(ctx, "bm1", hooks, bookmarks, regexes, expected).await;
}

#[mononoke::fbinit_test]
async fn test_log_only_rejection_reported_per_mode(fb: FacebookInit) {
    let ctx = CoreContext::test_mock(fb);
    let mut hook_manager = setup_hook_manager(
        ctx.fb,
        hashmap! {"bm1".to_string() => vec!["hook1".to_string()]},
        hashmap! {},
    )
    .await;
    hook_manager.register_changeset_hook(
        "hook1",
        always_rejecting_changeset_hook(),
        HookConfig {
            log_only: true,
            ..Default::default()
        },
        BypassCheckers::new(),
    );
    let changeset = default_changeset();
    let bookmark = BookmarkKey::new("bm1").unwrap();

    let outcomes = hook_manager
        .run_changesets_hooks_for_bookmark::<Vec<HookOutcome>>(
            &ctx,
            std::slice::from_ref(&changeset),
            &bookmark,
            None,
            CrossRepoPushSource::NativeToThisRepo,
            PushAuthoredBy::User,
            HookExecutionPurpose::LandAttempt,
            None,
            LogOnlyRejections::Suppress,
        )
        .await
        .unwrap();
    assert!(
        !outcomes[0].get_execution().is_rejected(),
        "a log-only rejection must be reported as accepted on a real push"
    );

    let outcomes = hook_manager
        .run_changesets_hooks_for_bookmark::<Vec<HookOutcome>>(
            &ctx,
            std::slice::from_ref(&changeset),
            &bookmark,
            None,
            CrossRepoPushSource::NativeToThisRepo,
            PushAuthoredBy::User,
            HookExecutionPurpose::LandAttempt,
            None,
            LogOnlyRejections::Report,
        )
        .await
        .unwrap();
    assert!(
        outcomes[0].get_execution().is_rejected(),
        "LogOnlyRejections::Report must surface the underlying log-only rejection"
    );
}

#[mononoke::fbinit_test]
async fn test_changeset_hook_mix(fb: FacebookInit) {
    let ctx = CoreContext::test_mock(fb);
    let hooks: HashMap<String, Box<dyn ChangesetHook>> = hashmap! {
        "hook1".to_string() => always_accepting_changeset_hook(),
        "hook2".to_string() => always_rejecting_changeset_hook(),
        "hook3".to_string() => always_accepting_changeset_hook(),
    };
    let bookmarks = hashmap! {
        "bm1".to_string() => vec!["hook1".to_string(), "hook2".to_string()]
    };
    let regexes = hashmap! {
        "b.*".to_string() => vec!["hook3".to_string()],
    };
    let expected = hashmap! {
        "hook1".to_string() => HookExecution::accepted(),
        "hook2".to_string() => default_rejection(),
        "hook3".to_string() => HookExecution::accepted(),
    };
    run_changeset_hooks(ctx, "bm1", hooks, bookmarks, regexes, expected).await;
}

#[mononoke::fbinit_test]
async fn test_changeset_hook_content_id(fb: FacebookInit) {
    let ctx = CoreContext::test_mock(fb);
    let hook1_map = hashmap! {
        to_mpath("dir1/subdir1/subsubdir1/file_1") => Some(ONES_CTID),
        to_mpath("dir1/subdir1/subsubdir2/file_1") => Some(TWOS_CTID),
        to_mpath("dir1/subdir1/subsubdir2/file_2") => Some(THREES_CTID),
    };
    let hook2_map = hashmap! {
        to_mpath("dir1/subdir1/subsubdir1/file_1") => Some(FOURS_CTID),
        to_mpath("dir1/subdir1/subsubdir2/file_1") => Some(TWOS_CTID),
        to_mpath("dir1/subdir1/subsubdir2/file_2") => Some(THREES_CTID),
    };
    let hook3_map = hashmap! {
        to_mpath("dir1/subdir1/subsubdir1/file_1") => Some(FOURS_CTID),
        to_mpath("dir1/subdir1/subsubdir2/file_1") => Some(FIVES_CTID),
        to_mpath("dir1/subdir1/subsubdir2/file_2") => Some(SIXES_CTID),
    };
    let hooks: HashMap<String, Box<dyn ChangesetHook>> = hashmap! {
        "hook1".to_string() => content_id_matching_changeset_hook(hook1_map),
        "hook2".to_string() => content_id_matching_changeset_hook(hook2_map),
        "hook3".to_string() => content_id_matching_changeset_hook(hook3_map),
    };
    let bookmarks = hashmap! {
        "bm1".to_string() => vec!["hook1".to_string(), "hook2".to_string()]
    };
    let regexes = hashmap! {
        "b.*".to_string() => vec!["hook2".to_string(), "hook3".to_string()]
    };
    let expected = hashmap! {
        "hook1".to_string() => HookExecution::accepted(),
        "hook2".to_string() => default_rejection(),
        "hook3".to_string() => default_rejection(),
    };
    run_changeset_hooks(ctx, "bm1", hooks, bookmarks, regexes, expected).await;
}

#[mononoke::fbinit_test]
async fn test_file_hook_accepted(fb: FacebookInit) {
    let ctx = CoreContext::test_mock(fb);
    let hooks: HashMap<String, Box<dyn FileHook>> = hashmap! {
        "hook1".to_string() => always_accepting_file_hook()
    };
    let bookmarks = hashmap! {
        "bm1".to_string() => vec!["hook1".to_string()]
    };
    let regexes = hashmap! {};
    let expected = hashmap! {
        "hook1".to_string() => hashmap! {
            "dir1/subdir1/subsubdir1/file_1".to_string() => HookExecution::accepted(),
            "dir1/subdir1/subsubdir2/file_1".to_string() => HookExecution::accepted(),
            "dir1/subdir1/subsubdir2/file_2".to_string() => HookExecution::accepted(),
        }
    };
    run_file_hooks(ctx, "bm1", hooks, bookmarks, regexes, expected).await;
}

#[mononoke::fbinit_test]
async fn test_file_hook_rejected(fb: FacebookInit) {
    let ctx = CoreContext::test_mock(fb);
    let hooks: HashMap<String, Box<dyn FileHook>> = hashmap! {
        "hook1".to_string() => always_rejecting_file_hook()
    };
    let bookmarks = hashmap! {
        "bm1".to_string() => vec!["hook1".to_string()]
    };
    let regexes = hashmap! {};
    let expected = hashmap! {
        "hook1".to_string() => hashmap! {
            "dir1/subdir1/subsubdir1/file_1".to_string() => default_rejection(),
            "dir1/subdir1/subsubdir2/file_1".to_string() => default_rejection(),
            "dir1/subdir1/subsubdir2/file_2".to_string() => default_rejection(),
        }
    };
    run_file_hooks(ctx, "bm1", hooks, bookmarks, regexes, expected).await;
}

#[mononoke::fbinit_test]
async fn test_file_hook_mix(fb: FacebookInit) {
    let ctx = CoreContext::test_mock(fb);
    let hooks: HashMap<String, Box<dyn FileHook>> = hashmap! {
        "hook1".to_string() => always_rejecting_file_hook(),
        "hook2".to_string() => always_accepting_file_hook()
    };
    let bookmarks = hashmap! {
        "bm1".to_string() => vec!["hook1".to_string()]
    };
    let regexes = hashmap! {
        "b.*".to_string() => vec!["hook2".to_string()]
    };
    let expected = hashmap! {
        "hook1".to_string() => hashmap! {
            "dir1/subdir1/subsubdir1/file_1".to_string() => default_rejection(),
            "dir1/subdir1/subsubdir2/file_1".to_string() => default_rejection(),
            "dir1/subdir1/subsubdir2/file_2".to_string() => default_rejection(),
        },
        "hook2".to_string() => hashmap! {
            "dir1/subdir1/subsubdir1/file_1".to_string() => HookExecution::accepted(),
            "dir1/subdir1/subsubdir2/file_1".to_string() => HookExecution::accepted(),
            "dir1/subdir1/subsubdir2/file_2".to_string() => HookExecution::accepted(),
        }
    };
    run_file_hooks(ctx, "bm1", hooks, bookmarks, regexes, expected).await;
}

#[mononoke::fbinit_test]
async fn test_file_hooks_paths(fb: FacebookInit) {
    let ctx = CoreContext::test_mock(fb);
    let matching_paths = hashset![
        to_mpath("dir1/subdir1/subsubdir2/file_1"),
        to_mpath("dir1/subdir1/subsubdir2/file_2"),
    ];
    let hooks: HashMap<String, Box<dyn FileHook>> = hashmap! {
        "hook1".to_string() => path_matching_file_hook(matching_paths),
    };
    let bookmarks = hashmap! {
        "bm1".to_string() => vec!["hook1".to_string()]
    };
    let regexes = hashmap! {};
    let expected = hashmap! {
        "hook1".to_string() => hashmap! {
            "dir1/subdir1/subsubdir1/file_1".to_string() => default_rejection(),
            "dir1/subdir1/subsubdir2/file_1".to_string() => HookExecution::accepted(),
            "dir1/subdir1/subsubdir2/file_2".to_string() => HookExecution::accepted(),
        }
    };
    run_file_hooks(ctx, "bm1", hooks, bookmarks, regexes, expected).await;
}

#[mononoke::fbinit_test]
async fn test_file_hooks_paths_mix(fb: FacebookInit) {
    let ctx = CoreContext::test_mock(fb);
    let matching_paths1 = hashset![
        to_mpath("dir1/subdir1/subsubdir2/file_1"),
        to_mpath("dir1/subdir1/subsubdir2/file_2"),
    ];
    let matching_paths2 = hashset![to_mpath("dir1/subdir1/subsubdir1/file_1"),];
    let hooks: HashMap<String, Box<dyn FileHook>> = hashmap! {
        "hook1".to_string() => path_matching_file_hook(matching_paths1),
        "hook2".to_string() => path_matching_file_hook(matching_paths2),
    };
    let bookmarks = hashmap! {
        "bm1".to_string() => vec!["hook1".to_string()]
    };
    let regexes = hashmap! {
        "b.*".to_string() => vec!["hook2".to_string()]
    };
    let expected = hashmap! {
        "hook1".to_string() => hashmap! {
            "dir1/subdir1/subsubdir1/file_1".to_string() => default_rejection(),
            "dir1/subdir1/subsubdir2/file_1".to_string() => HookExecution::accepted(),
            "dir1/subdir1/subsubdir2/file_2".to_string() => HookExecution::accepted(),
        },
        "hook2".to_string() => hashmap! {
            "dir1/subdir1/subsubdir1/file_1".to_string() => HookExecution::accepted(),
            "dir1/subdir1/subsubdir2/file_1".to_string() => default_rejection(),
            "dir1/subdir1/subsubdir2/file_2".to_string() => default_rejection(),
        }
    };
    run_file_hooks(ctx, "bm1", hooks, bookmarks, regexes, expected).await;
}

#[mononoke::fbinit_test]
async fn test_file_hook_content_id(fb: FacebookInit) {
    let ctx = CoreContext::test_mock(fb);
    let hooks: HashMap<String, Box<dyn FileHook>> = hashmap! {
        "hook1".to_string() => content_id_matching_file_hook(Some(ONES_CTID)),
        "hook2".to_string() => content_id_matching_file_hook(Some(TWOS_CTID)),
        "hook3".to_string() => content_id_matching_file_hook(Some(THREES_CTID)),
    };
    let bookmarks = hashmap! {
        "bm1".to_string() => vec!["hook1".to_string(), "hook2".to_string()],
    };
    let regexes = hashmap! {
        "b.*".to_string() => vec!["hook3".to_string()],
    };
    let expected = hashmap! {
        "hook1".to_string() => hashmap! {
            "dir1/subdir1/subsubdir1/file_1".to_string() => HookExecution::accepted(),
            "dir1/subdir1/subsubdir2/file_1".to_string() => default_rejection(),
            "dir1/subdir1/subsubdir2/file_2".to_string() => default_rejection(),
        },
        "hook2".to_string() => hashmap! {
            "dir1/subdir1/subsubdir1/file_1".to_string() => default_rejection(),
            "dir1/subdir1/subsubdir2/file_1".to_string() => HookExecution::accepted(),
            "dir1/subdir1/subsubdir2/file_2".to_string() => default_rejection(),
        },
        "hook3".to_string() => hashmap! {
            "dir1/subdir1/subsubdir1/file_1".to_string() => default_rejection(),
            "dir1/subdir1/subsubdir2/file_1".to_string() => default_rejection(),
            "dir1/subdir1/subsubdir2/file_2".to_string() => HookExecution::accepted(),
        },
    };
    run_file_hooks(ctx, "bm1", hooks, bookmarks, regexes, expected).await;
}

#[mononoke::fbinit_test]
async fn test_file_hook_is_symlink(fb: FacebookInit) {
    let ctx = CoreContext::test_mock(fb);
    let hooks: HashMap<String, Box<dyn FileHook>> = hashmap! {
        "hook1".to_string() => is_symlink_matching_file_hook(true),
        "hook2".to_string() => is_symlink_matching_file_hook(false),
    };
    let bookmarks = hashmap! {
        "bm1".to_string() => vec!["hook1".to_string()],
    };
    let regexes = hashmap! {
        "b.*".to_string() => vec!["hook2".to_string()],
    };
    let expected = hashmap! {
        "hook1".to_string() => hashmap! {
            "dir1/subdir1/subsubdir1/file_1".to_string() => HookExecution::accepted(),
            "dir1/subdir1/subsubdir2/file_1".to_string() => default_rejection(),
            "dir1/subdir1/subsubdir2/file_2".to_string() => default_rejection(),
        },
        "hook2".to_string() => hashmap! {
            "dir1/subdir1/subsubdir1/file_1".to_string() => default_rejection(),
            "dir1/subdir1/subsubdir2/file_1".to_string() => HookExecution::accepted(),
            "dir1/subdir1/subsubdir2/file_2".to_string() => HookExecution::accepted(),
        },
    };
    run_file_hooks(ctx, "bm1", hooks, bookmarks, regexes, expected).await;
}

fn changeset_with_files(count: usize) -> BonsaiChangeset {
    BonsaiChangesetMut {
        author: "Jeremy Fitzhardinge <jsgf@fb.com>".to_string(),
        author_date: DateTime::from_timestamp(1584887580, 0).expect("Getting timestamp"),
        message: "This is a commit message".to_string(),
        file_changes: (0..count)
            .map(|i| {
                (
                    to_mpath(&format!("dir{}/file_{}", i % 100, i)),
                    FileChange::tracked(ONES_CTID, FileType::Regular, 1, None, GitLfs::FullContent),
                )
            })
            .collect(),
        ..Default::default()
    }
    .freeze()
    .expect("Created changeset")
}

#[mononoke::fbinit_test]
async fn test_file_hook_runs_created_as_needed(fb: FacebookInit) {
    let ctx = CoreContext::test_mock(fb);
    let hook_names = ["hook1", "hook2", "hook3"];
    let bookmarks = hashmap! {
        "bm1".to_string() => hook_names.iter().map(|name| name.to_string()).collect(),
    };
    let mut hook_manager = setup_hook_manager(ctx.fb, bookmarks, hashmap! {}).await;
    for name in hook_names {
        hook_manager.register_file_hook(
            name,
            always_accepting_file_hook(),
            Default::default(),
            BypassCheckers::new(),
        );
    }
    let concurrency = justknobs::get_as::<usize>(
        "scm/mononoke:bookmark_movement_changeset_hooks_individual_concurency",
        Some("zoo"),
    );

    let runs = Arc::new(LiveRuns::default());
    let summary = LIVE_RUNS
        .scope(
            runs.clone(),
            hook_manager.run_changesets_hooks_for_bookmark::<HookRunSummary>(
                &ctx,
                &[changeset_with_files(20_000)],
                &BookmarkKey::new("bm1").unwrap(),
                None,
                CrossRepoPushSource::NativeToThisRepo,
                PushAuthoredBy::User,
                HookExecutionPurpose::LandAttempt,
                None,
                LogOnlyRejections::Suppress,
            ),
        )
        .await
        .unwrap();

    assert_eq!(
        summary.accepted(),
        &btreemap! {
            "hook1".to_string() => 20_000,
            "hook2".to_string() => 20_000,
            "hook3".to_string() => 20_000,
        }
    );
    assert!(summary.rejections().is_empty());
    let peak = runs.peak.load(Ordering::SeqCst);
    assert!(
        peak <= concurrency,
        "{peak} file-hook runs existed at once; the runner polls {concurrency}"
    );
}

#[mononoke::fbinit_test]
async fn test_summary_keeps_rejections_up_to_the_limit(fb: FacebookInit) {
    let ctx = CoreContext::test_mock(fb);
    let bookmarks = hashmap! {
        "bm1".to_string() => vec!["rejects".to_string(), "accepts".to_string()],
    };
    let mut hook_manager = setup_hook_manager(ctx.fb, bookmarks, hashmap! {}).await;
    hook_manager.register_file_hook(
        "rejects",
        always_rejecting_file_hook(),
        Default::default(),
        BypassCheckers::new(),
    );
    hook_manager.register_file_hook(
        "accepts",
        always_accepting_file_hook(),
        Default::default(),
        BypassCheckers::new(),
    );
    let files = MAX_REJECTIONS_PER_HOOK + 500;
    let changeset = changeset_with_files(files as usize);
    let cs_id = changeset.get_changeset_id();

    let summary = hook_manager
        .run_changesets_hooks_for_bookmark::<HookRunSummary>(
            &ctx,
            &[changeset],
            &BookmarkKey::new("bm1").unwrap(),
            None,
            CrossRepoPushSource::NativeToThisRepo,
            PushAuthoredBy::User,
            HookExecutionPurpose::LandAttempt,
            None,
            LogOnlyRejections::Suppress,
        )
        .await
        .unwrap();

    assert_eq!(
        summary.accepted(),
        &btreemap! {"accepts".to_string() => files}
    );
    assert_eq!(summary.rejection_count(), files);
    assert_eq!(summary.rejections().len() as u64, MAX_REJECTIONS_PER_HOOK);
    assert_eq!(
        summary.omitted_rejections().collect::<Vec<_>>(),
        vec![("rejects", 500)]
    );

    let rejections = summary.into_rejections();
    assert_eq!(rejections.len() as u64, MAX_REJECTIONS_PER_HOOK + 1);
    let note = rejections.last().unwrap();
    assert_eq!(note.hook_name, "rejects");
    assert_eq!(note.cs_id, cs_id);
    assert_eq!(
        note.reason.long_description,
        "500 more rejections from this hook are not shown."
    );
}

#[mononoke::fbinit_test]
async fn test_hook_run_yields(fb: FacebookInit) {
    let ctx = CoreContext::test_mock(fb);
    let bookmarks = hashmap! {
        "bm1".to_string() => vec!["hook1".to_string()],
    };
    let mut hook_manager = setup_hook_manager(ctx.fb, bookmarks, hashmap! {}).await;
    hook_manager.register_file_hook(
        "hook1",
        always_accepting_file_hook(),
        Default::default(),
        BypassCheckers::new(),
    );
    let changesets = [changeset_with_files(50_000)];
    let bookmark = BookmarkKey::new("bm1").unwrap();

    // Each run finishes on its first poll. Another future in the same task
    // only runs if the hook run returns `Pending` along the way.
    let done = AtomicBool::new(false);
    let ticks = AtomicUsize::new(0);
    let run = async {
        let summary = hook_manager
            .run_changesets_hooks_for_bookmark::<HookRunSummary>(
                &ctx,
                &changesets,
                &bookmark,
                None,
                CrossRepoPushSource::NativeToThisRepo,
                PushAuthoredBy::User,
                HookExecutionPurpose::LandAttempt,
                None,
                LogOnlyRejections::Suppress,
            )
            .await;
        done.store(true, Ordering::SeqCst);
        summary
    };
    let ticker = async {
        while !done.load(Ordering::SeqCst) {
            ticks.fetch_add(1, Ordering::SeqCst);
            tokio::task::yield_now().await;
        }
    };
    let (summary, ()) = futures::join!(run, ticker);

    assert_eq!(
        summary.unwrap().accepted(),
        &btreemap! {"hook1".to_string() => 50_000}
    );
    assert!(ticks.load(Ordering::SeqCst) > 0);
}

/// Rejects changesets whose message contains `text`.
#[derive(Clone, Debug)]
struct MessageRejectingChangesetHook {
    text: &'static str,
}

#[async_trait]
impl ChangesetHook for MessageRejectingChangesetHook {
    async fn run<'this: 'cs, 'ctx: 'this, 'cs, 'repo: 'cs>(
        &'this self,
        _ctx: &'ctx CoreContext,
        _repo: &'repo HookRepo,
        _bookmark: &BookmarkKey,
        changeset: &'cs BonsaiChangeset,
        _cross_repo_push_source: CrossRepoPushSource,
        _push_authored_by: PushAuthoredBy,
        _maybe_pushvars: Option<&'cs Pushvars>,
    ) -> Result<HookExecution, Error> {
        Ok(if changeset.message().contains(self.text) {
            default_rejection()
        } else {
            HookExecution::accepted()
        })
    }
}

#[derive(Clone, Debug, Default)]
struct CountingFileHook {
    runs: Arc<AtomicUsize>,
}

#[async_trait]
impl FileHook for CountingFileHook {
    async fn run<'this: 'change, 'ctx: 'this, 'change, 'repo: 'change, 'path: 'change>(
        &'this self,
        _ctx: &'ctx CoreContext,
        _repo: &'repo HookRepo,
        _change: Option<&'change BasicFileChange>,
        _path: &'path NonRootMPath,
        _cross_repo_push_source: CrossRepoPushSource,
        _push_authored_by: PushAuthoredBy,
    ) -> Result<HookExecution, Error> {
        self.runs.fetch_add(1, Ordering::SeqCst);
        Ok(HookExecution::accepted())
    }
}

/// A "size" changeset hook, rejecting changesets whose message contains "too
/// big", and a counting "files" file hook, run on a too-big changeset and a
/// small one with three files each.
struct PrerequisiteScenario {
    size_config: HookConfig,
    size_checkers: BypassCheckers,
    too_big_message: &'static str,
    log_only_rejections: LogOnlyRejections,
}

impl Default for PrerequisiteScenario {
    fn default() -> Self {
        Self {
            size_config: HookConfig {
                prerequisite: true,
                ..Default::default()
            },
            size_checkers: BypassCheckers::new(),
            too_big_message: "too big",
            log_only_rejections: LogOnlyRejections::Suppress,
        }
    }
}

struct PrerequisiteRun {
    outcomes: Vec<HookOutcome>,
    too_big: ChangesetId,
    file_runs: usize,
}

impl PrerequisiteRun {
    /// The rejections, as (hook name, changeset).
    fn rejected(&self) -> Vec<(&str, ChangesetId)> {
        self.outcomes
            .iter()
            .filter(|outcome| outcome.is_rejection())
            .map(|outcome| (outcome.get_hook_name(), outcome.get_changeset_id()))
            .collect()
    }
}

impl PrerequisiteScenario {
    async fn run(self, ctx: &CoreContext) -> PrerequisiteRun {
        let bookmarks = hashmap! {
            "bm1".to_string() => vec!["size".to_string(), "files".to_string()],
        };
        let mut hook_manager = setup_hook_manager(ctx.fb, bookmarks, hashmap! {}).await;
        hook_manager.register_changeset_hook(
            "size",
            Box::new(MessageRejectingChangesetHook { text: "too big" }),
            self.size_config,
            self.size_checkers,
        );
        let files = CountingFileHook::default();
        hook_manager.register_file_hook(
            "files",
            Box::new(files.clone()),
            Default::default(),
            BypassCheckers::new(),
        );
        let mut too_big = changeset_with_files(3).into_mut();
        too_big.message = self.too_big_message.to_string();
        let too_big = too_big.freeze().unwrap();
        let too_big_id = too_big.get_changeset_id();

        let outcomes = hook_manager
            .run_changesets_hooks_for_bookmark::<Vec<HookOutcome>>(
                ctx,
                &[too_big, changeset_with_files(3)],
                &BookmarkKey::new("bm1").unwrap(),
                None,
                CrossRepoPushSource::NativeToThisRepo,
                PushAuthoredBy::User,
                HookExecutionPurpose::LandAttempt,
                None,
                self.log_only_rejections,
            )
            .await
            .unwrap();
        PrerequisiteRun {
            outcomes,
            too_big: too_big_id,
            file_runs: files.runs.load(Ordering::SeqCst),
        }
    }
}

#[mononoke::fbinit_test]
async fn test_prerequisite_rejection_stops_other_hooks(fb: FacebookInit) {
    let ctx = CoreContext::test_mock(fb);
    let run = PrerequisiteScenario::default().run(&ctx).await;

    assert_eq!(run.rejected(), vec![("size", run.too_big)]);
    assert_eq!(
        run.file_runs, 3,
        "only the small changeset's files are checked"
    );
    assert!(
        run.outcomes
            .iter()
            .filter(|outcome| outcome.get_hook_name() == "files")
            .all(|outcome| outcome.get_changeset_id() != run.too_big)
    );
}

#[mononoke::fbinit_test]
async fn test_other_hooks_run_without_an_enforcing_prerequisite(fb: FacebookInit) {
    let ctx = CoreContext::test_mock(fb);
    let log_only_prerequisite = HookConfig {
        prerequisite: true,
        log_only: true,
        ..Default::default()
    };
    // (size hook config, log-only mode, whether the size rejection is reported)
    let cases = [
        (HookConfig::default(), LogOnlyRejections::Suppress, true),
        (
            log_only_prerequisite.clone(),
            LogOnlyRejections::Suppress,
            false,
        ),
        (log_only_prerequisite, LogOnlyRejections::Report, true),
    ];
    for (size_config, log_only_rejections, reported) in cases {
        let description = format!("{size_config:?} with {log_only_rejections:?}");
        let run = PrerequisiteScenario {
            size_config,
            log_only_rejections,
            ..Default::default()
        }
        .run(&ctx)
        .await;
        assert_eq!(run.file_runs, 6, "every file is checked: {description}");
        let expected = if reported {
            vec![("size", run.too_big)]
        } else {
            vec![]
        };
        assert_eq!(run.rejected(), expected, "{description}");
    }
}
