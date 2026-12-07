/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::IsTerminal;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use serde_json::json;
use strum::VariantArray;

use crate::config;
use crate::deployment::Binaries;
use crate::deployment::Binary;
use crate::deployment::BinaryMode;
use crate::deployment::DeploymentState;
use crate::deployment::LocalDeployment;
use crate::deployment::find_checkout_file;
use crate::deployment::is_deployment_dir;
use crate::deployment::parse_binaries_file;
use crate::deployment::write_atomic;
use crate::deployment::write_binaries_file;
use crate::facebook::buck::buck_build_binaries;
use crate::facebook::buck::find_fbsource_root;

#[derive(clap::Args)]
pub(crate) struct Args {
    /// Where to create the local deployment
    pub(crate) path: PathBuf,
    /// Build binaries with Buck and record their paths
    #[arg(long, group = "binary_mode")]
    pub(crate) buck: bool,
    /// Build with Buck, then copy stripped binaries into the deployment
    #[arg(long, group = "binary_mode")]
    pub(crate) save: bool,
    /// Fetch production packages for the servers (tools still Buck-built)
    #[arg(long, group = "binary_mode")]
    pub(crate) prod: bool,
    /// Use binaries from this directory (mononoke, scs_server, admin, testtool, scsc)
    #[arg(long, group = "binary_mode")]
    pub(crate) bin_dir: Option<PathBuf>,
    /// Use a file listing binary paths (`name=path` per line), as the
    /// integration tests provide
    #[arg(long, group = "binary_mode")]
    pub(crate) binaries_file: Option<PathBuf>,
    /// Deployment name (default: the directory name)
    #[arg(long)]
    pub(crate) deployment: Option<String>,
    /// Build with the open-source Rust mode (@fbcode//mode/dev-rust-oss)
    #[arg(long, group = "buck_mode")]
    pub(crate) oss: bool,
    /// Build with the dev mode (@fbcode//mode/dev)
    #[arg(long, group = "buck_mode")]
    pub(crate) dev: bool,
    /// Build with this Buck mode (name under @fbcode//mode/, or a full @mode)
    #[arg(long, group = "buck_mode")]
    pub(crate) mode: Option<String>,
    /// Directory holding test certificates (localhost/client0/proxy/root-ca)
    #[arg(long)]
    pub(crate) certs_dir: Option<PathBuf>,
    /// just_knobs.json to seed the deployment with
    #[arg(long)]
    pub(crate) just_knobs: Option<PathBuf>,
    /// Leave commit cloud workspaces to their owners, rather than letting
    /// the test client identities use every workspace
    #[arg(long)]
    pub(crate) no_commit_cloud_allow_list: bool,
}

/// Fill inputs the caller left unset from the environment, as a test
/// runner provides them. The binary-source variables apply only when no
/// binary-mode flag was given, so an explicit flag always wins.
fn with_env_fallbacks(args: Args, env: impl Fn(&str) -> Option<OsString>) -> Args {
    // A variable set to the empty string counts as unset.
    let env = |var: &str| env(var).filter(|value| !value.is_empty());
    let env_path = |var: &str| env(var).map(PathBuf::from);
    // The integration runner's own variables count only inside a test.
    let runner_path = |var: &str| env("TESTTMP").and_then(|_| env_path(var));
    let binary_mode_given = args.buck
        || args.save
        || args.prod
        || args.bin_dir.is_some()
        || args.binaries_file.is_some();
    let (bin_dir, binaries_file) = if binary_mode_given {
        (args.bin_dir, args.binaries_file)
    } else {
        (
            env_path("MONOLODE_BIN_DIR"),
            env_path("MONOLODE_BINARIES_FILE"),
        )
    };
    Args {
        certs_dir: args
            .certs_dir
            .or_else(|| env_path("MONOLODE_CERTS_DIR"))
            .or_else(|| runner_path("TEST_CERTS")),
        just_knobs: args
            .just_knobs
            .or_else(|| env_path("MONOLODE_JUST_KNOBS"))
            .or_else(|| runner_path("JUST_KNOBS_DEFAULTS")),
        bin_dir,
        binaries_file,
        ..args
    }
}

