/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! `acls get|set`: read and edit the deployment's ACL file (`acls.json`),
//! which every service and tool reads through `--acl-file`. Running
//! services apply edits on `debug reload acls`, which `set --wait` runs.

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use permission_checker::Acls;
use serde_json::Value;

use crate::config;
use crate::deployment::DeploymentLock;
use crate::deployment::LocalDeployment;
use crate::json_path::dotted_get;
use crate::json_path::dotted_set;
use crate::json_path::split_pair;

#[derive(clap::Subcommand)]
pub(crate) enum Commands {
    /// Print the ACL file, or the value at each dotted path as one line
    /// of JSON
    Get { paths: Vec<String> },
    /// Set values (path=value) in the ACL file; values are JSON, bare
    /// words are strings
    Set {
        #[arg(required = true)]
        pairs: Vec<String>,
        /// Wait until running services have applied the change
        #[arg(long)]
        wait: bool,
    },
}

fn acls_path(deployment: &LocalDeployment) -> std::path::PathBuf {
    deployment.dir.join("acls.json")
}

/// Apply `path=value` pairs to the ACL document, checking that the result
/// is still an ACL file the provider can read. The document changes only if
/// every pair applies.
fn apply(doc: &mut Value, pairs: &[String]) -> Result<Vec<String>> {
    let mut next = doc.clone();
    let applied = pairs
        .iter()
        .map(|pair| {
            let (path, raw) =
                split_pair(pair).ok_or_else(|| anyhow!("expected path=value, got {pair}"))?;
            let value = serde_json::from_str(raw).unwrap_or_else(|_| Value::String(raw.to_owned()));
            dotted_set(&mut next, path, value)?;
            serde_json::from_value::<Acls>(next.clone())
                .with_context(|| format!("invalid value for {path}: {raw}"))?;
            Ok(path.to_owned())
        })
        .collect::<Result<Vec<_>>>()?;
    *doc = next;
    Ok(applied)
}

pub(crate) fn run(deployment: &LocalDeployment, command: Commands) -> Result<()> {
    let path = acls_path(deployment);
    match command {
        Commands::Get { paths } => {
            let doc = config::read_json(&path)?;
            if paths.is_empty() {
                println!("{}", serde_json::to_string_pretty(&doc)?);
            }
            for p in &paths {
                println!("{}", serde_json::to_string(dotted_get(&doc, p)?)?);
            }
            Ok(())
        }
        Commands::Set { pairs, wait } => {
            // Held through `--wait` too, as `config set` and `knobs set` do.
            let _lock = DeploymentLock::acquire(&deployment.dir)?;
            let mut doc = config::read_json(&path)?;
            let applied = apply(&mut doc, &pairs)?;
            config::write_json_atomic(&path, &doc)?;
            for p in applied {
                println!("set {p} in acls.json");
            }
            if wait {
                let reloaded = crate::reload::reload_running(
                    deployment,
                    &["acls".to_owned()],
                    std::time::Duration::from_secs(60),
                )?;
                for line in crate::reload::summary(&reloaded) {
                    println!("{line}");
                }
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn set_adds_a_group_and_refuses_what_the_provider_cannot_read() {
        let mut doc = json!({"repos": {"default": {"actions": {"read": ["USER:a"]}}}});
        apply(
            &mut doc,
            &[r#"groups.SCM_PERF_ANALYSIS=["USER:a", "USER:b"]"#.to_owned()],
        )
        .expect("a group of identities is valid");
        assert_eq!(
            doc["groups"]["SCM_PERF_ANALYSIS"],
            json!(["USER:a", "USER:b"])
        );

        let before = doc.clone();
        assert!(
            apply(
                &mut doc,
                &[
                    r#"groups.NEW=["USER:c"]"#.to_owned(),
                    "groups.OTHER=not-a-list".to_owned(),
                ],
            )
            .is_err(),
            "a group must be a list of identities"
        );
        assert_eq!(
            doc, before,
            "a failed set leaves the document as it was, including the pairs before the bad one"
        );

        apply(&mut doc, &[r#"groups["a=b"]=["USER:a"]"#.to_owned()])
            .expect("a quoted key may hold `=`");
        assert_eq!(doc["groups"]["a=b"], json!(["USER:a"]));
    }
}
