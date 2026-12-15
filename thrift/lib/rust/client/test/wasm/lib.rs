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

//! nativeclient built for WebAssembly, for `e2e_test` to run under Node.
//!
//! [`smoke`] makes one of every kind of call but passing file descriptors,
//! which Node cannot do, and stops at the first wrong answer. A pass says the
//! runtime underneath works: tasks, timers, randomness, files, the environment,
//! and Node's sockets, TCP and unix, read big and small, in the clear and over
//! TLS.

use std::net::Ipv6Addr;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use anyhow::anyhow;
use anyhow::ensure;
use fbthrift::CompactProtocol;
use futures::StreamExt;
use nativeclient::CertificatePaths;
use nativeclient::ChannelBuilder;
use nativeclient::ChannelDefaults;
use nativeclient::ClientAuth;
use nativeclient::DefaultCa;
use nativeclient::NativeChannel;
use nativeclient::Observed;
use nativeclient::PeerIdentityReader;
use nativeclient::SetSecurity;
use nativeclient::Tls;
use nativeclient::TlsBuilder;
use nativeclient::TlsDefaults;
use nativeclient::TlsFile;
use nativeclient::Transport;
use nativeclient::native_channel_builder::Empty;
use nativeclient::native_channel_builder::IsComplete;
use nativeclient::native_channel_builder::SetConnTimeout;
use nativeclient::native_channel_builder::SetMayBePlaintext;
use nativeclient::native_channel_builder::SetRecvTimeout;
use nativeclient::tls_builder;
use nativeclient_test_clients::NativeClientTestExt;
use nativeclient_test_clients::errors::native_client_test::ThrowDeclaredError;
use rustls::pki_types::CertificateDer;
use wasm_bindgen::prelude::*;
use x509_parser::extensions::GeneralName;

/// Big enough to arrive in many reads, and to pause and resume the socket.
const BIG: i64 = 5 * 1024 * 1024;

/// `Cpp2ConnContext::TransportType`, as `clientType()` reports it.
const HEADER_TRANSPORT: i32 = 0;
const ROCKET_TRANSPORT: i32 = 1;
const HTTP2_TRANSPORT: i32 = 2;

/// The identity `certificates.rs` names the server with.
const SERVER_NAME: &str = "nativeclient_test_server";

/// Where the test servers listen, and the certificates the TLS one trusts.
struct Servers {
    plain: SocketAddr,
    unix: String,
    secure: SocketAddr,
    cert: String,
    key: String,
    ca: String,
}

/// Calls the plaintext test server on `[::1]:plain` and at `unix`, and the TLS
/// one on `[::1]:secure` presenting `cert` and `key` and trusting `ca`, and
/// resolves to what was checked, a line each.
///
/// # Errors
///
/// Rejects with the first thing that was wrong.
#[wasm_bindgen]
pub async fn smoke(
    plain: u16,
    unix: String,
    secure: u16,
    cert: String,
    key: String,
    ca: String,
) -> Result<String, JsValue> {
    let servers = Servers {
        plain: SocketAddr::from((Ipv6Addr::LOCALHOST, plain)),
        unix,
        secure: SocketAddr::from((Ipv6Addr::LOCALHOST, secure)),
        cert,
        key,
        ca,
    };
    let mut checked = Vec::new();
    match run(&servers, &mut checked).await {
        Ok(()) => Ok(checked.join("\n")),
        Err(error) => Err(JsValue::from_str(&format!(
            "{error:#}\nafter checking:\n{}",
            checked.join("\n")
        ))),
    }
}

#[derive(Debug)]
struct SanUris;

impl PeerIdentityReader<String> for SanUris {
    fn peer_identities(&self, leaf: &CertificateDer<'_>) -> Result<Vec<String>> {
        let (_, certificate) =
            x509_parser::parse_x509_certificate(leaf).map_err(|error| anyhow!("{error}"))?;
        let uris: Vec<String> = certificate
            .subject_alternative_name()?
            .into_iter()
            .flat_map(|names| names.value.general_names.iter())
            .filter_map(|name| match name {
                GeneralName::URI(uri) => Some((*uri).to_owned()),
                _ => None,
            })
            .collect();
        ensure!(
            !uris.is_empty(),
            "no URI among its subject alternative names"
        );
        Ok(uris)
    }
}

struct BySanUri;

impl ChannelDefaults for BySanUri {
    type Identity = String;
    type Ca = DefaultCa;

    fn identity_reader() -> Option<Arc<dyn PeerIdentityReader<String>>> {
        Some(Arc::new(SanUris))
    }

