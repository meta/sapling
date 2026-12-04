/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;

use anyhow::Result;
use anyhow::ensure;
use edenapi_types::TreeChildEntry;
use edenapi_types::TreeEntry;
use manifest_augmented_tree::AugmentedTree;
use manifest_augmented_tree::AugmentedTreeEntry;
use manifest_tree::TreeEntry as ManifestTreeEntry;
use minibytes::Bytes;
use storemodel::AuxData;
use storemodel::SerializationFormat;
use storemodel::TreeEntry as StoreModelTreeEntry;
use storemodel::TreeItemFlag;
use types::CasDigest;
use types::HgId;
use types::Id20;
use types::Parents;
use types::PathComponentBuf;
use types::hgid::NULL_ID;

use crate::Metadata;
use crate::indexedlogdatastore::Entry;
use crate::scmstore::file::FileAuxData;
use crate::scmstore::tree::TreeAuxData;
use crate::scmstore::tree::TreeEntryWithAux;
use crate::scmstore::tree::types::inline_aux;

/// A minimal tree enum that simply wraps the possible underlying tree types,
/// with no processing.
#[derive(Debug, Clone)]
pub(crate) enum LazyTree {
    /// An entry from a local IndexedLog. The contained Key's path might not match the requested Key's path.
    /// It may include the tree aux data if available
    IndexedLog(TreeEntryWithAux, SerializationFormat),

    /// An SaplingRemoteApi TreeEntry.
    SaplingRemoteApi(TreeEntry, bool, SerializationFormat),

    /// A tree fetched from CAS. Shared so the same fetch can answer every
    /// path that asked for this tree.
    Cas(Arc<CasTree>, SerializationFormat),

    // Null tree is a special case with null content.
    Null,
}

/// A tree as CAS stores it: an augmented manifest whose entries carry the
/// child's hgid, type, aux data and ACL marker in manifest order. The hg blob,
/// the cache record and the aux data all come from one walk of `entries`
/// instead of a round trip through the manifest text.
#[derive(Debug)]
pub(crate) struct CasTree {
    pub(crate) tree: AugmentedTree,
    pub(crate) digest: CasDigest,
    /// The hg manifest blob, serialized once from `tree`.
    pub(crate) blob: Bytes,
}

impl CasTree {
    pub(crate) fn new(tree: AugmentedTree, digest: CasDigest) -> Result<Self> {
        let mut blob = Vec::with_capacity(tree.sapling_tree_blob_size);
        tree.write_sapling_tree_blob(&mut blob)?;
        Ok(Self {
            tree,
            digest,
            blob: blob.into(),
        })
    }

    pub(crate) fn hgid(&self) -> HgId {
        self.tree.hg_node_id
    }

    pub(crate) fn aux_data(&self) -> TreeAuxData {
        TreeAuxData {
            augmented_manifest_id: self.digest.hash,
            augmented_manifest_size: self.digest.size,
        }
    }

    pub(crate) fn entries(
        &self,
    ) -> impl ExactSizeIterator<Item = (&PathComponentBuf, &AugmentedTreeEntry)> {
        self.tree.entries.iter().map(|(name, entry)| (name, entry))
    }

    pub(crate) fn entry_hgid(entry: &AugmentedTreeEntry) -> HgId {
        match entry {
            AugmentedTreeEntry::FileNode(file) => file.filenode,
            AugmentedTreeEntry::DirectoryNode(dir) => dir.treenode,
        }
    }

    pub(crate) fn entry_flag(entry: &AugmentedTreeEntry) -> TreeItemFlag {
        match entry {
            AugmentedTreeEntry::FileNode(file) => TreeItemFlag::File(file.file_type.clone()),
            AugmentedTreeEntry::DirectoryNode(_) => TreeItemFlag::Directory,
        }
    }

    pub(crate) fn entry_aux(entry: &AugmentedTreeEntry) -> AuxData {
        match entry {
            AugmentedTreeEntry::FileNode(file) => AuxData::File(FileAuxData {
                total_size: file.total_size,
                sha1: file.content_sha1,
                blake3: file.content_blake3,
                file_header_metadata: Some(file.file_header_metadata.clone().unwrap_or_default()),
            }),
            AugmentedTreeEntry::DirectoryNode(dir) => AuxData::Tree(TreeAuxData {
                augmented_manifest_id: dir.augmented_manifest_id,
                augmented_manifest_size: dir.augmented_manifest_size,
            }),
        }
    }
}

