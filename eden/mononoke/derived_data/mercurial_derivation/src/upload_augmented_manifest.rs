/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Build augmented manifests for trees at upload time, before the changeset
//! that references them exists.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::ops::Bound;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use acl_manifest::AclChildNode;
use acl_manifest::DirectoryAclInputs;
use acl_manifest::acl_node_for_directory;
use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use blobstore::KeyedBlobstore;
use blobstore::Loadable;
use blobstore::LoadableError;
use blobstore::Storable;
use bounded_traversal::bounded_traversal_dag;
use bounded_traversal::bounded_traversal_stream;
use cloned::cloned;
use context::CoreContext;
use either::Either;
use filestore::FetchKey;
use futures::FutureExt;
use futures::StreamExt;
use futures::TryStreamExt;
use futures::future;
use futures::stream;
use futures_retry::retry;
use manifest::Entry;
use mercurial_types::HgAugmentedManifestEntry;
use mercurial_types::HgAugmentedManifestEnvelope;
use mercurial_types::HgAugmentedManifestId;
use mercurial_types::HgFileNodeId;
use mercurial_types::HgManifestEnvelope;
use mercurial_types::HgManifestId;
use mercurial_types::HgNodeHash;
use mercurial_types::ShardedHgAugmentedManifest;
use mercurial_types::blobs::HgBlobManifest;
use mercurial_types::sharded_augmented_manifest::HgAugmentedDirectoryNode;
use mercurial_types::sharded_augmented_manifest::HgAugmentedFileLeafNode;
use mononoke_macros::mononoke;
use mononoke_types::ContentId;
use mononoke_types::FileType;
use mononoke_types::MPathElement;
use mononoke_types::TrieMap;
use mononoke_types::acl_manifest::AclManifestDirectoryEntry;
use mononoke_types::acl_manifest::AclManifestDirectoryRestriction;
use mononoke_types::sharded_map_v2::LoadableShardedMapV2Node;
use mononoke_types::sharded_map_v2::ShardedMapV2Node;
use mononoke_types::typed_hash::AclManifestId;
use restricted_paths_common::RestrictedPathsConfigBased;
use smallvec::SmallVec;
use sorted_vector_map::SortedVectorMap;
use thiserror::Error;
use tokio_util::task::AbortOnDropHandle;
use topo_sort::strongly_connected_components;

use crate::derive_hg_augmented_manifest::validate_augmented_manifest_element;

/// Per tree build, so it multiplies with `MAX_CONCURRENT_TREE_BUILDS`.
const MAX_CONCURRENT_CHILD_LOOKUPS: usize = 100;
/// Each build runs on its own task, so this is also how many cores one upload
/// can use, and its memory grows with it.
const MAX_CONCURRENT_TREE_BUILDS: usize = 6;
const MAX_CONCURRENT_ENVELOPE_STORES: usize = 100;

type SmallBinary = SmallVec<[u8; 24]>;
type HgEntry = Entry<HgManifestId, (FileType, HgFileNodeId)>;
type Subentries =
    TrieMap<Either<HgAugmentedManifestEntry, LoadableShardedMapV2Node<HgAugmentedManifestEntry>>>;

#[derive(Debug, Error)]
pub enum UploadTreeBuildError {
    /// A tree was uploaded before a child it contains.
    #[error(
        "tree {tree} contains {name} ({child}), which is neither built in this batch nor already derived"
    )]
    MissingChild {
        tree: HgNodeHash,
        name: MPathElement,
        child: HgNodeHash,
    },
    /// A file's content metadata is not stored.
    #[error(
        "missing content metadata for {content_id}; content must be uploaded before the trees that list it"
    )]
    MissingContentMetadata { content_id: ContentId },
}

#[derive(Debug, Clone)]
pub enum DirectoryAcl {
    /// No ACL file and no child with an ACL node, so nothing was built.
    NotNeeded,
    /// Built but came to nothing, e.g. an ACL file that does not parse.
    Empty,
    Node(AclManifestDirectoryEntry),
}

