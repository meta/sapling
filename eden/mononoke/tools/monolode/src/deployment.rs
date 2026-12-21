/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! The local deployment itself: on-disk state, discovery, locking and the
//! binaries paths file.

use std::collections::BTreeMap;
use std::fs::File;
use std::fs::TryLockError;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::Instant;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use serde::Deserialize;
use serde::Serialize;

use crate::services::Service;

/// Monolode's own state file in a local deployment directory.
pub(crate) const STATE_FILE: &str = "monolode.json";

/// Monolode's own state. Everything about repos lives in the Deployment
/// and RepoSpecs, which are the source of truth; this file only records
/// what is Monolode-specific: where the config is, where the binaries come
/// from, and the last port each service bound (reused on restart so
/// generated client configs stay valid across restarts).
#[derive(Serialize, Deserialize)]
pub(crate) struct DeploymentState {
    pub(crate) version: u32,
    pub(crate) deployment: String,
    pub(crate) binary_mode: BinaryMode,
    /// The Buck mode the binaries were built with (`binaries refresh`
    /// reuses it), for buck/save/prod deployments.
    #[serde(default)]
    pub(crate) buck_mode: Option<String>,
    /// The fbsource checkout the binaries were built from, so `binaries
    /// refresh` works from outside it, for buck/save/prod deployments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) checkout: Option<PathBuf>,
    #[serde(default)]
    pub(crate) ports: BTreeMap<Service, u16>,
}

/// How a local deployment's binaries were obtained, recorded in
/// monolode.json at `init` and read back by `binaries refresh`.
/// Serialises as the mode name (`buck`, `bin-dir`, ...), as before.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum BinaryMode {
    Buck,
    Save,
    Prod,
    BinDir,
    File,
    Env,
}

impl BinaryMode {
    pub(crate) fn as_str(&self) -> &'static str {
        match self {
            Self::Buck => "buck",
            Self::Save => "save",
            Self::Prod => "prod",
            Self::BinDir => "bin-dir",
            Self::File => "file",
            Self::Env => "env",
        }
    }
}

pub(crate) struct LocalDeployment {
    pub(crate) dir: PathBuf,
    pub(crate) state: DeploymentState,
}

impl LocalDeployment {
    pub(crate) fn configerator(&self) -> PathBuf {
        self.dir.join("configerator")
    }
    /// The `--config` root: `deployments/<name>.json` plus the RepoSpecs
    /// under `repos/` that the deployment names.
    pub(crate) fn config_dir(&self) -> PathBuf {
        self.dir.join("config")
    }
    pub(crate) fn deployment_path(&self) -> PathBuf {
        crate::config::deployment_path(&self.config_dir(), &self.state.deployment)
    }
    pub(crate) fn run_dir(&self) -> PathBuf {
        self.dir.join("run")
    }
    pub(crate) fn certs_dir(&self) -> PathBuf {
        self.dir.join("certs")
    }
    pub(crate) fn binaries(&self) -> Result<Binaries> {
        parse_binaries_file(&self.dir.join("binaries.txt"))
    }
    /// The path of `binary`, or an error saying how to provide it.
    pub(crate) fn binary(&self, binary: Binary) -> Result<PathBuf> {
        if let Some(path) = self.binaries()?.remove(&binary) {
            return Ok(path);
        }
        match self.state.binary_mode {
            BinaryMode::Env => bail!(
                "no {binary} binary: this test group does not stage it ({}); add it to the group's deps in BUCK",
                binary.staged_var()
            ),
            // A deployment built before the binary was added to the build.
            BinaryMode::Buck | BinaryMode::Save | BinaryMode::Prod => {
                bail!("no {binary} binary in binaries.txt; `monolode binaries refresh` builds it")
            }
            BinaryMode::BinDir | BinaryMode::File => {
                bail!("no {binary} binary in binaries.txt")
            }
        }
    }
    pub(crate) fn save_state(&self) -> Result<()> {
        let text = serde_json::to_string_pretty(&self.state)?;
        write_atomic(&self.dir.join(STATE_FILE), &format!("{text}\n"))
    }
}

/// Write a file atomically: a sibling temp file renamed into place, so a
/// reader (including a running server's config watcher) never sees a
/// partial file.
pub(crate) fn write_atomic(path: &Path, text: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, text).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("renaming into {}", path.display()))?;
    Ok(())
}

