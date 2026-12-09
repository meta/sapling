/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::future::pending;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use mononoke_macros::mononoke;
use tokio::sync::Notify;
use tokio::task::yield_now;
use tracing::Event;
use tracing::Level;
use tracing::Metadata;
use tracing::Subscriber;
use tracing::span;

use super::*;

/// Counts calls. Calls whose index is in `failing_calls` fail, calls in
/// `hanging_calls` never return, and the others return credentials named
/// `key<index>` that expire `lifetime` from the time of the call. With a
/// `gate`, each call waits for it to be notified first.
struct FakeProvider {
    calls: AtomicUsize,
    lifetime: TimeDelta,
    failing_calls: Vec<usize>,
    hanging_calls: Vec<usize>,
    gate: Option<Arc<Notify>>,
}

impl FakeProvider {
    fn new(lifetime: TimeDelta) -> Self {
        Self {
            calls: AtomicUsize::new(0),
            lifetime,
            failing_calls: Vec::new(),
            hanging_calls: Vec::new(),
            gate: None,
        }
    }

    fn gated(self, gate: Arc<Notify>) -> Self {
        Self {
            gate: Some(gate),
            ..self
        }
    }

    fn failing_calls(self, calls: &[usize]) -> Self {
        Self {
            failing_calls: calls.to_vec(),
            ..self
        }
    }

    fn hanging_calls(self, calls: &[usize]) -> Self {
        Self {
            hanging_calls: calls.to_vec(),
            ..self
        }
    }
}

#[async_trait]
impl ProvideAwsCredentials for FakeProvider {
    async fn credentials(&self) -> Result<AwsCredentials, CredentialsError> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        if let Some(gate) = &self.gate {
            gate.notified().await;
        }
        if self.hanging_calls.contains(&call) {
            return pending().await;
        }
        if self.failing_calls.contains(&call) {
            return Err(CredentialsError::new("STS unavailable"));
        }
        Ok(AwsCredentials::new(
            format!("key{call}"),
            "secret",
            Some("token".to_string()),
            Some(Utc::now() + self.lifetime),
        ))
    }
}

fn inner_calls(provider: &CachingCredentialsProvider<FakeProvider>) -> usize {
    provider.inner.calls.load(Ordering::SeqCst)
}

/// Yields until `provider` has made `calls` calls to its inner provider.
async fn wait_for_inner_calls(
    provider: &CachingCredentialsProvider<FakeProvider>,
    calls: usize,
) -> Result<()> {
    timeout(Duration::from_secs(10), async {
        while inner_calls(provider) < calls {
            yield_now().await;
        }
    })
    .await?;
    Ok(())
}

/// Counts WARN events while it is the thread's default subscriber.
#[derive(Clone, Default)]
struct WarningCounter(Arc<AtomicUsize>);

impl WarningCounter {
    fn count(&self) -> usize {
        self.0.load(Ordering::SeqCst)
    }
}

