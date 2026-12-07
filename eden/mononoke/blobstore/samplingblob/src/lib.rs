/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use blobstore::BlobExpiry;
use blobstore::Blobstore;
use blobstore::BlobstoreEnumerationData;
use blobstore::BlobstoreGetData;
use blobstore::BlobstoreIsPresent;
use blobstore::BlobstoreKeyParam;
use blobstore::BlobstoreKeySource;
use blobstore::BlobstoreWithExpiry;
use blobstore::OverwriteStatus;
use blobstore::PutBehaviour;
use context::CoreContext;
use metaconfig_types::BlobstoreId;
use mononoke_types::BlobstoreBytes;

pub trait SamplingHandler: std::fmt::Debug + Send + Sync {
    fn sample_get(
        &self,
        ctx: &CoreContext,
        key: &str,
        value: Option<&BlobstoreGetData>,
    ) -> Result<()>;

    fn sample_put(&self, _ctx: &CoreContext, _key: &str, _value: &BlobstoreBytes) -> Result<()> {
        Ok(())
    }

    fn sample_is_present(
        &self,
        _ctx: &CoreContext,
        _key: &str,
        _value: &BlobstoreIsPresent,
    ) -> Result<()> {
        Ok(())
    }

    fn sample_unlink(&self, _ctx: &CoreContext, _key: &str) -> Result<()> {
        Ok(())
    }
}

/// A layer over an existing blobstore that allows sampling of blobs, e.g. for
/// corpus generation.
#[derive(Debug)]
pub struct SamplingBlobstore<T> {
    inner: T,
    handler: Arc<dyn SamplingHandler>,
}

impl<T: std::fmt::Display> std::fmt::Display for SamplingBlobstore<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "SamplingBlobstore<{}>", self.inner)
    }
}

impl<T> SamplingBlobstore<T> {
    pub fn new(inner: T, handler: Arc<dyn SamplingHandler>) -> Self {
        Self { inner, handler }
    }
}

#[async_trait]
impl<T: Blobstore> Blobstore for SamplingBlobstore<T> {
    #[inline]
    async fn get<'a>(
        &'a self,
        ctx: &'a CoreContext,
        key: &'a str,
    ) -> Result<Option<BlobstoreGetData>> {
        let opt_blob = self.inner.get(ctx, key).await?;
        self.handler.sample_get(ctx, key, opt_blob.as_ref())?;
        Ok(opt_blob)
    }

    #[inline]
    async fn put_explicit<'a>(
        &'a self,
        ctx: &'a CoreContext,
        key: String,
        value: BlobstoreBytes,
        put_behaviour: PutBehaviour,
    ) -> Result<OverwriteStatus> {
        let sample_res = self.handler.sample_put(ctx, &key, &value);
        let status = self
            .inner
            .put_explicit(ctx, key, value, put_behaviour)
            .await?;
        sample_res?;
        Ok(status)
    }

    #[inline]
    async fn put_with_status<'a>(
        &'a self,
        ctx: &'a CoreContext,
        key: String,
        value: BlobstoreBytes,
    ) -> Result<OverwriteStatus> {
        let sample_res = self.handler.sample_put(ctx, &key, &value);
        let status = self.inner.put_with_status(ctx, key, value).await?;
        sample_res?;
        Ok(status)
    }

    #[inline]
    async fn is_present<'a>(
        &'a self,
        ctx: &'a CoreContext,
        key: &'a str,
    ) -> Result<BlobstoreIsPresent> {
        let result = self.inner.is_present(ctx, key).await?;
        self.handler.sample_is_present(ctx, key, &result)?;

        Ok(result)
    }

    #[inline]
    async fn unlink<'a>(&'a self, ctx: &'a CoreContext, key: &'a str) -> Result<()> {
        self.inner.unlink(ctx, key).await?;
        self.handler.sample_unlink(ctx, key)?;

        Ok(())
    }
}

#[async_trait]
impl<T: BlobstoreKeySource> BlobstoreKeySource for SamplingBlobstore<T> {
    async fn enumerate<'a>(
        &'a self,
        ctx: &'a CoreContext,
        range: &'a BlobstoreKeyParam,
    ) -> Result<BlobstoreEnumerationData> {
        self.inner.enumerate(ctx, range).await
    }
}

#[async_trait]
impl<T: BlobstoreWithExpiry> BlobstoreWithExpiry for SamplingBlobstore<T> {
    async fn put_with_expiry<'a>(
        &'a self,
        ctx: &'a CoreContext,
        key: String,
        value: BlobstoreBytes,
        put_behaviour: Option<PutBehaviour>,
        expiry: BlobExpiry,
    ) -> Result<OverwriteStatus> {
        let sample_res = self.handler.sample_put(ctx, &key, &value);
        let status = self
            .inner
            .put_with_expiry(ctx, key, value, put_behaviour, expiry)
            .await?;
        sample_res?;
        Ok(status)
    }

    async fn set_expiry<'a>(
        &'a self,
        ctx: &'a CoreContext,
        key: &'a str,
        expiry: BlobExpiry,
    ) -> Result<()> {
        self.inner.set_expiry(ctx, key, expiry).await
    }
}

