/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::sync::Arc;

use anyhow::Context as _;
use anyhow::Result;
use blobstore::Loadable;
use buffered_weighted::StreamExt as BufferedWeightedStreamExt;
use cloned::cloned;
use commit_graph_types::frontier::AncestorsWithinDistance;
use context::CoreContext;
use futures::StreamExt as _;
use futures::TryStreamExt;
use futures::stream;
use futures::stream::BoxStream;
use futures_stats::TimedTryFutureExt;
use git_types::CGDMDividedChangesets;
use git_types::CGDMGroup;
use git_types::GitDeltaManifestEntryOps;
use git_types::GitIdentifier;
use git_types::GitTreeId;
use git_types::PackfileItem;
use git_types::fetch_git_delta_manifest;
use git_types::fetch_non_blob_git_object;
use git_types::tree::GitEntry;
use gix_hash::ObjectId;
use manifest::Diff;
use manifest::ManifestOps;
use manifest::PathOrPrefix;
use metaconfig_types::GitDeltaManifestVersion;
use mononoke_macros::mononoke;
use mononoke_types::ChangesetId;
use mononoke_types::MPath;
use mononoke_types::hash::GitSha1;
use packfile::pack::DeltaForm;
use repo_blobstore::ArcRepoBlobstore;
use repo_derived_data::ArcRepoDerivedData;
use rustc_hash::FxHashSet;
use scuba_ext::FutureStatsScubaExt;
use scuba_ext::MononokeScubaSampleBuilder;
use tokio::sync::mpsc;
use tokio::sync::mpsc::Sender;
use tokio_util::task::AbortOnDrop;
use tokio_util::task::AbortOnDropHandle;
use weight_observer::WeightedItem;

use crate::OptionalWeightObserver;
use crate::Repo;
use crate::bookmarks_provider::bookmarks;
use crate::bookmarks_provider::list_tags;
use crate::mapping::bonsai_git_mappings_by_bonsai;
use crate::mapping::git_shas_to_bonsais;
use crate::mapping::include_symrefs;
use crate::mapping::ordered_bonsai_git_mappings_by_bonsai;
use crate::mapping::refs_to_include;
use crate::store::ObjectIdentifierType;
use crate::store::base_packfile_item;
use crate::store::changeset_delta_manifest_entries;
use crate::store::packfile_item_for_delta_manifest_entry;
use crate::types::DeltaInclusion;
use crate::types::FetchContainer;
use crate::types::FetchRequest;
use crate::types::FetchResponse;
use crate::types::FullObjectEntry;
use crate::types::GitBookmarks;
use crate::types::LsRefsRequest;
use crate::types::LsRefsResponse;
use crate::types::PackItemStreamRequest;
use crate::types::PackItemStreamResponse;
use crate::types::PackfileItemInclusion;
use crate::types::RefsSource;
use crate::types::ShallowCommits;
use crate::types::ShallowInfoRequest;
use crate::types::ShallowInfoResponse;
use crate::types::ShallowVariant;
use crate::utils::ancestors_after_time;
use crate::utils::ancestors_excluding;
use crate::utils::commits;
use crate::utils::delta_base;
use crate::utils::entry_weight;
use crate::utils::filter_object;
use crate::utils::tag_entries_to_hashes;
use crate::utils::to_git_object_stream;

#[cfg(test)]
mod tag_tests;
#[cfg(test)]
mod tests;

fn absolute_depth_pruning_enabled(repo_name: &str) -> bool {
    justknobs::eval(
        "scm/mononoke:git_boundary_pruning_for_absolute_depth",
        None,
        Some(repo_name),
    )
}