impl DirectoryAcl {
    fn node(&self) -> Option<&AclManifestDirectoryEntry> {
        match self {
            Self::Node(entry) => Some(entry),
            Self::NotNeeded | Self::Empty => None,
        }
    }
}

/// A built tree, shared with the batch trees that contain it and those whose
/// first parent it is.
#[derive(Clone)]
struct BuiltTree {
    node_id: HgNodeHash,
    acl: DirectoryAcl,
    level: usize,
    envelope: HgAugmentedManifestEnvelope,
    /// The ACL pointer of each child directory that has one.
    acl_children: BTreeMap<MPathElement, AclManifestId>,
}

#[derive(Debug)]
pub struct UploadTreeAugmented {
    pub node_id: HgNodeHash,
    pub acl: DirectoryAcl,
    /// 0 for a tree containing no other batch tree, else one above its highest child.
    pub level: usize,
    pub envelope: HgAugmentedManifestEnvelope,
}

impl From<BuiltTree> for UploadTreeAugmented {
    fn from(tree: BuiltTree) -> Self {
        let BuiltTree {
            node_id,
            acl,
            level,
            envelope,
            acl_children: _,
        } = tree;
        Self {
            node_id,
            acl,
            level,
            envelope,
        }
    }
}

struct ChildNode {
    directory: HgAugmentedDirectoryNode,
    acl: Option<AclChildNode>,
}

struct ParsedTree {
    node_id: HgNodeHash,
    manifest: HgBlobManifest,
}

#[derive(Default)]
struct TreeChildren {
    in_batch: Vec<(MPathElement, HgNodeHash)>,
    /// Not in the batch, so they must already be derived.
    external: Vec<(MPathElement, HgNodeHash)>,
}

#[derive(Clone, Copy)]
struct ChildSources<'a> {
    children: &'a TreeChildren,
    /// Trees built earlier in the same batch.
    siblings: &'a HashMap<HgNodeHash, &'a BuiltTree>,
}

/// The tree a build reuses the unchanged entries and shards of.
#[derive(Clone, Copy)]
enum FirstParent<'a> {
    None,
    /// Built earlier in the same batch, and not stored yet.
    Built {
        files: &'a SortedVectorMap<MPathElement, HgEntry>,
        tree: &'a BuiltTree,
    },
    /// Outside the batch, so stored if it was ever derived.
    Stored(HgNodeHash),
}

/// The first parent as a build uses it: its entries in the form of the
/// uploaded tree's, to tell which names changed, and its map, to reuse.
struct Base<'a> {
    files: Cow<'a, SortedVectorMap<MPathElement, HgEntry>>,
    subentries: ShardedMapV2Node<HgAugmentedManifestEntry>,
    acl_manifest_directory_id: Option<AclManifestId>,
    acl_children: Cow<'a, BTreeMap<MPathElement, AclManifestId>>,
    /// Built in this batch, so its entries for children in the batch are
    /// those children's builds.
    built: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum BuildNode {
    /// Above the batch's top trees, since the traversal needs a single start.
    Root,
    Tree(usize),
}

fn directory_node(envelope: &HgAugmentedManifestEnvelope) -> HgAugmentedDirectoryNode {
    HgAugmentedDirectoryNode {
        treenode: envelope.augmented_manifest.hg_node_id,
        augmented_manifest_id: envelope.augmented_manifest_id,
        augmented_manifest_size: envelope.augmented_manifest_size,
        acl_manifest_directory_id: envelope.augmented_manifest.acl_manifest_directory_id,
    }
}

