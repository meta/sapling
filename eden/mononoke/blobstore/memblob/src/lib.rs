/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use std::sync::Mutex;

use anyhow::Context;
use anyhow::Result;
use anyhow::format_err;
use async_trait::async_trait;
use blobstore::BlobExpiry;
use blobstore::Blobstore;
use blobstore::BlobstoreBytes;
use blobstore::BlobstoreEnumerationData;
use blobstore::BlobstoreGetData;
use blobstore::BlobstoreIsPresent;
use blobstore::BlobstoreKeyParam;
use blobstore::BlobstoreKeySource;
use blobstore::BlobstoreWithExpiry;
use blobstore::DEFAULT_PUT_BEHAVIOUR;
use blobstore::KeyedBlobstore;
use blobstore::OverwriteStatus;
use blobstore::PutBehaviour;
use context::CoreContext;
use futures::future::BoxFuture;
use futures::future::FutureExt;

// Implements hardlink-style links
#[derive(Default, Debug)]
struct MemState {
    next_id: usize,
    data: HashMap<usize, BlobstoreBytes>,
    links: BTreeMap<String, usize>,
    expiries: HashMap<String, BlobExpiry>,
}

impl MemState {
    fn put(
        &mut self,
        key: String,
        value: BlobstoreBytes,
        put_behaviour: PutBehaviour,
    ) -> OverwriteStatus {
        match put_behaviour {
            PutBehaviour::Overwrite => {
                let id = self.next_id;
                self.data.insert(id, value);
                self.links.insert(key, id);
                self.next_id += 1;
                OverwriteStatus::NotChecked
            }
            PutBehaviour::IfAbsent | PutBehaviour::OverwriteAndLog => {
                if self.links.contains_key(&key) {
                    if put_behaviour.should_overwrite() {
                        self.put(key, value, PutBehaviour::Overwrite);
                        OverwriteStatus::Overwrote
                    } else {
                        OverwriteStatus::Prevented
                    }
                } else {
                    self.put(key, value, PutBehaviour::Overwrite);
                    OverwriteStatus::New
                }
            }
        }
    }

    fn put_with_expiry(
        &mut self,
        key: String,
        value: BlobstoreBytes,
        put_behaviour: PutBehaviour,
        expiry: Option<BlobExpiry>,
    ) -> OverwriteStatus {
        let status = self.put(key.clone(), value, put_behaviour);
        if status != OverwriteStatus::Prevented {
            match expiry {
                Some(expiry) => {
                    self.expiries.insert(key, expiry);
                }
                None => {
                    self.expiries.remove(&key);
                }
            }
        }
        status
    }

    fn set_expiry(&mut self, key: &str, expiry: BlobExpiry) -> Result<()> {
        if !self.links.contains_key(key) {
            return Err(format_err!("Unknown key {key} to Memblob::set_expiry()"));
        }
        self.expiries.insert(key.to_string(), expiry);
        Ok(())
    }

    fn link(&mut self, existing_key: &str, link_key: String) -> Result<()> {
        if let Some(existing_id) = self.links.get(existing_key) {
            let existing_id = *existing_id;
            self.expiries.remove(&link_key);
            self.links.insert(link_key, existing_id);
            return Ok(());
        }
        panic!("Unknown existing_key {} {:?}", existing_key, self.links)
    }

    fn get(&self, key: &str) -> Option<&BlobstoreBytes> {
        if let Some(id) = self.links.get(key) {
            self.data.get(id)
        } else {
            None
        }
    }

    fn unlink(&mut self, key: &str) -> Option<()> {
        self.expiries.remove(key);
        self.links.remove(key).map(|_| ())
    }
}

/// In-memory "blob store"
///
/// Pure in-memory implementation for testing.
#[derive(Clone)]
pub struct Memblob {
    state: Arc<Mutex<MemState>>,
    put_behaviour: PutBehaviour,
}

impl std::fmt::Display for Memblob {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "Memblob")
    }
}

impl Memblob {
    pub fn new(put_behaviour: PutBehaviour) -> Self {
        Self {
            state: Arc::new(Mutex::new(MemState::default())),
            put_behaviour,
        }
    }

    pub fn unlink(&self, key: String) -> BoxFuture<'static, Result<Option<()>>> {
        let state = self.state.clone();

        async move {
            let mut inner = state.lock().expect("lock poison");
            Ok(inner.unlink(&key))
        }
        .boxed()
    }

    pub fn expiry(&self, key: &str) -> Option<BlobExpiry> {
        self.state
            .lock()
            .expect("lock poison")
            .expiries
            .get(key)
            .copied()
    }
}

impl Default for Memblob {
    fn default() -> Self {
        Self::new(DEFAULT_PUT_BEHAVIOUR)
    }
}

