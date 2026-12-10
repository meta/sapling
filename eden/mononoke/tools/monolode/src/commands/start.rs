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
use anyhow::bail;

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
    /// Extra arguments for the service's server, after `--` (one service
    /// only); `restart` passes them again
    #[arg(last = true)]
    pub(crate) server_args: Vec<String>,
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
    if !args.server_args.is_empty() && args.services.len() != 1 {
        bail!("extra server arguments need exactly one service to pass them to");
    }
    for service in services::resolve_services(args.services) {
        services::start_one(deployment, service, args.no_wait, &args.server_args)?;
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
    stop_services(deployment, args.services)
}

/// Stop the named services, or with none named every one with a pidfile.
/// The caller holds the deployment lock.
pub(crate) fn stop_services(deployment: &LocalDeployment, named: Vec<Service>) -> Result<()> {
    let services = if named.is_empty() {
        services::with_pidfile(deployment)
    } else {
        named
    };
    if services.is_empty() {
        println!("no services running");
    }
    for service in services {
        services::stop_one(deployment, service)?;
    }
    Ok(())
}

pub(crate) fn restart(deployment: &mut LocalDeployment, args: ServicesArgs) -> Result<()> {
    let _lock = DeploymentLock::acquire(&deployment.dir)?;
    let services: Vec<(Service, Vec<String>)> = restart_targets(deployment, args.services)
        .into_iter()
        .map(|service| Ok((service, services::server_args(deployment, service)?)))
        .collect::<Result<_>>()?;
    for (service, _) in &services {
        services::stop_one(deployment, *service)?;
    }
    for (service, server_args) in services {
        services::start_one(deployment, service, false, &server_args)?;
    }
    clients::generate_client_configs(deployment)?;
    Ok(())
}

/// The services `restart` acts on: those named, else every running one,
/// else (with none running) the core ones.
fn restart_targets(deployment: &LocalDeployment, named: Vec<Service>) -> Vec<Service> {
    if !named.is_empty() {
        return named;
    }
    let running = services::running(deployment);
    if running.is_empty() {
        Service::CORE.to_vec()
    } else {
        running
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::deployment::find_deployment;

    /// A local deployment with no config or binaries, enough for the
    /// pidfile checks.
    fn bare_deployment(dir: &Path) -> LocalDeployment {
        std::fs::create_dir_all(dir.join("config/deployments")).expect("config");
        std::fs::create_dir_all(dir.join("run")).expect("run");
        std::fs::write(
            dir.join("monolode.json"),
            r#"{"version": 1, "deployment": "test", "binary_mode": "bin-dir"}"#,
        )
        .expect("state");
        find_deployment(Some(dir.to_path_buf())).expect("deployment")
    }

    #[test]
    fn restart_defaults_to_the_running_services_else_the_core_ones() {
        let dir = tempfile::tempdir().expect("tempdir");
        let deployment = bare_deployment(dir.path());
        assert_eq!(
            restart_targets(&deployment, Vec::new()),
            Service::CORE.to_vec(),
            "with nothing running, the core services"
        );
        assert_eq!(
            restart_targets(&deployment, vec![Service::Git]),
            vec![Service::Git],
            "named services are used as given"
        );

        // A live process running the binary its pidfile records is running.
        let (mut child, exe) = crate::test_util::spawn_sleep();
        let pid = child.id();
        std::fs::write(
            deployment.run_dir().join("lfs.pid"),
            format!("{pid}\n{}\n", exe.display()),
        )
        .expect("pidfile");
        let targets = restart_targets(&deployment, Vec::new());
        child.kill().expect("kill sleep");
        child.wait().expect("wait sleep");
        assert_eq!(targets, vec![Service::Lfs], "only the running service");
    }
}
