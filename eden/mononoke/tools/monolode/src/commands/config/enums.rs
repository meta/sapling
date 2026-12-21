/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Where enums sit in config documents, so `config` prints their names
//! and accepts names when setting. Thrift writes enums as numbers; the
//! names come from the generated enum types.

use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use fbthrift::ThriftEnum;
use repos::MononokeService;
use repos::RawCommitIdentityScheme;
use repos::RawDerivedDataState;
use repos::RawP4ReadFrom;
use repos::RawShardedService;
use repos::RawWalkerJobType;
use repos::ShardingRegions;
use repos::TShirtSize;
use serde_json::Value;

/// Whether the enum is the value at a slot's path or the map key that
/// ends it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Position {
    Value,
    Key,
}

/// An enum-typed place in a config document. A `*` in `pattern` matches
/// any one path segment: a map key or a list index.
struct Slot {
    pattern: Vec<String>,
    position: Position,
    variants: Vec<(i32, &'static str)>,
}

impl Slot {
    fn new<E: ThriftEnum + 'static>(pattern: &str, position: Position) -> Self {
        Self {
            pattern: pattern.split('.').map(str::to_owned).collect(),
            position,
            variants: E::enumerate()
                .iter()
                .map(|(value, name)| (value.inner_value(), *name))
                .collect(),
        }
    }

    fn matches(&self, path: &[String]) -> bool {
        self.pattern.len() == path.len()
            && self
                .pattern
                .iter()
                .zip(path)
                .all(|(want, got)| want == "*" || want == got)
    }

