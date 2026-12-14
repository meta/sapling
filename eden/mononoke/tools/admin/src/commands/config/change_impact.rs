/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! `mononoke_admin config change-impact`: the repos whose resolved config a
//! config change would change, such as an edit to a preset.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use anyhow::Result;
use cached_config::ConfigStore;
use clap::Parser;
use config_args::local_config_store;
use metaconfig_parser::ConfigRoot;
use metaconfig_parser::DeploymentLocation;
use metaconfig_parser::Presets;
use metaconfig_parser::ResolvedRepoConfig;
use metaconfig_parser::ServiceView;
use metaconfig_parser::configerator_repo_spec_handle;
use metaconfig_parser::deployment_config_handle;
use metaconfig_parser::layering::ConfigPath;
use metaconfig_parser::layering::ConfigSource;
use metaconfig_parser::layering::Layered;
use metaconfig_parser::layering::union_paths;
use metaconfig_parser::resolve_repo_spec_with_provenance;
use metaconfig_parser::service_view;
use mononoke_app::MononokeApp;
use repos::MononokeService;
use repos::RawDerivedDataRegeneration;
use repos::RawDerivedDataState;
use repos::RawRepoConfig;
use repos::RawStorageConfig;
use repos::RepoSpec;
use repos::TierRepoEntry;
use serde_json::Value;

use super::Leaf;
use super::leaves;
use super::strip_nulls;

/// How often the candidate's store would poll for changes; it is read once.
const POLL_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Parser)]
pub struct ChangeImpactArgs {
    /// Compare the loaded config with the same deployment in this candidate:
    /// a configerator checkout, or JSON files laid out by config path, as for
    /// `--local-configerator-path`
    #[clap(long, value_name = "PATH", conflicts_with = "candidate_config")]
    candidate_local_configerator_path: Option<PathBuf>,

    /// Compare the loaded config with the same deployment in this candidate:
    /// a directory laid out as for `--config`
    #[clap(long, value_name = "DIR")]
    candidate_config: Option<PathBuf>,

    /// Instead of comparing with a candidate, list the repos of the loaded
    /// config that take `--field` from this preset, so that changing the field
    /// in the preset would change them.
    #[clap(
        long,
        requires = "field",
        conflicts_with_all = ["candidate_local_configerator_path", "candidate_config"]
    )]
    preset: Option<String>,

    /// The repo config field that `--preset` would change, as a path such as
    /// `pushrebase.rewritedates` or `bookmarks[0].hooks`, with
    /// `["clusterops.fbservices"]` for a key that is not a plain name
    #[clap(long, requires = "preset")]
    field: Option<ConfigPath>,

    /// Print the values that change for each changed repo.
    #[clap(long)]
    diff: bool,
}

/// One side of a comparison: one service's view of a version of the
/// deployment, and the store its specs are in.
struct ConfigVersion<'a> {
    store: &'a ConfigStore,
    view: ServiceView,
}

impl<'a> ConfigVersion<'a> {
    fn load(
        store: &'a ConfigStore,
        location: &DeploymentLocation,
        service: MononokeService,
    ) -> Result<Self> {
        let deployment = deployment_config_handle(&location.config_path(), store)
            .with_context(|| format!("loading the deployment at {location}"))?
            .get();
        let view = service_view(&deployment, service, location)?;
        Ok(Self { store, view })
    }

    fn entry(&self, repo_name: &str) -> Option<&TierRepoEntry> {
        self.view.manifest.repo(repo_name)
    }

    fn spec(&self, repo_name: &str) -> Result<Option<Arc<RepoSpec>>> {
        let Some(entry) = self.entry(repo_name) else {
            return Ok(None);
        };
        let spec = configerator_repo_spec_handle(&entry.config_path, self.store)
            .with_context(|| format!("loading the spec of {repo_name}"))?
            .get();
        Ok(Some(spec))
    }

