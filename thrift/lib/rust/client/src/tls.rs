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

//! TLS for the rocket transport.
//!
//! rustls, where C++ Thrift uses Fizz, because there is no Rust Fizz. TLS 1.3
//! itself interoperates and a Fizz server accepts these handshakes, but nothing
//! Fizz-specific comes with them: no early data, no Meta ticket format, no
//! delegated credentials.

pub(crate) mod builder;
pub(crate) mod identity;
mod verifier;

use std::convert::Infallible;
use std::fmt::Debug;
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::time::SystemTime;

use rustls::ClientConfig;
use rustls::RootCertStore;
use rustls::client::Resumption;
use rustls::crypto::CryptoProvider;
use rustls::pki_types::CertificateDer;
use rustls::pki_types::PrivateKeyDer;
use rustls::pki_types::ServerName;
use rustls::sign::CertifiedKey;

use crate::builder::Transport;
use crate::error::CertificateError;
#[cfg(not(feature = "rustls-native-certs"))]
use crate::error::CodingError;
use crate::error::IdentityMismatch;
use crate::error::SecurityError;
use crate::error::SocketError;
use crate::error::ThriftError;
use crate::error::TlsError;
use crate::error::erased;
use crate::io::Endpoint;
use crate::runtime;
use crate::tls::builder::Check;
use crate::tls::identity::PeerIdentityReader;
use crate::tls::verifier::IdentityVerifier;

#[derive(Clone, Debug, Default)]
pub struct CertificatePaths {
    pub cert_path: String,
    pub key_path: String,
    pub ca_path: String,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct TlsFile {
    pub env: &'static [&'static str],
    pub path: Option<&'static str>,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct TlsDefaults {
    pub cert: TlsFile,
    pub key: TlsFile,
    pub ca: TlsFile,
}

/// Whether the server asked this client for a certificate.
///
/// `bareclient` reports a fifth state, `Stored`, for a certificate Fizz reused
/// from an earlier handshake. rustls has no cert-reuse concept, so that state
/// cannot arise here.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ClientAuth {
    /// No handshake has reported yet, so nothing is known.
    #[default]
    Unobserved,
    /// The server sent no `CertificateRequest`. It does not want one.
    NotRequested,
    /// The server asked and a certificate went back.
    Sent,
    /// The server asked and there was nothing to answer with.
    RequestedNoMatch,
}

#[derive(Clone, Debug)]
pub struct HandshakeObservation<I = Infallible> {
    /// Whether a handshake finished at all
    pub completed: bool,
    /// The identities the peer's certificate carries
    pub identities: Option<Vec<I>>,
    /// The peer certificate's subject, rendered `CN=...,O=...`.
    pub subject: Option<String>,
    /// The DNS and IP names the peer's certificate carries.
    pub names: Vec<String>,
    pub client_auth: ClientAuth,
    /// The protocol both ends settled on, which for rocket is `rs`.
    pub alpn: Option<Vec<u8>>,
}

impl<I> Default for HandshakeObservation<I> {
    fn default() -> Self {
        HandshakeObservation {
            completed: false,
            identities: None,
            subject: None,
            names: Vec::new(),
            client_auth: ClientAuth::default(),
            alpn: None,
        }
    }
}

fn resolve(explicit: &str, fallback: &TlsFile) -> Option<String> {
    if !explicit.is_empty() {
        return Some(explicit.to_owned());
    }
    fallback
        .env
        .iter()
        .find_map(|name| runtime::env_var(name))
        .or_else(|| fallback.path.map(str::to_owned))
}

#[cfg(feature = "rustls-native-certs")]
fn unnamed_root_store() -> Result<Arc<RootCertStore>, ThriftError> {
    static SYSTEM: OnceLock<Arc<RootCertStore>> = OnceLock::new();

    if let Some(store) = SYSTEM.get() {
        return Ok(Arc::clone(store));
    }
    let mut store = RootCertStore::empty();
    let (added, _) =
        store.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
    if added == 0 {
        return Err(ThriftError::Security(SecurityError::NoCredentials {
            path: "the system trust store".to_owned(),
            source: erased(anyhow::anyhow!("it holds no usable certificate")),
        }));
    }
    Ok(Arc::clone(SYSTEM.get_or_init(|| Arc::new(store))))
}

