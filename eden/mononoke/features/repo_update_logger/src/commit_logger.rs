/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::collections::BTreeSet;
use std::fmt::Write;
use std::num::NonZeroU64;
use std::sync::LazyLock;

use anyhow::Error;
use anyhow::Result;
use anyhow::anyhow;
use async_trait::async_trait;
use blobstore::Loadable;
use bonsai_globalrev_mapping::BonsaiGlobalrevMappingRef;
use bookmarks_types::BookmarkKey;
use bookmarks_types::BookmarkKind;
use borrowed::borrowed;
use chrono::DateTime;
use chrono::Utc;
use commit_graph::CommitGraphRef;
use context::CoreContext;
use ephemeral_blobstore::BubbleId;
use futures::StreamExt;
use futures::TryStreamExt;
use futures::stream;
use futures_ext::stream::FbStreamExt;
use futures_stats::TimedTryFutureExt;
use logger_ext::Loggable;
use metaconfig_types::RepoConfigRef;
#[cfg(fbcode_build)]
use mononoke_new_commit_rust_logger::MononokeNewCommitLogger;
use mononoke_types::BonsaiChangeset;
use mononoke_types::ChangesetId;
use mononoke_types::Generation;
use mononoke_types::Globalrev;
use mononoke_types::NonRootMPath;
use permission_checker::MononokeIdentity;
use permission_checker::MononokeIdentitySet;
use phases::PhasesRef;
use regex::Regex;
use repo_blobstore::RepoBlobstoreRef;
use repo_identity::RepoIdentityRef;
use serde_derive::Serialize;
#[cfg(fbcode_build)]
use whence_logged::WhenceScribeLogged;

#[cfg(fbcode_build)]
use crate::commit_logger::facebook::external_ids::annotate_external_ids;
#[cfg(fbcode_build)]
use crate::commit_logger::facebook::external_ids::extract_external_id;
#[cfg(not(fbcode_build))]
use crate::commit_logger::oss::annotate_external_ids;
#[cfg(not(fbcode_build))]
use crate::commit_logger::oss::extract_external_id;

#[cfg(fbcode_build)]
mod facebook {
    pub(super) mod external_ids;
}
#[cfg(not(fbcode_build))]
mod oss;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CommitInfo {
    changeset_id: ChangesetId,
    changeset_author: String,
    bubble_id: Option<NonZeroU64>,
    diff_id: Option<String>,
    changed_files_info: ChangedFilesInfo,
    external_id: Option<u64>,
}

impl CommitInfo {
    pub fn new(bcs: &BonsaiChangeset, bubble_id: Option<BubbleId>) -> Self {
        CommitInfo {
            changeset_id: bcs.get_changeset_id(),
            changeset_author: bcs.author().to_string(),
            bubble_id: bubble_id.map(Into::into),
            diff_id: extract_differential_revision(bcs.message()).map(ToString::to_string),
            changed_files_info: ChangedFilesInfo::new(bcs),
            external_id: extract_external_id(bcs.message()),
        }
    }

    pub fn update_changeset_id(
        &mut self,
        old_changeset_id: ChangesetId,
        new_changeset_id: ChangesetId,
    ) -> Result<()> {
        if self.changeset_id != old_changeset_id {
            return Err(anyhow!(
                concat!(
                    "programming error: attempting to update CommitInfo for incorrect changeset, ",
                    "expected {}, but modifying {}",
                ),
                old_changeset_id,
                self.changeset_id
            ));
        }
        self.changeset_id = new_changeset_id;
        Ok(())
    }

    pub fn changeset_id(&self) -> ChangesetId {
        self.changeset_id
    }
}

pub fn extract_differential_revision(message: &str) -> Option<&str> {
    static RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?m)^Differential Revision: [^\n]*/D([0-9]+)")
            .expect("Failed to compile differential revision regex")
    });

    Some(RE.captures(message)?.get(1)?.as_str())
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ChangedFilesInfo {
    changed_files_count: u64,
    changed_files_size: u64,
    changed_paths: BTreeSet<NonRootMPath>,
}

/// Cap on the number of paths retained in `ChangedFilesInfo::changed_paths`.
/// Large codemod commits can touch hundreds of thousands of paths; logging all
/// of them blows up memory and log payload size. Consumers can detect
/// truncation by comparing `changed_paths.len()` against `changed_files_count`.
const MAX_LOGGED_CHANGED_PATHS: usize = 10_000;

impl ChangedFilesInfo {
    pub fn new(bcs: &BonsaiChangeset) -> Self {
        let (changed_files_count, changed_files_size, changed_paths) =
            bcs.file_changes_map().iter().fold(
                (0u64, 0u64, BTreeSet::<NonRootMPath>::new()),
                |(count, size, mut paths), (path, change)| {
                    if paths.len() < MAX_LOGGED_CHANGED_PATHS {
                        paths.insert(path.clone());
                    }
                    (count + 1, size + change.size().unwrap_or(0), paths)
                },
            );

        Self {
            changed_files_count,
            changed_files_size,
            changed_paths,
        }
    }
}

