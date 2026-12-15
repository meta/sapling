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

//! TLS and server identity example client.
//!
//! Core `nativeclient` reads no identities out of a certificate, so this brings
//! its own: a [`PeerIdentityReader`] that takes the URIs among the
//! certificate's subject alternative names, installed with [`ChannelDefaults`].
//!
//! Start the example server in another terminal, then connect to its TLS port
//! with the client certificate it minted:
//!
//! ```text
//! buck2 run fbcode//thrift/lib/rust/client/examples/server:server
//! buck2 run fbcode//thrift/lib/rust/client/examples:identity
//! ```
//!
//! `--expect spiffe://example.org/somebody_else` shows the refusal.

mod cli;

use std::net::SocketAddr;
use std::process::ExitCode;
use std::sync::Arc;

use clap::Parser;
use futures::executor::block_on;
use nativeclient::CallerCa;
use nativeclient::CertificatePaths;
use nativeclient::ChannelBuilder;
use nativeclient::ChannelDefaults;
use nativeclient::ClientAuth;
use nativeclient::Endpoint;
use nativeclient::HandshakeObservation;
use nativeclient::PeerIdentityReader;
use nativeclient::Tls;
use nativeclient::TlsDefaults;
use nativeclient::Transport;
use nativeclient_example_clients::make_Example;
use rustls::pki_types::CertificateDer;
use x509_parser::extensions::GeneralName;

/// Calls the example server over TLS, holding it to a URI its certificate
/// names, and reports the URIs the handshake saw
#[derive(Parser)]
#[command(after_help = "\
Start the example server in another terminal first:
  buck2 run fbcode//thrift/lib/rust/client/examples/server:server
then:
  buck2 run fbcode//thrift/lib/rust/client/examples:identity
  buck2 run fbcode//thrift/lib/rust/client/examples:identity -- \\
      --expect spiffe://example.org/somebody_else")]
struct Args {
    /// The server's TLS address
    #[arg(default_value = "[::1]:7401")]
    address: SocketAddr,
    /// A URI the server's certificate must carry among its subject alternative
    /// names
    #[arg(
        long,
        value_name = "URI",
        default_value = "spiffe://example.org/nativeclient_example_server"
    )]
    expect: String,
    /// The CA that signed the server's certificate
    #[arg(
        long,
        value_name = "PEM",
        default_value = "/tmp/nativeclient-example/ca.pem"
    )]
    ca: String,
    // TODO(kehn): we should support `cert` being a combined cert+key .pem
    /// The certificate this client presents, which the server asks for
    #[arg(
        long,
        value_name = "PEM",
        default_value = "/tmp/nativeclient-example/client.crt"
    )]
    cert: String,
    /// The private key of the certificate this client presents
    #[arg(
        long,
        value_name = "PEM",
        default_value = "/tmp/nativeclient-example/client.key"
    )]
    key: String,
    /// Log what the client does on stderr
    #[arg(long)]
    trace: bool,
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
                GeneralName::URI(uri) => Some((*uri).to_owned()),
                _ => None,
            })
            .collect())
    }

    fn describe(&self, identity: &String) -> String {
        identity.clone()
    }
}

struct SanUriDefaults;

impl ChannelDefaults for SanUriDefaults {
    type Identity = String;
    type Ca = CallerCa;

    fn identity_reader() -> Option<Arc<dyn PeerIdentityReader<String>>> {
        Some(Arc::new(SanUris))
    }

    fn tls(_: &Transport) -> TlsDefaults {
        TlsDefaults::default()
    }
}

fn main() -> ExitCode {
    let args = Args::parse();
    let server = Endpoint::Inet(args.address);
    cli::run("identity", args.trace, &server, || identity(args))
}

fn identity(args: Args) -> anyhow::Result<()> {
    let (client, handshake) = ChannelBuilder::<SanUriDefaults>::from_sock_addr(args.address)
        .tls(
            Tls::builder()
                .certificate_paths(CertificatePaths {
                    cert_path: args.cert,
                    key_path: args.key,
                    ca_path: args.ca,
                })
                .expected_identities([args.expect]),
        )
        .build_client_observing(make_Example)?; // patternlint-disable-line rust-sr-client-creation-method
    let reply = block_on(client.echo("hello over TLS"))?;
    if let Some(seen) = handshake.observation() {
        report(seen);
    }
    cli::say(reply)
}

fn report(seen: HandshakeObservation<String>) {
    let identities = seen.identities.unwrap_or_default();
    cli::note(format_args!(
        "The server's certificate names {}",
        identities.join(", ")
    ));
    if let Some(subject) = seen.subject {
        cli::note(format_args!("Its subject is {subject}"));
    }
    cli::note(match seen.client_auth {
        ClientAuth::Sent => "The server asked for a client certificate, and got one",
        ClientAuth::RequestedNoMatch => {
            "The server asked for a client certificate, and there was none to send"
        }
        ClientAuth::NotRequested => "The server did not ask for a client certificate",
        ClientAuth::Unobserved => "Whether the server asked for a client certificate is unknown",
    });
    if let Some(alpn) = seen.alpn {
        cli::note(format_args!(
            "Both ends agreed on ALPN {}",
            String::from_utf8_lossy(&alpn)
        ));
    }
}
