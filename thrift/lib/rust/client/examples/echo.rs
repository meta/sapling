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

//! Request/response example client.
//!
//! Each line of stdin goes to the `echo` method and each reply is printed back
//! to stdout.
//!
//! Start the example server in another terminal, then pipe lines in:
//!
//! ```text
//! buck2 run fbcode//thrift/lib/rust/client/examples/server:server
//! echo hello | buck2 run fbcode//thrift/lib/rust/client/examples:echo
//! ```

mod cli;

use std::io::IsTerminal;
use std::net::SocketAddr;
use std::process::ExitCode;

use clap::Parser;
use futures::executor::block_on;
use nativeclient::Endpoint;
use nativeclient::NativeChannelBuilder;
use nativeclient_example_clients::make_Example;

/// Sends each line of stdin to the example server's `echo`, and prints each reply
#[derive(Parser)]
#[command(after_help = "\
Start the example server in another terminal first:
  buck2 run fbcode//thrift/lib/rust/client/examples/server:server
then:
  echo hello | buck2 run fbcode//thrift/lib/rust/client/examples:echo")]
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
    cli::run("echo", args.trace, &server, || echo(args.address))
}

fn echo(address: SocketAddr) -> anyhow::Result<()> {
    let client = NativeChannelBuilder::from_sock_addr(address)
        .plaintext()
        .build_client(make_Example)?; // patternlint-disable-line rust-sr-client-creation-method
    if std::io::stdin().is_terminal() {
        cli::note("Type a line to send it, and Ctrl-D to stop.");
    }
    for line in std::io::stdin().lines() {
        cli::say(block_on(client.echo(&line?))?)?;
    }
    Ok(())
}