/// Binaries staged by the integration-test runner, one environment
/// variable per binary, read through `var`. Returns None outside a test
/// (no `TESTTMP`) or when no binary is staged. A test group stages only
/// the binaries it depends on, so unset variables are left out (using a
/// binary that was not staged fails with a hint); each variable that is
/// set must name an existing file, recorded as an absolute path.
fn env_staged_binaries(var: impl Fn(&str) -> Option<OsString>) -> Result<Option<Binaries>> {
    // A variable set to the empty string counts as unset.
    let var = |key: &str| var(key).filter(|value| !value.is_empty());
    if var("TESTTMP").is_none() {
        return Ok(None);
    }
    let binaries = Binary::VARIANTS
        .iter()
        .filter_map(|binary| {
            var(binary.staged_var()).map(|path| staged_binary(*binary, PathBuf::from(path)))
        })
        .collect::<Result<Binaries>>()?;
    Ok((!binaries.is_empty()).then_some(binaries))
}

fn staged_binary(binary: Binary, path: PathBuf) -> Result<(Binary, PathBuf)> {
    let var = binary.staged_var();
    let path = std::path::absolute(&path)
        .with_context(|| format!("resolving {var}={}", path.display()))?;
    if !path.exists() {
        bail!(
            "{var} names a {binary} binary that does not exist: {}",
            path.display()
        );
    }
    Ok((binary, path))
}

/// Files under `dir`, at most `depth` levels down, whose names `wanted`
/// accepts: the directory's own matches in name order, then each
/// subdirectory's, depth-first and in name order. Staged directories
/// (buck filegroups) may nest their files a few levels down.
fn find_files_shallow(dir: &Path, depth: usize, wanted: &impl Fn(&str) -> bool) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    let mut subdirs = Vec::new();
    for entry in entries.flatten() {
        if wanted(&entry.file_name().to_string_lossy()) {
            found.push(entry.path());
        } else if depth > 0 && entry.file_type().is_ok_and(|t| t.is_dir()) {
            subdirs.push(entry.path());
        }
    }
    found.sort();
    subdirs.sort();
    for subdir in subdirs {
        found.extend(find_files_shallow(&subdir, depth - 1, wanted));
    }
    found
}

/// Copy the certificates (`.crt`, `.key`, `.seeds`) found under `src`
/// into `dest`. Two different files with one name are an error rather
/// than a silent pick. Files already in `dest` (from an earlier init
/// that failed later) are kept.
fn copy_cert_files(src: &Path, dest: &Path) -> Result<()> {
    let is_cert = |name: &str| {
        [".crt", ".key", ".seeds"]
            .iter()
            .any(|ext| name.ends_with(ext))
    };
    let cert_files = find_files_shallow(src, 3, &is_cert);
    if cert_files.is_empty() {
        bail!("no certificates (.crt/.key) found in {}", src.display());
    }
    let read =
        |path: &Path| std::fs::read(path).with_context(|| format!("reading {}", path.display()));
    let mut by_name: BTreeMap<OsString, PathBuf> = BTreeMap::new();
    for file in cert_files {
        let name = file.file_name().expect("found files have names").to_owned();
        match by_name.get(&name) {
            Some(first) if read(first)? != read(&file)? => bail!(
                "{} and {} are different certificates with the same name",
                first.display(),
                file.display()
            ),
            Some(_) => {}
            None => {
                by_name.insert(name, file);
            }
        }
    }
    for (name, file) in &by_name {
        let target = dest.join(name);
        if target.exists() {
            continue;
        }
        std::fs::copy(file, &target)
            .with_context(|| format!("copying {} to {}", file.display(), target.display()))?;
    }
    Ok(())
}

/// The binary modes that build with Buck.
#[derive(Clone, Copy)]
enum BuckBuild {
    Buck,
    Save,
    Prod,
}

/// Where a new deployment's binaries come from, decided from the
/// arguments before anything is created.
enum BinarySource {
    /// Built (or for prod, fetched) once the deployment exists, from the
    /// checkout found up front, with this Buck mode.
    Build {
        kind: BuckBuild,
        mode: String,
        checkout: PathBuf,
    },
    /// Already on disk: found and checked before anything is created.
    Ready(BinaryMode, Binaries),
}

