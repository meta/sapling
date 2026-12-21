/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

use std::ffi::CStr;
use std::sync::Arc;

use fbthrift::BidiReply;
use fbthrift::ClientStreamElement;
use fbthrift::Framing;
use fbthrift::FramingDecoded;
use fbthrift::FramingEncodedFinal;
use fbthrift::SinkReply;
use fbthrift::Transport;
use futures::FutureExt;
use futures::future::BoxFuture;
use futures::stream::BoxStream;

use crate::error::Retry;
use crate::error::RetryableError;

/// Sends a request again when it comes back as a transport failure, up to a
/// fixed number of times, the way C++'s `RetryingRequestChannel` does
/// (`thrift/lib/cpp2/async/RetryingRequestChannel.cpp`).
///
/// There is no backoff, no jitter and no budget: an attempt that fails is
/// followed immediately by the next one. That is C++'s behavior, and a caller
/// wanting anything cleverer wants a different wrapper.
///
/// A stream, sink or interaction retries only its opening response, because
/// after that the peer has committed to a stream id and replaying the request
/// would open a second one. C++ draws the line in the same place, retrying
/// inside `onFirstResponseError` and calling `std::terminate()` from every
/// later callback.
pub struct RetryingChannel<T> {
    inner: Arc<T>,
    retries: u32,
}

impl<T> RetryingChannel<T> {
    /// `retries` is how many *extra* attempts a failed request gets, so zero
    /// sends once. It counts per request, not per channel.
    pub fn new(inner: T, retries: u32) -> Self {
        RetryingChannel {
            inner: Arc::new(inner),
            retries,
        }
    }

    pub(crate) fn inner(&self) -> &T {
        &self.inner
    }
}

impl<T> Clone for RetryingChannel<T> {
    fn clone(&self) -> Self {
        RetryingChannel {
            inner: Arc::clone(&self.inner),
            retries: self.retries,
        }
    }
}

async fn attempt<R>(
    retries: u32,
    mut send: impl FnMut() -> BoxFuture<'static, anyhow::Result<R>>,
) -> anyhow::Result<R> {
    let mut left = retries;
    loop {
        match send().await {
            Ok(value) => return Ok(value),
            Err(error) if left > 0 && error.retry() == Retry::Immediately => left -= 1,
            Err(error) => return Err(error),
        }
    }
}

impl<T: Framing> Framing for RetryingChannel<T> {
    type EncBuf = T::EncBuf;
    type DecBuf = T::DecBuf;

    fn enc_with_capacity(capacity: usize) -> Self::EncBuf {
        T::enc_with_capacity(capacity)
    }
}