/// Prune one new boundary against the tree of the client's only `have`, when that
/// `have` is a shallow commit of the client: a relative deepen of its one shallow
/// tip, or, when the JustKnob is on for the repo, a depth counted from the one
/// wanted commit.
/// External bases require both negotiated thin packs and a ref-capable writer.
async fn boundary_client_tree(
    fetch_container: &FetchContainer,
    request: &FetchRequest,
    repo_name: &str,
) -> Result<Option<GitTreeId>> {
    let ([have], [want]) = (request.bases.as_slice(), request.heads.as_slice()) else {
        return Ok(None);
    };
    let Some(shallow_info) = fetch_container.shallow_info.as_ref() else {
        return Ok(None);
    };
    let [_boundary] = shallow_info.packfile_commits.boundary_commits.as_slice() else {
        return Ok(None);
    };
    if fetch_container.filter.is_some()
        || !request.include_out_of_pack_deltas
        || request.delta_form != DeltaForm::RefAndOffset
    {
        return Ok(None);
    }
    let client_shallow = shallow_info.client_shallow.as_slice();
    let absolute_depth = matches!(
        request.shallow_variant,
        ShallowVariant::FromServerWithDepth(_)
    );
    let have_is_client_shallow = match request.shallow_variant {
        ShallowVariant::FromClientWithDepth(depth) => {
            depth > 0 && have == want && matches!(client_shallow, [client] if client.oid() == *have)
        }
        ShallowVariant::FromServerWithDepth(_) => {
            // Git does not send the previous filter. A promisor client can lazy-fetch
            // omitted objects, or fetch with --refetch (without haves) to hydrate the tip.
            absolute_depth_pruning_enabled(repo_name)
                && client_shallow.iter().any(|client| client.oid() == *have)
        }
        ShallowVariant::None
        | ShallowVariant::FromServerWithTime(_)
        | ShallowVariant::FromServerExcludingRefs(_) => false,
    };
    if !have_is_client_shallow {
        return Ok(None);
    }
    let tree = fetch_non_blob_git_object(&fetch_container.ctx, &fetch_container.blobstore, have)
        .await
        .with_context(|| format!("Error fetching client shallow commit {have:?}"))
        .and_then(|object| {
            object
                .with_parsed_as_commit(|commit| GitTreeId(commit.tree()))
                .ok_or_else(|| anyhow::anyhow!("Client shallow object {have:?} is not a commit"))
        });
    match tree {
        Ok(tree) => Ok(Some(tree)),
        Err(error) if absolute_depth => {
            tracing::warn!(
                repo = repo_name,
                ?have,
                ?error,
                "Falling back to full shallow boundary snapshot"
            );
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// Fetch and collect the tree and blob objects that are expressed as full objects
/// for the boundary commits of a shallow fetch
async fn boundary_trees_and_blobs(
    fetch_container: FetchContainer,
) -> Result<FxHashSet<FullObjectEntry>> {
    let FetchContainer {
        ctx,
        blobstore,
        filter,
        concurrency,
        shallow_info,
        boundary_client_tree,
        ..
    } = fetch_container;
    let boundary_commits = match shallow_info.as_ref() {
        Some(shallow_info) => shallow_info.packfile_commits.boundary_commits.clone(),
        None => Vec::new(),
    };
    stream::iter(boundary_commits.into_iter().map(|entry| Ok((entry.csid(), entry.oid()))))
        .map_ok(async |(changeset_id, git_commit_id)| {
            let root_tree = fetch_non_blob_git_object(&ctx, &blobstore, &git_commit_id)
                .await
                .context("Error in fetching boundary commit")?
                .with_parsed_as_commit(|commit| GitTreeId(commit.tree()))
                .ok_or_else(|| anyhow::anyhow!("Git object {git_commit_id:?} is not a commit"))?;
            let max_tree_depth = filter.as_ref().as_ref().map(|filter| filter.max_tree_depth);
            let max_blob_size = filter
                .as_ref()
                .as_ref()
                .filter(|filter| !filter.no_size_constraint())
                .map(|filter| filter.max_blob_size);
            let entries = match boundary_client_tree {
                Some(client_tree) if filter.is_none() => client_tree.filtered_diff(
                    (*ctx).clone(),
                    blobstore.clone(),
                    root_tree,
                    blobstore.clone(),
                    |diff| match diff {
                        Diff::Added(path, entry) => Some((path, entry)),
                        Diff::Changed(path, old, new)
                            if old.is_submodule() || old.oid() != new.oid() =>
                        {
                            Some((path, new))
                        }
                        _ => None,
                    },
                    |diff| !matches!(diff, Diff::Removed(..)),
                    Default::default(),
                ),
                // Keep the per-directory spawn for filtered traversal: size lookups
                // downstream may depend on directory reads that must keep progressing.
                _ => root_tree.find_entries_filtered(
                    (*ctx).clone(),
                    blobstore.clone(),
                    [PathOrPrefix::Prefix(MPath::ROOT)],
                    move |path, _| max_tree_depth.is_none_or(|depth| path.depth() < depth),
                ),
            };
            let objects = entries
                .map_ok(async |(path, entry)| {
                    let kind = entry.kind();
                    if entry.is_submodule() || !filter_object(filter.clone(), &path, kind, 0) {
                        return anyhow::Ok(None);
                    }
                    let size = if let Some(max_blob_size) = max_blob_size
                        && kind.is_blob()
                    {
                        let size = entry.size(&ctx, &blobstore).await?;
                        if size >= max_blob_size {
                            return Ok(None);
                        }
                        size
                    } else {
                        0
                    };
                    Ok(Some(FullObjectEntry::new(changeset_id, path, entry.oid(), size, kind)))
                })
                .try_buffer_unordered(concurrency.trees_and_blobs)
                .try_filter_map(futures::future::ok)
                .try_collect::<FxHashSet<_>>()
            .await
            .with_context(|| {
                format!(
                    "Error while listing all entries from GitTree for changeset {changeset_id:?} and root tree {root_tree:?}",
                )
            })?;
            Ok(objects)
        })
        .try_buffered(concurrency.shallow)
        .try_concat()
        .await
}

/// Get the count of distinct blob and tree items to be included in the packfile along with the
/// set of base objects that are expected to be present at the client
async fn trees_and_blobs_count(
    fetch_container: FetchContainer,
    divided_changesets: CGDMDividedChangesets,
    explicitly_requested_objects: Vec<ObjectId>,
) -> Result<(usize, FxHashSet<ObjectId>)> {
    let FetchContainer {
        ctx,
        git_delta_manifest_version,
        delta_inclusion,
        derived_data,
        blobstore,
        filter,
        concurrency,
        chain_breaking_mode,
        ..
    } = fetch_container.clone();
    let boundary_stream = stream::once(async move {
        boundary_trees_and_blobs(fetch_container)
            .await
            .map(|entries| {
                entries
                    .into_iter()
                    .map(|full_entry| {
                        let empty_base: Option<ObjectId> = None;
                        (full_entry.oid, empty_base)
                    })
                    .collect::<Vec<_>>()
            })
    });

    let groups_body_stream = stream::iter(divided_changesets.groups)
        .map(Ok)
        .map_ok(async |group| {
            // Get the FxHashSet of the tree and blob object Ids that will be included
            // in the packfile
            let objects = stream::iter(
                group
                    .into_gdm_entries(
                        &ctx,
                        &derived_data,
                        &blobstore.boxed(),
                        git_delta_manifest_version,
                    )
                    .await?,
            )
            .map(anyhow::Ok)
            .try_filter_map(async |entry| {
                let (kind, size) = (entry.full_object_kind(), entry.full_object_size());
                // If the entry does not pass the filter, then it should not be included in the count
                if !filter_object(filter.clone(), entry.path(), kind, size) {
                    return Ok(None);
                }
                let delta = delta_base(
                    entry.as_ref(),
                    delta_inclusion,
                    filter.clone(),
                    chain_breaking_mode,
                );
                let output = (
                    entry.full_object_oid(),
                    delta.map(|delta| delta.base_object_oid()),
                );
                Ok(Some(output))
            })
            .try_collect::<Vec<_>>()
            .await
            .context("Error while listing entries from GitDeltaManifest for a group")?;
            Ok(objects)
        })
        .try_buffered(concurrency.trees_and_blobs);

    // Sum up the entries in the delta manifest for each commit included in packfile
    let individual_cs_ids_body_stream = stream::iter(divided_changesets.individual_cs_ids)
        .map(Ok)
        .map_ok(async |changeset_id| {
            let delta_manifest = fetch_git_delta_manifest(
                &ctx,
                &derived_data,
                &blobstore,
                git_delta_manifest_version,
                changeset_id,
            )
            .await?;
            // Get the FxHashSet of the tree and blob object Ids that will be included
            // in the packfile
            let objects = delta_manifest
                .into_entries(&ctx, &blobstore.boxed())
                .try_filter_map(async |entry| {
                    let (kind, size) = (entry.full_object_kind(), entry.full_object_size());
                    // If the entry does not pass the filter, then it should not be included in the count
                    if !filter_object(filter.clone(), entry.path(), kind, size) {
                        return Ok(None);
                    }
                    let delta = delta_base(
                        entry.as_ref(),
                        delta_inclusion,
                        filter.clone(),
                        chain_breaking_mode,
                    );
                    let output = (
                        entry.full_object_oid(),
                        delta.map(|delta| delta.base_object_oid()),
                    );
                    Ok(Some(output))
                })
                .try_collect::<Vec<_>>()
                .await
                .with_context(|| {
                    format!(
                        "Error while listing entries from GitDeltaManifest for changeset {changeset_id:?}",
                    )
                })?;
            Ok(objects)
        })
        .try_buffered(concurrency.trees_and_blobs);
    let object_set = explicitly_requested_objects
        .into_iter()
        .collect::<FxHashSet<_>>();
    boundary_stream
        .chain(groups_body_stream)
        .chain(individual_cs_ids_body_stream)
        .try_fold(
            (object_set, FxHashSet::default()),
            async |(mut object_set, mut base_set), objects_with_bases| {
                for (object, base) in objects_with_bases {
                    // If the object is already used as a base, then it should NOT be
                    // part of the packfile
                    if !base_set.contains(&object) {
                        object_set.insert(object);
                        if let Some(base_oid) = base {
                            // If the base of this delta was already counted as part of the packfile,
                            // then do NOT add it to the set of base objects
                            if !object_set.contains(&base_oid) {
                                base_set.insert(base_oid);
                            }
                        }
                    }
                }
                Ok((object_set, base_set))
            },
        )
        .await
        .map(|(object_set, base_set)| (object_set.len(), base_set))
}

async fn boundary_stream(
    fetch_container: FetchContainer,
) -> Result<
    BoxStream<
        'static,
        Result<(
            ChangesetId,
            Box<dyn GitDeltaManifestEntryOps + Send + 'static>,
        )>,
    >,
> {
    let objects = boundary_trees_and_blobs(fetch_container)
        .await?
        .into_iter()
        .map(|full_entry| {
            let cs_id = full_entry.cs_id;
            let path = full_entry.path.clone();
            let delta_manifest_entry: Box<dyn GitDeltaManifestEntryOps + Send + 'static> =
                Box::new((path, full_entry.into_delta_manifest_entry()));
            Ok((cs_id, delta_manifest_entry))
        });
    Ok(stream::iter(objects).boxed())
}

#[async_trait::async_trait]
trait GDMEntryProvider {
    async fn gdm_entries(
        self,
        ctx: Arc<CoreContext>,
        blobstore: ArcRepoBlobstore,
        derived_data: ArcRepoDerivedData,
        git_delta_manifest_version: GitDeltaManifestVersion,
    ) -> Result<Vec<Box<dyn GitDeltaManifestEntryOps + Send + 'static>>>;
}

#[async_trait::async_trait]
impl GDMEntryProvider for ChangesetId {
    async fn gdm_entries(
        self,
        ctx: Arc<CoreContext>,
        blobstore: ArcRepoBlobstore,
        derived_data: ArcRepoDerivedData,
        git_delta_manifest_version: GitDeltaManifestVersion,
    ) -> Result<Vec<Box<dyn GitDeltaManifestEntryOps + Send + 'static>>> {
        changeset_delta_manifest_entries(
            ctx,
            blobstore,
            derived_data,
            git_delta_manifest_version,
            self,
        )
        .await
    }
}

#[async_trait::async_trait]
impl GDMEntryProvider for CGDMGroup {
    async fn gdm_entries(
        self,
        ctx: Arc<CoreContext>,
        blobstore: ArcRepoBlobstore,
        derived_data: ArcRepoDerivedData,
        git_delta_manifest_version: GitDeltaManifestVersion,
    ) -> Result<Vec<Box<dyn GitDeltaManifestEntryOps + Send + 'static>>> {
        self.into_gdm_entries(
            &ctx,
            &derived_data,
            &blobstore.boxed(),
            git_delta_manifest_version,
        )
        .await
    }
}

/// Creates a stream of packfile items for the given changesets (or groups if using CGDM)
fn packfile_stream_from_changesets<'a, T: GDMEntryProvider + Send + 'static>(
    fetch_container: FetchContainer,
    base_set: Arc<FxHashSet<ObjectId>>,
    changesets_or_groups: Vec<T>,
    weight_observer: OptionalWeightObserver,
) -> BoxStream<'a, Result<WeightedItem<PackfileItem>>> {
    let FetchContainer {
        ctx,
        blobstore,
        derived_data,
        delta_inclusion,
        filter,
        concurrency,
        chain_breaking_mode,
        ..
    } = fetch_container.clone();

    // Finding the packfiles items for each commit (or group) requires calling two functions:
    // 1) GDMEntryProvider::gdm_entries: T -> Vec<Box<dyn GitDeltaManifestEntry>>
    // 2) packfile_item_for_delta_manifest_entry: Box<dyn GitDeltaManifestEntry> -> Option<PackfileItem>
    //
    // Because GDMEntryProvider::gdm_entries returns multiple entries, creating a stream that chains these two functions using stream
    // combinators is not trivial, at least not without chaining multiple calls to `buffered` which is problematic because when the second
    // layer of buffering is full the first layer of buffering doesn't get polled until a future in the second layer completes.
    //
    // Instead, we spawn two tasks, one for processing changesets (or groups) and producing GDM entries, and another for processing
    // the GDM entries and producing packfile items.

    let (gdm_sender, gdm_receiver) = mpsc::channel::<
        Result<Box<dyn GitDeltaManifestEntryOps + Send>>,
    >(2 * concurrency.trees_and_blobs);

    let (packfile_item_sender, packfile_item_receiver) =
        mpsc::channel::<Result<WeightedItem<PackfileItem>>>(2 * concurrency.trees_and_blobs);

    let gdm_task = AbortOnDropHandle::new(mononoke::spawn_task(async move {
        let mut stream = stream::iter(changesets_or_groups)
            .map(Ok)
            .map_ok({
                async |changeset_or_group| {
                    changeset_or_group
                        .gdm_entries(
                            ctx.clone(),
                            blobstore.clone(),
                            derived_data.clone(),
                            fetch_container.git_delta_manifest_version,
                        )
                        .await
                }
            })
            .try_buffered(concurrency.trees_and_blobs);

        while let Some(item) = stream.next().await {
            match item {
                Err(entry_err) => {
                    if gdm_sender.send(Err(entry_err)).await.is_err() {
                        return anyhow::Ok(());
                    }
                }
                Ok(entries) => {
                    for entry in entries {
                        if gdm_sender.send(Ok(entry)).await.is_err() {
                            return anyhow::Ok(());
                        }
                    }
                }
            }
        }

        anyhow::Ok(())
    }));

    let cancel_gdm_on_pack_exit = AbortOnDrop::new(gdm_task.abort_handle());
    let packfile_task = AbortOnDropHandle::new(mononoke::spawn_task(async move {
        let _cancel_gdm_on_pack_exit = cancel_gdm_on_pack_exit;
        let max_buffer =
            justknobs::get_as::<usize>("scm/mononoke:git_generator_buffer_bytes", None);

        let weighted_stream =
            tokio_stream::wrappers::ReceiverStream::new(gdm_receiver).filter_map({
                let error_sender = packfile_item_sender.clone();
                move |entry_result| {
                    cloned!(
                        fetch_container,
                        base_set,
                        filter,
                        error_sender,
                        weight_observer
                    );
                    async move {
                        let entry = match entry_result {
                            Ok(entry) => entry,
                            Err(entry_err) => {
                                if let Err(send_err) = error_sender.send(Err(entry_err)).await {
                                    tracing::warn!("Error sending packfile item: {send_err:?}");
                                }
                                return None;
                            }
                        };

                        let weight = entry_weight(
                            entry.as_ref(),
                            delta_inclusion,
                            filter.clone(),
                            chain_breaking_mode,
                        );

                        let future = packfile_item_for_delta_manifest_entry(
                            fetch_container.clone(),
                            base_set.clone(),
                            entry,
                            weight_observer.clone(),
                        );

                        Some((weight, future))
                    }
                }
            });

        // Pass None to buffered_weighted — it handles flow control internally.
        // Weight is added inside packfile_item_for_delta_manifest_entry when
        // items are created (filtered-out items never get weight added).
        // Weight is removed in PackfileWriter::write after each item is written.
        let mut stream = weighted_stream
            .buffered_weighted(max_buffer, None)
            .try_filter_map(futures::future::ok)
            .boxed();

        while let Some(item) = stream.next().await {
            if packfile_item_sender.send(item).await.is_err() {
                return anyhow::Ok(());
            }
        }

        anyhow::Ok(())
    }));

    let mut receiver = packfile_item_receiver;
    let mut tasks = Some((gdm_task, packfile_task));
    stream::poll_fn(move |cx| {
        receiver.poll_recv(cx).map(|item| {
            if item.is_none() {
                drop(tasks.take());
            }
            item
        })
    })
    .boxed()
}

