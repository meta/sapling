/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::collections::BTreeMap;
use std::ffi::OsString;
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

/// Find `name` under `dir`, at most `depth` levels down.
fn find_file_shallow(dir: &std::path::Path, name: &str, depth: usize) -> Option<PathBuf> {
    let entries = std::fs::read_dir(dir).ok()?;
    let mut subdirs = Vec::new();
    for entry in entries.flatten() {
        if entry.file_name() == name {
            return Some(entry.path());
        }
        if depth > 0 && entry.file_type().is_ok_and(|t| t.is_dir()) {
            subdirs.push(entry.path());
        }
    }
    subdirs
        .iter()
        .find_map(|sub| find_file_shallow(sub, name, depth - 1))
}

/// Copy the certificates (`.crt`, `.key`, `.seeds`) found under `src`
/// into `dest`. Staged cert directories (buck filegroups) may nest the
/// files a couple of levels down; search shallowly rather than assuming
/// a flat layout. Files already in `dest` (from an earlier init that
/// failed later) are kept.
fn copy_cert_files(src: &Path, dest: &Path) -> Result<()> {
    fn collect_cert_files(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.ends_with(".crt") || name.ends_with(".key") || name.ends_with(".seeds") {
                out.push(path);
            } else if depth > 0 && entry.file_type().is_ok_and(|t| t.is_dir()) {
                collect_cert_files(&path, depth - 1, out);
            }
        }
    }
    let mut cert_files = Vec::new();
    collect_cert_files(src, 3, &mut cert_files);
    if cert_files.is_empty() {
        bail!("no certificates (.crt/.key) found in {}", src.display());
    }
    cert_files.sort();
    cert_files.dedup_by(|a, b| a.file_name() == b.file_name());
    for file in &cert_files {
        let target = dest.join(file.file_name().expect("cert file has a name"));
        if target.exists() {
            continue;
        }
        std::fs::copy(file, &target)
            .with_context(|| format!("copying {} to {}", file.display(), target.display()))?;
    }
    Ok(())
}