#[async_trait]
impl Blobstore for Memblob {
    async fn get<'a>(
        &'a self,
        _ctx: &'a CoreContext,
        key: &'a str,
    ) -> Result<Option<BlobstoreGetData>> {
        let state = self.state.clone();

        let inner = state.lock().expect("lock poison");
        Ok(inner.get(key).map(|bytes| bytes.clone().into()))
    }

    async fn put_explicit<'a>(
        &'a self,
        _ctx: &'a CoreContext,
        key: String,
        value: BlobstoreBytes,
        put_behaviour: PutBehaviour,
    ) -> Result<OverwriteStatus> {
        let state = self.state.clone();

        let mut inner = state.lock().expect("lock poison");
        Ok(inner.put_with_expiry(key, value, put_behaviour, None))
    }

    async fn put_with_status<'a>(
        &'a self,
        ctx: &'a CoreContext,
        key: String,
        value: BlobstoreBytes,
    ) -> Result<OverwriteStatus> {
        self.put_explicit(ctx, key, value, self.put_behaviour).await
    }

    async fn copy<'a>(
        &'a self,
        _ctx: &'a CoreContext,
        old_key: &'a str,
        new_key: String,
    ) -> Result<()> {
        let state = self.state.clone();

        let mut inner = state.lock().expect("lock poison");
        inner.link(old_key, new_key)
    }

    async fn unlink<'a>(&'a self, _ctx: &'a CoreContext, key: &'a str) -> Result<()> {
        let state = self.state.clone();
        let mut inner = state.lock().expect("lock poison");
        if inner.unlink(key).is_some() {
            Ok(())
        } else {
            Err(format_err!("Unknown key {key} to Memblob::unlink()"))
        }
    }
}

#[async_trait]
impl BlobstoreWithExpiry for Memblob {
    async fn put_with_expiry<'a>(
        &'a self,
        _ctx: &'a CoreContext,
        key: String,
        value: BlobstoreBytes,
        put_behaviour: Option<PutBehaviour>,
        expiry: BlobExpiry,
    ) -> Result<OverwriteStatus> {
        let mut inner = self.state.lock().expect("lock poison");
        Ok(inner.put_with_expiry(
            key,
            value,
            put_behaviour.unwrap_or(self.put_behaviour),
            Some(expiry),
        ))
    }

    async fn set_expiry<'a>(
        &'a self,
        _ctx: &'a CoreContext,
        key: &'a str,
        expiry: BlobExpiry,
    ) -> Result<()> {
        let mut inner = self.state.lock().expect("lock poison");
        inner.set_expiry(key, expiry)
    }
}

#[async_trait]
impl BlobstoreKeySource for Memblob {
    async fn enumerate<'a>(
        &'a self,
        _ctx: &'a CoreContext,
        range: &'a BlobstoreKeyParam,
    ) -> Result<BlobstoreEnumerationData> {
        match range {
            BlobstoreKeyParam::Start(range) => {
                let state = self.state.lock().expect("lock poison");
                Ok(BlobstoreEnumerationData {
                    keys: state.links.range(range).map(|(k, _)| k.clone()).collect(),
                    next_token: None,
                })
            }
            BlobstoreKeyParam::Continuation(_) => {
                Err(format_err!("Continuation not supported for memblob"))
            }
        }
    }
}

impl fmt::Debug for Memblob {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Memblob")
            .field("state", &self.state.lock().expect("lock poisoned"))
            .finish()
    }
}

// Keyed memblob, used in tests only, which wraps a Memblob
#[derive(Clone)]
pub struct KeyedMemblob {
    inner: Memblob,
}

impl std::fmt::Display for KeyedMemblob {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "KeyedMemblob")
    }
}

impl KeyedMemblob {
    pub fn new(inner: Memblob) -> Self {
        Self { inner }
    }

    /// Access the inner Memblob for enumeration purposes
    pub fn as_inner(&self) -> &Memblob {
        &self.inner
    }
}

impl Default for KeyedMemblob {
    fn default() -> Self {
        Self::new(Memblob::default())
    }
}

