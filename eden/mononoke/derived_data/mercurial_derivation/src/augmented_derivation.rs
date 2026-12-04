/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::collections::HashMap;
use std::collections::HashSet;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use acl_manifest::RootAclManifestId;
use anyhow::Context;
use anyhow::Result;
use blobstore::KeyedBlobstore;
use blobstore::LoadableError;
use blobstore::StoreLoadable;
use context::CoreContext;
use derived_data::prefetch_content_metadata;
use derived_data_manager::DerivationContext;
use futures::FutureExt;
use futures::StreamExt;
use futures::TryFutureExt;
use futures::TryStreamExt;
use futures::future;
use futures::stream;
use futures_retry::retry;
use manifest::Diff;
use manifest::ManifestOps;
use mercurial_types::HgAugmentedManifestId;
use mercurial_types::HgChangesetId;
use mercurial_types::HgManifestId;
use mercurial_types::HgNodeHash;
use mercurial_types::NULL_HASH;
use mercurial_types::hgmanifest_retirement::HgManifestRetirementStage;
use mononoke_types::BonsaiChangeset;
use mononoke_types::ChangesetId;
use mononoke_types::typed_hash::AclManifestId;
use restricted_paths_common::ManifestIdStoreWriteCallsite;
use restricted_paths_common::maybe_propagate_manifest_id_store_write_error;
use stats::prelude::*;
use thiserror::Error;
use tracing::warn;

use crate::access_labels;
use crate::derive_hg_augmented_manifest::CommitTrees;
use crate::derive_hg_augmented_manifest::OwnRecordError;
use crate::derive_hg_augmented_manifest::compute_hg_node_id;
use crate::derive_hg_augmented_manifest::find_restricted_path_entries;
use crate::derive_hg_augmented_manifest::is_corrupt;
use crate::derive_hg_augmented_manifest::is_missing;
use crate::derive_hg_augmented_manifest::is_undecodable;
use crate::derive_hg_augmented_manifest::normalize_acl_root;
use crate::derive_hg_augmented_manifest::own_record_error;
use crate::derive_hg_augmented_manifest::store_restricted_path_entries;
use crate::mapping::RootHgAugmentedManifestId;

define_stats! {
    prefix = "mononoke.derived_data.hg_augmented_manifests";
    // Keyed by repo and by `Count::name`.
    stored_root: dynamic_timeseries("{}.{}", (repo: String, counter: &'static str); Rate, Sum),
}

/// A commit's mapped Hg changeset and its root tree.
#[derive(Clone, Copy)]
struct MappedHgRoot {
    hg_cs_id: HgChangesetId,
    manifest_id: HgManifestId,
}

async fn lookup_mapped_hg_roots(
    ctx: &CoreContext,
    derivation_ctx: &DerivationContext,
    csids: Vec<ChangesetId>,
) -> Result<HashMap<ChangesetId, MappedHgRoot>> {
    if csids.is_empty() {
        return Ok(HashMap::new());
    }

    let mappings = derivation_ctx
        .bonsai_hg_mapping()?
        .get(ctx, csids.into())
        .await?;
    let blobstore = Arc::clone(derivation_ctx.blobstore());

    stream::iter(mappings)
        .map(|entry| {
            let blobstore = Arc::clone(&blobstore);
            async move {
                let manifest_id = entry
                    .hg_cs_id
                    .load(ctx, &blobstore)
                    .await
                    .with_context(|| {
                        format!(
                            "failed loading mapped HgChangeset {} for {}",
                            entry.hg_cs_id, entry.bcs_id,
                        )
                    })?
                    .manifestid();
                let root = MappedHgRoot {
                    hg_cs_id: entry.hg_cs_id,
                    manifest_id,
                };
                Ok((entry.bcs_id, root))
            }
        })
        .buffer_unordered(100)
        .try_collect()
        .await
}

pub(crate) async fn lookup_mapped_root_hg_manifest_id(
    ctx: &CoreContext,
    derivation_ctx: &DerivationContext,
    csid: ChangesetId,
) -> Result<Option<HgManifestId>> {
    Ok(lookup_mapped_hg_roots(ctx, derivation_ctx, vec![csid])
        .await?
        .remove(&csid)
        .map(|root| root.manifest_id))
}

/// Builds a commit's augmented manifest from its mapped Hg manifest, reading
/// its trees as `trees` says, for `mononoke_admin derived-data
/// verify-aug-direct`. Its reads carry no access label, so the Hg manifest
/// read check still reports them.
pub(crate) async fn derive_from_mapped_hg_manifest(
    ctx: &CoreContext,
    derivation_ctx: &DerivationContext,
    bonsai: &BonsaiChangeset,
    hg_manifest_id: HgManifestId,
    aug_parents: Vec<HgAugmentedManifestId>,
    trees: CommitTrees,
) -> Result<HgAugmentedManifestId> {
    let acl_root_overlay = async {
        let acl_root = derivation_ctx
            .fetch_dependency::<RootAclManifestId>(ctx, bonsai.get_changeset_id())
            .await?;
        normalize_acl_root(&acl_root)
    };
    derive_from_hg_manifest(
        ctx,
        derivation_ctx,
        bonsai,
        hg_manifest_id,
        aug_parents,
        acl_root_overlay,
        trees,
    )
    .await
}

async fn derive_from_hg_manifest(
    ctx: &CoreContext,
    derivation_ctx: &DerivationContext,
    bonsai: &BonsaiChangeset,
    hg_manifest_id: HgManifestId,
    aug_parents: Vec<HgAugmentedManifestId>,
    acl_root_overlay: impl Future<Output = Result<Option<AclManifestId>>>,
    trees: CommitTrees,
) -> Result<HgAugmentedManifestId> {
    let blobstore = derivation_ctx.blobstore();
    let content_ids = bonsai
        .file_changes()
        .filter_map(|(_path, change)| change.simplify().map(|change| change.content_id()))
        .collect::<HashSet<_>>();
    let (content_metadata, acl_root_overlay) = future::try_join(
        prefetch_content_metadata(ctx, blobstore, content_ids).map_err(own_record_error),
        acl_root_overlay,
    )
    .await?;

    crate::derive_hg_augmented_manifest::derive_root_from_hg_manifest_and_parents(
        ctx,
        blobstore,
        hg_manifest_id,
        aug_parents,
        &content_metadata,
        &derivation_ctx.restricted_paths(),
        acl_root_overlay,
        trees,
    )
    .await
}

/// Why a stored record that decodes is not the commit's tree.
#[derive(Debug, Error)]
enum Rejection {
    #[error("its entries and parents hash to {recomputed}")]
    HgId { recomputed: HgNodeHash },
    #[error("it points to ACL manifest {stored:?}, not the commit's {expected:?}")]
    Acl {
        stored: Option<AclManifestId>,
        expected: Option<AclManifestId>,
    },
}

impl Rejection {
    fn check(&self) -> Check {
        match self {
            Self::HgId { .. } => Check::HgId,
            Self::Acl { .. } => Check::Acl,
        }
    }
}

/// Which tree a stored root record is.
#[derive(Debug)]
enum StoredTree {
    /// Its entries and parents hash to the root tree id.
    Content,
    /// Tree upload stores a client's root under the client's id, which for
    /// mirror uploads and converted flat manifests is not the hash of its
    /// content. Such a record is correct, as the client's Hg manifest is: its
    /// entries and parents hash to its stored content id.
    ClientId,
    Rejected(Rejection),
    /// Not known, because the record did not decode, or one of its own shards
    /// is missing, does not decode or could not be read.
    Unchecked,
}

/// What stopped a stored record from being checked in full.
#[derive(Debug, Error)]
enum Problem {
    /// Records it adds over its first parent, records of that parent, or a
    /// shard of its own record are missing, as a failed tree upload can leave
    /// them. Building from Hg stores its own; a parent's missing record fails
    /// the build. A missing shard of its own leaves its Hg id unchecked, so
    /// that root is repaired and stays alarmed: as unverified once repaired,
    /// as incomplete too if the repair cannot be done.
    #[error("records are missing: {0:#}")]
    MissingRecords(anyhow::Error),
    /// It, or a directory record below it or its first parent, does not
    /// decode or holds another tree's record. A shard that does not decode
    /// counts as `Unverified`.
    #[error("a record does not decode: {0:#}")]
    Corrupt(anyhow::Error),
    /// Checking failed for another reason, such as a storage error.
    #[error("checking failed: {0:#}")]
    Unverified(anyhow::Error),
}

impl Problem {
    fn from_error(err: anyhow::Error) -> Self {
        if is_missing(&err) {
            Self::MissingRecords(err)
        } else if is_corrupt(&err) {
            Self::Corrupt(err)
        } else {
            Self::Unverified(err)
        }
    }
}

/// What is stored under a mapped commit's root tree id.
#[derive(Debug)]
enum StoredRoot {
    Missing,
    /// Reading the root key failed, so whether a record is stored is unknown.
    ReadFailed(anyhow::Error),
    Found {
        tree: StoredTree,
        problem: Option<Problem>,
    },
}

/// What derivation does with what is stored.
#[derive(Debug, PartialEq, Eq)]
enum Next {
    /// Map the stored record.
    Map,
    /// Build from Hg to store the records the stored root lacks, then map the
    /// stored record, unless the repair failed.
    Repair,
    /// Build from Hg, as nothing is known to be stored.
    BuildFromHg,
}

/// Why a stored record is counted in `stored_root_rejected`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Check {
    HgId,
    Acl,
    Corrupt,
    Unverified,
    Incomplete,
}

/// How a repair from Hg ended.
#[derive(Debug)]
enum Repair {
    Done,
    /// A record of the commit's own is missing or does not decode, which a
    /// retry would not fix, so the stored root is mapped without it.
    Unrepairable(Problem),
    /// A storage error, or a parent's record, shard or Hg tree that is
    /// missing or does not decode, fails derivation.
    Failed(anyhow::Error),
}

impl Repair {
    fn from_result<T>(result: Result<T>) -> Self {
        match result {
            Ok(_) => Self::Done,
            Err(err) => match err.downcast_ref::<OwnRecordError>() {
                Some(OwnRecordError::Missing) => Self::Unrepairable(Problem::MissingRecords(err)),
                Some(OwnRecordError::Corrupt) => Self::Unrepairable(Problem::Corrupt(err)),
                None => Self::Failed(err),
            },
        }
    }
}

/// The counters derivation adds to.
#[derive(Debug, PartialEq, Eq)]
enum Count {
    SuppliedId,
    Incomplete,
    RepairFailed,
    RestrictedUnrecorded,
    Rejected(Check),
}

impl Count {
    /// The counter's name, under
    /// `mononoke.derived_data.hg_augmented_manifests.<repo>`.
    fn name(&self) -> &'static str {
        match self {
            Self::SuppliedId => "stored_root_supplied_id",
            Self::Incomplete => "stored_root_incomplete",
            Self::RepairFailed => "stored_root_repair_failed",
            Self::RestrictedUnrecorded => "stored_root_restricted_unrecorded",
            Self::Rejected(Check::HgId) => "stored_root_rejected.hg_id",
            Self::Rejected(Check::Acl) => "stored_root_rejected.acl",
            Self::Rejected(Check::Corrupt) => "stored_root_rejected.corrupt",
            Self::Rejected(Check::Unverified) => "stored_root_rejected.unverified",
            Self::Rejected(Check::Incomplete) => "stored_root_rejected.incomplete",
        }
    }
}