impl BinarySource {
    /// From the binary-mode flags, else the binaries a test runner
    /// staged (read through `var`).
    fn from_args(args: &Args, var: impl Fn(&str) -> Option<OsString>) -> Result<Self> {
        let build = |kind| -> Result<Self> {
            Ok(Self::Build {
                kind,
                mode: crate::facebook::buck::buck_mode(args.oss, args.dev, args.mode.as_deref()),
                checkout: find_fbsource_root()?,
            })
        };
        Ok(if args.buck {
            build(BuckBuild::Buck)?
        } else if args.save {
            build(BuckBuild::Save)?
        } else if args.prod {
            build(BuckBuild::Prod)?
        } else if let Some(bin_dir) = &args.bin_dir {
            Self::Ready(BinaryMode::BinDir, binaries_in_dir(bin_dir)?)
        } else if let Some(file) = &args.binaries_file {
            Self::Ready(BinaryMode::File, binaries_in_file(file)?)
        } else if let Some(binaries) = env_staged_binaries(var)? {
            Self::Ready(BinaryMode::Env, binaries)
        } else {
            bail!("one of --buck, --save, --prod, --bin-dir or --binaries-file is required");
        })
    }

    fn mode(&self) -> BinaryMode {
        match self {
            Self::Build { kind, .. } => match kind {
                BuckBuild::Buck => BinaryMode::Buck,
                BuckBuild::Save => BinaryMode::Save,
                BuckBuild::Prod => BinaryMode::Prod,
            },
            Self::Ready(mode, _) => *mode,
        }
    }

    /// The Buck mode and checkout to record, for the modes `binaries
    /// refresh` rebuilds.
    fn build(&self) -> Option<(String, PathBuf)> {
        match self {
            Self::Build { mode, checkout, .. } => Some((mode.clone(), checkout.clone())),
            Self::Ready(..) => None,
        }
    }

    /// Obtain the binaries for the deployment in `dir`.
    fn binaries(self, dir: &Path) -> Result<Binaries> {
        match self {
            Self::Build {
                kind,
                mode,
                checkout,
            } => match kind {
                BuckBuild::Buck => buck_build_binaries(&checkout, &mode),
                BuckBuild::Save => crate::facebook::buck::save_binaries(&checkout, dir, &mode),
                BuckBuild::Prod => {
                    let tools = crate::facebook::buck::buck_build_tools(&checkout, &mode)?;
                    crate::facebook::prod::prod_binaries(dir, tools, false)
                }
            },
            Self::Ready(_, binaries) => Ok(binaries),
        }
    }
}

/// The binaries in a `--bin-dir`, by name, recorded as absolute paths
/// (so services start whatever the caller's cwd).
fn binaries_in_dir(bin_dir: &Path) -> Result<Binaries> {
    let bin_dir = std::path::absolute(bin_dir)
        .with_context(|| format!("resolving --bin-dir {}", bin_dir.display()))?;
    Binary::VARIANTS
        .iter()
        .filter_map(|binary| {
            let path = bin_dir.join(binary.to_string());
            match (path.exists(), binary.is_optional()) {
                (true, _) => Some(Ok((*binary, path))),
                (false, true) => None,
                (false, false) => Some(Err(anyhow!(
                    "--bin-dir {} has no {binary} binary",
                    bin_dir.display()
                ))),
            }
        })
        .collect()
}

/// The binaries a `--binaries-file` lists, checked as `--bin-dir`'s are.
fn binaries_in_file(file: &Path) -> Result<Binaries> {
    let binaries = parse_binaries_file(file)?
        .into_iter()
        .map(|(binary, path)| {
            let path = std::path::absolute(&path)
                .with_context(|| format!("resolving {binary} binary {}", path.display()))?;
            if !path.exists() {
                bail!(
                    "--binaries-file entry for {binary} does not exist: {}",
                    path.display()
                );
            }
            Ok((binary, path))
        })
        .collect::<Result<Binaries>>()?;
    if let Some(binary) = Binary::VARIANTS
        .iter()
        .find(|binary| !binary.is_optional() && !binaries.contains_key(binary))
    {
        bail!("--binaries-file {} has no {binary} entry", file.display());
    }
    Ok(binaries)
}

fn create_layout(dir: &Path) -> Result<()> {
    for sub in [
        "bin",
        "certs",
        "configerator",
        "config/deployments",
        "config/repos/local",
        "data/blobs",
        "data/mutable_blobs",
        "data/ephemeral_blobs",
        "data/async_requests_blobs",
        "data/sqlite",
        "run",
        "logs",
        "scribe",
        "client",
    ] {
        let path = dir.join(sub);
        std::fs::create_dir_all(&path).with_context(|| format!("creating {}", path.display()))?;
    }
    Ok(())
}

