/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Instant;

use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use async_runtime::block_on;
use async_runtime::spawn_blocking;
use async_runtime::stream_to_iter;
use blob::Blob;
use cas_client::CasBatch;
use cas_client::CasDigest;
use cas_client::CasDigestType;
use cas_client::CasFetchManager;
use cas_client::CasFetchOutcome;
use edenapi::SaplingRemoteApiError;
use edenapi_types::FileResponse;
use edenapi_types::FileSpec;
use futures::FutureExt;
use futures::StreamExt;
use futures::TryFutureExt;
use futures::stream;
use futures::stream::BoxStream;
use futures::stream::Fuse;
use minibytes::Bytes;
use progress_model::ProgressBar;
use smallvec::SmallVec;
use storemodel::SerializationFormat;
use tracing::debug;
use tracing::field;
use types::FetchContext;
use types::HgId;
use types::Key;
use types::Sha256;
use types::errors::NetworkError;

use super::metrics;
use crate::ContentHash;
use crate::Metadata;
use crate::SaplingRemoteApiFileStore;
use crate::StoreKey;
use crate::error::ClonableError;
use crate::indexedlogauxstore::AuxStore;
use crate::indexedlogdatastore::Entry;
use crate::indexedlogdatastore::IndexedLogHgIdDataStore;
use crate::lfs::LfsClient;
use crate::lfs::LfsPointersEntry;
use crate::lfs::LfsStore;
use crate::lfs::LfsStoreEntry;
use crate::scmstore::FileAttributes;
use crate::scmstore::FileAuxData;
use crate::scmstore::StoreFile;
use crate::scmstore::attrs::StoreAttrs;
use crate::scmstore::fetch::CommonFetchState;
use crate::scmstore::fetch::FetchErrors;
use crate::scmstore::fetch::FetchItemsWriter;
use crate::scmstore::fetch::MaxFetchCount;
use crate::scmstore::fetch::fan_out_cloned;
use crate::scmstore::file::LazyFile;
use crate::scmstore::file::metrics::FileStoreFetchMetrics;
use crate::scmstore::metrics::FetchMetrics;
use crate::scmstore::metrics::StoreLocation;
use crate::scmstore::value::StoreValue;
use crate::util;

// How many files we buffer in memory before writing to the file cache.
const FILE_CACHE_THRESHOLD: usize = 100;
const REMOTE_PROCESS_BATCH_SIZE: usize = 32;
const REMOTE_PROCESS_CONCURRENCY: usize = 4;
/// Bytes of CAS results, by their digests' declared sizes, after which
/// `fetch_cas` takes no more of the batches already waiting before it processes
/// them: a request's worth at the default `cas.max-batch-bytes`.
const REMOTE_PROCESS_READY_BYTES: u64 = 8 << 20;

pub struct FetchState<'a> {
    common: CommonFetchState<'a, StoreFile>,

    /// Errors encountered during fetching.
    errors: FetchErrors,

    /// LFS pointers we've discovered corresponding to a request Key.
    lfs_pointers: HashMap<Key, (LfsPointersEntry, bool)>,

    /// Track fetch metrics,
    metrics: &'static FileStoreFetchMetrics,

    // Config
    compute_aux_data: bool,

    lfs_enabled: bool,
    verify_hash: bool,

    fctx: FetchContext,

    format: SerializationFormat,

    file_cache: Option<Arc<IndexedLogHgIdDataStore>>,
    files_to_cache: Vec<(HgId, Entry)>,
}

impl<'a> FetchState<'a> {
    pub(crate) fn new(
        keys: impl IntoIterator<Item = Key>,
        attrs: FileAttributes,
        results: &'a mut FetchItemsWriter<StoreFile>,
        compute_aux_data: bool,
        lfs_enabled: bool,
        verify_hash: bool,
        fctx: FetchContext,
        bar: Arc<ProgressBar>,
        format: SerializationFormat,
        file_cache: Option<Arc<IndexedLogHgIdDataStore>>,
        max_fetch_count: MaxFetchCount,
    ) -> Self {
        FetchState {
            common: CommonFetchState::new(keys, attrs, results, fctx.clone(), bar, max_fetch_count),
            errors: FetchErrors::new(),
            metrics: if fctx.cause().is_prefetch() {
                &metrics::FILE_STORE_PREFETCH_METRICS
            } else {
                &metrics::FILE_STORE_FETCH_METRICS
            },

            lfs_pointers: HashMap::new(),

            compute_aux_data,
            lfs_enabled,
            verify_hash,
            format,
            fctx,
            file_cache,
            files_to_cache: Vec::new(),
        }
    }

    pub(crate) fn pending_len(&self) -> usize {
        self.common.pending_len()
    }

    pub(crate) fn unique_keys(&self) -> Vec<Key> {
        self.common.unique_keys()
    }

    pub(crate) fn format(&self) -> SerializationFormat {
        self.format
    }

    /// Returns all incomplete requested Keys for which we haven't discovered an LFS pointer,
    /// and for which additional attributes may be gathered by querying a store which provides
    /// the specified attributes.
    fn pending_nonlfs(&self, fetchable: FileAttributes) -> Vec<Key> {
        if fetchable.none() {
            return vec![];
        }
        self.common
            .pending(fetchable, self.compute_aux_data)
            .map(|(key, _attrs)| key.clone())
            .filter(|k| !self.lfs_pointers.contains_key(k))
            .collect()
    }