#[cfg(not(feature = "rustls-native-certs"))]
fn unnamed_root_store() -> Result<Arc<RootCertStore>, ThriftError> {
    Err(CodingError::NoCaBundle.into())
}

#[cfg(not(any(feature = "aws-lc-rs", feature = "ring")))]
compile_error!("nativeclient needs the `aws-lc-rs` or `ring` feature");

#[cfg(feature = "aws-lc-rs")]
pub(crate) fn crypto_provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

#[cfg(all(feature = "ring", not(feature = "aws-lc-rs")))]
#[expect(deprecated, reason = "aws-lc-rs has no wasm32, Android or iOS build")]
pub(crate) fn crypto_provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// C++ chooses the ALPN by transport not protocol and requires it. See
/// `bridge.cpp:269-283`
fn alpn(transport: &Transport) -> &'static [u8] {
    match transport {
        Transport::Rocket => b"rs",
        Transport::Header => b"thrift",
        #[cfg(feature = "http")]
        Transport::Http { .. } => b"h2",
    }
}

#[derive(Clone, PartialEq, Eq)]
struct FileStamp {
    modified: Option<SystemTime>,
    len: u64,
}

fn stamp_of(path: &str) -> Option<FileStamp> {
    runtime::file_stamp(path).map(|(modified, len)| FileStamp { modified, len })
}

fn root_store(path: &str) -> Result<Arc<RootCertStore>, ThriftError> {
    static CACHE: OnceLock<Mutex<Vec<(String, FileStamp, Arc<RootCertStore>)>>> = OnceLock::new();

    let stamp = stamp_of(path);
    let cache = CACHE.get_or_init(|| Mutex::new(Vec::new()));
    if let Some(stamp) = &stamp
        && let Ok(held) = cache.lock()
        && let Some((_, _, store)) = held
            .iter()
            .find(|(cached, cached_stamp, _)| cached == path && cached_stamp == stamp)
    {
        return Ok(Arc::clone(store));
    }

    let mut store = RootCertStore::empty();
    let (added, _) = store.add_parsable_certificates(read_certificates(path)?);
    if added == 0 {
        return Err(ThriftError::Security(SecurityError::NoCredentials {
            path: path.to_owned(),
            source: erased(anyhow::anyhow!("the bundle holds no usable certificate")),
        }));
    }
    let store = Arc::new(store);

    if let Some(stamp) = stamp
        && let Ok(mut held) = cache.lock()
    {
        held.retain(|(cached, _, _)| cached != path);
        held.push((path.to_owned(), stamp, Arc::clone(&store)));
    }
    Ok(store)
}

fn read_certificates(path: &str) -> Result<Vec<CertificateDer<'static>>, ThriftError> {
    let pem = runtime::read_file(path).map_err(|error| {
        ThriftError::Security(SecurityError::NoCredentials {
            path: path.to_owned(),
            source: Arc::new(error),
        })
    })?;
    rustls_pemfile::certs(&mut pem.as_slice())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| {
            ThriftError::Security(SecurityError::NoCredentials {
                path: path.to_owned(),
                source: Arc::new(error),
            })
        })
}

fn read_private_key(path: &str) -> Result<PrivateKeyDer<'static>, ThriftError> {
    let fail = |source: Arc<dyn std::error::Error + Send + Sync>| {
        ThriftError::Security(SecurityError::NoCredentials {
            path: path.to_owned(),
            source,
        })
    };
    let pem = runtime::read_file(path).map_err(|error| fail(Arc::new(error)))?;
    rustls_pemfile::private_key(&mut pem.as_slice())
        .map_err(|error| fail(Arc::new(error)))?
        .ok_or_else(|| fail(erased(anyhow::anyhow!("no private key in the file"))))
}