#[derive(Serialize)]
struct PlainCommitInfo {
    // Repo ID is logged to legacy scuba for compatibility, but should be
    // considered deprecated and not logged to Logger.
    repo_id: i32,
    repo_name: String,
    is_public: bool,
    changeset_id: ChangesetId,
    author: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    bubble_id: Option<NonZeroU64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    diff_id: Option<String>,
    changed_files_count: u64,
    changed_files_size: u64,
    parents: Vec<ChangesetId>,
    generation: Generation,
    #[serde(skip_serializing_if = "Option::is_none")]
    bookmark: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    user_unix_name: Option<String>,
    #[serde(skip_serializing_if = "MononokeIdentitySet::is_empty")]
    user_identities: MononokeIdentitySet,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    user_authenticated_identities: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_hostname: Option<String>,
    #[serde(with = "::chrono::serde::ts_seconds")]
    received_timestamp: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pusher_correlator: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pusher_entry_point: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pusher_main_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    artillery_trace_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    originating_trace_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    globalrev: Option<Globalrev>,
    changed_paths: Vec<String>,
}

impl PlainCommitInfo {
    async fn new(
        ctx: &CoreContext,
        repo: &(impl BonsaiGlobalrevMappingRef + CommitGraphRef + RepoIdentityRef),
        received_timestamp: DateTime<Utc>,
        bookmark: Option<(&BookmarkKey, BookmarkKind)>,
        commit_info: CommitInfo,
    ) -> Result<PlainCommitInfo> {
        let CommitInfo {
            changeset_id,
            changeset_author,
            bubble_id,
            diff_id,
            changed_files_info:
                ChangedFilesInfo {
                    changed_files_count,
                    changed_files_size,
                    changed_paths,
                },
            external_id: _,
        } = commit_info;
        let repo_id = repo.repo_identity().id().id();
        let repo_name = repo.repo_identity().name().to_string();
        let (parents, generation, globalrev) = futures::try_join!(
            async {
                anyhow::Ok(
                    repo.commit_graph()
                        .changeset_parents(ctx, changeset_id)
                        .await?
                        .to_vec(),
                )
            },
            async {
                anyhow::Ok(
                    repo.commit_graph()
                        .changeset_generation(ctx, changeset_id)
                        .await?,
                )
            },
            async {
                anyhow::Ok(
                    repo.bonsai_globalrev_mapping()
                        .get_globalrev_from_bonsai(ctx, changeset_id)
                        .await?,
                )
            },
        )?;
        let user_unix_name = ctx.metadata().unix_name().map(|un| un.to_string());
        let user_identities = ctx.metadata().identities().clone();
        let user_authenticated_identities = user_identities
            .iter()
            .map(MononokeIdentity::to_typed_string)
            .collect();
        let source_hostname = ctx.metadata().client_hostname().map(|hn| hn.to_string());
        let (bookmark, is_public) = bookmark.map_or((None, false), |(name, kind)| {
            (Some(name.to_string()), kind.is_public())
        });

        let (mut pusher_correlator, mut pusher_entry_point, mut pusher_main_id) =
            (None, None, None);
        if let Some(cri) = ctx.client_request_info() {
            pusher_correlator = Some(cri.correlator.clone());
            pusher_entry_point = Some(cri.entry_point.to_string());
            pusher_main_id = cri.main_id.clone();
        }
        let artillery_trace_id = artillery_http_ext::current_trace_id();
        #[cfg(fbcode_build)]
        let originating_trace_id = if artillery_trace_id.is_some()
            && justknobs::eval("scm/artillery:log_land_trace_id", None, None)
        {
            artillery_http_ext::current_originating_trace_id()
        } else {
            None
        };
        #[cfg(not(fbcode_build))]
        let originating_trace_id = None;

        let changed_paths = changed_paths
            .iter()
            .map(|path| path.to_string())
            .collect::<Vec<_>>();

        Ok(PlainCommitInfo {
            repo_id,
            repo_name,
            is_public,
            changeset_id,
            author: changeset_author,
            bubble_id,
            diff_id,
            changed_files_count,
            changed_files_size,
            parents,
            generation,
            bookmark,
            user_unix_name,
            user_identities,
            user_authenticated_identities,
            source_hostname,
            received_timestamp,
            pusher_correlator,
            pusher_entry_point,
            pusher_main_id,
            artillery_trace_id,
            originating_trace_id,
            globalrev,
            changed_paths,
        })
    }