    /// Everything about a repo that its config depends on: its manifest entry,
    /// its spec's own fields, its resolved config and the storage config it
    /// names, with its spec.
    fn repo(&self, repo_name: &str) -> Result<(Comparable, Arc<RepoSpec>)> {
        let (Some(entry), Some(spec)) = (self.entry(repo_name), self.spec(repo_name)?) else {
            anyhow::bail!("spec not found");
        };
        let resolved = self.resolve(&spec)?;
        let value = comparable(entry, &spec, &resolved.config, Some(&resolved.storage))?;
        Ok((value, spec))
    }

    /// The repo's config and the storage config it names, resolved for the
    /// service's legacy tier with the deployment's presets.
    fn resolve(&self, spec: &RepoSpec) -> Result<ResolvedRepoConfig<Layered<RawRepoConfig>>> {
        resolve_repo_spec_with_provenance(
            spec,
            &self.view.legacy_tier,
            &self.view.manifest.storage,
            self.view.manifest.presets.as_ref(),
        )
        .with_context(|| format!("resolving the config of {}", spec.repo_name))
    }

    fn presets(&self) -> Option<&Presets> {
        self.view.manifest.presets.as_ref()
    }

    fn repo_names(&self) -> BTreeSet<String> {
        self.view
            .manifest
            .repos()
            .iter()
            .map(|entry| entry.repo_name.clone())
            .collect()
    }
}

pub async fn run(app: MononokeApp, args: ChangeImpactArgs) -> Result<()> {
    let configs = app.configs();
    let (Some((location, _)), Some(service), Some(store)) = (
        configs.deployment(),
        configs.service(),
        configs.repo_config_store(),
    ) else {
        anyhow::bail!("config change-impact needs a deployment, such as --deployment prod");
    };
    let base = ConfigVersion::load(store, &location, service)?;

    if let (Some(preset), Some(field)) = (&args.preset, &args.field) {
        return plan_preset_change(&base, service, preset, field);
    }

    let name = location.name.clone();
    let (candidate_location, candidate_store) = match (
        &args.candidate_local_configerator_path,
        &args.candidate_config,
    ) {
        (Some(path), None) => (
            DeploymentLocation {
                root: ConfigRoot::ConfigStore,
                name,
            },
            local_config_store(path, POLL_INTERVAL),
        ),
        (None, Some(dir)) => {
            let dir = std::path::absolute(dir)?;
            (
                DeploymentLocation {
                    root: ConfigRoot::Directory(dir.clone()),
                    name,
                },
                ConfigStore::file(
                    true,
                    dir,
                    ConfigRoot::DIRECTORY_EXTENSION.to_owned(),
                    POLL_INTERVAL,
                ),
            )
        }
        _ => anyhow::bail!(
            "config change-impact compares the loaded config with a candidate: give \
             --candidate-local-configerator-path or --candidate-config, or plan a change with \
             --preset and --field"
        ),
    };
    let candidate = ConfigVersion::load(&candidate_store, &candidate_location, service)?;
    compare(&base, &candidate, service, args.diff)
}

/// A repo's config in the form two versions are compared in, with the paths
/// of its thrift unions.
struct Comparable {
    value: Value,
    unions: HashSet<ConfigPath>,
    /// Each derived data type's regenerations, by type and regeneration name.
    regenerations: BTreeMap<(String, String), RawDerivedDataRegeneration>,
    /// Whether the derived data config uses `types`. A config that starts or
    /// stops using it is being converted, so its regenerations aren't compared.
    uses_types: bool,
}