#[derive(PartialEq, Eq)]
struct Credentials {
    cert_path: String,
    key_path: String,
    cert: FileStamp,
    key: FileStamp,
}

impl Credentials {
    fn of(cert_path: &str, key_path: &str) -> Option<Self> {
        Some(Credentials {
            cert_path: cert_path.to_owned(),
            key_path: key_path.to_owned(),
            cert: stamp_of(cert_path)?,
            key: stamp_of(key_path)?,
        })
    }

    fn same_files(&self, other: &Credentials) -> bool {
        self.cert_path == other.cert_path && self.key_path == other.key_path
    }
}

fn certified_key(
    cert_path: &str,
    key_path: &str,
    provider: &CryptoProvider,
) -> Result<Arc<CertifiedKey>, ThriftError> {
    static CACHE: OnceLock<Mutex<Vec<(Credentials, Arc<CertifiedKey>)>>> = OnceLock::new();

    let credentials = Credentials::of(cert_path, key_path);
    let cache = CACHE.get_or_init(|| Mutex::new(Vec::new()));
    if let Some(credentials) = &credentials
        && let Ok(held) = cache.lock()
        && let Some((_, certified)) = held.iter().find(|(cached, _)| cached == credentials)
    {
        return Ok(Arc::clone(certified));
    }

    let certified = Arc::new(
        CertifiedKey::from_der(
            read_certificates(cert_path)?,
            read_private_key(key_path)?,
            provider,
        )
        .map_err(|error| {
            ThriftError::Security(SecurityError::NoCredentials {
                path: cert_path.to_owned(),
                source: Arc::new(error),
            })
        })?,
    );

    if let Some(credentials) = credentials
        && let Ok(mut held) = cache.lock()
    {
        held.retain(|(cached, _)| !cached.same_files(&credentials));
        held.push((credentials, Arc::clone(&certified)));
    }
    Ok(certified)
}

#[derive(Clone, Debug)]
pub struct HandshakeHandle<I = Infallible>(Arc<Mutex<HandshakeObservation<I>>>);

impl<I> Default for HandshakeHandle<I> {
    fn default() -> Self {
        HandshakeHandle(Arc::new(Mutex::new(HandshakeObservation::default())))
    }
}

impl<I: Clone> HandshakeHandle<I> {
    pub(crate) fn record(&self, edit: impl FnOnce(&mut HandshakeObservation<I>)) {
        if let Ok(mut held) = self.0.lock() {
            edit(&mut held);
        }
    }

    /// `None` until a handshake has finished.
    #[must_use]
    pub fn observation(&self) -> Option<HandshakeObservation<I>> {
        let held = self.0.lock().ok()?;
        held.completed.then(|| held.clone())
    }

    #[must_use]
    pub fn peer_identities(&self) -> Option<Vec<I>> {
        self.observation()?.identities
    }

    #[must_use]
    pub fn peer_subject(&self) -> Option<String> {
        self.observation()?.subject
    }

    #[must_use]
    pub fn peer_names(&self) -> Option<Vec<String>> {
        Some(self.observation()?.names)
    }

    #[must_use]
    pub fn client_auth(&self) -> ClientAuth {
        self.observation()
            .map_or(ClientAuth::Unobserved, |seen| seen.client_auth)
    }

    #[must_use]
    pub fn handshook(&self) -> bool {
        self.observation().is_some_and(|seen| seen.completed)
    }
}

pub(crate) trait HandshakeRecorder: Debug + Send + Sync {
    fn completed(
        &self,
        leaf: Option<&CertificateDer<'_>>,
        alpn: Option<Vec<u8>>,
        client_auth: ClientAuth,
    );
}

/// How a channel authenticates its peer, and who answered.
pub(crate) struct TlsConfig {
    client: Arc<ClientConfig>,
    certified: Option<Arc<CertifiedKey>>,
    observed: Option<Arc<dyn HandshakeRecorder>>,
    endpoint: Endpoint,
    sni: Option<ServerName<'static>>,
}