    fn found_pointer(&mut self, key: Key, ptr: LfsPointersEntry, write: bool) {
        self.lfs_pointers.insert(key, (ptr, write));
    }

    fn found_attributes(&mut self, key: Key, sf: StoreFile) {
        self.common.found(key.clone(), sf);
    }

    fn cache_entry(&mut self, entry: Entry) {
        self.files_to_cache.push((entry.node(), entry));
        if self.files_to_cache.len() >= FILE_CACHE_THRESHOLD {
            self.flush_to_indexedlog();
        }
    }

    pub(crate) fn fetch_indexedlog(&mut self, store: &IndexedLogHgIdDataStore, loc: StoreLocation) {
        let fetch_start = std::time::Instant::now();

        let format = self.format();

        let bar = ProgressBar::new_adhoc("IndexedLog", 0, "files");

        let mut found = 0;
        let mut count = 0;
        let mut errors = 0;
        let mut first_key: Option<Key> = None;
        let mut error: Option<String> = None;

        self.common
            .iter_pending(FileAttributes::CONTENT, self.compute_aux_data, |key| {
                if count == 0 {
                    first_key = Some(key.clone());
                }
                count += 1;
                bar.increase_position(1);

                let res = if self.fctx.mode().ignore_result() {
                    store.contains(&key.hgid).map(|contains| {
                        if contains {
                            // Insert a stub entry if caller is ignoring the results.
                            Some(Entry::new(key.hgid, Bytes::new(), Metadata::default()))
                        } else {
                            None
                        }
                    })
                } else {
                    store.get_raw_entry(&key.hgid)
                };

                match res {
                    Ok(Some(entry)) => {
                        found += 1;

                        if entry.metadata().is_lfs() && self.lfs_enabled {
                            return None;
                        } else {
                            return Some(LazyFile::IndexedLog(entry, format).into());
                        }
                    }
                    Ok(None) => {}
                    Err(err) => {
                        errors += 1;
                        if error.is_none() {
                            error.replace(format!("{key}: {err}"));
                        }
                        self.errors.keyed_error(key.clone(), err);
                    }
                }

                None
            });

        if let Some(first_key) = first_key {
            debug!(
                "Checked store Indexedlog ({cache}) for {key}{more}",
                cache = match loc {
                    StoreLocation::Cache => "cache",
                    StoreLocation::Local => "local",
                },
                key = first_key,
                more = if count > 1 {
                    format!(" and {} more", count - 1)
                } else {
                    "".into()
                },
            );
        }

        let metrics = self.metrics.indexedlog.store(loc);
        metrics.fetch(count);
        metrics.hit(found);
        metrics.miss(count - found - errors);
        metrics.err(errors);
        metrics.time_from_duration(fetch_start.elapsed()).ok();

        if found != 0 {
            debug!(
                "    Found {found} {result}",
                found = found,
                result = if found == 1 { "result" } else { "results" }
            );
        }
        if errors != 0 {
            debug!(
                "    Errors = {errors}, Error = {error:?}",
                errors = errors,
                error = error
            );
        }
    }

    pub(crate) fn fetch_aux_indexedlog(
        &mut self,
        store: &AuxStore,
        loc: StoreLocation,
        fetch_for_cas: bool,
    ) {
        let fetch_start = std::time::Instant::now();

        let mut found = 0;
        let mut errors = 0;
        let mut count = 0;
        let mut error: Option<String> = None;
        let ignore_results = self.fctx.mode().ignore_result() && !fetch_for_cas;

        let mut wants_aux = FileAttributes::AUX;
        if fetch_for_cas && loc == StoreLocation::Cache {
            // Also fetch AUX data if we are going to try fetching from CAS. This does two things:
            // 1. Fetches hash and size info needed to query CAS for file contents.
            // 2. Fetches hg content header, which is not available from CAS.
            wants_aux |= FileAttributes::PURE_CONTENT;
        }

        // If we are querying for content header without content, that can be satisfied
        // purely from AUX. Otherwise, don't say AUX can satisfy CONTENT_HEADER (to avoid
        // querying AUX unnecessarily when the header will come with the content).
        if self.common.request_attrs.content_header && !self.common.request_attrs.pure_content {
            wants_aux |= FileAttributes::CONTENT_HEADER;
        }

        let bar = ProgressBar::new_adhoc("IndexedLog", 0, "file metadata");

        self.common
            .iter_pending(wants_aux, self.compute_aux_data, |key| {
                count += 1;
                bar.increase_position(1);

                let res = if ignore_results {
                    store.contains(key.hgid).map(|contains| {
                        if contains {
                            // Insert a stub entry if caller is ignoring the results.
                            Some(FileAuxData::default())
                        } else {
                            None
                        }
                    })
                } else {
                    store.get(&key.hgid)
                };
                match res {
                    Ok(Some(aux)) => {
                        found += 1;
                        return Some(aux.into());
                    }
                    Ok(None) => {}
                    Err(err) => {
                        errors += 1;
                        if error.is_none() {
                            error.replace(format!("{key}: {err}"));
                        }
                        self.errors.keyed_error(key.clone(), err)
                    }
                }

                None
            });

        if count == 0 {
            return;
        }

        debug!(
            "Checking store AUX ({cache}) - Count = {count}",
            cache = match loc {
                StoreLocation::Cache => "cache",
                StoreLocation::Local => "local",
            },
        );

        let metrics = self.metrics.aux.store(loc);
        metrics.fetch(count);
        metrics.hit(found);
        metrics.miss(count - found - errors);
        metrics.err(errors);
        metrics.time_from_duration(fetch_start.elapsed()).ok();

        if found != 0 {
            debug!("    Found = {found}", found = found);
        }
        if errors != 0 {
            debug!(
                "    Errors = {errors}, Error = {error:?}",
                errors = errors,
                error = error
            );
        }
    }

