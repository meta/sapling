/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! `binaries status|refresh`: what the deployment is running, and the manual
//! rebuild trigger for buck mode (rebuilds and regenerates binaries.txt).

use anyhow::Result;
use anyhow::bail;
use serde_json::json;

use crate::deployment::DeploymentLock;
use crate::deployment::LocalDeployment;
use crate::deployment::write_binaries_file;
use crate::facebook::buck;

#[derive(clap::Subcommand)]
pub(crate) enum Commands {
    /// Show the binaries in use
    Status,
    /// Rebuild (buck mode) and regenerate binaries.txt
    Refresh(RefreshArgs),
}

#[derive(clap::Args)]
pub(crate) struct RefreshArgs {
    /// Build with the open-source Rust mode (@fbcode//mode/dev-rust-oss)
    #[arg(long, group = "buck_mode")]
    pub(crate) oss: bool,
    /// Build with the dev mode (@fbcode//mode/dev)
    #[arg(long, group = "buck_mode")]
    pub(crate) dev: bool,
    /// Build with this Buck mode (name under @fbcode//mode/, or a full @mode)
    #[arg(long, group = "buck_mode")]
    pub(crate) mode: Option<String>,
}

pub(crate) fn run(
    deployment: &mut LocalDeployment,
    command: Commands,
    json_output: bool,
) -> Result<()> {
    match command {
        Commands::Status => {
            let binaries = deployment.binaries()?;
            if json_output {
                let rows: Vec<_> = binaries
                    .iter()
                    .map(|(n, p)| json!({"name": n, "path": p, "exists": p.exists()}))
                    .collect();
                println!("{}", serde_json::to_string_pretty(&rows)?);
            } else {
                for (name, path) in binaries {
                    println!(
                        "{name}={} ({})",
                        path.display(),
                        if path.exists() { "present" } else { "MISSING" }
                    );
                }
            }
            Ok(())
        }
        Commands::Refresh(args) => {
            let _lock = DeploymentLock::acquire(&deployment.dir)?;
            if deployment.state.binary_mode != "buck" {
                bail!("binaries refresh only applies to --buck lodes");
            }
            // No mode flag: reuse the mode recorded at init.
            let mode = if args.oss || args.dev || args.mode.is_some() {
                buck::buck_mode(args.oss, args.dev, args.mode.as_deref())
            } else {
                deployment
                    .state
                    .buck_mode
                    .clone()
                    .unwrap_or_else(|| buck::buck_mode(false, false, None))
            };
            let root = buck::find_fbsource_root()?;
            let binaries = buck::buck_build_binaries(&root, &mode)?;
            write_binaries_file(&deployment.dir, &binaries)?;
            deployment.state.buck_mode = Some(mode);
            deployment.save_state()?;
            println!("rebuilt binaries and regenerated binaries.txt");
            Ok(())
        }
    }
}
