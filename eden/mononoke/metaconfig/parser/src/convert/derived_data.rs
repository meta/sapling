/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Derived-data regenerations, the derived data config form that layers: each
//! type's regenerations, with their states, inputs and settings, and the type's
//! own settings.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::fmt;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use anyhow::ensure;
use metaconfig_types::DEFAULT_GIT_DELTA_MANIFEST_V2_CONFIG as GIT_DELTA_MANIFEST_V2;
use metaconfig_types::DEFAULT_GIT_DELTA_MANIFEST_V3_CONFIG as GIT_DELTA_MANIFEST_V3;
use metaconfig_types::DERIVED_DATA_AVAILABLE_CONFIG;
use metaconfig_types::DERIVED_DATA_DEFAULT_CONFIG;
use metaconfig_types::DerivedDataConfig;
use metaconfig_types::DerivedDataTypesConfig;
use metaconfig_types::GitDeltaManifestV2Config;
use metaconfig_types::GitDeltaManifestV3Config;
use metaconfig_types::GitDeltaManifestVersion;
use metaconfig_types::InferredCopyFromConfig;
use metaconfig_types::RegenerationSettings;
use metaconfig_types::TypeSettings;
use metaconfig_types::default_inferred_copy_from_config as inferred_copy_from;
use mononoke_types::DerivableType;
use repos::RawDerivedDataRegeneration;
use repos::RawDerivedDataState;
use repos::RawDerivedTypeSettings;

/// Each type settings field of a regeneration, and the types that may set it.
const TYPE_SETTINGS_FIELDS: [(&str, &[DerivableType]); 5] = [
    (
        "blame_config",
        &[DerivableType::BlameV2, DerivableType::BlameV3],
    ),
    ("hg_changesets_config", &[DerivableType::HgChangesets]),
    (
        "git_delta_manifest_v2_config",
        &[DerivableType::GitDeltaManifestsV2],
    ),
    (
        "git_delta_manifest_v3_config",
        &[DerivableType::GitDeltaManifestsV3],
    ),
    (
        "inferred_copy_from_config",
        &[DerivableType::InferredCopyFrom],
    ),
];

/// Who derives a regeneration.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Derivation {
    None,
    /// The derived data service, on request.
    OnRequest,
    /// Also the tailer, for new commits.
    NewCommits,
}

/// Who reads a regeneration.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Reads {
    None,
    /// Readers that use it only where it exists.
    WherePresent,
    /// Every reader.
    Served,
}

/// A regeneration's state: a name for each valid pair of derivation and reads. Code
/// asks only about the pair.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Off,
    Backfill,
    Shadow,
    Readable,
    Available,
    Derived,
    Frozen,
    Enabled,
}

impl State {
    const ALL: [State; 8] = [
        State::Off,
        State::Backfill,
        State::Shadow,
        State::Readable,
        State::Available,
        State::Derived,
        State::Frozen,
        State::Enabled,
    ];

    fn derivation(self) -> Derivation {
        match self {
            State::Off | State::Readable | State::Frozen => Derivation::None,
            State::Backfill | State::Available => Derivation::OnRequest,
            State::Shadow | State::Derived | State::Enabled => Derivation::NewCommits,
        }
    }

    fn reads(self) -> Reads {
        match self {
            State::Off | State::Backfill | State::Shadow => Reads::None,
            State::Readable | State::Available | State::Derived => Reads::WherePresent,
            State::Frozen | State::Enabled => Reads::Served,
        }
    }

    /// Whether the config new commits are derived with has the type: every
    /// reader reads it (FROZEN and ENABLED). Readers use a DERIVED type only
    /// where it exists.
    fn in_enabled_config(self) -> bool {
        self.reads() == Reads::Served
    }

    /// Whether a type in this state may derive from one in `dependency`'s:
    /// one derived at least as much, and in the enabled config if this is. A
    /// type that is never derived may have any dependencies.
    fn may_derive_from(self, dependency: State) -> bool {
        self.derivation() == Derivation::None
            || (dependency.derivation() >= self.derivation()
                && (!self.in_enabled_config() || dependency.in_enabled_config()))
    }
}

impl fmt::Display for State {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            State::Off => "OFF",
            State::Backfill => "BACKFILL",
            State::Shadow => "SHADOW",
            State::Readable => "READABLE",
            State::Available => "AVAILABLE",
            State::Derived => "DERIVED",
            State::Frozen => "FROZEN",
            State::Enabled => "ENABLED",
        };
        f.write_str(name)
    }
}

/// The parts of a derived data config that its types decide.
#[derive(Debug, Default)]
pub(crate) struct TypeConfigs {
    pub enabled_config_name: String,
    pub available_configs: HashMap<String, DerivedDataTypesConfig>,
    pub extra_types_available_for_read: HashSet<DerivableType>,
    pub wbc_excluded_types: HashSet<DerivableType>,
    /// Types with a regeneration in a state this binary doesn't know and none on
    /// in a known state, which it reads as OFF.
    pub unknown_states: HashSet<DerivableType>,
}

