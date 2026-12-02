/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::sync::Arc;
use std::sync::Mutex;

use anyhow::Result;
use anyhow::bail;
use async_trait::async_trait;
use blobstore::Blobstore;
use blobstore::BlobstoreGetData;
use blobstore::BlobstoreIsPresent;
use blobstore::OverwriteStatus;
use blobstore::PutBehaviour;
use context::CoreContext;
use mononoke_types::BlobstoreBytes;

#[derive(Debug)]
pub struct TracingBlobstore<T> {
    inner: T,
    gets: Arc<Mutex<Vec<String>>>,
    failing: Arc<Mutex<Vec<String>>>,
    failing_puts: Arc<Mutex<Vec<String>>>,
    /// Failures of the first key that start once the second is read.
    failing_after: Arc<Mutex<Vec<(String, String)>>>,
}

impl<T: std::fmt::Display> std::fmt::Display for TracingBlobstore<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "TracingBlobstore<{}>", self.inner)
    }
}

impl<T> TracingBlobstore<T> {
    pub fn new(inner: T) -> Self {
        let gets = Arc::new(Mutex::new(vec![]));
        Self {
            inner,
            gets,
            failing: Default::default(),
            failing_puts: Default::default(),
            failing_after: Default::default(),
        }
    }
}

impl<T> TracingBlobstore<T> {
    pub fn tracing_gets(&self) -> Vec<String> {
        let mut gets = self.gets.lock().expect("poisoned lock");
        std::mem::take(&mut *gets)
    }

    /// Makes the next read of a key ending in `key` (the repo blobstore adds
    /// a prefix) fail with a storage error, not a missing blob. Each call
    /// fails one more read.
    pub fn fail_next_get(&self, key: String) {
        self.failing.lock().expect("poisoned lock").push(key);
    }

    /// Makes the next read of a key ending in `key` fail with a storage error
    /// once a key ending in `after` has been read.
    pub fn fail_next_get_after(&self, key: String, after: String) {
        self.failing_after
            .lock()
            .expect("poisoned lock")
            .push((key, after));
    }

    /// Makes the next write of a key ending in `key` fail with a storage
    /// error. Each call fails one more write.
    pub fn fail_next_put(&self, key: String) {
        self.failing_puts.lock().expect("poisoned lock").push(key);
    }

    fn arm_failures_after(&self, read: &str) {
        let armed: Vec<String> = {
            let mut failing_after = self.failing_after.lock().expect("poisoned lock");
            let (armed, waiting): (Vec<_>, Vec<_>) = std::mem::take(&mut *failing_after)
                .into_iter()
                .partition(|(_, after)| read.ends_with(after.as_str()));
            *failing_after = waiting;
            armed.into_iter().map(|(key, _)| key).collect()
        };
        self.failing.lock().expect("poisoned lock").extend(armed);
    }

    fn check_put(&self, key: &str) -> Result<()> {
        if let Some(suffix) = take_failure(&self.failing_puts, key) {
            bail!("writing {suffix} failed");
        }
        Ok(())
    }
}

/// Removes and returns the first of `failing` that `key` ends with.
fn take_failure(failing: &Mutex<Vec<String>>, key: &str) -> Option<String> {
    let mut failing = failing.lock().expect("poisoned lock");
    let index = failing.iter().position(|suffix| key.ends_with(suffix))?;
    Some(failing.remove(index))
}

#[async_trait]
impl<T: Blobstore> Blobstore for TracingBlobstore<T> {
    async fn get<'a>(
        &'a self,
        ctx: &'a CoreContext,
        key: &'a str,
    ) -> Result<Option<BlobstoreGetData>> {
        self.gets
            .lock()
            .expect("poisoned lock")
            .push(key.to_owned());
        if let Some(suffix) = take_failure(&self.failing, key) {
            bail!("reading {suffix} failed");
        }
        self.arm_failures_after(key);
        self.inner.get(ctx, key).await
    }

    async fn put_explicit<'a>(
        &'a self,
        ctx: &'a CoreContext,
        key: String,
        value: BlobstoreBytes,
        put_behaviour: PutBehaviour,
    ) -> Result<OverwriteStatus> {
        self.check_put(&key)?;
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
        self.check_put(&key)?;
        self.inner.put_with_status(ctx, key, value).await
    }

    async fn is_present<'a>(
        &'a self,
        ctx: &'a CoreContext,
        key: &'a str,
    ) -> Result<BlobstoreIsPresent> {
        self.inner.is_present(ctx, key).await
    }

    async fn unlink<'a>(&'a self, ctx: &'a CoreContext, key: &'a str) -> Result<()> {
        self.inner.unlink(ctx, key).await
    }
}