/// Used when you need the BlobstoreId (where there is one) in the sample
pub trait ComponentSamplingHandler: std::fmt::Debug + Send + Sync {
    fn sample_get(
        &self,
        ctx: &CoreContext,
        key: &str,
        value: Option<&BlobstoreGetData>,
        inner_id: Option<BlobstoreId>,
    ) -> Result<()>;

    fn sample_put(
        &self,
        _ctx: &CoreContext,
        _key: &str,
        _value: &BlobstoreBytes,
        _inner_id: Option<BlobstoreId>,
    ) -> Result<()> {
        Ok(())
    }

    fn sample_is_present(
        &self,
        _ctx: &CoreContext,
        _key: &str,
        _value: &BlobstoreIsPresent,
        _inner_id: Option<BlobstoreId>,
    ) -> Result<()> {
        Ok(())
    }

    fn sample_unlink(
        &self,
        _ctx: &CoreContext,
        _key: &str,
        _inner_id: Option<BlobstoreId>,
    ) -> Result<()> {
        Ok(())
    }
}

/// A lower level sampler that can provide BlobstoreId
#[derive(Debug)]
pub struct SamplingBlobstoreSamplingComponentBlobstore<T> {
    inner: T,
    inner_id: Option<BlobstoreId>,
    handler: Arc<dyn ComponentSamplingHandler>,
}

impl<T: std::fmt::Display> std::fmt::Display for SamplingBlobstoreSamplingComponentBlobstore<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "SamplingBlobstore<{}, {:?}>", self.inner, self.inner_id)
    }
}

impl<T> SamplingBlobstoreSamplingComponentBlobstore<T> {
    pub fn new(
        inner: T,
        inner_id: Option<BlobstoreId>,
        handler: Arc<dyn ComponentSamplingHandler>,
    ) -> Self {
        Self {
            inner,
            inner_id,
            handler,
        }
    }
}

#[async_trait]
impl<T: Blobstore> Blobstore for SamplingBlobstoreSamplingComponentBlobstore<T> {
    #[inline]
    async fn get<'a>(
        &'a self,
        ctx: &'a CoreContext,
        key: &'a str,
    ) -> Result<Option<BlobstoreGetData>> {
        let opt_blob = self.inner.get(ctx, key).await?;
        self.handler
            .sample_get(ctx, key, opt_blob.as_ref(), self.inner_id)?;
        Ok(opt_blob)
    }

    #[inline]
    async fn put_explicit<'a>(
        &'a self,
        ctx: &'a CoreContext,
        key: String,
        value: BlobstoreBytes,
        put_behaviour: PutBehaviour,
    ) -> Result<OverwriteStatus> {
        self.handler.sample_put(ctx, &key, &value, self.inner_id)?;
        self.inner
            .put_explicit(ctx, key, value, put_behaviour)
            .await
    }

    #[inline]
    async fn put_with_status<'a>(
        &'a self,
        ctx: &'a CoreContext,
        key: String,
        value: BlobstoreBytes,
    ) -> Result<OverwriteStatus> {
        self.handler.sample_put(ctx, &key, &value, self.inner_id)?;
        self.inner.put_with_status(ctx, key, value).await
    }

    #[inline]
    async fn is_present<'a>(
        &'a self,
        ctx: &'a CoreContext,
        key: &'a str,
    ) -> Result<BlobstoreIsPresent> {
        let result = self.inner.is_present(ctx, key).await?;
        self.handler
            .sample_is_present(ctx, key, &result, self.inner_id)?;

        Ok(result)
    }

    async fn unlink<'a>(&'a self, ctx: &'a CoreContext, key: &'a str) -> Result<()> {
        self.handler.sample_unlink(ctx, key, self.inner_id)?;
        self.inner.unlink(ctx, key).await
    }
}

#[cfg(test)]
mod test {
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;

    use borrowed::borrowed;
    use context::SamplingKey;
    use fbinit::FacebookInit;
    use memblob::Memblob;
    use mononoke_macros::mononoke;

    use super::*;

    #[derive(Debug)]
    struct TestSamplingHandler {
        sampled: AtomicBool,
        looking_for: SamplingKey,
    }
    impl TestSamplingHandler {
        fn check_sample(&self, ctx: &CoreContext) -> Result<()> {
            if let Some(sampling_key) = ctx.sampling_key() {
                if sampling_key == &self.looking_for {
                    self.sampled.store(true, Ordering::Relaxed);
                }
            }
            Ok(())
        }
    }

    impl SamplingHandler for TestSamplingHandler {
        fn sample_get(
            &self,
            ctx: &CoreContext,
            _key: &str,
            _value: Option<&BlobstoreGetData>,
        ) -> Result<()> {
            self.check_sample(ctx)
        }
        fn sample_put(&self, ctx: &CoreContext, _key: &str, _value: &BlobstoreBytes) -> Result<()> {
            self.check_sample(ctx)
        }
        fn sample_is_present(
            &self,
            ctx: &CoreContext,
            _key: &str,
            _value: &BlobstoreIsPresent,
        ) -> Result<()> {
            self.check_sample(ctx)
        }
    }

