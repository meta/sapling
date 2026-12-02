/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::collections::HashMap;

use anyhow::Result;
use context::CoreContext;
use futures::Stream;
use futures::TryStreamExt;
use futures::future::BoxFuture;
use futures_ext::FbTryFutureExt;
use futures_ext::future::TryShared;
use mercurial_derivation::access_labels;
use mercurial_revlog::manifest::ManifestContent;
use mercurial_types::HgManifestId;
use mercurial_types::HgNodeHash;
use mercurial_types::HgNodeKey;
use mercurial_types::blobs::UploadHgNodeHash;
use mercurial_types::blobs::UploadHgTreeEntry;
use mononoke_types::RepoPath;
use wirepack::TreemanifestEntry;

use crate::Repo;

/// Represents data that is Mercurial-encoded and can be uploaded to the blobstore.
pub trait UploadableHgBlob {
    type Value: Send + 'static;

    fn upload(self, ctx: &CoreContext, repo: &impl Repo) -> Result<(HgNodeKey, Self::Value)>;
}

pub(crate) async fn upload_hg_blobs<'a, S, B>(
    ctx: &'a CoreContext,
    repo: &'a impl Repo,
    blobs: S,
) -> Result<HashMap<HgNodeKey, B::Value>>
where
    S: Stream<Item = Result<B>> + Send + 'a,
    B: UploadableHgBlob + 'a,
{
    blobs
        .try_fold(HashMap::new(), move |mut map, item| async move {
            let (key, value) = item.upload(ctx, repo)?;
            map.insert(key, value);
            Ok(map)
        })
        .await
}

impl UploadableHgBlob for TreemanifestEntry {
    // * Shared is required here because a single tree manifest can be referred to by more than
    //   one changeset, and all of those will want to refer to the corresponding future.
    type Value = (
        ManifestContent,
        Option<HgNodeHash>,
        Option<HgNodeHash>,
        TryShared<BoxFuture<'static, Result<(HgManifestId, RepoPath)>>>,
    );

    fn upload(self, ctx: &CoreContext, repo: &impl Repo) -> Result<(HgNodeKey, Self::Value)> {
        let node_key = self.node_key;
        let manifest_content = self.manifest_content;
        let p1 = self.p1;
        let p2 = self.p2;
        // The root tree manifest is expected to have the wrong hash in hybrid mode.
        // XXX possibly remove this once hybrid mode is gone
        let upload_node_id = if node_key.path.is_root() {
            UploadHgNodeHash::Supplied(node_key.hash)
        } else {
            UploadHgNodeHash::Checked(node_key.hash)
        };
        let upload = UploadHgTreeEntry {
            upload_node_id,
            contents: self.data,
            p1: self.p1,
            p2: self.p2,
            path: node_key.path.clone(),
            computed_node_id: None,
        };
        let (_node, value) = upload.upload(
            ctx.with_access_label(access_labels::WIREPROTO_PUSH),
            repo.repo_blobstore_arc(),
        )?;
        Ok((node_key, (manifest_content, p1, p2, value.try_shared())))
    }
}

#[cfg(test)]
mod tests {
    use bonsai_hg_mapping::BonsaiHgMapping;
    use bookmarks::Bookmarks;
    use bytes::Bytes;
    use commit_graph::CommitGraph;
    use commit_graph::CommitGraphWriter;
    use fbinit::FacebookInit;
    use filestore::FilestoreConfig;
    use memblob::Memblob;
    use mercurial_mutation::HgMutationStore;
    use mercurial_types::HgBlobNode;
    use mononoke_macros::mononoke;
    use phases::Phases;
    use repo_blobstore::RepoBlobstore;
    use repo_derived_data::RepoDerivedData;
    use repo_identity::RepoIdentity;
    use restricted_paths::RestrictedPaths;
    use test_repo_factory::TestRepoFactory;
    use tests_utils::hg_manifest_reads::HgManifestWriteLabels;

    use super::*;

    #[facet::container]
    #[derive(Clone)]
    struct TestRepo {
        #[facet]
        commit_graph: CommitGraph,
        #[facet]
        commit_graph_writer: dyn CommitGraphWriter,
        #[facet]
        bonsai_hg_mapping: dyn BonsaiHgMapping,
        #[facet]
        bookmarks: dyn Bookmarks,
        #[facet]
        repo_derived_data: RepoDerivedData,
        #[facet]
        phases: dyn Phases,
        #[facet]
        hg_mutation_store: dyn HgMutationStore,
        #[facet]
        repo_blobstore: RepoBlobstore,
        #[facet]
        filestore_config: FilestoreConfig,
        #[facet]
        repo_identity: RepoIdentity,
        #[facet]
        restricted_paths: RestrictedPaths,
    }

    #[mononoke::fbinit_test]
    async fn test_pushed_trees_are_written_with_their_own_label(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let (blobstore, labels) = HgManifestWriteLabels::wrap(Memblob::default());
        let repo: TestRepo = TestRepoFactory::new(fb)?
            .with_blobstore(blobstore)
            .build()
            .await?;
        let data = Bytes::new();
        let entry = TreemanifestEntry {
            node_key: HgNodeKey {
                path: RepoPath::RootPath,
                hash: HgBlobNode::new(data.clone(), None, None).nodeid(),
            },
            manifest_content: ManifestContent::parse(data.as_ref())?,
            data,
            p1: None,
            p2: None,
        };

        let (_, (_, _, _, upload)) = entry.upload(&ctx, &repo)?;
        upload
            .await
            .map_err(|err| anyhow::anyhow!("uploading the tree failed: {err:#}"))?;

        assert_eq!(
            labels.take(),
            vec![Some(access_labels::WIREPROTO_PUSH)],
            "the read check counts pushed Hg trees under their own label"
        );
        Ok(())
    }
}
