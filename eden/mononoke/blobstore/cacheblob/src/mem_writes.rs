/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::collections::HashMap;
use std::future::Future;
use std::mem;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use async_trait::async_trait;
use blobstore::Blobstore;
use blobstore::BlobstoreGetData;
use blobstore::BlobstoreIsPresent;
use blobstore::DEFAULT_PUT_BEHAVIOUR;
use blobstore::KeyedBlobstore;
use blobstore::OverwriteStatus;
use blobstore::PutBehaviour;
use context::CoreContext;
use futures::future;
use futures::stream::StreamExt;
use futures::stream::TryStreamExt;
use lock_ext::LockExt;
use mononoke_types::BlobstoreBytes;
use tokio::sync::Mutex as AsyncMutex;

#[derive(Default, Debug)]
pub struct Cache {
    live: HashMap<String, BlobstoreBytes>,
    flushing: Option<Arc<HashMap<String, BlobstoreBytes>>>,
}

impl Cache {
    pub fn len(&self) -> usize {
        self.live.len() + self.flushing.as_ref().map_or(0, |flushing| flushing.len())
    }

    /// Remove all entries from the live buffer whose keys start with the
    /// given prefix. Entries that are currently being flushed are not
    /// affected. Returns the number of entries removed.
    pub fn remove_by_prefix(&mut self, prefix: &str) -> usize {
        let before = self.live.len();
        self.live.retain(|key, _| !key.starts_with(prefix));
        before - self.live.len()
    }
}

/// A blobstore wrapper that reads from the underlying blobstore but writes to memory.
#[derive(Clone, Debug)]
pub struct MemWritesBlobstore<T> {
    inner: T,
    cache: Arc<Mutex<Cache>>,
    // Mutex to ensure only one task is flushing the cache at a time.
    // Note: this doesn't wrap the cache as read access is permitted while
    // the mutex is held.
    flush_mutex: Arc<AsyncMutex<()>>,
    no_access_to_inner: Arc<AtomicBool>,
}

impl<T: std::fmt::Display> std::fmt::Display for MemWritesBlobstore<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "MemWritesBlobstore<{}>", self.inner)
    }
}

impl<T: Blobstore + Clone> MemWritesBlobstore<T> {
    pub fn new(blobstore: T) -> Self {
        Self {
            inner: blobstore,
            cache: Default::default(),
            flush_mutex: Default::default(),
            no_access_to_inner: Default::default(),
        }
    }

    /// Internal implementation for put operations that respects PutBehaviour
    async fn put_impl<'a>(
        &'a self,
        ctx: &'a CoreContext,
        key: String,
        value: BlobstoreBytes,
        put_behaviour: PutBehaviour,
    ) -> Result<OverwriteStatus> {
        match put_behaviour {
            PutBehaviour::Overwrite => {
                // Just insert without checking
                self.cache.with(|cache| cache.live.insert(key, value));
                Ok(OverwriteStatus::NotChecked)
            }
            PutBehaviour::IfAbsent | PutBehaviour::OverwriteAndLog => {
                // Check if key is already present
                let is_present = self.is_present(ctx, &key).await?;
                if is_present.assume_not_found_if_unsure() {
                    if put_behaviour.should_overwrite() {
                        // OverwriteAndLog: overwrite and report it
                        self.cache.with(|cache| cache.live.insert(key, value));
                        Ok(OverwriteStatus::Overwrote)
                    } else {
                        // IfAbsent: don't overwrite
                        Ok(OverwriteStatus::Prevented)
                    }
                } else {
                    // Key doesn't exist, insert it
                    self.cache.with(|cache| cache.live.insert(key, value));
                    Ok(OverwriteStatus::New)
                }
            }
        }
    }

    /// Write all in-memory entries to underlying blobstore.
    ///
    /// NOTE: In case of error all pending changes will be lost.
    pub async fn persist<'a>(&'a self, ctx: &'a CoreContext) -> Result<()> {
        if self.no_access_to_inner.load(Ordering::Relaxed) {
            return Err(anyhow!(
                "unexpected write to memory blobstore when access to inner blobstore was disabled"
            ));
        }

        // Obtain the flush mutex.  This should ensure that only one persist
        // happens at a time.
        let _flush_guard = self.flush_mutex.lock().await;

        let items = self.cache.with(|cache| {
            if cache.flushing.is_some() {
                // This should be prevented by the flush guard.
                return Err(anyhow!(
                    "unexpected persist while another persist is ongoing"
                ));
            }
            let flushing = Arc::new(mem::take(&mut cache.live));
            cache.flushing = Some(flushing.clone());
            Ok(flushing)
        })?;

        let flush = async_stream::stream! {
            for (key, value) in items.iter() {
                 yield self.inner.put(ctx, key.clone(), value.clone());
            }
        };

        let result = flush
            .buffered(4096)
            .try_for_each(|_| future::ready(Ok(())))
            .await;

        // Discard flushing items, whether or not we were successful at
        // flushing the cache.
        self.cache.with(|cache| {
            cache.flushing = None;
        });

        result
    }

    pub fn get_cache(&self) -> &Arc<Mutex<Cache>> {
        &self.cache
    }
}