pub(crate) fn run(args: Args) -> Result<()> {
    let Args {
        path,
        buck,
        save,
        prod,
        bin_dir,
        binaries_file,
        deployment,
        certs_dir,
        just_knobs,
        oss,
        dev,
        mode,
    } = with_env_fallbacks(args, |var| std::env::var_os(var));
    let dir = if path.is_absolute() {
        path
    } else {
        std::env::current_dir()?.join(path)
    };
    if is_deployment_dir(&dir) {
        bail!("{} is already a local deployment", dir.display());
    }
    let deployment = deployment.unwrap_or_else(|| {
        dir.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "local".to_owned())
    });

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

    // Config: the deployment (no repos yet) under the --config root,
    // plus the ancillary configerator files the servers read by path.
    let cfgr = dir.join("configerator");
    let deployment_config = config::empty_deployment(&dir, &deployment);
    config::validate(&deployment_config, &[])?;
    config::write_json_atomic(
        &config::deployment_path(&dir.join("config"), &deployment),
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

    // Certificates and JustKnobs seed.
    let certs_src = certs_dir
        .or_else(|| find_checkout_file("eden/mononoke/tests/integration/certs/facebook"))
        .ok_or_else(|| anyhow!("could not find test certificates; pass --certs-dir"))?;
    copy_cert_files(&certs_src, &dir.join("certs"))?;
    // The runner's JUST_KNOBS_DEFAULTS names a staged directory
    // containing just_knobs.json somewhere shallow, not the file itself.
    let just_knobs = just_knobs.map(|path| {
        if path.is_dir() {
            find_file_shallow(&path, "just_knobs.json", 3).unwrap_or(path)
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
    // Seed the test JustKnobs verbatim; parse once so a malformed seed
    // fails at init rather than at server start. Servers read knobs at
    // start; RepoSpec edits reload live through the reconcile loop.
    let knobs_text = std::fs::read_to_string(&knobs_src)
        .with_context(|| format!("reading just_knobs.json from {}", knobs_src.display()))?;
    serde_json::from_str::<serde_json::Value>(&knobs_text).context("parsing just_knobs.json")?;
    write_atomic(&cfgr.join("just_knobs.json"), &knobs_text)?;

    // The file ACL provider matches the identities in the test
    // certificates: the facebook certs carry Mononoke identities, the
    // open-source certs are plain X.509 subjects.
    let client_identities = if cfg!(fbcode_build) {
        ["USER:myusername0", "SERVICE_IDENTITY:proxy"]
    } else {
        [
            "X509_SUBJECT_NAME:CN=client0,O=Mononoke,C=US,ST=CA",
            "X509_SUBJECT_NAME:CN=proxy,O=Mononoke,C=US,ST=CA",
        ]
    };
    write_atomic(
        &dir.join("acls.json"),
        &serde_json::to_string_pretty(&json!({
            "repos": {"default": {"actions": {
                "read": client_identities,
                "write": client_identities
            }}}
        }))?,
    )?;

    // Binaries.
    let buck_mode = crate::facebook::buck::buck_mode(oss, dev, mode.as_deref());
    let (mode, binaries) = if buck {
        let root = find_fbsource_root()?;
        (BinaryMode::Buck, buck_build_binaries(&root, &buck_mode)?)
    } else if save {
        let root = find_fbsource_root()?;
        (
            BinaryMode::Save,
            crate::facebook::buck::save_binaries(&root, &dir, &buck_mode)?,
        )
    } else if prod {
        let root = find_fbsource_root()?;
        let tools = crate::facebook::buck::buck_build_tools(&root, &buck_mode)?;
        (
            BinaryMode::Prod,
            crate::facebook::prod::prod_binaries(&dir, tools, false)?,
        )
    } else if let Some(bin_dir) = bin_dir {
        // Absolute, so services start from it whatever the caller's cwd.
        let bin_dir = std::path::absolute(&bin_dir)
            .with_context(|| format!("resolving --bin-dir {}", bin_dir.display()))?;
        let binaries = Binary::VARIANTS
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
            .collect::<Result<Binaries>>()?;
        (BinaryMode::BinDir, binaries)
    } else if let Some(file) = binaries_file {
        // As with --bin-dir: record absolute paths (so services start
        // whatever the caller's cwd) and check the required binaries
        // are actually there.
        let binaries = parse_binaries_file(&file)?
            .into_iter()
            .map(|(name, path)| {
                let path = std::path::absolute(&path)
                    .with_context(|| format!("resolving {name} binary {}", path.display()))?;
                if !path.exists() {
                    bail!(
                        "--binaries-file entry for {name} does not exist: {}",
                        path.display()
                    );
                }
                Ok((name, path))
            })
            .collect::<Result<Binaries>>()?;
        if let Some(binary) = Binary::VARIANTS
            .iter()
            .find(|binary| !binary.is_optional() && !binaries.contains_key(binary))
        {
            bail!("--binaries-file {} has no {binary} entry", file.display());
        }
        (BinaryMode::File, binaries)
    } else if let Some(binaries) = env_staged_binaries(|key| std::env::var_os(key))? {
        // Test runners stage each binary under its own environment
        // variable; take the deployment's binaries from there.
        (BinaryMode::Env, binaries)
    } else {
        bail!("one of --buck, --save, --prod, --bin-dir or --binaries-file is required");
    };
    write_binaries_file(&dir, &binaries)?;

    let state = DeploymentState {
        version: 1,
        deployment: deployment.clone(),
        binary_mode: mode,
        buck_mode: matches!(mode, BinaryMode::Buck | BinaryMode::Save | BinaryMode::Prod)
            .then_some(buck_mode),
        ports: BTreeMap::new(),
    };
    if mode == BinaryMode::Buck {
        crate::deployment::link_self_into_bin(&dir)?;
    }
    let local = LocalDeployment { dir, state };
    local.save_state()?;
    println!(
        "created local deployment {} (deployment {deployment}, binaries: {})",
        local.dir.display(),
        mode.as_str()
    );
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
}
