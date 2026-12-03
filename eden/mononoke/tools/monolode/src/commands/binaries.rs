/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! `binaries status|refresh`: what the deployment is running, and the manual
//! rebuild trigger for buck mode (rebuilds and regenerates binaries.txt).

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use serde_json::json;

use crate::deployment::Binaries;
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

/// Copy `src` to `dest` with debug info stripped, via a temp sibling
/// and rename so a failed objcopy cannot leave a partial binary behind.
fn save_stripped(src: &std::path::Path, dest: &std::path::Path) -> Result<()> {
    if src == dest {
        return Ok(());
    }
    let bin_dir = dest
        .parent()
        .expect("binary destinations live in the deployment's bin/");
    let name = dest
        .file_name()
        .expect("binary destinations have a file name")
        .to_string_lossy();
    let tmp = bin_dir.join(format!(".{name}.tmp"));
    let status = std::process::Command::new("objcopy")
        .args(["--strip-debug"])
        .arg(src)
        .arg(&tmp)
        .status()
        .context("running objcopy (is binutils installed?)")?;
    if !status.success() {
        std::fs::remove_file(&tmp).ok();
        bail!("objcopy --strip-debug failed for {}", src.display());
    }
    std::fs::rename(&tmp, dest).with_context(|| format!("renaming into {}", dest.display()))?;
    Ok(())
}

/// Whether `dest` is already a saved copy of the running `exe`. The
/// `bin/monolode` symlink buck mode leaves also resolves to `exe`, so only
/// a regular file counts.
fn is_saved_copy(exe: &std::path::Path, dest: &std::path::Path) -> bool {
    !dest.is_symlink()
        && matches!(
            (exe.canonicalize(), dest.canonicalize()),
            (Ok(exe), Ok(dest)) if exe == dest
        )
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
            let result = match deployment.state.binary_mode {
                crate::deployment::BinaryMode::Buck => {
                    let root = buck::find_fbsource_root()?;
                    let binaries = buck::buck_build_binaries(&root, &mode)?;
                    write_binaries_file(&deployment.dir, &binaries)?;
                    crate::deployment::link_self_into_bin(&deployment.dir)?;
                    println!("rebuilt binaries and regenerated binaries.txt");
                    Ok(())
                }
                crate::deployment::BinaryMode::Save => {
                    let root = buck::find_fbsource_root()?;
                    let binaries = buck::save_binaries(&root, &deployment.dir, &mode)?;
                    write_binaries_file(&deployment.dir, &binaries)?;
                    println!(
                        "rebuilt binaries, saved stripped copies and regenerated binaries.txt"
                    );
                    Ok(())
                }
                crate::deployment::BinaryMode::Prod => {
                    let root = buck::find_fbsource_root()?;
                    let tools = buck::buck_build_tools(&root, &mode)?;
                    let binaries =
                        crate::facebook::prod::prod_binaries(&deployment.dir, tools, true)?;
                    write_binaries_file(&deployment.dir, &binaries)?;
                    println!("refetched production packages and regenerated binaries.txt");
                    Ok(())
                }
                mode => bail!(
                    "binaries refresh does not apply to {} local deployments",
                    mode.as_str()
                ),
            };
            if result.is_ok() {
                deployment.state.buck_mode = Some(mode);
                deployment.save_state()?;
            }
            result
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
            // Save monolode itself too, replacing the bin/monolode
            // symlink buck mode leaves, so the saved deployment stays
            // drivable after the buck-out it was built in is gone.
            let dest = bin_dir.join("monolode");
            let exe = std::env::current_exe().context("locating the running monolode")?;
            if !is_saved_copy(&exe, &dest) {
                save_stripped(&exe, &dest)?;
            }
            write_binaries_file(&deployment.dir, &saved)?;
            println!("saved stripped binaries into bin/ and regenerated binaries.txt");
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_regular_file_is_a_saved_copy() {
        let dir = tempfile::tempdir().expect("tempdir");
        let exe = dir.path().join("monolode");
        std::fs::write(&exe, b"binary").expect("write exe");
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&exe, &link).expect("symlink");

        assert!(
            !is_saved_copy(&exe, &link),
            "a symlink to the running binary must be replaced"
        );
        assert!(
            is_saved_copy(&exe, &exe),
            "the running binary as a regular file is already saved"
        );
        assert!(
            !is_saved_copy(&exe, &dir.path().join("missing")),
            "a missing destination is not saved"
        );
    }
}