/// Build an augmented manifest for every uploaded tree, without storing any.
/// A tree is built after the batch trees it contains and after its first
/// parent when that is in the batch, reusing the parent's unchanged entries
/// and shards. A child neither in the batch nor already derived fails the
/// whole batch.
pub async fn build_augmented_manifests_for_uploaded_trees(
    ctx: &CoreContext,
    blobstore: &Arc<dyn KeyedBlobstore>,
    restricted_paths: &Arc<RestrictedPathsConfigBased>,
    trees: Vec<HgManifestEnvelope>,
) -> Result<Vec<UploadTreeAugmented>> {
    let trees = trees
        .into_iter()
        .map(|envelope| {
            let node_id = envelope.node_id();
            let manifest = HgBlobManifest::parse(envelope).with_context(|| {
                format!("parsing uploaded Mercurial manifest for tree {node_id}")
            })?;
            anyhow::Ok(ParsedTree { node_id, manifest })
        })
        .collect::<Result<Vec<_>>>()?;
    let trees = Arc::new(trees);

    // Edges are node ids, not paths: identical subtrees are one node.
    let index_by_node: HashMap<HgNodeHash, usize> = trees
        .iter()
        .enumerate()
        .map(|(index, tree)| (tree.node_id, index))
        .collect();
    let (contains, tree_children): (Vec<Vec<usize>>, Vec<TreeChildren>) = trees
        .iter()
        .map(|tree| {
            tree.manifest.content().files.iter().fold(
                (Vec::new(), TreeChildren::default()),
                |(mut contains, mut children), (name, entry)| {
                    let Entry::Tree(id) = entry else {
                        return (contains, children);
                    };
                    let node_id = id.into_nodehash();
                    match index_by_node.get(&node_id) {
                        Some(&index) => {
                            contains.push(index);
                            children.in_batch.push((name.clone(), node_id));
                        }
                        None => children.external.push((name.clone(), node_id)),
                    }
                    (contains, children)
                },
            )
        })
        .unzip();
    let tree_children = Arc::new(tree_children);
    let first_parents = first_parents_in_batch(&trees, &index_by_node, &contains);

    let mut contained = vec![false; trees.len()];
    for &child in contains.iter().flatten() {
        contained[child] = true;
    }
    let top_trees: Vec<BuildNode> = (0..trees.len())
        .filter(|&index| !contained[index])
        .map(BuildNode::Tree)
        .collect();
    // By batch position, so the output order does not depend on build order.
    let built: Mutex<Vec<Option<Arc<BuiltTree>>>> =
        Mutex::new(trees.iter().map(|_| None).collect());

    let (trees, contains, tree_children, first_parents, built_ref) =
        (&trees, &contains, &tree_children, &first_parents, &built);
    let traversed = bounded_traversal_dag(
        MAX_CONCURRENT_TREE_BUILDS,
        BuildNode::Root,
        move |node| {
            let children = match node {
                BuildNode::Root => top_trees.clone(),
                // The first parent goes last, where the fold looks for it.
                BuildNode::Tree(index) => contains[index]
                    .iter()
                    .chain(&first_parents[index])
                    .map(|&child| BuildNode::Tree(child))
                    .collect(),
            };
            future::ok((node, children)).boxed()
        },
        move |node, children: bounded_traversal::Iter<Option<Arc<BuiltTree>>>| {
            let mut children: Vec<Arc<BuiltTree>> = children.flatten().collect();
            async move {
                let BuildNode::Tree(index) = node else {
                    return Ok(None);
                };
                let built_first_parent = first_parents[index]
                    .map(|parent| {
                        let tree = children
                            .pop()
                            .context("the first parent is the last child")?;
                        anyhow::Ok((parent, tree))
                    })
                    .transpose()?;
                let node_id = trees[index].node_id;
                let level = children
                    .iter()
                    .map(|child| child.level + 1)
                    .max()
                    .unwrap_or(0);
                // On its own task, so the batch's builds run on several cores.
                let build = {
                    cloned!(ctx, blobstore, restricted_paths, trees, tree_children);
                    async move {
                        let manifest = &trees[index].manifest;
                        let first_parent = match &built_first_parent {
                            Some((parent, tree)) => FirstParent::Built {
                                files: &trees[*parent].manifest.content().files,
                                tree,
                            },
                            None => manifest.p1().map_or(FirstParent::None, FirstParent::Stored),
                        };
                        let siblings = children
                            .iter()
                            .map(|child| (child.node_id, child.as_ref()))
                            .collect();
                        build_uploaded_tree(
                            &ctx,
                            &blobstore,
                            &restricted_paths,
                            manifest,
                            first_parent,
                            ChildSources {
                                children: &tree_children[index],
                                siblings: &siblings,
                            },
                        )
                        .await
                    }
                };
                // Aborted if the request fails or goes away, as an inline build
                // would be dropped.
                let (envelope, acl, acl_children) =
                    AbortOnDropHandle::new(mononoke::spawn_task(build))
                        .await
                        .with_context(|| {
                            format!("the build task for uploaded tree {node_id} did not finish")
                        })?
                        .with_context(|| {
                            format!("building the augmented manifest for uploaded tree {node_id}")
                        })?;
                let built_tree = Arc::new(BuiltTree {
                    node_id,
                    acl,
                    level,
                    envelope,
                    acl_children,
                });
                built_ref
                    .lock()
                    .expect("should not be poisoned, nothing panics while holding it")[index] =
                    Some(built_tree.clone());
                anyhow::Ok(Some(built_tree))
            }
            .boxed()
        },
    )
    .await?;

    traversed.context("the uploaded batch contains a cycle")?;
    let built = built
        .into_inner()
        .expect("should not be poisoned, nothing panics while holding it")
        .into_iter()
        .collect::<Option<Vec<_>>>()
        .context("the uploaded batch contains a cycle")?;
    Ok(built
        .into_iter()
        .map(|tree| Arc::unwrap_or_clone(tree).into())
        .collect())
}

