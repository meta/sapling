/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::sync::Arc;
#[cfg(test)]
use std::sync::atomic::AtomicUsize;
#[cfg(test)]
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::Error;
use anyhow::Result;
use async_trait::async_trait;
use chrono::TimeDelta;
use chrono::Utc;
use rusoto_core::Region;
use rusoto_credential::AwsCredentials;
use rusoto_credential::CredentialsError;
use rusoto_credential::ProvideAwsCredentials;
use rusoto_sts::WebIdentityProvider;
use tokio::sync::Mutex;
use tokio::sync::RwLock;
use tokio::sync::Semaphore;
use tokio::time::Instant;
use tokio::time::timeout;
use tracing::warn;

use crate::S3ClientBackend;
use crate::S3ClientWrapper;
use crate::s3client::get_s3_client;

#[cfg(test)]
mod tests;

/// Cached credentials are refreshed once they are this close to expiring.
const CREDENTIALS_REFRESH_MARGIN: TimeDelta = TimeDelta::minutes(5);
/// Cached credentials are no longer used once they are this close to expiring.
const CREDENTIALS_EXPIRY_MARGIN: TimeDelta = TimeDelta::seconds(30);
/// After a failed refresh, the inner provider is not called again for this long.
const RETRY_AFTER_FAILURE: Duration = Duration::from_secs(1);
/// 10 s still allows for three TCP SYN retransmits (at 1, 3 and 7 s) on the
/// new connection `WebIdentityProvider` opens for each call, while a stalled
/// call cannot hold the refresh lock for long: about 25 attempts still fit in
/// the refresh margin before cached credentials expire.
const INNER_CALL_TIMEOUT: Duration = Duration::from_secs(10);
/// Refresh failures are logged at most this often while they keep failing.
/// There is no counter: on AWS, new fb303 counters only reach ODS once the
/// Prometheus-to-ODS adapter maps them.
const FAILURE_WARNING_INTERVAL: Duration = Duration::from_secs(60);

/// Calls `inner` at most once at a time.
///
/// `WebIdentityProvider` calls STS on every `credentials()` call, and the S3
/// client asks for credentials on every request. rusoto 0.48's
/// `AutoRefreshingProvider` is not used because it keeps the first error
/// forever.
///
/// While the cached credentials are still usable, only the caller that starts
/// a refresh waits for it, for at most `INNER_CALL_TIMEOUT`. Other callers get
/// the cached credentials straight away, and a failed refresh falls back to
/// them, so a slow or failing STS call delays at most one S3 request per
/// refresh attempt and fails none.
struct CachingCredentialsProvider<P> {
    inner: P,
    cached: RwLock<Option<AwsCredentials>>,
    /// Held while calling `inner`.
    last_failure: Mutex<Option<RefreshFailure>>,
    #[cfg(test)]
    failure_warnings: AtomicUsize,
}

struct RefreshFailure {
    at: Instant,
    warned_at: Instant,
    error: CredentialsError,
}

impl<P> CachingCredentialsProvider<P> {
    fn new(inner: P) -> Self {
        Self {
            inner,
            cached: RwLock::new(None),
            last_failure: Mutex::new(None),
            #[cfg(test)]
            failure_warnings: AtomicUsize::new(0),
        }
    }
}

fn expires_within(credentials: &AwsCredentials, margin: TimeDelta) -> bool {
    credentials
        .expires_at()
        .is_some_and(|expires_at| expires_at - margin <= Utc::now())
}

#[async_trait]
impl<P: ProvideAwsCredentials + Send + Sync> ProvideAwsCredentials
    for CachingCredentialsProvider<P>
{
    async fn credentials(&self) -> Result<AwsCredentials, CredentialsError> {
        let cached = self.cached.read().await.clone();
        let usable = match cached {
            Some(credentials) if !expires_within(&credentials, CREDENTIALS_REFRESH_MARGIN) => {
                return Ok(credentials);
            }
            Some(credentials) if !expires_within(&credentials, CREDENTIALS_EXPIRY_MARGIN) => {
                Some(credentials)
            }
            _ => None,
        };

        let mut last_failure = match &usable {
            Some(credentials) => match self.last_failure.try_lock() {
                Ok(guard) => guard,
                // Another caller is refreshing.
                Err(_) => return Ok(credentials.clone()),
            },
            None => self.last_failure.lock().await,
        };

        // Another caller may have refreshed while this one waited for the lock.
        if let Some(credentials) = self.cached.read().await.as_ref()
            && !expires_within(credentials, CREDENTIALS_REFRESH_MARGIN)
        {
            return Ok(credentials.clone());
        }

        if let Some(failure) = last_failure.as_ref()
            && failure.at.elapsed() < RETRY_AFTER_FAILURE
        {
            return usable.ok_or_else(|| failure.error.clone());
        }

        let result = timeout(INNER_CALL_TIMEOUT, self.inner.credentials())
            .await
            .unwrap_or_else(|_| {
                Err(CredentialsError::new(format!(
                    "Timed out after {INNER_CALL_TIMEOUT:?} fetching credentials"
                )))
            });

        match result {
            Ok(credentials) => {
                *self.cached.write().await = Some(credentials.clone());
                *last_failure = None;
                Ok(credentials)
            }
            Err(error) => {
                let now = Instant::now();
                let warned_at = match last_failure.as_ref() {
                    Some(previous) if previous.warned_at.elapsed() < FAILURE_WARNING_INTERVAL => {
                        previous.warned_at
                    }
                    _ => {
                        let cached_credentials_expire_at = usable
                            .as_ref()
                            .and_then(|credentials| *credentials.expires_at());
                        #[cfg(test)]
                        self.failure_warnings.fetch_add(1, Ordering::Relaxed);
                        warn!(
                            ?cached_credentials_expire_at,
                            "Failed to refresh AWS credentials for S3: {error}"
                        );
                        now
                    }
                };
                let result = usable.ok_or_else(|| error.clone());
                *last_failure = Some(RefreshFailure {
                    at: now,
                    warned_at,
                    error,
                });
                result
            }
        }
    }
}

pub struct AwsS3ClientPool {
    client: Arc<S3ClientWrapper>,
}

impl S3ClientBackend for AwsS3ClientPool {
    fn get_client(&self) -> Arc<S3ClientWrapper> {
        Arc::clone(&self.client)
    }

    fn get_sharded_key(key: &str) -> String {
        key.to_string()
    }
}

impl AwsS3ClientPool {
    pub async fn new(
        region: Region,
        num_concurrent_operations: Option<usize>,
    ) -> Result<Arc<AwsS3ClientPool>, Error> {
        let semaphore =
            num_concurrent_operations.map(|operations| Arc::new(Semaphore::new(operations)));

        let provider = CachingCredentialsProvider::new(WebIdentityProvider::from_k8s_env());

        let client = Arc::new(get_s3_client(provider, region, semaphore.clone())?);

        Ok(Arc::new(Self { client }))
    }
}