    pub(crate) fn fetch_lfs(&mut self, store: &LfsStore, loc: StoreLocation) {
        let fetch_start = std::time::Instant::now();

        let mut count = 0;
        let mut found = 0;
        let mut pointers = 0;
        let mut error_count = 0;
        let mut first_error: Option<String> = None;

        let bar = ProgressBar::new_adhoc("LFS cache", 0, "files");

        self.common
            .iter_pending(FileAttributes::CONTENT, self.compute_aux_data, |key| {
                count += 1;

                let store_key = if let Some((ptr, _)) = self.lfs_pointers.get(key) {
                    StoreKey::Content(ContentHash::Sha256(ptr.sha256()), Some(key.clone()))
                } else {
                    StoreKey::HgId(key.clone())
                };

                match store.fetch_available(&store_key, self.fctx.mode().ignore_result()) {
                    Ok(Some(entry)) => {
                        bar.increase_position(1);
                        // TODO(meyer): Make found behavior w/r/t LFS pointers and content consistent
                        match entry {
                            LfsStoreEntry::PointerAndBlob(ptr, blob) => {
                                found += 1;
                                Some(LazyFile::Lfs(blob, ptr, self.format).into())
                            }
                            LfsStoreEntry::PointerOnly(ptr) => {
                                pointers += 1;
                                self.lfs_pointers.insert(key.clone(), (ptr.clone(), false));
                                None
                            }
                        }
                    }
                    Ok(None) => {
                        bar.increase_position(1);
                        None
                    }
                    Err(err) => {
                        bar.increase_position(1);
                        error_count += 1;
                        if first_error.is_none() {
                            first_error.replace(format!("{key}: {err}"));
                        }
                        self.errors.keyed_error(key.clone(), err);
                        None
                    }
                }
            });

        let metrics = self.metrics.lfs.store(loc);
        metrics.fetch(count);
        metrics.hit(found + pointers);
        metrics.miss(count - found - pointers - error_count);
        metrics.err(error_count);

        debug!(
            "Checked store LFS ({cache}) - Count = {count}",
            cache = match loc {
                StoreLocation::Cache => "cache",
                StoreLocation::Local => "local",
            },
            count = count,
        );

        metrics.time_from_duration(fetch_start.elapsed()).ok();

        if found != 0 {
            debug!("    Found = {found}", found = found);
        }
        if pointers > 0 {
            debug!("    Found Pointers-Only = {pointers}");
        }
        if error_count != 0 {
            debug!("    Errors = {error_count}, Error = {first_error:?}");
        }
    }

    fn found_edenapi(
        entry: FileResponse,
        indexedlog_cache: Option<Arc<IndexedLogHgIdDataStore>>,
        lfs_cache: Option<Arc<LfsStore>>,
        aux_cache: Option<Arc<AuxStore>>,
        format: SerializationFormat,
        verify_hash: bool,
        ignore_result: bool,
    ) -> Result<(StoreFile, Option<LfsPointersEntry>, Option<Entry>)> {
        let entry = entry.result?;

        let hgid = entry.key.hgid;
        let mut file = StoreFile::default();
        let mut lfsptr = None;
        let mut cache_entry = None;

        if let Some(aux_data) = entry.aux_data() {
            let aux_data = aux_data.clone();
            if let Some(aux_cache) = aux_cache.as_ref() {
                aux_cache.put(hgid, &aux_data)?;
            }
            file.aux_data = Some(aux_data);
        }

        if let Some(content) = entry.content() {
            if content.metadata().is_lfs() {
                let ptr: LfsPointersEntry = entry.try_into()?;
                if let Some(lfs_cache) = lfs_cache.as_ref() {
                    lfs_cache.add_pointer(ptr.clone())?;
                }
                lfsptr = Some(ptr);
            } else {
                if let Some(cache) = &indexedlog_cache {
                    let mut e =
                        Entry::new(hgid, entry.data(verify_hash)?, entry.metadata()?.clone());

                    // Pre-compress content here since we are being called in parallel (and
                    // compression is CPU intensive).
                    cache.maybe_compress_content(&mut e)?;

                    cache_entry = Some(e);
                }

                file.content = Some(if ignore_result {
                    // Populate-cache callers only need to mark the request as complete. Drop the
                    // EdenAPI response body in this worker instead of carrying it back to the
                    // coordinator.
                    LazyFile::Raw(Blob::Bytes(Bytes::new()))
                } else {
                    LazyFile::SaplingRemoteApi(entry, format, verify_hash)
                });
            }
        }

        Ok((file, lfsptr, cache_entry))
    }