/// Each tree's first parent, when it is in the batch and waiting for it closes
/// no cycle. Client-chosen node ids can make first parents loop, alone or
/// through the trees they contain, so a first parent in the same strongly
/// connected component is not waited for; a cycle of contained trees alone is
/// left for the build to report.
fn first_parents_in_batch(
    trees: &[ParsedTree],
    index_by_node: &HashMap<HgNodeHash, usize>,
    contains: &[Vec<usize>],
) -> Vec<Option<usize>> {
    let first_parents: Vec<Option<usize>> = trees
        .iter()
        .map(|tree| {
            tree.manifest
                .p1()
                .and_then(|p1| index_by_node.get(&p1).copied())
        })
        .collect();
    let edges: Vec<Vec<usize>> = contains
        .iter()
        .zip(&first_parents)
        .map(|(children, first_parent)| children.iter().chain(first_parent).copied().collect())
        .collect();
    let component = strongly_connected_components(&edges);
    first_parents
        .into_iter()
        .enumerate()
        .map(|(tree, first_parent)| {
            first_parent.filter(|&parent| component[parent] != component[tree])
        })
        .collect()
}

/// Store the built envelopes, concurrently and in no order.
pub async fn store_uploaded_tree_envelopes(
    ctx: &CoreContext,
    blobstore: &Arc<dyn KeyedBlobstore>,
    built: &[UploadTreeAugmented],
) -> Result<()> {
    // Collected first: inlined into `stream::iter` the closure is not
    // higher-ranked and callers cannot prove `Send`.
    let stores: Vec<_> = built
        .iter()
        .map(|tree| tree.envelope.clone().store(ctx, blobstore))
        .collect();
    stream::iter(stores)
        .buffer_unordered(MAX_CONCURRENT_ENVELOPE_STORES)
        .try_for_each(|_| future::ok(()))
        .await
}

async fn build_uploaded_tree(
    ctx: &CoreContext,
    blobstore: &Arc<dyn KeyedBlobstore>,
    restricted_paths: &RestrictedPathsConfigBased,
    manifest: &HgBlobManifest,
    first_parent: FirstParent<'_>,
    sources: ChildSources<'_>,
) -> Result<(
    HgAugmentedManifestEnvelope,
    DirectoryAcl,
    BTreeMap<MPathElement, AclManifestId>,
)> {
    let (built, _attempts) = retry(
        |_| {
            build_uploaded_tree_once(
                ctx,
                blobstore,
                restricted_paths,
                manifest,
                first_parent,
                sources,
            )
        },
        Duration::from_millis(100),
    )
    .binary_exponential_backoff()
    .max_attempts(3)
    .retry_if(|_, err: &anyhow::Error| is_missing_dependency(err, sources))
    .await?;
    Ok(built)
}