    #[cfg(fbcode_build)]
    fn make_logger(&self, ctx: &CoreContext) -> MononokeNewCommitLogger {
        let mut logger = MononokeNewCommitLogger::new(ctx.fb);
        logger
            .set_repo_name(self.repo_name.clone())
            .set_is_public(self.is_public)
            .set_changeset_id(self.changeset_id.to_string())
            .set_author(self.author.clone())
            .set_parents(self.parents.iter().map(ToString::to_string).collect())
            .set_generation(self.generation.value() as i64)
            .set_changed_files_count(self.changed_files_count as i64)
            .set_changed_files_size(self.changed_files_size as i64)
            .set_changed_paths(self.changed_paths.clone())
            .set_pusher_identities(
                self.user_identities
                    .iter()
                    .map(ToString::to_string)
                    .collect(),
            )
            .set_pusher_authenticated_identities(self.user_authenticated_identities.clone())
            .set_received_timestamp(self.received_timestamp.timestamp());

        if let Some(bubble_id) = &self.bubble_id {
            logger.set_bubble_id(bubble_id.get() as i64);
        }
        if let Some(diff_id) = &self.diff_id {
            logger.set_diff_id(diff_id.clone());
        }
        if let Some(bookmark) = &self.bookmark {
            logger.set_bookmark_name(bookmark.to_string());
        }
        if let Some(source_hostname) = &self.source_hostname {
            logger.set_source_hostname(source_hostname.clone());
        }
        if let Some(correlator) = &self.pusher_correlator {
            logger.set_client_correlator(correlator.clone());
        }
        if let Some(entry_point) = &self.pusher_entry_point {
            logger.set_client_entry_point(entry_point.clone());
        }
        if let Some(main_id) = &self.pusher_main_id {
            logger.set_client_main_id(main_id.clone());
        }
        if let Some(trace_id) = &self.artillery_trace_id {
            logger.set_artillery_trace_id(trace_id.clone());
        }
        if let Some(trace_id) = &self.originating_trace_id {
            logger.set_originating_trace_id(trace_id.clone());
        }
        if let Some(globalrev) = &self.globalrev {
            logger.set_globalrev(globalrev.id() as i64);
        }

        logger
    }
}

#[async_trait]
impl Loggable for PlainCommitInfo {
    #[cfg(fbcode_build)]
    async fn log_to_logger(&self, ctx: &CoreContext) -> Result<()> {
        // Without override, WhenceScribeLogged is set to default which will cause
        // data being logged to "/sandbox" category if service is run from devserver.
        // But currently we use Logger only if we're in prod (as config implies), so
        // we should log to prod too, even from devserver.
        // For example, we can land a commit to prod from devserver, and logging for
        // this commit should go to prod, not to sandbox.
        MononokeNewCommitLogger::override_whence_scribe_logged(ctx.fb, WhenceScribeLogged::PROD);
        let mut logger = self.make_logger(ctx);
        logger.attach_raw_scribe_write_cat()?;
        logger.log_async()?;

        Ok(())
    }
}

/// `commit.dirs.<changeset id>` = `<dir>|<dir>…`, one annotation per new public commit:
/// each distinct directory of its changed paths once, sorted, with an empty name for files at
/// the root. A commit is skipped, without stopping the call, when it changed no files, its
/// paths were cut at the logging cap, a directory holds '|', or its value would pass one
/// annotation value. Each logging call writes its commits in order until the next key plus
/// value would pass the call's budget (`scm/artillery:commit_dirs_bytes_max`, at most
/// `COMMIT_DIRS_BYTES_CEILING`), leaving out that commit and every later one in the call. A
/// later call has a fresh budget, so it can write a commit an earlier call left out; logging a
/// commit again rewrites only its own key.
const CHANGED_DIRS_KEY: &str = "commit.dirs";

const COMMIT_DIRS_BYTES_CEILING: usize = 65_536;

fn annotate_changed_dirs(
    ctx: &CoreContext,
    repo_name: &str,
    bookmark: Option<(&BookmarkKey, BookmarkKind)>,
    commit_infos: &[CommitInfo],
) {
    if changed_dirs_enabled(repo_name, bookmark) {
        artillery_http_ext::annotate_keyed(
            ctx.fb,
            CHANGED_DIRS_KEY,
            commit_dirs(commit_infos),
            budget_within_ceiling(justknobs::get_as(
                "scm/artillery:commit_dirs_bytes_max",
                None,
            )),
        );
    }
}

/// A negative budget writes nothing, and none exceeds `COMMIT_DIRS_BYTES_CEILING`.
fn budget_within_ceiling(knob: i64) -> usize {
    usize::try_from(knob).map_or(0, |budget| budget.min(COMMIT_DIRS_BYTES_CEILING))
}

fn changed_dirs_enabled(repo_name: &str, bookmark: Option<(&BookmarkKey, BookmarkKind)>) -> bool {
    bookmark.is_some_and(|(_, kind)| kind.is_public())
        && artillery_http_ext::current_trace_id().is_some()
        && justknobs::eval("scm/artillery:log_commit_dirs", None, Some(repo_name))
}

fn commit_dirs(commit_infos: &[CommitInfo]) -> impl Iterator<Item = (String, String)> + '_ {
    commit_infos.iter().filter_map(|info| {
        let dirs = changed_dirs(&info.changed_files_info)?;
        Some((info.changeset_id.to_string(), dirs))
    })
}

/// Stops as soon as a directory holds '|' or the value can no longer fit.
fn changed_dirs(files: &ChangedFilesInfo) -> Option<String> {
    if files.changed_paths.is_empty()
        || files.changed_paths.len() as u64 != files.changed_files_count
    {
        return None;
    }
    let mut dirs = BTreeSet::new();
    let mut joined_len = 0;
    let mut path_text = String::new();
    for path in &files.changed_paths {
        path_text.clear();
        write!(path_text, "{path}").ok()?;
        let dir = path_text.rsplit_once('/').map_or("", |(dir, _)| dir);
        if dirs.contains(dir) {
            continue;
        }
        if dir.contains('|') {
            return None;
        }
        joined_len += dir.len() + usize::from(!dirs.is_empty());
        if !artillery_http_ext::annotation_value_fits(joined_len) {
            return None;
        }
        dirs.insert(dir.to_owned());
    }
    Some(dirs.into_iter().collect::<Vec<_>>().join("|"))
}