#[async_trait]
impl<T: Blobstore + Clone> Blobstore for MemWritesBlobstore<T> {
    async fn put<'a>(
        &'a self,
        _ctx: &'a CoreContext,
        key: String,
        value: BlobstoreBytes,
    ) -> Result<()> {
        self.cache.with(|cache| cache.live.insert(key, value));
        Ok(())
    }

    async fn get<'a>(
        &'a self,
        ctx: &'a CoreContext,
        key: &'a str,
    ) -> Result<Option<BlobstoreGetData>> {
        let value = self.cache.with(|cache| {
            if let Some(value) = cache.live.get(key) {
                Some(value.clone())
            } else if let Some(flushing) = cache.flushing.as_ref() {
                flushing.get(key).cloned()
            } else {
                None
            }
        });

        match value {
            Some(value) => Ok(Some(value.into())),
            None => {
                if self.no_access_to_inner.load(Ordering::Relaxed) {
                    return Ok(None);
                }

                Ok(self.inner.get(ctx, key).await?)
            }
        }
    }

    async fn is_present<'a>(
        &'a self,
        ctx: &'a CoreContext,
        key: &'a str,
    ) -> Result<BlobstoreIsPresent> {
        // Check cache first
        let in_cache = self.cache.with(|cache| {
            cache.live.contains_key(key)
                || cache
                    .flushing
                    .as_ref()
                    .is_some_and(|flushing| flushing.contains_key(key))
        });

        if in_cache {
            return Ok(BlobstoreIsPresent::Present);
        }

        // Check inner blobstore if access is allowed
        if self.no_access_to_inner.load(Ordering::Relaxed) {
            return Ok(BlobstoreIsPresent::Absent);
        }

        self.inner.is_present(ctx, key).await
    }

    async fn unlink<'a>(&'a self, _ctx: &'a CoreContext, _key: &'a str) -> Result<()> {
        Err(anyhow!("MemWritesBlobstore does not support unlink"))
    }

    async fn put_explicit<'a>(
        &'a self,
        ctx: &'a CoreContext,
        key: String,
        value: BlobstoreBytes,
        put_behaviour: PutBehaviour,
    ) -> Result<OverwriteStatus> {
        self.put_impl(ctx, key, value, put_behaviour).await
    }

    async fn put_with_status<'a>(
        &'a self,
        ctx: &'a CoreContext,
        key: String,
        value: BlobstoreBytes,
    ) -> Result<OverwriteStatus> {
        self.put_impl(ctx, key, value, DEFAULT_PUT_BEHAVIOUR).await
    }
}

/// A KeyedBlobstore wrapper that reads from the underlying blobstore but writes to memory.
#[derive(Clone, Debug)]
pub struct MemWritesKeyedBlobstore<T> {
    inner: T,
    cache: Arc<Mutex<Cache>>,
    // Mutex to ensure only one task is flushing the cache at a time.
    // Note: this doesn't wrap the cache as read access is permitted while
    // the mutex is held.
    flush_mutex: Arc<AsyncMutex<()>>,
    no_access_to_inner: Arc<AtomicBool>,
}