fn is_missing_dependency(err: &anyhow::Error, sources: ChildSources<'_>) -> bool {
    err.chain().any(|cause| {
        if let Some(UploadTreeBuildError::MissingChild { child, .. }) =
            cause.downcast_ref::<UploadTreeBuildError>()
        {
            return sources.children.external.iter().any(|(_, id)| id == child);
        }
        matches!(
            cause.downcast_ref::<LoadableError>(),
            Some(LoadableError::Missing(key)) if key.starts_with("hgaugmentedmanifest.map2node.")
        )
    })
}

async fn build_uploaded_tree_once(
    ctx: &CoreContext,
    blobstore: &Arc<dyn KeyedBlobstore>,
    restricted_paths: &RestrictedPathsConfigBased,
    manifest: &HgBlobManifest,
    first_parent: FirstParent<'_>,
    sources: ChildSources<'_>,
) -> Result<(
    HgAugmentedManifestEnvelope,
    DirectoryAcl,
    BTreeMap<MPathElement, AclManifestId>,
)> {
    let files = &manifest.content().files;
    let base = load_base(ctx, blobstore, first_parent).await?;
    let changed = changed_names(files, base.as_ref(), &sources.children.in_batch);
    let children =
        load_changed_children(ctx, blobstore, manifest.node_id(), sources, &changed).await?;
    let (acl, acl_children) = directory_acl(
        ctx,
        blobstore,
        restricted_paths,
        manifest,
        &changed,
        &children,
        base.as_ref(),
    )
    .await?;
    let acl_overlay = acl.node().map(|entry| entry.id);

    let mut subentries = match base {
        Some(base) => unchanged_parts(ctx, blobstore, base.subentries, &changed).await?,
        None => TrieMap::default(),
    };

    let mut to_build: Vec<(MPathElement, FileType, HgFileNodeId)> = Vec::new();
    for (name, entry) in files.iter() {
        let Entry::Leaf((file_type, filenode_id)) = entry else {
            continue;
        };
        if changed.contains(name.as_ref()) {
            validate_augmented_manifest_element(name.as_ref())?;
            to_build.push((name.clone(), *file_type, *filenode_id));
        }
    }
    let leaf_futures: Vec<_> = to_build
        .into_iter()
        .map(|(name, file_type, filenode_id)| async move {
            let leaf = build_uploaded_file_leaf(ctx, blobstore, file_type, filenode_id).await?;
            anyhow::Ok((name, HgAugmentedManifestEntry::FileNode(leaf)))
        })
        .collect();
    let leaves = stream::iter(leaf_futures)
        .buffer_unordered(100)
        .try_collect::<Vec<_>>()
        .await?;

    for (name, entry) in leaves {
        subentries.insert(name, Either::Left(entry));
    }
    for (name, entry) in files.iter() {
        let Entry::Tree(id) = entry else { continue };
        if !changed.contains(name.as_ref()) {
            continue;
        }
        let child = children
            .get(name)
            .map(|child| &child.directory)
            .ok_or_else(|| {
                anyhow!(
                    "uploaded tree {} names child directory {name} ({}) with no augmented manifest",
                    manifest.node_id(),
                    id.into_nodehash(),
                )
            })?;
        validate_augmented_manifest_element(name.as_ref())?;
        subentries.insert(
            name.clone(),
            Either::Left(HgAugmentedManifestEntry::DirectoryNode(child.clone())),
        );
    }

    // The header is the client's: a mirror upload's `node_id` is not the
    // content hash, and it is the key the envelope is stored and served under.
    let augmented_manifest = ShardedHgAugmentedManifest {
        hg_node_id: manifest.node_id(),
        p1: manifest.p1(),
        p2: manifest.p2(),
        computed_node_id: manifest.computed_node_id(),
        subentries: ShardedMapV2Node::from_entries_and_partial_maps(ctx, blobstore, subentries)
            .await?,
        acl_manifest_directory_id: acl_overlay,
    };
    let (augmented_manifest_id, augmented_manifest_size) = augmented_manifest
        .clone()
        .compute_content_addressed_digest(ctx, blobstore)
        .await?;
    let envelope = HgAugmentedManifestEnvelope {
        augmented_manifest_id,
        augmented_manifest_size,
        augmented_manifest,
    };

    Ok((envelope, acl, acl_children))
}