/// A resolved config, with the manifest entry under `entry`, the spec's own
/// fields (other than its layers) under `spec` and the storage config it names
/// under `storage`, so that a change to any of them shows up.
fn comparable(
    entry: &TierRepoEntry,
    spec: &RepoSpec,
    resolved: &Layered<RawRepoConfig>,
    storage: Option<&RawStorageConfig>,
) -> Result<Comparable> {
    let mut identity = serde_json::to_value(spec)?;
    if let Value::Object(fields) = &mut identity {
        fields.remove("repo_config");
        fields.remove("tier_overrides");
        fields.remove("preset");
    }
    let mut value = serde_json::json!({
        "entry": {
            "repo_id": entry.repo_id,
            "is_deep_sharded": entry.is_deep_sharded,
            "enabled": entry.enabled.unwrap_or(true),
        },
        "spec": identity,
        "repo_config": serde_json::to_value(&resolved.value)?,
        "storage": serde_json::to_value(storage)?,
    });
    strip_nulls(&mut value);
    let under = |field: &str, paths: HashSet<ConfigPath>| {
        let field = ConfigPath::new().key(field);
        paths.into_iter().map(move |path| field.clone().join(&path))
    };
    let unions = under("repo_config", union_paths(&resolved.value)?)
        .chain(under("storage", union_paths(&storage)?))
        .collect();
    let uses_types = resolved
        .value
        .derived_data_config
        .as_ref()
        .is_some_and(|config| config.types.is_some());
    let regenerations = resolved
        .value
        .derived_data_config
        .iter()
        .flat_map(|config| config.types.iter().flatten())
        .flat_map(|(type_name, settings)| {
            settings
                .regenerations
                .iter()
                .flatten()
                .map(move |(name, regeneration)| {
                    ((type_name.clone(), name.clone()), regeneration.clone())
                })
        })
        .collect();
    Ok(Comparable {
        value,
        unions,
        regenerations,
        uses_types,
    })
}

/// The changes to regenerations that aren't OFF, other than to their states.
/// Their data was derived with the old settings, so new ones need a new
/// regeneration.
fn changed_regenerations(before: &Comparable, after: &Comparable) -> Result<Vec<String>> {
    let settings = |regeneration: &RawDerivedDataRegeneration| -> Result<BTreeMap<String, Value>> {
        let mut value = serde_json::to_value(regeneration)?;
        strip_nulls(&mut value);
        let Value::Object(fields) = value else {
            return Ok(BTreeMap::new());
        };
        Ok(fields
            .into_iter()
            .filter(|(field, _)| field != "state")
            .collect())
    };
    let shown = |value: Option<&Value>| value.map_or_else(|| "unset".to_owned(), Value::to_string);
    let mut changes = Vec::new();
    for (key, old) in &before.regenerations {
        let Some(state) = old.state.filter(|state| *state != RawDerivedDataState::OFF) else {
            continue;
        };
        let Some(new) = after.regenerations.get(key) else {
            continue;
        };
        let (type_name, name) = key;
        let (old, new) = (settings(old)?, settings(new)?);
        let fields: BTreeSet<&String> = old.keys().chain(new.keys()).collect();
        changes.extend(
            fields
                .into_iter()
                .filter(|field| old.get(*field) != new.get(*field))
                .map(|field| {
                    format!(
                        "{type_name} {name} is {state} and its {field} changes from {} to {}",
                        shown(old.get(field)),
                        shown(new.get(field)),
                    )
                }),
        );
    }
    Ok(changes)
}

/// A regeneration's state as levels of who derives it (nobody, on request, also
/// for new commits) and who reads it (nobody, where present, by default).
fn state_levels(state: Option<RawDerivedDataState>) -> Option<(u8, u8)> {
    Some(match state.unwrap_or(RawDerivedDataState::OFF) {
        RawDerivedDataState::OFF => (0, 0),
        RawDerivedDataState::BACKFILL => (1, 0),
        RawDerivedDataState::SHADOW => (2, 0),
        RawDerivedDataState::READABLE => (0, 1),
        RawDerivedDataState::AVAILABLE => (1, 1),
        RawDerivedDataState::DERIVED => (2, 1),
        RawDerivedDataState::FROZEN => (0, 2),
        RawDerivedDataState::ENABLED => (2, 2),
        _ => return None,
    })
}