impl StoredRoot {
    /// What derivation does with this result, and what it counts first.
    fn plan(&self) -> (Next, Vec<Count>) {
        let (tree, problem) = match self {
            Self::Missing | Self::ReadFailed(_) => return (Next::BuildFromHg, vec![]),
            Self::Found { tree, problem } => (tree, problem),
        };
        let tree_count = match tree {
            StoredTree::Content | StoredTree::Unchecked => None,
            StoredTree::ClientId => problem.is_none().then_some(Count::SuppliedId),
            StoredTree::Rejected(rejection) => Some(Count::Rejected(rejection.check())),
        };
        // A rejected root is not repaired: the build would put its own root
        // under the key, which the caches keep while storage keeps this one.
        // An unchecked root with missing or unreadable records is repaired, as
        // it may be the commit's own tree, and stays alarmed after the repair.
        let rejected = matches!(tree, StoredTree::Rejected(_));
        let (next, problem_count) = match problem {
            None => (Next::Map, None),
            Some(Problem::MissingRecords(_)) if rejected => {
                (Next::Map, Some(Count::Rejected(Check::Incomplete)))
            }
            Some(Problem::MissingRecords(_)) => (Next::Repair, Some(Count::Incomplete)),
            Some(Problem::Corrupt(_)) => (Next::Map, Some(Count::Rejected(Check::Corrupt))),
            Some(Problem::Unverified(_)) if rejected => {
                (Next::Map, Some(Count::Rejected(Check::Unverified)))
            }
            // Counted after the repair, beside what it leaves.
            Some(Problem::Unverified(_)) => (Next::Repair, None),
        };
        (next, tree_count.into_iter().chain(problem_count).collect())
    }

    /// What derivation counts after a repair that did not fail, beside the
    /// plan's counts, given the check of the stored root that follows it. A
    /// record the repair cannot rebuild leaves the root incomplete. A root
    /// whose Hg id could not be checked, or whose check failed twice, stays
    /// unverified, as the repair cannot overwrite what storage holds. The
    /// repair puts every record it builds, which the cache layers keep even
    /// where storage keeps an older one, so the check after it finds only what
    /// the repair did not write, such as a directory a merge reuses from its
    /// second parent.
    fn counts_after_repair(&self, repair: &Repair, checked: &StoredRoot) -> Vec<Count> {
        let Self::Found { tree, problem } = self else {
            return vec![];
        };
        let unrepairable = matches!(repair, Repair::Unrepairable(_)).then_some(Check::Incomplete);
        let unverified = (matches!(tree, StoredTree::Unchecked)
            || matches!(problem, Some(Problem::Unverified(_))))
        .then_some(Check::Unverified);
        let left = match checked {
            Self::Missing | Self::ReadFailed(_) => Some(Check::Unverified),
            Self::Found { problem, .. } => problem.as_ref().map(|problem| match problem {
                Problem::MissingRecords(_) => Check::Incomplete,
                Problem::Corrupt(_) => Check::Corrupt,
                Problem::Unverified(_) => Check::Unverified,
            }),
        }
        .filter(|check| Some(*check) != unrepairable && Some(*check) != unverified);
        [unrepairable, unverified, left]
            .into_iter()
            .flatten()
            .map(Count::Rejected)
            .collect()
    }

