/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::fmt;
use std::sync::Arc;

use anyhow::Result;
use anyhow::bail;
use async_trait::async_trait;
use blobstore::BlobExpiry;
use blobstore::Blobstore;
use blobstore::BlobstoreBytes;
use blobstore::BlobstoreEnumerableWithUnlink;
use blobstore::BlobstoreEnumerationData;
use blobstore::BlobstoreGetData;
use blobstore::BlobstoreIsPresent;
use blobstore::BlobstoreKeyParam;
use blobstore::BlobstoreKeySource;
use blobstore::BlobstoreWithExpiry;
use blobstore::OverwriteStatus;
use blobstore::PutBehaviour;
use context::CoreContext;

#[derive(Debug)]
pub(crate) struct WithoutExpiryBlobstore {
    inner: Arc<dyn BlobstoreEnumerableWithUnlink>,
}

impl WithoutExpiryBlobstore {
    pub(crate) fn new(inner: Arc<dyn BlobstoreEnumerableWithUnlink>) -> Self {
        Self { inner }
    }
}

impl fmt::Display for WithoutExpiryBlobstore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "WithoutExpiryBlobstore<{}>", self.inner)
    }
}

#[async_trait]
impl Blobstore for WithoutExpiryBlobstore {
    async fn get<'a>(
        &'a self,
        ctx: &'a CoreContext,
        key: &'a str,
    ) -> Result<Option<BlobstoreGetData>> {
        self.inner.get(ctx, key).await
    }

    async fn put_explicit<'a>(
        &'a self,
        ctx: &'a CoreContext,
        key: String,
        value: BlobstoreBytes,
        put_behaviour: PutBehaviour,
    ) -> Result<OverwriteStatus> {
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
        self.inner.put_with_status(ctx, key, value).await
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
        self.inner.is_present(ctx, key).await
    }

    async fn copy<'a>(
        &'a self,
        ctx: &'a CoreContext,
        old_key: &'a str,
        new_key: String,
    ) -> Result<()> {
        self.inner.copy(ctx, old_key, new_key).await
    }

    async fn unlink<'a>(&'a self, ctx: &'a CoreContext, key: &'a str) -> Result<()> {
        self.inner.unlink(ctx, key).await
    }
}

#[async_trait]
impl BlobstoreKeySource for WithoutExpiryBlobstore {
    async fn enumerate<'a>(
        &'a self,
        ctx: &'a CoreContext,
        range: &'a BlobstoreKeyParam,
    ) -> Result<BlobstoreEnumerationData> {
        self.inner.enumerate(ctx, range).await
    }
}

#[async_trait]
impl BlobstoreWithExpiry for WithoutExpiryBlobstore {
    async fn put_with_expiry<'a>(
        &'a self,
        _ctx: &'a CoreContext,
        key: String,
        _value: BlobstoreBytes,
        _put_behaviour: Option<PutBehaviour>,
        _expiry: BlobExpiry,
    ) -> Result<OverwriteStatus> {
        bail!("{self} does not support blob expiry, so it cannot put {key} with an expiry")
    }

    async fn set_expiry<'a>(
        &'a self,
        _ctx: &'a CoreContext,
        key: &'a str,
        _expiry: BlobExpiry,
    ) -> Result<()> {
        bail!("{self} does not support blob expiry, so it cannot set the expiry of {key}")
    }
}

#[cfg(test)]
mod test {
    use blobstore::BlobstoreGetData;
    use fbinit::FacebookInit;
    use memblob::Memblob;
    use mononoke_macros::mononoke;

    use super::*;

    #[mononoke::fbinit_test]
    async fn without_expiry_delegates_and_refuses_expiry_ops_test(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let memblob = Memblob::default();
        let store = WithoutExpiryBlobstore::new(Arc::new(memblob.clone()));
        let value = BlobstoreBytes::from_bytes("value");

        store.put(&ctx, "plain".to_string(), value.clone()).await?;
        assert_eq!(
            store
                .get(&ctx, "plain")
                .await?
                .map(BlobstoreGetData::into_bytes),
            Some(value.clone()),
            "A plain put should reach the inner blobstore"
        );

        let put = store
            .put_with_expiry(
                &ctx,
                "expiring".to_string(),
                value,
                None,
                BlobExpiry::AtUnixSeconds(100),
            )
            .await;
        assert!(put.is_err(), "A put with an expiry should be refused");
        assert!(
            memblob.get(&ctx, "expiring").await?.is_none(),
            "A refused put should not reach the inner blobstore"
        );
        assert!(
            store
                .set_expiry(&ctx, "plain", BlobExpiry::Never)
                .await
                .is_err(),
            "An expiry update should be refused"
        );
        Ok(())
    }
}