impl<T: std::fmt::Display> std::fmt::Display for MemWritesKeyedBlobstore<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "MemWritesKeyedBlobstore<{}>", self.inner)
    }
}

impl<T: KeyedBlobstore + Clone> MemWritesKeyedBlobstore<T> {
    pub fn new(blobstore: T) -> Self {
        Self {
            inner: blobstore,
            cache: Default::default(),
            flush_mutex: Default::default(),
            no_access_to_inner: Default::default(),
        }
    }

    /// Write all in-memory entries to underlying blobstore.
    ///
    /// NOTE: In case of error all pending changes will be lost.
    pub async fn persist<'a>(&'a self, ctx: &'a CoreContext) -> Result<()> {
        if self.no_access_to_inner.load(Ordering::Relaxed) {
            return Err(anyhow!(
                "unexpected write to memory blobstore when access to inner blobstore was disabled"
            ));
        }

        self.flush_with(|items| async move {
            let flush = async_stream::stream! {
                for (key, value) in items.iter() {
                     yield self.inner.put(ctx, key.clone(), value.clone());
                }
            };
            flush
                .buffered(4096)
                .try_for_each(|_| future::ready(Ok(())))
                .await
        })
        .await
    }

    /// Flush all in-memory entries with `flush`, which receives them and
    /// stores them as it chooses. Only one flush runs at a time, and the
    /// entries stay readable through this blobstore until `flush` finishes.
    ///
    /// NOTE: The entries are discarded afterwards, whether or not `flush`
    /// succeeded.
    pub async fn flush_with<F, Fut>(&self, flush: F) -> Result<()>
    where
        F: FnOnce(Arc<HashMap<String, BlobstoreBytes>>) -> Fut,
        Fut: Future<Output = Result<()>>,
    {
        // Obtain the flush mutex.  This should ensure that only one flush
        // happens at a time.
        let _flush_guard = self.flush_mutex.lock().await;

        let items = self.cache.with(|cache| {
            if cache.flushing.is_some() {
                // This should be prevented by the flush guard.
                return Err(anyhow!(
                    "unexpected persist while another persist is ongoing"
                ));
            }
            let flushing = Arc::new(mem::take(&mut cache.live));
            cache.flushing = Some(flushing.clone());
            Ok(flushing)
        })?;

        let result = flush(items).await;

        // Discard flushing items, whether or not we were successful at
        // flushing the cache.
        self.cache.with(|cache| {
            cache.flushing = None;
        });

        result
    }

    pub fn get_inner(&self) -> T {
        self.inner.clone()
    }

    pub fn get_cache(&self) -> &Arc<Mutex<Cache>> {
        &self.cache
    }

    pub fn set_no_access_to_inner(&self, no_access_to_inner: bool) {
        self.no_access_to_inner
            .store(no_access_to_inner, Ordering::Relaxed);
    }

    /// Remove all entries from the live write buffer whose keys start with
    /// the given prefix. This prevents them from being flushed to the
    /// underlying blobstore on the next `persist()`. Entries that are
    /// currently being flushed are not affected. Returns the number of
    /// entries removed.
    pub fn remove_by_prefix(&self, prefix: &str) -> usize {
        self.cache.with(|cache| cache.remove_by_prefix(prefix))
    }
}

