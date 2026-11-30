/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Backoff for repeated 401s from the legacy InternGraph poller.

use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

const INITIAL_DELAY: Duration = Duration::from_secs(10);
const MAX_DELAY: Duration = Duration::from_secs(5 * 60);

/// Decides how long to wait after InternGraph rejects a poll with a 401.
///
/// A 401 for a token that has already served a successful poll usually means
/// the token expired, so it is retried at once with a new token. A 401 for a
/// token obtained since the last successful poll will not be fixed by another
/// token (InternGraph also answers 401 when the request lacks a valid client
/// certificate), so those back off exponentially instead of minting a token
/// on every retry.
#[derive(Default)]
pub(crate) struct UnauthorizedBackoff {
    rejections: u32,
}

impl UnauthorizedBackoff {
    /// `None` retries at once; `Some(delay)` waits `delay` first.
    pub(crate) fn on_unauthorized(&mut self, token_is_fresh: bool) -> Option<Duration> {
        if !token_is_fresh {
            return None;
        }
        let delay = INITIAL_DELAY
            .saturating_mul(1 << self.rejections.min(16))
            .min(MAX_DELAY);
        self.rejections = self.rejections.saturating_add(1);
        Some(delay)
    }

    pub(crate) fn on_success(&mut self) {
        self.rejections = 0;
    }
}

/// Sleep for `delay`, returning early once `interrupt` is set so a
/// subscription restart is not held up by a long backoff.
pub(crate) async fn sleep_unless_interrupted(delay: Duration, interrupt: &AtomicBool) {
    let deadline = tokio::time::Instant::now() + delay;
    while !interrupt.load(Ordering::Relaxed) {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return;
        }
        tokio::time::sleep((deadline - now).min(Duration::from_secs(1))).await;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    #[test]
    fn a_stale_token_is_retried_at_once() {
        let mut backoff = UnauthorizedBackoff::default();
        assert_eq!(backoff.on_unauthorized(false), None);
        assert_eq!(
            backoff.on_unauthorized(true),
            Some(INITIAL_DELAY),
            "a stale-token 401 does not count as a rejection"
        );
    }

    #[test]
    fn fresh_token_rejections_back_off_exponentially_up_to_the_cap() {
        let mut backoff = UnauthorizedBackoff::default();
        let delays: Vec<u64> = (0..8)
            .map(|_| {
                backoff
                    .on_unauthorized(true)
                    .expect("a fresh-token 401 always waits")
                    .as_secs()
            })
            .collect();
        assert_eq!(delays, vec![10, 20, 40, 80, 160, 300, 300, 300]);
    }

    #[test]
    fn a_successful_poll_resets_the_backoff() {
        let mut backoff = UnauthorizedBackoff::default();
        backoff.on_unauthorized(true);
        backoff.on_unauthorized(true);
        backoff.on_success();
        assert_eq!(backoff.on_unauthorized(true), Some(INITIAL_DELAY));
    }

    #[tokio::test(start_paused = true)]
    async fn sleep_waits_for_the_full_delay() {
        let interrupt = AtomicBool::new(false);
        let start = tokio::time::Instant::now();
        sleep_unless_interrupted(Duration::from_secs(30), &interrupt).await;
        assert_eq!(start.elapsed(), Duration::from_secs(30));
    }

    #[tokio::test(start_paused = true)]
    async fn sleep_returns_early_when_interrupted() {
        let interrupt = Arc::new(AtomicBool::new(false));
        let start = tokio::time::Instant::now();
        let sleeper = tokio::spawn({
            let interrupt = interrupt.clone();
            async move { sleep_unless_interrupted(MAX_DELAY, &interrupt).await }
        });
        tokio::time::sleep(Duration::from_secs(3)).await;
        interrupt.store(true, Ordering::Relaxed);
        sleeper.await.expect("sleeper should not panic");
        assert!(
            start.elapsed() <= Duration::from_secs(4),
            "an interrupted backoff ends within a second, not after {MAX_DELAY:?}"
        );
    }
}