/// A binary a local deployment runs, by the name binaries.txt records.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    strum::Display,
    strum::EnumString,
    strum::VariantArray
)]
#[strum(serialize_all = "snake_case")]
pub(crate) enum Binary {
    Mononoke,
    ScsServer,
    GitServer,
    LfsServer,
    LandService,
    Admin,
    Testtool,
    Scsc,
    Gitimport,
    Gitexport,
    GitBundleGenerator,
}

impl Binary {
    /// Whether a `--bin-dir` or `--binaries-file` may omit it: the
    /// on-request-only services, the git import/export tools and the git
    /// bundle generator (Meta builds only).
    pub(crate) fn is_optional(self) -> bool {
        matches!(
            self,
            Self::LfsServer
                | Self::LandService
                | Self::Gitimport
                | Self::Gitexport
                | Self::GitBundleGenerator
        )
    }

    /// The variable the Mononoke integration-test runner stages it in.
    /// The Mononoke test extension (`eden/scm/sapling/testing/ext/mononoke.py`,
    /// `MONOLODE_ENVVARS`) passes the same variables into tests: keep the
    /// two in step.
    pub(crate) fn staged_var(self) -> &'static str {
        match self {
            Self::Mononoke => "MONONOKE_SERVER",
            Self::ScsServer => "SCS_SERVER",
            Self::GitServer => "MONONOKE_GIT_SERVER",
            Self::LfsServer => "LFS_SERVER",
            Self::LandService => "LAND_SERVICE",
            Self::Admin => "MONONOKE_ADMIN",
            Self::Testtool => "MONONOKE_TESTTOOL",
            Self::Scsc => "SCS_CLIENT",
            Self::Gitimport => "MONONOKE_GITIMPORT",
            Self::Gitexport => "MONONOKE_GITEXPORT",
            Self::GitBundleGenerator => "GIT_BUNDLE_GENERATOR",
        }
    }
}

/// A deployment's binaries, as binaries.txt records them.
pub(crate) type Binaries = BTreeMap<Binary, PathBuf>;

pub(crate) fn parse_binaries_file(path: &Path) -> Result<Binaries> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    text.lines()
        .filter(|line| !line.trim().is_empty() && !line.starts_with('#'))
        .filter_map(|line| line.split_once('='))
        .map(|(name, p)| {
            let binary = name
                .trim()
                .parse()
                .with_context(|| format!("{}: unknown binary {name}", path.display()))?;
            Ok((binary, PathBuf::from(p.trim())))
        })
        .collect()
}

/// Advisory lock for mutating commands, so parallel invocations against one
/// local deployment serialise instead of racing. It is an flock(2) on
/// `.lock`, so the kernel releases it however the holder exits.
pub(crate) struct DeploymentLock {
    _file: File,
}

/// How long a command waits for another to release the lock before failing.
const LOCK_WAIT: Duration = Duration::from_secs(5);

/// The longest pause between attempts to take the lock.
const LOCK_RETRY_MAX: Duration = Duration::from_millis(100);

impl DeploymentLock {
    pub(crate) fn acquire(deployment: &Path) -> Result<Self> {
        Self::acquire_within(deployment, LOCK_WAIT)
    }

    /// Take the lock, waiting up to `wait` for another holder to release it.
    /// flock(2) has no timed wait, so this retries, backing off from 1 ms.
    fn acquire_within(deployment: &Path, wait: Duration) -> Result<Self> {
        let path = deployment.join(".lock");
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .with_context(|| format!("opening {}", path.display()))?;
        let deadline = Instant::now() + wait;
        let mut pause = Duration::from_millis(1);
        loop {
            match file.try_lock() {
                Ok(()) => break,
                Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                    std::thread::sleep(
                        pause.min(deadline.saturating_duration_since(Instant::now())),
                    );
                    pause = (pause * 2).min(LOCK_RETRY_MAX);
                }
                Err(TryLockError::WouldBlock) => {
                    let holder = std::fs::read_to_string(&path).unwrap_or_default();
                    bail!(
                        "another monolode command (pid {}) holds the lock for {}",
                        holder.trim(),
                        deployment.display()
                    );
                }
                Err(TryLockError::Error(err)) => {
                    return Err(err).with_context(|| format!("locking {}", path.display()));
                }
            }
        }
        file.set_len(0)
            .with_context(|| format!("writing {}", path.display()))?;
        writeln!(file, "{}", std::process::id())
            .with_context(|| format!("writing {}", path.display()))?;
        Ok(Self { _file: file })
    }
}