/// Create a stream of packfile items containing blob and tree objects that need to be included in the packfile/bundle.
/// In case the packfile item can be represented as a delta, then use the detla variant instead of the raw object
async fn tree_and_blob_packfile_stream<'a>(
    fetch_container: FetchContainer,
    divided_changesets: CGDMDividedChangesets,
    base_set: Arc<FxHashSet<ObjectId>>,
    tree_and_blob_shas: Vec<ObjectId>,
    weight_observer: OptionalWeightObserver,
) -> Result<BoxStream<'a, Result<WeightedItem<PackfileItem>>>> {
    // Get the packfile items corresponding to blob and tree objects in the repo. Where applicable, use delta to represent them
    // efficiently in the packfile/bundle
    let FetchContainer {
        ctx,
        blobstore,
        concurrency,
        packfile_item_inclusion,
        ..
    } = fetch_container.clone();

    let boundary_observer = weight_observer.clone();
    let boundary_packfile_item_stream = boundary_stream(fetch_container.clone())
        .await?
        .map_ok({
            cloned!(fetch_container, base_set);
            move |(_changeset_id, entry)| {
                cloned!(fetch_container, base_set, boundary_observer);
                async move {
                    packfile_item_for_delta_manifest_entry(
                        fetch_container,
                        base_set,
                        entry,
                        boundary_observer,
                    )
                    .await
                }
            }
        })
        .try_buffered(concurrency.trees_and_blobs)
        .try_filter_map(futures::future::ok)
        .boxed();

    let groups_packfile_item_stream = packfile_stream_from_changesets(
        fetch_container.clone(),
        base_set.clone(),
        divided_changesets.groups,
        weight_observer.clone(),
    );

    let requested_observer = weight_observer.clone();
    let individual_cs_ids_packfile_item_stream = packfile_stream_from_changesets(
        fetch_container,
        base_set,
        divided_changesets.individual_cs_ids,
        weight_observer,
    );

    let requested_trees_and_blobs = stream::iter(tree_and_blob_shas.into_iter().map(Ok))
        .map_ok(move |oid| {
            cloned!(ctx, blobstore);
            async move {
                base_packfile_item(
                    ctx,
                    blobstore,
                    ObjectIdentifierType::AllObjects(GitIdentifier::Basic(
                        GitSha1::from_object_id(&oid)?,
                    )),
                    packfile_item_inclusion,
                )
                .await
            }
        })
        .try_buffered(concurrency.trees_and_blobs)
        .map_ok(move |item| {
            let weight = item.weight();
            WeightedItem::tracked(item, &requested_observer, weight)
        })
        .boxed();
    Ok(boundary_packfile_item_stream
        .chain(groups_packfile_item_stream)
        .chain(individual_cs_ids_packfile_item_stream)
        .chain(requested_trees_and_blobs)
        .boxed())
}