/// Clients upload content before the trees that list it, so missing metadata
/// is an error rather than a reason to recompute it.
async fn build_uploaded_file_leaf(
    ctx: &CoreContext,
    blobstore: &impl KeyedBlobstore,
    file_type: FileType,
    filenode_id: HgFileNodeId,
) -> Result<HgAugmentedFileLeafNode> {
    let filenode = filenode_id.load(ctx, blobstore).await?;
    let content_id = filenode.content_id();
    let metadata =
        filestore::get_metadata_readonly(blobstore, ctx, &FetchKey::Canonical(content_id))
            .await?
            .flatten()
            .ok_or(UploadTreeBuildError::MissingContentMetadata { content_id })?;
    Ok(HgAugmentedFileLeafNode {
        file_type,
        filenode: filenode_id.into_nodehash(),
        total_size: metadata.total_size,
        content_blake3: metadata.seeded_blake3,
        content_sha1: metadata.sha1,
        file_header_metadata: if filenode.metadata().is_empty() {
            None
        } else {
            Some(filenode.metadata().clone())
        },
    })
}

/// No first parent, or one never derived, builds every entry from scratch.
async fn load_base<'a>(
    ctx: &CoreContext,
    blobstore: &Arc<dyn KeyedBlobstore>,
    first_parent: FirstParent<'a>,
) -> Result<Option<Base<'a>>> {
    let p1 = match first_parent {
        FirstParent::None => return Ok(None),
        FirstParent::Built { files, tree } => {
            return Ok(Some(Base {
                files: Cow::Borrowed(files),
                subentries: tree.envelope.augmented_manifest.subentries.clone(),
                acl_manifest_directory_id: tree
                    .envelope
                    .augmented_manifest
                    .acl_manifest_directory_id,
                acl_children: Cow::Borrowed(&tree.acl_children),
                built: true,
            }));
        }
        FirstParent::Stored(p1) => p1,
    };
    let Some(envelope) =
        HgAugmentedManifestEnvelope::load(ctx, blobstore, HgAugmentedManifestId::new(p1)).await?
    else {
        return Ok(None);
    };
    let augmented = envelope.augmented_manifest;
    let (files, acl_children) = augmented
        .subentries
        .clone()
        .into_entries(ctx, blobstore)
        .try_fold(
            (Vec::new(), BTreeMap::new()),
            |(mut files, mut acl_children), (name, entry)| async move {
                let name = MPathElement::from_smallvec(name)?;
                let entry = match entry {
                    HgAugmentedManifestEntry::FileNode(leaf) => {
                        Entry::Leaf((leaf.file_type, HgFileNodeId::new(leaf.filenode)))
                    }
                    HgAugmentedManifestEntry::DirectoryNode(directory) => {
                        if let Some(id) = directory.acl_manifest_directory_id {
                            acl_children.insert(name.clone(), id);
                        }
                        Entry::Tree(HgManifestId::new(directory.treenode))
                    }
                };
                files.push((name, entry));
                Ok((files, acl_children))
            },
        )
        .await?;
    Ok(Some(Base {
        files: Cow::Owned(files.into_iter().collect()),
        subentries: augmented.subentries,
        acl_manifest_directory_id: augmented.acl_manifest_directory_id,
        acl_children: Cow::Owned(acl_children),
        built: false,
    }))
}