impl Subscriber for WarningCounter {
    fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, _attributes: &span::Attributes<'_>) -> span::Id {
        span::Id::from_u64(1)
    }

    fn record(&self, _span: &span::Id, _values: &span::Record<'_>) {}

    fn record_follows_from(&self, _span: &span::Id, _follows: &span::Id) {}

    fn event(&self, event: &Event<'_>) {
        if *event.metadata().level() == Level::WARN {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn enter(&self, _span: &span::Id) {}

    fn exit(&self, _span: &span::Id) {}
}

#[mononoke::test]
async fn reuses_credentials_until_close_to_expiry() -> Result<()> {
    let provider = CachingCredentialsProvider::new(FakeProvider::new(TimeDelta::hours(1)));

    let first = provider.credentials().await?;
    let second = provider.credentials().await?;

    assert_eq!(first.aws_access_key_id(), "key0");
    assert_eq!(
        second.aws_access_key_id(),
        "key0",
        "second call should return the cached credentials"
    );
    assert_eq!(inner_calls(&provider), 1, "STS should be called once");
    Ok(())
}

#[mononoke::test]
async fn refreshes_credentials_close_to_expiry() -> Result<()> {
    // Expires in 2 minutes: inside the 5 minute refresh margin, outside the
    // 30 second expiry margin.
    let provider = CachingCredentialsProvider::new(FakeProvider::new(TimeDelta::minutes(2)));

    let first = provider.credentials().await?;
    let second = provider.credentials().await?;

    assert_eq!(first.aws_access_key_id(), "key0");
    assert_eq!(
        second.aws_access_key_id(),
        "key1",
        "credentials inside the refresh margin should be replaced"
    );
    assert_eq!(inner_calls(&provider), 2);
    Ok(())
}

#[mononoke::test]
async fn uses_cached_credentials_while_another_refresh_runs() -> Result<()> {
    let provider = Arc::new(CachingCredentialsProvider::new(
        FakeProvider::new(TimeDelta::minutes(2)).hanging_calls(&[1]),
    ));
    provider.credentials().await?;

    let refresh = mononoke::spawn_task({
        let provider = provider.clone();
        async move { provider.credentials().await }
    });
    // The spawned request is now inside the stalled STS call, holding the lock.
    wait_for_inner_calls(&provider, 2).await?;
    let credentials = timeout(Duration::from_secs(10), provider.credentials()).await??;

    assert_eq!(
        credentials.aws_access_key_id(),
        "key0",
        "usable cached credentials should be returned without waiting for the refresh"
    );
    assert_eq!(
        inner_calls(&provider),
        2,
        "only the request that started the refresh should call STS"
    );
    refresh.abort();
    Ok(())
}

#[mononoke::test]
async fn concurrent_requests_without_cached_credentials_share_one_fetch() -> Result<()> {
    let gate = Arc::new(Notify::new());
    let provider = Arc::new(CachingCredentialsProvider::new(
        FakeProvider::new(TimeDelta::hours(1)).gated(gate.clone()),
    ));

    let requests: Vec<_> = (0..10)
        .map(|_| {
            let provider = provider.clone();
            mononoke::spawn_task(async move { provider.credentials().await })
        })
        .collect();
    // One request is inside the STS call; let the others queue on the lock.
    wait_for_inner_calls(&provider, 1).await?;
    for _ in 0..requests.len() {
        yield_now().await;
    }
    gate.notify_one();

    for request in requests {
        let credentials = timeout(Duration::from_secs(10), request).await???;
        assert_eq!(credentials.aws_access_key_id(), "key0");
    }
    assert_eq!(
        inner_calls(&provider),
        1,
        "requests that waited for the lock should use the credentials it fetched"
    );
    Ok(())
}

#[mononoke::test]
async fn does_not_use_credentials_inside_expiry_margin() -> Result<()> {
    tokio::time::pause();
    // Expires in 20 seconds: inside the 30 second expiry margin.
    let provider = CachingCredentialsProvider::new(
        FakeProvider::new(TimeDelta::seconds(20)).failing_calls(&[1]),
    );
    provider.credentials().await?;

    let error = provider
        .credentials()
        .await
        .expect_err("credentials inside the expiry margin should not be returned");
    assert_eq!(
        error.message, "STS unavailable",
        "the failed refresh should surface its error"
    );

    let during_backoff = provider
        .credentials()
        .await
        .expect_err("no fallback to credentials inside the expiry margin");
    assert_eq!(during_backoff, error);
    assert_eq!(inner_calls(&provider), 2);
    Ok(())
}

#[mononoke::test]
async fn limits_failure_warnings_to_one_per_interval() -> Result<()> {
    tokio::time::pause();
    let warnings = WarningCounter::default();
    let _subscriber = tracing::subscriber::set_default(warnings.clone());
    let provider = CachingCredentialsProvider::new(
        FakeProvider::new(TimeDelta::hours(1)).failing_calls(&[0, 1, 2]),
    );

    assert!(provider.credentials().await.is_err());
    tokio::time::advance(RETRY_AFTER_FAILURE).await;
    assert!(provider.credentials().await.is_err());

    assert_eq!(inner_calls(&provider), 2);
    assert_eq!(
        warnings.count(),
        1,
        "a second failure within FAILURE_WARNING_INTERVAL should not warn again"
    );

    tokio::time::advance(FAILURE_WARNING_INTERVAL).await;
    assert!(provider.credentials().await.is_err());

    assert_eq!(inner_calls(&provider), 3);
    assert_eq!(
        warnings.count(),
        2,
        "a failure after FAILURE_WARNING_INTERVAL should warn again"
    );
    Ok(())
}

#[mononoke::test]
async fn falls_back_to_cached_credentials_when_refresh_fails() -> Result<()> {
    tokio::time::pause();
    let provider = CachingCredentialsProvider::new(
        FakeProvider::new(TimeDelta::minutes(2)).failing_calls(&[1]),
    );
    provider.credentials().await?;

    let after_failure = provider.credentials().await?;
    let during_backoff = provider.credentials().await?;

    assert_eq!(
        after_failure.aws_access_key_id(),
        "key0",
        "a failed refresh should fall back to the still usable cached credentials"
    );
    assert_eq!(during_backoff.aws_access_key_id(), "key0");
    assert_eq!(
        inner_calls(&provider),
        2,
        "no retry within RETRY_AFTER_FAILURE"
    );

    tokio::time::advance(RETRY_AFTER_FAILURE).await;
    let retried = provider.credentials().await?;

    assert_eq!(retried.aws_access_key_id(), "key2");
    assert_eq!(inner_calls(&provider), 3);
    Ok(())
}

#[mononoke::test]
async fn retries_after_failure_without_cached_credentials() -> Result<()> {
    tokio::time::pause();
    let provider =
        CachingCredentialsProvider::new(FakeProvider::new(TimeDelta::hours(1)).failing_calls(&[0]));

    assert!(
        provider.credentials().await.is_err(),
        "first STS call fails"
    );
    assert!(
        provider.credentials().await.is_err(),
        "the error is returned again within RETRY_AFTER_FAILURE"
    );
    assert_eq!(
        inner_calls(&provider),
        1,
        "no retry within RETRY_AFTER_FAILURE"
    );

    tokio::time::advance(RETRY_AFTER_FAILURE).await;
    let retried = provider.credentials().await?;
    let cached = provider.credentials().await?;

    assert_eq!(
        retried.aws_access_key_id(),
        "key1",
        "the error should not be kept past RETRY_AFTER_FAILURE"
    );
    assert_eq!(cached.aws_access_key_id(), "key1");
    assert_eq!(inner_calls(&provider), 2);
    Ok(())
}

#[mononoke::test]
async fn times_out_stalled_refresh_and_falls_back() -> Result<()> {
    // Paused time advances to the timeout as soon as the runtime is idle.
    tokio::time::pause();
    let provider = CachingCredentialsProvider::new(
        FakeProvider::new(TimeDelta::minutes(2)).hanging_calls(&[1]),
    );
    provider.credentials().await?;

    let start = Instant::now();
    let after_timeout = provider.credentials().await?;

    assert_eq!(
        after_timeout.aws_access_key_id(),
        "key0",
        "a timed out refresh should fall back to the still usable cached credentials"
    );
    assert!(
        start.elapsed() >= INNER_CALL_TIMEOUT,
        "the refresh should have waited for the timeout"
    );

    let during_backoff = provider.credentials().await?;
    assert_eq!(during_backoff.aws_access_key_id(), "key0");
    assert_eq!(
        inner_calls(&provider),
        2,
        "a timeout counts as a failure, so no retry within RETRY_AFTER_FAILURE"
    );

    tokio::time::advance(RETRY_AFTER_FAILURE).await;
    let retried = provider.credentials().await?;

    assert_eq!(retried.aws_access_key_id(), "key2");
    assert_eq!(inner_calls(&provider), 3);
    Ok(())
}

#[mononoke::test]
async fn times_out_stalled_fetch_without_cached_credentials() -> Result<()> {
    tokio::time::pause();
    let provider =
        CachingCredentialsProvider::new(FakeProvider::new(TimeDelta::hours(1)).hanging_calls(&[0]));

    let error = provider
        .credentials()
        .await
        .expect_err("a stalled STS call should time out");
    assert!(
        error.message.contains("Timed out"),
        "unexpected error: {error}"
    );

    let during_backoff = provider
        .credentials()
        .await
        .expect_err("the timeout is returned again within RETRY_AFTER_FAILURE");
    assert_eq!(during_backoff, error);
    assert_eq!(inner_calls(&provider), 1);

    tokio::time::advance(RETRY_AFTER_FAILURE).await;
    let retried = provider.credentials().await?;

    assert_eq!(retried.aws_access_key_id(), "key1");
    assert_eq!(inner_calls(&provider), 2);
    Ok(())
}