/// Create a stream of packfile items containing commit objects that need to be included in the packfile/bundle.
/// Return the number of commit objects included in the stream along with the stream
async fn commit_packfile_stream<'a>(
    fetch_container: FetchContainer,
    repo: &'a impl Repo,
    divided_changesets: CGDMDividedChangesets,
    weight_observer: OptionalWeightObserver,
) -> Result<(BoxStream<'a, Result<WeightedItem<PackfileItem>>>, usize)> {
    let mut commit_count = divided_changesets.individual_cs_ids.len();
    let mut final_commits = divided_changesets.individual_cs_ids;
    let mut cgdm_commits_ids = vec![];

    for group in divided_changesets.groups {
        commit_count += group.cs_ids.len();

        if let Some(cgdm_commits_id) = group.cgdm_commits_id {
            cgdm_commits_ids.push(cgdm_commits_id);
        } else {
            final_commits.extend(group.cs_ids);
        }
    }

    let FetchContainer {
        blobstore,
        ctx,
        packfile_item_inclusion,
        concurrency,
        shallow_info,
        ..
    } = fetch_container;

    let groups_commit_stream = stream::iter(cgdm_commits_ids)
        .map(anyhow::Ok)
        .map_ok({
            cloned!(ctx, blobstore);
            move |cgdm_commits_id| {
                cloned!(ctx, blobstore);
                async move {
                    Ok(stream::iter(
                        cgdm_commits_id
                            .load(&ctx, &blobstore)
                            .await?
                            .into_packfile_items()?,
                    )
                    .map(Ok))
                }
            }
        })
        .try_buffered(concurrency.commits)
        .try_flatten()
        .boxed();

    let shallow_commits = match shallow_info.as_ref() {
        Some(shallow_info) => shallow_info
            .packfile_commits
            .boundary_commits
            .iter()
            .map(|entry| entry.csid())
            .collect(),
        None => Vec::new(),
    };
    commit_count += shallow_commits.len();
    final_commits.extend(shallow_commits);

    let git_commits = bonsai_git_mappings_by_bonsai(&ctx, repo, final_commits)
        .await?
        .into_values()
        .collect::<Vec<_>>();
    let commit_stream = to_git_object_stream(git_commits)
        .map_ok(move |git_objectid| {
            let blobstore = blobstore.clone();
            let ctx = ctx.clone();
            async move {
                base_packfile_item(
                    ctx.clone(),
                    blobstore,
                    ObjectIdentifierType::NonBlobObjects(git_objectid), // Since we know its not a blob
                    packfile_item_inclusion,
                )
                .await
            }
        })
        .try_buffered(concurrency.commits);
    let combined = groups_commit_stream
        .chain(commit_stream)
        .map_ok(move |item| {
            let weight = item.weight();
            WeightedItem::tracked(item, &weight_observer, weight)
        })
        .boxed();
    Ok((combined, commit_count))
}

