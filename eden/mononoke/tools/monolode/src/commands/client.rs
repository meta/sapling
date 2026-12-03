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
use anyhow::anyhow;

use crate::clients;
use crate::commands::exit_code;
use crate::config;
use crate::deployment::LocalDeployment;
use crate::deployment::write_atomic;
use crate::services;
use crate::services::Service;

#[derive(clap::Args)]
pub(crate) struct SaplingrcArgs {
    pub(crate) repo: String,
}

#[derive(clap::Args)]
pub(crate) struct CloneArgs {
    pub(crate) repo: String,
    pub(crate) dir: PathBuf,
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
        // Git personality: clone from the git server. `git clone -c`
        // writes the certificate settings into the clone's config, so
        // later fetches and pushes use them too.
        let addr = services::read_addr(deployment, Service::Git).unwrap_or_default();
        let port =
            services::parse_port(&addr).ok_or_else(|| anyhow!("git server is not running"))?;
        let certs = deployment.certs_dir();
        let status = Command::new("git")
            .args([
                "clone",
                "-c",
                &format!("http.sslCAInfo={}", certs.join("root-ca.crt").display()),
                "-c",
                &format!("http.sslCert={}", certs.join("client0.crt").display()),
                "-c",
                &format!("http.sslKey={}", certs.join("client0.key").display()),
                &format!("https://localhost:{port}/repos/git/ro/{}.git", args.repo),
            ])
            .arg(&args.dir)
            .status()
            .context("running git clone")?;
        return Ok(exit_code(status));
    }
    let content = clients::sapling_config(deployment, &args.repo)?;
    let saplingrc = deployment
        .dir
        .join("client")
        .join(format!("{}.saplingrc", args.repo));
    write_atomic(&saplingrc, &content)?;
    let addr = services::read_addr(deployment, Service::Slapi).unwrap_or_default();
    let port = services::parse_port(&addr).ok_or_else(|| anyhow!("slapi server is not running"))?;
    let status = Command::new("sl")
        .arg("--configfile")
        .arg(&saplingrc)
        .arg("clone")
        .arg(format!("mononoke://localhost:{port}/{}", args.repo))
        .arg(&args.dir)
        .status()
        .context("running sl clone")?;
    Ok(exit_code(status))
}