/// Hands over the client certificate and records that the server asked for it.
///
/// rustls calls `resolve` only when the server sent a `CertificateRequest`,
/// which answers what C++ reads out of `fizz::client::State::clientAuthRequested()`.
#[derive(Debug)]
struct ObservingResolver {
    certified: Option<Arc<rustls::sign::CertifiedKey>>,
    asked: Option<Arc<OnceLock<ClientAuth>>>,
}

impl rustls::client::ResolvesClientCert for ObservingResolver {
    fn resolve(
        &self,
        _root_hint_subjects: &[&[u8]],
        sigschemes: &[rustls::SignatureScheme],
    ) -> Option<Arc<rustls::sign::CertifiedKey>> {
        let sent = self
            .certified
            .as_ref()
            .is_some_and(|certified| certified.key.choose_scheme(sigschemes).is_some());
        if let Some(asked) = &self.asked {
            let _ = asked.set(if sent {
                ClientAuth::Sent
            } else {
                ClientAuth::RequestedNoMatch
            });
        }
        self.certified.clone()
    }

    fn has_certs(&self) -> bool {
        self.certified.is_some()
    }
}

pub(crate) struct PeerVerification<I> {
    pub(crate) expected: Vec<I>,
    pub(crate) name: Option<ServerName<'static>>,
    pub(crate) peer_identity: Check,
    pub(crate) reader: Option<Arc<dyn PeerIdentityReader<I>>>,
    pub(crate) endpoint: Endpoint,
    pub(crate) transport: Transport,
}

pub(crate) struct TlsSettings<I> {
    pub(crate) paths: CertificatePaths,
    pub(crate) client_certificate: ClientCertificate,
    pub(crate) verification: PeerVerification<I>,
    pub(crate) observed: Option<HandshakeHandle<I>>,
    pub(crate) sni: Option<ServerName<'static>>,
}

/// What a channel answers a server's `CertificateRequest` with.
#[derive(Clone, Debug, Default)]
pub enum ClientCertificate {
    /// The certificate and key at the [`CertificatePaths`].
    #[default]
    Files,
    /// Nothing, so a server that asks for a certificate is told there is none.
    ///
    /// TLS stays on and the peer is still verified; only this side goes
    /// unnamed. C++ has no such switch: there, the way to present nothing is to
    /// point the certificate path at a file that does not exist, which
    /// `getFizzClientContextAndCertificateVerifier` blanks and then skips
    /// (`bridge.cpp:233-241,248`).
    Omitted,
    /// This key's certificate chain instead of the files at the certificate
    /// paths.
    Key(Arc<CertifiedKey>),
}