/// The Deployment (no repos yet) under the `--config` root, plus the
/// ancillary configerator files the servers read by path.
fn write_config(dir: &Path, deployment: &str) -> Result<()> {
    let cfgr = dir.join("configerator");
    let deployment_config = config::empty_deployment(dir, deployment);
    config::validate(&deployment_config, &[])?;
    config::write_json_atomic(
        &config::deployment_path(&dir.join("config"), deployment),
        &deployment_config,
    )?;
    config::write_json_atomic(
        &cfgr.join("scm/mononoke/redaction/redaction_sets"),
        &json!({"all_redactions": []}),
    )?;
    config::write_json_atomic(
        &cfgr.join("scm/mononoke/observability/observability_config"),
        &json!({
            "slog_config": {"level": 4},
            "scuba_config": {"level": 1, "verbose_sessions": [], "verbose_unixnames": [], "verbose_source_hostnames": []},
            "enabled_experiments_jk": []
        }),
    )?;
    for name in ["all", "current"] {
        config::write_json_atomic(
            &cfgr.join(format!("scm/mononoke/repos/commitsyncmaps/{name}")),
            &json!({}),
        )?;
    }
    Ok(())
}

/// Seed the test JustKnobs verbatim, parsed once so a malformed seed
/// fails at init rather than at server start. Servers read knobs at
/// start; RepoSpec edits reload live through the reconcile loop.
fn seed_just_knobs(dir: &Path, just_knobs: Option<PathBuf>) -> Result<()> {
    // The runner's JUST_KNOBS_DEFAULTS names a staged directory
    // containing just_knobs.json somewhere shallow, not the file itself.
    let just_knobs = just_knobs.map(|path| {
        if path.is_dir() {
            find_files_shallow(&path, 3, &|name| name == "just_knobs.json")
                .into_iter()
                .next()
                .unwrap_or(path)
        } else {
            path
        }
    });
    let knobs_src = just_knobs
        .or_else(|| {
            find_checkout_file(
                "eden/mononoke/common/mononoke_macros/test_just_knobs/just_knobs.json",
            )
        })
        .ok_or_else(|| anyhow!("could not find test just_knobs.json; pass --just-knobs"))?;
    let knobs_text = std::fs::read_to_string(&knobs_src)
        .with_context(|| format!("reading just_knobs.json from {}", knobs_src.display()))?;
    serde_json::from_str::<serde_json::Value>(&knobs_text).context("parsing just_knobs.json")?;
    write_atomic(&dir.join("configerator/just_knobs.json"), &knobs_text)
}

/// The file ACL provider's config. It matches the identities in the test
/// certificates: the facebook certs carry Mononoke identities, the
/// open-source certs are plain X.509 subjects. With `workspace_allow_list`,
/// those identities may also use every commit cloud workspace: Mononoke
/// grants any workspace to the workspace ACL named `allow_list`, and a
/// workspace such as `user/<unixname>/default` otherwise belongs to a user
/// the test certificates do not name.
fn write_acls(dir: &Path, workspace_allow_list: bool) -> Result<()> {
    let client_identities = if cfg!(fbcode_build) {
        ["USER:myusername0", "SERVICE_IDENTITY:proxy"]
    } else {
        [
            "X509_SUBJECT_NAME:CN=client0,O=Mononoke,C=US,ST=CA",
            "X509_SUBJECT_NAME:CN=proxy,O=Mononoke,C=US,ST=CA",
        ]
    };
    let mut acls = json!({
        "repos": {"default": {"actions": {
            "read": client_identities,
            "write": client_identities
        }}}
    });
    if workspace_allow_list {
        acls["workspaces"] = json!({"allow_list": {"actions": {
            "read": client_identities,
            "write": client_identities,
            "maintainers": client_identities
        }}});
    }
    write_atomic(
        &dir.join("acls.json"),
        &serde_json::to_string_pretty(&acls)?,
    )
}

