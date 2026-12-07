/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! `binaries status|refresh`: what the deployment is running, and the manual
//! rebuild trigger for buck mode (rebuilds and regenerates binaries.txt).

use std::path::PathBuf;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use serde_json::json;

use crate::deployment::Binaries;
use crate::deployment::DeploymentLock;
use crate::deployment::LocalDeployment;
use crate::deployment::save_self_into_bin;
use crate::deployment::save_stripped;
use crate::deployment::write_binaries_file;
use crate::facebook::buck;

#[derive(clap::Subcommand)]
pub(crate) enum Commands {
    /// Show the binaries in use
    Status,
    /// Rebuild (buck mode) and regenerate binaries.txt
    Refresh(RefreshArgs),
    /// Copy the current binaries into the deployment's bin/, stripped
    Save,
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

/// The checkout to build from: the one the current directory is in, else
/// the one recorded in `monolode.json` by `init` or an earlier refresh.
fn checkout(deployment: &LocalDeployment) -> Result<PathBuf> {
    buck::find_fbsource_root().or_else(|err| {
        deployment.state.checkout.clone().ok_or_else(|| {
            err.context(
                "this local deployment has no recorded checkout; run `monolode binaries refresh` \
                 once from inside an fbsource checkout to record it",
            )
        })
    })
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
                    .map(|(n, p)| json!({"name": n.to_string(), "path": p, "exists": p.exists()}))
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
            let root = checkout(deployment);
            let result: Result<PathBuf> = match deployment.state.binary_mode {
                crate::deployment::BinaryMode::Buck => {
                    let root = root?;
                    let binaries = buck::buck_build_binaries(&root, &mode)?;
                    write_binaries_file(&deployment.dir, &binaries)?;
                    crate::deployment::link_self_into_bin(&deployment.dir)?;
                    println!("rebuilt binaries and regenerated binaries.txt");
                    Ok(root)
                }
                crate::deployment::BinaryMode::Save => {
                    let root = root?;
                    let binaries = buck::save_binaries(&root, &deployment.dir, &mode)?;
                    write_binaries_file(&deployment.dir, &binaries)?;
                    save_self_into_bin(&deployment.dir)?;
                    println!(
                        "rebuilt binaries, saved stripped copies and regenerated binaries.txt"
                    );
                    Ok(root)
                }
                crate::deployment::BinaryMode::Prod => {
                    let root = root?;
                    let tools = buck::buck_build_tools(&root, &mode)?;
                    let binaries =
                        crate::facebook::prod::prod_binaries(&deployment.dir, tools, true)?;
                    write_binaries_file(&deployment.dir, &binaries)?;
                    crate::deployment::link_self_into_bin(&deployment.dir)?;
                    println!("refetched production packages and regenerated binaries.txt");
                    Ok(root)
                }
                mode => bail!(
                    "binaries refresh does not apply to {} local deployments",
                    mode.as_str()
                ),
            };
            let root = result?;
            deployment.state.buck_mode = Some(mode);
            deployment.state.checkout = Some(root);
            deployment.save_state()?;
            Ok(())
        }
        Commands::Save => {
            let _lock = DeploymentLock::acquire(&deployment.dir)?;
            let current = deployment.binaries()?;
            let bin_dir = deployment.dir.join("bin");
            std::fs::create_dir_all(&bin_dir)
                .with_context(|| format!("creating {}", bin_dir.display()))?;
            let saved = current
                .iter()
                .map(|(binary, src)| {
                    let dest = bin_dir.join(binary.to_string());
                    save_stripped(src, &dest)?;
                    Ok((*binary, dest))
                })
                .collect::<Result<Binaries>>()?;
            save_self_into_bin(&deployment.dir)?;
            write_binaries_file(&deployment.dir, &saved)?;
            println!("saved stripped binaries into bin/ and regenerated binaries.txt");
            Ok(())
        }
    }
}