    pub(crate) fn fetch_edenapi(
        &mut self,
        store: &SaplingRemoteApiFileStore,
        indexedlog_cache: Option<Arc<IndexedLogHgIdDataStore>>,
        lfs_cache: Option<Arc<LfsStore>>,
        aux_cache: Option<Arc<AuxStore>>,
    ) {
        let fetchable = FileAttributes::CONTENT | FileAttributes::AUX;

        let pending = self.pending_nonlfs(fetchable);
        if pending.is_empty() {
            return;
        }

        let mut fetching_keys: HashSet<Key> = pending.iter().cloned().collect();

        let count = pending.len();
        debug!("Fetching SaplingRemoteAPI - Count = {}", count);

        let mut found = 0;
        let mut found_pointers = 0;
        let mut errors = 0;
        let mut error: Option<String> = None;

        // TODO(meyer): Iterators or otherwise clean this up
        let pending_attrs: Vec<_> = pending
            .into_iter()
            .map(|k| {
                let actionable = self.common.actionable(&k, fetchable, self.compute_aux_data);
                FileSpec {
                    key: k,
                    attrs: actionable.into(),
                }
            })
            .collect();

        let bar = ProgressBar::new_adhoc("SLAPI", pending_attrs.len() as u64, "files");

        let response = match block_on(
            store
                .files_attrs(self.fctx.clone(), pending_attrs)
                .map_err(|e| e.tag_network()),
        ) {
            Ok(r) => r,
            Err(err) => {
                let err = ClonableError::new(err);
                for key in fetching_keys.into_iter() {
                    self.errors.keyed_error(key, err.clone().into());
                }
                return;
            }
        };

        let format = self.format();
        let verify_hash = self.verify_hash;
        let ignore_result = self.fctx.mode().ignore_result();
        let entries = response
            .entries
            .ready_chunks(REMOTE_PROCESS_BATCH_SIZE)
            .map(move |entry_batch| {
                let lfs_cache = lfs_cache.clone();
                let indexedlog_cache = indexedlog_cache.clone();
                let aux_cache = aux_cache.clone();
                spawn_blocking(move || {
                    entry_batch
                        .into_iter()
                        .map(|res_entry| {
                            let indexedlog_cache = indexedlog_cache.clone();
                            let lfs_cache = lfs_cache.clone();
                            let aux_cache = aux_cache.clone();
                            res_entry.map(move |entry| {
                                (
                                    entry.key.clone(),
                                    Self::found_edenapi(
                                        entry,
                                        indexedlog_cache,
                                        lfs_cache,
                                        aux_cache,
                                        format,
                                        verify_hash,
                                        ignore_result,
                                    ),
                                )
                            })
                        })
                        .collect::<Vec<_>>()
                })

                // Processing a response may involve compressing the response, which
                // can be expensive. If we don't process entries fast enough, edenapi
                // can start queueing up responses which causes forever increasing
                // memory usage. So let's process responses in parallel to stay ahead
                // of download speeds while avoiding one blocking task per file.
            })
            .buffer_unordered(REMOTE_PROCESS_CONCURRENCY);

        // Record found entries
        let mut unknown_error: Option<ClonableError> = None;
        for batch in stream_to_iter(entries) {
            let results = match batch {
                Ok(results) => results,
                Err(err) => {
                    if unknown_error.is_none() {
                        unknown_error.replace(ClonableError::new(err.into()));
                    }
                    continue;
                }
            };

            for res in results {
                bar.increase_position(1);

                let (key, res) = match res {
                    Ok(result) => result,
                    Err(err) => {
                        let key = sapling_remote_api_error_key(&err);
                        let err = err.tag_network();
                        if let Some(key) = key {
                            fetching_keys.remove(&key);
                            self.errors.keyed_error(key, err);
                            continue;
                        }
                        if unknown_error.is_none() {
                            unknown_error.replace(ClonableError::new(err));
                        }
                        continue;
                    }
                };

                fetching_keys.remove(&key);
                match res {
                    Ok((file, maybe_lfsptr, cache_entry)) => {
                        if let Some(lfsptr) = maybe_lfsptr {
                            found_pointers += 1;
                            self.found_pointer(key.clone(), lfsptr, false);
                        } else {
                            found += 1;
                        }
                        if let Some(cache_entry) = cache_entry {
                            self.cache_entry(cache_entry);
                        }

                        self.found_attributes(key, file);
                    }
                    Err(err) => {
                        errors += 1;
                        if error.is_none() {
                            error.replace(format!("{key}: {err}"));
                        }
                        self.errors.keyed_error(key, NetworkError::wrap(err))
                    }
                }
            }
        }

        for missing_key in fetching_keys.into_iter() {
            match &unknown_error {
                Some(error) => self.errors.keyed_error(missing_key, error.clone().into()),
                None => {
                    // This should never happen.
                    self.errors.keyed_error(
                        missing_key,
                        anyhow!("key not returned from files_attr request"),
                    )
                }
            };
        }

        // Flush buffered entries to indexedlog so they are visible to other readers sooner (i.e.
        // don't wait until after LFS fetching is done). This appends to the indexedlog in-memory
        // buffer, but will not necessarily sync the logs to disk.
        self.flush_to_indexedlog();

        if found != 0 {
            debug!("    Found = {found}", found = found);
        }
        if found_pointers != 0 {
            debug!(
                "    Found Pointers = {found_pointers}",
                found_pointers = found_pointers
            );
        }
        if errors != 0 {
            debug!(
                "    Errors = {errors}, Error = {error:?}",
                errors = errors,
                error = error
            );
        }

        let span = tracing::info_span!(
            "fetch_edenapi",
            downloaded = field::Empty,
            uploaded = field::Empty,
            requests = field::Empty,
            time = field::Empty,
            latency = field::Empty,
            download_speed = field::Empty,
            scmstore = true,
        );
        let _enter = span.enter();

        if let Ok(stats) = block_on(response.stats) {
            util::record_edenapi_stats(&span, &stats);
            // Mononoke already records the time it takes to send the request
            // (from first byte to last byte sent). We are more interested in
            // the total time since it includes time not recorded by Mononoke
            // (routing, cross regional latency, etc).
            self.metrics.edenapi.time_from_duration(stats.time).ok();
        }

        // We subtract any lfs pointers that were found -- these requests were
        // fulfilled by LFS, not SaplingRemoteAPI
        self.metrics.edenapi.fetch(count - found_pointers);
        self.metrics.edenapi.err(errors);
        self.metrics.edenapi.hit(found);
    }