/// Convert the provided tag entries into a stream of packfile items
fn tag_entries_to_stream<'a>(
    fetch_container: FetchContainer,
    tag_entries: FxHashSet<GitSha1>,
    weight_observer: OptionalWeightObserver,
) -> BoxStream<'a, Result<WeightedItem<PackfileItem>>> {
    let FetchContainer {
        ctx,
        blobstore,
        packfile_item_inclusion,
        concurrency,
        ..
    } = fetch_container;
    stream::iter(tag_entries.into_iter().map(Ok))
        .map_ok(move |tag_hash| {
            let blobstore = blobstore.clone();
            let ctx = ctx.clone();
            async move {
                let git_objectid = tag_hash.to_object_id()?;
                base_packfile_item(
                    ctx,
                    blobstore.clone(),
                    ObjectIdentifierType::NonBlobObjects(git_objectid), // Since we know its not a blob
                    packfile_item_inclusion,
                )
                .await
            }
        })
        .try_buffered(concurrency.tags)
        .map_ok(move |item| {
            let weight = item.weight();
            WeightedItem::tracked(item, &weight_observer, weight)
        })
        .boxed()
}

/// Create a stream of packfile items containing tag objects that need to be included in the packfile/bundle while also
/// returning the total number of tags included in the stream
async fn tag_packfile_stream<'a>(
    ctx: &CoreContext,
    fetch_container: FetchContainer,
    repo: &'a impl Repo,
    bookmarks: &GitBookmarks,
    weight_observer: OptionalWeightObserver,
) -> Result<(BoxStream<'a, Result<WeightedItem<PackfileItem>>>, usize)> {
    // Since we need the count of items, we would have to consume the stream either for counting or collecting the items.
    // This is fine, since unlike commits, blobs and trees there will only be thousands of tags in the worst case.
    let annotated_tags = stream::iter(bookmarks.entries.keys())
        .filter_map(async |bookmark| {
            // If the bookmark is actually a tag but there is no mapping in bonsai_tag_mapping table for it, then it
            // means that its a simple tag and won't be included in the packfile as an object. If a mapping exists, then
            // it will be included in the packfile as a raw Git

            // NOTE: There is no need to check if the bookmark is a tag. If its present in bonsai_tag_mapping table, then it
            // is an annotated tag
            let tag_name = bookmark.name().to_string();
            repo.bonsai_tag_mapping()
                .get_entry_by_tag_name(
                    ctx,
                    tag_name.clone(),
                    bonsai_tag_mapping::Freshness::MaybeStale,
                )
                .await
                .with_context(|| {
                    format!("Error in getting bonsai_tag_mapping entry for tag name {tag_name}")
                })
                .transpose()
        })
        .try_collect::<Vec<_>>()
        .await?;
    let annotated_tags = tag_entries_to_hashes(
        annotated_tags,
        fetch_container.ctx.clone(),
        fetch_container.blobstore.clone(),
        fetch_container.concurrency.tags,
    )
    .await?;
    let tags_count = annotated_tags.len();
    let tag_stream = tag_entries_to_stream(fetch_container, annotated_tags, weight_observer);
    Ok((tag_stream, tags_count))
}

