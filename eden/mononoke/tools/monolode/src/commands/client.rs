/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Client setup commands: `saplingrc` (write the Sapling config for a repo)
//! and `clone`.

use std::path::PathBuf;
use std::process::Command;
use std::process::ExitCode;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;

use crate::clients;
use crate::commands::exit_code;
use crate::config;
use crate::deployment::LocalDeployment;
use crate::deployment::write_atomic;

#[derive(clap::Args)]
pub(crate) struct SaplingrcArgs {
    pub(crate) repo: String,
}

#[derive(clap::Args)]
pub(crate) struct CloneArgs {
    pub(crate) repo: String,
    pub(crate) dir: PathBuf,
    /// Present this test certificate (`certs/<NAME>.crt`) instead of
    /// client0 (git repos)
    #[arg(long = "as", value_name = "NAME")]
    pub(crate) identity: Option<String>,
    /// Extra arguments for the client's clone command, after `--`
    #[arg(last = true)]
    pub(crate) client_args: Vec<String>,
}

pub(crate) fn saplingrc(deployment: &LocalDeployment, args: SaplingrcArgs) -> Result<()> {
    let content = clients::sapling_config(deployment, &args.repo)?;
    let path = deployment
        .dir
        .join("client")
        .join(format!("{}.saplingrc", args.repo));
    write_atomic(&path, &content)?;
    println!("{}", path.display());
    Ok(())
}

pub(crate) fn clone(deployment: &LocalDeployment, args: CloneArgs) -> Result<ExitCode> {
    let scheme = config::repo_scheme(&deployment.config_dir(), &args.repo)?;
    if scheme == config::RepoScheme::Git {
        // Git personality: clone `monolode:<repo>.git` with the generated
        // git config included, both for the clone itself and in the
        // clone's own config.
        let identity = args
            .identity
            .as_deref()
            .unwrap_or(clients::DEFAULT_IDENTITY);
        clients::check_identity(deployment, identity)?;
        let git_config = clients::write_git_config(deployment, identity)?;
        let include = format!("include.path={}", git_config.display());
        let status = Command::new("git")
            .args(["-c", &include, "clone", "-c", &include])
            .args(&args.client_args)
            .arg(format!("monolode:{}.git", args.repo))
            .arg(&args.dir)
            .status()
            .context("running git clone")?;
        return Ok(exit_code(status));
    }
    if args.identity.is_some() {
        bail!("--as is only supported for git repos");
    }
    let content = clients::sapling_config(deployment, &args.repo)?;
    let saplingrc = deployment
        .dir
        .join("client")
        .join(format!("{}.saplingrc", args.repo));
    write_atomic(&saplingrc, &content)?;
    let status = Command::new("sl")
        .arg("--configfile")
        .arg(&saplingrc)
        .arg("clone")
        .args(&args.client_args)
        .arg(format!("monolode:{}", args.repo))
        .arg(&args.dir)
        .status()
        .context("running sl clone")?;
    Ok(exit_code(status))
}
