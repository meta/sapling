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
use std::fmt::Debug;
use std::sync::Arc;

use anyhow::Result;
use rustls::pki_types::CertificateDer;

#[cfg(not(feature = "rustls-native-certs"))]
use crate::builder::CallerCa;
#[cfg(feature = "rustls-native-certs")]
use crate::builder::DefaultCa;
use crate::builder::Transport;
use crate::tls::TlsDefaults;

/// Reads who a verified peer certificate names: the identities a channel pins
/// its peer to, and reports through
/// [`NativeChannel::peer_identities`](crate::NativeChannel::peer_identities).
pub trait PeerIdentityReader<I>: Debug + Send + Sync + 'static {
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