/// Why a change between two states is risky, if it is: a state should rise one
/// level at a time, in either who derives it or who reads it, and readers
/// shouldn't lose it in one step.
fn transition_risk(before: (u8, u8), after: (u8, u8)) -> Option<&'static str> {
    let derivation = i16::from(after.0) - i16::from(before.0);
    let reads = i16::from(after.1) - i16::from(before.1);
    // FROZEN: read by default, never derived.
    if after == (0, 2) {
        return if before.0 > 0 {
            Some(
                "it is read by default but no longer derived, so reading a commit that lacks it fails",
            )
        } else if before.1 == 0 {
            Some("it is read by default without first being read where present")
        } else {
            None
        };
    }
    if derivation == 2 {
        Some(
            "it is derived for new commits without first being derived on request, so the tailer derives all its missing history at once",
        )
    } else if after.1 == 2 && before.0 < 2 {
        Some(
            "it is read by default before being derived for new commits, so readers derive missing data on demand",
        )
    } else if reads == 2 {
        Some("it is read by default without first being read where present")
    } else if derivation > 0 && reads > 0 {
        Some("who derives it and who reads it change at once")
    } else if reads == -2 {
        Some("readers lose it at once")
    } else {
        None
    }
}

/// Risky changes to regenerations' states. A regeneration that isn't
/// configured is OFF, and so, as the parser reads it, is one in a state this
/// build doesn't know.
fn state_transitions(before: &Comparable, after: &Comparable) -> Vec<String> {
    if !(before.uses_types && after.uses_types) {
        return Vec::new();
    }
    let keys: BTreeSet<&(String, String)> = before
        .regenerations
        .keys()
        .chain(after.regenerations.keys())
        .collect();
    let state = |comparable: &Comparable, key| {
        comparable
            .regenerations
            .get(key)
            .and_then(|regeneration: &RawDerivedDataRegeneration| regeneration.state)
    };
    keys.into_iter()
        .filter_map(|key| {
            let (old, new) = (state(before, key), state(after, key));
            if old == new {
                return None;
            }
            let levels = |state| state_levels(state).unwrap_or((0, 0));
            let unknown = [old, new]
                .into_iter()
                .flatten()
                .find(|known| state_levels(Some(*known)).is_none())
                .map(|unknown| format!("this build doesn't know {unknown}, so it reads it as OFF"));
            let reason = match (transition_risk(levels(old), levels(new)), unknown) {
                (None, None) => return None,
                (Some(risk), None) => risk.to_owned(),
                (None, Some(unknown)) => unknown,
                (Some(risk), Some(unknown)) => format!("{risk}; {unknown}"),
            };
            let shown = |state: Option<RawDerivedDataState>| {
                state.map_or_else(|| "OFF".to_owned(), |s| s.to_string())
            };
            let (type_name, name) = key;
            Some(format!(
                "{type_name} {name} goes from {} to {}: {reason}",
                shown(old),
                shown(new)
            ))
        })
        .collect()
}

/// Each type's regeneration that readers use by default: its newest ENABLED one,
/// else its newest FROZEN one.
fn read_by_default(comparable: &Comparable) -> BTreeMap<&str, ((u8, u32), &str)> {
    let mut read = BTreeMap::new();
    for ((type_name, name), regeneration) in &comparable.regenerations {
        let number = name
            .strip_prefix('r')
            .and_then(|digits| digits.parse().ok());
        if let (Some(number), Some((derivation, 2))) = (number, state_levels(regeneration.state)) {
            let rank = (derivation, number);
            let best = read
                .entry(type_name.as_str())
                .or_insert((rank, name.as_str()));
            if rank > best.0 {
                *best = (rank, name.as_str());
            }
        }
    }
    read
}

/// Changes to the regeneration readers use by default, which must be derived
/// for every commit they read before they move to it.
fn reader_changes(before: &Comparable, after: &Comparable) -> Vec<String> {
    if !(before.uses_types && after.uses_types) {
        return Vec::new();
    }
    let (old, new) = (read_by_default(before), read_by_default(after));
    let types: BTreeSet<&&str> = old.keys().chain(new.keys()).collect();
    types
        .into_iter()
        .filter_map(|type_name| match (old.get(type_name), new.get(type_name)) {
            (Some((_, old)), Some((_, new))) if old != new => Some(format!(
                "{type_name} readers move from {old} to {new}: check {new} is derived for every commit"
            )),
            (Some((_, old)), None) => Some(format!(
                "{type_name} is no longer read by default (it was {old})"
            )),
            (None, Some((_, new))) => Some(format!(
                "{type_name} is read by default from {new}: check it is derived for every commit"
            )),
            _ => None,
        })
        .collect()
}