#[async_trait]
impl<T: KeyedBlobstore + Clone> KeyedBlobstore for MemWritesKeyedBlobstore<T> {
    async fn get<'a>(
        &'a self,
        ctx: &'a CoreContext,
        key: &'a str,
    ) -> Result<Option<BlobstoreGetData>> {
        let value = self.cache.with(|cache| {
            if let Some(value) = cache.live.get(key) {
                Some(value.clone())
            } else if let Some(flushing) = cache.flushing.as_ref() {
                flushing.get(key).cloned()
            } else {
                None
            }
        });

        match value {
            Some(value) => Ok(Some(value.into())),
            None => {
                if self.no_access_to_inner.load(Ordering::Relaxed) {
                    return Ok(None);
                }

                Ok(self.inner.get(ctx, key).await?)
            }
        }
    }

    async fn put<'a>(
        &'a self,
        _ctx: &'a CoreContext,
        key: String,
        value: BlobstoreBytes,
    ) -> Result<()> {
        self.cache.with(|cache| cache.live.insert(key, value));
        Ok(())
    }

    async fn is_present<'a>(
        &'a self,
        ctx: &'a CoreContext,
        key: &'a str,
    ) -> Result<BlobstoreIsPresent> {
        let in_cache = self.cache.with(|cache| {
            cache.live.contains_key(key)
                || cache
                    .flushing
                    .as_ref()
                    .is_some_and(|flushing| flushing.contains_key(key))
        });

        if in_cache {
            return Ok(BlobstoreIsPresent::Present);
        }

        if self.no_access_to_inner.load(Ordering::Relaxed) {
            return Ok(BlobstoreIsPresent::Absent);
        }

        self.inner.is_present(ctx, key).await
    }

    async fn copy<'a>(
        &'a self,
        ctx: &'a CoreContext,
        old_key: &'a str,
        new_key: String,
    ) -> Result<()> {
        let value = self
            .get(ctx, old_key)
            .await?
            .with_context(|| format!("key {old_key} not present"))?;
        self.put(ctx, new_key, value.into()).await
    }

    async fn unlink<'a>(&'a self, _ctx: &'a CoreContext, _key: &'a str) -> Result<()> {
        Err(anyhow!("MemWritesKeyedBlobstore does not support unlink"))
    }

    /// Replaces the value stored in the inner blobstore at once instead of
    /// buffering it, because `persist` stores only values whose keys are
    /// absent. It does so even when the buffer is used as a sandbox whose
    /// writes are meant to stay in memory.
    async fn put_overwriting<'a>(
        &'a self,
        ctx: &'a CoreContext,
        key: String,
        value: BlobstoreBytes,
    ) -> Result<()> {
        if self.no_access_to_inner.load(Ordering::Relaxed) {
            return Err(anyhow!(
                "unexpected write to memory blobstore when access to inner blobstore was disabled"
            ));
        }
        self.inner.put_overwriting(ctx, key, value).await
    }
}

#[cfg(test)]
mod test {
    use std::time::Duration;

    use blobstore::PutBehaviour;
    use borrowed::borrowed;
    use bytes::Bytes;
    use cloned::cloned;
    use fbinit::FacebookInit;
    use memblob::Memblob;
    use mononoke_macros::mononoke;
    use tokio::sync::watch;

    use super::*;

    #[mononoke::fbinit_test]
    async fn basic_read(fb: FacebookInit) {
        let ctx = CoreContext::test_mock(fb);
        borrowed!(ctx);
        let inner = Memblob::default();
        let foo_key = "foo";
        inner
            .put(
                ctx,
                foo_key.to_owned(),
                BlobstoreBytes::from_bytes("foobar"),
            )
            .await
            .expect("initial put should work");
        let outer = MemWritesBlobstore::new(inner.clone());

        assert!(
            outer
                .is_present(ctx, foo_key)
                .await
                .expect("is_present to inner should work")
                .assume_not_found_if_unsure()
        );

        assert_eq!(
            outer
                .get(ctx, foo_key)
                .await
                .expect("get to inner should work")
                .expect("value should be present")
                .into_raw_bytes(),
            Bytes::from("foobar"),
        );
    }

    #[mononoke::fbinit_test]
    async fn redirect_writes(fb: FacebookInit) {
        let ctx = CoreContext::test_mock(fb);
        borrowed!(ctx);
        let inner = Memblob::default();
        let foo_key = "foo";

        let outer = MemWritesBlobstore::new(inner.clone());
        outer
            .put(
                ctx,
                foo_key.to_owned(),
                BlobstoreBytes::from_bytes("foobar"),
            )
            .await
            .expect("put should work");

        assert!(
            !inner
                .is_present(ctx, foo_key)
                .await
                .expect("is_present on inner should work")
                .assume_not_found_if_unsure(),
            "foo should not be present in inner",
        );

        assert!(
            outer
                .is_present(ctx, foo_key)
                .await
                .expect("is_present on outer should work")
                .assume_not_found_if_unsure(),
            "foo should be present in outer",
        );

        assert_eq!(
            outer
                .get(ctx, foo_key)
                .await
                .expect("get to outer should work")
                .expect("value should be present")
                .into_raw_bytes(),
            Bytes::from("foobar"),
        );
    }