    #[mononoke::fbinit_test]
    async fn test_sample_called(fb: FacebookInit) {
        let ctx = CoreContext::test_mock(fb);
        borrowed!(ctx);
        let base = Memblob::default();
        let sample_this = SamplingKey::new();
        let handler = Arc::new(TestSamplingHandler {
            sampled: AtomicBool::new(false),
            looking_for: sample_this,
        });
        let wrapper =
            SamplingBlobstore::new(base.clone(), handler.clone() as Arc<dyn SamplingHandler>);
        let key = "foobar";

        let r = wrapper
            .put(
                ctx,
                key.to_owned(),
                BlobstoreBytes::from_bytes("test foobar"),
            )
            .await;
        assert!(r.is_ok());
        let was_sampled = handler.sampled.load(Ordering::Relaxed);
        assert!(!was_sampled);
        let ctx = ctx.clone_and_sample(sample_this);
        borrowed!(ctx);
        let base_present = base
            .is_present(ctx, key)
            .await
            .unwrap()
            .assume_not_found_if_unsure();
        assert!(base_present);
        let was_sampled = handler.sampled.load(Ordering::Relaxed);
        assert!(!was_sampled);
        let wrapper_present = wrapper
            .is_present(ctx, key)
            .await
            .unwrap()
            .assume_not_found_if_unsure();
        assert!(wrapper_present);
        let was_sampled = handler.sampled.load(Ordering::Relaxed);
        assert!(was_sampled);
    }

    #[mononoke::fbinit_test]
    async fn test_put_with_expiry_sampled_and_expiry_forwarded(fb: FacebookInit) -> Result<()> {
        let base = Memblob::default();
        let sample_this = SamplingKey::new();
        let handler = Arc::new(TestSamplingHandler {
            sampled: AtomicBool::new(false),
            looking_for: sample_this,
        });
        let wrapper =
            SamplingBlobstore::new(base.clone(), handler.clone() as Arc<dyn SamplingHandler>);
        let ctx = CoreContext::test_mock(fb).clone_and_sample(sample_this);
        borrowed!(ctx);

        wrapper
            .put_with_expiry(
                ctx,
                "k".to_string(),
                BlobstoreBytes::from_bytes("v"),
                None,
                BlobExpiry::AtUnixSeconds(100),
            )
            .await?;
        assert!(handler.sampled.load(Ordering::Relaxed));
        assert_eq!(base.expiry("k"), Some(BlobExpiry::AtUnixSeconds(100)));

        wrapper.set_expiry(ctx, "k", BlobExpiry::Never).await?;
        assert_eq!(base.expiry("k"), Some(BlobExpiry::Never));
        Ok(())
    }

    impl ComponentSamplingHandler for TestSamplingHandler {
        fn sample_get(
            &self,
            ctx: &CoreContext,
            _key: &str,
            _value: Option<&BlobstoreGetData>,
            _inner_id: Option<BlobstoreId>,
        ) -> Result<()> {
            self.check_sample(ctx)
        }
        fn sample_put(
            &self,
            ctx: &CoreContext,
            _key: &str,
            _value: &BlobstoreBytes,
            _inner_id: Option<BlobstoreId>,
        ) -> Result<()> {
            self.check_sample(ctx)
        }
        fn sample_is_present(
            &self,
            ctx: &CoreContext,
            _key: &str,
            _value: &BlobstoreIsPresent,
            _inner_id: Option<BlobstoreId>,
        ) -> Result<()> {
            self.check_sample(ctx)
        }
    }

    #[mononoke::fbinit_test]
    async fn test_component_sample_called(fb: FacebookInit) {
        let ctx = CoreContext::test_mock(fb);
        borrowed!(ctx);
        let base = Memblob::default();
        let sample_this = SamplingKey::new();
        let handler = Arc::new(TestSamplingHandler {
            sampled: AtomicBool::new(false),
            looking_for: sample_this,
        });
        let wrapper = SamplingBlobstoreSamplingComponentBlobstore::new(
            base.clone(),
            None,
            handler.clone() as Arc<dyn ComponentSamplingHandler>,
        );
        let key = "foobar";

        let r = wrapper
            .put(
                ctx,
                key.to_owned(),
                BlobstoreBytes::from_bytes("test foobar"),
            )
            .await;
        assert!(r.is_ok());
        let was_sampled = handler.sampled.load(Ordering::Relaxed);
        assert!(!was_sampled);
        let ctx = ctx.clone_and_sample(sample_this);
        borrowed!(ctx);
        let base_present = base
            .is_present(ctx, key)
            .await
            .unwrap()
            .assume_not_found_if_unsure();
        assert!(base_present);
        let was_sampled = handler.sampled.load(Ordering::Relaxed);
        assert!(!was_sampled);
        let wrapper_present = wrapper
            .is_present(ctx, key)
            .await
            .unwrap()
            .assume_not_found_if_unsure();
        assert!(wrapper_present);
        let was_sampled = handler.sampled.load(Ordering::Relaxed);
        assert!(was_sampled);
    }
}
