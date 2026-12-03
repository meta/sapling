/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use serde_json::json;

use crate::config;
use crate::deployment::DeploymentLock;
use crate::deployment::LocalDeployment;

#[derive(clap::Args)]
pub(crate) struct Args {
    pub(crate) name: String,
    /// Mercurial personality
    #[arg(long, group = "personality")]
    pub(crate) hg: bool,
    /// Git personality
    #[arg(long, group = "personality")]
    pub(crate) git: bool,
    /// Repo id (default: next free id in the local deployment)
    #[arg(long)]
    pub(crate) id: Option<i32>,
}

pub(crate) fn run(deployment: &LocalDeployment, Args { name, hg, git, id }: &Args) -> Result<()> {
    let name = name.as_str();
    let id = *id;
    if !*hg && !*git {
        bail!("one of --hg or --git is required");
    }
    let _lock = DeploymentLock::acquire(&deployment.dir)?;
    let mut manifest = config::read_json(&deployment.deployment_path())?;
    if config::repo_names(&manifest).iter().any(|n| n == name) {
        bail!("repo {name} already exists in this local deployment");
    }
    let repo_id = config::allocate_repo_id(&manifest, id)?;
    let spec = if *git {
        config::git_repo_spec(name, repo_id)
    } else {
        config::hg_repo_spec(name, repo_id)
    };
    config::validate(&manifest, std::slice::from_ref(&spec))?;
    config::write_json_atomic(
        &config::repo_spec_path(&deployment.config_dir(), name),
        &spec,
    )?;
    manifest["repos"]
        .as_array_mut()
        .ok_or_else(|| anyhow!("manifest repos is not an array"))?
        .push(json!({
            "repo_name": name,
            "repo_id": repo_id,
            "spec_path": config::spec_path(name),
            "is_deep_sharded": false,
            "service_groups": ["local"],
            "enabled": true
        }));
    config::validate(&manifest, &[])?;
    config::write_json_atomic(&deployment.deployment_path(), &manifest)?;
    println!("created repo {name} (id {repo_id})");
    Ok(())
}
#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::Path;

    use strum::VariantArray;

    use super::*;
    use crate::commands::init;
    use crate::deployment::Binary;
    use crate::deployment::DeploymentState;

    #[test]
    fn init_and_create_repo_in_temp_deployment() {
        let dir = tempfile::tempdir().expect("tempdir");
        let lode_dir = dir.path().join("deployment");
        let certs = dir.path().join("certs");
        std::fs::create_dir_all(&certs).expect("certs dir");
        for name in [
            "root-ca.crt",
            "localhost.crt",
            "localhost.key",
            "server.pem.seeds",
        ] {
            std::fs::write(certs.join(name), "x").expect("cert");
        }
        let knobs = dir.path().join("just_knobs.json");
        std::fs::write(&knobs, "{}").expect("knobs");
        let bin_dir = dir.path().join("bins");
        std::fs::create_dir_all(&bin_dir).expect("bins");
        for binary in Binary::VARIANTS {
            std::fs::write(bin_dir.join(binary.to_string()), "x").expect("bin");
        }
        init::run(init::Args {
            path: lode_dir.clone(),
            buck: false,
            save: false,
            prod: false,
            bin_dir: Some(bin_dir),
            binaries_file: None,
            deployment: Some("test".to_owned()),
            certs_dir: Some(certs),
            just_knobs: Some(knobs),
            oss: false,
            dev: false,
            mode: None,
        })
        .expect("init");
        let deployment = LocalDeployment {
            dir: lode_dir,
            state: DeploymentState {
                version: 1,
                deployment: "test".to_owned(),
                binary_mode: crate::deployment::BinaryMode::BinDir,
                buck_mode: None,
                ports: BTreeMap::new(),
            },
        };
        let args = Args {
            name: "repo".to_owned(),
            hg: true,
            git: false,
            id: None,
        };
        run(&deployment, &args).expect("create repo");
        let manifest = config::read_json(&deployment.deployment_path()).expect("deployment");
        assert_eq!(config::repo_names(&manifest), vec!["repo".to_owned()]);
        let spec = config::read_json(&config::repo_spec_path(&deployment.config_dir(), "repo"))
            .expect("spec");
        config::validate(&manifest, &[spec]).expect("created config validates");
        assert!(run(&deployment, &args).is_err());
        let _ = Path::new("");
    }
}