#[async_trait]
impl KeyedBlobstore for KeyedMemblob {
    async fn get<'a>(
        &'a self,
        ctx: &'a CoreContext,
        key: &'a str,
    ) -> Result<Option<BlobstoreGetData>> {
        self.inner.get(ctx, key).await
    }

    async fn put<'a>(
        &'a self,
        ctx: &'a CoreContext,
        key: String,
        value: BlobstoreBytes,
    ) -> Result<()> {
        self.inner.put(ctx, key, value).await
    }

    async fn is_present<'a>(
        &'a self,
        ctx: &'a CoreContext,
        key: &'a str,
    ) -> Result<BlobstoreIsPresent> {
        Ok(if self.inner.get(ctx, key).await?.is_some() {
            BlobstoreIsPresent::Present
        } else {
            BlobstoreIsPresent::Absent
        })
    }

    async fn copy<'a>(
        &'a self,
        ctx: &'a CoreContext,
        old_key: &'a str,
        new_key: String,
    ) -> Result<()> {
        let value = self
            .inner
            .get(ctx, old_key)
            .await?
            .with_context(|| format!("key {old_key} not present"))?;
        Ok(self.inner.put(ctx, new_key, value.into_bytes()).await?)
    }

    async fn unlink<'a>(&'a self, _ctx: &'a CoreContext, key: &'a str) -> Result<()> {
        self.inner.unlink(key.to_string()).await?;
        Ok(())
    }

    async fn put_overwriting<'a>(
        &'a self,
        ctx: &'a CoreContext,
        key: String,
        value: BlobstoreBytes,
    ) -> Result<()> {
        self.inner
            .put_explicit(ctx, key, value, PutBehaviour::OverwriteAndLog)
            .await?;
        Ok(())
    }
}

impl fmt::Debug for KeyedMemblob {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Memblob")
            .field("state", &self.inner.state.lock().expect("lock poisoned"))
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use fbinit::FacebookInit;
    use mononoke_macros::mononoke;

    use super::*;

    fn value(data: &'static str) -> BlobstoreBytes {
        BlobstoreBytes::from_bytes(data)
    }

    #[mononoke::fbinit_test]
    async fn memblob_put_with_expiry_records_expiry(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let blobstore = Memblob::default();

        blobstore
            .put_with_expiry(
                &ctx,
                "k".to_string(),
                value("v"),
                None,
                BlobExpiry::AtUnixSeconds(100),
            )
            .await?;

        assert_eq!(blobstore.expiry("k"), Some(BlobExpiry::AtUnixSeconds(100)));
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn memblob_plain_overwrite_clears_expiry(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let blobstore = Memblob::default();

        blobstore
            .put_with_expiry(
                &ctx,
                "k".to_string(),
                value("v1"),
                None,
                BlobExpiry::AtUnixSeconds(100),
            )
            .await?;
        blobstore
            .put_explicit(&ctx, "k".to_string(), value("v2"), PutBehaviour::Overwrite)
            .await?;

        assert_eq!(blobstore.expiry("k"), None);
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn memblob_prevented_put_keeps_expiry(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let blobstore = Memblob::new(PutBehaviour::IfAbsent);

        blobstore
            .put_with_expiry(
                &ctx,
                "k".to_string(),
                value("v1"),
                None,
                BlobExpiry::AtUnixSeconds(100),
            )
            .await?;
        let status = blobstore
            .put_with_expiry(
                &ctx,
                "k".to_string(),
                value("v2"),
                None,
                BlobExpiry::AtUnixSeconds(200),
            )
            .await?;

        assert_eq!(status, OverwriteStatus::Prevented);
        assert_eq!(blobstore.expiry("k"), Some(BlobExpiry::AtUnixSeconds(100)));
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn memblob_set_expiry_unknown_key_errors(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let blobstore = Memblob::default();

        assert!(
            blobstore
                .set_expiry(&ctx, "missing", BlobExpiry::Never)
                .await
                .is_err()
        );
        assert_eq!(blobstore.expiry("missing"), None);
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn memblob_set_expiry_updates_existing_key(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let blobstore = Memblob::default();

        blobstore.put(&ctx, "k".to_string(), value("v")).await?;
        blobstore
            .set_expiry(&ctx, "k", BlobExpiry::AtUnixSeconds(300))
            .await?;

        assert_eq!(blobstore.expiry("k"), Some(BlobExpiry::AtUnixSeconds(300)));
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn memblob_unlink_clears_expiry(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let blobstore = Memblob::default();

        blobstore
            .put_with_expiry(
                &ctx,
                "k".to_string(),
                value("v"),
                None,
                BlobExpiry::AtUnixSeconds(100),
            )
            .await?;
        Blobstore::unlink(&blobstore, &ctx, "k").await?;

        assert_eq!(blobstore.expiry("k"), None);
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn memblob_copy_leaves_new_key_without_expiry(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let blobstore = Memblob::new(PutBehaviour::Overwrite);

        blobstore
            .put_with_expiry(
                &ctx,
                "dst".to_string(),
                value("old"),
                None,
                BlobExpiry::AtUnixSeconds(50),
            )
            .await?;
        blobstore
            .put_with_expiry(
                &ctx,
                "src".to_string(),
                value("new"),
                None,
                BlobExpiry::AtUnixSeconds(100),
            )
            .await?;
        blobstore.copy(&ctx, "src", "dst".to_string()).await?;

        assert_eq!(blobstore.expiry("dst"), None);
        assert_eq!(
            blobstore.expiry("src"),
            Some(BlobExpiry::AtUnixSeconds(100))
        );
        Ok(())
    }
}
