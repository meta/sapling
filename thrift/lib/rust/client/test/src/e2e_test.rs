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

mod certificates;

use std::io::BufRead;
use std::io::BufReader;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::Child;
use std::process::Command;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use fbthrift::BinaryProtocol;
use fbthrift::CompactProtocol;
use fbthrift::Transport;
use futures::StreamExt;
use nativeclient::Check;
use nativeclient::NativeChannel;
use nativeclient::NativeChannelBuilder;
use nativeclient::Observed;
use nativeclient::ThriftErrorExt;
use nativeclient::Tls;
use nativeclient_test_clients::NativeClientTestExt;
use nativeclient_test_clients::errors::native_client_test::PingError;
use nativeclient_test_clients::errors::native_client_test::RespondWithHeaderError;
use nativeclient_test_clients::errors::native_client_test::ThrowAnyError;
use nativeclient_test_clients::errors::native_client_test::ThrowDeclaredError;
use nativeclient_test_clients::errors::native_client_test::ThrowUndeclaredError;
use nativeclient_test_nativeclients::make_NativeClientTest_nativeclient;
use nativeclient_test_nativeclients::make_NativeClientTestExt_nativeclient;
use standard::StandardProtocol;
use type_rep::ProtocolUnion;

use crate::certificates::Certificates;
use crate::certificates::SERVER_NAME;
use crate::certificates::UNNAMED_SERVER_NAME;
use crate::certificates::identity;

const PERSISTENT_ONLY: (&str, &str) = ("nativeclient-persistent", "from-the-channel");
const PER_REQUEST_ONLY: &str = "nativeclient-per-request";
const CONTESTED_KEY: &str = "nativeclient-contested";
const CONTESTED_PERSISTENT: &str = "persistent-loses";
const CONTESTED_PER_REQUEST: &str = "per-request-wins";

/// Larger than the 4 MiB the client is asked to survive, but still one rocket
/// frame.
const BIG: i64 = 5 * 1024 * 1024;
/// Both sides fragment above `kMaxFragmentedPayloadSize` (`0xffffff - 512`),
/// so this is the size at which a payload really does span frames.
const FRAGMENTED: i64 = 0xff_ffff - 512 + 4096;

const CONCURRENT_CALLS: usize = 200;

/// `Cpp2ConnContext::TransportType`, as the server reports it back through
/// `clientType()`. Not `THeader::getClientType()`, which answers HEADER for a
/// rocket connection too and so distinguishes nothing.
const HEADER_TRANSPORT: i32 = 0;
const ROCKET_TRANSPORT: i32 = 1;
const HTTP2_TRANSPORT: i32 = 2;

/// The `:path` of an HTTP-framed request. A thrift server ignores it; a proxy
/// in front of one routes on it.
const DEFAULT_URL: &str = "/";

fn pattern(size: i64) -> Vec<u8> {
    (0..size)
        .map(|index| ((index * 131 + 7) & 0xff) as u8)
        .collect()
}

fn digest(bytes: &[u8]) -> i64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash as i64
}

/// The C++ server as a child process
struct TestServer {
    child: Child,
    address: SocketAddr,
    socket: PathBuf,
}

impl TestServer {
    fn start() -> Result<Self> {
        Self::spawn(&[])
    }

    fn checksumming() -> Result<Self> {
        Self::spawn(&["--checksum".to_owned()])
    }

    fn secure(certificates: &Certificates) -> Result<Self> {
        Self::spawn(&[
            format!("--tls_cert={}", certificates.server_cert()),
            format!("--tls_key={}", certificates.server_key()),
            format!("--tls_ca={}", certificates.ca()),
        ])
    }

    /// Serving a certificate that carries no ACL identity, the way anything
    /// behind a public CA does.
    fn secure_but_unnamed(certificates: &Certificates) -> Result<Self> {
        Self::spawn(&[
            format!("--tls_cert={}", certificates.unnamed_server_cert()),
            format!("--tls_key={}", certificates.unnamed_server_key()),
            format!("--tls_ca={}", certificates.ca()),
        ])
    }