/// The presets whose definitions differ between two versions.
fn changed_presets(base: Option<&Presets>, new: Option<&Presets>) -> Vec<String> {
    let named = |presets: Option<&Presets>| presets.cloned().unwrap_or_default();
    let (base, new) = (named(base), named(new));
    let names: BTreeSet<&String> = base.keys().chain(new.keys()).collect();
    names
        .into_iter()
        .filter(|name| base.get(*name) != new.get(*name))
        .cloned()
        .collect()
}

fn compare(
    base: &ConfigVersion<'_>,
    candidate: &ConfigVersion<'_>,
    service: MononokeService,
    show_diff: bool,
) -> Result<()> {
    let changed_presets = changed_presets(base.presets(), candidate.presets());
    let base_names = base.repo_names();
    let candidate_names = candidate.repo_names();

    let mut changed = Vec::new();
    let mut unchanged_users: BTreeMap<&String, Vec<String>> = BTreeMap::new();
    let mut failed = Vec::new();
    for name in base_names.intersection(&candidate_names) {
        let result = (|| -> Result<_> {
            let (before, _) = base.repo(name)?;
            let (after, candidate_spec) = candidate.repo(name)?;
            let users: Vec<&String> = changed_presets
                .iter()
                .filter(|preset| candidate_spec.preset.as_ref() == Some(*preset))
                .collect();
            Ok((before, after, users))
        })();
        match result {
            Ok((before, after, _)) if before.value != after.value => {
                changed.push((name.clone(), before, after));
            }
            Ok((_, _, users)) => {
                for preset in users {
                    unchanged_users
                        .entry(preset)
                        .or_default()
                        .push(name.clone());
                }
            }
            Err(err) => failed.push((name.clone(), format!("{err:#}"))),
        }
    }

    let added: Vec<&String> = candidate_names.difference(&base_names).collect();
    let removed: Vec<&String> = base_names.difference(&candidate_names).collect();
    for name in &added {
        if let Err(err) = candidate.repo(name) {
            failed.push(((*name).clone(), format!("{err:#}")));
        }
    }

    println!(
        "{service}: {} of {} repos change, {} added, {} removed",
        changed.len(),
        base_names.intersection(&candidate_names).count(),
        added.len(),
        removed.len(),
    );
    if base.view.legacy_tier != candidate.view.legacy_tier {
        println!(
            "warning: the legacy tier changes from {} to {}: running jobs refuse this and keep the old config until they restart",
            base.view.legacy_tier, candidate.view.legacy_tier,
        );
    }
    let common = differing_fields(&base.view.manifest.common, &candidate.view.manifest.common)?;
    if !common.is_empty() {
        println!("Common config of every repo changes: {}", common.join(", "));
    }
    for (name, before, after) in &changed {
        println!("  changed {name}");
        for change in changed_regenerations(before, after)? {
            println!("    warning: {change}: add a regeneration instead");
        }
        for transition in state_transitions(before, after) {
            println!("    warning: {transition}");
        }
        for change in reader_changes(before, after) {
            println!("    note: {change}");
        }
        if show_diff {
            print_diff(before, after);
        }
    }
    for name in &added {
        println!("  added {name}");
    }
    for name in &removed {
        println!("  removed {name}");
    }
    for preset in &changed_presets {
        let users = unchanged_users.get(preset).map_or(0, Vec::len);
        println!("Changed preset {preset}: {users} repos use it but do not change");
    }
    for (name, err) in &failed {
        println!("  failed {name}: {err}");
    }
    if !failed.is_empty() {
        anyhow::bail!("{} repos failed to resolve", failed.len());
    }
    Ok(())
}