/// Whether `dir` holds a local deployment: the state file beside the
/// deployment's config tree. The tree is what tells the deployment root
/// apart from `config/deployments` itself, where a Deployment named
/// `monolode` is also `monolode.json`.
pub(crate) fn is_deployment_dir(dir: &Path) -> bool {
    dir.join(STATE_FILE).is_file() && dir.join("config/deployments").is_dir()
}

pub(crate) fn find_deployment(explicit: Option<PathBuf>) -> Result<LocalDeployment> {
    let dir = match explicit.or_else(|| std::env::var_os("MONOLODE_DIR").map(PathBuf::from)) {
        Some(dir) => dir,
        None => {
            let mut cur = std::env::current_dir()?;
            loop {
                if is_deployment_dir(&cur) {
                    break cur;
                }
                if !cur.pop() {
                    bail!(
                        "no local deployment found (pass --deployment-dir, set $MONOLODE_DIR, or run inside a local deployment)"
                    );
                }
            }
        }
    };
    let dir = if dir.is_absolute() {
        dir
    } else {
        std::env::current_dir()?.join(dir)
    };
    let state_path = dir.join(STATE_FILE);
    let state: DeploymentState = serde_json::from_str(
        &std::fs::read_to_string(&state_path)
            .with_context(|| format!("reading {}", state_path.display()))?,
    )
    .with_context(|| format!("parsing {}", state_path.display()))?;
    Ok(LocalDeployment { dir, state })
}

/// Find a file from the fbsource checkout, for the default certs and
/// JustKnobs seed. Searches upwards from the cwd and from the executable.
pub(crate) fn find_checkout_file(rel: &str) -> Option<PathBuf> {
    let mut starts = vec![std::env::current_dir().ok()];
    starts.push(
        std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf)),
    );
    for start in starts.into_iter().flatten() {
        let mut cur = Some(start.as_path());
        while let Some(dir) = cur {
            for prefix in ["fbcode", ""] {
                let candidate = dir.join(prefix).join(rel);
                if candidate.exists() {
                    return Some(candidate);
                }
            }
            cur = dir.parent();
        }
    }
    None
}

/// Point `<deployment>/bin/monolode` at this executable, so a deployment is
/// self-contained: `cd` into it and `./bin/monolode ...` works without
/// remembering how the tool was invoked.
#[cfg(unix)]
pub(crate) fn link_self_into_bin(deployment_dir: &Path) -> Result<()> {
    let exe = std::env::current_exe().context("locating the monolode executable")?;
    link_into_bin(&exe, deployment_dir)
}

/// Point `<deployment>/bin/monolode` at `exe`. When it already is `exe` (a
/// saved copy being run), it is left alone: replacing it would delete the
/// binary and leave a link to itself.
#[cfg(unix)]
fn link_into_bin(exe: &Path, deployment_dir: &Path) -> Result<()> {
    let bin_dir = deployment_dir.join("bin");
    std::fs::create_dir_all(&bin_dir).with_context(|| format!("creating {}", bin_dir.display()))?;
    let link = bin_dir.join("monolode");
    if is_saved_copy(exe, &link) {
        return Ok(());
    }
    if link.symlink_metadata().is_ok() {
        std::fs::remove_file(&link).with_context(|| format!("replacing {}", link.display()))?;
    }
    std::os::unix::fs::symlink(exe, &link)
        .with_context(|| format!("linking {} to {}", link.display(), exe.display()))?;
    Ok(())
}

/// Whether `dest` is already a saved copy of the running `exe`. The
/// `bin/monolode` symlink other modes leave also resolves to `exe`, so only
/// a regular file counts.
pub(crate) fn is_saved_copy(exe: &Path, dest: &Path) -> bool {
    !dest.is_symlink()
        && matches!(
            (exe.canonicalize(), dest.canonicalize()),
            (Ok(exe), Ok(dest)) if exe == dest
        )
}

/// Save a stripped copy of the running Monolode as `<deployment>/bin/monolode`,
/// replacing a symlink, so a deployment with saved binaries stays drivable
/// after the buck-out Monolode was built in is gone.
pub(crate) fn save_self_into_bin(deployment_dir: &Path) -> Result<()> {
    let bin_dir = deployment_dir.join("bin");
    std::fs::create_dir_all(&bin_dir).with_context(|| format!("creating {}", bin_dir.display()))?;
    let dest = bin_dir.join("monolode");
    let exe = std::env::current_exe().context("locating the running monolode")?;
    if !is_saved_copy(&exe, &dest) {
        save_stripped(&exe, &dest)?;
    }
    Ok(())
}

