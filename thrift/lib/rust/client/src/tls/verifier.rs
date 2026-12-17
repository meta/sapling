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

use std::fmt::Debug;
use std::net::IpAddr;
use std::sync::Arc;

use rustls::DigitallySignedStruct;
use rustls::Error;
use rustls::OtherError;
use rustls::RootCertStore;
use rustls::SignatureScheme;
use rustls::client::danger::HandshakeSignatureValid;
use rustls::client::danger::ServerCertVerified;
use rustls::client::danger::ServerCertVerifier;
use rustls::client::verify_server_cert_signed_by_trust_anchor;
use rustls::client::verify_server_name;
use rustls::crypto::CryptoProvider;
use rustls::pki_types::CertificateDer;
use rustls::pki_types::ServerName;
use rustls::pki_types::UnixTime;
use rustls::server::ParsedCertificate;
use x509_parser::asn1_rs::Oid;
use x509_parser::asn1_rs::oid;
use x509_parser::certificate::X509CertificateParser;
use x509_parser::extensions::GeneralName;
use x509_parser::nom::Parser;

use crate::builder::Transport;
use crate::error::IdentityMismatch;
use crate::error::SecurityError;
use crate::io::Endpoint;
use crate::tls::ClientAuth;
use crate::tls::HandshakeHandle;
use crate::tls::HandshakeRecorder;
use crate::tls::PeerVerification;
use crate::tls::builder::Check;
use crate::tls::identity::PeerContext;
use crate::tls::identity::PeerIdentityReader;

/// Accepts a peer on the strength of the ACL identities its certificate
/// carries, the way `ServiceIdentityCertificateVerifier` does in C++.
#[derive(Debug)]
pub(crate) struct IdentityVerifier<I> {
    roots: Arc<RootCertStore>,
    provider: Arc<CryptoProvider>,
    expected: Vec<I>,
    name: Option<ServerName<'static>>,
    peer_identity: Check,
    reader: Option<Arc<dyn PeerIdentityReader<I>>>,
    endpoint: Endpoint,
    transport: Transport,
    observed: Option<HandshakeHandle<I>>,
}

impl<I: PartialEq> IdentityVerifier<I> {
    pub(crate) fn new(
        roots: Arc<RootCertStore>,
        provider: Arc<CryptoProvider>,
        verification: PeerVerification<I>,
        observed: Option<HandshakeHandle<I>>,
    ) -> Self {
        IdentityVerifier {
            roots,
            provider,
            expected: verification.expected,
            name: verification.name,
            peer_identity: verification.peer_identity,
            reader: verification.reader,
            endpoint: verification.endpoint,
            transport: verification.transport,
            observed,
        }
    }

    /// C++ pins with `IdentityVerificationMode::ANY` by default
    /// (`bridge.cpp:437-446`, `identity_verification.cpp:35-36`), so one match
    /// out of the expected set is enough.
    fn accepts(&self, presented: &[I]) -> bool {
        self.expected.iter().any(|want| presented.contains(want))
    }

    /// Whether the peer is being held to an identity, as opposed to merely
    /// being asked who it is.
    fn pinning(&self) -> bool {
        self.peer_identity == Check::Enforce && !self.expected.is_empty()
    }

    /// Whether this verifier does more than validate the chain. rustls does
    /// not call the verifier when it resumes a session, and a server holding
    /// the session's secrets resumes it whatever certificate it would present,
    /// so a pin, a name or an observation only holds on a full handshake.
    pub(crate) fn needs_full_handshakes(&self) -> bool {
        self.pinning() || self.name.is_some() || self.observed.is_some()
    }
}

