/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::num::NonZeroUsize;
use std::time::Duration;

use anyhow::Result;
use blobstore::BlobExpiry;
use blobstore::BlobstoreIsPresent;
use blobstore::BlobstoreWithExpiry;
use context::CoreContext;
use futures::Stream;
use futures::TryStreamExt;
use tracing::warn;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ExpiryUpdateRetry {
    pub max_retries: usize,
    pub retry_interval: Duration,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ExpiryUpdateCounts {
    pub keys_updated: usize,
    pub keys_absent: usize,
}

enum ExpiryUpdateOutcome {
    Set,
    KeyMissing,
}

pub async fn set_expiry_of_keys<B>(
    ctx: &CoreContext,
    blobstore: &B,
    keys: impl Stream<Item = Result<String>>,
    expiry: BlobExpiry,
    concurrency: NonZeroUsize,
    retry_policy: ExpiryUpdateRetry,
) -> Result<ExpiryUpdateCounts>
where
    B: BlobstoreWithExpiry + ?Sized,
{
    keys.map_ok(|key| async move {
        set_expiry_for_single_key_with_retries(ctx, blobstore, &key, expiry, retry_policy).await
    })
    .try_buffer_unordered(concurrency.get())
    .try_fold(
        ExpiryUpdateCounts::default(),
        |mut counts, outcome| async move {
            match outcome {
                ExpiryUpdateOutcome::Set => counts.keys_updated += 1,
                ExpiryUpdateOutcome::KeyMissing => counts.keys_absent += 1,
            }
            Ok(counts)
        },
    )
    .await
}

async fn set_expiry_for_single_key_with_retries<B>(
    ctx: &CoreContext,
    blobstore: &B,
    key: &str,
    expiry: BlobExpiry,
    retry_policy: ExpiryUpdateRetry,
) -> Result<ExpiryUpdateOutcome>
where
    B: BlobstoreWithExpiry + ?Sized,
{
    let max_retries = retry_policy.max_retries;
    for retry in 1..=max_retries {
        match set_expiry_or_confirm_absent_for_single_key(ctx, blobstore, key, expiry).await {
            Ok(outcome) => return Ok(outcome),
            Err(err) => {
                warn!(
                    key,
                    "Expiry update failed, retry {retry} of {max_retries}: {err:#}"
                );
                tokio::time::sleep(retry_policy.retry_interval).await;
            }
        }
    }
    set_expiry_or_confirm_absent_for_single_key(ctx, blobstore, key, expiry).await
}

async fn set_expiry_or_confirm_absent_for_single_key<B>(
    ctx: &CoreContext,
    blobstore: &B,
    key: &str,
    expiry: BlobExpiry,
) -> Result<ExpiryUpdateOutcome>
where
    B: BlobstoreWithExpiry + ?Sized,
{
    let Err(err) = blobstore.set_expiry(ctx, key, expiry).await else {
        return Ok(ExpiryUpdateOutcome::Set);
    };
    let err = match blobstore.is_present(ctx, key).await {
        Ok(BlobstoreIsPresent::Absent) => {
            warn!(
                key,
                "Key was absent when updating its expiry, skipping it: {err:#}"
            );
            return Ok(ExpiryUpdateOutcome::KeyMissing);
        }
        Ok(_) => err,
        Err(is_present_err) => err.context(format!(
            "Checking whether the key is present also failed: {is_present_err:#}"
        )),
    };
    Err(err.context(format!("Setting expiry {expiry:?} of key {key}")))
}

#[cfg(test)]
mod test {
    use std::fmt;
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;

    use anyhow::anyhow;
    use async_trait::async_trait;
    use blobstore::Blobstore;
    use blobstore::BlobstoreBytes;
    use blobstore::BlobstoreGetData;
    use blobstore::OverwriteStatus;
    use blobstore::PutBehaviour;
    use fbinit::FacebookInit;
    use futures::stream;
    use memblob::Memblob;
    use mononoke_macros::mononoke;

    use super::*;

    const CONCURRENCY: NonZeroUsize = NonZeroUsize::new(2).expect("2 is non-zero");

    fn key_stream(keys: &[&str]) -> stream::Iter<std::vec::IntoIter<Result<String>>> {
        stream::iter(
            keys.iter()
                .map(|key| anyhow::Ok(key.to_string()))
                .collect::<Vec<_>>(),
        )
    }

    async fn memblob_with_keys(ctx: &CoreContext, keys: &[&str]) -> Result<Memblob> {
        let blobstore = Memblob::default();
        for key in keys {
            blobstore
                .put(
                    ctx,
                    key.to_string(),
                    BlobstoreBytes::from_bytes(key.to_string()),
                )
                .await?;
        }
        Ok(blobstore)
    }

    #[derive(Debug)]
    struct FlakyBlobstore {
        inner: Memblob,
        failures_left: AtomicUsize,
    }

    impl fmt::Display for FlakyBlobstore {
        fn fmt(&self, fmt: &mut fmt::Formatter) -> fmt::Result {
            write!(fmt, "FlakyBlobstore<{}>", self.inner)
        }
    }

    #[async_trait]
    impl Blobstore for FlakyBlobstore {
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

        async fn unlink<'a>(&'a self, ctx: &'a CoreContext, key: &'a str) -> Result<()> {
            Blobstore::unlink(&self.inner, ctx, key).await
        }
    }

    #[async_trait]
    impl BlobstoreWithExpiry for FlakyBlobstore {
        async fn put_with_expiry<'a>(
            &'a self,
            ctx: &'a CoreContext,
            key: String,
            value: BlobstoreBytes,
            put_behaviour: Option<PutBehaviour>,
            expiry: BlobExpiry,
        ) -> Result<OverwriteStatus> {
            self.inner
                .put_with_expiry(ctx, key, value, put_behaviour, expiry)
                .await
        }

        async fn set_expiry<'a>(
            &'a self,
            ctx: &'a CoreContext,
            key: &'a str,
            expiry: BlobExpiry,
        ) -> Result<()> {
            if self
                .failures_left
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                    left.checked_sub(1)
                })
                .is_ok()
            {
                return Err(anyhow!("Injected expiry update failure for {key}"));
            }
            self.inner.set_expiry(ctx, key, expiry).await
        }
    }

    async fn flaky_blobstore_with_key(
        ctx: &CoreContext,
        key: &str,
        failures: usize,
    ) -> Result<FlakyBlobstore> {
        Ok(FlakyBlobstore {
            inner: memblob_with_keys(ctx, &[key]).await?,
            failures_left: AtomicUsize::new(failures),
        })
    }

    fn retries(max_retries: usize) -> ExpiryUpdateRetry {
        ExpiryUpdateRetry {
            max_retries,
            retry_interval: Duration::ZERO,
        }
    }

    #[mononoke::fbinit_test]
    async fn sets_expiry_of_every_key_test(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let keys = ["a", "b", "c"];
        let blobstore = memblob_with_keys(&ctx, &keys).await?;
        let expiry = BlobExpiry::AtUnixSeconds(1_900_000_000);

        let counts = set_expiry_of_keys(
            &ctx,
            &blobstore,
            key_stream(&keys),
            expiry,
            CONCURRENCY,
            ExpiryUpdateRetry::default(),
        )
        .await?;

        assert_eq!(
            counts,
            ExpiryUpdateCounts {
                keys_updated: 3,
                keys_absent: 0,
            }
        );
        for key in keys {
            assert_eq!(blobstore.expiry(key), Some(expiry), "Expiry of key {key}");
        }
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn counts_absent_keys_test(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let blobstore = memblob_with_keys(&ctx, &["present"]).await?;

        let counts = set_expiry_of_keys(
            &ctx,
            &blobstore,
            key_stream(&["present", "absent"]),
            BlobExpiry::Never,
            CONCURRENCY,
            ExpiryUpdateRetry::default(),
        )
        .await?;

        assert_eq!(
            counts,
            ExpiryUpdateCounts {
                keys_updated: 1,
                keys_absent: 1,
            }
        );
        assert_eq!(blobstore.expiry("present"), Some(BlobExpiry::Never));
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn propagates_key_stream_error_test(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let blobstore = memblob_with_keys(&ctx, &["a"]).await?;
        let keys = stream::iter(vec![
            anyhow::Ok("a".to_string()),
            Err(anyhow::anyhow!("Listing failed")),
        ]);

        let result = set_expiry_of_keys(
            &ctx,
            &blobstore,
            keys,
            BlobExpiry::Never,
            CONCURRENCY,
            ExpiryUpdateRetry::default(),
        )
        .await;

        let err = result.expect_err("A failed key listing should fail the expiry update");
        assert!(
            format!("{err:#}").contains("Listing failed"),
            "The error should keep the listing failure, got {err:#}"
        );
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn retries_failed_expiry_update_test(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let blobstore = flaky_blobstore_with_key(&ctx, "a", 2).await?;

        let counts = set_expiry_of_keys(
            &ctx,
            &blobstore,
            key_stream(&["a"]),
            BlobExpiry::Never,
            CONCURRENCY,
            retries(2),
        )
        .await?;

        assert_eq!(
            counts,
            ExpiryUpdateCounts {
                keys_updated: 1,
                keys_absent: 0,
            },
            "Two retries should outlast two failed attempts"
        );
        assert_eq!(blobstore.inner.expiry("a"), Some(BlobExpiry::Never));
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn fails_when_retries_run_out_test(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let blobstore = flaky_blobstore_with_key(&ctx, "a", 2).await?;

        let result = set_expiry_of_keys(
            &ctx,
            &blobstore,
            key_stream(&["a"]),
            BlobExpiry::Never,
            CONCURRENCY,
            retries(1),
        )
        .await;

        let err = result.expect_err("One retry should not outlast two failed attempts");
        assert!(
            format!("{err:#}").contains("Injected expiry update failure for a"),
            "The error should keep the last expiry update failure, got {err:#}"
        );
        assert_eq!(blobstore.inner.expiry("a"), None);
        Ok(())
    }
}