    /// What derivation counts after building from Hg succeeded. A root whose
    /// read failed may hold another record than the one the build put in the
    /// caches, so it is alarmed; a failed build fails derivation and is
    /// retried, so it is not counted.
    fn build_counts(&self) -> Vec<Count> {
        match self {
            Self::ReadFailed(_) => vec![Count::Rejected(Check::Unverified)],
            Self::Missing | Self::Found { .. } => vec![],
        }
    }

    /// Whether the check hit an error that reading again may not hit. A
    /// record that does not decode would not decode again.
    fn hit_read_error(&self) -> bool {
        match self {
            Self::ReadFailed(_) => true,
            Self::Found {
                problem: Some(Problem::Unverified(err)),
                ..
            } => !is_undecodable(err),
            Self::Missing | Self::Found { .. } => false,
        }
    }

    fn log(&self, csid: ChangesetId, root: HgAugmentedManifestId, next: &Next) {
        match self {
            Self::Found { tree, problem } => {
                if let StoredTree::Rejected(rejection) = tree {
                    warn!(
                        "Mapping {csid} to the record stored under root tree {root}, although {rejection}, because storage does not overwrite it"
                    );
                }
                if let Some(problem) = problem {
                    match next {
                        Next::Repair => warn!(
                            "Repairing the record stored under root tree {root} of {csid} by building from Hg, because {problem}"
                        ),
                        Next::Map | Next::BuildFromHg => warn!(
                            "The record stored under root tree {root} of {csid} is mapped, but {problem}"
                        ),
                    }
                }
            }
            Self::ReadFailed(err) => warn!(
                "Building the augmented manifest of {csid} from its Hg manifest, because reading root tree {root} failed: {err:#}"
            ),
            Self::Missing => {}
        }
    }
}

fn add_counts(repo: &str, counts: &[Count]) {
    for count in counts {
        STATS::stored_root.add_value(1, (repo.to_string(), count.name()));
    }
}

/// Checks the record stored under `root`: that it points to the commit's ACL
/// manifest, that it is the tree `root` names, by hashing its entries and
/// parents as Hg does, and that every directory record it adds over `p1`
/// exists.
async fn check_stored_root(
    ctx: &CoreContext,
    blobstore: &Arc<dyn KeyedBlobstore>,
    root: HgAugmentedManifestId,
    p1: Option<HgAugmentedManifestId>,
    acl_root_overlay: Option<AclManifestId>,
) -> StoredRoot {
    let manifest = match root.load(ctx, blobstore).await {
        Ok(envelope) => envelope.augmented_manifest,
        Err(LoadableError::Missing(_)) => return StoredRoot::Missing,
        Err(LoadableError::Error(err)) if is_corrupt(&err) => {
            return StoredRoot::Found {
                tree: StoredTree::Unchecked,
                problem: Some(Problem::Corrupt(err)),
            };
        }
        Err(LoadableError::Error(err)) => return StoredRoot::ReadFailed(err),
    };

    let computed_node_id = manifest.computed_node_id;
    let tree = if manifest.acl_manifest_directory_id != acl_root_overlay {
        StoredTree::Rejected(Rejection::Acl {
            stored: manifest.acl_manifest_directory_id,
            expected: acl_root_overlay,
        })
    } else if root.into_nodehash() == NULL_HASH {
        // An uploaded commit with no files has the null root, Hg's id for the
        // empty tree, which is not the hash of its entries. Derivation stores
        // that record from the synthetic null manifest.
        StoredTree::Content
    } else {
        let hg_parents = manifest.hg_parents();
        match compute_hg_node_id(manifest.subentries, ctx, blobstore, &hg_parents).await {
            Ok(id) if id == root.into_nodehash() => StoredTree::Content,
            Ok(id) if id == computed_node_id => StoredTree::ClientId,
            Ok(recomputed) => StoredTree::Rejected(Rejection::HgId { recomputed }),
            Err(err) => {
                return StoredRoot::Found {
                    tree: StoredTree::Unchecked,
                    problem: Some(Problem::from_error(err)),
                };
            }
        }
    };

    // Loading every directory that is new over the first parent proves that
    // its record exists. Directories the first parent shares were stored with
    // the parent.
    let store = Arc::clone(blobstore);
    let new_directories = match p1 {
        Some(p1) => p1.filtered_diff(
            ctx.clone(),
            store.clone(),
            root,
            store,
            |_| None::<()>,
            |diff| !matches!(diff, Diff::Removed(..)),
            HashMap::new(),
        ),
        None => root
            .list_all_entries(ctx.clone(), store)
            .map_ok(|_| ())
            .boxed(),
    };
    let problem = new_directories
        .try_for_each(|()| future::ok(()))
        .await
        .err()
        .map(Problem::from_error);
    StoredRoot::Found { tree, problem }
}

/// Runs `check_once` once more when it hits a read error, and returns the
/// last result.
async fn check_with_retry<Fut>(mut check_once: impl FnMut() -> Fut + Send) -> StoredRoot
where
    Fut: Future<Output = StoredRoot>,
{
    let attempt = move |_| {
        check_once().map(|stored| {
            if stored.hit_read_error() {
                Err(stored)
            } else {
                Ok(stored)
            }
        })
    };
    match retry(attempt, Duration::ZERO).max_attempts(2).await {
        Ok((stored, _)) | Err(stored) => stored,
    }
}

