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
use std::sync::Mutex;
use std::sync::MutexGuard;

use fbthrift::BidiReply;
use fbthrift::ClientStreamElement;
use fbthrift::Framing;
use fbthrift::FramingDecoded;
use fbthrift::FramingEncodedFinal;
use fbthrift::SinkReply;
use fbthrift::Transport;
use futures::FutureExt;
use futures::future;
use futures::future::BoxFuture;
use futures::stream::BoxStream;

use crate::channel::NativeChannel;
use crate::error::ThriftError;
use crate::retry::RetryingChannel;

pub trait ChannelHealth {
    fn good(&self) -> bool;
}

impl<I> ChannelHealth for NativeChannel<I> {
    fn good(&self) -> bool {
        NativeChannel::good(self)
    }
}

impl<T: ChannelHealth> ChannelHealth for RetryingChannel<T> {
    fn good(&self) -> bool {
        self.inner().good()
    }
}

type Factory<T> = Arc<dyn Fn() -> anyhow::Result<T> + Send + Sync + 'static>;

/// Builds a fresh channel when the one it holds has stopped being good, the way
/// C++'s `ReconnectingRequestChannel` does
/// (`thrift/lib/cpp2/async/ReconnectingRequestChannel.cpp`).
///
/// The check is lazy, as it is in C++: nothing watches the connection, and a
/// dead one is noticed by the next request that wants it. So a request in
/// flight when the peer goes away still fails; only the one after it is
/// reconnected. Compose [`RetryingChannel`] on the outside to turn that
/// failure into a second attempt over the new connection, which is how C++
/// stacks the same two decorators.
///
/// C++'s second flavor of this channel queues requests while an asynchronous
/// connect is outstanding, up to 1024 of them. There is nothing to queue here:
/// [`crate::NativeChannelBuilder::build_channel`] returns before it dials,
/// because these connect on their first request, so the new channel is ready
/// to take requests the moment it is built.
///
/// Clones share the channel they wrap, as clones of a [`NativeChannel`] do, so
/// a reconnect one of them makes is used by all of them.
///
/// [`NativeChannel`]: crate::NativeChannel
pub struct ReconnectingChannel<T> {
    factory: Factory<T>,
    current: Arc<Mutex<Arc<T>>>,
}

impl<T> ReconnectingChannel<T> {
    #[expect(clippy::missing_errors_doc, reason = "generic builder errors")]
    pub fn new(
        factory: impl Fn() -> anyhow::Result<T> + Send + Sync + 'static,
    ) -> anyhow::Result<Self> {
        let current = Arc::new(Mutex::new(Arc::new(factory()?)));
        Ok(ReconnectingChannel {
            factory: Arc::new(factory),
            current,
        })
    }

    fn lock(&self) -> anyhow::Result<MutexGuard<'_, Arc<T>>> {
        self.current.lock().map_err(|_| {
            ThriftError::other(anyhow::anyhow!("the reconnecting channel is poisoned")).into()
        })
    }
}

impl<T: ChannelHealth> ReconnectingChannel<T> {
    fn current(&self) -> anyhow::Result<Arc<T>> {
        let held = Arc::clone(&*self.lock()?);
        if held.good() {
            return Ok(held);
        }

        // Build the new channel outside the lock.
        let fresh = Arc::new((self.factory)()?);
        let mut current = self.lock()?;

        // Check if another request has already replaced the bad channel.
        if !current.good() {
            *current = fresh;
        }
        Ok(Arc::clone(&current))
    }
}

impl<T> Clone for ReconnectingChannel<T> {
    fn clone(&self) -> Self {
        ReconnectingChannel {
            factory: Arc::clone(&self.factory),
            current: Arc::clone(&self.current),
        }
    }
}

impl<T: Framing> Framing for ReconnectingChannel<T> {
    type EncBuf = T::EncBuf;
    type DecBuf = T::DecBuf;

    fn enc_with_capacity(capacity: usize) -> Self::EncBuf {
        T::enc_with_capacity(capacity)
    }
}

impl<T> Transport for ReconnectingChannel<T>
where
    T: Transport + ChannelHealth,
{
    type RpcOptions = T::RpcOptions;

    fn call(
        &self,
        service_name: &'static CStr,
        fn_name: &'static CStr,
        request: FramingEncodedFinal<T>,
        rpc_options: Self::RpcOptions,
    ) -> BoxFuture<'static, anyhow::Result<FramingDecoded<T>>> {
        match self.current() {
            Ok(channel) => channel.call(service_name, fn_name, request, rpc_options),
            Err(error) => future::err(error).boxed(),
        }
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
        match self.current() {
            Ok(channel) => channel.call_stream(service_name, fn_name, request, rpc_options),
            Err(error) => future::err(error).boxed(),
        }
    }

    fn call_sink(
        &self,
        service_name: &'static CStr,
        fn_name: &'static CStr,
        request: FramingEncodedFinal<T>,
        rpc_options: Self::RpcOptions,
    ) -> BoxFuture<'static, anyhow::Result<SinkReply<Self>>> {
        match self.current() {
            Ok(channel) => channel
                .call_sink(service_name, fn_name, request, rpc_options)
                .map(|reply| {
                    reply.map(|reply| SinkReply {
                        initial_response: reply.initial_response,
                        sink_processor: reply.sink_processor,
                    })
                })
                .boxed(),
            Err(error) => future::err(error).boxed(),
        }
    }

    fn call_bidirectional(
        &self,
        service_name: &'static CStr,
        fn_name: &'static CStr,
        request: FramingEncodedFinal<T>,
        rpc_options: Self::RpcOptions,
    ) -> BoxFuture<'static, anyhow::Result<BidiReply<Self>>> {
        match self.current() {
            Ok(channel) => channel
                .call_bidirectional(service_name, fn_name, request, rpc_options)
                .map(|reply| {
                    reply.map(|reply| BidiReply {
                        initial_response: reply.initial_response,
                        stream: reply.stream,
                        sink_processor: reply.sink_processor,
                    })
                })
                .boxed(),
            Err(error) => future::err(error).boxed(),
        }
    }

    /// Refused rather than forwarded. An interaction's id is unique to the
    /// connection that created it, so a reconnect would leave its requests
    /// addressed to a peer that never saw the create. Create the interaction on
    /// the inner channel instead, and accept that it dies with its connection,
    /// which is what it does in C++ too.
    fn create_interaction(&self, _name: &'static CStr) -> Result<Self, anyhow::Error> {
        Err(ThriftError::other(anyhow::anyhow!(
            "an interaction cannot outlive a reconnect; create it on the channel \
             the factory built, not on the ReconnectingChannel"
        ))
        .into())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;

    use super::*;

    struct Channel {
        good: bool,
    }

    impl ChannelHealth for Channel {
        fn good(&self) -> bool {
            self.good
        }
    }

    #[test]
    fn a_clone_takes_the_channel_its_sibling_rebuilt() {
        let builds = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&builds);
        let channel = ReconnectingChannel::new(move || {
            let nth = counted.fetch_add(1, Ordering::SeqCst);
            Ok(Channel { good: nth > 0 })
        })
        .expect("the first channel is built eagerly");

        let clone = channel.clone();
        let rebuilt = channel.current().expect("the dead channel is replaced");
        let seen = clone.current().expect("nothing is owed the second time");

        assert_eq!(
            builds.load(Ordering::SeqCst),
            2,
            "one build at construction and one rebuild, not one rebuild per handle"
        );
        assert!(
            Arc::ptr_eq(&rebuilt, &seen),
            "a clone must reach the channel its sibling rebuilt"
        );
    }
}