impl LazyTree {
    pub(crate) fn format(&self) -> SerializationFormat {
        match self {
            LazyTree::IndexedLog(_, format)
            | LazyTree::SaplingRemoteApi(_, _, format)
            | LazyTree::Cas(_, format) => *format,
            LazyTree::Null => SerializationFormat::Hg,
        }
    }

    #[allow(dead_code)]
    fn hgid(&self) -> Option<HgId> {
        use LazyTree::*;
        match self {
            IndexedLog(entry_with_aux, ..) => Some(entry_with_aux.node()),
            SaplingRemoteApi(entry, ..) => Some(entry.key().hgid),
            Cas(cas, ..) => Some(cas.hgid()),
            Null => Some(NULL_ID),
        }
    }

    /// The tree content, as would be encoded in the Mercurial blob
    pub(crate) fn hg_content(&self) -> Result<Bytes> {
        use LazyTree::*;
        Ok(match self {
            IndexedLog(entry_with_aux, ..) => entry_with_aux.content()?,
            SaplingRemoteApi(entry, verify_hash, ..) => entry.data(*verify_hash)?,
            Cas(cas, ..) => cas.blob.clone(),
            Null => Bytes::default(),
        })
    }

    /// Convert the LazyTree to an indexedlog Entry, if it should ever be written to IndexedLog cache.
    /// With `write_inline_aux`, a tree from the server also records its own and its children's
    /// aux data in the entry (see `inline_aux`).
    pub(crate) fn indexedlog_cache_entry(
        &self,
        node: Id20,
        write_inline_aux: bool,
    ) -> Result<Option<Entry>> {
        use LazyTree::*;
        Ok(match self {
            IndexedLog(entry_with_aux, ..) => Some(entry_with_aux.entry.clone()),
            SaplingRemoteApi(entry, verify_hash, format) => {
                let data = entry.data(*verify_hash)?;
                let mut cache_entry = Entry::new(node, data.clone(), Metadata::default());

                let record_aux =
                    write_inline_aux && (entry.children.is_some() || entry.tree_aux_data.is_some());
                let acl_hgids: HashSet<HgId> = self
                    .children_with_acl()?
                    .into_iter()
                    .map(|(_, hgid)| hgid)
                    .collect();
                if record_aux || !acl_hgids.is_empty() {
                    // One walk of the manifest pairs each entry with the aux data the
                    // response carried for it and finds the ACL children's positions.
                    let manifest_entry = ManifestTreeEntry(data, *format);
                    let mut child_aux = self.child_aux_lookup();
                    let mut children_aux = Vec::new();
                    let mut acl_indices = Vec::new();
                    for (idx, elem) in manifest_entry.iter()?.enumerate() {
                        let (_, hgid, flag) = elem?;
                        if record_aux {
                            children_aux.push(child_aux(hgid, flag));
                        }
                        if acl_hgids.contains(&hgid) {
                            acl_indices.push(idx as u32);
                        }
                    }
                    if record_aux
                        && let Some(aux) = inline_aux::encode(
                            entry.tree_aux_data.as_ref(),
                            children_aux.into_iter(),
                        )?
                    {
                        cache_entry.set_aux(aux);
                    }
                    if !acl_indices.is_empty() {
                        cache_entry.set_acl_children_indices(acl_indices);
                    }
                }

                Some(cache_entry)
            }
            Cas(cas, ..) => {
                let mut cache_entry = Entry::new(node, cas.blob.clone(), Metadata::default());
                if write_inline_aux
                    && let Some(aux) = inline_aux::encode(
                        Some(&cas.aux_data()),
                        cas.entries()
                            .map(|(_, entry)| Some(CasTree::entry_aux(entry))),
                    )?
                {
                    cache_entry.set_aux(aux);
                }
                let indices: Vec<u32> = cas
                    .entries()
                    .enumerate()
                    .filter_map(|(idx, (_, entry))| match entry {
                        AugmentedTreeEntry::DirectoryNode(dir) if dir.has_acl => Some(idx as u32),
                        _ => None,
                    })
                    .collect();
                if !indices.is_empty() {
                    cache_entry.set_acl_children_indices(indices);
                }
                Some(cache_entry)
            }
            Null => None,
        })
    }