/// A commit with a Bonsai-to-Hg mapping must get the tree its Hg changeset
/// names, because an uploaded Hg changeset can differ from the one Mononoke
/// would derive, and the root a commit maps to is permanent. Whenever a
/// record is stored under that tree's id, the commit maps to it, even one that
/// fails a check: storage never overwrites the key, and failing derivation
/// would stall the warm bookmark cache and the derived data pipeline for the
/// whole repo. Such records are counted in `stored_root_rejected` and logged,
/// to be repaired by hand. Derivation builds from Hg to repair directory
/// records a root lacks, or when no record can be read, and fails on a storage
/// error during that build or while storing what it built, so that it is
/// retried, or on a parent's record that is missing or does not decode, until
/// it is repaired by hand. After a repair it checks the stored root again, and
/// counts what the repair left missing. That build also puts the root,
/// which the cache layers keep even though storage keeps the old record, so an
/// alarmed record that derivation repaired, like any record repaired by hand,
/// needs its cache entries invalidated.
async fn derive_from_mapped_hg_root(
    ctx: &CoreContext,
    derivation_ctx: &DerivationContext,
    bonsai: &BonsaiChangeset,
    mapped: MappedHgRoot,
    aug_parents: Vec<HgAugmentedManifestId>,
) -> Result<HgAugmentedManifestId> {
    let csid = bonsai.get_changeset_id();
    let repo = derivation_ctx.repo_name();
    let blobstore = derivation_ctx.blobstore();
    let acl_root = derivation_ctx
        .fetch_dependency::<RootAclManifestId>(ctx, csid)
        .await?;
    let acl_root_overlay = normalize_acl_root(&acl_root)?;
    let root = HgAugmentedManifestId::from(mapped.manifest_id);
    let p1 = aug_parents.first().copied();
    let hg_ctx = ctx.with_access_label(access_labels::AUGMENTED_DERIVATION_FROM_HG);
    // Derivation records the restricted roots of the envelopes it stores, and
    // a stored root's were stored outside derivation. When a record of the
    // stored root is missing or does not decode, they are found in the mapped
    // Hg manifest instead, as a directory's augmented id is its Hg id; when
    // neither can be read, they are counted and not recorded, as failing on a
    // stored root's record would stall the repo. A failed write, or a storage
    // error, is returned when its JustKnob says so, as for the other writers.
    let restricted_paths = derivation_ctx.restricted_paths();
    let track_restricted_paths = || async {
        let err =
            match find_restricted_path_entries(ctx, &restricted_paths, root, Arc::clone(blobstore))
                .await
            {
                Ok(entries) => {
                    return store_restricted_path_entries(
                        ctx,
                        &restricted_paths,
                        mapped.hg_cs_id,
                        &entries,
                    )
                    .await;
                }
                Err(err) => err,
            };
        let err = match Problem::from_error(own_record_error(err)) {
            Problem::Unverified(err) => {
                warn!(
                    "Could not find the restricted directories of root tree {root} of {csid}: {err:#}"
                );
                maybe_propagate_manifest_id_store_write_error(
                    err,
                    ManifestIdStoreWriteCallsite::TrackAllRestrictedPaths,
                )?;
                add_counts(repo, &[Count::RestrictedUnrecorded]);
                return Ok(());
            }
            Problem::MissingRecords(err) | Problem::Corrupt(err) => err,
        };
        match find_restricted_path_entries(
            &hg_ctx,
            &restricted_paths,
            mapped.manifest_id,
            Arc::clone(blobstore),
        )
        .await
        {
            Ok(entries) => {
                store_restricted_path_entries(ctx, &restricted_paths, mapped.hg_cs_id, &entries)
                    .await
            }
            Err(hg_err) => {
                warn!(
                    "Not recording the restricted directories of root tree {root} of {csid}: its augmented record cannot be read ({err:#}), nor its Hg manifest ({hg_err:#})"
                );
                if let Problem::Unverified(hg_err) = Problem::from_error(hg_err) {
                    maybe_propagate_manifest_id_store_write_error(
                        hg_err,
                        ManifestIdStoreWriteCallsite::TrackAllRestrictedPaths,
                    )?;
                }
                add_counts(repo, &[Count::RestrictedUnrecorded]);
                Ok(())
            }
        }
    };

    let check_once = || check_stored_root(ctx, blobstore, root, p1, acl_root_overlay);
    // A check that hits a read error runs once more: before the repair or the
    // build from Hg, which put what they build in the caches and so hide what
    // storage holds from any later check, and after the repair, so that one
    // read error does not count a repaired root as unverified.
    let check = || check_with_retry(check_once);
    let stored = check().await;
    let (next, counts) = stored.plan();
    // A repair can fail derivation, which is retried, so its counts wait for
    // its outcome.
    if next != Next::Repair {
        add_counts(repo, &counts);
    }
    stored.log(csid, root, &next);

    let derive_from_hg = || async {
        // While a repo writes Hg trees they are all stored, so they are read
        // first.
        let trees = if HgManifestRetirementStage::for_repo(repo)?.writes_hg_manifests() {
            CommitTrees::PreferHg
        } else {
            CommitTrees::PreferAugmented
        };
        derive_from_hg_manifest(
            &hg_ctx,
            derivation_ctx,
            bonsai,
            mapped.manifest_id,
            aug_parents,
            future::ok(acl_root_overlay),
            trees,
        )
        .await
    };
    match next {
        Next::Map => {}
        Next::BuildFromHg => {
            let built = derive_from_hg().await.with_context(|| match &stored {
                StoredRoot::ReadFailed(err) => format!(
                    "cannot derive the augmented manifest of {csid}: reading root tree {root} failed ({err:#}), and building from Hg failed"
                ),
                _ => format!(
                    "cannot derive the augmented manifest of {csid}: no augmented manifest is stored under root tree {root}, and building from Hg failed"
                ),
            })?;
            add_counts(repo, &stored.build_counts());
            return Ok(built);
        }
        Next::Repair => {
            // A storage error fails derivation, so that it is retried, as
            // other derived data types do, and so does a parent's record that
            // is missing or does not decode, until it is repaired by hand. A
            // record of the commit's own that the repair cannot rebuild stays
            // missing, and the stored root is mapped without it. When several
            // errors happen in one repair, the first to finish decides. The
            // repaired records are stored before the commit is mapped, so a
            // write that fails in a batch's write cache fails the repair too;
            // writes of earlier commits in the batch are stored first, so
            // their failure is not counted as this repair's.
            derivation_ctx.flush(ctx).await?;
            let repair = match Repair::from_result(derive_from_hg().await) {
                Repair::Failed(err) => Err(err),
                repair => derivation_ctx
                    .flush(ctx)
                    .await
                    .context("storing the repaired records failed")
                    .map(|()| repair),
            };
            let repair = match repair {
                Ok(repair) => repair,
                Err(err) => {
                    add_counts(repo, &[Count::RepairFailed]);
                    return Err(err.context(format!(
                        "cannot derive the augmented manifest of {csid}: repairing the records root tree {root} lacks failed"
                    )));
                }
            };
            if let Repair::Unrepairable(problem) = &repair {
                warn!(
                    "Mapping {csid} to the record stored under root tree {root} after a repair that could not rebuild a record of its own: {problem}"
                );
            }
            let checked = check().await;
            if let StoredRoot::Found {
                problem: Some(problem),
                ..
            } = &checked
            {
                warn!(
                    "Mapping {csid} to the record stored under root tree {root}, but after the repair {problem}"
                );
            }
            add_counts(repo, &counts);
            add_counts(repo, &stored.counts_after_repair(&repair, &checked));
        }
    }
    track_restricted_paths().await?;
    Ok(root)
}

async fn derive_direct(
    ctx: &CoreContext,
    derivation_ctx: &DerivationContext,
    bonsai: &BonsaiChangeset,
    aug_parents: Vec<HgAugmentedManifestId>,
) -> Result<HgAugmentedManifestId> {
    let blobstore = derivation_ctx.blobstore();
    let csid = bonsai.get_changeset_id();

    let acl_root = derivation_ctx
        .fetch_dependency::<RootAclManifestId>(ctx, csid)
        .await?;

    let acl_root_overlay = crate::derive_hg_augmented_manifest::normalize_acl_root(&acl_root)?;

    crate::derive_hg_augmented_manifest::derive_augmented_manifest_from_bonsai_changeset(
        ctx,
        blobstore,
        bonsai,
        aug_parents,
        &derivation_ctx.restricted_paths(),
        acl_root_overlay,
    )
    .await
}

