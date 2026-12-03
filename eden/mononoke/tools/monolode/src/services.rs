/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Service definitions and process management: spawning, readiness
//! probes, port reuse, stopping and status primitives.

use std::net::TcpStream;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;
use std::time::Duration;
use std::time::Instant;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;

use crate::deployment::LocalDeployment;
use crate::deployment::write_atomic;

pub(crate) const SERVICES: [&str; 5] = ["slapi", "scs", "git", "lfs", "land_service"];

/// The services `start` brings up when none are named. The rest are
/// started on request.
pub(crate) const CORE_SERVICES: [&str; 3] = ["slapi", "scs", "git"];

pub(crate) fn service_binary(service: &str) -> &str {
    match service {
        "slapi" => "mononoke",
        "scs" => "scs_server",
        "git" => "git_server",
        "lfs" => "lfs_server",
        "land_service" => "land_service",
        other => other,
    }
}

/// The MononokeService a local service loads its deployment view as.
fn service_name(service: &str) -> &'static str {
    match service {
        "slapi" => "SLAPI_SERVER",
        "scs" => "SCS_SERVER",
        "git" => "GIT_SERVER",
        "land_service" => "LAND_SERVICE",
        "lfs" => "LFS_SERVER",
        _ => "COMMAND",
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

pub(crate) fn read_addr(deployment: &LocalDeployment, service: &str) -> Option<String> {
    std::fs::read_to_string(deployment.run_dir().join(format!("{service}.addr")))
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

pub(crate) fn read_pid(deployment: &LocalDeployment, service: &str) -> Option<i32> {
    read_pidfile(deployment, service).map(|(pid, _)| pid)
}

/// The pidfile holds the service's pid, then the binary it was started from.
fn read_pidfile(deployment: &LocalDeployment, service: &str) -> Option<(i32, Option<PathBuf>)> {
    let text = std::fs::read_to_string(deployment.run_dir().join(format!("{service}.pid"))).ok()?;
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
    service: &str,
    pid: i32,
) -> Result<bool> {
    if !pid_alive(pid) {
        return Ok(false);
    }
    let binary = match read_pidfile(deployment, service).and_then(|(_, binary)| binary) {
        Some(binary) => Some(binary),
        None => deployment.binaries()?.remove(service_binary(service)),
    };
    Ok(binary.is_some_and(|binary| exe_matches(pid, &binary)))
}

/// Opt out of BetterOverloadHandler memory load shedding for local
/// thrift services: on a shared host, other tenants' memory pressure
/// would otherwise shed this deployment's own thrift traffic. fbcode
/// only — OSS thrift servers reject `--gflag`. Every thrift service
/// Monolode starts (SCS today; land service, diff service as they are
/// added) uses this.
#[cfg(fbcode_build)]
fn boh_opt_out_args() -> Vec<String> {
    vec!["--gflag".to_string(), "boh_mem_util_counter=".to_string()]
}

#[cfg(not(fbcode_build))]
fn boh_opt_out_args() -> Vec<String> {
    Vec::new()
}

pub(crate) fn spawn_service(deployment: &LocalDeployment, service: &str, port: u16) -> Result<i32> {
    let binaries = deployment.binaries()?;
    let binary = binaries
        .get(service_binary(service))
        .ok_or_else(|| anyhow!("no {} binary in binaries.txt", service_binary(service)))?;
    let certs = deployment.certs_dir();
    let mut cmd = Command::new(binary);
    cmd.args(common_args(deployment));
    cmd.args(["--service", service_name(service)]);
    cmd.env("GLOG_minloglevel", "5");
    match service {
        "slapi" => {
            cmd.args(cache_args());
            cmd.args([
                "--runtime-threads",
                "6",
                "--scribe-logging-directory",
                &deployment.dir.join("scribe").display().to_string(),
                "--tls-ca",
                &certs.join("root-ca.crt").display().to_string(),
                "--tls-private-key",
                &certs.join("localhost.key").display().to_string(),
                "--tls-certificate",
                &certs.join("localhost.crt").display().to_string(),
                "--tls-ticket-seeds",
                &certs.join("server.pem.seeds").display().to_string(),
                "--land-service-client-cert",
                &certs.join("proxy.crt").display().to_string(),
                "--land-service-client-private-key",
                &certs.join("proxy.key").display().to_string(),
                "--debug",
                "--listening-host-port",
                &format!("[::1]:{port}"),
                "--bound-address-file",
                &deployment
                    .run_dir()
                    .join("slapi.addr")
                    .display()
                    .to_string(),
                "--no-default-scuba-dataset",
                "--disable-bookmark-cache-warming",
            ]);
        }
        "scs" => {
            cmd.env("THRIFT_TLS_SRV_CERT", certs.join("localhost.crt"))
                .env("THRIFT_TLS_SRV_KEY", certs.join("localhost.key"))
                .env("THRIFT_TLS_CL_CA_PATH", certs.join("root-ca.crt"))
                .env("THRIFT_TLS_CL_CERT_PATH", certs.join("proxy.crt"))
                .env("THRIFT_TLS_CL_KEY_PATH", certs.join("proxy.key"))
                .env("THRIFT_TLS_TICKETS", certs.join("server.pem.seeds"))
                .args(cache_args())
                .args([
                    "--runtime-threads",
                    "6",
                    "--host",
                    "::1",
                    "--port",
                    &port.to_string(),
                    "--log-level",
                    "DEBUG",
                    "--bound-address-file",
                    &deployment.run_dir().join("scs.addr").display().to_string(),
                    "--scribe-logging-directory",
                    &deployment.dir.join("scribe").display().to_string(),
                    "--runtime-thread-stack-size",
                    "8388608",
                    "--disable-bookmark-cache-warming",
                ])
                .args(boh_opt_out_args());
        }
        "git" => {
            cmd.env("THRIFT_TLS_CL_CERT_PATH", certs.join("client0.crt"))
                .env("THRIFT_TLS_CL_KEY_PATH", certs.join("client0.key"))
                .env("THRIFT_TLS_CL_CA_PATH", certs.join("root-ca.crt"))
                .args(cache_args())
                .args([
                    "--runtime-threads",
                    "6",
                    "--tls-ca",
                    &certs.join("root-ca.crt").display().to_string(),
                    "--tls-private-key",
                    &certs.join("localhost.key").display().to_string(),
                    "--tls-certificate",
                    &certs.join("localhost.crt").display().to_string(),
                    "--tls-ticket-seeds",
                    &certs.join("server.pem.seeds").display().to_string(),
                    "--listen-port",
                    &port.to_string(),
                    "--scuba-log-file",
                    &deployment
                        .dir
                        .join("logs/git_scuba.json")
                        .display()
                        .to_string(),
                    "--log-level",
                    "DEBUG",
                    "--bound-address-file",
                    &deployment.run_dir().join("git.addr").display().to_string(),
                    // External admin/testtool writes must be visible immediately.
                    "--disable-bookmark-cache-warming",
                ]);
        }
        "lfs" => {
            cmd.args(cache_args());
            cmd.args([
                "--runtime-threads",
                "6",
                "--listen-port",
                &port.to_string(),
                "--bound-address-file",
                &deployment.run_dir().join("lfs.addr").display().to_string(),
                "--test-friendly-logging",
            ]);
        }
        "land_service" => {
            cmd.env("THRIFT_TLS_SRV_CERT", certs.join("localhost.crt"))
                .env("THRIFT_TLS_SRV_KEY", certs.join("localhost.key"))
                .env("THRIFT_TLS_CL_CA_PATH", certs.join("root-ca.crt"))
                .env("THRIFT_TLS_CL_CERT_PATH", certs.join("proxy.crt"))
                .env("THRIFT_TLS_CL_KEY_PATH", certs.join("proxy.key"))
                .env("THRIFT_TLS_TICKETS", certs.join("server.pem.seeds"))
                .args(cache_args())
                .args([
                    "--runtime-threads",
                    "6",
                    "--host",
                    "::1",
                    "--port",
                    &port.to_string(),
                    "--log-level",
                    "DEBUG",
                    "--scribe-logging-directory",
                    &deployment.dir.join("scribe").display().to_string(),
                    "--bound-address-file",
                    &deployment
                        .run_dir()
                        .join("land_service.addr")
                        .display()
                        .to_string(),
                ])
                .args(boh_opt_out_args());
        }
        other => bail!("unknown service {other}"),
    }
    let log_path = deployment.dir.join("logs").join(format!("{service}.log"));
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
        &deployment.run_dir().join(format!("{service}.pid")),
        &format!("{pid}\n{}\n", exe.display()),
    )?;
    Ok(pid)
}

pub(crate) fn probe_ready(deployment: &LocalDeployment, service: &str, addr: &str) -> bool {
    let Some(port) = parse_port(addr) else {
        return false;
    };
    if service == "lfs" {
        // --fail: a 5xx from /health_check is not readiness. --max-time:
        // a server that accepts the connection but stalls must not
        // block the probe (wait_ready has its own deadline, but each
        // probe should fail fast inside it).
        let status = Command::new("curl")
            .args([
                "-s",
                "--fail",
                "--max-time",
                "5",
                &format!("http://127.0.0.1:{port}/health_check"),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if let Ok(status) = status {
            return status.success();
        }
    }
    if service == "slapi" {
        // The server speaks HTTPS with the test certificates; /health_check
        // is the readiness signal the integration tests use too.
        let certs = deployment.certs_dir();
        let status = Command::new("curl")
            .args([
                "-sk",
                "--fail",
                "--max-time",
                "5",
                "--cert",
                &certs.join("client0.crt").display().to_string(),
                "--key",
                &certs.join("client0.key").display().to_string(),
                "--cacert",
                &certs.join("root-ca.crt").display().to_string(),
                &format!("https://localhost:{port}/health_check"),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if let Ok(status) = status {
            return status.success();
        }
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
    service: &str,
    pid: i32,
    timeout: Duration,
) -> Result<String> {
    let deadline = Instant::now() + timeout;
    loop {
        if !pid_alive(pid) {
            bail!(
                "{service} server exited while starting; last log lines:\n{}",
                tail(
                    &deployment.dir.join("logs").join(format!("{service}.log")),
                    30
                )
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
                tail(
                    &deployment.dir.join("logs").join(format!("{service}.log")),
                    30
                )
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

pub(crate) fn start_one(
    deployment: &mut LocalDeployment,
    service: &str,
    no_wait: bool,
) -> Result<()> {
    if let Some(pid) = read_pid(deployment, service) {
        if is_service_pid(deployment, service, pid)? {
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
    for ext in ["pid", "addr"] {
        std::fs::remove_file(deployment.run_dir().join(format!("{service}.{ext}"))).ok();
    }
    // Restarting on the previous port keeps generated client configs (and
    // anything that recorded the address) valid; fall back to a fresh port
    // if the old one has been taken in the meantime.
    let preferred = deployment.state.ports.get(service).copied().unwrap_or(0);
    let pid = spawn_service(deployment, service, preferred)?;
    if no_wait {
        println!("{service} server started (pid {pid}, not waiting for readiness)");
        return Ok(());
    }
    match wait_ready(deployment, service, pid, Duration::from_secs(120)) {
        Ok(addr) => {
            if let Some(port) = parse_port(&addr) {
                deployment.state.ports.insert(service.to_owned(), port);
                deployment.save_state()?;
            }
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
            let pid = spawn_service(deployment, service, 0)?;
            let addr = wait_ready(deployment, service, pid, Duration::from_secs(120))?;
            if let Some(port) = parse_port(&addr) {
                deployment.state.ports.insert(service.to_owned(), port);
                deployment.save_state()?;
            }
            println!("{service} server is up at {addr} (pid {pid})");
            Ok(())
        }
        Err(e) => Err(e),
    }
}

pub(crate) fn stop_one(deployment: &LocalDeployment, service: &str) -> Result<()> {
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
    for ext in ["pid", "addr"] {
        std::fs::remove_file(deployment.run_dir().join(format!("{service}.{ext}"))).ok();
    }
    println!("{service} server stopped");
    Ok(())
}

pub(crate) fn resolve_services(services: Vec<String>) -> Result<Vec<String>> {
    if services.is_empty() {
        return Ok(CORE_SERVICES.iter().map(|s| s.to_string()).collect());
    }
    for s in &services {
        if !SERVICES.contains(&s.as_str()) {
            bail!("unknown service {s} (known: {})", SERVICES.join(", "));
        }
    }
    Ok(services)
}
#[cfg(test)]
mod tests {
    use super::*;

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
                binary_mode: "bin-dir".to_owned(),
                buck_mode: None,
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
        let mut child = Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn sleep");
        let pid = child.id() as i32;
        let exe = std::fs::read_link(format!("/proc/{pid}/exe")).expect("child exe");
        let pidfile = deployment.run_dir().join("slapi.pid");

        std::fs::write(&pidfile, format!("{pid}\n{}\n", exe.display())).expect("pidfile");
        let recognised = is_service_pid(&deployment, "slapi", pid).expect("check");
        std::fs::write(&pidfile, format!("{pid}\n")).expect("pidfile without binary");
        let recognised_without_binary = is_service_pid(&deployment, "slapi", pid).expect("check");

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
}