pub(crate) fn run(args: Args) -> Result<()> {
    let args = with_env_fallbacks(args, |var| std::env::var_os(var));
    let dir = std::path::absolute(&args.path)
        .with_context(|| format!("resolving {}", args.path.display()))?;
    if is_deployment_dir(&dir) {
        bail!("{} is already a local deployment", dir.display());
    }
    // Decided before anything is created, so a missing or bad binary
    // source leaves no half-made deployment behind.
    let source = BinarySource::from_args(&args, |var| std::env::var_os(var))?;
    let deployment = args.deployment.clone().unwrap_or_else(|| {
        dir.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "local".to_owned())
    });

    create_layout(&dir)?;
    write_config(&dir, &deployment)?;
    let certs_src = args
        .certs_dir
        .or_else(|| find_checkout_file("eden/mononoke/tests/integration/certs/facebook"))
        .ok_or_else(|| anyhow!("could not find test certificates; pass --certs-dir"))?;
    copy_cert_files(&certs_src, &dir.join("certs"))?;
    seed_just_knobs(&dir, args.just_knobs)?;
    write_acls(&dir, !args.no_commit_cloud_allow_list)?;

    let mode = source.mode();
    let (buck_mode, checkout) = source.build().unzip();
    let binaries = source.binaries(&dir)?;
    write_binaries_file(&dir, &binaries)?;
    if mode == BinaryMode::Save {
        crate::deployment::save_self_into_bin(&dir)?;
    } else {
        crate::deployment::link_self_into_bin(&dir)?;
    }
    let local = LocalDeployment {
        dir,
        state: DeploymentState {
            version: 1,
            deployment: deployment.clone(),
            binary_mode: mode,
            buck_mode,
            checkout,
            ports: BTreeMap::new(),
        },
    };
    local.save_state()?;
    println!(
        "created local deployment {} (deployment {deployment}, binaries: {})",
        local.dir.display(),
        mode.as_str()
    );
    if std::io::stdout().is_terminal() {
        println!(
            "next: cd {} && ./bin/monolode create-repo REPO --hg && ./bin/monolode start",
            local.dir.display()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    #[derive(Parser)]
    struct Cli {
        #[command(flatten)]
        init: Args,
    }

    const ALL_ENV: [(&str, &str); 4] = [
        ("MONOLODE_CERTS_DIR", "/env/certs"),
        ("MONOLODE_JUST_KNOBS", "/env/just_knobs.json"),
        ("MONOLODE_BIN_DIR", "/env/bin"),
        ("MONOLODE_BINARIES_FILE", "/env/binaries.txt"),
    ];

    const RUNNER_ENV: [(&str, &str); 2] = [
        ("TEST_CERTS", "/runner/certs"),
        ("JUST_KNOBS_DEFAULTS", "/runner/knobs"),
    ];

    fn resolve(argv: &[&str], env: &[(&str, &str)]) -> Args {
        let cli = Cli::try_parse_from(std::iter::once("init").chain(argv.iter().copied()))
            .expect("parse init args");
        with_env_fallbacks(cli.init, |var| {
            env.iter()
                .find(|(name, _)| *name == var)
                .map(|(_, value)| OsString::from(value))
        })
    }

    #[test]
    fn env_fills_unset_inputs() {
        let args = resolve(&["deployment"], &ALL_ENV);
        assert_eq!(args.certs_dir, Some(PathBuf::from("/env/certs")));
        assert_eq!(args.just_knobs, Some(PathBuf::from("/env/just_knobs.json")));
        // Both binary sources are filled; `run` prefers the bin dir.
        assert_eq!(args.bin_dir, Some(PathBuf::from("/env/bin")));
        assert_eq!(args.binaries_file, Some(PathBuf::from("/env/binaries.txt")));
    }

    #[test]
    fn flags_beat_env() {
        let args = resolve(
            &[
                "deployment",
                "--certs-dir",
                "/flag/certs",
                "--just-knobs",
                "/flag/just_knobs.json",
                "--binaries-file",
                "/flag/binaries.txt",
            ],
            &ALL_ENV,
        );
        assert_eq!(args.certs_dir, Some(PathBuf::from("/flag/certs")));
        assert_eq!(
            args.just_knobs,
            Some(PathBuf::from("/flag/just_knobs.json"))
        );
        assert_eq!(
            args.binaries_file,
            Some(PathBuf::from("/flag/binaries.txt"))
        );
        assert_eq!(
            args.bin_dir, None,
            "MONOLODE_BIN_DIR must not override an explicit --binaries-file"
        );
    }

    #[test]
    fn binary_mode_flag_ignores_binary_env() {
        for flag in ["--buck", "--save", "--prod"] {
            let args = resolve(&["deployment", flag], &ALL_ENV);
            assert_eq!(args.bin_dir, None, "{flag} must ignore MONOLODE_BIN_DIR");
            assert_eq!(
                args.binaries_file, None,
                "{flag} must ignore MONOLODE_BINARIES_FILE"
            );
            // Certificates and knobs are independent of the binary mode.
            assert_eq!(args.certs_dir, Some(PathBuf::from("/env/certs")));
        }
    }

    #[test]
    fn runner_variables_count_only_inside_a_test() {
        let args = resolve(&["deployment"], &RUNNER_ENV);
        assert_eq!(args.certs_dir, None, "TEST_CERTS outside a test is ignored");
        assert_eq!(args.just_knobs, None);

        let in_test = [RUNNER_ENV[0], RUNNER_ENV[1], ("TESTTMP", "/tmp/t")];
        let args = resolve(&["deployment"], &in_test);
        assert_eq!(args.certs_dir, Some(PathBuf::from("/runner/certs")));
        assert_eq!(args.just_knobs, Some(PathBuf::from("/runner/knobs")));
    }

    #[test]
    fn empty_variables_count_as_unset() {
        let env = [
            ("MONOLODE_CERTS_DIR", ""),
            ("TEST_CERTS", "/runner/certs"),
            ("TESTTMP", "/tmp/t"),
        ];
        let args = resolve(&["deployment"], &env);
        assert_eq!(
            args.certs_dir,
            Some(PathBuf::from("/runner/certs")),
            "an empty MONOLODE_CERTS_DIR falls through to the runner's certificates"
        );

        let dir = tempfile::tempdir().expect("tempdir");
        let mut env = staged_env(dir.path(), &["SCS_SERVER"]);
        env.push(("LFS_SERVER".to_owned(), OsString::new()));
        let binaries = staged(&env)
            .expect("an empty binary variable is not an error")
            .expect("one binary staged");
        assert_eq!(
            binaries.values().collect::<Vec<_>>(),
            [&dir.path().join("scs_server")],
            "the empty variable stages nothing"
        );
    }

    #[test]
    fn no_flags_or_env_leaves_inputs_unset() {
        let args = resolve(&["deployment"], &[]);
        assert_eq!(args.certs_dir, None);
        assert_eq!(args.just_knobs, None);
        assert_eq!(args.bin_dir, None);
        assert_eq!(args.binaries_file, None);
    }

    /// Stage an empty file per variable under `dir`, as the runner does.
    fn staged_env(dir: &Path, vars: &[&str]) -> Vec<(String, OsString)> {
        vars.iter()
            .map(|var| {
                let path = dir.join(var.to_lowercase());
                std::fs::write(&path, "").expect("stage binary");
                (var.to_string(), path.into_os_string())
            })
            .collect()
    }

    /// The binaries staged by `env`, inside a test.
    fn staged(env: &[(String, OsString)]) -> Result<Option<Binaries>> {
        env_staged_binaries(|var| {
            if var == "TESTTMP" {
                return Some(OsString::from("/tmp/t"));
            }
            env.iter()
                .find(|(name, _)| name == var)
                .map(|(_, value)| value.clone())
        })
    }

    const REQUIRED_VARS: [&str; 6] = [
        "MONONOKE_SERVER",
        "SCS_SERVER",
        "MONONOKE_GIT_SERVER",
        "MONONOKE_ADMIN",
        "MONONOKE_TESTTOOL",
        "SCS_CLIENT",
    ];

    #[test]
    fn env_binaries_need_a_test_and_a_staged_binary() {
        let none = staged(&[]).expect("no variables is not an error");
        assert!(none.is_none(), "with nothing staged, env mode is off");

        let dir = tempfile::tempdir().expect("tempdir");
        let env = staged_env(dir.path(), &["SCS_SERVER"]);
        let outside_a_test = env_staged_binaries(|var| {
            env.iter()
                .find(|(name, _)| name == var)
                .map(|(_, value)| value.clone())
        })
        .expect("not an error");
        assert!(
            outside_a_test.is_none(),
            "without TESTTMP, staged variables are ignored"
        );
    }

    #[test]
    fn env_binaries_take_the_staged_ones() {
        let dir = tempfile::tempdir().expect("tempdir");
        let binaries = staged(&staged_env(dir.path(), &["SCS_SERVER", "SCS_CLIENT"]))
            .expect("staged binaries exist")
            .expect("binaries staged");
        assert_eq!(
            binaries.keys().copied().collect::<Vec<_>>(),
            [Binary::ScsServer, Binary::Scsc],
            "a test stages only the binaries it uses, with or without the SLAPI server"
        );
        assert_eq!(binaries[&Binary::Scsc], dir.path().join("scs_client"));
    }

    #[test]
    fn env_binaries_must_exist() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut env = staged_env(dir.path(), &REQUIRED_VARS);
        env.push(("LFS_SERVER".to_owned(), dir.path().join("absent").into()));
        let err = staged(&env).expect_err("a staged path that does not exist");
        assert!(err.to_string().contains("LFS_SERVER"), "{err:#}");
    }

    #[test]
    fn missing_binary_source_creates_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("deployment");
        let cli = Cli::try_parse_from(["init", path.to_str().expect("utf-8 path")])
            .expect("parse init args");
        let err = run(cli.init).expect_err("no binary source");
        assert!(err.to_string().contains("is required"), "{err:#}");
        assert!(
            !path.exists(),
            "nothing is created before the arguments are checked"
        );
    }

    #[test]
    fn bad_bin_dir_creates_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("deployment");
        let empty = dir.path().join("empty");
        std::fs::create_dir(&empty).expect("empty bin dir");
        let cli = Cli::try_parse_from([
            "init",
            path.to_str().expect("utf-8 path"),
            "--bin-dir",
            empty.to_str().expect("utf-8 path"),
        ])
        .expect("parse init args");
        let err = run(cli.init).expect_err("the bin dir has no binaries");
        assert!(
            err.to_string().contains("has no mononoke binary"),
            "{err:#}"
        );
        assert!(
            !path.exists(),
            "binaries on disk are checked before anything is created"
        );
    }

    #[test]
    fn conflicting_certificates_are_an_error() {
        let src = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(src.path().join("nested")).expect("nested dir");
        std::fs::write(src.path().join("root-ca.crt"), "a").expect("write crt");
        std::fs::write(src.path().join("nested/root-ca.crt"), "a").expect("same crt");
        let dest = tempfile::tempdir().expect("tempdir");
        copy_cert_files(src.path(), dest.path()).expect("identical copies are one certificate");

        std::fs::write(src.path().join("nested/root-ca.crt"), "b").expect("different crt");
        let dest = tempfile::tempdir().expect("tempdir");
        let err = copy_cert_files(src.path(), dest.path()).expect_err("two different root-ca.crt");
        assert!(err.to_string().contains("same name"), "{err:#}");
    }

    #[test]
    fn cert_copy_is_retryable() {
        let src = tempfile::tempdir().expect("tempdir");
        let nested = src.path().join("certs/facebook");
        std::fs::create_dir_all(&nested).expect("create nested certs");
        std::fs::write(nested.join("localhost.crt"), "crt").expect("write crt");
        std::fs::write(nested.join("localhost.key"), "key").expect("write key");
        std::fs::write(nested.join("README"), "not a cert").expect("write readme");
        let dest = tempfile::tempdir().expect("tempdir");

        copy_cert_files(src.path(), dest.path()).expect("first copy");
        // A retry finds the earlier copies already in place.
        copy_cert_files(src.path(), dest.path()).expect("retried copy");
        let mut copied = std::fs::read_dir(dest.path())
            .expect("read dest")
            .map(|entry| entry.expect("entry").file_name())
            .collect::<Vec<_>>();
        copied.sort();
        assert_eq!(copied, ["localhost.crt", "localhost.key"]);

        let empty = tempfile::tempdir().expect("tempdir");
        copy_cert_files(empty.path(), dest.path()).expect_err("no certificates in source");
    }

    #[test]
    fn acls_allow_commit_cloud_workspaces_unless_asked_not_to() {
        let dir = tempfile::tempdir().expect("tempdir");
        let read = |dir: &Path| -> serde_json::Value {
            serde_json::from_str(&std::fs::read_to_string(dir.join("acls.json")).expect("read"))
                .expect("parse")
        };
        write_acls(dir.path(), true).expect("write");
        let acls = read(dir.path());
        assert_eq!(
            acls["workspaces"]["allow_list"]["actions"]["write"],
            acls["repos"]["default"]["actions"]["write"],
            "the client identities may write to every workspace"
        );
        write_acls(dir.path(), false).expect("write");
        assert!(
            read(dir.path()).get("workspaces").is_none(),
            "without the allow list, workspaces keep to their owners"
        );
    }
}