    fn tls(_: &Transport) -> TlsDefaults {
        TlsDefaults {
            ca: TlsFile {
                env: &["THRIFT_TLS_CL_CA_PATH"],
                path: None,
            },
            ..TlsDefaults::default()
        }
    }
}

type NativeChannelBuilder<S = Empty> = ChannelBuilder<BySanUri, S>;

fn settings(builder: NativeChannelBuilder) -> NativeChannelBuilder<SetConnTimeout> {
    builder.conn_timeout(Duration::from_secs(5))
}

fn builder(
    address: SocketAddr,
) -> NativeChannelBuilder<SetMayBePlaintext<SetSecurity<SetRecvTimeout<SetConnTimeout>>>> {
    settings(NativeChannelBuilder::from_sock_addr(address))
        .recv_timeout(Duration::from_secs(30))
        .plaintext()
}

fn tls_channel(servers: &Servers) -> NativeChannelBuilder<SetRecvTimeout<SetConnTimeout>> {
    settings(NativeChannelBuilder::from_sock_addr(servers.secure))
        .recv_timeout(Duration::from_secs(30))
}

fn tls(servers: &Servers, ca_path: &str) -> TlsBuilder<String, tls_builder::SetCertificatePaths> {
    Tls::builder().certificate_paths(CertificatePaths {
        cert_path: servers.cert.clone(),
        key_path: servers.key.clone(),
        ca_path: ca_path.to_owned(),
    })
}

fn client<S: IsComplete>(
    builder: NativeChannelBuilder<S>,
) -> Result<Arc<dyn NativeClientTestExt<NativeChannel<String>>>> {
    Ok(<dyn NativeClientTestExt<NativeChannel<String>>>::new(
        CompactProtocol,
        builder.build_channel()?,
    ))
}

fn identity(name: &str) -> String {
    format!("spiffe://example.org/{name}")
}

fn pattern(size: i64) -> Vec<u8> {
    (0..size)
        .map(|index| ((index * 131 + 7) & 0xff) as u8)
        .collect()
}

/// The FNV-1a `inspectBlob` answers with.
fn digest(bytes: &[u8]) -> i64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash as i64
}

