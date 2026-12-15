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

use std::fmt::Display;
use std::io::ErrorKind;
use std::io::IsTerminal;
use std::io::Write;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::Context;
use nativeclient::Endpoint;
use tracing_subscriber::fmt::format::FmtSpan;
use tracing_subscriber::fmt::time::ChronoLocal;

// TODO(kehn): make buck optional for open source?
const START_SERVER: &str = "buck2 run fbcode//thrift/lib/rust/client/examples/server:server";

pub(crate) fn run(
    name: &str,
    trace: bool,
    server: &Endpoint,
    example: impl FnOnce() -> anyhow::Result<()>,
) -> ExitCode {
    let level = if trace { "trace" } else { "warn" };
    tracing_subscriber::fmt()
        .with_env_filter(format!(
            "nativeclient={level},nativeclient_example_clients={level},{name}={level}"
        ))
        .with_span_events(FmtSpan::NEW | FmtSpan::CLOSE)
        .with_timer(ChronoLocal::rfc_3339())
        .with_writer(std::io::stderr)
        .with_ansi(std::io::stderr().is_terminal())
        .log_internal_errors(false)
        .init();
    let Err(error) = example() else {
        return ExitCode::SUCCESS;
    };
    if listening(server) {
        note(format_args!("{name}: {}", causes(&error)));
    } else {
        note(format_args!(
            "{name}: nothing is listening on {server}\n\
             Start the example server in another terminal first:\n  {START_SERVER}"
        ));
    }
    ExitCode::from(2)
}

pub(crate) fn say(line: impl Display) -> anyhow::Result<()> {
    match writeln!(std::io::stdout(), "{line}") {
        Err(error) if error.kind() == ErrorKind::BrokenPipe => std::process::exit(0),
        written => written.context("writing to stdout"),
    }
}

pub(crate) fn note(line: impl Display) {
    let _ = writeln!(std::io::stderr(), "{line}");
}

fn causes(error: &anyhow::Error) -> String {
    error
        .chain()
        .map(ToString::to_string)
        .reduce(|line, cause| {
            if line.contains(&cause) {
                line
            } else {
                format!("{line}: {cause}")
            }
        })
        .unwrap_or_default()
}

fn listening(server: &Endpoint) -> bool {
    match server {
        Endpoint::Inet(address) => {
            std::net::TcpStream::connect_timeout(address, Duration::from_secs(1)).is_ok()
        }
        Endpoint::Unix(path) => std::os::unix::net::UnixStream::connect(path).is_ok(),
    }
}