    pub fn manifest_tree_entry(&self) -> Result<ManifestTreeEntry> {
        Ok(ManifestTreeEntry(self.hg_content()?, self.format()))
    }

    pub(crate) fn parents(&self) -> Option<Parents> {
        match &self {
            Self::SaplingRemoteApi(entry, ..) => entry.parents,
            Self::Cas(cas, ..) => Some(Parents::new(
                cas.tree.p1.unwrap_or(NULL_ID),
                cas.tree.p2.unwrap_or(NULL_ID),
            )),
            _ => None,
        }
    }

    pub(crate) fn aux_data(&self) -> Result<Option<TreeAuxData>> {
        match &self {
            Self::IndexedLog(entry_with_aux, ..) => entry_with_aux.aux_data(),
            Self::SaplingRemoteApi(entry, ..) => Ok(entry.tree_aux_data.clone()),
            Self::Cas(cas, ..) => Ok(Some(cas.aux_data())),
            _ => Ok(None),
        }
    }

    pub fn children_aux_data(&self) -> Vec<(HgId, AuxData)> {
        use LazyTree::*;
        match self {
            IndexedLog(entry_with_aux, format) => {
                let Some(aux) = entry_with_aux.entry.aux() else {
                    return Vec::new();
                };
                let decoded = entry_with_aux
                    .content()
                    .map(|content| ManifestTreeEntry(content, *format))
                    .and_then(|manifest| inline_aux::decode_children(aux, &manifest));
                match decoded {
                    Ok(children) => children,
                    Err(err) => {
                        tracing::warn!(
                            node = %entry_with_aux.node(),
                            ?err,
                            "ignoring corrupt inline tree aux data"
                        );
                        Vec::new()
                    }
                }
            }
            SaplingRemoteApi(entry, ..) => {
                entry.children.as_ref().map_or_else(Vec::new, |children| {
                    children
                        .iter()
                        .filter_map(|entry| {
                            let child_entry = entry
                                .as_ref()
                                .inspect_err(|err| {
                                    tracing::warn!("Error fetching child entry: {:?}", err);
                                })
                                .ok()?;
                            Some((child_hgid(child_entry), child_aux(child_entry)?))
                        })
                        .collect::<Vec<_>>()
                })
            }
            Cas(cas, ..) => cas
                .entries()
                .map(|(_, entry)| (CasTree::entry_hgid(entry), CasTree::entry_aux(entry)))
                .collect(),
            Null => Vec::new(),
        }
    }

