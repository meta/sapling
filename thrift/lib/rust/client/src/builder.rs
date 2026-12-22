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

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::time::Duration;

use bon::bon;
use fbthrift::BinaryProtocol;
use fbthrift::ClientFactory;
use fbthrift::CompactProtocol;
use fbthrift::ProtocolID;
#[cfg(feature = "http")]
use http::uri::Authority;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;

use crate::channel::ChannelInner;
use crate::channel::NativeChannel;
use crate::channel::Observed;
use crate::channel::Peer;
use crate::compress::CompressionConfig;
use crate::error::ThriftError;
use crate::interface_kind::InterfaceKind;
use crate::io::Endpoint;
use crate::io::Io;
use crate::io::Remote;
use crate::native_channel_builder::Empty;
use crate::native_channel_builder::IsComplete;
use crate::native_channel_builder::IsSet;
use crate::native_channel_builder::IsUnset;
use crate::native_channel_builder::SetChannelPool;
#[cfg(feature = "compression")]
use crate::native_channel_builder::SetCompression;
use crate::native_channel_builder::SetConnTimeout;
use crate::native_channel_builder::SetMayBePlaintext;
use crate::native_channel_builder::SetRpcOptions;
use crate::native_channel_builder::SetSecurity;
use crate::native_channel_builder::SetTransport;
use crate::native_channel_builder::SetUnaryResponseLimit;
use crate::native_channel_builder::State;
use crate::rpc_options::RpcOptions;
use crate::rpc_options::RpcOptionsBuilder;
use crate::rpc_options::rpc_options_builder;
use crate::runtime;
use crate::runtime::Executor;
use crate::tls::HandshakeHandle;
use crate::tls::builder::Tls;
use crate::tls::builder::TlsBuilder;
use crate::tls::builder::tls_builder;
use crate::tls::identity::ChannelDefaults;
use crate::tls::identity::CoreDefaults;
use crate::transport::header;
use crate::transport::header::connection::Connection as HeaderConnection;
use crate::transport::header::connection::ConnectionConfig as HeaderConnectionConfig;
#[cfg(feature = "http")]
use crate::transport::http::connection::Connection as HttpConnection;
#[cfg(feature = "http")]
use crate::transport::http::connection::ConnectionConfig as HttpConnectionConfig;
#[cfg(feature = "http")]
use crate::transport::http::message::address as http_address;
#[cfg(feature = "http")]
use crate::transport::http::message::authority as http_authority;
use crate::transport::rocket::connection::Connection;
use crate::transport::rocket::connection::ConnectionConfig;
use crate::transport::rocket::frame;
use crate::transport::rocket::metadata;

/// Copied from C++ `PooledRequestChannel` / `IOThreadPoolExecutor`
const POOL_SIZE: usize = 10;
const CLIENT_AGENT: &str = "thrift/nativeclient";
const DEFAULT_TIMEOUT: Duration = Duration::from_millis(500);

/// What a channel speaks. HTTP names the `:authority` and `:path` every
/// request carries, so no channel speaks HTTP to nobody.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Transport {
    Header,
    #[default]
    Rocket,
    #[cfg(feature = "http")]
    Http {
        host: String,
        url: String,
    },
}

pub(crate) enum Target {
    Header,
    Rocket,
    #[cfg(feature = "http")]
    Http {
        authority: Authority,
        url: String,
    },
}