/// Copy `src` to `dest` with debug info stripped, via a temp sibling
/// and rename so a failed objcopy cannot leave a partial binary behind.
pub(crate) fn save_stripped(src: &Path, dest: &Path) -> Result<()> {
    if src == dest {
        return Ok(());
    }
    let bin_dir = dest
        .parent()
        .expect("binary destinations live in the deployment's bin/");
    let name = dest
        .file_name()
        .expect("binary destinations have a file name")
        .to_string_lossy();
    let tmp = bin_dir.join(format!(".{name}.tmp"));
    let status = std::process::Command::new("objcopy")
        .args(["--strip-debug"])
        .arg(src)
        .arg(&tmp)
        .status()
        .context("running objcopy (is binutils installed?)")?;
    if !status.success() {
        std::fs::remove_file(&tmp).ok();
        bail!("objcopy --strip-debug failed for {}", src.display());
    }
    std::fs::rename(&tmp, dest).with_context(|| format!("renaming into {}", dest.display()))?;
    Ok(())
}

pub(crate) fn write_binaries_file(deployment: &Path, binaries: &Binaries) -> Result<()> {
    let mut text = String::from("# monolode binaries\n");
    for (name, path) in binaries {
        text.push_str(&format!("{name}={}\n", path.display()));
    }
    write_atomic(&deployment.join("binaries.txt"), &text)
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkout_is_recorded_only_when_known() {
        let mut state = DeploymentState {
            version: 1,
            deployment: "test".to_owned(),
            binary_mode: BinaryMode::BinDir,
            buck_mode: None,
            checkout: None,
            ports: Default::default(),
        };
        let json = serde_json::to_value(&state).expect("serialize");
        assert!(
            json.get("checkout").is_none(),
            "a deployment without a checkout writes no checkout key: {json}"
        );
        state.checkout = Some(PathBuf::from("/data/fbsource"));
        let json = serde_json::to_value(&state).expect("serialize");
        let back: DeploymentState = serde_json::from_value(json).expect("deserialize");
        assert_eq!(back.checkout, Some(PathBuf::from("/data/fbsource")));
    }

    #[test]
    fn only_a_regular_file_is_a_saved_copy() {
        let dir = tempfile::tempdir().expect("tempdir");
        let exe = dir.path().join("monolode");
        std::fs::write(&exe, b"binary").expect("write exe");
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&exe, &link).expect("symlink");

        assert!(
            !is_saved_copy(&exe, &link),
            "a symlink to the running binary must be replaced"
        );
        assert!(
            is_saved_copy(&exe, &exe),
            "the running binary as a regular file is already saved"
        );
        assert!(
            !is_saved_copy(&exe, &dir.path().join("missing")),
            "a missing destination is not saved"
        );
    }

    #[test]
    fn link_self_into_bin_creates_working_link() {
        let dir = tempfile::tempdir().expect("tempdir");
        link_self_into_bin(dir.path()).expect("link self");
        let link = dir.path().join("bin/monolode");
        assert_eq!(
            std::fs::read_link(&link).expect("read link"),
            std::env::current_exe().expect("current exe")
        );
        // Re-linking replaces rather than failing.
        link_self_into_bin(dir.path()).expect("relink");
    }

    #[test]
    fn parse_binaries_text() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("binaries.txt");
        std::fs::write(
            &file,
            "# comment\nmononoke=/a/b/mononoke\n\nscs_server=/a/b/scs_server\n",
        )
        .expect("write");
        let parsed = parse_binaries_file(&file).expect("parse");
        assert_eq!(parsed[&Binary::Mononoke], PathBuf::from("/a/b/mononoke"));
        assert_eq!(parsed.len(), 2);

        std::fs::write(&file, "mononok=/a/b/mononoke\n").expect("write");
        assert!(
            parse_binaries_file(&file).is_err(),
            "a misspelt binary name is an error, not a missing binary"
        );
    }

    #[test]
    fn missing_binary_hint_depends_on_the_binary_mode() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("binaries.txt"), "mononoke=/a/mononoke\n")
            .expect("binaries.txt");
        let deployment = |binary_mode| LocalDeployment {
            dir: dir.path().to_path_buf(),
            state: DeploymentState {
                version: 1,
                deployment: "test".to_owned(),
                binary_mode,
                buck_mode: None,
                checkout: None,
                ports: Default::default(),
            },
        };
        assert_eq!(
            deployment(BinaryMode::Env)
                .binary(Binary::Mononoke)
                .expect("staged"),
            PathBuf::from("/a/mononoke")
        );
        assert_eq!(
            deployment(BinaryMode::Env)
                .binary(Binary::GitServer)
                .expect_err("not staged")
                .to_string(),
            "no git_server binary: this test group does not stage it (MONONOKE_GIT_SERVER); add it to the group's deps in BUCK"
        );
        assert_eq!(
            deployment(BinaryMode::BinDir)
                .binary(Binary::GitServer)
                .expect_err("absent")
                .to_string(),
            "no git_server binary in binaries.txt",
            "outside tests the message names no test machinery"
        );
        assert_eq!(
            deployment(BinaryMode::Buck)
                .binary(Binary::Gitimport)
                .expect_err("built before gitimport was")
                .to_string(),
            "no gitimport binary in binaries.txt; `monolode binaries refresh` builds it",
            "a build mode can obtain the binary by rebuilding"
        );
    }

    #[test]
    fn a_deployment_named_monolode_is_found_at_its_root() {
        let dir = tempfile::tempdir().expect("tempdir");
        let deployments = dir.path().join("config/deployments");
        std::fs::create_dir_all(&deployments).expect("config");
        std::fs::write(dir.path().join(STATE_FILE), "{}").expect("state file");
        // The Deployment config of a deployment named `monolode`.
        std::fs::write(deployments.join(STATE_FILE), "{}").expect("deployment config");
        assert!(is_deployment_dir(dir.path()), "the root is the deployment");
        assert!(
            !is_deployment_dir(&deployments),
            "the Deployment config's directory is not a local deployment"
        );
    }

    #[test]
    fn lock_refuses_second_holder_until_released() {
        let dir = tempfile::tempdir().expect("tempdir");
        let lock = DeploymentLock::acquire(dir.path()).expect("first acquire");
        let err = DeploymentLock::acquire_within(dir.path(), Duration::ZERO)
            .err()
            .expect("a second holder should be refused while the lock is held");
        assert!(
            err.to_string()
                .contains(&format!("(pid {}) holds the lock", std::process::id())),
            "the refusal names the holder: {err:#}"
        );
        drop(lock);
        DeploymentLock::acquire(dir.path()).expect("acquire after release");
    }

    #[test]
    fn lock_waits_for_a_holder_that_releases_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let lock = DeploymentLock::acquire(dir.path()).expect("first acquire");
        std::thread::scope(|scope| {
            scope.spawn(move || {
                std::thread::sleep(Duration::from_millis(200));
                drop(lock);
            });
            DeploymentLock::acquire_within(dir.path(), Duration::from_secs(10))
                .expect("taken once the holder lets go");
        });
    }

    #[test]
    fn lock_gives_up_when_the_holder_keeps_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _lock = DeploymentLock::acquire(dir.path()).expect("first acquire");
        let started = Instant::now();
        DeploymentLock::acquire_within(dir.path(), Duration::from_millis(300))
            .err()
            .expect("refused while the lock is held");
        assert!(
            started.elapsed() >= Duration::from_millis(300),
            "it waits for the whole timeout before failing"
        );
    }

    #[test]
    fn a_running_saved_copy_is_not_replaced() {
        let dir = tempfile::tempdir().expect("tempdir");
        let saved = dir.path().join("bin/monolode");
        std::fs::create_dir_all(dir.path().join("bin")).expect("bin dir");
        std::fs::write(&saved, b"saved monolode").expect("saved copy");

        link_into_bin(&saved, dir.path()).expect("link from the saved copy");
        assert!(!saved.is_symlink(), "the running saved copy stays a file");
        assert_eq!(std::fs::read(&saved).expect("read"), b"saved monolode");

        let other = dir.path().join("other-monolode");
        std::fs::write(&other, b"other monolode").expect("other binary");
        link_into_bin(&other, dir.path()).expect("link from another binary");
        assert!(
            saved.is_symlink(),
            "another monolode replaces it with a link"
        );
    }
}
