/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! `start`, `stop` and `restart`. Starting waits until each service
//! actually answers, unless `--no-wait` is given.

use std::io::Write;
use std::path::PathBuf;

use anyhow::Context;
use anyhow::Result;

use crate::clients;
use crate::deployment::DeploymentLock;
use crate::deployment::LocalDeployment;
use crate::services;
use crate::services::Service;

#[derive(clap::Args)]
pub(crate) struct StartArgs {
    #[arg(value_enum)]
    pub(crate) services: Vec<Service>,
    /// Do not wait for readiness after spawning
    #[arg(long)]
    pub(crate) no_wait: bool,
    /// Also append spawned pids to this file (for the .t test runner)
    #[arg(long)]
    pub(crate) daemon_pids: Option<PathBuf>,
}

#[derive(clap::Args)]
pub(crate) struct ServicesArgs {
    #[arg(value_enum)]
    pub(crate) services: Vec<Service>,
}

pub(crate) fn start(deployment: &mut LocalDeployment, args: StartArgs) -> Result<()> {
    let _lock = DeploymentLock::acquire(&deployment.dir)?;
    let daemon_pids = args
        .daemon_pids
        .or_else(|| std::env::var_os("DAEMON_PIDS").map(PathBuf::from));
    for service in services::resolve_services(args.services) {
        services::start_one(deployment, service, args.no_wait)?;
        if let Some(file) = &daemon_pids {
            if let Some(pid) = services::read_pid(deployment, service) {
                let mut f = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(file)
                    .with_context(|| format!("opening {}", file.display()))?;
                writeln!(f, "{pid}").with_context(|| format!("writing {}", file.display()))?;
            }
        }
    }
    clients::generate_client_configs(deployment)?;
    Ok(())
}

pub(crate) fn stop(deployment: &LocalDeployment, args: ServicesArgs) -> Result<()> {
    let _lock = DeploymentLock::acquire(&deployment.dir)?;
    for service in services::resolve_services(args.services) {
        services::stop_one(deployment, service)?;
    }
    Ok(())
}

pub(crate) fn restart(deployment: &mut LocalDeployment, args: ServicesArgs) -> Result<()> {
    let _lock = DeploymentLock::acquire(&deployment.dir)?;
    let services = services::resolve_services(args.services);
    for service in &services {
        services::stop_one(deployment, *service)?;
    }
    for service in services {
        services::start_one(deployment, service, false)?;
    }
    clients::generate_client_configs(deployment)?;
    Ok(())
}
