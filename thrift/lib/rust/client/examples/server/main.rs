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

//! The server every nativeclient example talks to.
//!
//! ```text
//! buck2 run fbcode//thrift/lib/rust/client/examples/server:server
//! ```

mod certificates;

use std::fmt::Display;
use std::fmt::Write as _;
use std::fs::TryLockError;
use std::io::Write as _;
use std::net::SocketAddr;
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;
use std::path::PathBuf;
use std::process::ExitCode;
use std::process::Stdio;
use std::time::Duration;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use clap::Parser;
use nix::sys::signal::Signal;
use nix::sys::signal::kill;
use nix::unistd::Pid;
use tokio::io::AsyncBufReadExt;
use tokio::io::BufReader;
use tokio::process::Child;
use tokio::process::Command;
use tokio::signal::unix::SignalKind;
use tokio::signal::unix::signal;

use crate::certificates::CLIENT_NAME;
use crate::certificates::Certificates;
use crate::certificates::SERVER_NAME;
use crate::certificates::spiffe_id;

const CPP_SERVER: &str = "thrift/lib/rust/client/examples/server/example_server";
const EXAMPLES: &str = "fbcode//thrift/lib/rust/client/examples";

/// Serves an example Thrift server until SIGINT.
///
/// Mints a throwaway CA and the server and client certificates it signs, then
/// serves `Example` on a cleartext port (rocket and HTTP/2), a TLS port and a
/// unix socket over TLS, and prints the command that runs each example against
/// it. `--tls-cert` and `--tls-ca` serve TLS with existing credentials instead.
#[derive(Parser)]
struct Args {
    /// Where to listen in cleartext, for rocket and HTTP/2
    #[arg(long, value_name = "ADDRESS", default_value = "[::1]:7400")]
    plaintext: SocketAddr,
    /// Where to listen over TLS
    #[arg(long, value_name = "ADDRESS", default_value = "[::1]:7401")]
    tls: SocketAddr,
    /// The unix socket to listen on over TLS [default: DIR/example.sock, under --certificates]
    #[arg(long, value_name = "PATH")]
    unix: Option<PathBuf>,
    /// Where to write the CA and certificates, removed again on exit
    #[arg(long, value_name = "DIR", default_value = "/tmp/nativeclient-example")]
    certificates: PathBuf,
    /// Serve TLS with this certificate rather than minting one
    #[arg(long, value_name = "PEM", requires = "tls_ca")]
    tls_cert: Option<PathBuf>,
    /// The private key of --tls-cert [default: the --tls-cert file, for a PEM holding both]
    #[arg(long, value_name = "PEM", requires = "tls_cert")]
    tls_key: Option<PathBuf>,
    /// The CA that signs the client certificates TLS accepts, with --tls-cert
    #[arg(long, value_name = "PEM", requires = "tls_cert")]
    tls_ca: Option<PathBuf>,
}

enum Credentials {
    Minted(Certificates),
    Given {
        cert: PathBuf,
        key: PathBuf,
        ca: PathBuf,
    },
}

impl Credentials {
    fn of(args: &Args) -> Self {
        match (&args.tls_cert, &args.tls_ca) {
            (Some(cert), Some(ca)) => Credentials::Given {
                cert: cert.clone(),
                key: args.tls_key.clone().unwrap_or_else(|| cert.clone()),
                ca: ca.clone(),
            },
            _ => Credentials::Minted(Certificates::in_directory(&args.certificates)),
        }
    }

    fn served(&self) -> [&Path; 3] {
        match self {
            Credentials::Minted(certificates) => [
                &certificates.server_cert,
                &certificates.server_key,
                &certificates.ca,
            ],
            Credentials::Given { cert, key, ca } => [cert, key, ca],
        }
    }

    fn minted(&self) -> impl Iterator<Item = &Path> {
        match self {
            Credentials::Minted(certificates) => Some(certificates.files()),
            Credentials::Given { .. } => None,
        }
        .into_iter()
        .flatten()
    }
}

fn main() -> ExitCode {
    let mut args = Args::parse();
    args.unix
        .get_or_insert_with(|| args.certificates.join("example.sock"));
    let served = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("starting tokio")
        .and_then(|runtime| runtime.block_on(serve(&args)));
    match served {
        Ok(code) => code,
        Err(error) => {
            let _ = writeln!(std::io::stderr(), "server: {error:#}");
            ExitCode::from(2)
        }
    }
}

async fn serve(args: &Args) -> Result<ExitCode> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&args.certificates)
        .with_context(|| format!("creating {}", args.certificates.display()))?;
    let lock_path = args.certificates.join("lock");
    let lock = std::fs::File::create(&lock_path)
        .with_context(|| format!("creating {}", lock_path.display()))?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => bail!(
            "another example server is running from {}",
            args.certificates.display()
        ),
        Err(TryLockError::Error(error)) => {
            return Err(error).with_context(|| format!("locking {}", lock_path.display()));
        }
    }
    let credentials = Credentials::of(args);
    let served = async {
        if let Credentials::Minted(certificates) = &credentials {
            certificates.mint()?;
        }
        run(args, &credentials).await
    }
    .await;
    for file in credentials
        .minted()
        .chain([socket(args), lock_path.as_path()])
    {
        let _ = std::fs::remove_file(file);
    }
    let _ = std::fs::remove_dir(&args.certificates);
    served
}