impl TlsConfig {
    pub(crate) fn new<I: Clone + Debug + PartialEq + Send + Sync + 'static>(
        settings: TlsSettings<I>,
        defaults: &TlsDefaults,
        transport: &Transport,
    ) -> Result<Self, ThriftError> {
        let TlsSettings {
            paths,
            client_certificate,
            verification,
            observed,
            sni,
        } = settings;
        let ca_path = resolve(&paths.ca_path, &defaults.ca);
        let cert_path = resolve(&paths.cert_path, &defaults.cert);
        let key_path = resolve(&paths.key_path, &defaults.key);
        let endpoint = verification.endpoint.clone();

        let provider = crypto_provider();
        let observing = observed.is_some();
        let verifier = Arc::new(IdentityVerifier::new(
            match &ca_path {
                Some(path) => root_store(path)?,
                None => unnamed_root_store()?,
            },
            Arc::clone(&provider),
            verification,
            observed,
        ));
        let observed = observing.then(|| Arc::clone(&verifier) as Arc<dyn HandshakeRecorder>);

        let certified = match client_certificate {
            ClientCertificate::Files => match (&cert_path, &key_path) {
                (Some(cert_path), Some(key_path)) => {
                    Some(certified_key(cert_path, key_path, &provider)?)
                }
                (Some(cert_path), None) => {
                    return Err(ThriftError::Security(SecurityError::NoCredentials {
                        path: cert_path.clone(),
                        source: erased(anyhow::anyhow!("no private key path to go with it")),
                    }));
                }
                (None, _) => None,
            },
            ClientCertificate::Omitted => None,
            ClientCertificate::Key(key) => Some(key),
        };
        let resolver = Arc::new(ObservingResolver {
            certified: certified.clone(),
            asked: None,
        });

        let mut client = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|error| {
                ThriftError::Security(SecurityError::NoCredentials {
                    path: ca_path.clone().unwrap_or_default(),
                    source: Arc::new(error),
                })
            })?
            .dangerous()
            .with_custom_certificate_verifier(verifier.clone())
            .with_client_cert_resolver(resolver);
        client.alpn_protocols = vec![alpn(transport).to_vec()];
        if verifier.needs_full_handshakes() {
            client.resumption = Resumption::disabled();
        }

        Ok(TlsConfig {
            client: Arc::new(client),
            certified,
            observed,
            endpoint,
            sni,
        })
    }

    pub(crate) fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    pub(crate) async fn handshake<Socket>(
        &self,
        socket: Socket,
    ) -> Result<tokio_rustls::client::TlsStream<Socket>, ThriftError>
    where
        Socket: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    {
        let asked = self.observed.is_some().then(|| Arc::new(OnceLock::new()));
        let client = match &asked {
            Some(asked) => {
                let mut client = ClientConfig::clone(&self.client);
                client.client_auth_cert_resolver = Arc::new(ObservingResolver {
                    certified: self.certified.clone(),
                    asked: Some(Arc::clone(asked)),
                });
                Arc::new(client)
            }
            None => Arc::clone(&self.client),
        };
        let sni = self
            .sni
            .clone()
            .unwrap_or_else(|| server_name(&self.endpoint));
        let stream = tokio_rustls::TlsConnector::from(client)
            .connect(sni, socket)
            .await
            .map_err(|error| handshake_failure(self.endpoint.to_string(), error))?;

        if let Some(slot) = &self.observed {
            let connection = stream.get_ref().1;
            slot.completed(
                connection.peer_certificates().and_then(<[_]>::first),
                connection.alpn_protocol().map(<[u8]>::to_vec),
                // The resolver runs only if the server asked, so still being
                // unobserved after a finished handshake is itself the answer.
                asked
                    .and_then(|asked| asked.get().copied())
                    .unwrap_or(ClientAuth::NotRequested),
            );
        }
        Ok(stream)
    }
}

/// The name offered as SNI. An address dialled by IP has no name to offer, and
/// RFC 6066 forbids putting one there, so rustls sends no SNI for it, which is
/// what C++ does when it dials an address too. Nothing here is verified against
/// the certificate; see [`verifier`].
fn server_name(endpoint: &Endpoint) -> ServerName<'static> {
    match endpoint {
        Endpoint::Inet(address) => ServerName::IpAddress(match address.ip() {
            IpAddr::V4(address) => address.into(),
            IpAddr::V6(address) => address.into(),
        }),
        Endpoint::Unix(_) => ServerName::IpAddress(std::net::Ipv4Addr::LOCALHOST.into()),
    }
}

fn handshake_failure(peer: String, error: std::io::Error) -> SecurityError {
    let Some(tls) = error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<rustls::Error>())
    else {
        return SecurityError::Tls {
            peer,
            error: TlsError::Io(Arc::new(error)),
        };
    };
    if let rustls::Error::Other(other) = tls
        && let Some(refused) = other.0.downcast_ref::<SecurityError>()
    {
        return refused.clone();
    }
    match peer_mismatch(tls) {
        Some(mismatch) => SecurityError::PeerIdentity { peer, mismatch },
        None => SecurityError::Tls {
            peer,
            error: tls_error(tls),
        },
    }
}

pub(crate) fn socket_error(error: std::io::Error) -> SocketError {
    match error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<rustls::Error>())
    {
        Some(tls) => SocketError::Tls(tls_error(tls)),
        None => SocketError::Io(Arc::new(error)),
    }
}