    fn spawn(arguments: &[String]) -> Result<Self> {
        let binary = std::env::var("TEST_SERVER")
            .context("TEST_SERVER names the server binary and is set by the buck rule")?;
        let mut child = Command::new(&binary)
            .args(arguments)
            .stdout(Stdio::piped())
            .spawn()
            .with_context(|| format!("spawning {binary}"))?;

        let announcement = match child.stdout.take() {
            Some(stdout) => {
                let mut line = String::new();
                BufReader::new(stdout)
                    .read_line(&mut line)
                    .context("reading the server's startup line")
                    .map(|_| line)
            }
            None => Err(anyhow!("stdout was piped, so it must be readable")),
        };
        // The child is already running, so it must be owned before anything can
        // return early and leak it.
        let mut server = TestServer {
            child,
            address: "[::1]:0".parse()?,
            socket: PathBuf::new(),
        };

        let line = announcement?;
        if line.trim().is_empty() {
            bail!("the server exited before it announced itself");
        }
        let announced: serde_json::Value = serde_json::from_str(line.trim())
            .with_context(|| format!("parsing the server's startup line {line:?}"))?;
        let port = announced
            .get("port")
            .and_then(serde_json::Value::as_u64)
            .and_then(|port| u16::try_from(port).ok())
            .ok_or_else(|| anyhow!("no usable port in {line:?}"))?;
        let socket = announced
            .get("uds")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| anyhow!("no uds path in {line:?}"))?;
        server.address.set_port(port);
        server.socket = PathBuf::from(socket);
        Ok(server)
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        // SAFETY: the pid belongs to a child this struct owns and has not
        // reaped, so it cannot have been recycled.
        unsafe { libc::kill(self.child.id() as libc::pid_t, libc::SIGTERM) };
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                Err(_) => break,
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Proto {
    Compact,
    Binary,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Wire {
    Rocket,
    Header,
    Http,
}

/// What a channel is asked for
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ask {
    Rocket,
    /// Header with the `upgradeToRocket` offer, the default and what
    /// `bareclient` does. Against a C++ server this ends up on rocket.
    Header,
    /// Header with the offer suppressed, which is the only way to stay on
    /// `THeader` against a peer that would accept an upgrade.
    HeaderRaw,
    /// One HTTP/2 POST per request. The server takes it only because
    /// `test_server.cpp` installs an `HTTP2RoutingHandler`; a stock
    /// `ThriftServer` has none.
    Http,
}

#[derive(Clone, Copy, Debug)]
struct Shape {
    proto: Proto,
    pooled: bool,
    ask: Ask,
}

impl Shape {
    fn rocket(proto: Proto, pooled: bool) -> Self {
        Shape {
            proto,
            pooled,
            ask: Ask::Rocket,
        }
    }

    fn header(proto: Proto, pooled: bool) -> Self {
        Shape {
            proto,
            pooled,
            ask: Ask::Header,
        }
    }

    fn header_raw(proto: Proto, pooled: bool) -> Self {
        Shape {
            proto,
            pooled,
            ask: Ask::HeaderRaw,
        }
    }

    fn http(proto: Proto, pooled: bool) -> Self {
        Shape {
            proto,
            pooled,
            ask: Ask::Http,
        }
    }

    fn native_transport(self, server: &TestServer) -> nativeclient::Transport {
        match self.ask {
            Ask::Rocket => nativeclient::Transport::Rocket,
            Ask::Header | Ask::HeaderRaw => nativeclient::Transport::Header,
            Ask::Http => nativeclient::Transport::Http {
                host: server.address.to_string(),
                url: DEFAULT_URL.to_owned(),
            },
        }
    }

    fn rocket_upgrade(self) -> bool {
        self.ask != Ask::HeaderRaw
    }

    fn wire(self) -> Wire {
        match self.ask {
            Ask::HeaderRaw => Wire::Header,
            Ask::Rocket | Ask::Header => Wire::Rocket,
            Ask::Http => Wire::Http,
        }
    }
}

trait WriteHeader {
    fn with_header(key: &str, value: &str) -> Self;
}

impl WriteHeader for nativeclient::RpcOptions {
    fn with_header(key: &str, value: &str) -> Self {
        nativeclient::RpcOptions::builder()
            .write_headers([(key, value)])
            .build()
    }
}

trait SetTimeout {
    fn with_timeout_ms(timeout_ms: u32) -> Self;
}

impl SetTimeout for nativeclient::RpcOptions {
    fn with_timeout_ms(timeout_ms: u32) -> Self {
        nativeclient::RpcOptions::builder()
            .timeout(Duration::from_millis(u64::from(timeout_ms)))
            .build()
    }
}

fn native_client(
    server: &TestServer,
    shape: Shape,
    recv_timeout_ms: u32,
) -> Result<Arc<dyn NativeClientTestExt<NativeChannel>>> {
    let channel = NativeChannelBuilder::from_sock_addr(server.address)
        .plaintext()
        .conn_timeout(Duration::from_secs(5))
        .recv_timeout(Duration::from_millis(u64::from(recv_timeout_ms)))
        .channel_pool(shape.pooled)
        .transport(shape.native_transport(server))
        .rocket_upgrade(shape.rocket_upgrade())
        .protocol(match shape.proto {
            Proto::Compact => nativeclient::WireProtocol::Compact,
            Proto::Binary => nativeclient::WireProtocol::Binary,
        })
        .persistent_headers([PERSISTENT_ONLY, (CONTESTED_KEY, CONTESTED_PERSISTENT)])
        .build_channel()?;
    Ok(match shape.proto {
        Proto::Compact => <dyn NativeClientTestExt<NativeChannel>>::new(CompactProtocol, channel),
        Proto::Binary => <dyn NativeClientTestExt<NativeChannel>>::new(BinaryProtocol, channel),
    })
}

#[derive(Debug)]
struct SanUris;

impl nativeclient::PeerIdentityReader<String> for SanUris {
    fn peer_identities(&self, leaf: &rustls::pki_types::CertificateDer<'_>) -> Result<Vec<String>> {
        let (_, certificate) =
            x509_parser::parse_x509_certificate(leaf).map_err(|error| anyhow!("{error}"))?;
        let uris: Vec<String> = certificate
            .subject_alternative_name()?
            .into_iter()
            .flat_map(|names| names.value.general_names.iter())
            .filter_map(|name| match name {
                x509_parser::extensions::GeneralName::URI(uri) => Some((*uri).to_owned()),
                _ => None,
            })
            .collect();
        anyhow::ensure!(
            !uris.is_empty(),
            "no URI among its subject alternative names"
        );
        Ok(uris)
    }
}

struct BySanUri;

impl nativeclient::ChannelDefaults for BySanUri {
    type Identity = String;
    type Ca = nativeclient::CallerCa;

    fn identity_reader() -> Option<Arc<dyn nativeclient::PeerIdentityReader<String>>> {
        Some(Arc::new(SanUris))
    }

    fn tls(_: &nativeclient::Transport) -> nativeclient::TlsDefaults {
        nativeclient::TlsDefaults::default()
    }
}

fn native_tls_paths(certificates: &Certificates) -> nativeclient::CertificatePaths {
    nativeclient::CertificatePaths {
        cert_path: certificates.client_cert(),
        key_path: certificates.client_key(),
        ca_path: certificates.ca(),
    }
}

fn native_tls_client(
    server: &TestServer,
    certificates: &Certificates,
    shape: Shape,
) -> Result<Arc<dyn NativeClientTestExt<NativeChannel<String, Observed>>>> {
    let channel = nativeclient::ChannelBuilder::<BySanUri>::from_sock_addr(server.address)
        .tls(
            Tls::builder()
                .certificate_paths(native_tls_paths(certificates))
                .expected_identities([identity(SERVER_NAME)]),
        )
        .conn_timeout(Duration::from_secs(5))
        .recv_timeout(Duration::from_secs(30))
        .channel_pool(shape.pooled)
        .protocol(match shape.proto {
            Proto::Compact => nativeclient::WireProtocol::Compact,
            Proto::Binary => nativeclient::WireProtocol::Binary,
        })
        .persistent_headers([PERSISTENT_ONLY, (CONTESTED_KEY, CONTESTED_PERSISTENT)])
        .build_channel_observing()?;
    Ok(match shape.proto {
        Proto::Compact => <dyn NativeClientTestExt<NativeChannel<String, Observed>>>::new(
            CompactProtocol,
            channel,
        ),
        Proto::Binary => {
            <dyn NativeClientTestExt<NativeChannel<String, Observed>>>::new(BinaryProtocol, channel)
        }
    })
}

async fn echo_round_trip<T: Transport>(client: &dyn NativeClientTestExt<T>) -> Result<()> {
    assert_eq!(client.echo("hello").await?, "hello");
    assert_eq!(client.echo("").await?, "");
    let unicode = "\u{1f680} caf\u{e9} \u{4f60}\u{597d}";
    assert_eq!(client.echo(unicode).await?, unicode);
    Ok(())
}

async fn oneway_ping<T: Transport>(client: &dyn NativeClientTestExt<T>, wire: Wire) -> Result<()> {
    assert_eq!(client.pingCount().await?, 0);
    // Neither Rust client can say "oneway". fbthrift's `Transport::call` is
    // handed a serialized envelope (always `MessageType::Call`) and no
    // RpcKind, so both send REQUEST_RESPONSE. C++ then swallows the call in
    // two steps: `GeneratedAsyncProcessorBase::validateRpcKind` answers a
    // oneway method asked for a response with an empty `ResponsePayload{}`,
    // which the rocket response path cannot strip an envelope from
    // (`Invalid response payload envelope: std::out_of_range: underflow`);
    // and having replied, `tryStartProcessing()` now fails, so the queued task
    // is dropped and the handler never runs at all.
    //
    // How that empty reply reaches the caller depends on the transport. Rocket
    // puts the failure in the payload metadata so it arrives as an exception.
    // THeader has no such field. The server writes a frame whose payload is
    // zero bytes, and the envelope reader hits the end of it.
    match (wire, client.ping().await) {
        (Wire::Rocket, Err(PingError::ApplicationException(_))) => {}
        (Wire::Header, Err(PingError::ThriftError(error))) => {
            let message = error.to_string();
            assert!(
                message.contains("end of file"),
                "expected the empty THeader reply to run the envelope reader off \
                 the end, got {message:?}"
            );
        }
        // HTTP stops a step earlier than THeader does. The empty reply is a
        // 200 carrying no body at all, and that is refused as a transport
        // fault before any envelope reader sees it.
        (Wire::Http, Err(PingError::ThriftError(error))) => {
            let message = error.to_string();
            assert!(
                message.contains("Empty HTTP response, 200"),
                "expected the empty reply to be read as an empty body, got {message:?}"
            );
        }
        (wire, other) => {
            panic!("expected the oneway-over-request-response failure on {wire:?}, got {other:?}")
        }
    }
    // A later request on the same channel is the barrier that makes the count
    // meaningful: the server has demonstrably moved on.
    assert_eq!(client.echo("after the ping").await?, "after the ping");
    assert_eq!(
        client.pingCount().await?,
        0,
        "the oneway handler is expected to be dropped, not run"
    );
    Ok(())
}

async fn declared_exception<T: Transport>(client: &dyn NativeClientTestExt<T>) -> Result<()> {
    match client.throwDeclared("declared reason").await {
        Err(ThrowDeclaredError::ex(exception)) => {
            assert_eq!(exception.reason, "declared reason");
        }
        other => panic!("expected the declared exception, got {other:?}"),
    }
    Ok(())
}

async fn undeclared_exception<T: Transport>(client: &dyn NativeClientTestExt<T>) -> Result<()> {
    match client.throwUndeclared("undeclared reason").await {
        Err(ThrowUndeclaredError::ApplicationException(exception)) => {
            assert!(
                exception.message.contains("undeclared reason"),
                "the handler's message should survive, got {:?}",
                exception.message
            );
        }
        other => panic!("expected an application exception, got {other:?}"),
    }
    Ok(())
}

async fn big_response<T: Transport>(client: &dyn NativeClientTestExt<T>, size: i64) -> Result<()> {
    let blob = client.makeBlob(size).await?;
    assert_eq!(
        blob.len(),
        size as usize,
        "a {size} byte response was short"
    );
    assert!(
        blob == pattern(size),
        "a {size} byte response came back corrupted"
    );
    Ok(())
}

async fn big_request<T: Transport>(client: &dyn NativeClientTestExt<T>, size: i64) -> Result<()> {
    let blob = pattern(size);
    let report = client.inspectBlob(&blob).await?;
    assert_eq!(report.size, size, "a {size} byte request arrived short");
    assert_eq!(
        report.digest,
        digest(&blob),
        "a {size} byte request arrived corrupted"
    );
    Ok(())
}

/// Both directions inside one call, which neither `big_response` nor
/// `big_request` cover independently.
async fn big_round_trip<T: Transport>(
    client: &dyn NativeClientTestExt<T>,
    size: i64,
) -> Result<()> {
    let blob = pattern(size);
    let echoed = client.echoBlob(&blob).await?;
    assert!(
        echoed == blob,
        "a {size} byte payload did not survive the round trip"
    );
    Ok(())
}

async fn headers<T>(client: &dyn NativeClientTestExt<T>) -> Result<()>
where
    T: Transport,
    T::RpcOptions: WriteHeader,
{
    assert_eq!(
        client.echoHeader(PERSISTENT_ONLY.0).await?,
        PERSISTENT_ONLY.1,
        "a persistent header should reach the server on its own"
    );
    assert_eq!(
        client.echoHeader(CONTESTED_KEY).await?,
        CONTESTED_PERSISTENT
    );

    let options = T::RpcOptions::with_header(PER_REQUEST_ONLY, "yes");
    assert_eq!(
        client
            .echoHeader_with_rpc_opts(PER_REQUEST_ONLY, options)
            .await?,
        "yes",
        "a per-request header should reach the server"
    );

    let options = T::RpcOptions::with_header(PER_REQUEST_ONLY, "yes");
    assert_eq!(
        client
            .echoHeader_with_rpc_opts(PERSISTENT_ONLY.0, options)
            .await?,
        PERSISTENT_ONLY.1,
        "and should not displace the persistent headers it does not name"
    );

    let options = T::RpcOptions::with_header(CONTESTED_KEY, CONTESTED_PER_REQUEST);
    assert_eq!(
        client
            .echoHeader_with_rpc_opts(CONTESTED_KEY, options)
            .await?,
        CONTESTED_PER_REQUEST,
        "a per-request header should win over a persistent one with the same key"
    );

    assert_eq!(
        client.echoHeader(CONTESTED_KEY).await?,
        CONTESTED_PERSISTENT,
        "and that win should not have stuck to the channel"
    );
    Ok(())
}

async fn concurrent_calls<T: Transport>(client: &dyn NativeClientTestExt<T>) -> Result<()> {
    let messages: Vec<String> = (0..CONCURRENT_CALLS)
        .map(|index| format!("concurrent-{index}"))
        .collect();
    let answers =
        futures::future::join_all(messages.iter().map(|message| client.echo(message.as_str())))
            .await;
    for (message, answer) in messages.iter().zip(answers) {
        assert_eq!(&answer?, message, "a stream id was demultiplexed wrongly");
    }
    Ok(())
}

async fn timeout_and_recovery<T>(client: &dyn NativeClientTestExt<T>) -> Result<()>
where
    T: Transport,
    T::RpcOptions: SetTimeout,
{
    assert!(
        client.sleepMs(2000).await.is_err(),
        "a call that outlives the receive timeout must fail"
    );
    let options = T::RpcOptions::with_timeout_ms(30_000);
    assert_eq!(
        client.echo_with_rpc_opts("still here", options).await?,
        "still here",
        "and the channel should keep serving afterwards"
    );
    Ok(())
}

async fn exercise<T>(client: &dyn NativeClientTestExt<T>, wire: Wire) -> Result<()>
where
    T: Transport,
    T::RpcOptions: WriteHeader,
{
    echo_round_trip(client).await?;
    oneway_ping(client, wire).await?;
    declared_exception(client).await?;
    undeclared_exception(client).await?;
    big_response(client, BIG).await?;
    big_response(client, FRAGMENTED).await?;
    big_request(client, BIG).await?;
    big_request(client, FRAGMENTED).await?;
    big_round_trip(client, FRAGMENTED).await?;
    headers(client).await?;
    concurrent_calls(client).await?;
    Ok(())
}

fn checksummed(checksum: nativeclient::Checksum) -> nativeclient::RpcOptions {
    nativeclient::RpcOptions::builder()
        .checksum(checksum)
        .build()
}

async fn checksummed_calls(
    client: &dyn NativeClientTestExt<NativeChannel>,
    checksum: nativeclient::Checksum,
) -> Result<()> {
    assert_eq!(
        client
            .echo_with_rpc_opts("checksummed", checksummed(checksum))
            .await?,
        "checksummed",
        "{checksum:?} was rejected on a small request"
    );

    // Big enough to fragment so we CRC over multi-segment IOBuf
    let blob = pattern(FRAGMENTED);
    let report = client
        .inspectBlob_with_rpc_opts(&blob, checksummed(checksum))
        .await?;
    assert_eq!(
        report.digest,
        digest(&blob),
        "{checksum:?} corrupted a fragmented request"
    );

    let echoed = client
        .makeBlob_with_rpc_opts(FRAGMENTED, checksummed(checksum))
        .await?;
    assert!(
        echoed == pattern(FRAGMENTED),
        "{checksum:?} corrupted a fragmented response"
    );
    Ok(())
}

/// One connection, so the request that recovers is carried by the same
/// connection as timed-out request.
fn one_connection(shape: Shape) -> Shape {
    Shape {
        pooled: false,
        ..shape
    }
}

async fn run_native(shape: Shape) -> Result<()> {
    let server = TestServer::start()?;
    exercise(&*native_client(&server, shape, 30_000)?, shape.wire()).await?;
    timeout_and_recovery(&*native_client(&server, one_connection(shape), 300)?).await?;
    Ok(())
}

async fn run_native_tls(shape: Shape) -> Result<()> {
    let certificates = Certificates::mint()?;
    let server = TestServer::secure(&certificates)?;
    let client = native_tls_client(&server, &certificates, shape)?;
    exercise(&*client, shape.wire()).await?;

    let observed = client
        .transport()
        .peer_identities()
        .ok_or_else(|| anyhow!("an observed channel should have recorded the peer"))?;
    assert!(
        observed.contains(&identity(SERVER_NAME)),
        "the server should have named itself, got {observed:?}"
    );
    Ok(())
}

#[fbinit::test]
async fn native_reads_a_server_stream() -> Result<()> {
    let server = TestServer::start()?;
    let shape = Shape::rocket(Proto::Compact, true);
    let client = native_client(&server, shape, 30_000)?;

    let options = nativeclient::RpcOptions::builder()
        .chunk_buffer_size(8)
        .build();
    let (count, stream) = client.countTo_with_rpc_opts(50, options).await?;
    assert_eq!(count, 50, "the initial response is not the first chunk");
    let chunks: Vec<i64> = stream.map(|chunk| chunk.expect("chunk")).collect().await;
    assert_eq!(chunks, (0..50).collect::<Vec<_>>());

    // The connection is still usable once the stream has finished.
    assert_eq!(client.echo("after the stream").await?, "after the stream");
    Ok(())
}

#[fbinit::test]
async fn native_reads_a_server_stream_sized_in_bytes() -> Result<()> {
    let server = TestServer::start()?;
    let shape = Shape::rocket(Proto::Compact, true);
    let client = native_client(&server, shape, 30_000)?;

    let options = nativeclient::RpcOptions::builder()
        .memory_buffer_size(4096, 1, 4)
        .build();
    let (count, stream) = client.countTo_with_rpc_opts(50, options).await?;
    assert_eq!(count, 50, "the initial response is not the first chunk");
    let chunks: Vec<i64> = stream.map(|chunk| chunk.expect("chunk")).collect().await;
    assert_eq!(chunks, (0..50).collect::<Vec<_>>());

    assert_eq!(client.echo("after the stream").await?, "after the stream");
    Ok(())
}

#[fbinit::test]
async fn the_generated_client_builder_dials_the_server() -> Result<()> {
    let server = TestServer::start()?;
    let client = make_NativeClientTest_nativeclient!(
        from_sock_addr = server.address,
        plaintext,
        conn_timeout = Duration::from_secs(5),
        recv_timeout = Duration::from_secs(30),
    )?;

    assert_eq!(client.echo("hello").await?, "hello");
    Ok(())
}

#[fbinit::test]
async fn the_generated_ext_client_builder_takes_rpc_options() -> Result<()> {
    let server = TestServer::start()?;
    let client = make_NativeClientTestExt_nativeclient!(
        protocol = BinaryProtocol,
        from_sock_addr = server.address,
        plaintext,
        conn_timeout = Duration::from_secs(5),
        recv_timeout = Duration::from_secs(30),
    )?;

    let options = nativeclient::RpcOptions::builder()
        .write_headers([(CONTESTED_KEY, CONTESTED_PER_REQUEST)])
        .build();
    assert_eq!(
        client
            .echoHeader_with_rpc_opts(CONTESTED_KEY, options)
            .await?,
        CONTESTED_PER_REQUEST,
        "the options the Ext client exists for did not reach the server"
    );
    Ok(())
}

#[fbinit::test]
async fn native_abandons_a_stream_cleanly() -> Result<()> {
    let server = TestServer::start()?;
    let shape = Shape::rocket(Proto::Compact, false);
    let client = native_client(&server, shape, 30_000)?;

    let (count, mut stream) = client.countTo(1000).await?;
    assert_eq!(count, 1000);
    assert_eq!(stream.next().await.expect("a chunk").expect("a chunk"), 0);
    drop(stream);

    assert_eq!(client.echo("after the cancel").await?, "after the cancel");
    Ok(())
}

fn pipe_holding(contents: &str) -> Result<std::os::fd::OwnedFd> {
    use std::io::Write;

    let (reader, mut writer) = std::io::pipe()?;
    writer.write_all(contents.as_bytes())?;
    drop(writer);
    Ok(reader.into())
}

#[fbinit::test]
async fn native_passes_file_descriptors_over_a_unix_socket() -> Result<()> {
    let server = TestServer::start()?;
    let channel = NativeChannelBuilder::from_path(&server.socket)
        .plaintext()
        .conn_timeout(Duration::from_secs(5))
        .recv_timeout(Duration::from_secs(30))
        .channel_pool(false)
        .build_channel()?;
    let client: Arc<dyn NativeClientTestExt<NativeChannel>> =
        <dyn NativeClientTestExt<NativeChannel>>::new(CompactProtocol, channel);

    let options = nativeclient::RpcOptions::builder()
        .fds_to_send(vec![pipe_holding("first")?, pipe_holding("second")?])
        .build();
    assert_eq!(
        client.readPassedFds_with_rpc_opts(options).await?,
        "first\nsecond"
    );

    // The sequence number counts descriptors, so a second call on the same
    // connection only lands if this side counted the first two.
    let options = nativeclient::RpcOptions::builder()
        .fds_to_send(vec![pipe_holding("third")?])
        .build();
    assert_eq!(client.readPassedFds_with_rpc_opts(options).await?, "third");

    // And a request with none in between leaves the count where it was.
    assert_eq!(client.echo("plain").await?, "plain");
    let options = nativeclient::RpcOptions::builder()
        .fds_to_send(vec![pipe_holding("fourth")?])
        .build();
    assert_eq!(client.readPassedFds_with_rpc_opts(options).await?, "fourth");
    Ok(())
}

#[fbinit::test]
async fn native_over_tcp_refuses_to_pass_descriptors() -> Result<()> {
    let server = TestServer::start()?;
    let shape = Shape::rocket(Proto::Compact, false);
    let client = native_client(&server, shape, 30_000)?;

    let options = nativeclient::RpcOptions::builder()
        .fds_to_send(vec![pipe_holding("unreachable")?])
        .build();
    let Err(error) = client.readPassedFds_with_rpc_opts(options).await else {
        bail!("a TCP connection cannot pass descriptors and should say so");
    };
    assert!(
        format!("{error:#}").contains("over a unix socket"),
        "unexpected error: {error:#}"
    );

    assert_eq!(
        client.echo("after").await?,
        "after",
        "the connection should have survived one refused request"
    );
    Ok(())
}

fn sink_items(count: usize) -> Vec<String> {
    (0..count).map(|index| format!("item-{index:04}")).collect()
}

#[fbinit::test]
async fn native_feeds_a_sink() -> Result<()> {
    let server = TestServer::start()?;
    let shape = Shape::rocket(Proto::Compact, false);
    let client = native_client(&server, shape, 30_000)?;

    let items = sink_items(64);
    let expected: i64 = items.iter().map(|item| item.len() as i64).sum();
    let sink = client.collect(items.len() as i64).await?;
    assert_eq!(
        sink.initial_response,
        items.len() as i64,
        "the initial response is not the final one"
    );
    let total = (sink.sink)(futures::stream::iter(items.into_iter().map(Ok)).boxed()).await?;
    assert_eq!(
        total, expected,
        "the peer did not receive every item intact"
    );

    assert_eq!(client.echo("after the sink").await?, "after the sink");
    Ok(())
}

#[fbinit::test]
async fn native_feeds_an_empty_sink() -> Result<()> {
    let server = TestServer::start()?;
    let shape = Shape::rocket(Proto::Compact, false);
    let client = native_client(&server, shape, 30_000)?;

    let sink = client.collect(0).await?;
    assert_eq!(sink.initial_response, 0);
    let total = (sink.sink)(futures::stream::empty().boxed()).await?;
    assert_eq!(total, 0);

    assert_eq!(client.echo("after the sink").await?, "after the sink");
    Ok(())
}

#[fbinit::test]
async fn native_sends_a_declared_sink_exception() -> Result<()> {
    use nativeclient_test_clients::errors::native_client_test::CollectOrThrowSinkError;

    let server = TestServer::start()?;
    let shape = Shape::rocket(Proto::Compact, false);
    let client = native_client(&server, shape, 30_000)?;

    let sink = client.collectOrThrow(3).await?;
    let items =
        sink_items(3)
            .into_iter()
            .map(Ok)
            .chain(std::iter::once(Err(CollectOrThrowSinkError::ex(
                nativeclient_test::TestException {
                    reason: "enough".to_owned(),
                    ..Default::default()
                },
            ))));
    let Err(error) = (sink.sink)(futures::stream::iter(items).boxed()).await else {
        bail!("a declared sink exception has no final response to return");
    };
    assert!(
        format!("{error:#}").contains("declared exception"),
        "unexpected error: {error:#}"
    );

    // And the connection survives it: only the stream was freed.
    assert_eq!(client.echo("after the sink").await?, "after the sink");
    Ok(())
}

#[fbinit::test]
async fn native_reads_a_declared_final_exception() -> Result<()> {
    use nativeclient_test_clients::errors::native_client_test::CollectThenThrowSinkFinalError;

    let server = TestServer::start()?;
    let shape = Shape::rocket(Proto::Compact, false);
    let client = native_client(&server, shape, 30_000)?;

    let sink = client.collectThenThrow("as asked").await?;
    let items = sink_items(4).into_iter().map(Ok);
    let error = (sink.sink)(futures::stream::iter(items).boxed())
        .await
        .expect_err("the final response should have been an exception");
    match error {
        CollectThenThrowSinkFinalError::ex(exception) => {
            assert_eq!(exception.reason, "as asked");
        }
        other => panic!("expected the declared exception, got {other:?}"),
    }

    assert_eq!(client.echo("after the sink").await?, "after the sink");
    Ok(())
}

#[fbinit::test]
async fn native_runs_a_bidirectional_stream() -> Result<()> {
    let server = TestServer::start()?;
    let shape = Shape::rocket(Proto::Compact, false);
    let client = native_client(&server, shape, 30_000)?;

    let items = sink_items(32);
    let expected: Vec<i64> = items.iter().map(|item| item.len() as i64).collect();
    let (response, stream, sink) = client.exchange(items.len() as i64).await?;
    assert_eq!(response, items.len() as i64);

    // Both halves have to be driven at once: the peer will not answer the
    // stream until it has taken sink items, and will not take more sink items
    // until this side has room for the answers.
    let feeding = sink(futures::stream::iter(items.into_iter().map(Ok)).boxed());
    let draining = stream.collect::<Vec<_>>();
    let (fed, drained) = futures::future::join(feeding, draining).await;
    fed?;
    let drained: Vec<i64> = drained
        .into_iter()
        .collect::<std::result::Result<_, _>>()
        .map_err(|error| anyhow!("{error:#}"))?;
    assert_eq!(drained, expected);

    assert_eq!(client.echo("after the bidi").await?, "after the bidi");
    Ok(())
}

#[fbinit::test]
async fn native_header_refuses_a_bidirectional_stream() -> Result<()> {
    let server = TestServer::start()?;
    let shape = Shape::header_raw(Proto::Compact, false);
    let client = native_client(&server, shape, 30_000)?;

    let Err(error) = client.exchange(1).await else {
        bail!("a bidirectional stream over THeader should have been refused");
    };
    assert!(
        format!("{error:#}").contains("cannot carry a bidirectional stream"),
        "unexpected error: {error:#}"
    );
    Ok(())
}

#[fbinit::test]
async fn native_header_refuses_a_sink() -> Result<()> {
    let server = TestServer::start()?;
    let shape = Shape::header_raw(Proto::Compact, false);
    let client = native_client(&server, shape, 30_000)?;

    let Err(error) = client.collect(1).await else {
        bail!("a sink over THeader should have been refused");
    };
    assert!(
        format!("{error:#}").contains("cannot carry a sink"),
        "unexpected error: {error:#}"
    );
    Ok(())
}

#[fbinit::test]
async fn native_compresses_both_directions() -> Result<()> {
    let server = TestServer::start()?;
    let shape = Shape::rocket(Proto::Compact, false);
    let blob = vec![0x5au8; FRAGMENTED as usize];

    for codec in [
        nativeclient::Codec::Zstd(nativeclient::CompressionLevel::Default),
        nativeclient::Codec::Zstd(nativeclient::CompressionLevel::Less),
        nativeclient::Codec::Zstd(nativeclient::CompressionLevel::More),
        nativeclient::Codec::Zlib(nativeclient::CompressionLevel::Default),
        nativeclient::Codec::Lz4(nativeclient::CompressionLevel::Default),
    ] {
        let channel = NativeChannelBuilder::from_sock_addr(server.address)
            .plaintext()
            .conn_timeout(Duration::from_secs(5))
            .recv_timeout(Duration::from_secs(30))
            .channel_pool(shape.pooled)
            .compression(
                nativeclient::CompressionConfig::builder()
                    .codec(codec.clone())
                    .build(),
            )
            .build_channel()?;
        let client: Arc<dyn NativeClientTestExt<NativeChannel>> =
            <dyn NativeClientTestExt<NativeChannel>>::new(CompactProtocol, channel);

        let report = client.inspectBlob(&blob).await?;
        assert_eq!(
            report.digest,
            digest(&blob),
            "{codec:?} corrupted the request"
        );

        let response = nativeclient::ResponseHandle::default();
        let options = nativeclient::RpcOptions::builder()
            .observe_response(response.clone())
            .build();
        let echoed = client.makeBlob_with_rpc_opts(FRAGMENTED, options).await?;
        assert!(
            echoed == pattern(FRAGMENTED),
            "{codec:?} corrupted the reply"
        );

        // A zlib request reaches a stock server as zstd, because every stock
        // server advertises zstd and zlib is upgraded on sight. Nothing else is
        // rewritten, so the rest come back as asked.
        let expected = match &codec {
            nativeclient::Codec::Zlib(level) => nativeclient::Codec::Zstd(*level),
            other => other.clone(),
        };
        assert_eq!(
            response
                .observation()
                .and_then(|observed| observed.compression().cloned()),
            Some(expected),
            "{codec:?}: the server did not compress the reply as asked"
        );
    }
    Ok(())
}

/// Compression on the header transport is a frame transform rather than a
/// metadata field, and there is no SETUP to negotiate it with. Run against a
/// raw `THeader` connection so the transform path is what is exercised, not the
/// rocket one an upgraded connection would take.
#[fbinit::test]
async fn native_header_compresses_with_a_transform() -> Result<()> {
    let server = TestServer::start()?;
    let blob = vec![0x5au8; BIG as usize];

    for codec in [
        nativeclient::Codec::Zstd(nativeclient::CompressionLevel::Default),
        nativeclient::Codec::Zlib(nativeclient::CompressionLevel::Default),
    ] {
        let channel = NativeChannelBuilder::from_sock_addr(server.address)
            .plaintext()
            .conn_timeout(Duration::from_secs(5))
            .recv_timeout(Duration::from_secs(30))
            .channel_pool(false)
            .transport(nativeclient::Transport::Header)
            .rocket_upgrade(false)
            .compression(
                nativeclient::CompressionConfig::builder()
                    .codec(codec.clone())
                    .build(),
            )
            .build_channel()?;
        let client: Arc<dyn NativeClientTestExt<NativeChannel>> =
            <dyn NativeClientTestExt<NativeChannel>>::new(CompactProtocol, channel);

        assert_eq!(
            client.clientType().await?,
            HEADER_TRANSPORT,
            "{codec:?} was not carried by THeader"
        );
        // Nothing upgrades zlib here: THeader has no SetupResponse to say the
        // peer speaks zstd, so the codec the caller named is the one that goes.
        let report = client.inspectBlob(&blob).await?;
        assert_eq!(
            report.digest,
            digest(&blob),
            "{codec:?} corrupted a THeader request"
        );
    }
    Ok(())
}

#[fbinit::test]
async fn native_reports_whether_the_channel_is_good() -> Result<()> {
    for shape in [
        Shape::header_raw(Proto::Compact, false),
        Shape::header(Proto::Compact, false),
        Shape::rocket(Proto::Compact, false),
    ] {
        let server = TestServer::start()?;
        let channel = NativeChannelBuilder::from_sock_addr(server.address)
            .plaintext()
            .conn_timeout(Duration::from_secs(5))
            .recv_timeout(Duration::from_secs(30))
            .channel_pool(shape.pooled)
            .transport(shape.native_transport(&server))
            .rocket_upgrade(shape.rocket_upgrade())
            .build_channel()?;
        assert!(channel.good(), "{shape:?} was not good before dialling");

        let client: Arc<dyn NativeClientTestExt<NativeChannel>> =
            <dyn NativeClientTestExt<NativeChannel>>::new(CompactProtocol, channel.clone());
        assert_eq!(client.echo("hi").await?, "hi");
        assert!(channel.good(), "{shape:?} was not good after a reply");

        drop(server);
        let deadline = Instant::now() + Duration::from_secs(10);
        while channel.good() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!channel.good(), "{shape:?} stayed good after the peer died");
    }
    Ok(())
}

#[fbinit::test]
async fn native_reads_response_metadata() -> Result<()> {
    let server = TestServer::start()?;
    let shape = Shape::rocket(Proto::Compact, false);
    let client = native_client(&server, shape, 30_000)?;

    let response = nativeclient::ResponseHandle::default();
    let options = nativeclient::RpcOptions::builder()
        .observe_response(response.clone())
        .build();
    client
        .respondWithHeader_with_rpc_opts("x-answer", "42", options)
        .await?;
    let observed = response
        .observation()
        .ok_or_else(|| anyhow!("a reply arrived, so it should have been observed"))?;
    assert_eq!(observed.header("x-answer"), Some("42"));
    assert_eq!(observed.load(), None, "no load was asked for");

    // The server answers a load counter only for a request that asked with the
    // matching write header, and this one reports the metric name's length.
    let response = nativeclient::ResponseHandle::default();
    let options = nativeclient::RpcOptions::builder()
        .write_headers([("load", "some-metric")])
        .observe_response(response.clone())
        .build();
    client.echo_with_rpc_opts("hi", options).await?;
    let observed = response
        .observation()
        .ok_or_else(|| anyhow!("a reply arrived, so it should have been observed"))?;
    assert_eq!(observed.load(), Some("some-metric".len() as i64));
    assert_eq!(
        observed.header("load"),
        Some("11"),
        "the counter is also rendered back into the header map"
    );

    // An options object that never asked observes nothing, and the call still
    // works.
    assert_eq!(client.echo("unobserved").await?, "unobserved");

    // A reply that carries an exception is still a reply, and C++ validates and
    // unpacks its metadata before deciding what kind of reply it is
    // (`ChecksumPayloadSerializerStrategy.h:286-292` runs ahead of
    // `processFirstResponse`), so the observation is filled either way.
    let response = nativeclient::ResponseHandle::default();
    let options = nativeclient::RpcOptions::builder()
        .write_headers([("load", "x")])
        .observe_response(response.clone())
        .build();
    assert!(
        client
            .throwUndeclared_with_rpc_opts("boom", options)
            .await
            .is_err()
    );
    assert_eq!(
        response.observation().and_then(|o| o.load()),
        Some(1),
        "a failed call still observed its reply"
    );
    Ok(())
}

const FORWARD_REASON: &str = "no route to the shard";

/// Calls `throwAny` and checks the part every client sees: the call fails with
/// the forwarded exception's message.
async fn native_any_exception(
    client: &dyn NativeClientTestExt<NativeChannel>,
    reason: &str,
) -> Result<nativeclient::ResponseObservation> {
    let response = nativeclient::ResponseHandle::default();
    let options = nativeclient::RpcOptions::builder()
        .observe_response(response.clone())
        .build();
    match client.throwAny_with_rpc_opts(reason, options).await {
        Err(ThrowAnyError::ApplicationException(exception)) => {
            assert_eq!(exception.message, format!("forwarded: {reason}"));
        }
        other => bail!("expected the forwarded exception's message, got {other:?}"),
    }
    response
        .observation()
        .ok_or_else(|| anyhow!("a reply arrived, so it should have been observed"))
}

/// The part only nativeclient sees: the exception itself, decoded.
fn forwarded_reason(observation: &nativeclient::ResponseObservation) -> Result<String> {
    let any = observation
        .any_exception()
        .ok_or_else(|| anyhow!("no Any exception was observed"))?;
    assert_eq!(
        any.type_uri(),
        Some(<nativeclient_test::TestException as fbthrift::GetUri>::uri())
    );
    assert!(!any.proxied(), "nothing proxied this");
    // The server was handed compact data whatever protocol the request used,
    // so a binary request finds it named rather than implied.
    assert_eq!(
        any.any().protocol,
        ProtocolUnion::standard(StandardProtocol::Compact)
    );
    let exception: nativeclient_test::TestException =
        fbthrift::compact_protocol::deserialize(&any.any().data)?;
    Ok(exception.reason)
}

/// Rocket carries the exception as `anyException`, `THeader` and HTTP as the
/// headers the handler wrote, and the caller reads it the same way off each.
#[fbinit::test]
async fn native_reads_an_any_exception() -> Result<()> {
    let server = TestServer::start()?;
    for shape in [
        Shape::rocket(Proto::Compact, false),
        Shape::rocket(Proto::Binary, false),
        Shape::header_raw(Proto::Compact, false),
        Shape::header_raw(Proto::Binary, false),
        Shape::http(Proto::Compact, false),
    ] {
        let client = native_client(&server, shape, 30_000)?;
        let observation = native_any_exception(&*client, FORWARD_REASON).await?;
        assert_eq!(
            forwarded_reason(&observation).with_context(|| format!("{shape:?}"))?,
            FORWARD_REASON,
            "{shape:?}"
        );
    }
    Ok(())
}

/// A big enough exception comes back compressed, and has to be decompressed
/// before the `SemiAnyStruct` can be read: the case C++ got wrong
/// (`RequestResponseServiceE2ETest.cpp`, `AnyExceptionWithCallerThreadDecompression`).
#[fbinit::test]
async fn native_decompresses_an_any_exception_before_reading_it() -> Result<()> {
    let server = TestServer::start()?;
    let channel = NativeChannelBuilder::from_sock_addr(server.address)
        .plaintext()
        .conn_timeout(Duration::from_secs(5))
        .recv_timeout(Duration::from_secs(30))
        .channel_pool(false)
        .compression(
            nativeclient::CompressionConfig::builder()
                .codec(nativeclient::Codec::Zstd(
                    nativeclient::CompressionLevel::Default,
                ))
                .build(),
        )
        .build_channel()?;
    let client: Arc<dyn NativeClientTestExt<NativeChannel>> =
        <dyn NativeClientTestExt<NativeChannel>>::new(CompactProtocol, channel);

    let reason = "a".repeat(8192);
    let observation = native_any_exception(&*client, &reason).await?;
    assert!(
        observation.compression().is_some(),
        "the reply has to arrive compressed for this to prove anything"
    );
    assert_eq!(forwarded_reason(&observation)?, reason);
    Ok(())
}

#[fbinit::test]
async fn native_interactions_keep_separate_state() -> Result<()> {
    let server = TestServer::start()?;
    let shape = Shape::rocket(Proto::Compact, true);
    let client = native_client(&server, shape, 30_000)?;

    let first = client.createCounter()?;
    let second = client.createCounter()?;
    assert_eq!(first.bump(5).await?, 5);
    assert_eq!(second.bump(100).await?, 100);
    assert_eq!(first.bump(2).await?, 7);
    assert_eq!(first.total().await?, 7);
    assert_eq!(second.total().await?, 100);

    // Dropping sends the terminate as a METADATA_PUSH, which the server never
    // answers, so the only thing observable from here is that the connection
    // survived it.
    drop(first);
    drop(second);
    assert_eq!(
        client.echo("after the terminate").await?,
        "after the terminate"
    );

    // A third interaction after the first two were terminated: ids are not
    // reused here, but the server has to accept a create on a connection it has
    // already torn interactions down on.
    let third = client.createCounter()?;
    assert_eq!(third.bump(1).await?, 1);
    Ok(())
}

/// An interaction handle that is dropped without ever being called has nothing
/// to terminate and sends nothing on the wire (`RocketClientChannelBase.cpp:1525-1535`).
#[fbinit::test]
async fn native_unused_interaction_drops_quietly() -> Result<()> {
    let server = TestServer::start()?;
    let shape = Shape::rocket(Proto::Compact, false);
    let client = native_client(&server, shape, 30_000)?;
    drop(client.createCounter()?);
    assert_eq!(client.echo("still here").await?, "still here");
    Ok(())
}

/// The scalar `RequestRpcMetadata.crc32c` is checked by a stock server with no
/// configuration at all (`ThriftRocketServerHandler.cpp:706-731`), so this is
/// where a wrong reading of `folly::crc32c` shows up as a failed call
#[fbinit::test]
async fn native_server_only_crc32() -> Result<()> {
    let server = TestServer::start()?;
    let shape = Shape::rocket(Proto::Compact, false);
    let client = native_client(&server, shape, 30_000)?;
    checksummed_calls(&*client, nativeclient::Checksum::ServerOnlyCrc32).await
}

/// `Checksum` struct, both algorithms, against a server holding
/// `ChecksumPayloadSerializerStrategy`. Server checksums its replies (see
/// `ThriftRequest.h:188-191`), so this tests both directions.
#[fbinit::test]
async fn native_checksum_struct() -> Result<()> {
    let server = TestServer::checksumming()?;
    let shape = Shape::rocket(Proto::Compact, false);
    let client = native_client(&server, shape, 30_000)?;
    for checksum in [
        nativeclient::Checksum::Crc32,
        nativeclient::Checksum::Xxh3_64,
    ] {
        checksummed_calls(&*client, checksum).await?;
    }
    Ok(())
}

/// A server that cannot compute a checksum answers with a present, zeroed
/// `{NONE, 0, 0}` struct rather than an absent field
/// (`PayloadSerializer.h:236-245`).
#[fbinit::test]
async fn native_checksum_struct_against_a_plain_server() -> Result<()> {
    let server = TestServer::start()?;
    let shape = Shape::rocket(Proto::Compact, false);
    let client = native_client(&server, shape, 30_000)?;
    for checksum in [
        nativeclient::Checksum::Crc32,
        nativeclient::Checksum::Xxh3_64,
    ] {
        checksummed_calls(&*client, checksum).await?;
    }
    Ok(())
}

#[fbinit::test]
async fn native_compact_pooled() -> Result<()> {
    run_native(Shape::rocket(Proto::Compact, true)).await
}

#[fbinit::test]
async fn native_compact_single() -> Result<()> {
    run_native(Shape::rocket(Proto::Compact, false)).await
}

#[fbinit::test]
async fn native_binary_pooled() -> Result<()> {
    run_native(Shape::rocket(Proto::Binary, true)).await
}

#[fbinit::test]
async fn native_binary_single() -> Result<()> {
    run_native(Shape::rocket(Proto::Binary, false)).await
}

/// Where each of the three asks actually lands.
///
/// The header transport offers `upgradeToRocket` by default, exactly as
/// `bareclient` does, so against a C++ server it ends up on rocket. Suppressing
/// the offer is the only way to hold a `THeader` connection open against a peer
/// that would have taken the upgrade, because a Go `scribed` cannot be upgraded
#[fbinit::test]
async fn native_transports_land_where_they_should() -> Result<()> {
    let server = TestServer::start()?;
    for (shape, expected, what) in [
        (
            Shape::rocket(Proto::Compact, false),
            ROCKET_TRANSPORT,
            "rocket",
        ),
        (
            Shape::header(Proto::Compact, false),
            ROCKET_TRANSPORT,
            "header upgrading itself",
        ),
        (
            Shape::header_raw(Proto::Compact, false),
            HEADER_TRANSPORT,
            "header refusing to upgrade",
        ),
        (Shape::http(Proto::Compact, false), HTTP2_TRANSPORT, "http"),
    ] {
        assert_eq!(
            native_client(&server, shape, 30_000)?.clientType().await?,
            expected,
            "{what} reached the server as the wrong transport"
        );
    }
    Ok(())
}

#[fbinit::test]
async fn native_http_compact_pooled() -> Result<()> {
    run_native(Shape::http(Proto::Compact, true)).await
}

#[fbinit::test]
async fn native_http_compact_single() -> Result<()> {
    run_native(Shape::http(Proto::Compact, false)).await
}

#[fbinit::test]
async fn native_http_binary_single() -> Result<()> {
    run_native(Shape::http(Proto::Binary, false)).await
}

#[fbinit::test]
async fn native_http_fails_only_the_call_whose_stream_failed() -> Result<()> {
    let server = TestServer::start()?;
    let client = native_client(&server, Shape::http(Proto::Compact, false), 30_000)?;
    match client.respondWithHeader("content-length", "1").await {
        Err(RespondWithHeaderError::ThriftError(error)) => assert!(
            matches!(
                error.thrift_error(),
                Some(nativeclient::ThriftError::Transport(
                    nativeclient::TransportError::Http2(nativeclient::Http2Error::Reset { .. })
                ))
            ),
            "a body longer than its content-length fails the stream, not the connection, \
             got {error:?}"
        ),
        other => panic!("expected the mismatched content-length to fail the call, got {other:?}"),
    }
    assert_eq!(
        client.echo("after").await?,
        "after",
        "the connection should keep serving"
    );
    Ok(())
}

#[fbinit::test]
async fn native_header_compact_pooled() -> Result<()> {
    run_native(Shape::header(Proto::Compact, true)).await
}

#[fbinit::test]
async fn native_header_binary_single() -> Result<()> {
    run_native(Shape::header(Proto::Binary, false)).await
}

#[fbinit::test]
async fn native_header_raw_compact_pooled() -> Result<()> {
    run_native(Shape::header_raw(Proto::Compact, true)).await
}

/// One `THeader` connection carrying 200 concurrent calls, which only works if
/// replies are demultiplexed by the sequence id in the header.
#[fbinit::test]
async fn native_header_raw_compact_single() -> Result<()> {
    run_native(Shape::header_raw(Proto::Compact, false)).await
}

#[fbinit::test]
async fn native_header_raw_binary_pooled() -> Result<()> {
    run_native(Shape::header_raw(Proto::Binary, true)).await
}

#[fbinit::test]
async fn native_header_raw_binary_single() -> Result<()> {
    run_native(Shape::header_raw(Proto::Binary, false)).await
}

#[fbinit::test]
async fn native_header_refuses_streams_and_interactions() -> Result<()> {
    let server = TestServer::start()?;
    // Both of the transports that are not rocket, because the refusal is what
    // keeps them off the connection-picking path that only rocket can take.
    for shape in [
        Shape::header_raw(Proto::Compact, false),
        Shape::http(Proto::Compact, false),
    ] {
        let client = native_client(&server, shape, 30_000)?;

        let stream = client.countTo(3).await;
        let message = stream.err().map_or_default(|error| error.to_string());
        assert!(
            message.contains("cannot carry a stream"),
            "expected {:?} to refuse a stream, got {message:?}",
            shape.ask
        );

        let interaction = client.createCounter();
        let message = interaction.err().map_or_default(|error| error.to_string());
        assert!(
            message.contains("cannot carry an interaction"),
            "expected {:?} to refuse an interaction, got {message:?}",
            shape.ask
        );
    }
    Ok(())
}

#[fbinit::test]
async fn native_tls_compact_pooled() -> Result<()> {
    run_native_tls(Shape::rocket(Proto::Compact, true)).await
}

#[fbinit::test]
async fn native_tls_binary_single() -> Result<()> {
    run_native_tls(Shape::rocket(Proto::Binary, false)).await
}

#[fbinit::test]
async fn native_tls_observes_a_peer_that_names_nobody() -> Result<()> {
    let certificates = Certificates::mint()?;
    let server = TestServer::secure_but_unnamed(&certificates)?;
    let shape = Shape::rocket(Proto::Compact, false);

    let channel = nativeclient::ChannelBuilder::<BySanUri>::from_sock_addr(server.address)
        .tls(
            Tls::builder()
                .certificate_paths(native_tls_paths(&certificates))
                .peer_identity(Check::Observe),
        )
        .conn_timeout(Duration::from_secs(5))
        .recv_timeout(Duration::from_secs(30))
        .build_channel_observing()?;
    let client: Arc<dyn NativeClientTestExt<NativeChannel<String, Observed>>> =
        <dyn NativeClientTestExt<NativeChannel<String, Observed>>>::new(CompactProtocol, channel);
    assert_eq!(client.echo("anonymous").await?, "anonymous");

    let transport = client.transport();
    assert_eq!(
        transport.peer_identities(),
        Some(Vec::new()),
        "an empty list says the peer named nobody, where None would say nobody looked"
    );
    assert_eq!(
        transport.peer_subject().as_deref(),
        Some(format!("CN={UNNAMED_SERVER_NAME}").as_str()),
        "the subject is all there is to report, so it has to be reported"
    );

    // Pinning is the case that must still fail: an identity that cannot be
    // read matches nothing, so the peer cannot be the one that was demanded.
    let pinned = nativeclient::ChannelBuilder::<BySanUri>::from_sock_addr(server.address)
        .tls(
            Tls::builder()
                .certificate_paths(native_tls_paths(&certificates))
                .expected_identities([identity(SERVER_NAME)]),
        )
        .conn_timeout(Duration::from_secs(5))
        .recv_timeout(Duration::from_secs(30))
        .channel_pool(shape.pooled)
        .build_channel()?;
    let pinned: Arc<dyn NativeClientTestExt<NativeChannel<String>>> =
        <dyn NativeClientTestExt<NativeChannel<String>>>::new(CompactProtocol, pinned);
    let message = pinned
        .echo("pinned")
        .await
        .err()
        .map_or_default(|error| error.to_string());
    assert!(
        message.contains("names nobody"),
        "expected the pinned channel to refuse the anonymous peer, got {message:?}"
    );
    Ok(())
}

#[fbinit::test]
async fn tls_pins_the_peer_identity() -> Result<()> {
    let certificates = Certificates::mint()?;
    let server = TestServer::secure(&certificates)?;
    let stranger = identity("somebody_else");

    let pinned = nativeclient::ChannelBuilder::<BySanUri>::from_sock_addr(server.address)
        .tls(
            Tls::builder()
                .certificate_paths(native_tls_paths(&certificates))
                .expected_identities([stranger.clone()]),
        )
        .conn_timeout(Duration::from_secs(5))
        .recv_timeout(Duration::from_secs(30))
        .channel_pool(false)
        .build_channel()?;
    let client: Arc<dyn NativeClientTestExt<NativeChannel<String>>> =
        <dyn NativeClientTestExt<NativeChannel<String>>>::new(CompactProtocol, pinned);
    assert!(
        client.echo("hello").await.is_err(),
        "a peer that is none of the expected identities must not be talked to"
    );

    let unpinned = nativeclient::ChannelBuilder::<BySanUri>::from_sock_addr(server.address)
        .tls(
            Tls::builder()
                .certificate_paths(native_tls_paths(&certificates))
                .expected_identities([stranger])
                .peer_identity(Check::Observe),
        )
        .conn_timeout(Duration::from_secs(5))
        .recv_timeout(Duration::from_secs(30))
        .channel_pool(false)
        .build_channel()?;
    let client: Arc<dyn NativeClientTestExt<NativeChannel<String>>> =
        <dyn NativeClientTestExt<NativeChannel<String>>>::new(CompactProtocol, unpinned);
    assert_eq!(
        client.echo("hello").await?,
        "hello",
        "the same mismatch should pass once nobody is enforcing it"
    );
    Ok(())
}

#[fbinit::test]
async fn native_over_a_unix_socket() -> Result<()> {
    let server = TestServer::start()?;
    let channel = NativeChannelBuilder::from_path(&server.socket)
        .plaintext()
        .conn_timeout(Duration::from_secs(5))
        .recv_timeout(Duration::from_secs(30))
        .build_channel()?;
    let client = <dyn NativeClientTestExt<NativeChannel>>::new(CompactProtocol, channel);
    echo_round_trip(&*client).await?;
    big_response(&*client, BIG).await?;
    Ok(())
}

#[fbinit::test]
async fn native_tls_over_a_unix_socket() -> Result<()> {
    let certificates = Certificates::mint()?;
    let server = TestServer::secure(&certificates)?;
    let channel = nativeclient::ChannelBuilder::<BySanUri>::from_path(&server.socket)
        .tls(
            Tls::builder()
                .certificate_paths(native_tls_paths(&certificates))
                .expected_identities([identity(SERVER_NAME)]),
        )
        .conn_timeout(Duration::from_secs(5))
        .recv_timeout(Duration::from_secs(30))
        .build_channel_observing()?;
    let client =
        <dyn NativeClientTestExt<NativeChannel<String, Observed>>>::new(CompactProtocol, channel);
    echo_round_trip(&*client).await?;
    big_response(&*client, BIG).await?;

    let observed = client
        .transport()
        .peer_identities()
        .ok_or_else(|| anyhow!("an observed channel should have recorded the peer"))?;
    assert!(
        observed.contains(&identity(SERVER_NAME)),
        "the server should have named itself, got {observed:?}"
    );

    let options = nativeclient::RpcOptions::builder()
        .fds_to_send(vec![pipe_holding("first")?, pipe_holding("second")?])
        .build();
    assert_eq!(
        client.readPassedFds_with_rpc_opts(options).await?,
        "first\nsecond"
    );
    echo_round_trip(&*client).await?;
    let options = nativeclient::RpcOptions::builder()
        .fds_to_send(vec![pipe_holding("third")?])
        .build();
    assert_eq!(client.readPassedFds_with_rpc_opts(options).await?, "third");
    Ok(())
}

#[fbinit::test]
async fn native_unary_reply_cap_rejects_complete_and_fragmented_payloads() -> Result<()> {
    let server = TestServer::start()?;
    for (limit, rejected) in [(2048usize, 8192i64), (0xff_ffff, FRAGMENTED)] {
        let channel = NativeChannelBuilder::from_sock_addr(server.address)
            .plaintext()
            .channel_pool(false)
            .recv_timeout(Duration::from_secs(30))
            .unary_response_limit(limit.try_into()?)
            .build_channel()?;
        let client: Arc<dyn NativeClientTestExt<NativeChannel>> =
            <dyn NativeClientTestExt<NativeChannel>>::new(CompactProtocol, channel);
        assert_eq!(client.makeBlob(512).await?.len(), 512);
        let error = client
            .makeBlob(rejected)
            .await
            .expect_err("reply above the complete-message cap");
        assert!(
            format!("{error:#}").contains("reply exceeds byte limit"),
            "{error:#}"
        );
        assert_eq!(
            client.echo("after limited reply").await?,
            "after limited reply"
        );
    }
    Ok(())
}

#[fbinit::test]
async fn native_unary_reply_cap_rejects_compression_before_expansion() -> Result<()> {
    let server = TestServer::start()?;
    let channel = NativeChannelBuilder::from_sock_addr(server.address)
        .plaintext()
        .channel_pool(false)
        .recv_timeout(Duration::from_secs(30))
        .unary_response_limit(4096.try_into()?)
        .build_channel()?;
    let client: Arc<dyn NativeClientTestExt<NativeChannel>> =
        <dyn NativeClientTestExt<NativeChannel>>::new(CompactProtocol, channel);
    let options = nativeclient::RpcOptions::builder()
        .compression(
            nativeclient::CompressionConfig::builder()
                .codec(nativeclient::Codec::Zstd(
                    nativeclient::CompressionLevel::Default,
                ))
                .build(),
        )
        .build();
    let error = client
        .makeBlob_with_rpc_opts(8192, options)
        .await
        .expect_err("compressed replies are not permitted with a unary byte cap");
    assert!(
        format!("{error:#}").contains("compressed unary reply"),
        "{error:#}"
    );
    assert_eq!(
        client.echo("after compressed reply").await?,
        "after compressed reply"
    );
    Ok(())
}

#[fbinit::test]
async fn native_unary_reply_cap_rejects_oversized_error_frames() -> Result<()> {
    use tokio::io::AsyncReadExt;
    use tokio::io::AsyncWriteExt;
    async fn request(socket: &mut tokio::net::TcpStream) -> Result<u32> {
        loop {
            let mut length = [0u8; 3];
            socket.read_exact(&mut length).await?;
            let size = (usize::from(length[0]) << 16)
                | (usize::from(length[1]) << 8)
                | usize::from(length[2]);
            assert!((6..=64 * 1024).contains(&size));
            let mut body = vec![0; size];
            socket.read_exact(&mut body).await?;
            if u16::from_be_bytes([body[4], body[5]]) >> 10 == 4 {
                return Ok(u32::from_be_bytes(body[..4].try_into().unwrap()));
            }
        }
    }
    async fn frame(
        socket: &mut tokio::net::TcpStream,
        stream: u32,
        kind: u16,
        payload: &[u8],
    ) -> Result<()> {
        let size = payload.len() + 6;
        let mut bytes = vec![(size >> 16) as u8, (size >> 8) as u8, size as u8];
        bytes.extend_from_slice(&stream.to_be_bytes());
        bytes.extend_from_slice(&kind.to_be_bytes());
        bytes.extend_from_slice(payload);
        socket.write_all(&bytes).await?;
        Ok(())
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let peer = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await?;
        let stream = request(&mut socket).await?;
        let error = rpc_metadata::ResponseRpcError {
            what_utf8: Some("x".repeat(8192)),
            ..Default::default()
        };
        let mut body = 0x0000_0202u32.to_be_bytes().to_vec();
        body.extend_from_slice(&fbthrift::compact_protocol::serialize(error));
        frame(&mut socket, stream, 11 << 10, &body).await?;
        let stream = request(&mut socket).await?;
        // PAYLOAD metadata, NEXT and COMPLETE; a compact echo result at field 0.
        frame(
            &mut socket,
            stream,
            (10 << 10) | 0x160,
            &[0, 0, 1, 0, 8, 0, 2, b'o', b'k', 0],
        )
        .await?;
        Ok::<_, anyhow::Error>(())
    });
    let channel = NativeChannelBuilder::from_sock_addr(address)
        .plaintext()
        .channel_pool(false)
        .unary_response_limit(2048.try_into()?)
        .recv_timeout(Duration::from_secs(5))
        .build_channel()?;
    let client: Arc<dyn NativeClientTestExt<NativeChannel>> =
        <dyn NativeClientTestExt<NativeChannel>>::new(CompactProtocol, channel);
    let error = client
        .echo("large error")
        .await
        .expect_err("ERROR frame above unary byte cap");
    assert!(
        format!("{error:#}").contains("Rocket error exceeds byte limit"),
        "{error:#}"
    );
    assert_eq!(client.echo("after error").await?, "ok");
    peer.await??;
    Ok(())
}