impl<I: Clone + Debug + PartialEq + Send + Sync + 'static> ServerCertVerifier
    for IdentityVerifier<I>
{
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        let certificate = ParsedCertificate::try_from(end_entity)?;
        verify_server_cert_signed_by_trust_anchor(
            &certificate,
            &self.roots,
            intermediates,
            now,
            self.provider.signature_verification_algorithms.all,
        )?;

        if let Some(name) = &self.name {
            verify_server_name(&certificate, name)?;
        }

        if self.pinning() {
            let presented = self
                .reader
                .as_ref()
                .map(|reader| reader.peer_identities(end_entity))
                .transpose()
                .map_err(|error| mismatch(IdentityMismatch::NamesNobody(error.to_string())))?;

            if !self.accepts(presented.as_deref().unwrap_or_default()) {
                return Err(mismatch(IdentityMismatch::NotExpected {
                    presented: self.reader.as_ref().zip(presented.as_ref()).map_or_default(
                        |(reader, presented)| {
                            presented.iter().map(|id| reader.describe(id)).collect()
                        },
                    ),
                    expected: self.expected.len(),
                }));
            }
        }

        if let Some(reader) = &self.reader {
            reader
                .verify_peer(&PeerContext {
                    leaf: end_entity,
                    endpoint: &self.endpoint,
                    transport: &self.transport,
                    expected_identities: &self.expected,
                    peer_identity: self.peer_identity,
                })
                .map_err(|source| {
                    Error::Other(OtherError(Arc::new(SecurityError::PeerVerification {
                        endpoint: self.endpoint.clone(),
                        source: Arc::from(source),
                    })))
                })?;
        }

        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// mirrors OpenSSL's `OBJ_nid2sn`
static SHORT_NAMES: [(Oid<'static>, &str); 27] = [
    (oid!(2.5.4.3), "CN"),
    (oid!(2.5.4.4), "SN"),
    (oid!(2.5.4.5), "serialNumber"),
    (oid!(2.5.4.6), "C"),
    (oid!(2.5.4.7), "L"),
    (oid!(2.5.4.8), "ST"),
    (oid!(2.5.4.9), "street"),
    (oid!(2.5.4.10), "O"),
    (oid!(2.5.4.11), "OU"),
    (oid!(2.5.4.12), "title"),
    (oid!(2.5.4.13), "description"),
    (oid!(2.5.4.15), "businessCategory"),
    (oid!(2.5.4.17), "postalCode"),
    (oid!(2.5.4.41), "name"),
    (oid!(2.5.4.42), "GN"),
    (oid!(2.5.4.43), "initials"),
    (oid!(2.5.4.44), "generationQualifier"),
    (oid!(2.5.4.45), "x500UniqueIdentifier"),
    (oid!(2.5.4.46), "dnQualifier"),
    (oid!(2.5.4.65), "pseudonym"),
    (oid!(2.5.4.97), "organizationIdentifier"),
    (oid!(1.2.840.113549.1.9.1), "emailAddress"),
    (oid!(0.9.2342.19200300.100.1.1), "UID"),
    (oid!(0.9.2342.19200300.100.1.25), "DC"),
    (oid!(1.3.6.1.4.1.311.60.2.1.1), "jurisdictionL"),
    (oid!(1.3.6.1.4.1.311.60.2.1.2), "jurisdictionST"),
    (oid!(1.3.6.1.4.1.311.60.2.1.3), "jurisdictionC"),
];

impl<I: Clone + Debug + PartialEq + Send + Sync + 'static> HandshakeRecorder
    for IdentityVerifier<I>
{
    fn completed(
        &self,
        leaf: Option<&CertificateDer<'_>>,
        alpn: Option<Vec<u8>>,
        client_auth: ClientAuth,
    ) {
        let Some(slot) = &self.observed else {
            return;
        };
        let identities = self
            .reader
            .as_ref()
            .zip(leaf)
            .map(|(reader, leaf)| reader.peer_identities(leaf).unwrap_or_default());
        let subject = leaf.and_then(subject_of);
        let names = leaf.map_or_default(names_of);
        slot.record(|seen| {
            seen.completed = true;
            seen.identities = identities;
            seen.subject = subject;
            seen.names = names;
            seen.client_auth = client_auth;
            seen.alpn = alpn;
        });
    }
}

/// The certificate's subject rendered `CN=...,O=...`, in the order the
/// certificate carries it.
fn subject_of(certificate: &CertificateDer<'_>) -> Option<String> {
    let (_, certificate) = X509CertificateParser::new()
        .with_deep_parse_extensions(false)
        .parse(certificate.as_ref())
        .ok()?;
    let rendered = certificate
        .subject()
        .iter_attributes()
        .filter_map(|entry| {
            let (_, key) = SHORT_NAMES
                .iter()
                .find(|(oid, _)| oid == entry.attr_type())?;
            let value = entry.as_str().ok()?;
            Some(format!("{key}={value}"))
        })
        .collect::<Vec<_>>()
        .join(",");
    (!rendered.is_empty()).then_some(rendered)
}

fn names_of(certificate: &CertificateDer<'_>) -> Vec<String> {
    let Ok((_, certificate)) = x509_parser::parse_x509_certificate(certificate.as_ref()) else {
        return Vec::new();
    };
    let Ok(Some(names)) = certificate.subject_alternative_name() else {
        return Vec::new();
    };
    names
        .value
        .general_names
        .iter()
        .filter_map(|name| match name {
            GeneralName::DNSName(name) => Some((*name).to_owned()),
            GeneralName::IPAddress(octets) => <[u8; 4]>::try_from(*octets)
                .map(IpAddr::from)
                .or_else(|_| <[u8; 16]>::try_from(*octets).map(IpAddr::from))
                .ok()
                .map(|address| address.to_string()),
            _ => None,
        })
        .collect()
}

fn mismatch(mismatch: IdentityMismatch) -> Error {
    Error::Other(OtherError(Arc::new(mismatch)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_match_out_of_the_expected_set_is_enough() {
        let subject = IdentityVerifier::new(
            Arc::new(RootCertStore::empty()),
            crate::tls::crypto_provider(),
            PeerVerification {
                expected: vec!["SERVICE_IDENTITY:a", "TIER:b"],
                peer_identity: Check::Enforce,
                name: None,
                reader: None,
                endpoint: Endpoint::Inet(std::net::SocketAddr::from(([127, 0, 0, 1], 0))),
                transport: Transport::Rocket,
            },
            None,
        );
        assert!(subject.accepts(&["TIER:b"]));
        assert!(subject.accepts(&["MACHINE:z", "SERVICE_IDENTITY:a"]));
        assert!(!subject.accepts(&["SERVICE_IDENTITY:b"]));
        assert!(!subject.accepts(&[]));
    }
}

#[cfg(test)]
mod certificate_name_tests {
    use rcgen::BasicConstraints;
    use rcgen::CertificateParams;
    use rcgen::CertifiedIssuer;
    use rcgen::IsCa;
    use rcgen::KeyPair;

    use super::*;

    fn roots_and_leaf() -> (Arc<RootCertStore>, CertificateDer<'static>) {
        let mut root = CertificateParams::default();
        root.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let root = CertifiedIssuer::self_signed(root, KeyPair::generate().expect("a root key"))
            .expect("the root signs itself");
        let leaf = CertificateParams::new(["localhost".to_owned(), "127.0.0.1".to_owned()])
            .expect("both names fit a SAN")
            .signed_by(&KeyPair::generate().expect("a leaf key"), &root)
            .expect("the root signs the leaf")
            .der()
            .clone();
        let mut roots = RootCertStore::empty();
        roots
            .add(root.der().clone())
            .expect("the root is a trust anchor");
        (Arc::new(roots), leaf)
    }

    #[test]
    fn without_a_reader_the_subject_is_observed_but_no_identities() {
        let (roots, leaf) = roots_and_leaf();
        let observed = HandshakeHandle::<std::convert::Infallible>::default();
        let verifier = IdentityVerifier::new(
            roots,
            crate::tls::crypto_provider(),
            PeerVerification {
                expected: Vec::new(),
                peer_identity: Check::Observe,
                name: None,
                reader: None,
                endpoint: Endpoint::Inet(std::net::SocketAddr::from(([127, 0, 0, 1], 0))),
                transport: Transport::Rocket,
            },
            Some(observed.clone()),
        );
        verifier
            .verify_server_cert(
                &leaf,
                &[],
                &ServerName::try_from("unused.invalid").expect("a DNS name"),
                &[],
                UnixTime::now(),
            )
            .expect("the root signed the leaf");
        verifier.completed(Some(&leaf), None, ClientAuth::NotRequested);
        let seen = observed.observation().expect("the handshake completed");
        assert!(seen.identities.is_none());
        assert_eq!(seen.subject.as_deref(), Some("CN=rcgen self signed cert"));
    }

    #[test]
    fn certificate_name_is_opt_in_and_checked_even_without_an_identity_pin() {
        let (roots, leaf) = roots_and_leaf();
        for (name, allowed) in [
            (None, true),
            (Some("localhost"), true),
            (Some("127.0.0.1"), true),
            (Some("other.invalid"), false),
            (Some("127.0.0.2"), false),
        ] {
            let verifier = IdentityVerifier::new(
                roots.clone(),
                crate::tls::crypto_provider(),
                PeerVerification {
                    expected: Vec::<std::convert::Infallible>::new(),
                    peer_identity: Check::Observe,
                    name: name.map(|s| ServerName::try_from(s.to_owned()).unwrap()),
                    reader: None,
                    endpoint: Endpoint::Inet(std::net::SocketAddr::from(([127, 0, 0, 1], 0))),
                    transport: Transport::Rocket,
                },
                None,
            );
            let result = verifier.verify_server_cert(
                &leaf,
                &[],
                &ServerName::try_from("unused.invalid").unwrap(),
                &[],
                UnixTime::now(),
            );
            assert_eq!(result.is_ok(), allowed, "name={name:?}: {result:?}");
        }
    }
}
