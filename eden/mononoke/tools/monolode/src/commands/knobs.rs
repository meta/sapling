/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! `knobs get|set|list`: edit the deployment's local JustKnobs file. Servers
//! read it at startup, so knob changes take effect on the next start or
//! restart (unlike RepoSpec edits, which reconcile live).

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use serde_json::Map;
use serde_json::Value;

use crate::config;
use crate::deployment::DeploymentLock;
use crate::deployment::LocalDeployment;

const SECTIONS: [&str; 3] = ["bools", "ints", "strings"];

#[derive(clap::Subcommand)]
pub(crate) enum Commands {
    /// List every knob set in the deployment's just_knobs.json
    List,
    /// Print one knob's value
    Get { name: String },
    /// Set a knob; the section is inferred from the value (true/false,
    /// integer, else string) or from where the knob already lives
    Set {
        name: String,
        value: String,
        /// Wait until running services have applied the change
        #[arg(long)]
        wait: bool,
    },
}

fn knobs_path(deployment: &LocalDeployment) -> std::path::PathBuf {
    deployment.configerator().join("just_knobs.json")
}

fn section_of(knobs: &Value, name: &str) -> Option<&'static str> {
    SECTIONS
        .iter()
        .find(|s| knobs[*s].as_object().is_some_and(|m| m.contains_key(name)))
        .copied()
}

/// The section's knobs, creating the section if it is missing. A section
/// that is present but not an object is an error, not overwritten.
fn section_mut<'a>(knobs: &'a mut Value, section: &str) -> Result<&'a mut Map<String, Value>> {
    if knobs[section].is_null() {
        knobs[section] = Value::Object(Map::new());
    }
    knobs[section]
        .as_object_mut()
        .ok_or_else(|| anyhow!("{section} in just_knobs.json is not an object"))
}

pub(crate) fn run(deployment: &LocalDeployment, command: Commands) -> Result<()> {
    let path = knobs_path(deployment);
    match command {
        Commands::List => {
            let knobs = config::read_json(&path)?;
            for section in SECTIONS {
                if let Some(map) = knobs[section].as_object() {
                    for (name, value) in map {
                        println!("{name} = {value}");
                    }
                }
            }
            Ok(())
        }
        Commands::Get { name } => {
            let knobs = config::read_json(&path)?;
            let section = section_of(&knobs, &name)
                .ok_or_else(|| anyhow!("knob {name} is not set in {}", path.display()))?;
            println!("{}", knobs[section][&name]);
            Ok(())
        }
        Commands::Set { name, value, wait } => {
            // Held through `--wait` too, so no other command changes the
            // knobs or restarts a service before the services report
            // applying this change.
            let _lock = DeploymentLock::acquire(&deployment.dir)?;
            let mut knobs = config::read_json(&path)?;
            let parsed_bool = value.parse::<bool>();
            let parsed_int = value.parse::<i64>();
            let section = section_of(&knobs, &name).unwrap_or(if parsed_bool.is_ok() {
                "bools"
            } else if parsed_int.is_ok() {
                "ints"
            } else {
                "strings"
            });
            let parsed = match section {
                "bools" => Value::Bool(
                    parsed_bool.with_context(|| format!("{value} is not a bool for {name}"))?,
                ),
                "ints" => Value::Number(
                    parsed_int
                        .with_context(|| format!("{value} is not an int for {name}"))?
                        .into(),
                ),
                _ => Value::String(value.clone()),
            };
            section_mut(&mut knobs, section)?.insert(name.clone(), parsed);
            config::write_json_atomic(&path, &knobs)?;
            println!("set {name} ({section})");
            if wait {
                let reloaded = crate::reload::reload_running(
                    deployment,
                    &["knobs".to_owned()],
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
    fn section_mut_creates_missing_sections() {
        let mut knobs = json!({"ints": {"a": 1}, "strings": null});
        section_mut(&mut knobs, "bools")
            .expect("a missing section should be created")
            .insert("b".to_owned(), Value::Bool(true));
        section_mut(&mut knobs, "strings").expect("a null section should be created");
        assert_eq!(
            knobs,
            json!({"ints": {"a": 1}, "bools": {"b": true}, "strings": {}}),
            "existing sections are kept and missing ones added"
        );
    }

    #[test]
    fn section_mut_refuses_non_object_sections() {
        let mut knobs = json!({"bools": ["x"]});
        assert!(
            section_mut(&mut knobs, "bools").is_err(),
            "a non-object section is an error"
        );
        assert_eq!(knobs, json!({"bools": ["x"]}), "and is left unchanged");
    }
}
