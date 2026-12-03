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

/// The working copy `config edit` edits instead of the live file, and a
/// snapshot of the live file the edit started from.
fn edit_paths(path: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf) {
    (
        path.with_extension("tmpedit"),
        path.with_extension("tmpedit.base"),
    )
}

/// Start editing `path`: copy it to a working copy, or resume the copy an
/// earlier failed edit kept. Resuming is refused if the live file changed
/// since that edit began, so saving it cannot discard the newer change.
fn begin_edit(path: &std::path::Path) -> Result<std::path::PathBuf> {
    let (tmp, base) = edit_paths(path);
    if tmp.exists() {
        let live = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
        if std::fs::read(&base).ok().as_deref() != Some(live.as_slice()) {
            bail!(
                "{} changed since the edit kept at {} began; merge that edit by hand, or delete it to start afresh",
                path.display(),
                tmp.display()
            );
        }
        eprintln!("resuming kept edit at {}", tmp.display());
    } else {
        for copy in [&tmp, &base] {
            std::fs::copy(path, copy)
                .with_context(|| format!("copying {} for editing", path.display()))?;
        }
    }
    Ok(tmp)
}

/// Finish an edit of `path`. A failed edit keeps its working copy:
/// validation failures are typically a typo away from correct.
fn end_edit(path: &std::path::Path, failed: bool) {
    let (tmp, base) = edit_paths(path);
    if failed {
        eprintln!("edited copy kept at {}", tmp.display());
    } else {
        std::fs::remove_file(&tmp).ok();
        std::fs::remove_file(&base).ok();
    }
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
            let tmp = begin_edit(&path)?;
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
            end_edit(&path, result.is_err());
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

    #[test]
    fn kept_edit_resumes_only_while_the_live_file_is_unchanged() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("repo.json");
        std::fs::write(&path, "{\"a\": 1}").expect("write spec");
        let tmp = begin_edit(&path).expect("fresh edit");
        std::fs::write(&tmp, "{\"a\": 2}").expect("edit");
        end_edit(&path, true);

        assert_eq!(
            begin_edit(&path).expect("resume"),
            tmp,
            "an unchanged spec resumes"
        );
        std::fs::write(&path, "{\"a\": 3}").expect("newer change");
        assert!(
            begin_edit(&path).is_err(),
            "resuming would overwrite the newer change to the live spec"
        );
        end_edit(&path, false);
        assert!(!tmp.exists(), "a finished edit removes its working copy");
    }
}
