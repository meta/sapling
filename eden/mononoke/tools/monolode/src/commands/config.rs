/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! `config get|set|edit`: inspect and modify the Deployment and the
//! per-repo RepoSpecs. Every write is validated with metaconfig_parser
//! before it lands, and running servers pick changes up through the
//! config reconcile loop (see the M2a note in commands/init.rs), so no
//! restart is needed for RepoSpec edits.

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use serde_json::Value;

use crate::config;
use crate::deployment::DeploymentLock;
use crate::deployment::LocalDeployment;

#[derive(clap::Subcommand)]
pub(crate) enum Commands {
    /// Print the manifest, a RepoSpec, or one dotted-path value from it
    Get {
        /// Repo name; omit for the Deployment
        repo: Option<String>,
        /// Dotted path, e.g. repo_config.filestore.chunk_size
        #[arg(long)]
        key: Option<String>,
    },
    /// Set a dotted-path value in a repo's RepoSpec (value is JSON;
    /// bare words are taken as strings)
    Set {
        repo: String,
        key: String,
        value: String,
    },
    /// Open a repo's RepoSpec in $EDITOR; validated again on save
    Edit { repo: String },
}

fn dotted_get<'a>(mut value: &'a Value, key: &str) -> Result<&'a Value> {
    for part in key.split('.') {
        value = match value {
            Value::Object(map) => map
                .get(part)
                .ok_or_else(|| anyhow!("no key {part} (at {key})"))?,
            Value::Array(items) => {
                let idx: usize = part
                    .parse()
                    .with_context(|| format!("{part} is not an array index (at {key})"))?;
                items
                    .get(idx)
                    .ok_or_else(|| anyhow!("array index {idx} out of range (at {key})"))?
            }
            _ => bail!("cannot descend into a scalar at {part} (at {key})"),
        };
    }
    Ok(value)
}

fn dotted_set(value: &mut Value, key: &str, new_value: Value) -> Result<()> {
    let parts: Vec<&str> = key.split('.').collect();
    let mut cur = value;
    for part in &parts[..parts.len() - 1] {
        cur = match cur {
            Value::Object(map) => map
                .entry(part.to_string())
                .or_insert_with(|| Value::Object(Default::default())),
            Value::Array(items) => {
                let idx: usize = part
                    .parse()
                    .with_context(|| format!("{part} is not an array index (at {key})"))?;
                items
                    .get_mut(idx)
                    .ok_or_else(|| anyhow!("array index {idx} out of range (at {key})"))?
            }
            _ => bail!("cannot descend into a scalar at {part} (at {key})"),
        };
    }
    let last = parts[parts.len() - 1];
    match cur {
        Value::Object(map) => {
            map.insert(last.to_owned(), new_value);
            Ok(())
        }
        Value::Array(items) => {
            let idx: usize = last
                .parse()
                .with_context(|| format!("{last} is not an array index (at {key})"))?;
            let slot = items
                .get_mut(idx)
                .ok_or_else(|| anyhow!("array index {idx} out of range (at {key})"))?;
            *slot = new_value;
            Ok(())
        }
        _ => bail!("cannot set a key on a scalar (at {key})"),
    }
}

fn all_specs(deployment: &LocalDeployment, manifest: &Value) -> Result<Vec<Value>> {
    config::repo_names(manifest)
        .iter()
        .map(|name| config::read_json(&config::repo_spec_path(&deployment.config_dir(), name)))
        .collect()
}

