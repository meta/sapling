/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::marker::PhantomData;
use std::sync::Arc;

use async_trait::async_trait;
use edenapi::BlockingResponse;
use edenapi::Response;
use edenapi::SaplingRemoteApi;
use edenapi::SaplingRemoteApiError;
use edenapi_types::CheckManifestPermissionRequest;
use edenapi_types::CheckManifestPermissionResponse;
use edenapi_types::CheckPathPermissionRequest;
use edenapi_types::CheckPathPermissionResponse;
use edenapi_types::FileResponse;
use edenapi_types::FileSpec;
use edenapi_types::SaplingRemoteApiServerError;
use edenapi_types::TreeAttributes;
use edenapi_types::TreeEntry;
use types::FetchContext;
use types::Key;

use crate::datastore::HgIdMutableDeltaStore;
use crate::datastore::RemoteDataStore;
use crate::historystore::HgIdMutableHistoryStore;
use crate::historystore::RemoteHistoryStore;
use crate::remotestore::HgIdRemoteStore;
use crate::types::StoreKey;

mod data;
mod history;

use data::SaplingRemoteApiDataStore;
use history::SaplingRemoteApiHistoryStore;

/// Convenience aliases for file and tree stores.
pub type SaplingRemoteApiFileStore = SaplingRemoteApiRemoteStore<File>;
pub type SaplingRemoteApiTreeStore = SaplingRemoteApiRemoteStore<Tree>;

/// A shim around an SaplingRemoteAPI client that implements the various traits of
/// Mercurial's storage layer, allowing a type that implements `SaplingRemoteApi` to be
/// used alongside other Mercurial data and history stores.
///
/// Note that this struct does not allow for data fetching on its own, because
/// it does not contain a mutable store into which to write the fetched data.
/// Use the methods from the `HgIdRemoteStore` trait to provide an appropriate
/// mutable store.
#[derive(Clone)]
pub struct SaplingRemoteApiRemoteStore<T> {
    client: Arc<dyn SaplingRemoteApi>,
    _phantom: PhantomData<T>,
}

impl<T: SaplingRemoteApiStoreKind> SaplingRemoteApiRemoteStore<T> {
    /// Create a new SaplingRemoteAPIRemoteStore using the given SaplingRemoteAPI client.
    ///
    /// The current design of the storage layer also requires a distinction
    /// between stores that provide file data and stores that provide tree data.
    /// (This is because both kinds of data are fetched via the `prefetch()`
    /// method from the `RemoteDataStore` trait.)
    ///
    /// The kind of data fetched by a store can be specified via a marker type;
    /// in particular, `File` or `Tree`. For example, a store that fetches file
    /// data would be created as follows:
    ///
    /// ```rust,ignore
    /// let store = SaplingRemoteApiStore::<File>::new(edenapi);
    /// ```
    pub fn new(client: Arc<dyn SaplingRemoteApi>) -> Arc<Self> {
        Arc::new(Self {
            client,
            _phantom: PhantomData,
        })
    }

    /// Obtain the URL from the SaplingRemoteApi client.
    pub fn url(&self) -> Option<String> {
        self.client.url()
    }
}

impl HgIdRemoteStore for SaplingRemoteApiRemoteStore<File> {
    fn datastore(
        self: Arc<Self>,
        store: Arc<dyn HgIdMutableDeltaStore>,
    ) -> Arc<dyn RemoteDataStore> {
        Arc::new(SaplingRemoteApiDataStore::new(self, store))
    }

    fn historystore(
        self: Arc<Self>,
        store: Arc<dyn HgIdMutableHistoryStore>,
    ) -> Arc<dyn RemoteHistoryStore> {
        Arc::new(SaplingRemoteApiHistoryStore::new(self, store))
    }
}

impl HgIdRemoteStore for SaplingRemoteApiRemoteStore<Tree> {
    fn datastore(
        self: Arc<Self>,
        store: Arc<dyn HgIdMutableDeltaStore>,
    ) -> Arc<dyn RemoteDataStore> {
        Arc::new(SaplingRemoteApiDataStore::new(self, store))
    }

