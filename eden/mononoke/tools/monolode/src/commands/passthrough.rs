/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! `admin` and `testtool`: run mononoke_admin/testtool with the deployment's
//! config flags added.

use std::process::Command;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;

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
