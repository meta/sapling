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

//! Failure handling examples for a client.
//!
//! Start the example server in another terminal, then:
//!
//! ```text
//! buck2 run fbcode//thrift/lib/rust/client/examples/server:server
//! buck2 run fbcode//thrift/lib/rust/client/examples:errors
//! ```

mod cli;

use std::net::SocketAddr;
use std::net::TcpListener;
use std::process::ExitCode;
use std::time::Duration;

use clap::Parser;
use fbthrift::ApplicationExceptionErrorCode;
use futures::executor::block_on;
use nativeclient::Endpoint;
use nativeclient::NativeChannelBuilder;
use nativeclient::Retry;
use nativeclient::RetryableError;
use nativeclient::ThriftError;
use nativeclient::ThriftErrorExt;
use nativeclient::Transience;
use nativeclient::TransportError;
use nativeclient_example::Failure;
use nativeclient_example_clients::errors::example::FailError;
use nativeclient_example_clients::make_Example;

/// Has the example server fail in various ways and reports each
#[derive(Parser)]
#[command(after_help = "\
Start the example server in another terminal first:
  buck2 run fbcode//thrift/lib/rust/client/examples/server:server
then:
  buck2 run fbcode//thrift/lib/rust/client/examples:errors")]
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
    cli::run("errors", args.trace, &server, || errors(args.address))
}

fn errors(address: SocketAddr) -> anyhow::Result<()> {
    let client = NativeChannelBuilder::from_sock_addr(address)
        .plaintext()
        .recv_timeout(Duration::from_millis(500))
        .build_client(make_Example)?; // patternlint-disable-line rust-sr-client-creation-method
    for how in [
        Failure::REFUSE,
        Failure::CRASH,
        Failure::SHED,
        Failure::STALL,
    ] {
        cli::say(format_args!(
            "fail({how}): {}",
            told(block_on(client.fail(&how)))
        ))?;
    }

    let nobody = TcpListener::bind("[::1]:0")?.local_addr()?;
    let client = NativeChannelBuilder::from_sock_addr(nobody)
        .plaintext()
        .build_client(make_Example)?; // patternlint-disable-line rust-sr-client-creation-method
    cli::say(format_args!(
        "fail(REFUSE) where nothing listens: {}",
        told(block_on(client.fail(&Failure::REFUSE)))
    ))
}

fn told(result: Result<(), FailError>) -> String {
    let error = match result {
        Ok(()) => return "answered".to_owned(),
        Err(FailError::refusal(refusal)) => {
            return format!("the Refusal it declares: {}", refusal.reason);
        }
        Err(FailError::ApplicationException(exception)) => {
            return match exception.type_ {
                ApplicationExceptionErrorCode::Loadshedding => {
                    format!("shed, so send it again later: {}", exception.message)
                }
                kind => format!(
                    "an exception it doesn't declare, {kind:?}: {}",
                    exception.message
                ),
            };
        }
        Err(FailError::ThriftError(error)) => error,
    };
    let what = match error.thrift_error() {
        Some(ThriftError::Transport(TransportError::Timeout(after))) => {
            format!("no answer within {after:?}")
        }
        Some(ThriftError::Transport(TransportError::ConnectRefused { peer, .. })) => {
            format!("refused, nothing listens on {peer}")
        }
        _ => format!("{error:#}"),
    };
    let advice = match error.retry() {
        Retry::Immediately => "send it again".to_owned(),
        Retry::MaybeTransient(Transience::ConnectTimeout(after)) => {
            format!("maybe send it again, allowing longer than {after:?} to connect")
        }
        Retry::Never => "don't send it again".to_owned(),
    };
    format!("{what}; {advice}")
}