/// Converts derived-data states, one regeneration per type, into two named
/// configs: types in the enabled config (FROZEN and ENABLED), and types derived
/// on request. Each type has the settings of its regeneration that is on.
pub(crate) fn convert_derived_data_states(
    types: BTreeMap<String, RawDerivedTypeSettings>,
) -> Result<TypeConfigs> {
    let mut base = DerivedDataTypesConfig {
        git_delta_manifest_v2_config: Some(GIT_DELTA_MANIFEST_V2),
        git_delta_manifest_v3_config: Some(GIT_DELTA_MANIFEST_V3),
        inferred_copy_from_config: Some(inferred_copy_from()),
        ..Default::default()
    };
    let mut on = HashMap::new();
    let mut unknown_states = HashSet::new();
    let mut wbc_excluded = HashSet::new();
    for (name, settings) in types {
        let Ok(derivable_type) = DerivableType::from_name(&name) else {
            // As for named configs: a type this binary doesn't know yet can't be
            // derived by it, and needn't stop the repo loading.
            tracing::error!("Ignoring derived data type {name:?}: unknown to this binary");
            continue;
        };
        if has_unknown_state(&settings) {
            unknown_states.insert(derivable_type);
        }
        if let Some(regeneration) = regeneration_on(derivable_type, &settings)? {
            if let Some(prefix) = mapping_key_prefix(regeneration.number) {
                base.mapping_key_prefixes.insert(derivable_type, prefix);
                base.regenerations
                    .insert(derivable_type, regeneration.number);
            }
            regeneration.settings.apply(&mut base);
            on.insert(derivable_type, regeneration);
        }
        if let Some(batch_size) = settings.batch_size {
            base.derivation_batch_sizes.insert(
                derivable_type,
                batch_size.try_into().with_context(|| {
                    format!("{name} has batch_size {batch_size}, which is out of range")
                })?,
            );
        }
        if settings.ephemeral_bubbles == Some(false) {
            base.ephemeral_bubbles_disabled_types.insert(derivable_type);
        }
        if settings.warm_bookmarks_cache == Some(false) {
            wbc_excluded.insert(derivable_type);
        }
    }
    check_inputs(&on)?;
    let states: HashMap<DerivableType, State> = on
        .iter()
        .map(|(derivable_type, regeneration)| (*derivable_type, regeneration.state))
        .collect();
    check_dependencies(&states, &unknown_states)?;

    // Git delta manifests are read from v3 when every reader reads it, else from v2.
    if states
        .get(&DerivableType::GitDeltaManifestsV3)
        .is_some_and(|state| state.reads() == Reads::Served)
    {
        base.git_delta_manifest_version = GitDeltaManifestVersion::V3;
    }

    let types_where = |keep: fn(State) -> bool| {
        states
            .iter()
            .filter(move |(_, state)| keep(**state))
            .map(|(derivable_type, _)| *derivable_type)
    };
    let enabled = DerivedDataTypesConfig {
        types: types_where(State::in_enabled_config).collect(),
        frozen_types: types_where(|state| state == State::Frozen).collect(),
        ..base.clone()
    };
    let available = DerivedDataTypesConfig {
        types: types_where(|state| state.derivation() >= Derivation::OnRequest).collect(),
        ..base
    };
    Ok(TypeConfigs {
        enabled_config_name: DERIVED_DATA_DEFAULT_CONFIG.to_owned(),
        available_configs: HashMap::from([
            (DERIVED_DATA_DEFAULT_CONFIG.to_owned(), enabled),
            (DERIVED_DATA_AVAILABLE_CONFIG.to_owned(), available),
        ]),
        // Read types the enabled config doesn't list: READABLE, AVAILABLE and
        // DERIVED.
        extra_types_available_for_read: types_where(|state| {
            state.reads() != Reads::None && !state.in_enabled_config()
        })
        .collect(),
        wbc_excluded_types: wbc_excluded,
        unknown_states: unknown_states
            .into_iter()
            .filter(|derivable_type| !states.contains_key(derivable_type))
            .collect(),
    })
}

/// The XDB shard of each type whose mapping is in XDB, in the configs written
/// as `types`: the shards the configs written by name use.
const TYPES_FORM_XDB_SHARDS: [(DerivableType, usize); 3] = [
    (DerivableType::HistoryManifests, 0),
    (DerivableType::BlameV3, 1),
    (DerivableType::FastlogV2, 2),
];