    pub(crate) fn fetch_cas(&mut self, cas_manager: &CasFetchManager) {
        if self.common.request_attrs == FileAttributes::AUX {
            return;
        }

        let span = tracing::info_span!(
            "fetch_cas",
            keys = field::Empty,
            hits = field::Empty,
            errors = field::Empty,
            requests = field::Empty,
            time = field::Empty,
            scmstore = true,
        );
        let _enter = span.enter();

        let digest_to_keys = self
            .pending_nonlfs(FileAttributes::PURE_CONTENT)
            .into_iter()
            .filter_map(|key| {
                let store_file = &self.common.pending.get(&key)?.value;
                let aux_data = store_file.aux_data.as_ref()?;

                if !cas_manager.can_fetch_blob(aux_data.total_size) {
                    tracing::trace!(
                        target: "cas_client",
                        ?key,
                        size = aux_data.total_size,
                        "skipping CAS fetch for oversized file"
                    );
                    return None;
                }

                if !store_file.attrs().content_header {
                    tracing::trace!(
                        target: "cas_client",
                        ?key,
                        "skipping CAS fetch because file header metadata is unavailable"
                    );
                    return None;
                }

                Some((
                    CasDigest {
                        hash: aux_data.blake3,
                        size: aux_data.total_size,
                    },
                    key,
                    aux_data.clone(),
                ))
            })
            .fold(
                HashMap::<CasDigest, SmallVec<[(Key, FileAuxData); 1]>>::new(),
                |mut by_digest, (digest, key, aux_data)| {
                    by_digest.entry(digest).or_default().push((key, aux_data));
                    by_digest
                },
            );
        let keys_fetch_count = digest_to_keys.values().map(|keys| keys.len()).sum();
        span.record("keys", keys_fetch_count);
        if keys_fetch_count == 0 {
            return;
        }

        let digests: Vec<_> = digest_to_keys.keys().copied().collect();
        let Some((guard, batches)) = cas_manager.fetch(&digests, CasDigestType::File) else {
            tracing::debug!(
                target: "cas_client",
                keys = keys_fetch_count,
                "skipping CAS file fetch"
            );
            return;
        };
        self.fctx.set_fetch_from_cas_attempted(true);

        let mut pending = digest_to_keys;
        let mut hits = 0;
        let mut errors = 0;
        let mut requests = 0;
        let mut healthy = true;
        let start = Instant::now();
        let bar = ProgressBar::new_adhoc("CAS", digests.len() as u64, "files");

        let mut batches = batches.fuse();
        while let Some(ready) = block_on(Self::next_ready_batches(&mut batches)) {
            let mut files_to_process = Vec::new();
            for batch in ready {
                requests += 1;
                let batch = match batch {
                    Ok(batch) => batch,
                    Err(error) => {
                        healthy = false;
                        errors += 1;
                        tracing::warn!(
                            target: "cas_client",
                            ?error,
                            "CAS batch fetch failed; falling back to EdenAPI"
                        );
                        continue;
                    }
                };
                self.metrics.cas_backend.update(&batch.backend_stats);

                let files = batch.results.into_iter().filter_map(|(digest, result)| {
                    bar.increase_position(1);
                    let Some(keys) = pending.remove(&digest) else {
                        healthy = false;
                        guard.reject();
                        tracing::error!(
                            target: "cas_client",
                            ?digest,
                            "CAS returned an unrequested digest"
                        );
                        return None;
                    };

                    match result {
                        Ok(Some(content)) => Some((keys, content)),
                        Ok(None) => None,
                        Err(error) => {
                            healthy = false;
                            let key_count = keys.len();
                            errors += key_count;
                            tracing::warn!(
                                target: "cas_client",
                                ?digest,
                                ?error,
                                key_count,
                                "CAS digest fetch failed; falling back to EdenAPI"
                            );
                            self.errors.multiple_keyed_error(
                                keys.into_iter().map(|(key, _)| key),
                                format!("CAS fetch failed for {digest:?}"),
                                error,
                            );
                            None
                        }
                    }
                });
                files_to_process.extend(files);
            }

            let file_cache = self.file_cache.clone();
            let ignore_result = self.fctx.mode().ignore_result();
            let cas_metrics = self.metrics.cas;
            // Cache compression is CPU intensive. Process bounded groups in parallel so CAS
            // responses do not queue in memory behind the coordinator thread.
            let processed_files = stream::iter(files_to_process)
                .ready_chunks(REMOTE_PROCESS_BATCH_SIZE)
                .map(move |batch| {
                    let file_cache = file_cache.clone();
                    spawn_blocking(move || {
                        let file_cache = file_cache.as_deref();
                        batch
                            .into_iter()
                            .flat_map(|(keys, content)| {
                                keys.into_iter().map(move |(key, aux_data)| {
                                    Self::process_cas_file(
                                        key,
                                        aux_data,
                                        content.clone(),
                                        file_cache,
                                        ignore_result,
                                        cas_metrics,
                                    )
                                })
                            })
                            .collect::<Vec<_>>()
                    })
                })
                .buffer_unordered(REMOTE_PROCESS_CONCURRENCY);

            for processed_batch in stream_to_iter(processed_files) {
                let processed_batch = match processed_batch {
                    Ok(processed_batch) => processed_batch,
                    Err(error) => {
                        errors += 1;
                        tracing::warn!(
                            target: "cas_client",
                            ?error,
                            "failed to process CAS files; falling back to EdenAPI"
                        );
                        continue;
                    }
                };

                for (key, result) in processed_batch {
                    match result {
                        Ok((file, cache_entry)) => {
                            if let Some(cache_entry) = cache_entry {
                                self.cache_entry(cache_entry);
                            }
                            self.found_attributes(key, file);
                            hits += 1;
                        }
                        Err(error) => {
                            errors += 1;
                            tracing::warn!(
                                target: "cas_client",
                                ?key,
                                ?error,
                                "failed to process CAS file; falling back to EdenAPI"
                            );
                            self.errors.keyed_error(key, error);
                        }
                    }
                }
            }
        }

        guard.finish(if healthy {
            CasFetchOutcome::Healthy
        } else {
            CasFetchOutcome::Failed
        });

        self.flush_to_indexedlog();

        let elapsed = start.elapsed();
        span.record("hits", hits);
        span.record("errors", errors);
        span.record("requests", requests);
        span.record("time", elapsed.as_millis() as u64);

        self.metrics.cas.fetch(keys_fetch_count);
        self.metrics.cas.hit(hits);
        self.metrics.cas.err(errors);
        self.metrics.cas.miss(keys_fetch_count - hits);
        self.metrics.cas.time_from_duration(elapsed).ok();
        tracing::debug!(
            target: "cas_client",
            keys = keys_fetch_count,
            hits,
            errors,
            requests,
            duration = ?elapsed,
            "CAS file fetch completed"
        );
    }