pub(crate) async fn derive_single_root(
    ctx: &CoreContext,
    derivation_ctx: &DerivationContext,
    bonsai: BonsaiChangeset,
    parents: Vec<RootHgAugmentedManifestId>,
) -> Result<RootHgAugmentedManifestId> {
    let csid = bonsai.get_changeset_id();
    let aug_parents = parents
        .iter()
        .map(RootHgAugmentedManifestId::hg_augmented_manifest_id)
        .collect();
    let mapped = lookup_mapped_hg_roots(ctx, derivation_ctx, vec![csid])
        .await?
        .remove(&csid);
    let root = if let Some(mapped) = mapped {
        derive_from_mapped_hg_root(ctx, derivation_ctx, &bonsai, mapped, aug_parents).await?
    } else {
        derive_direct(ctx, derivation_ctx, &bonsai, aug_parents).await?
    };
    Ok(RootHgAugmentedManifestId::new(root))
}

pub(crate) async fn derive_batch_roots(
    ctx: &CoreContext,
    derivation_ctx: &DerivationContext,
    bonsais: Vec<BonsaiChangeset>,
) -> Result<HashMap<ChangesetId, RootHgAugmentedManifestId>> {
    let mut res: HashMap<ChangesetId, RootHgAugmentedManifestId> = HashMap::new();
    let mapped_hg_roots = lookup_mapped_hg_roots(
        ctx,
        derivation_ctx,
        bonsais
            .iter()
            .map(BonsaiChangeset::get_changeset_id)
            .collect(),
    )
    .await?;
    for bonsai in &bonsais {
        let csid = bonsai.get_changeset_id();
        let aug_parents: Vec<_> = derivation_ctx
            .fetch_unknown_parents::<RootHgAugmentedManifestId>(ctx, Some(&res), bonsai)
            .await?
            .iter()
            .map(RootHgAugmentedManifestId::hg_augmented_manifest_id)
            .collect();
        let root = if let Some(mapped) = mapped_hg_roots.get(&csid).copied() {
            derive_from_mapped_hg_root(ctx, derivation_ctx, bonsai, mapped, aug_parents).await?
        } else {
            derive_direct(ctx, derivation_ctx, bonsai, aug_parents).await?
        };
        res.insert(csid, RootHgAugmentedManifestId::new(root));
    }
    Ok(res)
}

#[cfg(test)]
mod test {
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;

    use anyhow::anyhow;
    use blobstore::BlobstoreBytes;
    use blobstore::Storable;
    use bonsai_hg_mapping::BonsaiHgMapping;
    use bonsai_hg_mapping::BonsaiHgMappingRef;
    use bookmarks::Bookmarks;
    use bytes::Bytes;
    use commit_graph::CommitGraph;
    use commit_graph::CommitGraphWriter;
    use fbinit::FacebookInit;
    use filestore::FilestoreConfig;
    use manifest::Entry;
    use mercurial_types::sharded_augmented_manifest::ShardedHgAugmentedManifest;
    use mononoke_macros::mononoke;
    use mononoke_types::MPath;
    use mononoke_types::hash::Blake2;
    use repo_blobstore::RepoBlobstore;
    use repo_derived_data::RepoDerivedData;
    use repo_derived_data::RepoDerivedDataRef;
    use repo_identity::RepoIdentity;
    use tests_utils::CreateCommitContext;

    use super::*;

    #[derive(Clone)]
    #[facet::container]
    struct TestRepo {
        #[facet]
        bonsai_hg_mapping: dyn BonsaiHgMapping,
        #[facet]
        bookmarks: dyn Bookmarks,
        #[facet]
        repo_blobstore: RepoBlobstore,
        #[facet]
        repo_derived_data: RepoDerivedData,
        #[facet]
        filestore_config: FilestoreConfig,
        #[facet]
        commit_graph: CommitGraph,
        #[facet]
        commit_graph_writer: dyn CommitGraphWriter,
        #[facet]
        repo_identity: RepoIdentity,
    }

    /// A child commit's augmented root, stored under its root tree id the way
    /// tree upload stores it, and its parent's.
    struct StoredChildRoot {
        ctx: CoreContext,
        blobstore: Arc<dyn KeyedBlobstore>,
        parent_root: HgAugmentedManifestId,
        root: HgAugmentedManifestId,
    }

    impl StoredChildRoot {
        async fn new(fb: FacebookInit) -> Result<Self> {
            let ctx = CoreContext::test_mock(fb);
            let repo: TestRepo = test_repo_factory::build_empty(fb).await?;
            let parent = CreateCommitContext::new_root(&ctx, &repo)
                .add_file("dir/a", "a")
                .commit()
                .await?;
            let child = CreateCommitContext::new(&ctx, &repo, vec![parent])
                .add_file("dir/b", "b")
                .add_file("c", "c")
                .commit()
                .await?;
            fixtures::store_hg_changesets_as_uploaded(&ctx, &repo, vec![parent, child]).await?;
            let manager = repo.repo_derived_data().manager();
            manager
                .derive_exactly_batch::<RootAclManifestId>(&ctx, vec![parent, child], None)
                .await?;
            manager
                .derive_exactly_batch::<RootHgAugmentedManifestId>(&ctx, vec![parent], None)
                .await?;
            let parent_root = manager
                .fetch_derived::<RootHgAugmentedManifestId>(&ctx, parent, None)
                .await?
                .context("missing parent augmented manifest")?
                .hg_augmented_manifest_id();
            let derivation_ctx = manager.derivation_context(None);
            let blobstore = Arc::clone(derivation_ctx.blobstore());
            let hg_root = repo
                .bonsai_hg_mapping()
                .get_hg_from_bonsai(&ctx, child)
                .await?
                .context("missing child Hg changeset")?
                .load(&ctx, &blobstore)
                .await?
                .manifestid();
            let root = crate::derive_hg_augmented_manifest::derive_from_hg_manifest_and_parents(
                &ctx,
                &blobstore,
                hg_root,
                vec![parent_root],
                &Default::default(),
                &derivation_ctx.restricted_paths(),
                None,
            )
            .await?;
            assert_eq!(root, HgAugmentedManifestId::from(hg_root));
            Ok(Self {
                ctx,
                blobstore,
                parent_root,
                root,
            })
        }

        async fn check(&self, acl: Option<AclManifestId>) -> StoredRoot {
            check_stored_root(
                &self.ctx,
                &self.blobstore,
                self.root,
                Some(self.parent_root),
                acl,
            )
            .await
        }

        /// Replace the stored root record with a changed copy under the same
        /// key. Puts do not overwrite, so the record is removed first.
        async fn tamper(&self, tamper: impl FnOnce(&mut ShardedHgAugmentedManifest)) -> Result<()> {
            let mut envelope = self.root.load(&self.ctx, &self.blobstore).await?;
            tamper(&mut envelope.augmented_manifest);
            self.blobstore
                .unlink(&self.ctx, &self.root.blobstore_key())
                .await?;
            let key = envelope.store(&self.ctx, &self.blobstore).await?;
            assert_eq!(key, self.root, "the changed record keeps its key");
            Ok(())
        }

