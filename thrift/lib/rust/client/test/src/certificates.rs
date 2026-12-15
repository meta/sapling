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

//! The certificates the TLS half of the suite runs on.
//!
//! Minted into a temporary directory at run time rather than checked in, so
//! there is no fixture to rotate and no expiry to trip over.

use anyhow::Context;
use anyhow::Result;
use rcgen::BasicConstraints;
use rcgen::CertificateParams;
use rcgen::CertifiedIssuer;
use rcgen::DnType;
use rcgen::ExtendedKeyUsagePurpose;
use rcgen::IsCa;
use rcgen::Issuer;
use rcgen::KeyPair;
use rcgen::KeyUsagePurpose;
use rcgen::SanType;
use rcgen::string::Ia5String;
use tempfile::TempDir;
use time::Duration;
use time::OffsetDateTime;

pub(crate) const SERVER_NAME: &str = "nativeclient_test_server";
pub(crate) const CLIENT_NAME: &str = "nativeclient_test_client";
/// The subject of the leaf that names nobody. A certificate from a public CA
/// looks like this to Meta's readers: a name, and no identity anywhere.
pub(crate) const UNNAMED_SERVER_NAME: &str = "nativeclient-test.example.com";

pub(crate) fn identity(name: &str) -> String {
    format!("spiffe://example.org/{name}")
}

/// A CA and the two leaves it signs, in a directory that lives exactly as long
/// as this value.
pub(crate) struct Certificates {
    directory: TempDir,
}

impl Certificates {
    pub(crate) fn mint() -> Result<Self> {
        let authority = CertifiedIssuer::self_signed(authority_params(), KeyPair::generate()?)
            .context("minting the test CA")?;
        let minted = Certificates {
            directory: tempfile::tempdir().context("a directory for the test certificates")?,
        };

        let (server_cert, server_key) =
            leaf(&authority, SERVER_NAME, ExtendedKeyUsagePurpose::ServerAuth)?;
        let (client_cert, client_key) =
            leaf(&authority, CLIENT_NAME, ExtendedKeyUsagePurpose::ClientAuth)?;
        let (unnamed_cert, unnamed_key) = unnamed_leaf(&authority)?;
        for (path, contents) in [
            (minted.ca(), authority.pem()),
            (minted.server_cert(), server_cert),
            (minted.server_key(), server_key),
            (minted.client_cert(), client_cert),
            (minted.client_key(), client_key),
            (minted.unnamed_server_cert(), unnamed_cert),
            (minted.unnamed_server_key(), unnamed_key),
        ] {
            std::fs::write(&path, contents).with_context(|| format!("writing {path}"))?;
        }
        Ok(minted)
    }

    pub(crate) fn ca(&self) -> String {
        self.file("ca.pem")
    }

    pub(crate) fn server_cert(&self) -> String {
        self.file("server.crt")
    }

    pub(crate) fn server_key(&self) -> String {
        self.file("server.key")
    }

    pub(crate) fn client_cert(&self) -> String {
        self.file("client.crt")
    }

    pub(crate) fn client_key(&self) -> String {
        self.file("client.key")
    }

    pub(crate) fn unnamed_server_cert(&self) -> String {
        self.file("unnamed_server.crt")
    }

    pub(crate) fn unnamed_server_key(&self) -> String {
        self.file("unnamed_server.key")
    }

    fn file(&self, name: &str) -> String {
        self.directory.path().join(name).display().to_string()
    }
}

/// Yesterday until two years out. Explicit because rcgen's default runs to
/// 4096, and a `notAfter` past 2262 overflows the nanosecond timestamps Meta's
/// certificate handling converts into, which aborts the process under `UBSan`.
fn validity() -> (OffsetDateTime, OffsetDateTime) {
    let now = OffsetDateTime::now_utc();
    (now - Duration::days(1), now + Duration::days(730))
}

fn authority_params() -> CertificateParams {
    let (not_before, not_after) = validity();
    let mut params = CertificateParams::default();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.key_usages = vec![
        KeyUsagePurpose::DigitalSignature,
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::CrlSign,
    ];
    params
        .distinguished_name
        .push(DnType::CommonName, "nativeclient test CA");
    params.not_before = not_before;
    params.not_after = not_after;
    params
}

/// A leaf with a DNS name and nothing else: no URI, so both clients' identity
/// readers come away with nothing. This is the shape of a certificate from a
/// public CA, which is what a www-hosted thrift server or a shared proxy presents.
fn unnamed_leaf(issuer: &Issuer<'_, KeyPair>) -> Result<(String, String)> {
    let (not_before, not_after) = validity();
    let mut params = CertificateParams::default();
    params.subject_alt_names = vec![SanType::DnsName(Ia5String::try_from(UNNAMED_SERVER_NAME)?)];
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    params.use_authority_key_identifier_extension = true;
    params
        .distinguished_name
        .push(DnType::CommonName, UNNAMED_SERVER_NAME);
    params.not_before = not_before;
    params.not_after = not_after;

    let key = KeyPair::generate()?;
    let certificate = params
        .signed_by(&key, issuer)
        .context("minting the certificate that names nobody")?;
    Ok((certificate.pem(), key.serialize_pem()))
}

fn leaf(
    issuer: &Issuer<'_, KeyPair>,
    name: &str,
    purpose: ExtendedKeyUsagePurpose,
) -> Result<(String, String)> {
    let (not_before, not_after) = validity();
    let mut params = CertificateParams::default();
    params.subject_alt_names = vec![SanType::URI(Ia5String::try_from(identity(name))?)];
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = vec![purpose];
    params.use_authority_key_identifier_extension = true;
    params.distinguished_name.push(DnType::CommonName, name);
    params.not_before = not_before;
    params.not_after = not_after;

    let key = KeyPair::generate()?;
    let certificate = params
        .signed_by(&key, issuer)
        .with_context(|| format!("minting a certificate for {name}"))?;
    Ok((certificate.pem(), key.serialize_pem()))
}
