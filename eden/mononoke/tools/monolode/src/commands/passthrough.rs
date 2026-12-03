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

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;

use crate::clients;
use crate::deployment::LocalDeployment;
use crate::services;

#[derive(clap::Args)]
pub(crate) struct Args {
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub(crate) args: Vec<String>,
}

fn run_binary(deployment: &LocalDeployment, binary_name: &str, args: &[String]) -> Result<()> {
    let binaries = deployment.binaries()?;
    let binary = binaries
        .get(binary_name)
        .ok_or_else(|| anyhow!("no {binary_name} binary in binaries.txt"))?;
    let mut cmd = Command::new(binary);
    cmd.args(services::common_args(deployment));
    cmd.args(services::cache_args());
    cmd.args(args);
    let status = cmd
        .status()
        .with_context(|| format!("running {}", binary.display()))?;
    std::process::exit(status.code().unwrap_or(1));
}

pub(crate) fn admin(deployment: &LocalDeployment, args: Args) -> Result<()> {
    run_binary(deployment, "admin", &args.args)
}

pub(crate) fn testtool(deployment: &LocalDeployment, args: Args) -> Result<()> {
    run_binary(deployment, "testtool", &args.args)
}

pub(crate) fn scsc(deployment: &LocalDeployment, args: Args) -> Result<()> {
    let binaries = deployment.binaries()?;
    let binary = binaries
        .get("scsc")
        .ok_or_else(|| anyhow!("no scsc binary in binaries.txt"))?;
    let mut cmd = Command::new(binary);
    // The deployment knows its certs and the port SCS bound; spare the
    // user the five environment variables and --host by setting both
    // here (an explicit --host/-H in the args wins).
    cmd.envs(clients::scsc_env(deployment));
    if !args
        .args
        .iter()
        .any(|a| a == "--host" || a.starts_with("--host=") || (a.starts_with("-H") && a.len() > 1))
    {
        let addr = services::read_addr(deployment, "scs")
            .ok_or_else(|| anyhow!("scs is not running (no bound address)"))?;
        cmd.args(["--host", &addr]);
    }
    cmd.args(&args.args);
    let status = cmd
        .status()
        .with_context(|| format!("running {}", binary.display()))?;
    std::process::exit(status.code().unwrap_or(1));
}
