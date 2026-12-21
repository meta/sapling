/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! `admin`, `testtool`, `gitimport`, `gitexport` and `git-bundle-generator`:
//! run the tool with the deployment's config flags added. `scsc`: run scsc with the deployment's
//! SCS address and client certificate environment.

use std::path::PathBuf;
use std::process::Command;
use std::process::ExitCode;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;

use crate::clients;
use crate::commands::exit_code;
use crate::deployment::Binary;
use crate::deployment::LocalDeployment;
use crate::services;
use crate::services::Service;

#[derive(clap::Args)]
pub(crate) struct Args {
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub(crate) args: Vec<String>,
}

/// A command running `binary` (a Mononoke one-shot tool) with the
/// deployment's config flags added.
pub(crate) fn tool_command(
    deployment: &LocalDeployment,
    binary: Binary,
    args: &[String],
) -> Result<Command> {
    let path = deployment.binary(binary)?;
    let mut cmd = Command::new(&path);
    // admin and testtool at WARN by default: config-load INFO lines
    // ("Loading the deployment at ...") are noise for a command whose
    // output is the point. gitimport and gitexport report their results
    // (imported refs, progress) at INFO, so they keep the default. Left
    // out when the user picks a level, since `--debug` and `--log-level`
    // are mutually exclusive.
    let sets_level = args
        .iter()
        .any(|a| a == "--debug" || a == "--log-level" || a.starts_with("--log-level="));
    if !sets_level && matches!(binary, Binary::Admin | Binary::Testtool) {
        cmd.args(["--log-level", "WARN"]);
    }
    // One-shot tools link C++ logging that chatters on stderr (SMC tier
    // fetches and friends); the integration-test library has always run
    // them at FATAL-only, so do the same unless the user set a level.
    if std::env::var_os("GLOG_minloglevel").is_none() {
        cmd.env("GLOG_minloglevel", "5");
    }
    // Inside a test, log without timestamps or source locations, as the
    // integration-test library does, so expected output can include logs.
    if std::env::var_os("TESTTMP").is_some() {
        cmd.arg("--tracing-test-format");
    }
    cmd.args(services::common_args(deployment));
    cmd.args(services::cache_args());
    cmd.env(services::SCRIBE_DIR_VAR, services::scribe_dir(deployment));
    if binary == Binary::Gitimport {
        cmd.args(gitimport_args(deployment, args, &search_path()));
    }
    cmd.args(args);
    Ok(cmd)
}

/// What gitimport needs to import from a local git repo: the git binary
/// (gitimport defaults to `git.real`, which only Meta hosts have), and a
/// client certificate for LFS servers. Each is left out when `args` set it.
fn gitimport_args(deployment: &LocalDeployment, args: &[String], path: &[PathBuf]) -> Vec<String> {
    let sets = |flag: &str| {
        args.iter()
            .any(|a| a == flag || a.starts_with(&format!("{flag}=")))
    };
    let mut extra = Vec::new();
    if !sets("--git-command-path") {
        let git = if path.iter().any(|dir| dir.join("git.real").is_file()) {
            "git.real"
        } else {
            "git"
        };
        extra.extend(["--git-command-path".to_owned(), git.to_owned()]);
    }
    if !args.iter().any(|a| a.starts_with("--tls-")) {
        let certs = deployment.certs_dir();
        extra.extend(
            [
                ("--tls-ca", "root-ca.crt"),
                ("--tls-certificate", "client0.crt"),
                ("--tls-private-key", "client0.key"),
            ]
            .into_iter()
            .flat_map(|(flag, file)| [flag.to_owned(), certs.join(file).display().to_string()]),
        );
    }
    extra
}

fn search_path() -> Vec<PathBuf> {
    std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).collect())
        .unwrap_or_default()
}

fn run_binary(deployment: &LocalDeployment, binary: Binary, args: &[String]) -> Result<ExitCode> {
    let mut cmd = tool_command(deployment, binary, args)?;
    let status = cmd
        .status()
        .with_context(|| format!("running {}", cmd.get_program().display()))?;
    Ok(exit_code(status))
}

pub(crate) fn admin(deployment: &LocalDeployment, args: Args) -> Result<ExitCode> {
    run_binary(deployment, Binary::Admin, &args.args)
}

pub(crate) fn testtool(deployment: &LocalDeployment, args: Args) -> Result<ExitCode> {
    run_binary(deployment, Binary::Testtool, &args.args)
}

pub(crate) fn gitimport(deployment: &LocalDeployment, args: Args) -> Result<ExitCode> {
    run_binary(deployment, Binary::Gitimport, &args.args)
}

pub(crate) fn gitexport(deployment: &LocalDeployment, args: Args) -> Result<ExitCode> {
    run_binary(deployment, Binary::Gitexport, &args.args)
}

