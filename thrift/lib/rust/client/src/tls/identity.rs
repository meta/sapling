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

//! The ACL identities a peer certificate carries.

use std::convert::Infallible;
use std::error::Error;
use std::fmt::Debug;
use std::sync::Arc;

use anyhow::Result;
use rustls::pki_types::CertificateDer;

#[cfg(not(feature = "rustls-native-certs"))]
use crate::builder::CallerCa;
#[cfg(feature = "rustls-native-certs")]
use crate::builder::DefaultCa;
use crate::builder::Transport;
use crate::io::Endpoint;
use crate::tls::TlsDefaults;
use crate::tls::builder::Check;

/// Read a verified peer certificate and extract semantically relevant
/// identities for your system, e.g. x509 certs with SAN parsing or custom OID
/// extensions. This is reported through
/// [`NativeChannel::peer_identities`](crate::NativeChannel::peer_identities).
pub trait PeerIdentityReader<I>: Debug + Send + Sync + 'static {
    /// Returns the peer identities from the x509 certificate.
    ///
    /// # Errors
    ///
    /// When `leaf` names nobody. A pinning channel refuses that peer, and an
    /// observing one reports it as naming nobody.
    fn peer_identities(&self, leaf: &CertificateDer<'_>) -> Result<Vec<I>>;

    fn describe(&self, identity: &I) -> String
    where
        I: Debug,
    {
        format!("{identity:?}")
    }

    /// Called when a channel's own checks passed for additional verification
    /// of the peer's identity. Use this to change how a peer identity is
    /// accepted or rejected.
    ///
    /// Only full handshakes call it: a resumed session skips it.
    ///
    /// # Errors
    ///
    /// Your own errors for why the peer is refused. Fail the handshake with
    /// [`SecurityError::PeerVerification`](crate::SecurityError::PeerVerification)
    /// and your own additional error codes.
    fn verify_peer(&self, _peer: &PeerContext<'_, I>) -> Result<(), Box<dyn Error + Send + Sync>> {
        Ok(())
    }
}

#[derive(Debug)]
pub struct PeerContext<'a, I> {
    pub leaf: &'a CertificateDer<'a>,
    pub endpoint: &'a Endpoint,
    pub transport: &'a Transport,
    pub expected_identities: &'a [I],
    pub peer_identity: Check,
}

pub trait ChannelDefaults: 'static {
    type Identity: Clone + Debug + PartialEq + Send + Sync + 'static;
    type Ca;

    fn identity_reader() -> Option<Arc<dyn PeerIdentityReader<Self::Identity>>>;
    fn tls(transport: &Transport) -> TlsDefaults;
}

#[derive(Debug)]
pub struct CoreDefaults;

impl ChannelDefaults for CoreDefaults {
    type Identity = Infallible;
    #[cfg(feature = "rustls-native-certs")]
    type Ca = DefaultCa;
    #[cfg(not(feature = "rustls-native-certs"))]
    type Ca = CallerCa;

    fn identity_reader() -> Option<Arc<dyn PeerIdentityReader<Infallible>>> {
        None
    }

    fn tls(_: &Transport) -> TlsDefaults {
        TlsDefaults::default()
    }
}