    #[mononoke::fbinit_test]
    async fn test_persist(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        borrowed!(ctx);

        let inner = Memblob::default();
        let outer = MemWritesBlobstore::new(inner.clone());

        let key = "key";
        let value = BlobstoreBytes::from_bytes("value");

        outer.put(ctx, key.to_owned(), value.clone()).await?;

        assert!(inner.get(ctx, key).await?.is_none());

        outer.persist(ctx).await?;

        assert_eq!(inner.get(ctx, key).await?, Some(value.into()));

        Ok(())
    }

    /// A blobstore wrapper that prevents writes until a flag is set.
    #[derive(Clone, Debug)]
    pub struct GatedBlobstore<T> {
        inner: T,
        allow: watch::Receiver<bool>,
    }

    impl<T: Blobstore + Clone> GatedBlobstore<T> {
        pub fn new(blobstore: T, allow: watch::Receiver<bool>) -> Self {
            Self {
                inner: blobstore,
                allow,
            }
        }
    }
    impl<T: std::fmt::Display> std::fmt::Display for GatedBlobstore<T> {
        fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            write!(f, "GatedBlobstore<{}>", self.inner)
        }
    }

    #[async_trait]
    impl<T: Blobstore + Clone> Blobstore for GatedBlobstore<T> {
        async fn get<'a>(
            &'a self,
            ctx: &'a CoreContext,
            key: &'a str,
        ) -> Result<Option<BlobstoreGetData>> {
            self.inner.get(ctx, key).await
        }

        async fn unlink<'a>(&'a self, _ctx: &'a CoreContext, _key: &'a str) -> Result<()> {
            unimplemented!("GatedBlobstore does not support unlink")
        }

        async fn put_explicit<'a>(
            &'a self,
            ctx: &'a CoreContext,
            key: String,
            value: BlobstoreBytes,
            put_behaviour: PutBehaviour,
        ) -> Result<OverwriteStatus> {
            let mut allow = self.allow.clone();
            while !*allow.borrow() {
                // Wait until we are allowed to continue.
                allow.changed().await?;
            }
            self.inner
                .put_explicit(ctx, key, value, put_behaviour)
                .await
        }

        async fn put_with_status<'a>(
            &'a self,
            ctx: &'a CoreContext,
            key: String,
            value: BlobstoreBytes,
        ) -> Result<OverwriteStatus> {
            let mut allow = self.allow.clone();
            while !*allow.borrow() {
                // Wait until we are allowed to continue.
                allow.changed().await?;
            }
            self.inner.put_with_status(ctx, key, value).await
        }
    }

    #[mononoke::fbinit_test]
    async fn test_persist_concurrency(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        borrowed!(ctx);

        let inner = Memblob::new(PutBehaviour::Overwrite);
        let (allow_tx, allow_rx) = watch::channel(false);
        let delay = Arc::new(GatedBlobstore::new(inner.clone(), allow_rx));
        let outer = MemWritesBlobstore::new(delay);

        let key = "key";
        let value = BlobstoreBytes::from_bytes("value");

        outer.put(ctx, key.to_owned(), value.clone()).await?;
        assert!(inner.get(ctx, key).await?.is_none());

        let persist = mononoke::spawn_task({
            cloned!(ctx, outer);
            async move { outer.persist(&ctx).await }
        });

        // Wait until a write is in flight (there will be more than 1
        // receiver, as each write clones the receiver)
        while allow_tx.receiver_count() <= 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        assert_eq!(inner.get(ctx, key).await?, None);
        assert_eq!(outer.get(ctx, key).await?, Some(value.clone().into()));

        let key2 = "key2";
        let value2 = BlobstoreBytes::from_bytes("value2");

        outer.put(ctx, key.to_owned(), value2.clone()).await?;
        outer.put(ctx, key2.to_owned(), value2.clone()).await?;

        assert_eq!(inner.get(ctx, key).await?, None);
        assert_eq!(inner.get(ctx, key2).await?, None);
        assert_eq!(outer.get(ctx, key).await?, Some(value2.clone().into()));
        assert_eq!(outer.get(ctx, key2).await?, Some(value2.clone().into()));

        allow_tx.send(true)?;
        persist.await??;

        assert_eq!(inner.get(ctx, key).await?, Some(value.into()));
        assert_eq!(inner.get(ctx, key2).await?, None);
        assert_eq!(outer.get(ctx, key).await?, Some(value2.clone().into()));
        assert_eq!(outer.get(ctx, key2).await?, Some(value2.clone().into()));

        outer.persist(ctx).await?;
        assert_eq!(inner.get(ctx, key).await?, Some(value2.clone().into()));
        assert_eq!(inner.get(ctx, key2).await?, Some(value2.into()));

        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn test_remove_by_prefix_basic(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        borrowed!(ctx);

        let inner = Memblob::default();
        let outer = MemWritesBlobstore::new(inner.clone());

        outer
            .put(ctx, "aaa/1".to_owned(), BlobstoreBytes::from_bytes("v1"))
            .await?;
        outer
            .put(ctx, "aaa/2".to_owned(), BlobstoreBytes::from_bytes("v2"))
            .await?;
        outer
            .put(ctx, "bbb/1".to_owned(), BlobstoreBytes::from_bytes("v3"))
            .await?;

        let removed = outer
            .get_cache()
            .with(|cache| cache.remove_by_prefix("aaa/"));
        assert_eq!(removed, 2);

        assert!(outer.get(ctx, "aaa/1").await?.is_none());
        assert!(outer.get(ctx, "aaa/2").await?.is_none());
        assert_eq!(
            outer
                .get(ctx, "bbb/1")
                .await?
                .expect("bbb/1 should still be present")
                .into_raw_bytes(),
            Bytes::from("v3"),
        );

        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn test_remove_by_prefix_no_match(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        borrowed!(ctx);

        let inner = Memblob::default();
        let outer = MemWritesBlobstore::new(inner.clone());

        outer
            .put(ctx, "aaa/1".to_owned(), BlobstoreBytes::from_bytes("v1"))
            .await?;
        outer
            .put(ctx, "bbb/1".to_owned(), BlobstoreBytes::from_bytes("v2"))
            .await?;

        let removed = outer
            .get_cache()
            .with(|cache| cache.remove_by_prefix("zzz/"));
        assert_eq!(removed, 0);

        assert!(outer.get(ctx, "aaa/1").await?.is_some());
        assert!(outer.get(ctx, "bbb/1").await?.is_some());

        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn test_remove_by_prefix_then_persist(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        borrowed!(ctx);

        let inner = Memblob::default();
        let outer = MemWritesBlobstore::new(inner.clone());

        outer
            .put(ctx, "aaa/1".to_owned(), BlobstoreBytes::from_bytes("v1"))
            .await?;
        outer
            .put(ctx, "aaa/2".to_owned(), BlobstoreBytes::from_bytes("v2"))
            .await?;
        outer
            .put(ctx, "bbb/1".to_owned(), BlobstoreBytes::from_bytes("v3"))
            .await?;

        outer
            .get_cache()
            .with(|cache| cache.remove_by_prefix("aaa/"));
        outer.persist(ctx).await?;

        // Only bbb/1 should have been persisted to inner
        assert!(inner.get(ctx, "aaa/1").await?.is_none());
        assert!(inner.get(ctx, "aaa/2").await?.is_none());
        assert_eq!(
            inner
                .get(ctx, "bbb/1")
                .await?
                .expect("bbb/1 should be in inner")
                .into_raw_bytes(),
            Bytes::from("v3"),
        );

        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn test_remove_by_prefix_during_flush(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        borrowed!(ctx);

        let inner = Memblob::new(PutBehaviour::Overwrite);
        let (allow_tx, allow_rx) = watch::channel(false);
        let delay = Arc::new(GatedBlobstore::new(inner.clone(), allow_rx));
        let outer = MemWritesBlobstore::new(delay);

        // Put entries with two prefixes
        outer
            .put(ctx, "aaa/1".to_owned(), BlobstoreBytes::from_bytes("v1"))
            .await?;
        outer
            .put(ctx, "bbb/1".to_owned(), BlobstoreBytes::from_bytes("v2"))
            .await?;

        // Start a persist that will block on the gate
        let persist = mononoke::spawn_task({
            cloned!(ctx, outer);
            async move { outer.persist(&ctx).await }
        });

        // Wait until writes are in-flight (receiver count > 1 means a put
        // has cloned the receiver and is waiting on the gate)
        while allow_tx.receiver_count() <= 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        // Add new entries while flush is in progress
        outer
            .put(ctx, "aaa/2".to_owned(), BlobstoreBytes::from_bytes("v3"))
            .await?;
        outer
            .put(ctx, "bbb/2".to_owned(), BlobstoreBytes::from_bytes("v4"))
            .await?;

        // Remove "aaa/" entries from the live buffer — this should NOT
        // affect the flushing entries (aaa/1, bbb/1)
        let removed = outer
            .get_cache()
            .with(|cache| cache.remove_by_prefix("aaa/"));
        assert_eq!(removed, 1, "only aaa/2 is in the live buffer");

        // Let the flush complete
        allow_tx.send(true)?;
        persist.await??;

        // Flushing entries should have landed in inner (including aaa/1)
        assert_eq!(
            inner.get(ctx, "aaa/1").await?,
            Some(BlobstoreBytes::from_bytes("v1").into()),
        );
        assert_eq!(
            inner.get(ctx, "bbb/1").await?,
            Some(BlobstoreBytes::from_bytes("v2").into()),
        );

        // aaa/2 was removed from live, so it shouldn't be in inner yet
        assert!(inner.get(ctx, "aaa/2").await?.is_none());
        // bbb/2 is still in the live buffer
        assert!(outer.get(ctx, "bbb/2").await?.is_some());

        // Persist again — only bbb/2 should land (aaa/2 was removed)
        outer.persist(ctx).await?;
        assert!(inner.get(ctx, "aaa/2").await?.is_none());
        assert_eq!(
            inner.get(ctx, "bbb/2").await?,
            Some(BlobstoreBytes::from_bytes("v4").into()),
        );

        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn test_keyed_put_overwriting(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        borrowed!(ctx);

        let inner = memblob::KeyedMemblob::new(Memblob::new(PutBehaviour::IfAbsent));
        inner
            .put(ctx, "key".to_owned(), BlobstoreBytes::from_bytes("damaged"))
            .await?;
        let outer = MemWritesKeyedBlobstore::new(inner.clone());

        outer
            .put_overwriting(ctx, "key".to_owned(), BlobstoreBytes::from_bytes("right"))
            .await?;

        assert_eq!(
            inner
                .get(ctx, "key")
                .await?
                .expect("key should be in inner")
                .into_raw_bytes(),
            Bytes::from("right"),
            "the stored value is replaced at once, without a persist"
        );
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn test_flush_with(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        borrowed!(ctx);

        let inner = memblob::KeyedMemblob::new(Memblob::default());
        let outer = MemWritesKeyedBlobstore::new(inner.clone());
        let value = BlobstoreBytes::from_bytes("value");
        outer.put(ctx, "key".to_owned(), value.clone()).await?;

        let mut flushed = HashMap::new();
        let (buffer, expected) = (&outer, &value);
        outer
            .flush_with(|items| {
                flushed = (*items).clone();
                async move {
                    assert_eq!(
                        buffer.get(ctx, "key").await?.map(BlobstoreBytes::from),
                        Some(expected.clone()),
                        "the entry stays readable while it is flushed"
                    );
                    Ok(())
                }
            })
            .await?;

        assert_eq!(
            flushed,
            HashMap::from([("key".to_owned(), value)]),
            "the flush receives the buffered entry"
        );
        assert!(
            outer.get(ctx, "key").await?.is_none(),
            "the flushed entry is discarded from the buffer"
        );
        assert!(
            inner.get(ctx, "key").await?.is_none(),
            "only the flush stores the entry"
        );
        Ok(())
    }
}