/// Create a stream of packfile items containing annotated tag objects that exist in the repo
/// and point to a commit within the set of commits requested by the client
async fn tags_packfile_stream<'a>(
    fetch_container: FetchContainer,
    repo: &'a impl Repo,
    requested_commits: Vec<ChangesetId>,
    requested_tag_names: Arc<FxHashSet<String>>,
    refs_source: RefsSource,
    weight_observer: OptionalWeightObserver,
) -> Result<(BoxStream<'a, Result<WeightedItem<PackfileItem>>>, usize)> {
    let (ctx, filter, blobstore, concurrency) = (
        fetch_container.ctx.clone(),
        fetch_container.filter.clone(),
        fetch_container.blobstore.clone(),
        fetch_container.concurrency,
    );
    let include_tags = if let Some(filter) = filter.as_ref() {
        filter.include_tags()
    } else {
        true
    };
    let requested_commits: Arc<FxHashSet<ChangesetId>> =
        Arc::new(requested_commits.into_iter().collect());
    // Fetch all the tags that point to some commit in the given set of commits.
    // NOTE: Fun git trick. If the client says it doesn't want tags, then instead of excluding all tags (like regular systems)
    // we still send the tags that were explicitly part of the client's WANT request :)
    let required_tag_names = match include_tags {
        true if !requested_commits.is_empty() => list_tags(&ctx, repo, refs_source)
            .await
            .map(|entries| {
                entries
                    .into_iter()
                    .filter_map(|(bookmark, (cs_id, _))| {
                        if requested_commits.contains(&cs_id) {
                            Some(bookmark.name().to_string())
                        } else {
                            None
                        }
                    })
                    .collect::<FxHashSet<_>>()
            })
            .context("Error in getting tags pointing to input set of commits")?,
        _ => FxHashSet::default(),
    };
    if required_tag_names.is_empty() && requested_tag_names.is_empty() {
        return Ok((stream::empty().boxed(), 0));
    }
    // Fetch entries corresponding to annotated tags in the repo or with names
    // that match the requested tag names
    let tag_entries = repo
        .bonsai_tag_mapping()
        .get_all_entries(&ctx)
        .await
        .context("Error in getting tags during fetch")?
        .into_iter()
        .filter(|entry| {
            required_tag_names.contains(&entry.tag_name)
                || requested_tag_names.contains(&entry.tag_name)
        })
        .collect::<Vec<_>>();
    let exhaustive_tag_entries =
        tag_entries_to_hashes(tag_entries, ctx, blobstore, concurrency.tags).await?;

    let tags_count = exhaustive_tag_entries.len();
    let tag_stream =
        tag_entries_to_stream(fetch_container, exhaustive_tag_entries, weight_observer);
    Ok((tag_stream, tags_count))
}

/// Based on the input request parameters, generate a stream of `PackfileItem`s that
/// can be written into a pack file
pub async fn generate_pack_item_stream<'a>(
    ctx: CoreContext,
    repo: &'a impl Repo,
    request: PackItemStreamRequest,
) -> Result<PackItemStreamResponse<'a>> {
    // We need to include the bookmarks (i.e. branches, tags) in the pack based on the request parameters
    let bookmarks = bookmarks(&ctx, repo, &request.requested_refs, request.refs_source)
        .await
        .with_context(|| {
            format!(
                "Error in fetching bookmarks for repo {}",
                repo.repo_identity().name()
            )
        })?;
    let ctx = Arc::new(ctx);
    let fetch_container = FetchContainer::new(
        ctx.clone(),
        repo,
        request.delta_inclusion,
        Arc::new(None),
        request.concurrency,
        request.packfile_item_inclusion,
        Arc::new(None),
        request.chain_breaking_mode,
        repo.cgdm_changeset_divider_arc(),
    )?;
    // Get all the commits that are reachable from the bookmarks
    let mut target_commits = repo
        .commit_graph()
        .ancestors_difference_stream(
            &ctx,
            bookmarks.entries.values().copied().collect(),
            request.have_heads.clone(),
        )
        .await
        .context("Error in getting ancestors difference while generating packitem stream")?
        .try_collect::<Vec<_>>()
        .await?;
    let mut bookmarks = bookmarks
        .clone()
        .try_into_git_bookmarks(&ctx, repo)
        .await
        .context("Error while converting bookmarks to Git format during upload-pack")?;
    let bookmarks = bookmarks
        .with_content_refs(ctx.as_ref(), repo)
        .await
        .context("Error while getting content refs during upload-pack")?;
    // Reverse the list of commits so that we can prevent delta cycles from appearing in the packfile
    target_commits.reverse();
    let divided_changesets = fetch_container
        .cgdm_changeset_divider
        .divide(target_commits);
    // STEP 1: Get the count of distinct blob and tree objects to be included in the packfile/bundle.
    let (trees_and_blobs_count, base_set) =
        trees_and_blobs_count(fetch_container.clone(), divided_changesets.clone(), vec![])
            .await
            .context("Error while calculating object count")?;

    // STEP 2: Create a mapping of all known bookmarks (i.e. branches, tags) and the commit that they point to. The commit should be represented
    // as a Git hash instead of a Bonsai hash since it will be part of the packfile/bundle
    let mut refs_to_include = refs_to_include(ctx.as_ref(), repo, bookmarks, request.tag_inclusion)
        .await
        .context("Error while determining refs to include in the pack")?;

    // STEP 2.5: Add symrefs to the refs_to_include map based on the request parameters
    include_symrefs(&ctx, repo, request.requested_symrefs, &mut refs_to_include)
        .await
        .context("Error while adding symrefs to included set of refs")?;

    // STEP 3: Get the stream of blob and tree packfile items (with deltas where possible) to include in the pack/bundle. Note that
    // we have already counted these items as part of object count.
    let tree_and_blob_stream = tree_and_blob_packfile_stream(
        fetch_container.clone(),
        divided_changesets.clone(),
        Arc::new(base_set),
        vec![],
        None, // No weight tracking for bundle generation
    )
    .await
    .context("Error while generating blob and tree packfile item stream")?;

    // STEP 4: Get the stream of commit packfile items to include in the pack/bundle. Note that we have already counted these items
    // as part of object count.
    let (commit_stream, commits_count) =
        commit_packfile_stream(fetch_container.clone(), repo, divided_changesets, None)
            .await
            .context("Error while generating commit packfile item stream")?;

    // STEP 5: Get the stream of tag packfile items to include in the pack/bundle. Note that we have not yet included the tag count in the
    // total object count so we will need the stream + count of elements in the stream
    let (tag_stream, tags_count) =
        tag_packfile_stream(ctx.as_ref(), fetch_container.clone(), repo, bookmarks, None)
            .await
            .context("Error while generating tag packfile item stream")?;
    // Compute the overall object count by summing the trees, blobs, tags and commits count
    let object_count = commits_count + trees_and_blobs_count + tags_count;

    // STEP 6: Combine all streams together and return the response. The ordering of the streams in this case is irrelevant since the commit
    // and tag stream include full objects and the tree_and_blob_stream has deltas in the correct order.
    let packfile_stream = tag_stream
        .chain(commit_stream)
        .chain(tree_and_blob_stream)
        .boxed();
    let response = PackItemStreamResponse::new(
        packfile_stream,
        object_count,
        refs_to_include.into_iter().collect(),
    );
    Ok(response)
}