    /// The next batch of CAS results and the batches already waiting behind it,
    /// until they hold enough results to fill every processing slot, or
    /// `REMOTE_PROCESS_READY_BYTES`. Never waits for more. A call that takes the
    /// last batches sees the stream end, and the next call polls it again, so it
    /// must be fused.
    async fn next_ready_batches(
        batches: &mut Fuse<BoxStream<'_, Result<CasBatch>>>,
    ) -> Option<Vec<Result<CasBatch>>> {
        let size = |batch: &Result<CasBatch>| {
            batch.as_ref().map_or((0, 0), |batch| {
                let bytes = batch.results.iter().map(|(digest, _)| digest.size).sum();
                (batch.results.len(), bytes)
            })
        };
        let mut ready = vec![batches.next().await?];
        let (mut count, mut bytes) = size(&ready[0]);
        while count < REMOTE_PROCESS_BATCH_SIZE * REMOTE_PROCESS_CONCURRENCY
            && bytes < REMOTE_PROCESS_READY_BYTES
            && let Some(Some(batch)) = batches.next().now_or_never()
        {
            let (more, more_bytes) = size(&batch);
            count += more;
            bytes += more_bytes;
            ready.push(batch);
        }
        Some(ready)
    }

    fn process_cas_file(
        key: Key,
        aux_data: FileAuxData,
        content: Blob,
        file_cache: Option<&IndexedLogHgIdDataStore>,
        ignore_result: bool,
        metrics: &FetchMetrics,
    ) -> (Key, Result<(StoreFile, Option<Entry>)>) {
        let result = (|| {
            check_cas_file_header(&aux_data, &content).inspect_err(|_| metrics.invalid(1))?;
            let mut file = StoreFile {
                content: Some(LazyFile::Raw(content)),
                aux_data: Some(aux_data),
            };
            let cache_entry = file_cache
                .map(|cache| -> Result<Entry> {
                    let mut entry = Entry::new(key.hgid, file.hg_content()?, Metadata::default());
                    cache.maybe_compress_content(&mut entry)?;
                    Ok(entry)
                })
                .transpose()?;

            if ignore_result {
                file.content = Some(LazyFile::Raw(Blob::Bytes(Bytes::new())));
            }

            Ok((file, cache_entry))
        })();

        (key, result)
    }