/// Sets the XDB shard of each XDB-mapped type in the configs `types` gives,
/// for storage whose derived-data mapping has `shards` shards.
pub(crate) fn set_types_form_xdb_shards(config: &mut DerivedDataConfig, shards: usize) {
    for name in [DERIVED_DATA_DEFAULT_CONFIG, DERIVED_DATA_AVAILABLE_CONFIG] {
        if let Some(types_config) = config.available_configs.get_mut(name) {
            for (derivable_type, shard) in TYPES_FORM_XDB_SHARDS {
                types_config
                    .xdb_mapping_shard_ids
                    .insert(derivable_type, shard % shards);
            }
        }
    }
}

/// A regeneration that isn't OFF.
struct On {
    number: u32,
    state: State,
    /// The regeneration of each dependency it names in `derived_from`.
    inputs: BTreeMap<DerivableType, u32>,
    settings: RegenerationSettings,
}

/// The number of the regeneration named `name`: `r1`, `r2`, ... and nothing
/// else.
fn regeneration_number(name: &str) -> Option<u32> {
    let digits = name.strip_prefix('r')?;
    if digits.starts_with('0') || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// A state this binary knows.
fn known_state(state: RawDerivedDataState) -> Option<State> {
    Some(match state {
        RawDerivedDataState::OFF => State::Off,
        RawDerivedDataState::BACKFILL => State::Backfill,
        RawDerivedDataState::SHADOW => State::Shadow,
        RawDerivedDataState::READABLE => State::Readable,
        RawDerivedDataState::AVAILABLE => State::Available,
        RawDerivedDataState::DERIVED => State::Derived,
        RawDerivedDataState::FROZEN => State::Frozen,
        RawDerivedDataState::ENABLED => State::Enabled,
        _ => return None,
    })
}

/// A regeneration's state. A state this binary doesn't know is OFF.
fn regeneration_state(type_name: &str, name: &str, state: RawDerivedDataState) -> State {
    known_state(state).unwrap_or_else(|| {
        // As for unknown types: a state added after this binary was built
        // needn't stop the repo loading.
        tracing::error!(
            "Treating {type_name} {name} as OFF: its state {state:?} is unknown to this binary"
        );
        State::Off
    })
}

/// Whether a regeneration of the type is in a state this binary doesn't know.
fn has_unknown_state(settings: &RawDerivedTypeSettings) -> bool {
    settings
        .regenerations
        .iter()
        .flatten()
        .any(|(_, regeneration)| {
            regeneration
                .state
                .is_some_and(|state| known_state(state).is_none())
        })
}

/// The type's regeneration that isn't OFF, if any. A regeneration without a
/// state is OFF. Until requests carry regenerations, only one may be on.
fn regeneration_on(
    derivable_type: DerivableType,
    settings: &RawDerivedTypeSettings,
) -> Result<Option<On>> {
    let type_name = derivable_type.name();
    let mut on = Vec::new();
    for (name, regeneration) in settings.regenerations.iter().flatten() {
        let number = regeneration_number(name).with_context(|| {
            format!("{type_name} has {name:?}, which is not a regeneration: write r1, r2, ...")
        })?;
        let settings = regeneration_settings(derivable_type, name, regeneration)?;
        let state = regeneration_state(
            type_name,
            name,
            regeneration.state.unwrap_or(RawDerivedDataState::OFF),
        );
        if state == State::Off {
            continue;
        }
        on.push(On {
            number,
            state,
            inputs: regeneration_inputs(derivable_type, name, regeneration)?,
            settings,
        });
    }
    ensure!(
        on.len() <= 1,
        "{type_name} has more than one regeneration on"
    );
    Ok(on.pop())
}

/// The regeneration of each dependency that `regeneration` names in
/// `derived_from`, which must be dependencies of its type.
fn regeneration_inputs(
    derivable_type: DerivableType,
    name: &str,
    regeneration: &RawDerivedDataRegeneration,
) -> Result<BTreeMap<DerivableType, u32>> {
    let type_name = derivable_type.name();
    regeneration
        .derived_from
        .iter()
        .flatten()
        .filter_map(|(dependency, input)| {
            let Ok(dependency_type) = DerivableType::from_name(dependency) else {
                // A type this binary doesn't know is no dependency it derives.
                tracing::error!(
                    "Ignoring {type_name} {name}'s input {dependency:?}: unknown to this binary"
                );
                return None;
            };
            Some((dependency, dependency_type, input))
        })
        .map(|(dependency, dependency_type, input)| {
            ensure!(
                derivable_type.dependencies().contains(&dependency_type),
                "{type_name} {name} is derived from {dependency}, which is not one of its dependencies"
            );
            let number = regeneration_number(input).with_context(|| {
                format!(
                    "{type_name} {name} is derived from {dependency} {input:?}, which is not a regeneration: write r1, r2, ..."
                )
            })?;
            Ok((dependency_type, number))
        })
        .collect()
}

/// The settings of a regeneration, with the defaults of its type for what it
/// leaves unset. It may set only its own type's settings.
fn regeneration_settings(
    derivable_type: DerivableType,
    name: &str,
    regeneration: &RawDerivedDataRegeneration,
) -> Result<RegenerationSettings> {
    let type_name = derivable_type.name();
    let set = [
        regeneration.blame_config.is_some(),
        regeneration.hg_changesets_config.is_some(),
        regeneration.git_delta_manifest_v2_config.is_some(),
        regeneration.git_delta_manifest_v3_config.is_some(),
        regeneration.inferred_copy_from_config.is_some(),
    ];
    for ((field, types), _) in TYPE_SETTINGS_FIELDS.iter().zip(set).filter(|(_, set)| *set) {
        if !types.contains(&derivable_type) {
            let names: Vec<&str> = types.iter().map(|t| t.name()).collect();
            bail!(
                "{type_name} {name} sets {field}, which only {} may set",
                names.join(" and ")
            );
        }
    }

    let context = |field: &str| format!("{type_name} {name} has an invalid {field}");
    let type_settings = match derivable_type {
        DerivableType::BlameV2 | DerivableType::BlameV3 => {
            let filesize_limit = regeneration
                .blame_config
                .as_ref()
                .and_then(|config| config.filesize_limit)
                .map(u64::try_from)
                .transpose()
                .with_context(|| context("blame_config.filesize_limit"))?;
            if derivable_type == DerivableType::BlameV2 {
                TypeSettings::BlameV2 { filesize_limit }
            } else {
                TypeSettings::BlameV3 { filesize_limit }
            }
        }
        DerivableType::HgChangesets => TypeSettings::HgChangesets {
            set_committer_extra: regeneration
                .hg_changesets_config
                .as_ref()
                .and_then(|config| config.set_committer_extra)
                .unwrap_or(false),
        },
        DerivableType::GitDeltaManifestsV2 => {
            let raw = regeneration
                .git_delta_manifest_v2_config
                .clone()
                .unwrap_or_default();
            let default = GIT_DELTA_MANIFEST_V2;
            (|| -> Result<_> {
                Ok(TypeSettings::GitDeltaManifestV2(GitDeltaManifestV2Config {
                    max_inlined_object_size: or_default(
                        raw.max_inlined_object_size,
                        default.max_inlined_object_size,
                    )?,
                    max_inlined_delta_size: or_default(
                        raw.max_inlined_delta_size,
                        default.max_inlined_delta_size,
                    )?,
                    delta_chunk_size: or_default(raw.delta_chunk_size, default.delta_chunk_size)?,
                }))
            })()
            .with_context(|| context("git_delta_manifest_v2_config"))?
        }
        DerivableType::GitDeltaManifestsV3 => {
            let raw = regeneration
                .git_delta_manifest_v3_config
                .clone()
                .unwrap_or_default();
            let default = GIT_DELTA_MANIFEST_V3;
            (|| -> Result<_> {
                Ok(TypeSettings::GitDeltaManifestV3(GitDeltaManifestV3Config {
                    max_inlined_object_size: or_default(
                        raw.max_inlined_object_size,
                        default.max_inlined_object_size,
                    )?,
                    max_inlined_delta_size: or_default(
                        raw.max_inlined_delta_size,
                        default.max_inlined_delta_size,
                    )?,
                    delta_chunk_size: or_default(raw.delta_chunk_size, default.delta_chunk_size)?,
                    entry_chunk_size: or_default(raw.entry_chunk_size, default.entry_chunk_size)?,
                }))
            })()
            .with_context(|| context("git_delta_manifest_v3_config"))?
        }
        DerivableType::InferredCopyFrom => {
            let raw = regeneration
                .inferred_copy_from_config
                .clone()
                .unwrap_or_default();
            let default = inferred_copy_from();
            (|| -> Result<_> {
                Ok(TypeSettings::InferredCopyFrom(InferredCopyFromConfig {
                    dir_level_for_basename_lookup: or_default(
                        raw.dir_level_for_basename_lookup,
                        default.dir_level_for_basename_lookup,
                    )?,
                    basename_match_max_candidates: or_default(
                        raw.basename_match_max_candidates,
                        default.basename_match_max_candidates,
                    )?,
                    partial_match_max_file_size: or_default(
                        raw.partial_match_max_file_size,
                        default.partial_match_max_file_size,
                    )?,
                    max_num_changed_files: or_default(
                        raw.max_num_changed_files,
                        default.max_num_changed_files,
                    )?,
                    partial_match_skip_file_extensions: raw
                        .partial_match_skip_file_extensions
                        .map(|extensions| extensions.into_iter().collect())
                        .unwrap_or(default.partial_match_skip_file_extensions),
                }))
            })()
            .with_context(|| context("inferred_copy_from_config"))?
        }
        _ => TypeSettings::None,
    };
    Ok(RegenerationSettings { type_settings })
}

/// A setting, converted to its type, or its default if unset.
fn or_default<R, T: TryFrom<R>>(raw: Option<R>, default: T) -> Result<T>
where
    T::Error: std::error::Error + Send + Sync + 'static,
{
    raw.map_or(Ok(default), |raw| Ok(T::try_from(raw)?))
}

/// Regeneration 1, the original derivation, has no mapping key prefix; a later
/// one has `r<N>.`.
fn mapping_key_prefix(number: u32) -> Option<String> {
    (number != 1).then(|| format!("r{number}."))
}

/// The regeneration of a dependency that is on must be the one each dependent
/// is derived from: the one it names, or r1.
fn check_inputs(on: &HashMap<DerivableType, On>) -> Result<()> {
    for (derivable_type, regeneration) in on {
        for dependency in derivable_type.dependencies() {
            let Some(dependency_on) = on.get(dependency) else {
                continue;
            };
            let input = regeneration.inputs.get(dependency).copied().unwrap_or(1);
            ensure!(
                dependency_on.number == input,
                "{} r{} is derived from {} r{input}, but r{} is the one on",
                derivable_type.name(),
                regeneration.number,
                dependency.name(),
                dependency_on.number,
            );
        }
    }
    Ok(())
}

/// Each type's dependencies must be derived at least as much as it is, and be
/// in the enabled config if it is (`State::may_derive_from`). A dependency in a
/// state this binary doesn't know isn't checked, so the repo still loads.
fn check_dependencies(
    states: &HashMap<DerivableType, State>,
    unknown_states: &HashSet<DerivableType>,
) -> Result<()> {
    for (derivable_type, state) in states {
        for dependency in derivable_type.dependencies() {
            if !states.contains_key(dependency) && unknown_states.contains(dependency) {
                tracing::error!(
                    "Not checking that {} is derived enough for {}: its state is unknown to this binary",
                    dependency.name(),
                    derivable_type.name(),
                );
                continue;
            }
            let dependency_state = states.get(dependency).copied().unwrap_or(State::Off);
            ensure!(
                state.may_derive_from(dependency_state),
                "{} is {state}, so its dependency {} must be {}, not {dependency_state}",
                derivable_type.name(),
                dependency.name(),
                dependency_states(*state),
            );
        }
    }
    Ok(())
}

/// The states a dependency of a type in `state` may be in, for errors.
fn dependency_states(state: State) -> String {
    let names: Vec<String> = State::ALL
        .into_iter()
        .filter(|dependency| state.may_derive_from(*dependency))
        .map(|dependency| dependency.to_string())
        .collect();
    match names.split_last() {
        Some((last, [])) => last.clone(),
        Some((last, rest)) => format!("{} or {last}", rest.join(", ")),
        None => "none".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use maplit::btreemap;
    use mononoke_macros::mononoke;
    use repos::RawBlameRegenerationConfig;
    use repos::RawGitDeltaManifestV2RegenerationConfig;
    use repos::RawHgChangesetsRegenerationConfig;
    use repos::RawInferredCopyFromRegenerationConfig;

    use super::*;

    fn regeneration(
        state: RawDerivedDataState,
        derived_from: &[(&str, &str)],
    ) -> RawDerivedDataRegeneration {
        RawDerivedDataRegeneration {
            state: Some(state),
            derived_from: (!derived_from.is_empty()).then(|| {
                derived_from
                    .iter()
                    .map(|(dependency, input)| (dependency.to_string(), input.to_string()))
                    .collect()
            }),
            ..Default::default()
        }
    }

    fn settings(states: &[(&str, RawDerivedDataState)]) -> RawDerivedTypeSettings {
        RawDerivedTypeSettings {
            regenerations: Some(
                states
                    .iter()
                    .map(|(name, state)| (name.to_string(), regeneration(*state, &[])))
                    .collect(),
            ),
            ..Default::default()
        }
    }

    fn sorted(types: &HashSet<DerivableType>) -> Vec<DerivableType> {
        let mut types: Vec<_> = types.iter().copied().collect();
        types.sort();
        types
    }

    #[mononoke::test]
    fn test_states() -> Result<()> {
        let converted = convert_derived_data_states(btreemap! {
            "unodes".to_owned() => RawDerivedTypeSettings {
                batch_size: Some(20),
                ..settings(&[("r1", RawDerivedDataState::ENABLED)])
            },
            "fastlog".to_owned() => settings(&[
                ("r1", RawDerivedDataState::OFF),
                ("r2", RawDerivedDataState::DERIVED),
            ]),
            "blame".to_owned() => settings(&[("r1", RawDerivedDataState::AVAILABLE)]),
            "git_commits".to_owned() => settings(&[("r1", RawDerivedDataState::ENABLED)]),
            "git_delta_manifests_v2".to_owned() => settings(&[("r1", RawDerivedDataState::ENABLED)]),
            "git_delta_manifests_v3".to_owned() => RawDerivedTypeSettings {
                warm_bookmarks_cache: Some(false),
                ..settings(&[("r5", RawDerivedDataState::ENABLED)])
            },
            "content_manifests".to_owned() => settings(&[("r1", RawDerivedDataState::ENABLED)]),
            "skeleton_manifests".to_owned() => settings(&[("r1", RawDerivedDataState::ENABLED)]),
            "bssm_v3".to_owned() => settings(&[("r1", RawDerivedDataState::ENABLED)]),
            "inferred_copy_from".to_owned() => settings(&[("r1", RawDerivedDataState::READABLE)]),
            "changeset_info".to_owned() => settings(&[("r1", RawDerivedDataState::BACKFILL)]),
            "fsnodes".to_owned() => settings(&[("r1", RawDerivedDataState::SHADOW)]),
            "not_a_type_yet".to_owned() => settings(&[("r1", RawDerivedDataState::ENABLED)]),
        })?;

        let enabled = &converted.available_configs[&converted.enabled_config_name];
        let available = &converted.available_configs[DERIVED_DATA_AVAILABLE_CONFIG];
        assert_eq!(
            sorted(&enabled.types),
            vec![
                DerivableType::BssmV3,
                DerivableType::GitCommits,
                DerivableType::GitDeltaManifestsV2,
                DerivableType::GitDeltaManifestsV3,
                DerivableType::SkeletonManifests,
                DerivableType::Unodes,
                DerivableType::ContentManifests,
            ]
        );
        let available_only: HashSet<_> = available
            .types
            .difference(&enabled.types)
            .copied()
            .collect();
        assert_eq!(
            sorted(&available_only),
            sorted(&HashSet::from([
                DerivableType::BlameV2,
                DerivableType::ChangesetInfo,
                DerivableType::Fastlog,
                DerivableType::Fsnodes,
            ])),
            "AVAILABLE, BACKFILL, SHADOW and DERIVED types are derived on request"
        );
        assert_eq!(
            sorted(&converted.extra_types_available_for_read),
            sorted(&HashSet::from([
                DerivableType::BlameV2,
                DerivableType::Fastlog,
                DerivableType::InferredCopyFrom
            ])),
            "AVAILABLE, READABLE and DERIVED types are read where they exist; BACKFILL and SHADOW ones aren't"
        );
        assert_eq!(
            sorted(&converted.wbc_excluded_types),
            vec![DerivableType::GitDeltaManifestsV3]
        );

        assert_eq!(
            enabled.mapping_key_prefixes,
            [
                (DerivableType::Fastlog, "r2.".to_owned()),
                (DerivableType::GitDeltaManifestsV3, "r5.".to_owned()),
            ]
            .into()
        );
        assert_eq!(
            enabled.derivation_batch_sizes,
            [(DerivableType::Unodes, 20)].into()
        );
        // v3 comes first in its family.
        assert_eq!(
            enabled.git_delta_manifest_version,
            GitDeltaManifestVersion::V3
        );
        assert_eq!(available.mapping_key_prefixes, enabled.mapping_key_prefixes);
        Ok(())
    }

    #[mononoke::test]
    fn test_inputs() -> Result<()> {
        let converted = convert_derived_data_states(btreemap! {
            "unodes".to_owned() => RawDerivedTypeSettings {
                regenerations: Some(btreemap! {
                    "r1".to_owned() => RawDerivedDataRegeneration::default(),
                    "r2".to_owned() => regeneration(RawDerivedDataState::ENABLED, &[]),
                }),
                ..Default::default()
            },
            "fastlog".to_owned() => RawDerivedTypeSettings {
                regenerations: Some(btreemap! {
                    // A type this binary doesn't know yet is ignored.
                    "r1".to_owned() => regeneration(
                        RawDerivedDataState::ENABLED,
                        &[("unodes", "r2"), ("not_a_type_yet", "r1")],
                    ),
                    // The inputs of a regeneration that is OFF aren't checked.
                    "r2".to_owned() => regeneration(RawDerivedDataState::OFF, &[("blame", "r1")]),
                }),
                ..Default::default()
            },
        })?;
        let enabled = &converted.available_configs[&converted.enabled_config_name];
        assert_eq!(
            sorted(&enabled.types),
            vec![DerivableType::Fastlog, DerivableType::Unodes],
            "unodes r1, which has no state, is OFF"
        );
        assert_eq!(
            enabled.mapping_key_prefixes,
            [(DerivableType::Unodes, "r2.".to_owned())].into()
        );
        Ok(())
    }

    fn readable(regeneration: RawDerivedDataRegeneration) -> RawDerivedTypeSettings {
        RawDerivedTypeSettings {
            regenerations: Some(btreemap! {
                "r1".to_owned() => RawDerivedDataRegeneration {
                    state: Some(RawDerivedDataState::READABLE),
                    ..regeneration
                },
            }),
            ..Default::default()
        }
    }

    #[mononoke::test]
    fn test_regeneration_settings() -> Result<()> {
        let converted = convert_derived_data_states(btreemap! {
            "blame".to_owned() => readable(RawDerivedDataRegeneration {
                blame_config: Some(RawBlameRegenerationConfig {
                    filesize_limit: Some(100),
                }),
                ..Default::default()
            }),
            "hgchangesets".to_owned() => readable(RawDerivedDataRegeneration {
                hg_changesets_config: Some(RawHgChangesetsRegenerationConfig {
                    set_committer_extra: Some(true),
                }),
                ..Default::default()
            }),
            "git_delta_manifests_v2".to_owned() => readable(RawDerivedDataRegeneration {
                git_delta_manifest_v2_config: Some(RawGitDeltaManifestV2RegenerationConfig {
                    max_inlined_object_size: Some(20),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            // Settings of a regeneration that isn't on don't apply.
            "inferred_copy_from".to_owned() => RawDerivedTypeSettings {
                regenerations: Some(btreemap! {
                    "r1".to_owned() => RawDerivedDataRegeneration {
                        inferred_copy_from_config: Some(RawInferredCopyFromRegenerationConfig {
                            max_num_changed_files: Some(1),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                }),
                ..Default::default()
            },
        })?;
        for config in converted.available_configs.values() {
            assert_eq!(config.blame_v2_filesize_limit, Some(100));
            assert_eq!(
                config.blame_v3_filesize_limit, None,
                "blame v3 has its own limit"
            );
            assert!(config.hg_set_committer_extra);
            assert_eq!(
                config.git_delta_manifest_v2_config,
                Some(GitDeltaManifestV2Config {
                    max_inlined_object_size: 20,
                    ..GIT_DELTA_MANIFEST_V2
                }),
                "unset fields take the defaults"
            );
            assert_eq!(config.inferred_copy_from_config, Some(inferred_copy_from()));
        }
        Ok(())
    }

    #[mononoke::test]
    fn test_invalid_regeneration_settings() {
        let message = format!(
            "{:#}",
            convert_derived_data_states(btreemap! {
                "unodes".to_owned() => RawDerivedTypeSettings {
                    regenerations: Some(btreemap! {
                        "r2".to_owned() => RawDerivedDataRegeneration {
                            blame_config: Some(RawBlameRegenerationConfig::default()),
                            ..Default::default()
                        },
                    }),
                    ..Default::default()
                },
            })
            .expect_err("unodes has no blame settings, even in a regeneration that is OFF")
        );
        assert!(
            message.contains("unodes r2 sets blame_config, which only blame and blame_v3 may set"),
            "{message}"
        );
    }

    #[mononoke::test]
    fn test_types_form_xdb_shards() {
        let mut config = DerivedDataConfig {
            available_configs: [
                (
                    DERIVED_DATA_DEFAULT_CONFIG,
                    DerivedDataTypesConfig::default(),
                ),
                ("named", DerivedDataTypesConfig::default()),
            ]
            .into_iter()
            .map(|(name, config)| (name.to_owned(), config))
            .collect(),
            ..Default::default()
        };
        set_types_form_xdb_shards(&mut config, 15);
        assert_eq!(
            config.available_configs[DERIVED_DATA_DEFAULT_CONFIG].xdb_mapping_shard_ids,
            [
                (DerivableType::HistoryManifests, 0),
                (DerivableType::BlameV3, 1),
                (DerivableType::FastlogV2, 2),
            ]
            .into()
        );
        assert!(
            config.available_configs["named"]
                .xdb_mapping_shard_ids
                .is_empty(),
            "a config written by name sets its own shards"
        );
        set_types_form_xdb_shards(&mut config, 1);
        assert!(
            config.available_configs[DERIVED_DATA_DEFAULT_CONFIG]
                .xdb_mapping_shard_ids
                .values()
                .all(|shard| *shard == 0),
            "an unsharded mapping has only shard 0"
        );
    }

    /// A state this binary doesn't know is OFF, so a repo using a newer state
    /// still loads.
    #[mononoke::test]
    fn test_unknown_state_is_off() -> Result<()> {
        let converted = convert_derived_data_states(btreemap! {
            "unodes".to_owned() => settings(&[("r1", RawDerivedDataState::ENABLED)]),
            "fastlog".to_owned() => settings(&[("r1", RawDerivedDataState(7))]),
        })?;
        for config in converted.available_configs.values() {
            assert_eq!(
                sorted(&config.types),
                vec![DerivableType::Unodes],
                "fastlog r1 is OFF"
            );
        }

        // An unknown state on a dependency doesn't stop its dependents loading.
        let converted = convert_derived_data_states(btreemap! {
            "unodes".to_owned() => settings(&[("r1", RawDerivedDataState(7))]),
            "fastlog".to_owned() => settings(&[("r1", RawDerivedDataState::ENABLED)]),
        })?;
        assert_eq!(
            sorted(&converted.available_configs[DERIVED_DATA_DEFAULT_CONFIG].types),
            vec![DerivableType::Fastlog],
            "unodes r1 is OFF, and fastlog still loads"
        );
        Ok(())
    }

    #[mononoke::test]
    fn test_frozen() -> Result<()> {
        // Read by default but never derived here, so the types it depends on
        // needn't be on.
        let converted = convert_derived_data_states(btreemap! {
            "unodes".to_owned() => settings(&[("r1", RawDerivedDataState::ENABLED)]),
            "hgchangesets".to_owned() => settings(&[("r1", RawDerivedDataState::FROZEN)]),
            "filenodes".to_owned() => settings(&[("r1", RawDerivedDataState::FROZEN)]),
        })?;
        let enabled = &converted.available_configs[&converted.enabled_config_name];
        let frozen = HashSet::from([DerivableType::FileNodes, DerivableType::HgChangesets]);
        assert_eq!(
            sorted(&enabled.types),
            sorted(&HashSet::from([
                DerivableType::FileNodes,
                DerivableType::HgChangesets,
                DerivableType::Unodes,
            ]))
        );
        assert_eq!(sorted(&enabled.frozen_types), sorted(&frozen));
        assert_eq!(
            enabled.derived_types().collect::<Vec<_>>(),
            vec![DerivableType::Unodes]
        );
        assert_eq!(
            sorted(&converted.available_configs[DERIVED_DATA_AVAILABLE_CONFIG].types),
            vec![DerivableType::Unodes],
            "FROZEN types aren't derived on request"
        );
        assert!(converted.extra_types_available_for_read.is_empty());

        let error = convert_derived_data_states(btreemap! {
            "hgchangesets".to_owned() => settings(&[("r1", RawDerivedDataState::FROZEN)]),
            "filenodes".to_owned() => settings(&[("r1", RawDerivedDataState::ENABLED)]),
        })
        .expect_err("filenodes is derived from Hg changesets");
        let message = format!("{error:#}");
        assert!(
            message.contains("filenodes is ENABLED, so its dependency hgchangesets must be")
                && message.contains("not FROZEN"),
            "{message}"
        );
        Ok(())
    }

    #[mononoke::test]
    fn test_invalid_states() {
        let error = |types| {
            format!(
                "{:#}",
                convert_derived_data_states(types).expect_err("invalid")
            )
        };

        let message = error(btreemap! {
            "unodes".to_owned() => settings(&[
                ("r1", RawDerivedDataState::ENABLED),
                ("r2", RawDerivedDataState::AVAILABLE),
            ]),
        });
        assert!(
            message.contains("more than one regeneration on"),
            "{message}"
        );

        for name in ["r0", "r03", "R3", "3", "r"] {
            let message = error(btreemap! {
                "unodes".to_owned() => settings(&[(name, RawDerivedDataState::ENABLED)]),
            });
            assert!(
                message.contains(&format!("unodes has {name:?}, which is not a regeneration")),
                "{message}"
            );
        }

        let message = error(btreemap! {
            "fastlog".to_owned() => RawDerivedTypeSettings {
                regenerations: Some(btreemap! {
                    "r1".to_owned() => regeneration(RawDerivedDataState::ENABLED, &[("blame", "r1")]),
                }),
                ..Default::default()
            },
        });
        assert!(
            message
                .contains("fastlog r1 is derived from blame, which is not one of its dependencies"),
            "{message}"
        );

        let message = error(btreemap! {
            "fastlog".to_owned() => RawDerivedTypeSettings {
                regenerations: Some(btreemap! {
                    "r1".to_owned() => regeneration(RawDerivedDataState::ENABLED, &[("unodes", "2")]),
                }),
                ..Default::default()
            },
        });
        assert!(
            message
                .contains("fastlog r1 is derived from unodes \"2\", which is not a regeneration"),
            "{message}"
        );

        let message = error(btreemap! {
            "unodes".to_owned() => settings(&[("r2", RawDerivedDataState::ENABLED)]),
            "fastlog".to_owned() => settings(&[("r1", RawDerivedDataState::ENABLED)]),
        });
        assert!(
            message.contains("fastlog r1 is derived from unodes r1, but r2 is the one on"),
            "{message}"
        );

        let message = error(btreemap! {
            "blame".to_owned() => settings(&[("r1", RawDerivedDataState::ENABLED)]),
            "unodes".to_owned() => settings(&[("r1", RawDerivedDataState::AVAILABLE)]),
        });
        assert!(
            message.contains(
                "blame is ENABLED, so its dependency unodes must be ENABLED, not AVAILABLE"
            ),
            "{message}"
        );

        let message = error(btreemap! {
            "blame".to_owned() => settings(&[("r1", RawDerivedDataState::AVAILABLE)]),
        });
        assert!(
            message.contains("must be BACKFILL, SHADOW, AVAILABLE, DERIVED or ENABLED, not OFF"),
            "{message}"
        );
    }
}