/// Based on the input request parameters, generate the response to the
/// ls-refs request command
pub async fn ls_refs_response(
    ctx: &CoreContext,
    repo: &impl Repo,
    request: LsRefsRequest,
) -> Result<LsRefsResponse> {
    // We need to include the bookmarks (i.e. branches, tags) based on the request parameters
    let mut bookmarks = bookmarks(ctx, repo, &request.requested_refs, request.refs_source)
        .await
        .with_context(|| {
            format!(
                "Error in fetching bookmarks for repo {}",
                repo.repo_identity().name()
            )
        })?
        .try_into_git_bookmarks(ctx, repo)
        .await
        .context("Error while converting bookmarks to Git format during ls-refs")?;
    let bookmarks = bookmarks
        .with_content_refs(ctx, repo)
        .await
        .context("Error while getting content refs during ls-refs")?;
    // Convert the above bookmarks into refs that can be sent in the response
    let mut refs_to_include = refs_to_include(ctx, repo, bookmarks, request.tag_inclusion)
        .await
        .context("Error while determining refs to include in the response")?;

    // Add symrefs to the refs_to_include map based on the request parameters
    include_symrefs(ctx, repo, request.requested_symrefs, &mut refs_to_include)
        .await
        .context("Error while adding symrefs to included set of refs")?;

    Ok(LsRefsResponse::new(refs_to_include.into_iter().collect()))
}

/// Based on the input request parameters, generate the response to the
/// fetch request command
pub async fn fetch_response<'a>(
    ctx: CoreContext,
    repo: &'a impl Repo,
    mut request: FetchRequest,
    progress_writer: Sender<String>,
    perf_scuba: MononokeScubaSampleBuilder,
    weight_observer: OptionalWeightObserver,
) -> Result<FetchResponse<'a>> {
    let delta_inclusion = DeltaInclusion::standard();
    let filter = Arc::new(request.filter.clone());
    let packfile_item_inclusion = PackfileItemInclusion::FetchAndStore;
    let ctx = Arc::new(ctx);
    let shallow_info = Arc::new(request.shallow_info.take());
    let fetch_container = FetchContainer::new(
        ctx.clone(),
        repo,
        delta_inclusion,
        filter.clone(),
        request.concurrency,
        packfile_item_inclusion,
        shallow_info.clone(),
        request.chain_breaking_mode,
        repo.cgdm_changeset_divider_arc(),
    )?;
    progress_writer
        .send(format!(
            "Client correlator: {:?}\n",
            ctx.client_correlator()
        ))
        .await?;
    // Convert the base commits and head commits, which are represented as Git hashes, into Bonsai hashes
    // If the input contains tag object Ids, fetch the corresponding tag names
    progress_writer
        .send("Converting HAVE Git commits to Bonsais\n".to_string())
        .await?;
    let translated_sha_bases =
        git_shas_to_bonsais(&ctx, repo, request.bases.iter(), request.refs_source)
            .try_timed()
            .await
            .context("Error converting base Git commits to Bonsai during fetch")?
            .log_future_stats(
                perf_scuba.clone(),
                "Converted HAVE Git commits to Bonsais",
                "Read".to_string(),
            );
    let fetch_container = FetchContainer {
        boundary_client_tree: boundary_client_tree(
            &fetch_container,
            &request,
            repo.repo_identity().name(),
        )
        .await?,
        ..fetch_container
    };
    progress_writer
        .send("Converting WANT Git commits to Bonsais\n".to_string())
        .await?;
    let translated_sha_heads =
        git_shas_to_bonsais(&ctx, repo, request.heads.iter(), request.refs_source)
            .try_timed()
            .await
            .context("Error converting head Git commits to Bonsai during fetch")?
            .log_future_stats(
                perf_scuba.clone(),
                "Converted WANT Git commits to Bonsais",
                "Read".to_string(),
            );
    // Get the stream of commits between the bases and heads
    // NOTE: Another Git magic. The filter spec includes an option that the client can use to exclude commit-type objects. But, even if the client
    // uses that filter, we just ignore it and send all the commits anyway :)
    progress_writer
        .send("Collecting Bonsai commits to send to client\n".to_string())
        .await?;
    let mut target_commits = commits(
        &ctx,
        repo,
        translated_sha_heads.bonsais.clone(),
        translated_sha_bases.bonsais.clone(),
        &shallow_info,
    )
    .try_timed()
    .await?
    .log_future_stats(
        perf_scuba.clone(),
        "Collected Bonsai commits to send to client",
        "Read".to_string(),
    );
    // Reverse the list of commits so that we can prevent delta cycles from appearing in the packfile
    target_commits.reverse();
    let divided_changesets = fetch_container
        .cgdm_changeset_divider
        .divide(target_commits.clone());
    progress_writer
        .send("Counting number of objects to be sent in packfile\n".to_string())
        .await?;
    // Get the count of unique blob and tree objects to be included in the packfile
    let (trees_and_blobs_count, base_set) = trees_and_blobs_count(
        fetch_container.clone(),
        divided_changesets.clone(),
        translated_sha_heads.non_tag_non_commit_oids.clone(),
    )
    .try_timed()
    .await
    .context("Error while calculating object count during fetch")?
    .log_future_stats(
        perf_scuba.clone(),
        "Counted number of objects to be sent in packfile",
        "Read".to_string(),
    );
    // Get the stream of blob and tree packfile items (with deltas where possible) to include in the pack/bundle. Note that
    // we have already counted these items as part of object count.
    progress_writer
        .send("Generating trees and blobs stream\n".to_string())
        .await?;
    let weight_observer_for_commits = weight_observer.clone();
    let weight_observer_for_tags = weight_observer.clone();
    let tree_and_blob_stream = tree_and_blob_packfile_stream(
        fetch_container.clone(),
        divided_changesets.clone(),
        Arc::new(base_set),
        translated_sha_heads.non_tag_non_commit_oids,
        weight_observer,
    )
    .try_timed()
    .await
    .context("Error while generating blob and tree packfile item stream during fetch")?
    .log_future_stats(
        perf_scuba.clone(),
        "Generated trees and blobs stream",
        "Read".to_string(),
    );
    // Get the stream of commit packfile items to include in the pack/bundle. Note that we have already counted these items
    // as part of object count.
    progress_writer
        .send("Generating commits stream\n".to_string())
        .await?;
    let (commit_stream, commits_count) = commit_packfile_stream(
        fetch_container.clone(),
        repo,
        divided_changesets,
        weight_observer_for_commits,
    )
    .try_timed()
    .await
    .context("Error while generating commit packfile item stream during fetch")?
    .log_future_stats(
        perf_scuba.clone(),
        "Generated commits stream",
        "Read".to_string(),
    );
    // Get the stream of all annotated tag items in the repo
    progress_writer
        .send("Generating tags stream\n".to_string())
        .await?;
    let (tag_stream, tags_count) = tags_packfile_stream(
        fetch_container,
        repo,
        target_commits,
        translated_sha_heads.tag_names.clone(),
        request.refs_source,
        weight_observer_for_tags,
    )
    .try_timed()
    .await
    .context("Error while generating tag packfile item stream during fetch")?
    .log_future_stats(
        perf_scuba.clone(),
        "Generated tags stream",
        "Read".to_string(),
    );
    // Combine all streams together and return the response. The ordering of the streams in this case is irrelevant since the commit
    // and tag stream include full objects and the tree_and_blob_stream has deltas in the correct order.
    // Weight tracking happens in PackfileWriter::write — add when item arrives, remove after written.
    let packfile_stream = tag_stream
        .chain(commit_stream)
        .chain(tree_and_blob_stream)
        .boxed();
    progress_writer
        .send("Sending packfile stream\n".to_string())
        .await?;
    Ok(FetchResponse::new(
        packfile_stream,
        commits_count,
        trees_and_blobs_count,
        tags_count,
    ))
}