        async fn remove(&self, key: String) -> Result<()> {
            self.blobstore.unlink(&self.ctx, &key).await
        }

        async fn bytes(&self, key: String) -> Result<Bytes> {
            Ok(self
                .blobstore
                .get(&self.ctx, &key)
                .await?
                .with_context(|| format!("missing {key}"))?
                .into_raw_bytes())
        }

        /// Replace the blob under `key`. Puts do not overwrite, so it is
        /// removed first.
        async fn replace(&self, key: String, bytes: Bytes) -> Result<()> {
            self.remove(key.clone()).await?;
            self.blobstore
                .put(&self.ctx, key, BlobstoreBytes::from_bytes(bytes))
                .await
        }

        /// The parent's `dir`, which the child changes.
        async fn parent_dir(&self) -> Result<HgAugmentedManifestId> {
            self.parent_root
                .find_entry(
                    self.ctx.clone(),
                    Arc::clone(&self.blobstore),
                    MPath::new("dir")?,
                )
                .await?
                .and_then(Entry::into_tree)
                .context("the parent's root has dir")
        }

        async fn changed_dir(&self) -> Result<HgAugmentedManifestId> {
            self.root
                .find_entry(
                    self.ctx.clone(),
                    Arc::clone(&self.blobstore),
                    MPath::new("dir")?,
                )
                .await?
                .and_then(Entry::into_tree)
                .context("the child's root has dir")
        }
    }

    fn other_acl() -> AclManifestId {
        AclManifestId::new(Blake2::from_byte_array([1; 32]))
    }

    fn summary(stored: &StoredRoot) -> String {
        match stored {
            StoredRoot::Missing => "missing".to_string(),
            StoredRoot::ReadFailed(_) => "read failed".to_string(),
            StoredRoot::Found { tree, problem } => {
                let tree = match tree {
                    StoredTree::Content => "content".to_string(),
                    StoredTree::ClientId => "client id".to_string(),
                    StoredTree::Rejected(rejection) => {
                        Count::Rejected(rejection.check()).name().to_string()
                    }
                    StoredTree::Unchecked => "unchecked".to_string(),
                };
                let problem = match problem {
                    None => "",
                    Some(Problem::MissingRecords(_)) => ", missing records",
                    Some(Problem::Corrupt(_)) => ", corrupt",
                    Some(Problem::Unverified(_)) => ", unverified",
                };
                format!("{tree}{problem}")
            }
        }
    }