/// Names whose entry is not the base's, on either side. A child built in this
/// batch comes from its own build, so it also counts as changed unless the
/// base was built in this batch too and already holds that build.
fn changed_names(
    files: &SortedVectorMap<MPathElement, HgEntry>,
    base: Option<&Base<'_>>,
    in_batch: &[(MPathElement, HgNodeHash)],
) -> BTreeSet<SmallBinary> {
    let base_files = base.map(|base| base.files.as_ref());
    let base_entry = |name| base_files.and_then(|base_files| base_files.get(name));
    let removed = base_files
        .into_iter()
        .flat_map(|base_files| base_files.keys())
        .filter(|name| !files.contains_key(*name));
    let rebuilt_children = in_batch
        .iter()
        .filter(|_| !base.is_some_and(|base| base.built))
        .map(|(name, _)| name);
    files
        .iter()
        .filter(|(name, entry)| base_entry(*name) != Some(*entry))
        .map(|(name, _)| name)
        .chain(removed)
        .chain(rebuilt_children)
        .map(|name| SmallBinary::from_slice(name.as_ref()))
        .collect()
}

/// The base's entries and sub-maps that no changed name falls in, keyed as in
/// the base. A sub-map is reused as it is, so its stored shards are not
/// written again; only the nodes on the way to a changed name are opened.
async fn unchanged_parts(
    ctx: &CoreContext,
    blobstore: &Arc<dyn KeyedBlobstore>,
    base: ShardedMapV2Node<HgAugmentedManifestEntry>,
    changed: &BTreeSet<SmallBinary>,
) -> Result<Subentries> {
    bounded_traversal_stream(
        MAX_CONCURRENT_CHILD_LOOKUPS,
        Some((SmallBinary::new(), LoadableShardedMapV2Node::Inlined(base))),
        |(prefix, node)| {
            async move {
                let touched = changed
                    .range::<[u8], _>((Bound::Included(prefix.as_ref()), Bound::Unbounded))
                    .next()
                    .is_some_and(|name| name.starts_with(&prefix));
                if !touched {
                    return anyhow::Ok((Some((prefix, Either::Right(node))), Vec::new()));
                }
                let (value, children) = node.expand(ctx, blobstore).await?;
                let children = children
                    .into_iter()
                    .map(|(byte, child)| {
                        let mut prefix = prefix.clone();
                        prefix.push(byte);
                        (prefix, child)
                    })
                    .collect::<Vec<_>>();
                let value = value
                    .filter(|_| !changed.contains(prefix.as_ref()))
                    .map(|value| (prefix, Either::Left(value)));
                Ok((value, children))
            }
            .boxed()
        },
    )
    .try_filter_map(future::ok)
    .try_collect()
    .await
}

