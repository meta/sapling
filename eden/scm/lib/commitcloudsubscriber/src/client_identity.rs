/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Client TLS identity for the legacy InternGraph poller.
//!
//! InternGraph rejects requests that present no client certificate (mTLS
//! enforcement), so the poller presents the same ambient identity the remote
//! config loader uses for its direct InternGraph calls.

#[cfg(feature = "fb")]
use std::path::Path;
use std::time::Duration;

#[cfg(feature = "fb")]
use anyhow::Context;
#[cfg(feature = "fb")]
use anyhow::Result;
#[cfg(feature = "fb")]
use anyhow::anyhow;
#[cfg(feature = "fb")]
use anyhow::bail;
#[cfg(feature = "fb")]
use log::info;
#[cfg(feature = "fb")]
use log::warn;
use reqwest::ClientBuilder;
#[cfg(feature = "fb")]
use reqwest::Identity;
#[cfg(feature = "fb")]
use x509_parser::pem::Pem;

/// Whether the legacy poller should present a client certificate. Corp
/// machines reach InternGraph through x2p, which already authenticates the
/// connection with its own certificate, so their polling is left unchanged;
/// every other network calls InternGraph directly and needs one.
pub(crate) fn wants_client_cert(enabled: bool, corp: bool) -> bool {
    enabled && !corp
}

/// The longest a polling client is kept before it is rebuilt, so a certificate
/// rotated on disk is picked up even while polls keep succeeding.
pub(crate) const MAX_CLIENT_AGE: Duration = Duration::from_secs(60 * 60);
/// How long before the presented certificate expires the client is rebuilt.
const EXPIRY_MARGIN: Duration = Duration::from_secs(5 * 60);
/// Lower bound on the rebuild interval, so a certificate about to expire does
/// not rebuild the client on every poll.
const MIN_CLIENT_AGE: Duration = Duration::from_secs(30);

/// How long a client presenting a certificate that expires in
/// `time_to_expiration` (`None` when no certificate is presented) may be kept.
/// A pooled connection can be re-established at any time, and it presents the
/// certificate loaded when the client was built, so the client must be rebuilt
/// before that certificate expires.
pub(crate) fn rebuild_after(time_to_expiration: Option<Duration>) -> Duration {
    time_to_expiration
        .map_or(MAX_CLIENT_AGE, |remaining| {
            remaining.saturating_sub(EXPIRY_MARGIN).min(MAX_CLIENT_AGE)
        })
        .max(MIN_CLIENT_AGE)
}

/// Configure `builder` to present the local client identity and the standard
/// InternGraph user agent. Without a usable identity the client connects
/// without a certificate, as it did before, and a warning is logged.
///
/// Also returns how long the built client may be kept (see [`rebuild_after`]).
#[cfg(feature = "fb")]
pub(crate) async fn with_client_identity(
    builder: ClientBuilder,
    sid: &str,
) -> (ClientBuilder, Duration) {
    // The fleet issues EC keys, which native-tls cannot import on macOS or
    // Windows; rustls reads them on every platform.
    let builder = builder
        .tls_backend_rustls()
        .user_agent(interngraph_user_agent::user_agent("scm_daemon"));

    let Some((cert_path, key_path)) = remote_loader::resolve_client_identity() else {
        warn!("{sid} No local client certificate found; polling without one");
        return (builder, rebuild_after(None));
    };
    match load_identity(&cert_path, &key_path).await {
        Ok((identity, time_to_expiration)) => {
            info!(
                "{sid} Presenting client certificate {}",
                cert_path.display()
            );
            (
                builder.identity(identity),
                rebuild_after(Some(time_to_expiration)),
            )
        }
        Err(err) => {
            warn!("{sid} Polling without a client certificate: {err:#}");
            (builder, rebuild_after(None))
        }
    }
}

#[cfg(not(feature = "fb"))]
pub(crate) async fn with_client_identity(
    builder: ClientBuilder,
    _sid: &str,
) -> (ClientBuilder, Duration) {
    (builder, rebuild_after(None))
}

/// Load a PEM client identity and the time left before its leaf certificate
/// expires. `cert_path` and `key_path` may name the same combined file. A leaf
/// certificate outside its validity period is an error: servers answer an
/// expired client certificate with a fatal TLS alert, which is worse than
/// presenting none.
#[cfg(feature = "fb")]
async fn load_identity(cert_path: &Path, key_path: &Path) -> Result<(Identity, Duration)> {
    let cert = tokio::fs::read(cert_path)
        .await
        .with_context(|| format!("reading client certificate {}", cert_path.display()))?;
    let Some(time_to_expiration) = leaf_time_to_expiration(&cert)
        .with_context(|| format!("parsing client certificate {}", cert_path.display()))?
    else {
        bail!(
            "client certificate {} is expired or not yet valid",
            cert_path.display()
        );
    };
    let pem = if key_path == cert_path {
        cert
    } else {
        let key = tokio::fs::read(key_path)
            .await
            .with_context(|| format!("reading client key {}", key_path.display()))?;
        [cert, b"\n".to_vec(), key].concat()
    };
    let identity = Identity::from_pem(&pem)
        .with_context(|| format!("loading client identity {}", cert_path.display()))?;
    Ok((identity, time_to_expiration))
}

/// The time left before the first certificate in `pem`, the leaf, expires, or
/// `None` when it is not valid now.
#[cfg(feature = "fb")]
fn leaf_time_to_expiration(pem: &[u8]) -> Result<Option<Duration>> {
    let leaf = Pem::iter_from_buffer(pem)
        .filter_map(|section| section.ok())
        .find(|section| section.label == "CERTIFICATE")
        .context("no certificate found")?;
    let cert = leaf
        .parse_x509()
        .map_err(|err| anyhow!("invalid certificate: {err}"))?;
    Ok(cert
        .validity()
        .time_to_expiration()
        .and_then(|remaining| Duration::try_from(remaining).ok()))
}

