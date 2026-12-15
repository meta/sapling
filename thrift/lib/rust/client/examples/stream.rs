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

//! Example streaming response client.
//!
//! Each line is send and the server streams back the response a word at a time
//! waiting slightly between each word.
//!
//! ```text
//! buck2 run fbcode//thrift/lib/rust/client/examples/server:server
//! echo 'one word at a time' | buck2 run fbcode//thrift/lib/rust/client/examples:stream
//! ```

mod cli;

use std::io::IsTerminal;
use std::net::SocketAddr;
use std::process::ExitCode;

use clap::Parser;
use futures::executor::block_on;
use futures::executor::block_on_stream;
use nativeclient::Endpoint;
use nativeclient::NativeChannelBuilder;
use nativeclient_example_clients::make_Example;

/// Streams each line of stdin back from the example server one word at a time
#[derive(Parser)]
#[command(after_help = "\
Start the example server in another terminal first:
  buck2 run fbcode//thrift/lib/rust/client/examples/server:server
then:
  echo 'one word at a time' | buck2 run fbcode//thrift/lib/rust/client/examples:stream")]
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
    cli::run("stream", args.trace, &server, || stream(args.address))
}

fn stream(address: SocketAddr) -> anyhow::Result<()> {
    let client = NativeChannelBuilder::from_sock_addr(address)
        .plaintext()
        .build_client(make_Example)?; // patternlint-disable-line rust-sr-client-creation-method
    if std::io::stdin().is_terminal() {
        cli::note("Type a line to send it, and Ctrl-D to stop.");
    }
    for line in std::io::stdin().lines() {
        let words = block_on(client.words(&line?))?;
        for word in block_on_stream(words) {
            cli::say(word?)?;
        }
    }
    Ok(())
}
