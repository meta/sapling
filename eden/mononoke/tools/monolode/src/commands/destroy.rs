/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! `destroy`: stop every service, unmount the production package images a
//! `--prod` deployment mounted (`rm -rf` cannot remove a live FUSE mount),
//! and delete the local deployment.

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;

use crate::commands::start;
use crate::deployment::DeploymentLock;
use crate::deployment::LocalDeployment;

#[derive(clap::Args)]
pub(crate) struct Args {
    /// Confirm deleting the local deployment directory and everything in it
    #[arg(long)]
    pub(crate) yes: bool,
}

pub(crate) fn run(deployment: &LocalDeployment, args: Args) -> Result<()> {
    let dir = &deployment.dir;
    if !args.yes {
        bail!(
            "destroy deletes {} and everything in it; pass --yes to confirm",
            dir.display()
        );
    }
    // Held through the delete, so a concurrent `start` cannot spawn servers
    // whose pidfiles the delete would then remove.
    let _lock = DeploymentLock::acquire(dir)?;
    start::stop_services(deployment, Vec::new())?;
    crate::facebook::prod::unmount_all(dir)?;
    std::fs::remove_dir_all(dir).with_context(|| format!("deleting {}", dir.display()))?;
    println!("destroyed local deployment {}", dir.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deployment::BinaryMode;
    use crate::deployment::DeploymentState;

    #[test]
    fn destroy_needs_confirmation_then_deletes_the_deployment() {
        let root = tempfile::tempdir().expect("tempdir");
        let dir = root.path().join("deployment");
        std::fs::create_dir_all(dir.join("data")).expect("deployment dir");
        let deployment = LocalDeployment {
            dir: dir.clone(),
            state: DeploymentState {
                version: 1,
                deployment: "test".to_owned(),
                binary_mode: BinaryMode::BinDir,
                buck_mode: None,
                checkout: None,
                ports: Default::default(),
            },
        };
        let err = run(&deployment, Args { yes: false }).expect_err("not confirmed");
        assert!(err.to_string().contains("pass --yes"), "{err:#}");
        assert!(dir.exists(), "nothing is deleted without --yes");

        run(&deployment, Args { yes: true }).expect("destroy");
        assert!(!dir.exists(), "the deployment directory is gone");
    }
}