enum Dial {
    At(Endpoint),
    Handed(Box<dyn Io>),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WireProtocol {
    #[default]
    Compact,
    Binary,
}

impl WireProtocol {
    fn protocol_id(self) -> ProtocolID {
        match self {
            WireProtocol::Compact => ProtocolID::CompactProtocol,
            WireProtocol::Binary => ProtocolID::BinaryProtocol,
        }
    }
}

#[bon]
impl NativeChannel {
    #[builder(
        builder_type(
            name = ChannelBuilder,
            vis = "pub",
            doc {
                /// Builds a [`NativeChannel`]. Start with
                /// [`ChannelBuilder::from_sock_addr`],
                /// [`ChannelBuilder::from_path`], or
                /// [`ChannelBuilder::from_stream`], set each thing at most
                /// once, and finish with [`ChannelBuilder::build_channel`]
                /// or [`ChannelBuilder::build_client`]. Use the
                /// `_observing` forms to watch TLS handshakes
                /// for peer identities.
            }
        ),
        start_fn(name = builder, vis = ""),
        finish_fn(name = build_unchecked, vis = ""),
        state_mod(name = native_channel_builder, vis = "pub"),
    )]
    #[expect(
        clippy::needless_pass_by_value,
        reason = "each parameter is the value its setter takes"
    )]
    #[cfg_attr(
        feature = "wasm",
        expect(
            clippy::arc_with_non_send_sync,
            reason = "the event loop is one thread"
        )
    )]
    fn build<D: ChannelDefaults>(
        #[builder(start_fn)] dial: Dial,
        #[builder(field)] persistent_headers: BTreeMap<String, String>,
        #[builder(finish_fn)] observed: Option<HandshakeHandle<D::Identity>>,
        /// How long dialing may take, TLS handshake included. Zero means no
        /// limit, as it does in C++.
        #[builder(default = DEFAULT_TIMEOUT)]
        conn_timeout: Duration,
        /// How long a request waits for its response, unless its
        /// [`RpcOptions`](crate::RpcOptions) say otherwise. Zero means no limit.
        #[builder(default = DEFAULT_TIMEOUT)]
        recv_timeout: Duration,
        #[builder(setters(vis = "", name = unary_response_limit_built))]
        unary_response_limit: Option<NonZeroUsize>,
        #[builder(default = true)] channel_pool: bool,
        #[builder(default)] transport: Transport,
        #[builder(default)] interface_kind: InterfaceKind,
        #[builder(default)] protocol: WireProtocol,
        #[builder(default)] executor: Executor,
        /// TLS or plaintext connection options.
        #[builder(default, setters(vis = "", name = security_built))]
        security: Security<D::Identity>,
        /// Whether a [`Transport::Header`] channel offers `upgradeToRocket`
        /// before settling on `THeader`, which is what C++ does: asked for a header
        /// channel, `HeaderClientChannel::newChannel` hands back a
        /// `RocketUpgradeChannel` (`HeaderClientChannel.cpp:119-131`).
        ///
        /// On by default, because a current C++ server refuses a raw header
        /// connection (see `Cpp2Connection.cpp:40,704-712`), so a channel that
        /// doesn't offer the upgrade fails.
        #[builder(default = true)]
        rocket_upgrade: bool,
        #[builder(setters(vis = "", name = compression_built))] compression: Option<
            CompressionConfig,
        >,
        #[builder(default, setters(vis = "", name = rpc_options_built))] rpc_options: RpcOptions,
        #[builder(default, setters(vis = ""))] _may_be_plaintext: (),
    ) -> Result<NativeChannel<D::Identity>, ThriftError> {
        let conn_timeout = nonzero(conn_timeout);
        let target = match &transport {
            Transport::Header => Target::Header,
            Transport::Rocket => Target::Rocket,
            #[cfg(feature = "http")]
            Transport::Http { host, url } => Target::Http {
                authority: http_authority(host)?,
                url: url.clone(),
            },
        };
        let remote = match (dial, security) {
            (Dial::At(endpoint), Security::Tls(tls)) => Remote::Tls(Arc::new(
                tls.config::<D>(&transport, &target, &endpoint, observed)?,
            )),
            (Dial::At(endpoint), Security::Plaintext) => Remote::Plaintext(endpoint),
            (Dial::Handed(stream), _) => Remote::Handed(Arc::new(Mutex::new(Some(stream)))),
        };

        let hostname = runtime::hostname();
        let pool_size = if channel_pool { POOL_SIZE } else { 1 };
        let handles = executor.handles(pool_size)?;

        let setup = metadata::make_setup_metadata(interface_kind, CLIENT_AGENT, hostname.clone());
        let rocket = Arc::new(ConnectionConfig {
            remote: remote.clone(),
            connect_timeout: conn_timeout,
            setup_payload: metadata::encode_setup_payload(&setup, false),
            metadata_mime: frame::METADATA_MIME_COMPACT,
            metadata_binary: false,
            unary_response_limit: unary_response_limit.map(NonZeroUsize::get),
        });

        let peer = match target {
            Target::Header => {
                let config = Arc::new(HeaderConnectionConfig {
                    remote,
                    connect_timeout: conn_timeout,
                    client_metadata: header::metadata::encode_client_metadata(
                        CLIENT_AGENT,
                        hostname,
                    ),
                    rocket_upgrade,
                    rocket,
                });
                Peer::Header(
                    handles
                        .iter()
                        .map(|handle| HeaderConnection::spawn(handle, Arc::clone(&config)))
                        .collect(),
                )
            }
            #[cfg(feature = "http")]
            Target::Http { authority, url } => {
                let uri = http_address(&authority, &url, matches!(remote, Remote::Tls(_)))?;
                let config = Arc::new(HttpConnectionConfig {
                    remote,
                    connect_timeout: conn_timeout,
                    agent: CLIENT_AGENT.to_owned(),
                    uri,
                });
                Peer::Http(
                    handles
                        .iter()
                        .map(|handle| HttpConnection::spawn(handle, Arc::clone(&config)))
                        .collect(),
                )
            }
            Target::Rocket => Peer::Rocket(
                handles
                    .iter()
                    .map(|handle| Connection::spawn(handle, Arc::clone(&rocket)))
                    .collect(),
            ),
        };

        Ok(NativeChannel::new(ChannelInner {
            peer,
            cursor: AtomicUsize::new(0),
            protocol: protocol.protocol_id(),
            metadata_binary: false,
            recv_timeout: nonzero(recv_timeout),
            persistent_headers,
            compression,
            defaults: rpc_options,
            interaction: None,
        }))
    }
}