async fn run(args: &Args, credentials: &Credentials) -> Result<ExitCode> {
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let binary = buck_resources::get(CPP_SERVER).context("finding the C++ server")?;
    let [cert, key, ca] = credentials.served();
    let mut server = Command::new(&binary)
        .arg(format!("--plaintext={}", args.plaintext))
        .arg(format!("--tls={}", args.tls))
        .arg(format!("--unix_socket={}", socket(args).display()))
        .arg(format!("--tls_cert={}", cert.display()))
        .arg(format!("--tls_key={}", key.display()))
        .arg(format!("--tls_ca={}", ca.display()))
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("starting {}", binary.display()))?;

    let stdout = server
        .stdout
        .take()
        .context("the server's stdout is piped")?;
    let mut announced = String::new();
    BufReader::new(stdout)
        .read_line(&mut announced)
        .await
        .context("reading which ports the server listens on")?;
    let Some((plaintext, tls)) = ports(&announced) else {
        let status = server.wait().await?;
        bail!("the C++ server stopped before it was listening ({status})");
    };
    let plaintext = SocketAddr::new(args.plaintext.ip(), plaintext);
    let tls = SocketAddr::new(args.tls.ip(), tls);
    let _ = write!(
        std::io::stdout(),
        "{}",
        summary(args, plaintext, tls, credentials)
    );

    let stop = tokio::select! {
        status = server.wait() => bail!("the C++ server stopped by itself ({})", status?),
        _ = interrupt.recv() => Signal::SIGINT,
        _ = terminate.recv() => Signal::SIGTERM,
    };
    stopped(&mut server, stop).await?;
    Ok(ExitCode::from(128 + stop as u8))
}

fn ports(announced: &str) -> Option<(u16, u16)> {
    let (plaintext, tls) = announced.trim().split_once(' ')?;
    Some((plaintext.parse().ok()?, tls.parse().ok()?))
}

async fn stopped(server: &mut Child, stop: Signal) -> Result<()> {
    if let Some(pid) = server.id().and_then(|pid| i32::try_from(pid).ok()) {
        let _ = kill(Pid::from_raw(pid), stop);
    }
    if tokio::time::timeout(Duration::from_secs(5), server.wait())
        .await
        .is_err()
    {
        server.kill().await?;
    }
    Ok(())
}

fn summary(
    args: &Args,
    plaintext: SocketAddr,
    tls: SocketAddr,
    credentials: &Credentials,
) -> String {
    let mut text = String::from("Serving Example until Ctrl-C on\n");
    table(
        &mut text,
        &[
            (
                plaintext.to_string(),
                "cleartext, for rocket and HTTP/2".to_owned(),
            ),
            (tls.to_string(), "TLS".to_owned()),
            (
                socket(args).display().to_string(),
                "TLS over a unix socket".to_owned(),
            ),
        ],
    );
    let mut commands = vec![
        format!(
            "echo hello | buck2 run {EXAMPLES}:echo -- {}",
            shell(plaintext)
        ),
        format!(
            "echo 'one word at a time' | buck2 run {EXAMPLES}:stream -- {}",
            shell(plaintext)
        ),
        format!("buck2 run {EXAMPLES}:tour -- {}", shell(plaintext)),
        format!("buck2 run {EXAMPLES}:http -- {}", shell(plaintext)),
        format!("buck2 run {EXAMPLES}:errors -- {}", shell(plaintext)),
    ];
    match credentials {
        Credentials::Minted(certificates) => {
            text.push_str("\nCertificates for this run, removed when it stops:\n");
            let files: Vec<_> = certificates
                .files()
                .map(|file| file.display().to_string())
                .into_iter()
                .zip([
                    "the CA".to_owned(),
                    format!(
                        "the server's certificate, naming {}",
                        spiffe_id(SERVER_NAME)
                    ),
                    "its key".to_owned(),
                    format!("a client certificate, naming {}", spiffe_id(CLIENT_NAME)),
                    "its key".to_owned(),
                ])
                .collect();
            table(&mut text, &files);
            let client = format!(
                "--ca {} --cert {} --key {}",
                shell(certificates.ca.display()),
                shell(certificates.client_cert.display()),
                shell(certificates.client_key.display()),
            );
            commands.extend([
                format!("buck2 run {EXAMPLES}:identity -- {} {client}", shell(tls)),
                format!(
                    "buck2 run {EXAMPLES}:unix -- {} {client}",
                    shell(socket(args).display())
                ),
            ]);
        }
        Credentials::Given { cert, key, ca } => {
            text.push_str("\nTLS credentials, left in place when it stops:\n");
            table(
                &mut text,
                &[
                    (
                        cert.display().to_string(),
                        "the server's certificate".to_owned(),
                    ),
                    (key.display().to_string(), "its key".to_owned()),
                    (
                        ca.display().to_string(),
                        "the CA a client's certificate must chain to".to_owned(),
                    ),
                ],
            );
        }
    }
    text.push_str("\nRun an example in another terminal:\n");
    for command in commands {
        let _ = writeln!(text, "  {command}");
    }
    text
}

fn socket(args: &Args) -> &std::path::Path {
    args.unix
        .as_deref()
        .expect("main sets a default under --certificates")
}

fn table(text: &mut String, rows: &[(String, String)]) {
    let width = rows.iter().map(|(left, _)| left.len()).max().unwrap_or(0);
    for (left, right) in rows {
        let _ = writeln!(text, "  {left:<width$}  {right}");
    }
}

fn shell(word: impl Display) -> String {
    let word = word.to_string();
    if word
        .chars()
        .all(|letter| letter.is_ascii_alphanumeric() || "_-./:".contains(letter))
    {
        word
    } else {
        format!("'{}'", word.replace('\'', r"'\''"))
    }
}