fn peer_mismatch(error: &rustls::Error) -> Option<IdentityMismatch> {
    match error {
        rustls::Error::Other(other) => other.0.downcast_ref::<IdentityMismatch>().cloned(),
        rustls::Error::InvalidCertificate(
            rustls::CertificateError::NotValidForName
            | rustls::CertificateError::NotValidForNameContext { .. },
        ) => Some(IdentityMismatch::NotValidForName(error.to_string())),
        _ => None,
    }
}

fn tls_error(error: &rustls::Error) -> TlsError {
    match error {
        rustls::Error::AlertReceived(alert) => TlsError::AlertReceived(u8::from(*alert).into()),
        rustls::Error::InvalidCertificate(certificate) => TlsError::InvalidCertificate {
            problem: certificate_error(certificate),
            detail: certificate.to_string(),
        },
        rustls::Error::NoCertificatesPresented => TlsError::NoCertificatesPresented,
        rustls::Error::PeerIncompatible(why) => TlsError::PeerIncompatible(format!("{why:?}")),
        rustls::Error::PeerMisbehaved(why) => TlsError::PeerMisbehaved(format!("{why:?}")),
        rustls::Error::NoApplicationProtocol => TlsError::NoApplicationProtocol,
        other => TlsError::Other(other.to_string()),
    }
}