async fn run(servers: &Servers, checked: &mut Vec<&'static str>) -> Result<()> {
    let address = servers.plain;
    let rocket = client(builder(address))?;
    ensure!(rocket.echo("hello from wasm").await? == "hello from wasm");
    ensure!(rocket.clientType().await? == ROCKET_TRANSPORT);
    checked.push("rocket");

    match rocket.throwDeclared("declared reason").await {
        Err(ThrowDeclaredError::ex(exception)) => ensure!(exception.reason == "declared reason"),
        other => return Err(anyhow!("expected the declared exception, got {other:?}")),
    }
    checked.push("declared exception");

    let (count, stream) = rocket.countTo(50).await?;
    ensure!(count == 50);
    let chunks = stream
        .map(|chunk| chunk.map_err(|error| anyhow!("{error:?}")))
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .collect::<Result<Vec<_>>>()?;
    ensure!(chunks == (0..50).collect::<Vec<_>>());
    checked.push("stream");

    let items: Vec<String> = (0..64).map(|index| format!("item-{index:04}")).collect();
    let expected = items.iter().map(|item| item.len() as i64).sum::<i64>();
    let sink = rocket.collect(items.len() as i64).await?;
    ensure!(sink.initial_response == items.len() as i64);
    let total = (sink.sink)(futures::stream::iter(items.into_iter().map(Ok)).boxed()).await?;
    ensure!(total == expected);
    checked.push("sink");

    ensure!(rocket.makeBlob(BIG).await? == pattern(BIG));
    let report = rocket.inspectBlob(&pattern(BIG)).await?;
    ensure!(report.size == BIG && report.digest == digest(&pattern(BIG)));
    checked.push("5 MiB each way");

    let options = nativeclient::RpcOptions::builder()
        .checksum(nativeclient::Checksum::Crc32)
        .build();
    ensure!(rocket.echo_with_rpc_opts("salted", options).await? == "salted");
    checked.push("checksum");

    let impatient = client(
        settings(NativeChannelBuilder::from_sock_addr(address))
            .recv_timeout(Duration::from_millis(200))
            .plaintext(),
    )?;
    ensure!(
        impatient.sleepMs(2000).await.is_err(),
        "a call outliving the receive timeout came back"
    );
    let patient = nativeclient::RpcOptions::builder()
        .timeout(Duration::from_secs(30))
        .build();
    ensure!(impatient.echo_with_rpc_opts("still here", patient).await? == "still here");
    checked.push("timeout");

    for codec in [
        nativeclient::Codec::Zstd(nativeclient::CompressionLevel::Default),
        nativeclient::Codec::Lz4(nativeclient::CompressionLevel::Default),
        nativeclient::Codec::Zlib(nativeclient::CompressionLevel::Default),
    ] {
        let compressed = client(
            builder(address).compression(
                nativeclient::CompressionConfig::builder()
                    .codec(codec)
                    .build(),
            ),
        )?;
        let report = compressed.inspectBlob(&pattern(BIG)).await?;
        ensure!(report.digest == digest(&pattern(BIG)));
        ensure!(compressed.makeBlob(BIG).await? == pattern(BIG));
    }
    checked.push("compression");

    let header = client(
        builder(address)
            .transport(Transport::Header)
            .rocket_upgrade(false),
    )?;
    ensure!(header.echo("over THeader").await? == "over THeader");
    ensure!(header.clientType().await? == HEADER_TRANSPORT);
    ensure!(header.makeBlob(BIG).await? == pattern(BIG));
    checked.push("header");

    let upgraded = client(builder(address).transport(Transport::Header))?;
    ensure!(upgraded.echo("upgraded").await? == "upgraded");
    ensure!(upgraded.clientType().await? == ROCKET_TRANSPORT);
    checked.push("header upgraded to rocket");

    let http = client(builder(address).transport(Transport::Http {
        host: address.to_string(),
        url: "/".to_owned(),
    }))?;
    ensure!(http.echo("over HTTP/2").await? == "over HTTP/2");
    ensure!(http.clientType().await? == HTTP2_TRANSPORT);
    ensure!(http.makeBlob(BIG).await? == pattern(BIG));
    checked.push("http");

    let unix = client(
        settings(NativeChannelBuilder::from_path(&servers.unix))
            .recv_timeout(Duration::from_secs(30))
            .plaintext(),
    )?;
    ensure!(unix.echo("over a unix socket").await? == "over a unix socket");
    ensure!(unix.makeBlob(BIG).await? == pattern(BIG));
    checked.push("unix socket");

    let secure: Arc<dyn NativeClientTestExt<NativeChannel<String, Observed>>> =
        <dyn NativeClientTestExt<NativeChannel<String, Observed>>>::new(
            CompactProtocol,
            tls_channel(servers)
                .tls(tls(servers, &servers.ca).expected_identities([identity(SERVER_NAME)]))
                .build_channel_observing()?,
        );
    ensure!(secure.echo("over TLS").await? == "over TLS");
    ensure!(secure.makeBlob(BIG).await? == pattern(BIG));
    let report = secure.inspectBlob(&pattern(BIG)).await?;
    ensure!(report.digest == digest(&pattern(BIG)));
    let channel = secure.transport();
    let named = channel.peer_identities().unwrap_or_default();
    ensure!(
        named.contains(&identity(SERVER_NAME)),
        "the server should have named itself, got {named:?}"
    );
    ensure!(
        channel.client_auth() == ClientAuth::Sent,
        "the server asks for a certificate and one should have gone back"
    );
    let alpn = channel.handshake().and_then(|seen| seen.alpn);
    ensure!(alpn.as_deref() == Some(&b"rs"[..]), "ALPN was {alpn:?}");
    checked.push("tls");

    // `THRIFT_TLS_CL_CA_PATH` names the CA; `e2e_test` sets it.
    let from_environment = client(tls_channel(servers).tls(tls(servers, "")))?;
    ensure!(from_environment.echo("CA from the environment").await? == "CA from the environment");
    checked.push("tls with the CA from the environment");

    let pinned = client(
        tls_channel(servers)
            .tls(tls(servers, &servers.ca).expected_identities([identity("stranger")])),
    )?;
    ensure!(
        pinned.echo("pinned").await.is_err(),
        "a peer that is none of the expected identities must not be talked to"
    );
    checked.push("tls refuses a pinned stranger");

    // Nothing listens on the discard port.
    let nobody = client(builder(SocketAddr::from((Ipv6Addr::LOCALHOST, 9))))?;
    let refused = nobody.echo("anyone?").await;
    ensure!(
        refused
            .as_ref()
            .is_err_and(|error| format!("{error:?}").contains("ECONNREFUSED")),
        "expected the connection to be refused, got {refused:?}"
    );
    checked.push("refused");
    Ok(())
}
