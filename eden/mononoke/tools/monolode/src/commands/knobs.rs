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
    Set { name: String, value: String },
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
        Commands::Set { name, value } => {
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
            knobs[section]
                .as_object_mut()
                .ok_or_else(|| anyhow!("just_knobs.json has no {section} object"))?
                .insert(name.clone(), parsed);
            config::write_json_atomic(&path, &knobs)?;
            println!("set {name} ({section}); takes effect on the next service start");
            Ok(())
        }
    }
}