    /// A lookup for the aux data of each child, to be called once per manifest
    /// entry in iteration order with the entry's hgid and flag. Inline aux data
    /// and CAS entries are positional, so the arguments are only consulted for
    /// a SaplingRemoteApi tree, whose children are found by their hgid and
    /// kind: a file and a directory can have the same hgid.
    pub(crate) fn child_aux_lookup<'a>(
        &'a self,
    ) -> Box<dyn FnMut(HgId, TreeItemFlag) -> Option<AuxData> + Send + 'a> {
        use LazyTree::*;
        match self {
            IndexedLog(entry_with_aux, format) => {
                let node = entry_with_aux.node();
                let reader = entry_with_aux
                    .entry
                    .aux()
                    .map(|aux| {
                        let reader = inline_aux::ChildAuxReader::new(aux)?;
                        // The records are paired with the manifest entries by
                        // position, so none is served unless there is one per
                        // entry. The entries of a Git tree are not counted.
                        let entries =
                            ManifestTreeEntry(entry_with_aux.content()?, *format).size_hint();
                        ensure!(
                            entries.is_none_or(|entries| entries == reader.remaining()),
                            "inline tree aux data has {} children, the manifest has {:?}",
                            reader.remaining(),
                            entries,
                        );
                        if reader.remaining() == 0 {
                            reader.finish()?;
                        }
                        Ok(reader)
                    })
                    .transpose();
                let mut reader = match reader {
                    Ok(reader) => reader,
                    Err(err) => {
                        tracing::warn!(%node, ?err, "ignoring corrupt inline tree aux data");
                        None
                    }
                };
                Box::new(move |_, _| {
                    let records = reader.as_mut()?;
                    // Nothing may follow the last record, so it is not served
                    // before that is known.
                    let aux = records.next_child().and_then(|aux| {
                        if records.remaining() == 0 {
                            records.finish()?;
                        }
                        Ok(aux)
                    });
                    match aux {
                        Ok(aux) => aux,
                        Err(err) => {
                            tracing::warn!(%node, ?err, "ignoring corrupt inline tree aux data");
                            reader = None;
                            None
                        }
                    }
                })
            }
            SaplingRemoteApi(entry, ..) => {
                let Some(children) = entry.children.as_deref() else {
                    return Box::new(|_, _| None);
                };
                // The server lists children in manifest order, so the next
                // child normally matches; a map covers any that do not.
                let mut next = 0;
                let mut by_key: Option<HashMap<ChildKey, &TreeChildEntry>> = None;
                Box::new(move |hgid, flag| {
                    let key = (hgid, matches!(flag, TreeItemFlag::Directory));
                    while let Some(child) = children.get(next) {
                        match child {
                            Ok(child) if child_key(child) == key => {
                                next += 1;
                                return child_aux(child);
                            }
                            Ok(_) => break,
                            Err(err) => {
                                tracing::warn!("Error fetching child entry: {:?}", err);
                                next += 1;
                            }
                        }
                    }
                    by_key
                        .get_or_insert_with(|| {
                            children
                                .iter()
                                .filter_map(|child| child.as_ref().ok())
                                .map(|child| (child_key(child), child))
                                .collect()
                        })
                        .get(&key)
                        .and_then(|child| child_aux(child))
                })
            }
            Cas(cas, ..) => {
                let mut entries = cas.entries();
                Box::new(move |_, _| entries.next().map(|(_, entry)| CasTree::entry_aux(entry)))
            }
            Null => Box::new(|_, _| None),
        }
    }

    /// Returns `(path_component, manifest_id)` for directory children that have `has_acl` set.
    pub fn children_with_acl(&self) -> Result<Vec<(PathComponentBuf, HgId)>> {
        use LazyTree::*;
        match self {
            IndexedLog(entry_with_aux, ..) => {
                let indices = match entry_with_aux.entry.acl_children_indices() {
                    Some(indices) if !indices.is_empty() => indices,
                    _ => return Ok(Vec::new()),
                };
                let manifest_entry = self.manifest_tree_entry()?;
                let index_set: HashSet<u32> = indices.iter().copied().collect();
                let mut result = Vec::with_capacity(indices.len());
                for (idx, elem) in manifest_entry.iter_owned()?.enumerate() {
                    let (path, hgid, _) = elem?;
                    if index_set.contains(&(idx as u32)) {
                        result.push((path, hgid));
                    }
                }
                Ok(result)
            }
            SaplingRemoteApi(entry, ..) => {
                let children = match entry.children.as_ref() {
                    Some(children) => children,
                    None => return Ok(Vec::new()),
                };
                let mut result = Vec::new();
                for child in children {
                    let child_entry = child.as_ref().map_err(|e| e.clone())?;
                    if let TreeChildEntry::Directory(dir_entry) = child_entry {
                        if dir_entry.has_acl.unwrap_or(false) {
                            if let Some(path) = dir_entry.key.path.last_component() {
                                result.push((path.to_owned(), dir_entry.key.hgid));
                            }
                        }
                    }
                }
                Ok(result)
            }
            Cas(cas, ..) => Ok(cas
                .entries()
                .filter_map(|(name, entry)| match entry {
                    AugmentedTreeEntry::DirectoryNode(dir) if dir.has_acl => {
                        Some((name.clone(), dir.treenode))
                    }
                    _ => None,
                })
                .collect()),
            _ => Ok(Vec::new()),
        }
    }
}

fn child_hgid(child: &TreeChildEntry) -> HgId {
    match child {
        TreeChildEntry::File(file) => file.key.hgid,
        TreeChildEntry::Directory(dir) => dir.key.hgid,
    }
}

/// A child's hgid, and whether the child is a directory.
type ChildKey = (HgId, bool);

fn child_key(child: &TreeChildEntry) -> ChildKey {
    (
        child_hgid(child),
        matches!(child, TreeChildEntry::Directory(_)),
    )
}

fn child_aux(child: &TreeChildEntry) -> Option<AuxData> {
    match child {
        TreeChildEntry::File(file) => file
            .file_metadata
            .clone()
            .map(|metadata| AuxData::File(metadata.into())),
        TreeChildEntry::Directory(dir) => dir.tree_aux_data.map(AuxData::Tree),
    }
}