pub async fn log_new_commits(
    ctx: &CoreContext,
    repo: &(impl RepoIdentityRef + BonsaiGlobalrevMappingRef + CommitGraphRef + RepoConfigRef),
    bookmark: Option<(&BookmarkKey, BookmarkKind)>,
    commit_infos: Vec<CommitInfo>,
) {
    let new_commit_logging_destination = repo
        .repo_config()
        .update_logging_config
        .new_commit_logging_destination
        .as_ref();

    // If nothing is going to be logged, we can exit early.
    if new_commit_logging_destination.is_none() {
        return;
    }

    annotate_external_ids(ctx, repo.repo_identity().name(), bookmark, &commit_infos);
    annotate_changed_dirs(ctx, repo.repo_identity().name(), bookmark, &commit_infos);

    let received_timestamp = Utc::now();

    let res = stream::iter(commit_infos)
        .map(Ok)
        .try_for_each_concurrent(100, |commit_info| async move {
            let plain_commit_info =
                PlainCommitInfo::new(ctx, repo, received_timestamp, bookmark, commit_info).await?;
            if let Some(new_commit_logging_destination) = new_commit_logging_destination {
                plain_commit_info
                    .log(ctx, new_commit_logging_destination)
                    .await;
            }
            anyhow::Ok(())
        })
        .await;

    if let Err(err) = res {
        ctx.scuba().clone().log_with_msg(
            "Failed to log new draft commit to scribe",
            Some(err.to_string()),
        );
    }
}

/// Helper function for finding all the newly public commit that should be logged after
/// the bookmark moves to to_cs_id. For public commits we allow them to be logged twice:
/// once when they're actually created, second time when they become public.
pub async fn find_draft_ancestors(
    ctx: &CoreContext,
    repo: &(
         impl RepoIdentityRef
         + RepoConfigRef
         + PhasesRef
         + BonsaiGlobalrevMappingRef
         + CommitGraphRef
         + RepoBlobstoreRef
         + std::marker::Sync
     ),
    to_cs_id: ChangesetId,
) -> Result<Vec<BonsaiChangeset>, Error> {
    ctx.scuba()
        .clone()
        .log_with_msg("Started finding draft ancestors", None);
    let (stats, drafts) = async move {
        let public_frontier: Vec<ChangesetId> = repo
            .commit_graph()
            .ancestors_frontier_with(ctx, vec![to_cs_id], |csid| {
                borrowed!(ctx, repo);
                async move {
                    Ok(repo
                        .phases()
                        .get_public(ctx, vec![csid], false)
                        .await?
                        .contains(&csid))
                }
            })
            .await?
            .into_iter()
            .collect();

        repo.commit_graph()
            .ancestors_difference_stream(ctx, vec![to_cs_id], public_frontier)
            .await?
            .yield_periodically()
            .map(move |res| async move {
                match res {
                    Ok(bcs_id) => Ok(bcs_id.load(ctx, repo.repo_blobstore()).await?),
                    Err(e) => Err(e),
                }
            })
            .buffered(1000)
            .boxed()
            .try_collect::<Vec<_>>()
            .await
    }
    .try_timed()
    .await?;

    ctx.scuba()
        .clone()
        .add_future_stats(&stats)
        .log_with_msg("Found draft ancestors", Some(format!("{}", drafts.len())));
    Ok(drafts)
}

#[cfg(test)]
mod test {
    use std::collections::HashSet;

    use bonsai_globalrev_mapping::BonsaiGlobalrevMapping;
    use bonsai_hg_mapping::BonsaiHgMapping;
    use bookmarks::Bookmarks;
    use commit_graph::CommitGraph;
    use commit_graph::CommitGraphWriter;
    use fbinit::FacebookInit;
    use filestore::FilestoreConfig;
    use maplit::hashset;
    use metaconfig_types::RepoConfig;
    use mononoke_macros::mononoke;
    use phases::Phases;
    use repo_blobstore::RepoBlobstore;
    use repo_derived_data::RepoDerivedData;
    use repo_identity::RepoIdentity;
    use tests_utils::CreateCommitContext;
    use tests_utils::bookmark;
    use tests_utils::drawdag::create_from_dag;

    use super::*;

    #[facet::container]
    #[derive(Clone)]
    struct Repo {
        #[facet]
        repo_identity: RepoIdentity,

        #[facet]
        repo_blobstore: RepoBlobstore,

        #[facet]
        repo_config: RepoConfig,

        #[facet]
        repo_derived_data: RepoDerivedData,

        #[facet]
        bookmarks: dyn Bookmarks,

        #[facet]
        bonsai_hg_mapping: dyn BonsaiHgMapping,

        #[facet]
        bonsai_globalrev_mapping: dyn BonsaiGlobalrevMapping,

        #[facet]
        phases: dyn Phases,

        #[facet]
        commit_graph: CommitGraph,

