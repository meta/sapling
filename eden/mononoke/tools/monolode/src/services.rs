/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Service definitions and process management: spawning, readiness
//! probes, port reuse, stopping and status primitives.

use std::collections::hash_map::DefaultHasher;
use std::hash::Hash;
use std::hash::Hasher;
use std::net::TcpStream;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;
use std::sync::Once;
use std::time::Duration;
use std::time::Instant;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use anyhow::ensure;
use fbthrift::ThriftEnum;
use repos::MononokeService;
use serde::Deserialize;
use serde::Serialize;
use strum::VariantArray;

use crate::deployment::Binary;
use crate::deployment::LocalDeployment;
use crate::deployment::write_atomic;

/// A service a local deployment runs. Its name also names its files:
/// `run/<service>.{pid,addr,sock,socket}` and `logs/<service>.log`.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize,
    clap::ValueEnum,
    strum::Display,
    strum::VariantArray
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
#[value(rename_all = "snake_case")]
pub(crate) enum Service {
    Slapi,
    Scs,
    Git,
    Lfs,
    LandService,
}

impl Service {
    /// The services `start` brings up when none are named. The rest are
    /// started on request.
    pub(crate) const CORE: [Service; 3] = [Self::Slapi, Self::Scs, Self::Git];

    pub(crate) fn binary(self) -> Binary {
        match self {
            Self::Slapi => Binary::Mononoke,
            Self::Scs => Binary::ScsServer,
            Self::Git => Binary::GitServer,
            Self::Lfs => Binary::LfsServer,
            Self::LandService => Binary::LandService,
        }
    }

    /// The MononokeService it loads its deployment view as.
    pub(crate) fn mononoke_service(self) -> MononokeService {
        match self {
            Self::Slapi => MononokeService::SLAPI_SERVER,
            Self::Scs => MononokeService::SCS_SERVER,
            Self::Git => MononokeService::GIT_SERVER,
            Self::Lfs => MononokeService::LFS_SERVER,
            Self::LandService => MononokeService::LAND_SERVICE,
        }
    }
}

pub(crate) fn common_args(deployment: &LocalDeployment) -> Vec<String> {
    vec![
        "--config".into(),
        deployment.config_dir().display().to_string(),
        "--deployment".into(),
        deployment.state.deployment.clone(),
        "--local-configerator-path".into(),
        deployment.configerator().display().to_string(),
        "--just-knobs-config-path".into(),
        "just_knobs.json".into(),
        "--acl-file".into(),
        deployment.dir.join("acls.json").display().to_string(),
    ]
}

/// Cache arguments shared by servers and one-shot tools. In fbcode
/// builds `local-only` is Cachelib with a local in-process cache and no
/// remote tier: it works in short-lived processes (this is what the
/// integration tests pass to mononoke_admin and testtool), and it keeps
/// one-shot tools consistent with the servers they inspect. Cachelib is
/// not available in open-source builds, which use disabled caching.
pub(crate) fn cache_args() -> Vec<String> {
    // Cachelib is only available in fbcode builds; the size and
    // cacheadmin arguments are meaningless without it.
    if !cfg!(fbcode_build) {
        return vec!["--cache-mode=disabled".into()];
    }
    vec![
        "--cache-mode=local-only".into(),
        "--cache-size-gb=1".into(),
        "--cachelib-disable-cacheadmin".into(),
    ]
}

fn run_file(deployment: &LocalDeployment, service: Service, ext: &str) -> PathBuf {
    deployment.run_dir().join(format!("{service}.{ext}"))
}

fn log_file(deployment: &LocalDeployment, service: Service) -> PathBuf {
    deployment.dir.join("logs").join(format!("{service}.log"))
}

/// Where a service writes its scuba samples, one JSON object per line.
pub(crate) fn scuba_log_file(deployment: &LocalDeployment, service: Service) -> PathBuf {
    deployment
        .dir
        .join("logs")
        .join(format!("{service}_scuba.json"))
}

/// The variable that sends Mononoke's scribe writes to files, one per
/// category, in the deployment's `scribe` directory instead of Scribe.
/// Code that logs to scribe outside the apps' `--scribe-logging-directory`
/// (bookmark and repo-event logging) reads only this variable.
pub(crate) const SCRIBE_DIR_VAR: &str = "MONONOKE_TEST_SCRIBE_LOGGING_DIRECTORY";

pub(crate) fn scribe_dir(deployment: &LocalDeployment) -> PathBuf {
    deployment.dir.join("scribe")
}

/// Longest Unix socket path to use: Linux socket addresses hold 108 bytes,
/// including the terminating NUL.
const SOCKET_PATH_MAX: usize = 100;

