/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::collections::HashSet;
use std::sync::Arc;

use anyhow::Result;
use edenapi_types::TreeChildEntry;
use edenapi_types::TreeEntry;
use manifest_augmented_tree::AugmentedTree;
use manifest_augmented_tree::AugmentedTreeEntry;
use manifest_tree::TreeEntry as ManifestTreeEntry;
use minibytes::Bytes;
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

pub enum AuxData {
    File(FileAuxData),
    Tree(TreeAuxData),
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

    /// Convert the LazyTree to an indexedlog Entry, if it should ever be written to IndexedLog cache
    pub(crate) fn indexedlog_cache_entry(&self, node: Id20) -> Result<Option<Entry>> {
        use LazyTree::*;
        Ok(match self {
            IndexedLog(entry_with_aux, ..) => Some(entry_with_aux.entry.clone()),
            SaplingRemoteApi(entry, verify_hash, format) => {
                let data = entry.data(*verify_hash)?;
                let mut cache_entry = Entry::new(node, data.clone(), Metadata::default());

                let acl_children = self.children_with_acl()?;
                if !acl_children.is_empty() {
                    let acl_hgids: HashSet<HgId> =
                        acl_children.iter().map(|(_, hgid)| *hgid).collect();
                    let manifest_entry = ManifestTreeEntry(data, *format);
                    let mut indices = Vec::new();
                    for (idx, elem) in manifest_entry.iter_owned()?.enumerate() {
                        let (_, hgid, _) = elem?;
                        if acl_hgids.contains(&hgid) {
                            indices.push(idx as u32);
                        }
                    }
                    if !indices.is_empty() {
                        cache_entry.set_acl_children_indices(indices);
                    }
                }

                Some(cache_entry)
            }
            Cas(cas, ..) => {
                let mut cache_entry = Entry::new(node, cas.blob.clone(), Metadata::default());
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
                            match child_entry {
                                TreeChildEntry::File(file_entry) => {
                                    file_entry.file_metadata.clone().map(|file_metadata| {
                                        (file_entry.key.hgid, AuxData::File(file_metadata.into()))
                                    })
                                }
                                TreeChildEntry::Directory(dir_entry) => {
                                    dir_entry.tree_aux_data.map(|dir_metadata| {
                                        (dir_entry.key.hgid, AuxData::Tree(dir_metadata))
                                    })
                                }
                            }
                        })
                        .collect::<Vec<_>>()
                })
            }
            Cas(cas, ..) => cas
                .entries()
                .map(|(_, entry)| (CasTree::entry_hgid(entry), CasTree::entry_aux(entry)))
                .collect(),
            _ => Vec::new(),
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