impl<T> Transport for RetryingChannel<T>
where
    T: Transport,
    T::RpcOptions: Clone + Send + 'static,
    FramingEncodedFinal<T>: Clone + Send,
{
    type RpcOptions = T::RpcOptions;

    fn call(
        &self,
        service_name: &'static CStr,
        fn_name: &'static CStr,
        request: FramingEncodedFinal<T>,
        rpc_options: Self::RpcOptions,
    ) -> BoxFuture<'static, anyhow::Result<FramingDecoded<T>>> {
        let inner = Arc::clone(&self.inner);
        attempt(self.retries, move || {
            inner.call(service_name, fn_name, request.clone(), rpc_options.clone())
        })
        .boxed()
    }

    fn call_stream(
        &self,
        service_name: &'static CStr,
        fn_name: &'static CStr,
        request: FramingEncodedFinal<T>,
        rpc_options: Self::RpcOptions,
    ) -> BoxFuture<
        'static,
        anyhow::Result<(
            FramingDecoded<T>,
            BoxStream<'static, anyhow::Result<ClientStreamElement<FramingDecoded<T>>>>,
        )>,
    > {
        let inner = Arc::clone(&self.inner);
        attempt(self.retries, move || {
            inner.call_stream(service_name, fn_name, request.clone(), rpc_options.clone())
        })
        .boxed()
    }

    fn call_sink(
        &self,
        service_name: &'static CStr,
        fn_name: &'static CStr,
        request: FramingEncodedFinal<T>,
        rpc_options: Self::RpcOptions,
    ) -> BoxFuture<'static, anyhow::Result<SinkReply<Self>>> {
        let inner = Arc::clone(&self.inner);
        attempt(self.retries, move || {
            inner.call_sink(service_name, fn_name, request.clone(), rpc_options.clone())
        })
        .map(|reply| {
            reply.map(|reply| SinkReply {
                initial_response: reply.initial_response,
                sink_processor: reply.sink_processor,
            })
        })
        .boxed()
    }

    fn call_bidirectional(
        &self,
        service_name: &'static CStr,
        fn_name: &'static CStr,
        request: FramingEncodedFinal<T>,
        rpc_options: Self::RpcOptions,
    ) -> BoxFuture<'static, anyhow::Result<BidiReply<Self>>> {
        let inner = Arc::clone(&self.inner);
        attempt(self.retries, move || {
            inner.call_bidirectional(service_name, fn_name, request.clone(), rpc_options.clone())
        })
        .map(|reply| {
            reply.map(|reply| BidiReply {
                initial_response: reply.initial_response,
                stream: reply.stream,
                sink_processor: reply.sink_processor,
            })
        })
        .boxed()
    }

    fn create_interaction(&self, name: &'static CStr) -> Result<Self, anyhow::Error> {
        Ok(RetryingChannel::new(
            self.inner.create_interaction(name)?,
            self.retries,
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::sync::atomic::AtomicU32;
    use std::sync::atomic::Ordering;

    use bytes::Bytes;
    use bytes::BytesMut;
    use futures::future;

    use super::*;
    use crate::error::CloseCause;
    #[cfg(feature = "http")]
    use crate::error::Http2Code;
    #[cfg(feature = "http")]
    use crate::error::Http2Error;
    #[cfg(feature = "http")]
    use crate::error::Http2Initiator;
    use crate::error::ThriftError;
    use crate::error::ThriftErrorExt;
    use crate::error::TransportError;

    struct Flaky {
        attempts: Arc<AtomicU32>,
        failures: u32,
        error: fn() -> ThriftError,
    }

    impl Framing for Flaky {
        type EncBuf = BytesMut;
        type DecBuf = Cursor<Bytes>;

        fn enc_with_capacity(capacity: usize) -> BytesMut {
            BytesMut::with_capacity(capacity)
        }
    }

    impl Transport for Flaky {
        type RpcOptions = ();

        fn call(
            &self,
            _service_name: &'static CStr,
            _fn_name: &'static CStr,
            request: Bytes,
            _rpc_options: (),
        ) -> BoxFuture<'static, anyhow::Result<Cursor<Bytes>>> {
            let attempt = self.attempts.fetch_add(1, Ordering::SeqCst);
            if attempt < self.failures {
                future::err((self.error)().into()).boxed()
            } else {
                future::ok(Cursor::new(request)).boxed()
            }
        }
    }

    fn flaky(
        failures: u32,
        error: fn() -> ThriftError,
    ) -> (RetryingChannel<Flaky>, Arc<AtomicU32>) {
        let attempts = Arc::new(AtomicU32::new(0));
        let channel = RetryingChannel::new(
            Flaky {
                attempts: Arc::clone(&attempts),
                failures,
                error,
            },
            3,
        );
        (channel, attempts)
    }

    async fn call(channel: &RetryingChannel<Flaky>) -> anyhow::Result<Bytes> {
        channel
            .call(c"Svc", c"Svc.echo", Bytes::from_static(b"body"), ())
            .await
            .map(Cursor::into_inner)
    }

    fn closed() -> ThriftError {
        ThriftError::Transport(TransportError::Closed(CloseCause::PeerClosed))
    }

    #[tokio::test]
    async fn a_transport_failure_is_sent_again() {
        let (channel, attempts) = flaky(2, closed);
        assert_eq!(
            call(&channel).await.expect("the third attempt answers"),
            Bytes::from_static(b"body")
        );
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
    }

    #[cfg(feature = "http")]
    #[tokio::test]
    async fn a_failed_stream_is_sent_again() {
        let (channel, attempts) = flaky(1, || {
            ThriftError::Transport(TransportError::Http2(Http2Error::Reset {
                code: Http2Code::RefusedStream,
                by: Http2Initiator::Remote,
            }))
        });
        call(&channel).await.expect("the second attempt answers");
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }

    #[cfg(feature = "http")]
    #[tokio::test]
    async fn an_http_error_status_is_sent_again() {
        let (channel, attempts) = flaky(1, || {
            ThriftError::Transport(TransportError::HttpErrorStatus {
                status: 503,
                reason: "Service Unavailable",
            })
        });
        call(&channel).await.expect("the second attempt answers");
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn the_budget_is_per_request() {
        let (channel, attempts) = flaky(2, closed);
        call(&channel).await.expect("first request");
        attempts.store(0, Ordering::SeqCst);
        call(&channel).await.expect("second request");
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn a_spent_budget_reports_the_last_failure() {
        let (channel, attempts) = flaky(u32::MAX, closed);
        let error = call(&channel).await.expect_err("never answers");
        assert!(
            matches!(
                error.thrift_error(),
                Some(ThriftError::Transport(TransportError::Closed(
                    CloseCause::PeerClosed
                )))
            ),
            "got {error}"
        );
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            4,
            "one send and three retries"
        );
    }

    #[tokio::test]
    async fn an_error_the_server_meant_is_not_sent_again() {
        let (channel, attempts) = flaky(u32::MAX, || ThriftError::Server {
            code: nativeclient_wire::rocket::ErrorCode::REJECTED,
            message: "loadshedding".to_owned(),
        });
        call(&channel).await.expect_err("the server refused");
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_connect_timeout_is_not_sent_again() {
        let (channel, attempts) = flaky(u32::MAX, || {
            ThriftError::Transport(TransportError::ConnectTimeout {
                peer: "[::1]:1".to_owned(),
                after: std::time::Duration::from_millis(500),
            })
        });
        call(&channel).await.expect_err("the peer never answered");
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }
}