    pub(crate) fn fetch_lfs_remote(&mut self, client: &LfsClient, buffer_in_memory: bool) {
        let cache = &client.shared;

        let errors = &mut self.errors;
        let pending: HashSet<_> = self
            .lfs_pointers
            .iter()
            .map(|(key, (ptr, write))| {
                if *write {
                    if let Err(err) = cache.add_pointer(ptr.clone()) {
                        errors.keyed_error(key.clone(), err);
                    }
                }
                (ptr.sha256(), ptr.size() as usize)
            })
            .collect();

        let mut key_map: HashMap<Sha256, Vec<(Key, LfsPointersEntry)>> = HashMap::new();
        for (key, (ptr, _)) in self.lfs_pointers.iter() {
            let keys = key_map.entry(ptr.sha256()).or_default();
            keys.push((key.clone(), ptr.clone()));
        }

        if pending.is_empty() {
            return;
        }

        debug!("Fetching LFS - Count = {count}", count = pending.len());

        let mut keyed_errors = Vec::<(Key, anyhow::Error)>::new();
        let mut other_errors = vec![];

        let bar = ProgressBar::new_adhoc("LFS remote", pending.len() as u64, "files");

        // Fetch & write to local LFS stores
        let top_level_error = if buffer_in_memory {
            // Legacy path that streams LFS blob into memory.
            client.remote.batch_fetch(
                self.fctx.clone(),
                &pending,
                |sha256, data| -> Result<()> {
                    bar.increase_position(1);

                    cache.add_blob(&sha256, data.clone())?;

                    // Unwrap is safe because the only place sha256 could come from is
                    // `pending` and all of its entries were put in `key_map`.
                    for (key, ptr) in key_map.get(&sha256).unwrap().iter() {
                        let file = StoreFile {
                            content: Some(LazyFile::Lfs(
                                data.clone().into(),
                                ptr.clone(),
                                self.format,
                            )),
                            ..Default::default()
                        };

                        self.found_attributes(key.clone(), file);
                        self.lfs_pointers.remove(key);
                    }

                    Ok(())
                },
                |sha256, error| {
                    if let Some(keys) = key_map.get(&sha256) {
                        let error = ClonableError::new(NetworkError::wrap(error));
                        for (key, _) in keys.iter() {
                            keyed_errors.push(((*key).clone(), error.clone().into()));
                        }
                    } else {
                        other_errors.push(anyhow!("invalid other lfs error: {error:?}"));
                    }
                },
            )
        } else {
            (|| -> Result<()> {
                // Put LFS cache into "consistent read" mode where cache insertions we made during
                // `batch_fetch` are guaranteed to be readable from cache. This is so we can download,
                // flush cache, and return mmap backed slices without worrying about the cache rotating
                // out from underneath us.
                let _consistent_reads = cache.with_consistent_reads()?;

                let mut successful_hashes = Vec::with_capacity(pending.len());

                // New path that streams LFS blob into indexedlog cache.
                let res = client.batch_fetch(
                    self.fctx.clone(),
                    &pending,
                    |sha256| {
                        bar.increase_position(1);
                        successful_hashes.push(sha256);
                    },
                    |sha256, error| {
                        if let Some(keys) = key_map.get(&sha256) {
                            let error = ClonableError::new(NetworkError::wrap(error));
                            for (key, _) in keys.iter() {
                                keyed_errors.push(((*key).clone(), error.clone().into()));
                            }
                        } else {
                            other_errors.push(anyhow!("invalid other lfs error: {error:?}"));
                        }
                    },
                );

                if !self.fctx.mode().ignore_result() {
                    // Sync buffered chunks to indexedlog so the fetching below hits the mmap'd back data.
                    // The goal is to never hold an entire LFS file's content on the heap.
                    if let Err(err) = cache.flush() {
                        self.errors.other_error(err);
                    }
                }

                // Unwrap is safe because the only place sha256 could come from is
                // `pending` and all of its entries were put in `key_map`.
                for hash in successful_hashes {
                    for (key, ptr) in key_map.get(&hash).unwrap().iter() {
                        let file = if self.fctx.mode().ignore_result() {
                            // Caller doesn't want data - send stub value.
                            StoreFile {
                                content: Some(LazyFile::Lfs(
                                    Bytes::new().into(),
                                    ptr.clone(),
                                    self.format,
                                )),
                                ..Default::default()
                            }
                        } else {
                            let data = match cache.get_blob(&hash, ptr.size()) {
                                Ok(Some(data)) => data,
                                Ok(None) => {
                                    self.errors.keyed_error(
                                        key.clone(),
                                        anyhow!("LFS file missing from cache after download"),
                                    );
                                    continue;
                                }
                                Err(err) => {
                                    self.errors.keyed_error(key.clone(), err);
                                    continue;
                                }
                            };

                            StoreFile {
                                content: Some(LazyFile::Lfs(data, ptr.clone(), self.format)),
                                ..Default::default()
                            }
                        };

                        self.found_attributes(key.clone(), file);
                        self.lfs_pointers.remove(key);
                    }
                }
                res
            })()
        };

        if let Err(err) = top_level_error {
            let err = ClonableError::new(err);
            for (key, (_ptr, _write)) in self.lfs_pointers.iter() {
                self.errors.keyed_error(key.clone(), err.clone().into());
            }
        }

        for (key, error) in keyed_errors.into_iter() {
            self.errors.keyed_error(key, error);
        }
        for error in other_errors.into_iter() {
            self.errors.other_error(error);
        }
    }

