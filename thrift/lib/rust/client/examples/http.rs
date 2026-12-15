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

//! Request/response example client over HTTP/2.
//!
//! HTTP/2 does not carry streams, sinks, or interactions.
//!
//! Start the example server in another terminal, then run the example:
//!
//! ```text
//! buck2 run fbcode//thrift/lib/rust/client/examples/server:server
//! buck2 run fbcode//thrift/lib/rust/client/examples:http
//! ```

mod cli;

use std::net::SocketAddr;
use std::process::ExitCode;

use clap::Parser;
use futures::executor::block_on;
use nativeclient::Endpoint;
use nativeclient::NativeChannelBuilder;
use nativeclient::Transport;
use nativeclient_example_clients::make_Example;

/// Calls the example server's `echo` over HTTP/2
#[derive(Parser)]
#[command(after_help = "\
Start the example server in another terminal first:
  buck2 run fbcode//thrift/lib/rust/client/examples/server:server
then:
  buck2 run fbcode//thrift/lib/rust/client/examples:http")]
struct Args {
    /// The server's cleartext address
    #[arg(default_value = "[::1]:7400")]
    address: SocketAddr,
    /// Log what the client does on stderr
    #[arg(long)]
    trace: bool,
}

fn main() -> ExitCode {
    let args = Args::parse();
    let server = Endpoint::Inet(args.address);
    cli::run("http", args.trace, &server, || http(args.address))
}

fn http(address: SocketAddr) -> anyhow::Result<()> {
    let client = NativeChannelBuilder::from_sock_addr(address)
        .plaintext()
        .transport(Transport::Http {
            host: address.to_string(),
            url: "/".to_owned(),
        })
        .build_client(make_Example)?; // patternlint-disable-line rust-sr-client-creation-method
    cli::say(block_on(client.echo("hello over HTTP/2"))?)
}