    fn name(&self, number: i64) -> Option<&'static str> {
        self.variants
            .iter()
            .find(|(value, _)| i64::from(*value) == number)
            .map(|(_, name)| *name)
    }

    fn number(&self, name: &str) -> Option<i32> {
        self.variants
            .iter()
            .find(|(_, n)| *n == name)
            .map(|(value, _)| *value)
    }

    fn names(&self) -> String {
        self.variants
            .iter()
            .map(|(_, name)| *name)
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// Enum places inside a RawRepoConfig, relative to it.
fn repo_config_slots(prefix: &str) -> Vec<Slot> {
    vec![
        Slot::new::<RawDerivedDataState>(
            &format!("{prefix}.derived_data_config.types.*.regenerations.*.state"),
            Position::Value,
        ),
        Slot::new::<RawWalkerJobType>(&format!("{prefix}.walker_config.params.*"), Position::Key),
        Slot::new::<RawShardedService>(
            &format!("{prefix}.deep_sharding_config.status.*"),
            Position::Key,
        ),
        Slot::new::<RawShardedService>(
            &format!("{prefix}.lazy_loading_config.sharded.*"),
            Position::Key,
        ),
    ]
}

/// The enum places of one kind of config document.
pub(super) struct EnumSlots(Vec<Slot>);

impl EnumSlots {
    /// A RepoSpec, its repo config and tier overrides.
    pub(super) fn repo_spec() -> Self {
        let mut slots = vec![
            Slot::new::<RawCommitIdentityScheme>("default_commit_identity_scheme", Position::Value),
            Slot::new::<TShirtSize>("t_shirt_size", Position::Value),
            Slot::new::<ShardingRegions>("sharding_regions", Position::Value),
        ];
        slots.extend(repo_config_slots("repo_config"));
        slots.extend(repo_config_slots("tier_overrides.*"));
        Self(slots)
    }

    /// A Deployment, its services and presets.
    pub(super) fn deployment() -> Self {
        let mut slots = vec![
            Slot::new::<MononokeService>("services.*", Position::Key),
            Slot::new::<MononokeService>("loading_profiles.*.services.*", Position::Value),
            Slot::new::<MononokeService>("loading_profiles.*.deep_sharded.*", Position::Value),
            Slot::new::<MononokeService>("loading_profiles.*.lazy_loading.*", Position::Value),
            Slot::new::<RawP4ReadFrom>("p4_servers.*.mirror.read_from", Position::Value),
        ];
        slots.extend(repo_config_slots("presets.*"));
        Self(slots)
    }

    fn slot(&self, path: &[String], position: Position) -> Option<&Slot> {
        self.0
            .iter()
            .find(|slot| slot.position == position && slot.matches(path))
    }

    /// The name to print for `value` at `path`, if an enum sits there.
    pub(super) fn value_name(&self, path: &[String], value: &Value) -> Option<&'static str> {
        self.slot(path, Position::Value)?.name(value.as_i64()?)
    }

    /// The name to print for the map key ending `path`, if it is an enum.
    pub(super) fn key_name(&self, path: &[String]) -> Option<&'static str> {
        let number = path.last()?.parse().ok()?;
        self.slot(path, Position::Key)?.name(number)
    }

    /// `parts` (a dotted key) with enum map keys given by name replaced
    /// by their numbers, the form the document stores. An enum map key
    /// that is neither a known name nor a number is an error.
    pub(super) fn numeric_key(&self, parts: &[String]) -> Result<Vec<String>> {
        (1..=parts.len())
            .map(|n| {
                let segment = &parts[n - 1];
                let Some(slot) = self.slot(&parts[..n], Position::Key) else {
                    return Ok(segment.clone());
                };
                if segment.parse::<i32>().is_ok() {
                    return Ok(segment.clone());
                }
                slot.number(segment)
                    .map(|number| number.to_string())
                    .ok_or_else(|| {
                        anyhow!(
                            "{segment} is not a key of {}: expected one of {}",
                            crate::json_path::path_text(&parts[..n - 1]),
                            slot.names()
                        )
                    })
            })
            .collect()
    }

    /// Replace enum names in `value`, about to be set at `path`, with
    /// their numbers: enum values, and the keys of enum-keyed maps.
    pub(super) fn names_to_numbers(&self, path: &mut Vec<String>, value: &mut Value) -> Result<()> {
        match value {
            Value::String(name) => {
                if let Some(slot) = self.slot(path, Position::Value) {
                    let Some(number) = slot.number(name) else {
                        bail!(
                            "{name} is not a value of {}: expected one of {}",
                            crate::json_path::path_text(path),
                            slot.names()
                        );
                    };
                    *value = Value::from(number);
                }
            }
            Value::Object(map) => {
                let entries = std::mem::take(map);
                for (key, mut child) in entries {
                    path.push(key);
                    let key = self.numeric_key(path)?.pop().expect("path is not empty");
                    self.names_to_numbers(path, &mut child)?;
                    path.pop();
                    map.insert(key, child);
                }
            }
            Value::Array(items) => {
                for (idx, item) in items.iter_mut().enumerate() {
                    path.push(idx.to_string());
                    self.names_to_numbers(path, item)?;
                    path.pop();
                }
            }
            _ => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn parts(key: &str) -> Vec<String> {
        key.split('.').map(str::to_owned).collect()
    }

    #[test]
    fn names_values_and_keys() {
        let deployment = EnumSlots::deployment();
        assert_eq!(
            deployment.value_name(&parts("loading_profiles.local.services.0"), &json!(3)),
            Some("SCS_SERVER")
        );
        assert_eq!(
            deployment.key_name(&parts("services.1")),
            Some("COMMAND"),
            "map keys of an enum-keyed map are named"
        );
        assert_eq!(
            deployment.value_name(&parts("services.1.legacy_tier"), &json!(3)),
            None,
            "a value elsewhere is left alone"
        );
        let spec = EnumSlots::repo_spec();
        assert_eq!(
            spec.value_name(&parts("default_commit_identity_scheme"), &json!(2)),
            Some("HG")
        );
        assert!(
            spec.value_name(
                &parts("repo_config.derived_data_config.types.unodes.regenerations.r2.state"),
                &json!(0)
            )
            .is_some(),
            "enums inside repo_config are named too"
        );
        assert_eq!(
            spec.value_name(&parts("default_commit_identity_scheme"), &json!(999)),
            None,
            "an unknown number keeps its numeric rendering"
        );
    }

    #[test]
    fn names_are_accepted_when_setting() {
        let deployment = EnumSlots::deployment();
        assert_eq!(
            deployment
                .numeric_key(&parts("services.SCS_SERVER.legacy_tier"))
                .expect("a known key name"),
            parts("services.3.legacy_tier")
        );
        assert_eq!(
            deployment
                .numeric_key(&parts("services.3.legacy_tier"))
                .expect("a stored number"),
            parts("services.3.legacy_tier")
        );
        let err = deployment
            .numeric_key(&parts("services.SCS_SERVR.legacy_tier"))
            .expect_err("an unknown key name");
        assert!(
            err.to_string()
                .starts_with("SCS_SERVR is not a key of services: expected one of"),
            "{err}"
        );
        let mut value = json!(["COMMAND", "SCS_SERVER"]);
        deployment
            .names_to_numbers(&mut parts("loading_profiles.local.services"), &mut value)
            .expect("known names");
        assert_eq!(value, json!([1, 3]));

        let mut value = json!({"SCS_SERVER": {"legacy_tier": "local"}});
        deployment
            .names_to_numbers(&mut parts("services"), &mut value)
            .expect("known key names");
        assert_eq!(value, json!({"3": {"legacy_tier": "local"}}));

        let spec = EnumSlots::repo_spec();
        let mut value = json!("GIT");
        spec.names_to_numbers(&mut parts("default_commit_identity_scheme"), &mut value)
            .expect("known name");
        assert_eq!(value, json!(3));
        let err = spec
            .names_to_numbers(
                &mut parts("default_commit_identity_scheme"),
                &mut json!("SVN"),
            )
            .expect_err("unknown name");
        assert!(err.to_string().contains("expected one of"), "{err}");
    }
}