/// Where a service starting now serves `list` and `reload` requests:
/// `run/<service>.sock`, or, when that path is too long for a socket
/// address, a short one under the temp directory (or `/tmp`) named after
/// the deployment directory. `prepare_debug_socket` records the choice in
/// `run/<service>.socket`, which clients read with `debug_socket`.
fn choose_debug_socket(deployment: &LocalDeployment, service: Service) -> PathBuf {
    let path = run_file(deployment, service, "sock");
    if path.as_os_str().len() <= SOCKET_PATH_MAX {
        return path;
    }
    let mut hasher = DefaultHasher::new();
    deployment.dir.hash(&mut hasher);
    let name =
        Path::new(&format!("monolode-{:016x}", hasher.finish())).join(format!("{service}.sock"));
    // The temp directory can itself be deep (a test runner's TMPDIR);
    // /tmp always leaves room.
    let short = std::env::temp_dir().join(&name);
    if short.as_os_str().len() <= SOCKET_PATH_MAX {
        short
    } else {
        Path::new("/tmp").join(name)
    }
}

/// Creates `dir` readable only by this user, or checks that an existing
/// one is: a socket directory in a shared temp directory must not be one
/// another user prepared.
fn private_dir(dir: &Path) -> Result<()> {
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => return Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e).with_context(|| format!("creating {}", dir.display())),
    }
    let metadata =
        std::fs::symlink_metadata(dir).with_context(|| format!("checking {}", dir.display()))?;
    // SAFETY: getuid has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    ensure!(
        metadata.is_dir() && metadata.uid() == uid && metadata.mode() & 0o077 == 0,
        "{} must be a directory owned by this user and private to it",
        dir.display()
    );
    Ok(())
}

/// Whether `binary` takes `--debug-socket`. Production packages built
/// before the flag existed refuse it and exit at start. The answer is kept
/// in `run/debug-socket-support`, keyed by the binary's path, size and
/// modification time, so a start does not run `--help` each time.
fn supports_debug_socket_cached(deployment: &LocalDeployment, binary: &Path) -> Result<bool> {
    let metadata =
        std::fs::metadata(binary).with_context(|| format!("checking {}", binary.display()))?;
    let mtime = metadata
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    let key = format!("{}\t{}\t{}", binary.display(), metadata.len(), mtime);
    let cache = deployment.run_dir().join("debug-socket-support");
    let cached = std::fs::read_to_string(&cache).unwrap_or_default();
    if let Some(answer) = cached
        .lines()
        .find_map(|line| line.strip_prefix(&key)?.strip_prefix('\t'))
    {
        return Ok(answer == "yes");
    }
    let supported = supports_debug_socket(binary)?;
    let kept = cached
        .lines()
        .filter(|line| !line.starts_with(&format!("{}\t", binary.display())));
    let answer = format!("{key}\t{}", if supported { "yes" } else { "no" });
    let content: String = kept
        .chain(std::iter::once(answer.as_str()))
        .map(|line| format!("{line}\n"))
        .collect();
    write_atomic(&cache, &content)?;
    Ok(supported)
}

/// Whether `binary` takes `--debug-socket`, from its `--help`.
fn supports_debug_socket(binary: &Path) -> Result<bool> {
    let help = Command::new(binary)
        .arg("--help")
        .env("GLOG_minloglevel", "5")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .with_context(|| format!("running {} --help", binary.display()))?;
    ensure!(
        help.status.success(),
        "{} --help failed ({})",
        binary.display(),
        help.status
    );
    Ok(String::from_utf8_lossy(&help.stdout).contains("--debug-socket"))
}

/// Prepares the debug socket for a service starting now from `binary` and
/// records it in `run/<service>.socket`. None, with no record, when the
/// binary does not take `--debug-socket`: the service starts without one.
fn prepare_debug_socket(
    deployment: &LocalDeployment,
    service: Service,
    binary: &Path,
) -> Result<Option<PathBuf>> {
    let record = run_file(deployment, service, "socket");
    if !supports_debug_socket_cached(deployment, binary)? {
        std::fs::remove_file(&record).ok();
        return Ok(None);
    }
    let socket = choose_debug_socket(deployment, service);
    if let Some(dir) = socket.parent() {
        if dir.starts_with(&deployment.dir) {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        } else {
            private_dir(dir)?;
        }
    }
    write_atomic(&record, &format!("{}\n", socket.display()))?;
    Ok(Some(socket))
}