pub(crate) fn run(deployment: &LocalDeployment, command: Commands) -> Result<()> {
    match command {
        Commands::Get { repo, key } => {
            let doc = match &repo {
                Some(repo) => {
                    config::read_json(&config::repo_spec_path(&deployment.config_dir(), repo))?
                }
                None => config::read_json(&deployment.deployment_path())?,
            };
            match key {
                Some(key) => println!("{}", dotted_get(&doc, &key)?),
                None => println!("{}", serde_json::to_string_pretty(&doc)?),
            }
            Ok(())
        }
        Commands::Set { repo, key, value } => {
            let _lock = DeploymentLock::acquire(&deployment.dir)?;
            let manifest = config::read_json(&deployment.deployment_path())?;
            if !config::repo_names(&manifest).contains(&repo) {
                bail!("repo {repo} does not exist in this local deployment");
            }
            let path = config::repo_spec_path(&deployment.config_dir(), &repo);
            let mut spec = config::read_json(&path)?;
            let parsed: Value =
                serde_json::from_str(&value).unwrap_or_else(|_| Value::String(value.clone()));
            dotted_set(&mut spec, &key, parsed)?;
            // Validate the whole local deployment config, not just the edited spec.
            let mut specs = all_specs(deployment, &manifest)?;
            for s in &mut specs {
                if s["repo_name"].as_str() == Some(repo.as_str()) {
                    *s = spec.clone();
                }
            }
            config::validate(&manifest, &specs)?;
            config::write_json_atomic(&path, &spec)?;
            println!(
                "set {key} in RepoSpec for {repo}; running servers pick this up via config reconcile, no restart needed"
            );
            Ok(())
        }
        Commands::Edit { repo } => {
            let _lock = DeploymentLock::acquire(&deployment.dir)?;
            let manifest = config::read_json(&deployment.deployment_path())?;
            if !config::repo_names(&manifest).contains(&repo) {
                bail!("repo {repo} does not exist in this local deployment");
            }
            let path = config::repo_spec_path(&deployment.config_dir(), &repo);
            let editor = std::env::var("EDITOR").unwrap_or_else(|_| "vi".to_owned());
            // Edit a copy and only replace the live RepoSpec once the
            // result validates, so a bad edit cannot leave an invalid
            // spec where reconcile and the next start will read it.
            // $EDITOR goes through sh: values like `code --wait` name a
            // program plus arguments, not a single program.
            let tmp = path.with_extension("tmpedit");
            std::fs::copy(&path, &tmp)
                .with_context(|| format!("copying {} for editing", path.display()))?;
            let status = std::process::Command::new("sh")
                .args(["-c", &format!("{editor} \"$@\""), "sh"])
                .arg(&tmp)
                .status()
                .with_context(|| format!("running editor {editor}"));
            let result = (|| -> Result<()> {
                let status = status?;
                if !status.success() {
                    bail!("editor exited with {status}; RepoSpec unchanged");
                }
                let spec = config::read_json(&tmp)?;
                let mut specs = all_specs(deployment, &manifest)?;
                for s in &mut specs {
                    if s["repo_name"].as_str() == Some(repo.as_str()) {
                        *s = spec.clone();
                    }
                }
                config::validate(&manifest, &specs)
                    .context("edited RepoSpec does not validate; RepoSpec unchanged")?;
                config::write_json_atomic(&path, &spec)?;
                println!("RepoSpec for {repo} updated and validated");
                Ok(())
            })();
            if result.is_err() {
                // Keep the edited copy: validation failures are
                // typically a typo away from correct, and making the
                // user redo the edit from scratch helps no one.
                eprintln!("edited copy kept at {}", tmp.display());
            } else {
                std::fs::remove_file(&tmp).ok();
            }
            result
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dotted_paths() {
        let mut doc = serde_json::json!({"a": {"b": [1, 2, {"c": true}]}});
        assert_eq!(dotted_get(&doc, "a.b.2.c").unwrap(), &Value::Bool(true));
        dotted_set(&mut doc, "a.b.0", Value::from(9)).unwrap();
        assert_eq!(dotted_get(&doc, "a.b.0").unwrap(), &Value::from(9));
        dotted_set(&mut doc, "a.new.deep", Value::from("x")).unwrap();
        assert_eq!(
            dotted_get(&doc, "a.new.deep").unwrap(),
            &Value::String("x".into())
        );
        assert!(dotted_get(&doc, "a.missing").is_err());
    }
}
