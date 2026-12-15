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

//! Request/response example over TLS on a unix socket.
//!
//! Start the example server in another terminal, then connect to its unix
//! socket with the client certificate it minted:
//!
//! ```text
//! buck2 run fbcode//thrift/lib/rust/client/examples/server:server
//! buck2 run fbcode//thrift/lib/rust/client/examples:unix
//! ```

mod cli;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;
use futures::executor::block_on;
use nativeclient::CertificatePaths;
use nativeclient::Endpoint;
use nativeclient::NativeChannelBuilder;
use nativeclient::Tls;
use nativeclient_example_clients::make_Example;

/// Calls the example server's `echo` over TLS on its unix socket
#[derive(Parser)]
#[command(after_help = "\
Start the example server in another terminal first:
  buck2 run fbcode//thrift/lib/rust/client/examples/server:server
then:
  buck2 run fbcode//thrift/lib/rust/client/examples:unix")]
struct Args {
    /// The server's unix socket
    #[arg(default_value = "/tmp/nativeclient-example/example.sock")]
    path: PathBuf,
    /// The CA that signed the server's certificate
    #[arg(
        long,
        value_name = "PEM",
        default_value = "/tmp/nativeclient-example/ca.pem"
    )]
    ca: String,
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

fn main() -> ExitCode {
    let args = Args::parse();
    let server = Endpoint::Unix(args.path.clone());
    cli::run("unix", args.trace, &server, || unix(args))
}

fn unix(args: Args) -> anyhow::Result<()> {
    let client = NativeChannelBuilder::from_path(&args.path)
        .tls(Tls::builder().certificate_paths(CertificatePaths {
            cert_path: args.cert,
            key_path: args.key,
            ca_path: args.ca,
        }))
        .build_client(make_Example)?; // patternlint-disable-line rust-sr-client-creation-method
    cli::say(block_on(client.echo("hello over TLS on a unix socket"))?)
}
