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

use std::path::Path;
use std::path::PathBuf;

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
use time::Duration;
use time::OffsetDateTime;

pub(crate) const SERVER_NAME: &str = "nativeclient_example_server";
pub(crate) const CLIENT_NAME: &str = "nativeclient_example_client";

pub(crate) fn spiffe_id(name: &str) -> String {
    format!("spiffe://example.org/{name}")
}

pub(crate) struct Certificates {
    pub(crate) ca: PathBuf,
    pub(crate) server_cert: PathBuf,
    pub(crate) server_key: PathBuf,
    pub(crate) client_cert: PathBuf,
    pub(crate) client_key: PathBuf,
}

impl Certificates {
    pub(crate) fn in_directory(directory: &Path) -> Self {
        Certificates {
            ca: directory.join("ca.pem"),
            server_cert: directory.join("server.crt"),
            server_key: directory.join("server.key"),
            client_cert: directory.join("client.crt"),
            client_key: directory.join("client.key"),
        }
    }

    pub(crate) fn mint(&self) -> Result<()> {
        let authority = CertifiedIssuer::self_signed(authority_params(), KeyPair::generate()?)
            .context("minting the CA")?;
        let (server_cert, server_key) =
            leaf(&authority, SERVER_NAME, ExtendedKeyUsagePurpose::ServerAuth)?;
        let (client_cert, client_key) =
            leaf(&authority, CLIENT_NAME, ExtendedKeyUsagePurpose::ClientAuth)?;
        for (path, contents) in self.files().into_iter().zip([
            authority.pem(),
            server_cert,
            server_key,
            client_cert,
            client_key,
        ]) {
            std::fs::write(path, contents)
                .with_context(|| format!("writing {}", path.display()))?;
        }
        Ok(())
    }

    pub(crate) fn files(&self) -> [&Path; 5] {
        [
            &self.ca,
            &self.server_cert,
            &self.server_key,
            &self.client_cert,
            &self.client_key,
        ]
    }
}

fn validity() -> (OffsetDateTime, OffsetDateTime) {
    let now = OffsetDateTime::now_utc();
    (now - Duration::days(1), now + Duration::days(30))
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
        .push(DnType::CommonName, "nativeclient example CA");
    params.not_before = not_before;
    params.not_after = not_after;
    params
}

fn leaf(
    issuer: &Issuer<'_, KeyPair>,
    name: &str,
    purpose: ExtendedKeyUsagePurpose,
) -> Result<(String, String)> {
    let (not_before, not_after) = validity();
    let mut params = CertificateParams::default();
    params.subject_alt_names = vec![SanType::URI(Ia5String::try_from(spiffe_id(name))?)];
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
