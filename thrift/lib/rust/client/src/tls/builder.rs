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

use std::convert::Infallible;
use std::fmt::Debug;
use std::sync::Arc;

use bon::Builder;
use rustls::pki_types::ServerName;

use crate::builder::Target;
use crate::builder::Transport;
use crate::error::ThriftError;
use crate::io::Endpoint;
use crate::tls::CertificatePaths;
use crate::tls::ClientCertificate;
use crate::tls::HandshakeHandle;
use crate::tls::PeerVerification;
use crate::tls::TlsConfig;
use crate::tls::TlsSettings;
use crate::tls::identity::ChannelDefaults;
use crate::tls::identity::PeerIdentityReader;
#[cfg(feature = "http")]
use crate::transport::http::message::server_name as http_server_name;

/// Whether to enforce a peer's identity or simply observe it. This does not
/// turn off TLS or skip verification of the certificate chain.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Check {
    #[default]
    Enforce,
    Observe,
}

/// A channel's TLS settings used by
/// [`NativeChannelBuilder::tls`](crate::NativeChannelBuilder::tls) and
/// [`Security::Tls`](crate::Security::Tls).
#[derive(Builder, Clone, Debug)]
#[builder(state_mod(vis = "pub"))]
pub struct Tls<I = Infallible> {
    #[builder(default)]
    certificate_paths: CertificatePaths,
    /// mTLS support. Used when a peer asks for a client certificate.
    #[builder(default)]
    client_certificate: ClientCertificate,
    /// Pins the peer to one of these identities. `bareclient` takes an
    /// `identity::IdentitySet`, which is a `UniquePtr` to a C++ object and so
    /// cannot cross into a client with no C++ runtime.
    #[builder(default, with = <_>::from_iter)]
    expected_identities: Vec<I>,
    /// Whether a peer whose certificate does not carry the expected identity is
    /// rejected (the default) or merely observed. Turning enforcement off does
    /// **not** turn off TLS and does not skip chain verification. The peer
    /// must still present a valid cert.
    #[builder(default)]
    peer_identity: Check,
    /// A name the peer's certificate must carry. An HTTP channel expects its
    /// `host` without the port, unless a name is supplied, and offers the name
    /// it checks as SNI. A Rocket or Header channel expects none unless a name
    /// is supplied. Usually this is a DNS name or IP address listed on the
    /// peer's cert.
    expected_server_name: Option<ServerName<'static>>,
    /// How a peer whose cert does not carry the expected server name is
    /// handled. The default is to reject, but you can configure
    /// [`Check::Observe`] to accept it anyways. An observing channel's
    /// [`NativeChannel::handshake`](crate::NativeChannel::handshake) still
    /// reports the names the certificate carries.
    #[builder(default)]
    server_name: Check,
    /// Reads the peer's identities in place of the reader the channel's
    /// [`ChannelDefaults`] supply.
    identity_reader: Option<Arc<dyn PeerIdentityReader<I>>>,
}

impl<I> Default for Tls<I> {
    fn default() -> Self {
        Tls::builder().build()
    }
}

impl<I: Clone + Debug + PartialEq + Send + Sync + 'static> Tls<I> {
    pub(crate) fn config<D: ChannelDefaults<Identity = I>>(
        self,
        transport: &Transport,
        target: &Target,
        endpoint: &Endpoint,
        observed: Option<HandshakeHandle<I>>,
    ) -> Result<TlsConfig, ThriftError> {
        let name = match (self.server_name, target) {
            (Check::Observe, _) => None,
            (Check::Enforce, Target::Header | Target::Rocket) => self.expected_server_name,
            #[cfg(feature = "http")]
            (Check::Enforce, Target::Http { authority, .. }) => {
                Some(match self.expected_server_name {
                    Some(name) => name,
                    None => http_server_name(authority)?,
                })
            }
        };
        let sni = match target {
            Target::Header | Target::Rocket => None,
            #[cfg(feature = "http")]
            Target::Http { .. } => name.clone(),
        };
        let settings = TlsSettings {
            paths: self.certificate_paths,
            client_certificate: self.client_certificate,
            observed,
            verification: PeerVerification {
                expected: self.expected_identities,
                name,
                peer_identity: self.peer_identity,
                reader: self.identity_reader.or_else(D::identity_reader),
                endpoint: endpoint.clone(),
                transport: transport.clone(),
            },
            sni,
        };
        TlsConfig::new(settings, &D::tls(transport), transport)
    }
}