    // TODO(meyer): Improve how local caching works. At the very least do this in the background.
    // TODO(meyer): Log errors here instead of just ignoring.
    pub(crate) fn derive_computable(&mut self, aux_cache: Option<&AuxStore>) {
        if !self.compute_aux_data {
            return;
        }

        // When ignoring results, we don't reliably have file content, so don't derive.
        if self.fctx.mode().ignore_result() {
            return;
        }

        let progress_bar = self.common.progress_bar();
        let request_attrs = self.common.request_attrs;
        let results = &mut self.common.results;
        self.common.pending.retain(|key, pending| {
            let span = tracing::debug_span!("checking derivations", %key);
            let _guard = span.enter();

            let value = &mut pending.value;
            let existing_attrs = value.attrs();
            let missing = request_attrs - existing_attrs;
            let actionable = existing_attrs.with_computable() & missing;

            if actionable.aux_data {
                let mut new = std::mem::take(value);

                tracing::debug!("computing aux data");
                if let Err(err) = new.compute_aux_data() {
                    *value = new;
                    self.errors.keyed_error(key.clone(), err);
                } else {
                    tracing::debug!("computed aux data");

                    // mark complete if applicable
                    if new.attrs().has(request_attrs) {
                        tracing::debug!("marking complete");

                        self.metrics
                            .aux
                            .store(StoreLocation::Cache)
                            .computed(pending.count);

                        if let Some(aux_cache) = aux_cache {
                            if let Some(ref aux_data) = new.aux_data {
                                let _ = aux_cache.put(key.hgid, aux_data);
                            }
                        }

                        let new = new.mask(request_attrs);
                        fan_out_cloned((key.clone(), new), pending.count, |(key, new)| {
                            results.push_item((key, new));
                        });
                        progress_bar.increase_position(pending.count as u64);

                        // Remove this entry from `pending`.
                        return false;
                    } else {
                        *value = new;
                    }
                }
            }

            // Don't remove this entry from `pending`.
            true
        });
    }
}

fn sapling_remote_api_error_key(err: &SaplingRemoteApiError) -> Option<Key> {
    match err {
        SaplingRemoteApiError::ServerError(err) => err.key.clone(),
        _ => None,
    }
}

/// Errors if `aux_data` has an empty header for `content` that starts with the hg metadata marker.
/// Sapling always stores such content behind an escape block, `\x01\n\x01\n`, so caching the
/// blob rebuilt from the empty header under the filenode would change the file for every later read.
fn check_cas_file_header(aux_data: &FileAuxData, content: &Blob) -> Result<()> {
    if aux_data
        .file_header_metadata
        .as_ref()
        .is_some_and(|header| !header.is_empty())
    {
        return Ok(());
    }

    let mut prefix = [0; 2];
    if content.copy_range(0, &mut prefix) == prefix.len() && &prefix == b"\x01\n" {
        bail!("empty file header for content that starts with the hg metadata marker");
    }
    Ok(())
}

impl FetchState<'_> {
    // Flush pending files to indexedlog file cache. This appends to the indexedlog in-memory
    // buffer, but will not necessarily sync the logs to disk.
    fn flush_to_indexedlog(&mut self) {
        if let Some(file_cache) = &self.file_cache {
            if let Err(err) = file_cache.put_batch(&mut self.files_to_cache) {
                self.errors.other_error(err);
            }
            self.files_to_cache.clear();
        }
    }

    pub(crate) fn finish(&mut self) {
        // We made it to the end with no overall errors - report_missing=true so we report errors
        // for any items we unexpectedly didn't get results for.
        self.common.results(std::mem::take(&mut self.errors), true);
    }
}

impl Drop for FetchState<'_> {
    fn drop(&mut self) {
        self.flush_to_indexedlog();

        self.common.results(std::mem::take(&mut self.errors), false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cas_file_header_checks_the_marker_across_chunks() -> Result<()> {
        let mut aux = FileAuxData {
            file_header_metadata: Some(Bytes::new()),
            ..Default::default()
        };
        let mut builder = blob::Builder::new();
        builder.append(Bytes::from_static(b"\x01"));
        builder.append(Bytes::from_static(b"\ntext"));
        let content = builder.into_blob();
        assert!(check_cas_file_header(&aux, &content).is_err());

        aux.file_header_metadata = Some(Bytes::from_static(b"\x01\n\x01\n"));
        check_cas_file_header(&aux, &content)
    }

    #[test]
    fn cas_file_header_accepts_unescaped_content() -> Result<()> {
        let aux = FileAuxData {
            file_header_metadata: Some(Bytes::new()),
            ..Default::default()
        };
        for data in [b"".as_slice(), b"\x01", b"\x01xtext"] {
            check_cas_file_header(&aux, &Blob::from_static(data))?;
        }
        Ok(())
    }

    /// A batch of `count` results of `size` bytes each.
    fn batch(count: usize, size: u64) -> Result<CasBatch> {
        let results = (0..count)
            .map(|_| {
                let digest = CasDigest {
                    hash: [0; 32].into(),
                    size,
                };
                (digest, Ok(None))
            })
            .collect();
        Ok(CasBatch {
            backend_stats: Default::default(),
            results,
        })
    }

    #[test]
    fn takes_ready_batches_until_every_processing_slot_or_a_requests_worth_of_bytes() {
        let taken = |batches: Vec<Result<CasBatch>>| {
            let mut batches = stream::iter(batches).boxed().fuse();
            block_on(FetchState::next_ready_batches(&mut batches)).map_or(0, |ready| ready.len())
        };
        assert_eq!(
            taken((0..20).map(|_| batch(13, 1_000)).collect()),
            10,
            "small results: batches until they hold 128 results, one for every processing slot"
        );
        assert_eq!(
            taken((0..20).map(|_| batch(2, 1 << 20)).collect()),
            4,
            "large results: batches until they hold 8 MiB, about what one request holds"
        );
    }
}