/// TLS or plaintext security options chosen at runtime. Use
/// [`NativeChannelBuilder::plaintext`] or [`NativeChannelBuilder::tls`] to pick
/// at compile time.
#[derive(Clone, Debug)]
pub enum Security<I = Infallible> {
    Plaintext,
    Tls(Tls<I>),
}

impl<I> Default for Security<I> {
    fn default() -> Self {
        Security::Tls(Tls::default())
    }
}

pub type NativeChannelBuilder<S = Empty> = ChannelBuilder<CoreDefaults, S>;

impl<D: ChannelDefaults> ChannelBuilder<D> {
    pub fn from_sock_addr(address: SocketAddr) -> Self {
        NativeChannel::builder(Dial::At(Endpoint::Inet(address)))
    }

    pub fn from_path(path: impl AsRef<Path>) -> Self {
        NativeChannel::builder(Dial::At(Endpoint::Unix(path.as_ref().to_path_buf())))
    }

    /// Communicate over a `stream` supplied by the caller. This is treated
    /// as a black box. Set up the `stream` the way you want, e.g. TLS.
    pub fn from_stream(
        #[cfg(not(feature = "wasm"))] stream: impl AsyncRead + AsyncWrite + Send + Unpin + 'static,
        #[cfg(feature = "wasm")] stream: impl AsyncRead + AsyncWrite + Unpin + 'static,
    ) -> ChannelBuilder<D, SetConnTimeout<SetChannelPool<SetMayBePlaintext<SetSecurity>>>> {
        NativeChannel::builder(Dial::Handed(Box::new(stream)))
            .plaintext()
            .channel_pool(false)
            .conn_timeout(Duration::ZERO)
    }
}