#[cfg(all(test, feature = "fb"))]
mod tests {
    use std::path::PathBuf;

    use rcgen::CertificateParams;
    use rcgen::CertifiedKey;
    use rcgen::KeyPair;
    use rcgen::date_time_ymd;
    use rcgen::generate_simple_self_signed;

    use super::*;

    /// A self-signed certificate with an ECDSA P-256 key, the key type the
    /// fleet issues.
    fn self_signed() -> CertifiedKey<KeyPair> {
        generate_simple_self_signed(vec!["localhost".to_string()])
            .expect("should generate a self-signed test certificate")
    }

    fn write(dir: &Path, name: &str, contents: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, contents).expect("should write test PEM");
        path
    }

    fn build_client(identity: Identity) -> reqwest::Result<reqwest::Client> {
        reqwest::Client::builder()
            .tls_backend_rustls()
            .identity(identity)
            .build()
    }

    #[tokio::test]
    async fn loads_a_combined_pem_with_the_key_first_or_last() -> Result<()> {
        let CertifiedKey { cert, signing_key } = self_signed();
        let dir = tempfile::tempdir()?;
        for (name, contents) in [
            ("key_first.pem", signing_key.serialize_pem() + &cert.pem()),
            ("cert_first.pem", cert.pem() + &signing_key.serialize_pem()),
        ] {
            let path = write(dir.path(), name, &contents);
            build_client(load_identity(&path, &path).await?.0)?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn loads_a_separate_cert_and_key() -> Result<()> {
        let CertifiedKey { cert, signing_key } = self_signed();
        let dir = tempfile::tempdir()?;
        let cert_path = write(dir.path(), "cert.pem", &cert.pem());
        let key_path = write(dir.path(), "key.pem", &signing_key.serialize_pem());
        build_client(load_identity(&cert_path, &key_path).await?.0)?;
        Ok(())
    }

    #[tokio::test]
    async fn rejects_a_pem_without_a_key() -> Result<()> {
        let CertifiedKey { cert, .. } = self_signed();
        let dir = tempfile::tempdir()?;
        let path = write(dir.path(), "cert_only.pem", &cert.pem());
        assert!(
            load_identity(&path, &path).await.is_err(),
            "a certificate without a key is not an identity"
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_missing_key_file_is_an_error() -> Result<()> {
        let CertifiedKey { cert, .. } = self_signed();
        let dir = tempfile::tempdir()?;
        let cert_path = write(dir.path(), "cert.pem", &cert.pem());
        assert!(
            load_identity(&cert_path, &dir.path().join("missing-key.pem"))
                .await
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn the_client_is_rebuilt_hourly_and_before_the_certificate_expires() {
        let hours = |h: u64| Duration::from_secs(h * 60 * 60);
        let minutes = |m: u64| Duration::from_secs(m * 60);
        assert_eq!(
            rebuild_after(None),
            MAX_CLIENT_AGE,
            "no certificate: hourly"
        );
        assert_eq!(rebuild_after(Some(hours(24 * 30))), MAX_CLIENT_AGE);
        assert_eq!(
            rebuild_after(Some(minutes(45))),
            minutes(40),
            "five minutes before a certificate that expires within the hour"
        );
        assert_eq!(
            rebuild_after(Some(minutes(2))),
            MIN_CLIENT_AGE,
            "not on every poll, even right before expiry"
        );
    }

    #[tokio::test]
    async fn reports_the_time_left_on_the_leaf_certificate() -> Result<()> {
        let signing_key = KeyPair::generate()?;
        let mut params = CertificateParams::new(vec!["localhost".to_string()])?;
        let now = time::OffsetDateTime::now_utc();
        params.not_before = now - time::Duration::hours(1);
        params.not_after = now + time::Duration::hours(2);
        let cert = params.self_signed(&signing_key)?;
        let dir = tempfile::tempdir()?;
        let path = write(
            dir.path(),
            "two_hours.pem",
            &(cert.pem() + &signing_key.serialize_pem()),
        );
        let (_, remaining) = load_identity(&path, &path).await?;
        assert!(
            remaining > Duration::from_secs(110 * 60) && remaining <= Duration::from_secs(120 * 60),
            "about two hours left, got {remaining:?}"
        );
        Ok(())
    }

    #[test]
    fn only_non_corp_hosts_present_a_client_cert() {
        assert!(wants_client_cert(true, false), "prod, lab and cloud hosts");
        assert!(
            !wants_client_cert(true, true),
            "corp machines go through x2p, which authenticates the connection"
        );
        assert!(!wants_client_cert(false, false), "the TOML opt-out wins");
        assert!(!wants_client_cert(false, true));
    }

    #[tokio::test]
    async fn rejects_an_expired_certificate() -> Result<()> {
        let signing_key = KeyPair::generate()?;
        let mut params = CertificateParams::new(vec!["localhost".to_string()])?;
        params.not_before = date_time_ymd(2020, 1, 1);
        params.not_after = date_time_ymd(2021, 1, 1);
        let cert = params.self_signed(&signing_key)?;
        let dir = tempfile::tempdir()?;
        let path = write(
            dir.path(),
            "expired.pem",
            &(cert.pem() + &signing_key.serialize_pem()),
        );
        let err = load_identity(&path, &path)
            .await
            .expect_err("an expired certificate must not be presented");
        assert!(
            format!("{err:#}").contains("expired or not yet valid"),
            "unexpected error: {err:#}"
        );
        Ok(())
    }
}