/// The top-level fields that differ between two values of one type.
fn differing_fields<T: serde::Serialize>(base: &T, new: &T) -> Result<Vec<String>> {
    let fields = |value: &T| -> Result<BTreeMap<String, Value>> {
        let mut value = serde_json::to_value(value)?;
        strip_nulls(&mut value);
        Ok(match value {
            Value::Object(fields) => fields.into_iter().collect(),
            _ => BTreeMap::new(),
        })
    };
    let (base, new) = (fields(base)?, fields(new)?);
    let keys: BTreeSet<&String> = base.keys().chain(new.keys()).collect();
    Ok(keys
        .into_iter()
        .filter(|key| base.get(*key) != new.get(*key))
        .cloned()
        .collect())
}

/// Prints the values that differ between two resolved configs, and the
/// variants of the thrift unions that differ.
fn print_diff(before: &Comparable, after: &Comparable) {
    let before: BTreeMap<ConfigPath, Leaf<'_>> =
        leaves(&before.value, ConfigPath::new(), &before.unions)
            .into_iter()
            .collect();
    let after: BTreeMap<ConfigPath, Leaf<'_>> =
        leaves(&after.value, ConfigPath::new(), &after.unions)
            .into_iter()
            .collect();
    let paths: BTreeSet<&ConfigPath> = before.keys().chain(after.keys()).collect();
    for path in paths {
        match (before.get(path), after.get(path)) {
            (Some(old), Some(new)) if old != new => println!("    {path}: {old} -> {new}"),
            (Some(old), None) => println!("    {path}: {old} -> (unset)"),
            (None, Some(new)) => println!("    {path}: (unset) -> {new}"),
            _ => {}
        }
    }
}