    fn historystore(
        self: Arc<Self>,
        _store: Arc<dyn HgIdMutableHistoryStore>,
    ) -> Arc<dyn RemoteHistoryStore> {
        unimplemented!("SaplingRemoteAPI does not support fetching tree history")
    }
}

/// Marker type indicating that the store fetches file data.
pub enum File {}

/// Marker type indicating that the store fetches tree data.
pub enum Tree {}

impl SaplingRemoteApiFileStore {
    pub async fn files_attrs(
        &self,
        fctx: FetchContext,
        reqs: Vec<FileSpec>,
    ) -> Result<Response<FileResponse>, SaplingRemoteApiError> {
        self.client.files_attrs(fctx, reqs).await
    }
}

impl SaplingRemoteApiTreeStore {
    pub(crate) async fn trees(
        &self,
        fctx: FetchContext,
        keys: Vec<Key>,
        attributes: Option<TreeAttributes>,
    ) -> Result<Response<Result<TreeEntry, SaplingRemoteApiServerError>>, SaplingRemoteApiError>
    {
        self.client.trees(fctx, keys, attributes).await
    }

    pub fn check_manifest_permission_blocking(
        &self,
        request: CheckManifestPermissionRequest,
    ) -> Result<BlockingResponse<CheckManifestPermissionResponse>, SaplingRemoteApiError> {
        async_runtime::block_in_place(|| {
            BlockingResponse::from_async(self.client.check_manifest_permission(request))
        })
    }

    pub fn check_path_permission_blocking(
        &self,
        request: CheckPathPermissionRequest,
    ) -> Result<BlockingResponse<CheckPathPermissionResponse>, SaplingRemoteApiError> {
        async_runtime::block_in_place(|| {
            BlockingResponse::from_async(self.client.check_path_permission(request))
        })
    }
}

/// Trait that provides a common interface for calling the `files` and `trees`
/// methods on an SaplingRemoteAPI client.
#[async_trait]
pub trait SaplingRemoteApiStoreKind: Send + Sync + 'static {
    async fn prefetch_files(
        _client: Arc<dyn SaplingRemoteApi>,
        _fctx: FetchContext,
        _keys: Vec<Key>,
    ) -> Result<Response<FileResponse>, SaplingRemoteApiError> {
        unimplemented!("fetching files not supported for this store")
    }

    async fn prefetch_trees(
        _client: Arc<dyn SaplingRemoteApi>,
        _fctx: FetchContext,
        _keys: Vec<Key>,
        _attributes: Option<TreeAttributes>,
    ) -> Result<Response<Result<TreeEntry, SaplingRemoteApiServerError>>, SaplingRemoteApiError>
    {
        unimplemented!("fetching trees not supported for this store")
    }
}

#[async_trait]
impl SaplingRemoteApiStoreKind for File {
    async fn prefetch_files(
        client: Arc<dyn SaplingRemoteApi>,
        fctx: FetchContext,
        keys: Vec<Key>,
    ) -> Result<Response<FileResponse>, SaplingRemoteApiError> {
        client.files(fctx, keys).await
    }
}

#[async_trait]
impl SaplingRemoteApiStoreKind for Tree {
    async fn prefetch_trees(
        client: Arc<dyn SaplingRemoteApi>,
        fctx: FetchContext,
        keys: Vec<Key>,
        attributes: Option<TreeAttributes>,
    ) -> Result<Response<Result<TreeEntry, SaplingRemoteApiServerError>>, SaplingRemoteApiError>
    {
        client.trees(fctx, keys, attributes).await
    }
}

/// Return only the HgId keys from the given iterator.
/// SaplingRemoteAPI cannot fetch content-addressed LFS blobs.
fn hgid_keys<'a>(keys: impl IntoIterator<Item = &'a StoreKey>) -> Vec<Key> {
    keys.into_iter()
        .filter_map(|k| match k {
            StoreKey::HgId(k) => Some(k.clone()),
            StoreKey::Content(..) => None,
        })
        .collect()
}
