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

//! Example client that "tours" the various calls that can be made. A
//! request/response, a stream, a sink, a bidi stream, and an interaction.
//!
//! Start the example server in another terminal, then run the tour:
//!
//! ```text
//! buck2 run fbcode//thrift/lib/rust/client/examples/server:server
//! buck2 run fbcode//thrift/lib/rust/client/examples:tour
//! ```

mod cli;

use std::net::SocketAddr;
use std::process::ExitCode;

use clap::Parser;
use futures::StreamExt;
use futures::TryFutureExt;
use futures::TryStreamExt;
use futures::executor::block_on;
use futures::future::try_join;
use futures::stream;
use nativeclient::Endpoint;
use nativeclient::NativeChannelBuilder;
use nativeclient_example_clients::Example;
use nativeclient_example_clients::make_Example;

/// Runs a request/response, a stream, a sink, a bidi stream, and an
/// interaction against the example server
#[derive(Parser)]
#[command(after_help = "\
Start the example server in another terminal first:
  buck2 run fbcode//thrift/lib/rust/client/examples/server:server
then:
  buck2 run fbcode//thrift/lib/rust/client/examples:tour")]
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
    cli::run("tour", args.trace, &server, || tour(args.address))
}

fn tour(address: SocketAddr) -> anyhow::Result<()> {
    let client = NativeChannelBuilder::from_sock_addr(address)
        .plaintext()
        .build_client(make_Example)?; // patternlint-disable-line rust-sr-client-creation-method
    block_on(every_kind_of_call(&*client))
}

async fn every_kind_of_call(client: &dyn Example) -> anyhow::Result<()> {
    cli::note("request/response: echo(\"hello\")");
    cli::say(client.echo("hello").await?)?;

    cli::note("stream: words(\"one word at a time\")");
    let mut words = client.words("one word at a time").await?;
    while let Some(word) = words.next().await {
        cli::say(word?)?;
    }

    cli::note("sink: count(), fed red, green and blue");
    let sink = client.count().await?;
    let colours = stream::iter(["red", "green", "blue"].map(|colour| Ok(colour.to_owned())));
    cli::say((sink.sink)(colours.boxed()).await?)?;

    cli::note("bidirectional stream: shout(), fed quiet and please");
    let (shouted, sink) = client.shout().await?;
    let said = stream::iter(["quiet", "please"].map(|word| Ok(word.to_owned())));
    try_join(
        sink(said.boxed()).err_into(),
        shouted
            .err_into()
            .try_for_each(|word| async move { cli::say(word) }),
    )
    .await?;

    cli::note("interaction: a Tally, adding 1, 2 and 3");
    let tally = client.createTally()?;
    for amount in [1, 2, 3] {
        cli::say(tally.add(amount).await?)?;
    }
    Ok(())
}
