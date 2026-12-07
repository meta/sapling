/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! `admin` and `testtool`: run mononoke_admin/testtool with the deployment's
//! config flags added. `scsc`: run scsc with the deployment's SCS address
//! and client certificate environment.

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

/// A command running `binary` (admin or testtool) with the deployment's
/// config flags added.
pub(crate) fn tool_command(
    deployment: &LocalDeployment,
    binary: Binary,
    args: &[String],
) -> Result<Command> {
    let binary = deployment.binary(binary)?;
    let mut cmd = Command::new(&binary);
    // One-shot tools at WARN by default: config-load INFO lines
    // ("Loading the deployment at ...") are noise for a command whose
    // output is the point. Left out when the user picks a level, since
    // `--debug` and `--log-level` are mutually exclusive.
    let sets_level = args
        .iter()
        .any(|a| a == "--debug" || a == "--log-level" || a.starts_with("--log-level="));
    if !sets_level {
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
    cmd.args(args);
    Ok(cmd)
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