/// What `wasm/lib.rs` checks, in order.
const WASM_CHECKS: [&str; 16] = [
    "rocket",
    "declared exception",
    "stream",
    "sink",
    "5 MiB each way",
    "checksum",
    "timeout",
    "compression",
    "header",
    "header upgraded to rocket",
    "http",
    "unix socket",
    "tls",
    "tls with the CA from the environment",
    "tls refuses a pinned stranger",
    "refused",
];

/// nativeclient built for WebAssembly (`wasm/lib.rs`), run by Node against the
/// same servers. Node has to exit by itself afterwards, which it does only once
/// every socket and timer the client made is gone.
#[test]
fn a_wasm_build_calls_from_node() -> Result<()> {
    let server = TestServer::start()?;
    let certificates = Certificates::mint()?;
    let secure = TestServer::secure(&certificates)?;
    let node = std::env::var("NODE").context("NODE names node and is set by the buck rule")?;
    let client = std::env::var("WASM_CLIENT")
        .context("WASM_CLIENT names the wasm-bindgen output and is set by the buck rule")?;
    // Absolute, because `require` reads anything else as a package name.
    let client = std::fs::canonicalize(PathBuf::from(client).join("client.js"))
        .context("finding the wasm-bindgen output")?;
    let child = Command::new(&node)
        .arg("-e")
        .arg(
            "const [client, plain, unix, secure, cert, key, ca] = process.argv.slice(1); \
             require(client).smoke(Number(plain), unix, Number(secure), cert, key, ca).then(\
             (checked) => process.stdout.write(checked), \
             (error) => { process.stderr.write(String(error)); process.exitCode = 1; })",
        )
        .arg(client)
        .arg(server.address.port().to_string())
        .arg(&server.socket)
        .arg(secure.address.port().to_string())
        .arg(certificates.client_cert())
        .arg(certificates.client_key())
        .arg(certificates.ca())
        .env("THRIFT_TLS_CL_CA_PATH", certificates.ca())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("spawning {node}"))?;

    let pid = child.id();
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = sender.send(child.wait_with_output());
    });
    let Ok(output) = receiver.recv_timeout(Duration::from_secs(120)) else {
        // SAFETY: node has not been reaped, so the pid is still its own.
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
        bail!(
            "node was still running after two minutes: the client left something on its event loop"
        );
    };
    let output = output.context("waiting for node")?;
    if !output.status.success() {
        bail!(
            "the wasm client failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    assert_eq!(
        String::from_utf8(output.stdout)?
            .lines()
            .collect::<Vec<_>>(),
        WASM_CHECKS
    );
    Ok(())
}