impl<D: ChannelDefaults, S: State> ChannelBuilder<D, S> {
    /// Speak plaintext rather than the default TLS.
    pub fn plaintext(self) -> ChannelBuilder<D, SetMayBePlaintext<SetSecurity<S>>>
    where
        S::Security: IsUnset,
        S::MayBePlaintext: IsUnset,
    {
        self.security(Security::Plaintext)
    }

    /// TLS or plaintext, chosen at runtime. Either may come of it, so the
    /// channel can't be built by [`ChannelBuilder::build_channel_observing`].
    pub fn security(
        self,
        security: Security<D::Identity>,
    ) -> ChannelBuilder<D, SetMayBePlaintext<SetSecurity<S>>>
    where
        S::Security: IsUnset,
        S::MayBePlaintext: IsUnset,
    {
        self.security_built(security).may_be_plaintext(())
    }

    /// TLS options from your own [`TlsBuilder`] as `tls` instead of the defaults.
    pub fn tls<O>(self, tls: TlsBuilder<D::Identity, O>) -> ChannelBuilder<D, SetSecurity<S>>
    where
        S::Security: IsUnset,
        O: tls_builder::IsComplete,
        D::Ca: CaNamed<O>,
    {
        self.security_built(Security::Tls(tls.build()))
    }

    /// Cap the assembled metadata and payload bytes of each unary Rocket reply.
    /// The cap is checked before appending fragments, with metadata limited to
    /// 64 KiB. Limited channels reject compressed unary replies;
    /// Header/HTTP and compression configuration are incompatible with this
    /// opt-in limit, so it settles the transport as Rocket and can't go with
    /// [`Self::compression`]. Streaming responses are unaffected.
    pub fn unary_response_limit(
        self,
        limit: NonZeroUsize,
    ) -> ChannelBuilder<D, SetUnaryResponseLimit<SetTransport<S>>>
    where
        S::Transport: IsUnset,
        S::UnaryResponseLimit: IsUnset,
        S::Compression: IsUnset,
    {
        self.transport(Transport::Rocket)
            .unary_response_limit_built(limit)
    }

    /// Compress every request this channel sends, and ask for compressed
    /// responses.
    ///
    /// A single request can override this with
    /// [`RpcOptionsBuilder::compression`](crate::RpcOptionsBuilder::compression).
    /// What actually goes out may be a different codec from the one named
    /// here; see [`CompressionConfig`].
    #[cfg(feature = "compression")]
    pub fn compression(self, compression: CompressionConfig) -> ChannelBuilder<D, SetCompression<S>>
    where
        S::Compression: IsUnset,
        S::UnaryResponseLimit: IsUnset,
    {
        self.compression_built(compression)
    }

    /// Defaults set for every request on the channel, which can be overridden by
    /// a request's more specific [`RpcOptions`].
    pub fn rpc_options<O>(
        self,
        options: RpcOptionsBuilder<O>,
    ) -> ChannelBuilder<D, SetRpcOptions<S>>
    where
        S::RpcOptions: IsUnset,
        O: rpc_options_builder::IsComplete,
        O::FdsToSend: rpc_options_builder::IsUnset,
        O::ReceiveFds: rpc_options_builder::IsUnset,
        O::ObserveResponse: rpc_options_builder::IsUnset,
    {
        self.rpc_options_built(options.build())
    }

    /// Adds a header every request on the channel carries, replacing an
    /// earlier value for `key`. A request's own
    /// [`write_header`](crate::RpcOptionsBuilder::write_header) of the same
    /// key wins, as it does in C++ (`HeaderChannel.cpp:63-67`).
    pub fn persistent_header(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.persistent_headers.insert(key.into(), value.into());
        self
    }

    /// [`persistent_header`](Self::persistent_header) for each of `headers`.
    pub fn persistent_headers(
        mut self,
        headers: impl IntoIterator<Item = (impl Into<String>, impl Into<String>)>,
    ) -> Self {
        self.persistent_headers.extend(
            headers
                .into_iter()
                .map(|(key, value)| (key.into(), value.into())),
        );
        self
    }
}