/// Build the directory's ACL node from its own ACL file and its children, and
/// return it with the ACL pointer of each child directory that has one.
async fn directory_acl(
    ctx: &CoreContext,
    blobstore: &Arc<dyn KeyedBlobstore>,
    restricted_paths: &RestrictedPathsConfigBased,
    manifest: &HgBlobManifest,
    changed: &BTreeSet<SmallBinary>,
    changed_children: &HashMap<MPathElement, ChildNode>,
    base: Option<&Base<'_>>,
) -> Result<(DirectoryAcl, BTreeMap<MPathElement, AclManifestId>)> {
    let acl_file_name = restricted_paths.config().acl_file_name().to_string();
    let acl_file_element = MPathElement::new(acl_file_name.as_bytes().to_vec())?;
    let own_acl_file =
        manifest
            .content()
            .files
            .get(&acl_file_element)
            .and_then(|entry| match entry {
                Entry::Leaf(leaf) => Some(*leaf),
                Entry::Tree(_) => None,
            });

    // An unchanged child keeps the base's pointer.
    let children: BTreeMap<MPathElement, AclChildNode> = base
        .into_iter()
        .flat_map(|base| base.acl_children.iter())
        .filter(|(name, _)| !changed.contains(name.as_ref()))
        .map(|(name, id)| (name.clone(), AclChildNode::IdOnly(*id)))
        .chain(
            changed_children
                .iter()
                .filter_map(|(name, child)| child.acl.clone().map(|acl| (name.clone(), acl))),
        )
        .collect();
    let acl_children: BTreeMap<MPathElement, AclManifestId> = children
        .iter()
        .map(|(name, child)| {
            let id = match child {
                AclChildNode::Known(entry) => entry.id,
                AclChildNode::IdOnly(id) => *id,
            };
            (name.clone(), id)
        })
        .collect();

    if own_acl_file.is_none() && children.is_empty() {
        return Ok((DirectoryAcl::NotNeeded, acl_children));
    }
    // The base's ACL node, when the own ACL file and the child pointers are
    // unchanged. Canonical derivation never re-parses that file either.
    if let Some(base) = base
        && !changed.contains(acl_file_element.as_ref())
        && acl_children == *base.acl_children
    {
        match (base.acl_manifest_directory_id, own_acl_file) {
            (Some(id), _) => {
                let node = id.load(ctx, blobstore).await?;
                let entry = AclManifestDirectoryEntry {
                    id,
                    is_restricted: matches!(
                        node.restriction,
                        AclManifestDirectoryRestriction::Restricted(_)
                    ),
                    has_restricted_descendants: node.subentries.rollup_data().has_restricted,
                };
                return Ok((DirectoryAcl::Node(entry), acl_children));
            }
            // The ACL file did not parse when it last changed.
            (None, Some(_)) => return Ok((DirectoryAcl::Empty, acl_children)),
            (None, None) => {}
        }
    }

    let own_acl_file = match own_acl_file {
        Some((_, filenode_id)) => Some(filenode_id.load(ctx, blobstore).await?.content_id()),
        None => None,
    };
    let node = acl_node_for_directory(
        ctx,
        blobstore,
        DirectoryAclInputs {
            acl_file_name: &acl_file_name,
            own_acl_file,
            children,
        },
    )
    .await?;
    let acl = match node {
        Some(entry) => DirectoryAcl::Node(entry),
        None => DirectoryAcl::Empty,
    };
    Ok((acl, acl_children))
}

/// The changed child directories: from the batch, or from their stored
/// augmented manifests.
async fn load_changed_children(
    ctx: &CoreContext,
    blobstore: &Arc<dyn KeyedBlobstore>,
    tree: HgNodeHash,
    sources: ChildSources<'_>,
    changed: &BTreeSet<SmallBinary>,
) -> Result<HashMap<MPathElement, ChildNode>> {
    let resolved = sources
        .children
        .in_batch
        .iter()
        .map(|(name, node_id)| {
            let sibling = sources.siblings.get(node_id).ok_or_else(|| {
                UploadTreeBuildError::MissingChild {
                    tree,
                    name: name.clone(),
                    child: *node_id,
                }
            })?;
            anyhow::Ok((
                name.clone(),
                ChildNode {
                    directory: directory_node(&sibling.envelope),
                    acl: sibling.acl.node().cloned().map(AclChildNode::Known),
                },
            ))
        })
        .collect::<Result<Vec<_>>>()?;

    let lookups: Vec<_> = sources
        .children
        .external
        .iter()
        .filter(|(name, _)| changed.contains(name.as_ref()))
        .map(|(name, node_id)| async move {
            let envelope = HgAugmentedManifestEnvelope::load(
                ctx,
                blobstore,
                HgAugmentedManifestId::new(*node_id),
            )
            .await?
            .ok_or_else(|| UploadTreeBuildError::MissingChild {
                tree,
                name: name.clone(),
                child: *node_id,
            })?;
            let directory = directory_node(&envelope);
            let acl = directory
                .acl_manifest_directory_id
                .map(AclChildNode::IdOnly);
            anyhow::Ok((name.clone(), ChildNode { directory, acl }))
        })
        .collect();

    let fetched: Vec<(MPathElement, ChildNode)> = stream::iter(lookups)
        .buffer_unordered(MAX_CONCURRENT_CHILD_LOOKUPS)
        .try_collect()
        .await?;

    Ok(resolved.into_iter().chain(fetched).collect())
}