/// Lists the repos that take `field` from preset `preset`.
fn plan_preset_change(
    config: &ConfigVersion<'_>,
    service: MononokeService,
    preset: &str,
    field: &ConfigPath,
) -> Result<()> {
    let mut affected = Vec::new();
    let mut partly = Vec::new();
    let mut shielded: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut failed = Vec::new();
    for name in config.repo_names() {
        let spec = match config.spec(&name) {
            Ok(Some(spec)) => spec,
            Ok(None) => continue,
            Err(err) => {
                failed.push((name, format!("{err:#}")));
                continue;
            }
        };
        if spec.preset.as_deref() != Some(preset) {
            continue;
        }
        let resolved = match config.resolve(&spec) {
            Ok(resolved) => resolved,
            Err(err) => {
                failed.push((name, format!("{err:#}")));
                continue;
            }
        };
        let provenance = &resolved.config.provenance;
        match provenance.source(field) {
            ConfigSource::Preset(_) | ConfigSource::Default => {
                let overridden_inside = provenance.iter().any(|(path, source)| {
                    path.is_below(field)
                        && matches!(source, ConfigSource::Spec | ConfigSource::TierOverride(_))
                });
                if overridden_inside {
                    partly.push(name);
                } else {
                    affected.push(name);
                }
            }
            source => shielded.entry(source.to_string()).or_default().push(name),
        }
    }

    println!(
        "{service}: changing {field} in preset {preset} changes {} repos",
        affected.len()
    );
    for name in &affected {
        println!("  changed {name}");
    }
    for name in &partly {
        println!("  partly changed {name} (it sets part of {field} itself)");
    }
    for (source, names) in &shielded {
        println!("Not changed, set by {source}: {} repos", names.len());
        for name in names {
            println!("  {name}");
        }
    }
    for (name, err) in &failed {
        println!("  failed {name}: {err}");
    }
    if !failed.is_empty() {
        anyhow::bail!("{} repos failed to resolve", failed.len());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use mononoke_macros::mononoke;
    use repos::RawBlameRegenerationConfig;

    use super::*;

    fn comparable(
        regenerations: &[(&str, Option<RawDerivedDataState>, &[(&str, &str)])],
    ) -> Comparable {
        Comparable {
            value: Value::Null,
            unions: HashSet::new(),
            uses_types: true,
            regenerations: regenerations
                .iter()
                .map(|(name, state, derived_from)| {
                    let derived_from = (!derived_from.is_empty()).then(|| {
                        derived_from
                            .iter()
                            .map(|(dependency, input)| (dependency.to_string(), input.to_string()))
                            .collect()
                    });
                    (
                        ("fastlog".to_owned(), name.to_string()),
                        RawDerivedDataRegeneration {
                            state: *state,
                            derived_from,
                            ..Default::default()
                        },
                    )
                })
                .collect(),
        }
    }

    #[mononoke::test]
    fn test_changed_regenerations() -> Result<()> {
        let enabled = Some(RawDerivedDataState::ENABLED);
        let off = Some(RawDerivedDataState::OFF);
        let mut before = comparable(&[
            ("r1", enabled, &[("unodes", "r2")]),
            ("r2", enabled, &[]),
            ("r3", off, &[]),
            ("r4", None, &[]),
            ("r5", enabled, &[]),
            ("r6", enabled, &[]),
        ]);
        let mut after = comparable(&[
            ("r1", enabled, &[]),
            (
                "r2",
                Some(RawDerivedDataState::AVAILABLE),
                &[("unodes", "r3")],
            ),
            ("r3", enabled, &[("unodes", "r3")]),
            ("r4", enabled, &[("unodes", "r3")]),
            ("r6", enabled, &[]),
        ]);
        let r6 = ("fastlog".to_owned(), "r6".to_owned());
        before.regenerations.get_mut(&r6).unwrap().blame_config =
            Some(RawBlameRegenerationConfig {
                filesize_limit: Some(1),
            });
        after.regenerations.get_mut(&r6).unwrap().blame_config = Some(RawBlameRegenerationConfig {
            filesize_limit: Some(2),
        });
        assert_eq!(
            changed_regenerations(&before, &after)?,
            vec![
                r#"fastlog r1 is ENABLED and its derived_from changes from {"unodes":"r2"} to unset"#
                    .to_owned(),
                r#"fastlog r2 is ENABLED and its derived_from changes from unset to {"unodes":"r3"}"#
                    .to_owned(),
                r#"fastlog r6 is ENABLED and its blame_config changes from {"filesize_limit":1} to {"filesize_limit":2}"#
                    .to_owned(),
            ],
            "r3 and r4 were OFF, r5 is no longer configured, and r2's state may change"
        );
        assert!(changed_regenerations(&before, &before)?.is_empty());
        Ok(())
    }

    #[mononoke::test]
    fn test_state_transitions() {
        use RawDerivedDataState as S;
        let states = |states: &[(&str, RawDerivedDataState)]| {
            comparable(
                &states
                    .iter()
                    .map(|(name, state)| (*name, Some(*state), &[][..]))
                    .collect::<Vec<_>>(),
            )
        };
        let safe = [
            (S::OFF, S::BACKFILL),
            (S::BACKFILL, S::SHADOW),
            (S::SHADOW, S::DERIVED),
            (S::DERIVED, S::ENABLED),
            (S::BACKFILL, S::AVAILABLE),
            (S::AVAILABLE, S::DERIVED),
            (S::OFF, S::READABLE),
            (S::ENABLED, S::DERIVED),
            (S::ENABLED, S::READABLE),
            (S::DERIVED, S::OFF),
            (S::READABLE, S::FROZEN),
            (S::FROZEN, S::READABLE),
        ];
        for (old, new) in safe {
            assert!(
                state_transitions(&states(&[("r1", old)]), &states(&[("r1", new)])).is_empty(),
                "{old} to {new} is one step"
            );
        }
        let risky = [
            (S::OFF, S::ENABLED, "without first being derived on request"),
            (
                S::READABLE,
                S::DERIVED,
                "without first being derived on request",
            ),
            (
                S::AVAILABLE,
                S::ENABLED,
                "read by default before being derived",
            ),
            (
                S::SHADOW,
                S::ENABLED,
                "without first being read where present",
            ),
            (S::BACKFILL, S::DERIVED, "change at once"),
            (S::ENABLED, S::OFF, "readers lose it at once"),
            (S::ENABLED, S::FROZEN, "no longer derived"),
            (S::OFF, S::FROZEN, "without first being read where present"),
            (
                S::FROZEN,
                S::ENABLED,
                "without first being derived on request",
            ),
        ];
        for (old, new, reason) in risky {
            let warnings = state_transitions(&states(&[("r1", old)]), &states(&[("r1", new)]));
            assert_eq!(warnings.len(), 1, "{old} to {new}");
            assert!(
                warnings[0].starts_with(&format!("fastlog r1 goes from {old} to {new}: "))
                    && warnings[0].contains(reason),
                "{}",
                warnings[0]
            );
        }

        // A regeneration added ENABLED goes from OFF; one removed goes to OFF.
        let warnings = state_transitions(
            &states(&[("r1", S::ENABLED)]),
            &states(&[("r2", S::ENABLED)]),
        );
        assert_eq!(warnings.len(), 2, "{warnings:?}");

        // A state this build doesn't know reads as OFF, as the parser reads it.
        let unknown = RawDerivedDataState(7);
        let warnings =
            state_transitions(&states(&[("r1", S::ENABLED)]), &states(&[("r1", unknown)]));
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("readers lose it at once")
                && warnings[0].contains("this build doesn't know"),
            "{}",
            warnings[0]
        );
        let warnings =
            state_transitions(&states(&[("r1", unknown)]), &states(&[("r1", S::READABLE)]));
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].ends_with("so it reads it as OFF"),
            "a safe step from an unknown state still names it: {}",
            warnings[0]
        );
        assert!(
            state_transitions(&states(&[("r1", unknown)]), &states(&[("r1", unknown)])).is_empty(),
            "an unknown state that doesn't change is no transition"
        );

        // A config that starts using `types` is being converted.
        let mut converted = states(&[("r1", S::ENABLED)]);
        let mut named = states(&[]);
        named.uses_types = false;
        assert!(state_transitions(&named, &converted).is_empty());
        converted.uses_types = false;
        assert!(state_transitions(&states(&[]), &converted).is_empty());
    }

    #[mononoke::test]
    fn test_reader_changes() {
        use RawDerivedDataState as S;
        let states = |states: &[(&str, RawDerivedDataState)]| {
            comparable(
                &states
                    .iter()
                    .map(|(name, state)| (*name, Some(*state), &[][..]))
                    .collect::<Vec<_>>(),
            )
        };
        assert_eq!(
            reader_changes(
                &states(&[("r1", S::ENABLED), ("r2", S::DERIVED)]),
                &states(&[("r1", S::ENABLED), ("r2", S::ENABLED)]),
            ),
            vec![
                "fastlog readers move from r1 to r2: check r2 is derived for every commit"
                    .to_owned()
            ],
            "readers use the newest ENABLED regeneration"
        );
        assert_eq!(
            reader_changes(
                &states(&[("r1", S::ENABLED)]),
                &states(&[("r1", S::DERIVED)])
            ),
            vec!["fastlog is no longer read by default (it was r1)".to_owned()]
        );
        assert!(
            reader_changes(
                &states(&[("r2", S::ENABLED), ("r10", S::ENABLED)]),
                &states(&[("r2", S::DERIVED), ("r10", S::ENABLED)]),
            )
            .is_empty(),
            "r10 is newer than r2"
        );
        assert_eq!(
            reader_changes(
                &states(&[("r1", S::ENABLED), ("r2", S::FROZEN)]),
                &states(&[("r1", S::DERIVED), ("r2", S::FROZEN)]),
            ),
            vec![
                "fastlog readers move from r1 to r2: check r2 is derived for every commit"
                    .to_owned()
            ],
            "readers prefer ENABLED to FROZEN, then use a FROZEN one"
        );
    }
}