pub(crate) fn git_bundle_generator(deployment: &LocalDeployment, args: Args) -> Result<ExitCode> {
    run_binary(deployment, Binary::GitBundleGenerator, &args.args)
}

pub(crate) fn scsc(deployment: &LocalDeployment, args: Args) -> Result<ExitCode> {
    let binary = deployment.binary(Binary::Scsc)?;
    let mut cmd = Command::new(&binary);
    // The deployment knows its certs and the port SCS bound; spare the
    // user the five environment variables and --host by setting both
    // here (an explicit --host/-H in the args wins).
    cmd.envs(clients::scsc_env(deployment));
    if !args
        .args
        .iter()
        .any(|a| a == "--host" || a.starts_with("--host=") || (a.starts_with("-H") && a.len() > 1))
    {
        let addr = services::read_addr(deployment, Service::Scs)
            .ok_or_else(|| anyhow!("scs is not running (no bound address)"))?;
        cmd.args(["--host", &addr]);
    }
    cmd.args(&args.args);
    let status = cmd
        .status()
        .with_context(|| format!("running {}", binary.display()))?;
    Ok(exit_code(status))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deployment::BinaryMode;
    use crate::deployment::DeploymentState;

    fn deployment(dir: &std::path::Path) -> LocalDeployment {
        std::fs::write(
            dir.join("binaries.txt"),
            "admin=/bin/admin\ngitimport=/bin/gitimport\n",
        )
        .expect("binaries.txt");
        LocalDeployment {
            dir: dir.to_path_buf(),
            state: DeploymentState {
                version: 1,
                deployment: "test".to_owned(),
                binary_mode: BinaryMode::BinDir,
                buck_mode: None,
                checkout: None,
                ports: Default::default(),
            },
        }
    }

    fn args(cmd: &Command) -> Vec<String> {
        cmd.get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    fn strings(args: &[&str]) -> Vec<String> {
        args.iter().map(|a| a.to_string()).collect()
    }

    #[test]
    fn gitimport_gets_a_git_binary_and_client_certificates() {
        let dir = tempfile::tempdir().expect("tempdir");
        let deployment = deployment(dir.path());
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).expect("bin dir");

        let extra = gitimport_args(&deployment, &[], std::slice::from_ref(&bin));
        assert_eq!(
            extra[..2],
            strings(&["--git-command-path", "git"]),
            "without git.real on PATH, plain git"
        );
        let certs = deployment.certs_dir();
        assert_eq!(
            extra[2..],
            [
                "--tls-ca".to_owned(),
                certs.join("root-ca.crt").display().to_string(),
                "--tls-certificate".to_owned(),
                certs.join("client0.crt").display().to_string(),
                "--tls-private-key".to_owned(),
                certs.join("client0.key").display().to_string(),
            ],
            "the test client's certificate, for LFS servers"
        );

        std::fs::write(bin.join("git.real"), "").expect("git.real");
        let extra = gitimport_args(&deployment, &[], std::slice::from_ref(&bin));
        assert_eq!(
            extra[..2],
            strings(&["--git-command-path", "git.real"]),
            "git.real where the host has it"
        );
    }

    #[test]
    fn gitimport_arguments_win_over_the_defaults() {
        let dir = tempfile::tempdir().expect("tempdir");
        let deployment = deployment(dir.path());
        let given = strings(&[
            "--git-command-path=/usr/bin/git",
            "--tls-certificate",
            "my.crt",
        ]);
        assert!(
            gitimport_args(&deployment, &given, &[]).is_empty(),
            "neither the git binary nor the certificates are added twice"
        );
    }

    #[test]
    fn only_admin_and_testtool_log_at_warn_by_default() {
        let dir = tempfile::tempdir().expect("tempdir");
        let deployment = deployment(dir.path());
        let admin = tool_command(&deployment, Binary::Admin, &[]).expect("admin");
        assert!(
            args(&admin)
                .windows(2)
                .any(|w| w == ["--log-level", "WARN"]),
            "admin's config-load logs are noise"
        );
        let gitimport = tool_command(&deployment, Binary::Gitimport, &[]).expect("gitimport");
        let gitimport_args = args(&gitimport);
        assert!(
            !gitimport_args.iter().any(|a| a == "--log-level"),
            "gitimport reports its results at INFO"
        );
        assert!(
            gitimport_args.iter().any(|a| a == "--git-command-path"),
            "gitimport gets its git binary"
        );
        let admin = tool_command(&deployment, Binary::Admin, &[]).expect("admin");
        assert!(
            !args(&admin).iter().any(|a| a == "--git-command-path"),
            "only gitimport takes the gitimport flags"
        );
        let err = tool_command(&deployment, Binary::Gitexport, &[]).expect_err("not provided");
        assert_eq!(err.to_string(), "no gitexport binary in binaries.txt");
    }
}