/// The debug socket a running service was started with.
/// None when it has none: its binary predates `--debug-socket`.
pub(crate) fn debug_socket(
    deployment: &LocalDeployment,
    service: Service,
) -> Result<Option<PathBuf>> {
    let record = run_file(deployment, service, "socket");
    match std::fs::read_to_string(&record) {
        Ok(path) => Ok(Some(PathBuf::from(path.trim_end()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", record.display())),
    }
}

pub(crate) fn read_addr(deployment: &LocalDeployment, service: Service) -> Option<String> {
    std::fs::read_to_string(run_file(deployment, service, "addr"))
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

pub(crate) fn parse_port(addr: &str) -> Option<u16> {
    addr.rsplit(':')
        .next()?
        .trim_matches(['[', ']'])
        .parse()
        .ok()
}

pub(crate) fn pid_alive(pid: i32) -> bool {
    // A service that exits while `start` still waits on it is our child:
    // reap it so the zombie does not count as alive. For any other pid,
    // waitpid fails with ECHILD.
    // SAFETY: waitpid with a null status pointer and kill with signal 0
    // only query process state.
    unsafe {
        if libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) == pid {
            return false;
        }
        libc::kill(pid, 0) == 0
    }
}

pub(crate) fn read_pid(deployment: &LocalDeployment, service: Service) -> Option<i32> {
    read_pidfile(deployment, service).map(|(pid, _)| pid)
}

/// The pidfile holds the service's pid, then the binary it was started from.
fn read_pidfile(deployment: &LocalDeployment, service: Service) -> Option<(i32, Option<PathBuf>)> {
    let text = std::fs::read_to_string(run_file(deployment, service, "pid")).ok()?;
    let mut lines = text.lines().map(str::trim);
    let pid = lines.next()?.parse().ok()?;
    Some((
        pid,
        lines.next().filter(|l| !l.is_empty()).map(PathBuf::from),
    ))
}

pub(crate) fn exe_matches(pid: i32, binary: &Path) -> bool {
    let exe = std::fs::read_link(format!("/proc/{pid}/exe"))
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    let exe = exe.trim_end_matches(" (deleted)");
    let want = binary
        .canonicalize()
        .unwrap_or_else(|_| binary.to_path_buf());
    exe == want.display().to_string()
}

/// Whether `pid` is alive and running the binary recorded in the service's
/// pidfile (else the one in binaries.txt): a stale pidfile can name a
/// recycled pid, and `binaries refresh` can point binaries.txt at a new
/// binary while the old one keeps running.
pub(crate) fn is_service_pid(
    deployment: &LocalDeployment,
    service: Service,
    pid: i32,
) -> Result<bool> {
    if !pid_alive(pid) {
        return Ok(false);
    }
    let binary = match read_pidfile(deployment, service).and_then(|(_, binary)| binary) {
        Some(binary) => Some(binary),
        None => deployment.binaries()?.remove(&service.binary()),
    };
    Ok(binary.is_some_and(|binary| exe_matches(pid, &binary)))
}

/// Whether `service` is running: its pidfile names a live process running
/// the service's binary, not one left by a server that died.
pub(crate) fn is_running(deployment: &LocalDeployment, service: Service) -> bool {
    read_pid(deployment, service)
        .is_some_and(|pid| is_service_pid(deployment, service, pid).unwrap_or(false))
}

/// Opt out of BetterOverloadHandler memory load shedding for local
/// thrift services: on a shared host, other tenants' memory pressure
/// would otherwise shed this deployment's own thrift traffic. fbcode
/// only — OSS thrift servers reject `--gflag`.
#[cfg(fbcode_build)]
fn boh_opt_out_args() -> Vec<String> {
    vec!["--gflag".to_string(), "boh_mem_util_counter=".to_string()]
}

#[cfg(not(fbcode_build))]
fn boh_opt_out_args() -> Vec<String> {
    Vec::new()
}

/// TLS flags for a server that terminates HTTPS itself (SLAPI, git).
fn tls_args(certs: &Path) -> Vec<String> {
    [
        ("--tls-ca", "root-ca.crt"),
        ("--tls-private-key", "localhost.key"),
        ("--tls-certificate", "localhost.crt"),
        ("--tls-ticket-seeds", "server.pem.seeds"),
    ]
    .into_iter()
    .flat_map(|(flag, file)| [flag.to_owned(), certs.join(file).display().to_string()])
    .collect()
}

/// Settings every thrift service (SCS, the land service) shares: TLS
/// through the environment, `[::1]:port`, debug logs, a scribe directory
/// and the load-shedding opt-out.
fn thrift_service(cmd: &mut Command, deployment: &LocalDeployment, port: u16) {
    let certs = deployment.certs_dir();
    cmd.env("THRIFT_TLS_SRV_CERT", certs.join("localhost.crt"))
        .env("THRIFT_TLS_SRV_KEY", certs.join("localhost.key"))
        .env("THRIFT_TLS_CL_CA_PATH", certs.join("root-ca.crt"))
        .env("THRIFT_TLS_CL_CERT_PATH", certs.join("proxy.crt"))
        .env("THRIFT_TLS_CL_KEY_PATH", certs.join("proxy.key"))
        .env("THRIFT_TLS_TICKETS", certs.join("server.pem.seeds"))
        .args(["--host", "::1", "--port", &port.to_string()])
        .args(["--log-level", "DEBUG"])
        .arg("--scribe-logging-directory")
        .arg(scribe_dir(deployment))
        .args(boh_opt_out_args());
}

pub(crate) fn spawn_service(
    deployment: &LocalDeployment,
    service: Service,
    port: u16,
    extra_args: &[String],
) -> Result<i32> {
    let binary = deployment.binary(service.binary())?;
    let certs = deployment.certs_dir();
    let socket = prepare_debug_socket(deployment, service, &binary)?;
    let mut cmd = Command::new(&binary);
    cmd.args(common_args(deployment))
        .arg("--service")
        .arg(
            service
                .mononoke_service()
                .variant_name()
                .expect("every local service is a known MononokeService"),
        )
        .args(cache_args())
        .args(["--runtime-threads", "6"])
        .arg("--bound-address-file")
        .arg(run_file(deployment, service, "addr"))
        // Local samples and scribe writes go to files, never to the
        // production datasets and categories.
        .arg("--scuba-log-file")
        .arg(scuba_log_file(deployment, service))
        .env(SCRIBE_DIR_VAR, scribe_dir(deployment))
        .env("GLOG_minloglevel", "5");
    if let Some(socket) = &socket {
        cmd.arg("--debug-socket").arg(socket);
    }
    match service {
        Service::Slapi => {
            cmd.args(tls_args(&certs))
                .arg("--land-service-client-cert")
                .arg(certs.join("proxy.crt"))
                .arg("--land-service-client-private-key")
                .arg(certs.join("proxy.key"))
                .arg("--scribe-logging-directory")
                .arg(scribe_dir(deployment))
                .args(["--listening-host-port", &format!("[::1]:{port}")])
                .args(["--debug", "--disable-bookmark-cache-warming"]);
        }
        Service::Scs => {
            thrift_service(&mut cmd, deployment, port);
            cmd.args(["--runtime-thread-stack-size", "8388608"])
                .arg("--disable-bookmark-cache-warming");
        }
        Service::Git => {
            cmd.env("THRIFT_TLS_CL_CERT_PATH", certs.join("client0.crt"))
                .env("THRIFT_TLS_CL_KEY_PATH", certs.join("client0.key"))
                .env("THRIFT_TLS_CL_CA_PATH", certs.join("root-ca.crt"))
                .args(tls_args(&certs))
                .args(["--listen-port", &port.to_string()])
                .args(["--log-level", "DEBUG"])
                // External admin/testtool writes must be visible immediately.
                .arg("--disable-bookmark-cache-warming");
        }
        Service::Lfs => {
            cmd.args(["--listen-port", &port.to_string()])
                .arg("--test-friendly-logging");
        }
        Service::LandService => thrift_service(&mut cmd, deployment, port),
    }
    cmd.args(extra_args);
    let log_path = log_file(deployment, service);
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .with_context(|| format!("opening log {}", log_path.display()))?;
    cmd.stdin(Stdio::null())
        .stdout(Stdio::from(log.try_clone()?))
        .stderr(Stdio::from(log));
    // Detach into its own session so the service outlives this command and
    // is not killed by terminal signals aimed at the caller.
    // SAFETY: the closure runs between fork and exec and only calls setsid,
    // which is async-signal-safe.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = cmd
        .spawn()
        .with_context(|| format!("spawning {}", binary.display()))?;
    let pid = child.id() as i32;
    // The pidfile is the handle. Dropping the Child neither waits for nor
    // kills the service; pid_alive reaps it if it exits early.
    let exe = binary.canonicalize().unwrap_or_else(|_| binary.clone());
    write_atomic(
        &run_file(deployment, service, "pid"),
        &format!("{pid}\n{}\n", exe.display()),
    )?;
    Ok(pid)
}

/// Run a curl health check. None when curl cannot run (said once), so the
/// caller falls back to a plain connection check.
fn curl_probe(args: &[String]) -> Option<bool> {
    static CURL_MISSING: Once = Once::new();
    match Command::new("curl")
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
    {
        Ok(status) => Some(status.success()),
        Err(e) => {
            CURL_MISSING.call_once(|| {
                eprintln!(
                    "warning: cannot run curl ({e}); readiness checks fall back to a plain connection"
                )
            });
            None
        }
    }
}

/// Curl `url` with the deployment's client certificate, failing on an
/// HTTP error and after five seconds. SLAPI refuses repo requests without
/// an `x-client-info` header.
fn tls_curl_probe(deployment: &LocalDeployment, url: &str) -> Option<bool> {
    let certs = deployment.certs_dir();
    curl_probe(&[
        "-sk".to_owned(),
        "-H".to_owned(),
        r#"x-client-info: {"request_info": {"entry_point": "CurlTest", "correlator": "monolode"}}"#
            .to_owned(),
        "--fail".to_owned(),
        "--max-time".to_owned(),
        "5".to_owned(),
        "--cert".to_owned(),
        certs.join("client0.crt").display().to_string(),
        "--key".to_owned(),
        certs.join("client0.key").display().to_string(),
        "--cacert".to_owned(),
        certs.join("root-ca.crt").display().to_string(),
        url.to_owned(),
    ])
}

/// Whether a running service serves `repo` yet, through the interface its
/// clients use: `None` when that cannot be checked.
pub(crate) fn serves_repo(
    deployment: &LocalDeployment,
    service: Service,
    repo: &str,
) -> Option<bool> {
    let addr = read_addr(deployment, service)?;
    let port = parse_port(&addr)?;
    match service {
        Service::Slapi => tls_curl_probe(
            deployment,
            &format!("https://localhost:{port}/edenapi/{repo}/capabilities"),
        ),
        Service::Git => tls_curl_probe(
            deployment,
            &format!(
                "https://localhost:{port}/repos/git/ro/{repo}.git/info/refs?service=git-upload-pack"
            ),
        ),
        Service::Scs => {
            let scsc = deployment.binary(Binary::Scsc).ok()?;
            let mut cmd = Command::new(scsc);
            cmd.envs(crate::clients::scsc_env(deployment)).args([
                "--host",
                &addr,
                "repo-exists",
                "--repo",
                repo,
            ]);
            Some(output_within(&mut cmd, Duration::from_secs(5)).is_some_and(|out| out == "true"))
        }
        Service::Lfs | Service::LandService => None,
    }
}

/// What `cmd` prints, if it succeeds within `timeout`; it is killed when
/// it runs longer.
fn output_within(cmd: &mut Command, timeout: Duration) -> Option<String> {
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + timeout;
    // The output is a line, well under a pipe buffer, so waiting before
    // reading cannot leave the child blocked on a full pipe.
    while child.try_wait().ok()?.is_none() {
        if Instant::now() >= deadline {
            child.kill().ok();
            child.wait().ok();
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let output = child.wait_with_output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

pub(crate) fn probe_ready(deployment: &LocalDeployment, service: Service, addr: &str) -> bool {
    let Some(port) = parse_port(addr) else {
        return false;
    };
    // --fail: a 5xx from /health_check is not readiness. --max-time: a
    // server that accepts the connection but stalls must not block the
    // probe (wait_ready has its own deadline, but each probe should fail
    // fast inside it).
    let health_check = match service {
        Service::Lfs => curl_probe(&[
            "-s".to_owned(),
            "--fail".to_owned(),
            "--max-time".to_owned(),
            "5".to_owned(),
            format!("http://127.0.0.1:{port}/health_check"),
        ]),
        // The server speaks HTTPS with the test certificates;
        // /health_check is the readiness signal the integration tests
        // use too.
        Service::Slapi => tls_curl_probe(
            deployment,
            &format!("https://localhost:{port}/health_check"),
        ),
        Service::Scs | Service::Git | Service::LandService => None,
    };
    if let Some(ready) = health_check {
        return ready;
    }
    let timeout = Duration::from_secs(2);
    ["[::1]", "127.0.0.1"].iter().any(|host| {
        format!("{host}:{port}")
            .parse::<std::net::SocketAddr>()
            .is_ok_and(|addr| TcpStream::connect_timeout(&addr, timeout).is_ok())
    })
}

pub(crate) fn wait_ready(
    deployment: &LocalDeployment,
    service: Service,
    pid: i32,
    timeout: Duration,
) -> Result<String> {
    let deadline = Instant::now() + timeout;
    loop {
        if !pid_alive(pid) {
            bail!(
                "{service} server exited while starting; last log lines:\n{}",
                tail(&log_file(deployment, service), 30)
            );
        }
        if let Some(addr) = read_addr(deployment, service) {
            if probe_ready(deployment, service, &addr) {
                return Ok(addr);
            }
        }
        if Instant::now() > deadline {
            bail!(
                "{service} server did not become ready within {timeout:?}; last log lines:\n{}",
                tail(&log_file(deployment, service), 30)
            );
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

pub(crate) fn tail(path: &Path, lines: usize) -> String {
    // Read only the end of the file: logs grow across restarts, and
    // callers want tens of lines. Grow the window until it holds enough
    // newlines or reaches the start of the file.
    use std::io::Read;
    use std::io::Seek;
    use std::io::SeekFrom;
    let Ok(mut file) = std::fs::File::open(path) else {
        return String::new();
    };
    let Ok(len) = file.metadata().map(|m| m.len()) else {
        return String::new();
    };
    let mut window = 8192u64;
    let bytes = loop {
        let start = len.saturating_sub(window);
        if file.seek(SeekFrom::Start(start)).is_err() {
            return String::new();
        }
        let mut buf = vec![0u8; (len - start) as usize];
        if file.read_exact(&mut buf).is_err() {
            return String::new();
        }
        if start == 0 || buf.iter().filter(|b| **b == b'\n').count() > lines {
            break buf;
        }
        window *= 4;
    };
    // Lossy, so stray non-UTF-8 bytes in a log do not hide the lines around them.
    String::from_utf8_lossy(&bytes)
        .lines()
        .rev()
        .take(lines)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n")
}

/// Remove a service's pid and address files.
fn clear_run_files(deployment: &LocalDeployment, service: Service) {
    for ext in ["pid", "addr"] {
        std::fs::remove_file(run_file(deployment, service, ext)).ok();
    }
}

/// Record the port a service bound, for reuse on restart.
fn record_port(deployment: &mut LocalDeployment, service: Service, addr: &str) -> Result<()> {
    if let Some(port) = parse_port(addr) {
        deployment.state.ports.insert(service, port);
        deployment.save_state()?;
    }
    Ok(())
}

/// The extra arguments a service was last started with (`start SERVICE --
/// ARGS`), which `restart` passes again: `run/<service>.args`, a JSON list.
pub(crate) fn server_args(deployment: &LocalDeployment, service: Service) -> Result<Vec<String>> {
    let path = run_file(deployment, service, "args");
    match std::fs::read_to_string(&path) {
        Ok(text) => {
            serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

fn record_server_args(
    deployment: &LocalDeployment,
    service: Service,
    args: &[String],
) -> Result<()> {
    let path = run_file(deployment, service, "args");
    if args.is_empty() {
        return match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                Err(e).with_context(|| format!("removing {}", path.display()))
            }
            _ => Ok(()),
        };
    }
    write_atomic(&path, &format!("{}\n", serde_json::to_string(args)?))
}

/// Start `service` with `extra_args` appended to its command line, unless
/// it is already running.
pub(crate) fn start_one(
    deployment: &mut LocalDeployment,
    service: Service,
    no_wait: bool,
    extra_args: &[String],
) -> Result<()> {
    if let Some(pid) = read_pid(deployment, service) {
        if is_service_pid(deployment, service, pid)? {
            if !extra_args.is_empty() && extra_args != server_args(deployment, service)? {
                bail!(
                    "{service} server is already running (pid {pid}) without these arguments; restart it to change them"
                );
            }
            println!("{service} server already running (pid {pid})");
            return Ok(());
        }
        if pid_alive(pid) {
            // Alive but not recognisably this service: starting would
            // delete the pidfile, orphan that process, and compete with
            // it. Refuse, as stop does.
            bail!(
                "{service}: pid {pid} from the pidfile is running but is not the recorded {service} binary; refusing to start over it (stop it manually if it really is {service})"
            );
        }
    }
    clear_run_files(deployment, service);
    record_server_args(deployment, service, extra_args)?;
    // Restarting on the previous port keeps generated client configs (and
    // anything that recorded the address) valid; fall back to a fresh port
    // if the old one has been taken in the meantime.
    let preferred = deployment.state.ports.get(&service).copied().unwrap_or(0);
    let pid = spawn_service(deployment, service, preferred, extra_args)?;
    if no_wait {
        println!("{service} server started (pid {pid}, not waiting for readiness)");
        return Ok(());
    }
    match wait_ready(deployment, service, pid, Duration::from_secs(120)) {
        Ok(addr) => {
            record_port(deployment, service, &addr)?;
            println!("{service} server is up at {addr} (pid {pid})");
            Ok(())
        }
        Err(e) if preferred != 0 && !pid_alive(pid) => {
            // Only a dead server means the reused port was taken; a live
            // but slow server keeps its port (and the error) instead of
            // being killed and moved.
            eprintln!(
                "{service} server did not come up on reused port {preferred} ({e}); retrying on a fresh port"
            );
            stop_one(deployment, service)?;
            let pid = spawn_service(deployment, service, 0, extra_args)?;
            let addr = wait_ready(deployment, service, pid, Duration::from_secs(120))?;
            record_port(deployment, service, &addr)?;
            println!("{service} server is up at {addr} (pid {pid})");
            Ok(())
        }
        Err(e) => Err(e),
    }
}

pub(crate) fn stop_one(deployment: &LocalDeployment, service: Service) -> Result<()> {
    let Some(pid) = read_pid(deployment, service) else {
        println!("{service} server not running (no pidfile)");
        return Ok(());
    };
    if pid_alive(pid) && !is_service_pid(deployment, service, pid)? {
        // Alive, but not recognisably this service (a recycled pid, or a
        // binary path that no longer resolves): do not signal a process we
        // cannot identify, and keep the pidfile as the only handle on it.
        println!(
            "{service} server: pid {pid} is running but is not the recorded {service} binary; leaving it and its pidfile alone"
        );
        return Ok(());
    }
    if is_service_pid(deployment, service, pid)? {
        // SAFETY: kill only sends a signal, to a pid just checked to be this
        // service.
        unsafe { libc::kill(pid, libc::SIGTERM) };
        let deadline = Instant::now() + Duration::from_secs(30);
        while pid_alive(pid) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
        }
        if pid_alive(pid) {
            // SAFETY: as above.
            unsafe { libc::kill(pid, libc::SIGKILL) };
            // Wait for the kill to land before dropping the pidfile, so
            // a following start does not race a dying server.
            let deadline = Instant::now() + Duration::from_secs(10);
            while pid_alive(pid) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(50));
            }
            if pid_alive(pid) {
                // Still alive (stuck in the kernel, say on a hung FUSE
                // mount): keep the pidfile so a later start does not
                // race it.
                bail!(
                    "{service} server (pid {pid}) did not exit after SIGKILL; leaving its pidfile"
                );
            }
        }
    }
    clear_run_files(deployment, service);
    println!("{service} server stopped");
    Ok(())
}

/// The services with a pidfile: those running, and any left over from a
/// server that died (stopping one clears its pidfile).
pub(crate) fn with_pidfile(deployment: &LocalDeployment) -> Vec<Service> {
    Service::VARIANTS
        .iter()
        .copied()
        .filter(|s| read_pid(deployment, *s).is_some())
        .collect()
}

/// The services running now.
pub(crate) fn running(deployment: &LocalDeployment) -> Vec<Service> {
    Service::VARIANTS
        .iter()
        .copied()
        .filter(|s| is_running(deployment, *s))
        .collect()
}

/// The services a command acts on: those named, else the core ones.
pub(crate) fn resolve_services(services: Vec<Service>) -> Vec<Service> {
    if services.is_empty() {
        Service::CORE.to_vec()
    } else {
        services
    }
}

#[cfg(test)]
mod tests {
    use clap::ValueEnum;
    use strum::VariantArray;

    use super::*;

    #[test]
    fn service_names_match_their_files_and_flags() {
        for service in Service::VARIANTS {
            let flag_name = service
                .to_possible_value()
                .expect("every service is a command-line value");
            assert_eq!(
                flag_name.get_name(),
                service.to_string(),
                "the command line and the file names use one name"
            );
        }
        assert_eq!(Service::LandService.to_string(), "land_service");
        assert_eq!(
            serde_json::to_string(&Service::LandService).expect("serialize"),
            "\"land_service\"",
            "monolode.json records ports under the same names"
        );
    }

    #[test]
    fn cache_mode_matches_build() {
        assert_eq!(
            cache_args(),
            if cfg!(fbcode_build) {
                vec![
                    "--cache-mode=local-only",
                    "--cache-size-gb=1",
                    "--cachelib-disable-cacheadmin",
                ]
            } else {
                vec!["--cache-mode=disabled"]
            }
        );
    }

    fn test_deployment(dir: &Path) -> LocalDeployment {
        LocalDeployment {
            dir: dir.to_path_buf(),
            state: crate::deployment::DeploymentState {
                version: 1,
                deployment: "test".to_owned(),
                binary_mode: crate::deployment::BinaryMode::BinDir,
                buck_mode: None,
                checkout: None,
                ports: Default::default(),
            },
        }
    }

    #[test]
    fn debug_socket_paths_fit_a_socket_address() {
        let short = tempfile::tempdir().expect("tempdir");
        let deployment = test_deployment(short.path());
        assert_eq!(
            choose_debug_socket(&deployment, Service::Slapi),
            short.path().join("run/slapi.sock"),
            "a short deployment path keeps the socket in run/"
        );
        let long = short.path().join("d".repeat(120));
        let deployment = test_deployment(&long);
        let socket = choose_debug_socket(&deployment, Service::Slapi);
        assert!(
            socket.as_os_str().len() <= SOCKET_PATH_MAX,
            "{}",
            socket.display()
        );
        assert_eq!(
            socket,
            choose_debug_socket(&deployment, Service::Slapi),
            "the path is stable"
        );
    }

    #[test]
    fn debug_sockets_only_for_binaries_that_take_them() {
        let dir = tempfile::tempdir().expect("tempdir");
        let fake_binary = |name: &str, help: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, format!("#!/bin/sh\necho '{help}'\n")).expect("write");
            std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o755))
                .expect("chmod");
            path
        };
        assert!(
            supports_debug_socket(&fake_binary("new", "      --debug-socket <PATH>"))
                .expect("runs"),
            "a binary whose help lists the flag gets a debug socket"
        );
        assert!(
            !supports_debug_socket(&fake_binary("old", "      --debug")).expect("runs"),
            "an older binary without the flag starts without one"
        );

        let deployment = test_deployment(dir.path());
        std::fs::create_dir_all(deployment.run_dir()).expect("run dir");
        let binary = fake_binary("cached", "      --debug-socket <PATH>");
        assert!(supports_debug_socket_cached(&deployment, &binary).expect("runs"));
        // Same path, size and time: the cached answer, without running it.
        std::fs::set_permissions(&binary, std::os::unix::fs::PermissionsExt::from_mode(0o644))
            .expect("chmod");
        assert!(
            supports_debug_socket_cached(&deployment, &binary).expect("cached"),
            "an unchanged binary is not run again"
        );
    }

    #[test]
    fn private_socket_dirs_refuse_shared_ones() {
        let base = tempfile::tempdir().expect("tempdir");
        let dir = base.path().join("sockets");
        private_dir(&dir).expect("creates a private directory");
        private_dir(&dir).expect("accepts its own private directory");
        std::fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(0o777))
            .expect("chmod");
        assert!(
            private_dir(&dir).is_err(),
            "a directory others can write to is refused"
        );
    }

    #[test]
    fn server_args_are_kept_for_restart_until_the_next_start() {
        let dir = tempfile::tempdir().expect("tempdir");
        let deployment = test_deployment(dir.path());
        std::fs::create_dir_all(deployment.run_dir()).expect("run dir");
        assert!(
            server_args(&deployment, Service::Git)
                .expect("read")
                .is_empty(),
            "no arguments before any start"
        );
        let args = vec!["--upstream-lfs-server".to_owned(), "http://x/y".to_owned()];
        record_server_args(&deployment, Service::Git, &args).expect("record");
        assert_eq!(server_args(&deployment, Service::Git).expect("read"), args);
        record_server_args(&deployment, Service::Git, &[]).expect("record none");
        assert!(
            server_args(&deployment, Service::Git)
                .expect("read")
                .is_empty(),
            "a start without arguments forgets them"
        );
        record_server_args(&deployment, Service::Git, &[]).expect("forgetting twice is fine");
    }

    #[test]
    fn parse_port_from_bound_address() {
        assert_eq!(parse_port("[::1]:12345"), Some(12345));
        assert_eq!(parse_port("::1:12345"), Some(12345));
        assert_eq!(parse_port("127.0.0.1:80"), Some(80));
        assert_eq!(parse_port("nonsense"), None);
    }

    #[test]
    #[expect(
        clippy::zombie_processes,
        reason = "pid_alive must reap the child; waiting on it here would defeat the test"
    )]
    fn pid_alive_reaps_exited_child() {
        let child = Command::new("true").spawn().expect("spawn true");
        let pid = child.id() as i32;
        let deadline = Instant::now() + Duration::from_secs(10);
        while pid_alive(pid) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !pid_alive(pid),
            "an exited child should be reaped, not count as alive as a zombie"
        );
    }

    #[test]
    fn tail_keeps_lines_around_undecodable_bytes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let log = dir.path().join("svc.log");
        std::fs::write(&log, b"one\n\xff two\nthree\n").expect("write log");
        assert_eq!(
            tail(&log, 2),
            "\u{FFFD} two\nthree",
            "the invalid byte should become U+FFFD rather than empty the tail"
        );
    }

    #[test]
    fn service_pid_recognised_by_recorded_binary_after_refresh() {
        let dir = tempfile::tempdir().expect("tempdir");
        let deployment = LocalDeployment {
            dir: dir.path().to_path_buf(),
            state: crate::deployment::DeploymentState {
                version: 1,
                deployment: "test".to_owned(),
                binary_mode: crate::deployment::BinaryMode::BinDir,
                buck_mode: None,
                checkout: None,
                ports: Default::default(),
            },
        };
        std::fs::create_dir_all(deployment.run_dir()).expect("run dir");
        // binaries.txt now names a different binary, as after `binaries refresh`.
        std::fs::write(
            deployment.dir.join("binaries.txt"),
            "mononoke=/nonexistent/mononoke\n",
        )
        .expect("binaries.txt");
        let (mut child, exe) = crate::test_util::spawn_sleep();
        let pid = child.id() as i32;
        let pidfile = deployment.run_dir().join("slapi.pid");

        std::fs::write(&pidfile, format!("{pid}\n{}\n", exe.display())).expect("pidfile");
        let recognised = is_service_pid(&deployment, Service::Slapi, pid).expect("check");
        std::fs::write(&pidfile, format!("{pid}\n")).expect("pidfile without binary");
        let recognised_without_binary =
            is_service_pid(&deployment, Service::Slapi, pid).expect("check");

        child.kill().expect("kill sleep");
        child.wait().expect("wait sleep");
        assert!(
            recognised,
            "a live pid running its recorded binary is the service"
        );
        assert!(
            !recognised_without_binary,
            "without a recorded binary the pid is checked against binaries.txt, which names another binary"
        );
    }

    #[test]
    fn output_within_kills_a_command_that_runs_too_long() {
        let started = Instant::now();
        let out = output_within(Command::new("sleep").arg("30"), Duration::from_millis(200));
        assert_eq!(
            out, None,
            "a command still running at the timeout gives nothing"
        );
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "it is killed rather than waited for"
        );
        assert_eq!(
            output_within(Command::new("echo").arg("true"), Duration::from_secs(10)),
            Some("true".to_owned())
        );
        assert_eq!(
            output_within(&mut Command::new("false"), Duration::from_secs(10)),
            None,
            "a failing command gives nothing"
        );
    }
}