#[derive(Debug)]
pub struct DefaultCa;

#[derive(Debug)]
pub struct CallerCa;

pub trait CaSettled<S: State> {}

impl<S: State> CaSettled<S> for DefaultCa {}

impl<S: State> CaSettled<S> for CallerCa where S::Security: IsSet {}

pub trait CaNamed<O: tls_builder::State> {}

impl<O: tls_builder::State> CaNamed<O> for DefaultCa {}

impl<O: tls_builder::State> CaNamed<O> for CallerCa where O::CertificatePaths: tls_builder::IsSet {}

impl<D: ChannelDefaults, S: IsComplete> ChannelBuilder<D, S>
where
    D::Ca: CaSettled<S>,
{
    #[expect(clippy::missing_errors_doc, reason = "generic builder errors")]
    pub fn build_channel(self) -> Result<NativeChannel<D::Identity>, ThriftError> {
        self.build_unchecked(None)
    }

    #[expect(clippy::missing_errors_doc, reason = "generic builder errors")]
    #[expect(
        clippy::needless_pass_by_value,
        reason = "`bareclient`'s signature: the caller passes the factory to name its type"
    )]
    pub fn build_client<C>(self, client_factory: C) -> Result<Arc<C::Api>, ThriftError>
    where
        C: ClientFactory,
    {
        let _ = client_factory;
        Ok(client::<C, _>(self.build_channel()?))
    }

    /// A channel that records which peer answers each of its handshakes, for
    /// [`NativeChannel::handshake`] and the accessors beside it to report. Every
    /// connection it makes takes a full handshake: rustls verifies no
    /// certificate when it resumes a session, so a resumed one can't say who
    /// answered.
    ///
    /// Independent of [`TlsBuilder::expected_identities`] and
    /// [`TlsBuilder::peer_identity`]: a channel that pins its peer can still
    /// record who answered, and one that doesn't learns who it reached.
    #[expect(clippy::missing_errors_doc, reason = "generic builder errors")]
    pub fn build_channel_observing(
        self,
    ) -> Result<NativeChannel<D::Identity, Observed>, ThriftError>
    where
        S::MayBePlaintext: IsUnset,
    {
        let handshake = HandshakeHandle::default();
        Ok(self
            .build_unchecked(Some(handshake.clone()))?
            .observed(handshake))
    }

    /// [`Self::build_client`] over a channel from
    /// [`Self::build_channel_observing`], with the handle its handshakes report
    /// on.
    #[expect(clippy::missing_errors_doc, reason = "generic builder errors")]
    #[expect(
        clippy::needless_pass_by_value,
        reason = "`bareclient`'s signature: the caller passes the factory to name its type"
    )]
    pub fn build_client_observing<C>(
        self,
        client_factory: C,
    ) -> Result<(Arc<C::Api>, HandshakeHandle<D::Identity>), ThriftError>
    where
        C: ClientFactory,
        S::MayBePlaintext: IsUnset,
    {
        let _ = client_factory;
        let (channel, handshake) = self.build_channel_observing()?.into_plain();
        Ok((client::<C, _>(channel), handshake))
    }
}

fn client<C: ClientFactory, I: 'static>(channel: NativeChannel<I>) -> Arc<C::Api> {
    match channel.protocol_id() {
        ProtocolID::BinaryProtocol => C::new(BinaryProtocol, channel),
        _ => C::new(CompactProtocol, channel),
    }
}

fn nonzero(timeout: Duration) -> Option<Duration> {
    (!timeout.is_zero()).then_some(timeout)
}

#[cfg(all(test, feature = "rustls-native-certs"))]
mod tests {
    use super::*;

    #[test]
    fn a_channel_with_no_ca_bundle_trusts_the_system_store() {
        let built = NativeChannelBuilder::from_sock_addr("[::1]:1".parse().expect("an address"))
            .build_channel();
        assert!(built.is_ok(), "{:?}", built.err());
    }
}