/// Based on the input request parameters, generate the information for shallow info section
pub async fn shallow_info(
    ctx: CoreContext,
    repo: &impl Repo,
    request: ShallowInfoRequest,
) -> Result<ShallowInfoResponse> {
    let ctx = Arc::new(ctx);
    // Convert the requested head object ids to bonsais so that we can use Mononoke commit graph
    let translated_sha_heads = git_shas_to_bonsais(
        &ctx,
        repo,
        request.heads.iter(),
        RefsSource::WarmBookmarksCache,
    )
    .await
    .context("Error converting head Git commits to Bonsai during shallow-info")?;
    // Convert the requested shallow object ids to bonsais so that we can use Mononoke commit graph
    let translated_shallow_commits = git_shas_to_bonsais(
        &ctx,
        repo,
        request.shallow.iter(),
        RefsSource::WarmBookmarksCache,
    )
    .await
    .context("Error converting shallow Git commits to Bonsai during shallow-info")?;
    // Convert the provided have object ids to bonsais so that we can use Mononoke commit graph
    let translated_sha_bases = git_shas_to_bonsais(
        &ctx,
        repo,
        request.bases.iter(),
        RefsSource::WarmBookmarksCache,
    )
    .await
    .context("Error converting base Git commits to Bonsai during shallow-info")?;
    let shallow_commits = ordered_bonsai_git_mappings_by_bonsai(
        &ctx,
        repo,
        translated_shallow_commits.bonsais.clone(),
    )
    .await
    .context("Error fetching Git mappings for shallow bonsais")?;
    let ancestors_within_distance = match &request.variant {
        ShallowVariant::FromServerWithDepth(depth) => repo
            .commit_graph()
            .ancestors_within_distance(&ctx, translated_sha_heads.bonsais, (*depth - 1) as u64)
            .await
            .context("Error in getting ancestors within distance from heads commits during shallow-info")?,
        ShallowVariant::FromClientWithDepth(depth) => repo
            .commit_graph()
            .ancestors_within_distance(&ctx, translated_shallow_commits.bonsais.clone(), *depth as u64)
            .await
            .context("Error in getting ancestors within distance from shallow commits during shallow-info")?,
        ShallowVariant::FromServerWithTime(time) => ancestors_after_time(&ctx, repo, translated_sha_heads.bonsais, *time)
            .await
            .context("Error in getting ancestors after time during shallow-info")?,
        ShallowVariant::FromServerExcludingRefs(excluded_refs) => ancestors_excluding(&ctx, repo, translated_sha_heads.bonsais, excluded_refs.clone())
            .await
            .context("Error in getting ancestors excluding refs during shallow-info")?,
        ShallowVariant::None => AncestorsWithinDistance::default(),
    };
    // We might decide not to send some objects based on the client's HAVES and SHALLOW but for reporting purposes in shallow section
    // of Git protocol, we need to provide visibility into all eligible commits. That's the purpose of info_commits
    let info_commits = ShallowCommits {
        commits: ordered_bonsai_git_mappings_by_bonsai(
            &ctx,
            repo,
            ancestors_within_distance.ancestors.clone(),
        )
        .await
        .context("Error fetching Git mappings for boundary bonsais")?,
        boundary_commits: ordered_bonsai_git_mappings_by_bonsai(
            &ctx,
            repo,
            ancestors_within_distance.boundaries.clone(),
        )
        .await
        .context("Error fetching Git mappings for boundary bonsais")?,
    };
    // A refetch passes shallow markers but no haves. The markers establish the
    // client's history boundaries, not possession of their trees and blobs.
    let client_commits = if request.bases.is_empty()
        && !translated_shallow_commits.bonsais.is_empty()
        && matches!(request.variant, ShallowVariant::FromServerWithDepth(_))
        && absolute_depth_pruning_enabled(repo.repo_identity().name())
    {
        FxHashSet::default()
    } else {
        let mut client_commits = repo
            .commit_graph()
            .ancestors_difference(
                &ctx,
                translated_sha_bases.bonsais,
                translated_shallow_commits.bonsais.clone(),
            )
            .await
            .context("Error in fetching difference of ancestors between client haves and shallow")?
            .into_iter()
            .collect::<FxHashSet<_>>();
        client_commits.extend(translated_shallow_commits.bonsais);
        client_commits
    };
    let boundaries = ancestors_within_distance
        .boundaries
        .into_iter()
        .filter(|commit| !client_commits.contains(commit))
        .collect();
    let ancestors = ancestors_within_distance
        .ancestors
        .into_iter()
        .filter(|commit| !client_commits.contains(commit))
        .collect();

    let boundary_commits = ordered_bonsai_git_mappings_by_bonsai(&ctx, repo, boundaries)
        .await
        .context("Error fetching Git mappings for boundary bonsais")?;
    let target_commits = ordered_bonsai_git_mappings_by_bonsai(&ctx, repo, ancestors)
        .await
        .context("Error fetching Git mappings for target bonsais")?;
    let packfile_commits = ShallowCommits {
        commits: target_commits,
        boundary_commits,
    };
    Ok(ShallowInfoResponse::new(
        packfile_commits,
        info_commits,
        shallow_commits,
    ))
}