    #[mononoke::fbinit_test]
    async fn test_check_stored_root(fb: FacebookInit) -> Result<()> {
        let stored = StoredChildRoot::new(fb).await?;
        assert_eq!(summary(&stored.check(None).await), "content");
        assert_eq!(
            summary(&stored.check(Some(other_acl())).await),
            "stored_root_rejected.acl"
        );

        // Without p1, the record's entries hash to another id than its key.
        stored.tamper(|manifest| manifest.p1 = None).await?;
        let content_id = match stored.check(None).await {
            StoredRoot::Found {
                tree: StoredTree::Rejected(Rejection::HgId { recomputed }),
                problem: None,
            } => recomputed,
            result => panic!("a root hashing to another id is rejected, got {result:?}"),
        };

        // The same record, with that id as its stored content id, is a record
        // stored under the client's root id.
        stored
            .tamper(|manifest| manifest.computed_node_id = content_id)
            .await?;
        assert_eq!(summary(&stored.check(None).await), "client id");

        // It is still checked for missing directory records.
        stored
            .remove(stored.changed_dir().await?.blobstore_key())
            .await?;
        assert_eq!(
            summary(&stored.check(None).await),
            "client id, missing records"
        );
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn test_check_stored_null_root(fb: FacebookInit) -> Result<()> {
        // Given: the record derivation stores for the null root, which an
        // uploaded commit with no files has.
        let ctx = CoreContext::test_mock(fb);
        let repo: TestRepo = test_repo_factory::build_empty(fb).await?;
        let derivation_ctx = repo.repo_derived_data().manager().derivation_context(None);
        let blobstore = Arc::clone(derivation_ctx.blobstore());
        let root = crate::derive_hg_augmented_manifest::derive_from_hg_manifest_and_parents(
            &ctx,
            &blobstore,
            HgManifestId::new(NULL_HASH),
            vec![],
            &Default::default(),
            &derivation_ctx.restricted_paths(),
            None,
        )
        .await?;
        assert_eq!(root, HgAugmentedManifestId::new(NULL_HASH));

        // When: checking it as a mapped commit's stored root.
        let stored = check_stored_root(&ctx, &blobstore, root, None, None).await;

        // Then: it is the tree the null id names, so it is mapped with nothing
        // counted.
        assert_eq!(summary(&stored), "content");
        assert_eq!(stored.plan(), (Next::Map, vec![]));
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn test_check_stored_root_missing_records(fb: FacebookInit) -> Result<()> {
        // A record the root adds is missing.
        let stored = StoredChildRoot::new(fb).await?;
        stored
            .remove(stored.changed_dir().await?.blobstore_key())
            .await?;
        assert_eq!(
            summary(&stored.check(None).await),
            "content, missing records"
        );
        assert_eq!(
            summary(&stored.check(Some(other_acl())).await),
            "stored_root_rejected.acl, missing records"
        );
        stored.remove(stored.root.blobstore_key()).await?;
        assert_eq!(summary(&stored.check(None).await), "missing");

        // A record of the first parent is missing.
        let stored = StoredChildRoot::new(fb).await?;
        stored
            .remove(stored.parent_dir().await?.blobstore_key())
            .await?;
        assert_eq!(
            summary(&stored.check(None).await),
            "content, missing records"
        );
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn test_check_stored_root_corrupt(fb: FacebookInit) -> Result<()> {
        let stored = StoredChildRoot::new(fb).await?;
        let key = stored.root.blobstore_key();

        // A root that does not decode.
        stored
            .replace(key.clone(), Bytes::from_static(b"garbage"))
            .await?;
        assert_eq!(summary(&stored.check(None).await), "unchecked, corrupt");

        // Another tree's record under the root's key.
        let parent_bytes = stored.bytes(stored.parent_root.blobstore_key()).await?;
        stored.replace(key, parent_bytes).await?;
        assert_eq!(summary(&stored.check(None).await), "unchecked, corrupt");

        // A directory record below the root that does not decode.
        let stored = StoredChildRoot::new(fb).await?;
        stored
            .replace(
                stored.changed_dir().await?.blobstore_key(),
                Bytes::from_static(b"garbage"),
            )
            .await?;
        assert_eq!(summary(&stored.check(None).await), "content, corrupt");
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn test_check_after_merge_repair_finds_record_reused_from_second_parent(
        fb: FacebookInit,
    ) -> Result<()> {
        // Given: a merge whose `d`, unchanged from its second parent, lacks
        // its record, as when that parent was mapped without it.
        let ctx = CoreContext::test_mock(fb);
        let repo: TestRepo = test_repo_factory::build_empty(fb).await?;
        let p1 = CreateCommitContext::new_root(&ctx, &repo)
            .add_file("x/a", "a")
            .commit()
            .await?;
        let p2 = CreateCommitContext::new_root(&ctx, &repo)
            .add_file("d/z", "z")
            .commit()
            .await?;
        let merge = CreateCommitContext::new(&ctx, &repo, vec![p1, p2])
            .add_file("x/b", "b")
            .commit()
            .await?;
        fixtures::store_hg_changesets_as_uploaded(&ctx, &repo, vec![p1, p2, merge]).await?;
        let manager = repo.repo_derived_data().manager();
        manager
            .derive_exactly_batch::<RootAclManifestId>(&ctx, vec![p1, p2, merge], None)
            .await?;
        manager
            .derive_exactly_batch::<RootHgAugmentedManifestId>(&ctx, vec![p1, p2], None)
            .await?;
        let mut parents = Vec::new();
        for parent in [p1, p2] {
            parents.push(
                manager
                    .fetch_derived::<RootHgAugmentedManifestId>(&ctx, parent, None)
                    .await?
                    .context("missing parent augmented manifest")?
                    .hg_augmented_manifest_id(),
            );
        }
        let derivation_ctx = manager.derivation_context(None);
        let blobstore = Arc::clone(derivation_ctx.blobstore());
        let hg_root = repo
            .bonsai_hg_mapping()
            .get_hg_from_bonsai(&ctx, merge)
            .await?
            .context("missing merge Hg changeset")?
            .load(&ctx, &blobstore)
            .await?
            .manifestid();
        let restricted_paths = derivation_ctx.restricted_paths();
        let content_metadata = HashMap::new();
        let build = || {
            crate::derive_hg_augmented_manifest::derive_from_hg_manifest_and_parents(
                &ctx,
                &blobstore,
                hg_root,
                parents.clone(),
                &content_metadata,
                &restricted_paths,
                None,
            )
        };
        let root = build().await?;
        let d = root
            .find_entry(ctx.clone(), Arc::clone(&blobstore), MPath::new("d")?)
            .await?
            .and_then(Entry::into_tree)
            .context("the merge has d")?;
        blobstore.unlink(&ctx, &d.blobstore_key()).await?;
        let check = || check_stored_root(&ctx, &blobstore, root, Some(parents[0]), None);
        let stored = check().await;
        assert_eq!(summary(&stored), "content, missing records");

        // When: repairing it by building from Hg, which succeeds, as it
        // reuses `d` from the second parent without reading it.
        build().await?;

        // Then: the check after the repair still finds the record missing,
        // so the merge stays alarmed as incomplete.
        assert_eq!(
            stored
                .counts_after_repair(&Repair::Done, &check().await)
                .iter()
                .map(Count::name)
                .collect::<Vec<_>>(),
            vec!["stored_root_rejected.incomplete"]
        );
        Ok(())
    }

    #[mononoke::test]
    fn test_plan() {
        let found = |tree, problem| StoredRoot::Found { tree, problem };
        let missing = || Some(Problem::MissingRecords(anyhow!("missing")));
        let unverified = || Some(Problem::Unverified(anyhow!("failed")));
        let acl = || {
            StoredTree::Rejected(Rejection::Acl {
                stored: None,
                expected: None,
            })
        };
        let names =
            |counts: Vec<Count>| -> Vec<&'static str> { counts.iter().map(Count::name).collect() };
        let cases = [
            (StoredRoot::Missing, Next::BuildFromHg, vec![]),
            (
                StoredRoot::ReadFailed(anyhow!("failed")),
                Next::BuildFromHg,
                vec![],
            ),
            (found(StoredTree::Content, None), Next::Map, vec![]),
            (
                found(StoredTree::ClientId, None),
                Next::Map,
                vec!["stored_root_supplied_id"],
            ),
            (
                found(StoredTree::Content, missing()),
                Next::Repair,
                vec!["stored_root_incomplete"],
            ),
            (
                found(StoredTree::ClientId, missing()),
                Next::Repair,
                vec!["stored_root_incomplete"],
            ),
            (
                found(StoredTree::Unchecked, missing()),
                Next::Repair,
                vec!["stored_root_incomplete"],
            ),
            (
                found(acl(), None),
                Next::Map,
                vec!["stored_root_rejected.acl"],
            ),
            (
                found(acl(), missing()),
                Next::Map,
                vec![
                    "stored_root_rejected.acl",
                    "stored_root_rejected.incomplete",
                ],
            ),
            (
                found(
                    StoredTree::Rejected(Rejection::HgId {
                        recomputed: HgNodeHash::new(
                            mononoke_types::sha1_hash::Sha1::from_byte_array([1; 20]),
                        ),
                    }),
                    None,
                ),
                Next::Map,
                vec!["stored_root_rejected.hg_id"],
            ),
            (
                found(
                    StoredTree::Unchecked,
                    Some(Problem::Corrupt(anyhow!("bad"))),
                ),
                Next::Map,
                vec!["stored_root_rejected.corrupt"],
            ),
            (
                found(StoredTree::Content, Some(Problem::Corrupt(anyhow!("bad")))),
                Next::Map,
                vec!["stored_root_rejected.corrupt"],
            ),
            (
                found(StoredTree::Content, unverified()),
                Next::Repair,
                vec![],
            ),
            (
                found(StoredTree::ClientId, unverified()),
                Next::Repair,
                vec![],
            ),
            (
                found(StoredTree::Unchecked, unverified()),
                Next::Repair,
                vec![],
            ),
            (
                found(acl(), unverified()),
                Next::Map,
                vec![
                    "stored_root_rejected.acl",
                    "stored_root_rejected.unverified",
                ],
            ),
        ];
        for (stored, next, counts) in cases {
            let (actual_next, actual_counts) = stored.plan();
            assert_eq!(
                (actual_next, names(actual_counts)),
                (next, counts),
                "{stored:?}"
            );
        }

        // After a repair that did not fail, given the check that follows it.
        let done = || Repair::Done;
        let unrepairable = || Repair::Unrepairable(Problem::MissingRecords(anyhow!("missing")));
        let clean = || found(StoredTree::Content, None);
        let repair_cases = [
            (
                found(StoredTree::Content, missing()),
                done(),
                clean(),
                vec![],
            ),
            (
                found(StoredTree::Content, missing()),
                unrepairable(),
                found(StoredTree::Content, missing()),
                vec!["stored_root_rejected.incomplete"],
            ),
            // A record the repair never wrote, as a merge reuses from its
            // second parent, is still missing.
            (
                found(StoredTree::Content, missing()),
                done(),
                found(StoredTree::Content, missing()),
                vec!["stored_root_rejected.incomplete"],
            ),
            (
                found(StoredTree::Unchecked, missing()),
                done(),
                clean(),
                vec!["stored_root_rejected.unverified"],
            ),
            (
                found(StoredTree::Unchecked, missing()),
                unrepairable(),
                clean(),
                vec![
                    "stored_root_rejected.incomplete",
                    "stored_root_rejected.unverified",
                ],
            ),
            // A read error that survived a second check stays counted, as the
            // repair cannot show what storage holds.
            (
                found(StoredTree::Content, unverified()),
                done(),
                clean(),
                vec!["stored_root_rejected.unverified"],
            ),
            (
                found(StoredTree::ClientId, unverified()),
                done(),
                clean(),
                vec!["stored_root_rejected.unverified"],
            ),
            (
                found(StoredTree::Content, unverified()),
                unrepairable(),
                clean(),
                vec![
                    "stored_root_rejected.incomplete",
                    "stored_root_rejected.unverified",
                ],
            ),
            (
                found(StoredTree::Unchecked, unverified()),
                done(),
                found(StoredTree::Content, unverified()),
                vec!["stored_root_rejected.unverified"],
            ),
            (
                found(StoredTree::Content, missing()),
                done(),
                found(StoredTree::Content, Some(Problem::Corrupt(anyhow!("bad")))),
                vec!["stored_root_rejected.corrupt"],
            ),
            (
                found(StoredTree::Content, missing()),
                done(),
                StoredRoot::ReadFailed(anyhow!("failed")),
                vec!["stored_root_rejected.unverified"],
            ),
        ];
        for (stored, repair, checked, counts) in repair_cases {
            assert_eq!(
                names(stored.counts_after_repair(&repair, &checked)),
                counts,
                "{stored:?}, {repair:?}, then {checked:?}"
            );
        }

        // After a build from Hg that succeeded: a root that could not be read
        // may hold another record than the one the build put in the caches.
        assert_eq!(
            names(StoredRoot::ReadFailed(anyhow!("failed")).build_counts()),
            vec!["stored_root_rejected.unverified"]
        );
        assert_eq!(
            names(StoredRoot::Missing.build_counts()),
            Vec::<&str>::new()
        );
    }

    #[mononoke::fbinit_test]
    async fn test_check_with_retry(_fb: FacebookInit) {
        let found = |tree, problem| StoredRoot::Found { tree, problem };
        let undecodable = || -> anyhow::Error {
            LoadableError::Error(
                mononoke_types::errors::MononokeTypeError::BlobDeserializeError("shard".into())
                    .into(),
            )
            .into()
        };
        let cases = [
            // Nothing to retry: the first check decides.
            (vec![StoredRoot::Missing], "missing", 1),
            (vec![found(StoredTree::Content, None)], "content", 1),
            (
                vec![found(
                    StoredTree::Content,
                    Some(Problem::MissingRecords(anyhow!("missing"))),
                )],
                "content, missing records",
                1,
            ),
            (
                vec![found(
                    StoredTree::Unchecked,
                    Some(Problem::Corrupt(anyhow!("corrupt"))),
                )],
                "unchecked, corrupt",
                1,
            ),
            // A record that does not decode would not decode again.
            (
                vec![found(
                    StoredTree::Unchecked,
                    Some(Problem::Unverified(undecodable())),
                )],
                "unchecked, unverified",
                1,
            ),
            // A read error runs the check once more, whose result decides.
            (
                vec![
                    StoredRoot::ReadFailed(anyhow!("failed")),
                    found(StoredTree::Content, None),
                ],
                "content",
                2,
            ),
            (
                vec![
                    found(
                        StoredTree::Content,
                        Some(Problem::Unverified(anyhow!("failed"))),
                    ),
                    StoredRoot::Missing,
                ],
                "missing",
                2,
            ),
            // Never more than twice.
            (
                vec![
                    StoredRoot::ReadFailed(anyhow!("failed")),
                    StoredRoot::ReadFailed(anyhow!("failed")),
                    StoredRoot::Missing,
                ],
                "read failed",
                2,
            ),
            (
                vec![
                    StoredRoot::ReadFailed(anyhow!("failed")),
                    found(
                        StoredTree::Content,
                        Some(Problem::Unverified(anyhow!("failed"))),
                    ),
                    StoredRoot::Missing,
                ],
                "content, unverified",
                2,
            ),
        ];
        for (results, expected, expected_checks) in cases {
            let results = Mutex::new(VecDeque::from(results));
            let checks = AtomicUsize::new(0);
            let stored = check_with_retry(|| {
                checks.fetch_add(1, Ordering::Relaxed);
                let next = results
                    .lock()
                    .expect("lock")
                    .pop_front()
                    .expect("no more checks than results");
                async move { next }
            })
            .await;
            assert_eq!(summary(&stored), expected);
            assert_eq!(
                checks.load(Ordering::Relaxed),
                expected_checks,
                "number of checks for {expected}"
            );
        }
    }

    #[mononoke::test]
    fn test_repair_from_result() {
        let undecodable = || -> anyhow::Error {
            LoadableError::Error(
                mononoke_types::errors::MononokeTypeError::BlobDeserializeError("shard".into())
                    .into(),
            )
            .into()
        };
        // A storage error, and a parent's shard that does not decode, which
        // is left untyped, fail derivation.
        assert!(matches!(
            Repair::from_result::<()>(Err(anyhow!("blobstore get failed"))),
            Repair::Failed(_)
        ));
        assert!(matches!(
            Repair::from_result::<()>(Err(undecodable())),
            Repair::Failed(_)
        ));
        // So does a parent's whole record or Hg tree that does not decode.
        let undecodable_manifest = || -> anyhow::Error {
            LoadableError::Error(anyhow!("garbage").context(
                mercurial_types::blobs::MononokeHgBlobError::ManifestDeserializeFailed(
                    "hgmanifest".into(),
                ),
            ))
            .into()
        };
        assert!(matches!(
            Repair::from_result::<()>(Err(undecodable_manifest())),
            Repair::Failed(_)
        ));
        // So does a parent's missing record, which is left untyped too.
        let missing = || -> anyhow::Error { LoadableError::Missing("dir".to_string()).into() };
        assert!(matches!(
            Repair::from_result::<()>(Err(missing())),
            Repair::Failed(_)
        ));
        // A record or Hg tree of the commit's own that does not decode or is
        // missing maps the stored root.
        assert!(matches!(
            Repair::from_result::<()>(Err(own_record_error(undecodable()))),
            Repair::Unrepairable(Problem::Corrupt(_))
        ));
        assert!(matches!(
            Repair::from_result::<()>(Err(own_record_error(undecodable_manifest()))),
            Repair::Unrepairable(Problem::Corrupt(_))
        ));
        assert!(matches!(
            Repair::from_result::<()>(Err(own_record_error(missing()))),
            Repair::Unrepairable(Problem::MissingRecords(_))
        ));
        assert!(matches!(Repair::from_result(Ok(())), Repair::Done));
        // The tag survives later context.
        let corrupt = own_record_error(undecodable()).context("reading dir");
        assert!(matches!(
            corrupt.downcast_ref::<OwnRecordError>(),
            Some(OwnRecordError::Corrupt)
        ));
        assert!(is_corrupt(&corrupt));
        assert!(matches!(
            Repair::from_result::<()>(Err(corrupt)),
            Repair::Unrepairable(Problem::Corrupt(_))
        ));
        let missing = own_record_error(missing()).context("reading dir");
        assert!(matches!(
            missing.downcast_ref::<OwnRecordError>(),
            Some(OwnRecordError::Missing)
        ));
        assert!(!is_corrupt(&missing));
        assert!(matches!(
            Repair::from_result::<()>(Err(missing)),
            Repair::Unrepairable(Problem::MissingRecords(_))
        ));
    }
}