fn certificate_error(error: &rustls::CertificateError) -> CertificateError {
    use rustls::CertificateError as Rustls;
    match error {
        Rustls::BadEncoding => CertificateError::BadEncoding,
        Rustls::Expired | Rustls::ExpiredContext { .. } => CertificateError::Expired,
        Rustls::NotValidYet | Rustls::NotValidYetContext { .. } => CertificateError::NotValidYet,
        Rustls::Revoked => CertificateError::Revoked,
        Rustls::UnknownIssuer => CertificateError::UnknownIssuer,
        Rustls::BadSignature => CertificateError::BadSignature,
        Rustls::UnsupportedSignatureAlgorithmContext { .. }
        | Rustls::UnsupportedSignatureAlgorithmForPublicKeyContext { .. } => {
            CertificateError::UnsupportedSignatureAlgorithm
        }
        Rustls::InvalidPurpose | Rustls::InvalidPurposeContext { .. } => {
            CertificateError::InvalidPurpose
        }
        Rustls::UnhandledCriticalExtension => CertificateError::UnhandledCriticalExtension,
        _ => CertificateError::Other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alpn_is_chosen_by_transport() {
        assert_eq!(alpn(&Transport::Rocket), b"rs");
        assert_eq!(alpn(&Transport::Header), b"thrift");
        #[cfg(feature = "http")]
        assert_eq!(
            alpn(&Transport::Http {
                host: "localhost".to_owned(),
                url: "/".to_owned(),
            }),
            b"h2"
        );
    }

    #[test]
    fn explicit_paths_beat_the_environment_and_the_default() {
        let fallback = |env| TlsFile {
            env,
            path: Some("/default"),
        };
        assert_eq!(
            resolve("/explicit", &fallback(&["PATH"])).as_deref(),
            Some("/explicit")
        );
        assert_eq!(
            resolve("", &fallback(&["PATH"])),
            Some(std::env::var("PATH").expect("PATH"))
        );
        assert_eq!(
            resolve("", &fallback(&["NATIVECLIENT_UNSET_VARIABLE"])).as_deref(),
            Some("/default")
        );
        assert_eq!(resolve("", &TlsFile::default()), None);
    }
}

#[cfg(test)]
mod resumption_tests {
    use std::net::SocketAddr;
    use std::time::Duration;

    use rcgen::BasicConstraints;
    use rcgen::CertificateParams;
    use rcgen::CertifiedIssuer;
    use rcgen::IsCa;
    use rcgen::KeyPair;
    use rcgen::SanType;
    use rcgen::string::Ia5String;
    use rustls::HandshakeKind;
    use rustls::ServerConfig;
    use rustls::SupportedProtocolVersion;
    use rustls::pki_types::PrivatePkcs8KeyDer;
    use rustls::server::ServerSessionMemoryCache;
    use rustls::server::StoresServerSessions;
    use tempfile::NamedTempFile;
    use tokio::io::AsyncReadExt;
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;
    use tokio_rustls::TlsAcceptor;

    use super::*;
    use crate::runtime::TcpStream;

    const PINNED: &str = "pinned";
    const IMPOSTOR: &str = "impostor";
    const VERSIONS: [&SupportedProtocolVersion; 2] =
        [&rustls::version::TLS13, &rustls::version::TLS12];

    /// What the client holds its peer to.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Hold {
        Pin,
        Name,
        Observe,
    }

    fn service_identity(name: &str) -> String {
        format!("mid://PROD/SERVICE_IDENTITY/{name}")
    }

    #[derive(Debug)]
    struct SanUris;

    impl PeerIdentityReader<String> for SanUris {
        fn peer_identities(&self, leaf: &CertificateDer<'_>) -> anyhow::Result<Vec<String>> {
            let (_, certificate) = x509_parser::parse_x509_certificate(leaf)
                .map_err(|error| anyhow::anyhow!("{error}"))?;
            Ok(certificate
                .subject_alternative_name()?
                .into_iter()
                .flat_map(|names| names.value.general_names.iter())
                .filter_map(|name| match name {
                    x509_parser::extensions::GeneralName::URI(uri) => Some((*uri).to_owned()),
                    _ => None,
                })
                .collect())
        }
    }

    fn authority() -> (CertifiedIssuer<'static, KeyPair>, NamedTempFile) {
        let mut params = CertificateParams::default();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let root = CertifiedIssuer::self_signed(params, KeyPair::generate().expect("a root key"))
            .expect("the root signs itself");
        let ca = NamedTempFile::new().expect("a file for the CA");
        std::fs::write(ca.path(), root.pem()).expect("the CA is written");
        (root, ca)
    }

    /// A loopback server presenting a leaf named `name.test` with service
    /// identity `name`, resuming any session in `sessions`. It sends a byte
    /// after the handshake, so the client has read the TLS 1.3 tickets before
    /// it hangs up.
    async fn serve(
        root: &CertifiedIssuer<'static, KeyPair>,
        name: &str,
        version: &'static SupportedProtocolVersion,
        sessions: Arc<dyn StoresServerSessions>,
    ) -> SocketAddr {
        let mut params = CertificateParams::new([format!("{name}.test")]).expect("a DNS SAN");
        params.subject_alt_names.push(SanType::URI(
            Ia5String::try_from(service_identity(name)).expect("IA5"),
        ));
        let key = KeyPair::generate().expect("a leaf key");
        let leaf = params
            .signed_by(&key, root)
            .expect("the root signs the leaf");
        let mut config = ServerConfig::builder_with_provider(crypto_provider())
            .with_protocol_versions(&[version])
            .expect("the provider supports both versions")
            .with_no_client_auth()
            .with_single_cert(
                vec![leaf.der().clone()],
                PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
            )
            .expect("the leaf and its key match");
        config.session_storage = sessions;
        let acceptor = TlsAcceptor::from(Arc::new(config));

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("a listener");
        let address = listener.local_addr().expect("the listener's address");
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    if let Ok(mut stream) = acceptor.accept(socket).await {
                        let _ = stream.write_all(b"x").await;
                        let _ = stream.read_to_end(&mut Vec::new()).await;
                    }
                });
            }
        });
        address
    }

    fn client(ca: &NamedTempFile, hold: Option<Hold>) -> (TlsConfig, HandshakeHandle<String>) {
        let observed = HandshakeHandle::default();
        let config = TlsConfig::new(
            TlsSettings {
                paths: CertificatePaths {
                    ca_path: ca.path().display().to_string(),
                    ..Default::default()
                },
                client_certificate: ClientCertificate::Omitted,
                verification: PeerVerification {
                    expected: (hold == Some(Hold::Pin))
                        .then(|| service_identity(PINNED))
                        .into_iter()
                        .collect(),
                    name: (hold == Some(Hold::Name))
                        .then(|| ServerName::try_from(format!("{PINNED}.test")).expect("a name")),
                    peer_identity: Check::Enforce,
                    reader: Some(Arc::new(SanUris)),
                    endpoint: Endpoint::Inet(SocketAddr::from(([127, 0, 0, 1], 0))),
                    transport: Transport::Rocket,
                },
                observed: (hold == Some(Hold::Observe)).then(|| observed.clone()),
                sni: None,
            },
            &TlsDefaults::default(),
            &Transport::Rocket,
        )
        .expect("the client config builds");
        (config, observed)
    }

    async fn connect(
        config: &TlsConfig,
        address: SocketAddr,
    ) -> Result<HandshakeKind, ThriftError> {
        let attempt = async {
            let socket = TcpStream::connect(address)
                .await
                .expect("the server accepts");
            let mut stream = config.handshake(socket).await?;
            stream
                .read_exact(&mut [0; 1])
                .await
                .expect("the server's byte");
            Ok(stream
                .get_ref()
                .1
                .handshake_kind()
                .expect("a finished handshake"))
        };
        tokio::time::timeout(Duration::from_secs(10), attempt)
            .await
            .expect("a loopback connection finishes promptly")
    }

    #[tokio::test]
    async fn a_held_peer_is_checked_even_when_another_server_resumes_its_session() {
        for version in VERSIONS {
            for hold in [Hold::Pin, Hold::Name, Hold::Observe] {
                let context = format!("{version:?}, {hold:?}");
                let (root, ca) = authority();
                let sessions: Arc<dyn StoresServerSessions> = ServerSessionMemoryCache::new(16);
                let pinned = serve(&root, PINNED, version, Arc::clone(&sessions)).await;
                let impostor = serve(&root, IMPOSTOR, version, sessions).await;
                let (config, observed) = client(&ca, Some(hold));

                assert!(
                    matches!(connect(&config, pinned).await, Ok(HandshakeKind::Full)),
                    "{context}: the first server is accepted"
                );
                match (hold, connect(&config, impostor).await) {
                    (
                        Hold::Pin,
                        Err(ThriftError::Security(SecurityError::PeerIdentity {
                            mismatch: IdentityMismatch::NotExpected { presented, .. },
                            ..
                        })),
                    ) => {
                        assert!(
                            presented.iter().any(|identity| identity.contains(IMPOSTOR)),
                            "{context}: {presented:?}"
                        );
                    }
                    (
                        Hold::Name,
                        Err(ThriftError::Security(SecurityError::PeerIdentity {
                            mismatch: IdentityMismatch::NotValidForName(detail),
                            ..
                        })),
                    ) => {
                        assert!(detail.contains("pinned.test"), "{context}: {detail}");
                    }
                    (Hold::Observe, Ok(HandshakeKind::Full)) => assert_eq!(
                        observed.peer_identities(),
                        Some(vec![service_identity(IMPOSTOR)]),
                        "{context}: the observation names the second server"
                    ),
                    (_, other) => panic!("{context}: the second server got {other:?}"),
                }
                assert!(
                    matches!(connect(&config, pinned).await, Ok(HandshakeKind::Full)),
                    "{context}: reconnecting to the first server is a full handshake"
                );
            }
        }
    }

    #[tokio::test]
    async fn an_unpinned_client_still_resumes() {
        for version in VERSIONS {
            let (root, ca) = authority();
            let server = serve(&root, PINNED, version, ServerSessionMemoryCache::new(16)).await;
            let (config, _) = client(&ca, None);

            for expected in [HandshakeKind::Full, HandshakeKind::Resumed] {
                let kind = connect(&config, server)
                    .await
                    .expect("the server is accepted");
                assert_eq!(kind, expected, "{version:?}");
            }
        }
    }
}