        #[facet]
        commit_graph_writer: dyn CommitGraphWriter,

        #[facet]
        filestore_config: FilestoreConfig,
    }

    #[mononoke::fbinit_test]
    async fn test_find_draft_ancestors_simple(fb: FacebookInit) -> Result<(), Error> {
        let ctx = CoreContext::test_mock(fb);
        let repo: Repo = test_repo_factory::build_empty(fb).await?;
        let mapping = create_from_dag(
            &ctx,
            &repo,
            r##"
            A-B-C-D
            "##,
        )
        .await?;

        let cs_id = mapping.get("A").unwrap();
        let to_cs_id = mapping.get("D").unwrap();
        bookmark(&ctx, &repo, "book").set_to(*cs_id).await?;
        let drafts = find_draft_ancestors(&ctx, &repo, *to_cs_id).await?;

        let drafts = drafts
            .into_iter()
            .map(|bcs| bcs.get_changeset_id())
            .collect::<HashSet<_>>();

        assert_eq!(
            drafts,
            hashset! {
                *mapping.get("B").unwrap(),
                *mapping.get("C").unwrap(),
                *mapping.get("D").unwrap(),
            }
        );

        bookmark(&ctx, &repo, "book")
            .set_to(*mapping.get("B").unwrap())
            .await?;
        let drafts = find_draft_ancestors(&ctx, &repo, *to_cs_id).await?;

        let drafts = drafts
            .into_iter()
            .map(|bcs| bcs.get_changeset_id())
            .collect::<HashSet<_>>();

        assert_eq!(
            drafts,
            hashset! {
                *mapping.get("C").unwrap(),
                *mapping.get("D").unwrap(),
            }
        );
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn test_find_draft_ancestors_merge(fb: FacebookInit) -> Result<(), Error> {
        let ctx = CoreContext::test_mock(fb);
        let repo: Repo = test_repo_factory::build_empty(fb).await?;
        let mapping = create_from_dag(
            &ctx,
            &repo,
            r"
              B
             /  \
            A    D
             \  /
               C
            ",
        )
        .await?;

        let cs_id = mapping.get("B").unwrap();
        let to_cs_id = mapping.get("D").unwrap();
        bookmark(&ctx, &repo, "book").set_to(*cs_id).await?;
        let drafts = find_draft_ancestors(&ctx, &repo, *to_cs_id).await?;

        let drafts = drafts
            .into_iter()
            .map(|bcs| bcs.get_changeset_id())
            .collect::<HashSet<_>>();

        assert_eq!(
            drafts,
            hashset! {
                *mapping.get("C").unwrap(),
                *mapping.get("D").unwrap(),
            }
        );

        Ok(())
    }

    #[cfg(fbcode_build)]
    mod originating_trace {
        use std::collections::BTreeMap;
        use std::collections::HashMap;
        use std::io::Read;
        use std::io::Write;
        use std::ops::Range;
        use std::os::unix::net::UnixStream;

        use context::SessionContainer;
        use justknobs::test_helpers::JustKnobsInMemory;
        use justknobs::test_helpers::KnobVal;
        use justknobs::test_helpers::with_just_knobs_async;
        use metaconfig_types::LoggingDestination;
        use scribe_ext::Scribe;
        use scuba_ext::MononokeScubaSampleBuilder;
        use serde_json::Value;
        use test_repo_factory::TestRepoFactory;
        use test_trace::ffi;

        use super::*;

        const CATEGORY: &str = "local_land_trace_rows";
        const PARENT_ID: &str = "AAAAAAAAAAB";
        const OTHER_ID: &str = "AAAAAAAAAAC";
        const UNKNOWN: i32 = 0;
        const CONTINUATION: i32 = 1;
        const LINK: i32 = 2;

        fn capture_knob(enabled: bool) -> JustKnobsInMemory {
            JustKnobsInMemory::new(HashMap::from([(
                "scm/artillery:log_land_trace_id".to_owned(),
                KnobVal::Bool(enabled),
            )]))
        }

        fn wire_round_trip(carrier: &str) -> Result<String> {
            let (mut sender, mut receiver) = UnixStream::pair()?;
            sender.write_all(carrier.as_bytes())?;
            drop(sender);
            let mut arrived = String::new();
            receiver.read_to_string(&mut arrived)?;
            Ok(arrived)
        }

        struct Fixture {
            ctx: CoreContext,
            repo: Repo,
            commit: CommitInfo,
            dir: tempfile::TempDir,
        }

        impl Fixture {
            async fn new(fb: FacebookInit) -> Result<Self> {
                let dir = tempfile::tempdir()?;
                let ctx = SessionContainer::new_with_defaults(fb).new_context_with_scribe(
                    MononokeScubaSampleBuilder::with_discard(),
                    Scribe::new_to_file(dir.path().to_owned()),
                );
                let repo: Repo = TestRepoFactory::new(fb)?
                    .with_config_override(|config| {
                        config.update_logging_config.new_commit_logging_destination =
                            Some(LoggingDestination::Scribe {
                                scribe_category: CATEGORY.to_owned(),
                            });
                    })
                    .build()
                    .await?;
                let cs_id = CreateCommitContext::new_root(&ctx, &repo)
                    .add_file("README", "synthetic commit")
                    .commit()
                    .await?;
                let bcs = cs_id.load(&ctx, &repo.repo_blobstore).await?;
                let commit = CommitInfo::new(&bcs, None);
                Ok(Self {
                    ctx,
                    repo,
                    commit,
                    dir,
                })
            }

            async fn assert_rows(
                &self,
                case: &str,
                expected_current: Option<&str>,
                expected_origin: Option<&str>,
            ) -> Result<()> {
                tokio::task::yield_now().await;
                let key = BookmarkKey::new("trunk")?;
                let bookmark = Some((&key, BookmarkKind::Publishing));
                let path = self.dir.path().join(CATEGORY);
                if path.exists() {
                    tokio::fs::remove_file(&path).await?;
                }
                log_new_commits(
                    &self.ctx,
                    &self.repo,
                    bookmark,
                    vec![self.commit.clone(); 3],
                )
                .await;
                let rows = tokio::fs::read_to_string(&path).await?;
                assert_eq!(rows.lines().count(), 3);
                for row in rows.lines() {
                    let row: Value = serde_json::from_str(row)?;
                    assert_eq!(row["is_public"], true);
                    assert_eq!(
                        row["artillery_trace_id"].as_str(),
                        expected_current,
                        "{case}"
                    );
                    assert_eq!(
                        row.get("originating_trace_id"),
                        expected_origin.map(Value::from).as_ref(),
                        "{case}"
                    );
                }
                let plain = PlainCommitInfo::new(
                    &self.ctx,
                    &self.repo,
                    Utc::now(),
                    bookmark,
                    self.commit.clone(),
                )
                .await?;
                let logger = plain.make_logger(&self.ctx);
                assert_eq!(
                    logger.get_artillery_trace_id().map(String::as_str),
                    expected_current,
                    "{case}"
                );
                assert_eq!(
                    logger.get_originating_trace_id().map(String::as_str),
                    expected_origin,
                    "{case}"
                );
                println!(
                    "{case}: rows=3 artillery_trace_id={expected_current:?} originating_trace_id={expected_origin:?} generated entry matches"
                );
                Ok(())
            }
        }

        #[mononoke::fbinit_test]
        async fn originating_trace_id_is_the_immediate_arrival_at_the_commit_writer(
            fb: FacebookInit,
        ) -> Result<()> {
            with_just_knobs_async(
                capture_knob(true),
                Box::pin(async move {
                    ffi::use_local_trace_sink();
                    let fixture = Fixture::new(fb).await?;
                    fixture.assert_rows("no current", None, None).await?;
                    assert!(ffi::accept("not a serialized header").is_null());
                    assert!(ffi::accept(&ffi::make_carrier(1, 0, CONTINUATION)).is_null());
                    fixture
                        .assert_rows("malformed and zero edge", None, None)
                        .await?;

                    let fresh = ffi::fresh_trace();
                    assert!(!fresh.is_null());
                    let fresh_id =
                        artillery_http_ext::current_trace_id().expect("fresh trace is active");
                    fixture.assert_rows("fresh", Some(&fresh_id), None).await?;
                    let link = wire_round_trip(&ffi::make_carrier(1, 2, LINK))?;
                    assert!(
                        ffi::accept(&link).is_null(),
                        "fan-in must not replace a running trace"
                    );
                    fixture.assert_rows("fan-in", Some(&fresh_id), None).await?;
                    drop(fresh);

                    let scs = ffi::accept(&link);
                    assert!(!scs.is_null());
                    let child =
                        artillery_http_ext::current_trace_id().expect("linked trace is active");
                    assert_ne!(child, PARENT_ID);
                    fixture
                        .assert_rows("SCS linked local writer", Some(&child), Some(PARENT_ID))
                        .await?;
                    with_just_knobs_async(
                        capture_knob(false),
                        Box::pin(fixture.assert_rows("capture off", Some(&child), None)),
                    )
                    .await?;
                    fixture
                        .assert_rows("capture restored", Some(&child), Some(PARENT_ID))
                        .await?;
                    let outgoing = ffi::outgoing();
                    assert!(!outgoing.is_empty());
                    {
                        let _pause = ffi::clear_trace();
                        let service = ffi::accept(&wire_round_trip(&outgoing)?);
                        assert!(!service.is_null());
                        fixture
                            .assert_rows(
                                "SCS linked then remote land service",
                                Some(&child),
                                Some(&child),
                            )
                            .await?;
                        drop(service);
                        assert!(artillery_http_ext::current_trace_id().is_none());
                    }
                    fixture
                        .assert_rows("restored SCS", Some(&child), Some(PARENT_ID))
                        .await?;
                    drop(scs);

                    let unknown = ffi::accept(&wire_round_trip(&ffi::make_carrier(2, 3, UNKNOWN))?);
                    assert!(!unknown.is_null());
                    fixture
                        .assert_rows("legacy Unknown", Some(OTHER_ID), Some(OTHER_ID))
                        .await?;
                    drop(unknown);
                    fixture.assert_rows("after requests", None, None).await?;
                    Ok(())
                }),
            )
            .await
        }

        #[mononoke::fbinit_test]
        async fn every_commit_survives_two_logging_calls_in_one_request(
            fb: FacebookInit,
        ) -> Result<()> {
            const KNOB: &str = "scm/artillery:log_commit_dirs";
            ffi::use_local_trace_sink();
            let fixture = Fixture::new(fb).await?;
            let knobs = JustKnobsInMemory::new(HashMap::from([
                (KNOB.to_owned(), KnobVal::Bool(false)),
                (
                    "scm/artillery:log_land_trace_id".to_owned(),
                    KnobVal::Bool(true),
                ),
            ]))
            .with_switch(
                KNOB,
                fixture.repo.repo_identity().name(),
                KnobVal::Bool(true),
            );
            with_just_knobs_async(
                knobs,
                Box::pin(async move {
                    let (ctx, repo) = (&fixture.ctx, &fixture.repo);
                    let mut parent = fixture.commit.changeset_id;
                    let mut commits = Vec::new();
                    for i in 0..8 {
                        parent = CreateCommitContext::new(ctx, repo, vec![parent])
                            .add_file(format!("dir{i}/sub{i}/file.rs").as_str(), "x")
                            .commit()
                            .await?;
                        commits.push(CommitInfo::new(
                            &parent.load(ctx, &repo.repo_blobstore).await?,
                            None,
                        ));
                    }
                    let key = BookmarkKey::new("trunk")?;
                    let bookmark = Some((&key, BookmarkKind::Publishing));
                    // Logs the call ranges in one fresh trace and returns its `commit.dirs.*`
                    // annotations by key. The capture drops Artillery's custom-property prefix.
                    let logged = |budget: Option<i64>, calls: Vec<Range<usize>>| {
                        let knobs = JustKnobsInMemory::new(
                            [
                                Some((KNOB.to_owned(), KnobVal::Bool(true))),
                                Some(("scm/artillery:log_land_trace_id".to_owned(), KnobVal::Bool(true))),
                                budget.map(|bytes| ("scm/artillery:commit_dirs_bytes_max".to_owned(), KnobVal::Int(bytes))),
                            ]
                            .into_iter()
                            .flatten()
                            .collect(),
                        );
                        let commits = &commits;
                        with_just_knobs_async(
                            knobs,
                            Box::pin(async move {
                                let trace = ffi::fresh_trace();
                                let trace_id = artillery_http_ext::current_trace_id()
                                    .expect("fresh trace is active");
                                for range in calls {
                                    log_new_commits(ctx, repo, bookmark, commits[range].to_vec()).await;
                                }
                                drop(trace);
                                ffi::custom_annotations(&trace_id, "commit.dirs.")
                                    .into_iter()
                                    .map(|annotation| (annotation.key, annotation.value))
                                    .collect::<BTreeMap<_, _>>()
                            }),
                        )
                    };
                    let keyed = |range: Range<usize>| -> BTreeMap<String, String> {
                        range
                            .map(|i| (format!("commit.dirs.{}", commits[i].changeset_id), format!("dir{i}/sub{i}")))
                            .collect()
                    };

                    assert_eq!(
                        logged(None, vec![0..3, 2..8]).await,
                        keyed(0..8),
                        "every commit of both calls survives, once, under its own key"
                    );

                    let entry = "commit.dirs.".len() + 64 + "dir0/sub0".len();
                    assert_eq!(
                        logged(Some(3 * entry as i64), vec![0..5, 2..8]).await,
                        keyed(0..5),
                        "each call writes at most its byte budget, in logging order; the second call's first three rewrite their own keys"
                    );
                    assert_eq!(
                        logged(Some(-1), vec![0..4, 4..8]).await,
                        BTreeMap::new(),
                        "a negative budget writes nothing and does not panic"
                    );
                    assert_eq!(logged(Some(0), vec![0..4, 4..8]).await, BTreeMap::new(), "a zero budget writes nothing");
                    Ok(())
                }),
            )
            .await
        }
    }

    #[mononoke::fbinit_test]
    async fn test_commit_info_preserves_changeset_author(fb: FacebookInit) -> Result<(), Error> {
        let ctx = CoreContext::test_mock(fb);
        let repo: Repo = test_repo_factory::build_empty(fb).await?;
        let author = "Test User <test@meta.com>";
        let cs_id = CreateCommitContext::new_root(&ctx, &repo)
            .add_file("README", "init")
            .set_author(author)
            .commit()
            .await?;
        let bcs = cs_id.load(&ctx, &repo.repo_blobstore).await?;

        let commit_info = CommitInfo::new(&bcs, None);
        assert_eq!(commit_info.changeset_author, author);

        let plain_commit_info =
            PlainCommitInfo::new(&ctx, &repo, Utc::now(), None, commit_info).await?;
        assert_eq!(plain_commit_info.author, author);

        Ok(())
    }

    fn changed_files(count: u64, paths: &[&str]) -> ChangedFilesInfo {
        ChangedFilesInfo {
            changed_files_count: count,
            changed_files_size: 0,
            changed_paths: paths
                .iter()
                .map(|p| NonRootMPath::new(p).expect("valid path"))
                .collect(),
        }
    }

    #[mononoke::test]
    fn changed_dirs_from_changed_files() {
        let dirs = |count, paths: &[&str]| changed_dirs(&changed_files(count, paths));
        assert_eq!(
            dirs(
                4,
                &["fbcode/a/x.rs", "fbcode/a/y.rs", "fbcode/b/z.rs", "README"]
            ),
            Some("|fbcode/a|fbcode/b".to_owned()),
            "sorted, each directory once, and an empty name for a file at the root"
        );
        assert_eq!(
            dirs(2, &["README", "LICENSE"]),
            Some(String::new()),
            "root-only is an empty name, unlike a commit with no annotation"
        );
        assert_eq!(
            dirs(1, &["a:b,c/d/x.rs"]),
            Some("a:b,c/d".to_owned()),
            "':' and ',' are kept"
        );
        assert_eq!(
            dirs(1, &["café/ü/x.rs"]),
            Some("café/ü".to_owned()),
            "non-ASCII is kept"
        );
        assert_eq!(
            dirs(2, &["a|b/x.rs", "c/y.rs"]),
            None,
            "'|' separates directories"
        );
        assert_eq!(
            dirs(12_000, &["fbcode/a/x.rs"]),
            None,
            "paths cut at the logging cap give no directories"
        );
        assert_eq!(
            dirs(0, &[]),
            None,
            "no changed files gives no directories, so '' only ever means files at the root"
        );

        let dir = |tail: usize| {
            format!(
                "{}/{}/{}",
                "a".repeat(250),
                "b".repeat(250),
                "c".repeat(tail)
            )
        };
        let (kept, dropped) = (dir(10), dir(11));
        assert_eq!(kept.len(), 512);
        assert_eq!(
            dirs(1, &[format!("{kept}/x.rs").as_str()]),
            Some(kept.clone()),
            "a 512-byte value is kept"
        );
        assert_eq!(
            dirs(1, &[format!("{dropped}/x.rs").as_str()]),
            None,
            "a 513-byte value stops"
        );
    }

    #[mononoke::test]
    fn budgets_stay_within_the_ceiling() {
        assert_eq!(
            budget_within_ceiling(-1),
            0,
            "a negative budget writes nothing"
        );
        assert_eq!(budget_within_ceiling(0), 0);
        assert_eq!(budget_within_ceiling(8_192), 8_192);
        assert_eq!(
            budget_within_ceiling(i64::MAX),
            COMMIT_DIRS_BYTES_CEILING,
            "a huge budget stops at the ceiling"
        );
    }

    #[mononoke::test]
    fn commit_dirs_from_commit_infos() {
        let commit = |n: u8, files: ChangedFilesInfo| CommitInfo {
            changeset_id: ChangesetId::from_bytes([n; 32]).expect("32 bytes is a changeset id"),
            changeset_author: "author".to_owned(),
            bubble_id: None,
            diff_id: None,
            changed_files_info: files,
            external_id: None,
        };
        let commits = vec![
            commit(1, changed_files(2, &["fbcode/a/x.rs", "xplat/y.js"])),
            commit(2, changed_files(0, &[])),
            commit(3, changed_files(1, &["README"])),
        ];
        assert_eq!(
            commit_dirs(&commits).collect::<Vec<_>>(),
            vec![
                (
                    commits[0].changeset_id.to_string(),
                    "fbcode/a|xplat".to_owned()
                ),
                (commits[2].changeset_id.to_string(), String::new()),
            ],
            "in logging order; a commit with no changed files has no entry"
        );
    }

    #[cfg(fbcode_build)]
    #[mononoke::test]
    fn changed_dirs_are_enabled_only_for_traced_public_moves_with_the_switch_on() -> Result<()> {
        use std::collections::HashMap;

        use justknobs::test_helpers::JustKnobsInMemory;
        use justknobs::test_helpers::KnobVal;
        use justknobs::test_helpers::with_just_knobs;
        use test_trace::ffi;

        const KNOB: &str = "scm/artillery:log_commit_dirs";
        let master = BookmarkKey::new("master")?;
        let public = Some((&master, BookmarkKind::Publishing));
        let enabled = |on, repo: &str, bookmark| {
            let knobs =
                JustKnobsInMemory::new(HashMap::from([(KNOB.to_owned(), KnobVal::Bool(false))]))
                    .with_switch(KNOB, "fbsource", KnobVal::Bool(on));
            with_just_knobs(knobs, || changed_dirs_enabled(repo, bookmark))
        };

        assert!(!enabled(true, "fbsource", public), "untraced");

        ffi::use_local_trace_sink();
        let _trace = ffi::fresh_trace();
        assert!(!enabled(false, "fbsource", public), "switch off");
        assert!(
            !enabled(true, "www", public),
            "another repository falls to the false default"
        );
        assert!(!enabled(true, "fbsource", None), "no bookmark move");
        assert!(
            !enabled(true, "fbsource", Some((&master, BookmarkKind::Scratch))),
            "scratch"
        );
        assert!(
            enabled(
                true,
                "fbsource",
                Some((&master, BookmarkKind::PullDefaultPublishing))
            ),
            "a pull-default publishing move is public"
        );
        assert!(enabled(true, "fbsource", public));
        Ok(())
    }
}
