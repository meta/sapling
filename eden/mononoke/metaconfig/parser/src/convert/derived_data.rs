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

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use anyhow::ensure;
use metaconfig_types::DEFAULT_GIT_DELTA_MANIFEST_V2_CONFIG as GIT_DELTA_MANIFEST_V2;
use metaconfig_types::DEFAULT_GIT_DELTA_MANIFEST_V3_CONFIG as GIT_DELTA_MANIFEST_V3;
use metaconfig_types::DERIVED_DATA_AVAILABLE_CONFIG;
use metaconfig_types::DERIVED_DATA_DEFAULT_CONFIG;
use metaconfig_types::DerivedDataReads as Reads;
use metaconfig_types::DerivedDataState as State;
use metaconfig_types::DerivedDataTypesConfig;
use metaconfig_types::GitDeltaManifestV2Config;
use metaconfig_types::GitDeltaManifestV3Config;
use metaconfig_types::GitDeltaManifestVersion;
use metaconfig_types::InferredCopyFromConfig;
use metaconfig_types::RegenerationConfig;
use metaconfig_types::RegenerationInputs;
use metaconfig_types::RegenerationSettings;
use metaconfig_types::TypeSettings;
use metaconfig_types::default_inferred_copy_from_config as inferred_copy_from;
use mononoke_types::DerivableType;
use mononoke_types::DerivedDataRegeneration;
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

/// A regeneration's state; OFF regenerations, and ones in a state this binary
/// doesn't know, are left out.
fn regeneration_state(
    name: &str,
    regeneration_name: &str,
    state: RawDerivedDataState,
) -> Option<State> {
    Some(match state {
        RawDerivedDataState::OFF => return None,
        RawDerivedDataState::BACKFILL => State::Backfill,
        RawDerivedDataState::SHADOW => State::Shadow,
        RawDerivedDataState::READABLE => State::Readable,
        RawDerivedDataState::AVAILABLE => State::Available,
        RawDerivedDataState::DERIVED => State::Derived,
        RawDerivedDataState::FROZEN => State::Frozen,
        RawDerivedDataState::ENABLED => State::Enabled,
        unknown => {
            // As for unknown types: a state added after this binary was built
            // needn't stop the repo loading.
            tracing::error!(
                "Treating {name} {regeneration_name} as OFF: its state {unknown:?} is unknown to this binary"
            );
            return None;
        }
    })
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

/// The parts of a derived data config that its types decide.
#[derive(Debug, Default)]
pub(crate) struct TypeConfigs {
    pub enabled_config_name: String,
    pub available_configs: HashMap<String, DerivedDataTypesConfig>,
    pub extra_types_available_for_read: HashSet<DerivableType>,
    pub wbc_excluded_types: HashSet<DerivableType>,
    pub regeneration_config: Option<RegenerationConfig>,
    /// Types with a regeneration in a state this binary doesn't know and none on
    /// in a known state, which it reads as OFF.
    pub unknown_states: HashSet<DerivableType>,
}

/// Converts derived-data states into the regenerations and two named configs, for
/// requests that name a config: types in the enabled config (FROZEN and
/// ENABLED), and types derived on request. A named config has one regeneration
/// of each type, its readers' regeneration (`read_regenerations`), with its
/// settings.
pub(crate) fn convert_derived_data_states(
    types: BTreeMap<String, RawDerivedTypeSettings>,
) -> Result<TypeConfigs> {
    let mut base = DerivedDataTypesConfig {
        git_delta_manifest_v2_config: Some(GIT_DELTA_MANIFEST_V2),
        git_delta_manifest_v3_config: Some(GIT_DELTA_MANIFEST_V3),
        inferred_copy_from_config: Some(inferred_copy_from()),
        ..Default::default()
    };
    let mut regenerations = BTreeMap::new();
    let mut inputs = RegenerationInputs::default();
    let mut settings_by_regeneration = BTreeMap::new();
    let mut unknown_states = HashSet::new();
    let mut wbc_excluded = HashSet::new();
    for (name, settings) in types {
        let Ok(derivable_type) = DerivableType::from_name(&name) else {
            // As for named configs: a type this binary doesn't know yet can't be
            // derived by it, and needn't stop the repo loading.
            tracing::error!("Ignoring derived data type {name:?}: unknown to this binary");
            continue;
        };
        for (regeneration_name, regeneration) in settings.regenerations.iter().flatten() {
            let number = regeneration_number(regeneration_name).with_context(|| {
                format!(
                    "{name} has {regeneration_name:?}, which is not a regeneration: write r1, r2, ..."
                )
            })?;
            let regeneration_settings =
                regeneration_settings(derivable_type, regeneration_name, regeneration)?;
            // A regeneration without a state is OFF.
            let raw_state = regeneration.state.unwrap_or(RawDerivedDataState::OFF);
            let Some(state) = regeneration_state(&name, regeneration_name, raw_state) else {
                if raw_state != RawDerivedDataState::OFF
                    && let Ok(regeneration) =
                        DerivedDataRegeneration::try_new(derivable_type, number)
                {
                    unknown_states.insert(regeneration);
                }
                continue;
            };
            let regeneration_inputs =
                regeneration_inputs(derivable_type, regeneration_name, regeneration)?;
            let regeneration = DerivedDataRegeneration::try_new(derivable_type, number)?;
            regenerations.insert(regeneration, state);
            inputs.insert(regeneration, regeneration_inputs);
            settings_by_regeneration.insert(regeneration, regeneration_settings);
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
    check_dependencies(&regenerations, &inputs, &unknown_states)?;

    let read = read_regenerations(&regenerations);
    check_read_dependencies(&read, &inputs)?;
    for (regeneration, _) in read.values() {
        base.use_regeneration(*regeneration, &settings_by_regeneration);
    }
    // Git delta manifests are read from v3 when every reader reads it, else from v2.
    if read
        .get(&DerivableType::GitDeltaManifestsV3)
        .is_some_and(|(_, state)| state.reads() == Reads::Served)
    {
        base.git_delta_manifest_version = GitDeltaManifestVersion::V3;
    }

    let types_where = |keep: fn(State) -> bool| {
        read.iter()
            .filter(move |(_, (_, state))| keep(*state))
            .map(|(derivable_type, _)| *derivable_type)
    };
    let enabled = DerivedDataTypesConfig {
        types: types_where(State::in_enabled_config).collect(),
        frozen_types: types_where(|state| state == State::Frozen).collect(),
        ..base.clone()
    };
    let available = DerivedDataTypesConfig {
        types: types_where(State::derived_on_request).collect(),
        ..base
    };
    let unknown_types: HashSet<DerivableType> = unknown_states
        .iter()
        .map(|regeneration| regeneration.derivable_type())
        .filter(|derivable_type| {
            !regenerations
                .keys()
                .any(|regeneration| regeneration.derivable_type() == *derivable_type)
        })
        .collect();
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
        regeneration_config: Some(RegenerationConfig {
            states: regenerations,
            inputs,
            settings: settings_by_regeneration,
        }),
        unknown_states: unknown_types,
    })
}

/// Each type's readers' regeneration: the one read the most, then derived the most,
/// then the newest.
fn read_regenerations(
    regenerations: &BTreeMap<DerivedDataRegeneration, State>,
) -> BTreeMap<DerivableType, (DerivedDataRegeneration, State)> {
    let mut read: BTreeMap<DerivableType, (DerivedDataRegeneration, State)> = BTreeMap::new();
    for (regeneration, state) in regenerations {
        let better =
            read.get(&regeneration.derivable_type())
                .is_none_or(|(current, current_state)| {
                    (state.reads(), state.derivation(), regeneration.number())
                        > (
                            current_state.reads(),
                            current_state.derivation(),
                            current.number(),
                        )
                });
        if better {
            read.insert(regeneration.derivable_type(), (*regeneration, *state));
        }
    }
    read
}

/// The regenerations each regeneration is derived from must be derived at least
/// as much as it is, and be in the enabled config if it is
/// (`DerivedDataState::may_derive_from`). One in a state this binary doesn't know
/// isn't checked, so the repo still loads.
fn check_dependencies(
    regenerations: &BTreeMap<DerivedDataRegeneration, State>,
    inputs: &RegenerationInputs,
    unknown_states: &HashSet<DerivedDataRegeneration>,
) -> Result<()> {
    for (regeneration, state) in regenerations {
        for dependency in inputs.dependencies(*regeneration)? {
            let dependency_state = regenerations.get(&dependency).copied();
            if dependency_state.is_none() && unknown_states.contains(&dependency) {
                tracing::error!(
                    "Not checking that {dependency} is derived enough for {regeneration}: its state is unknown to this binary"
                );
                continue;
            }
            ensure!(
                state.may_derive_from(dependency_state),
                "{regeneration} is {state}, so its dependency {dependency} must be {}, not {}",
                dependency_states(*state),
                dependency_state.map_or_else(|| "OFF".to_owned(), |state| state.to_string()),
            );
        }
    }
    Ok(())
}

/// The configs derive each type at the regeneration they read, so the
/// regenerations a read regeneration is derived from must be the ones read for
/// their types. One that nothing derives may be derived from any.
fn check_read_dependencies(
    read: &BTreeMap<DerivableType, (DerivedDataRegeneration, State)>,
    inputs: &RegenerationInputs,
) -> Result<()> {
    for (regeneration, state) in read.values() {
        if !state.derived_on_request() {
            continue;
        }
        for dependency in inputs.dependencies(*regeneration)? {
            if let Some((read_dependency, _)) = read.get(&dependency.derivable_type()) {
                ensure!(
                    *read_dependency == dependency,
                    "{regeneration} is derived from {dependency}, but the configs read {read_dependency}"
                );
            }
        }
    }
    Ok(())
}

/// The states a dependency of a regeneration in `state` may be in, for errors.
fn dependency_states(state: State) -> String {
    let names: Vec<String> = State::ALL
        .into_iter()
        .filter(|dependency| state.may_derive_from(Some(*dependency)))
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

    /// Several regenerations of a type can be on at once. Named configs use the
    /// readers' regeneration; the regenerations keep them all.
    #[mononoke::test]
    fn test_regenerations() -> Result<()> {
        let converted = convert_derived_data_states(btreemap! {
            "history_manifests".to_owned() => settings(&[
                ("r1", RawDerivedDataState::ENABLED),
                ("r2", RawDerivedDataState::DERIVED),
            ]),
            "blame_v3".to_owned() => settings(&[
                ("r1", RawDerivedDataState::ENABLED),
                ("r2", RawDerivedDataState::DERIVED),
            ]),
            "unodes".to_owned() => settings(&[
                ("r1", RawDerivedDataState::DERIVED),
                ("r3", RawDerivedDataState::ENABLED),
            ]),
        })?;
        let regeneration = |derivable_type, number| {
            DerivedDataRegeneration::try_new(derivable_type, number).unwrap()
        };
        let regenerations = converted
            .regeneration_config
            .as_ref()
            .expect("written as states");
        assert_eq!(regenerations.inputs, RegenerationInputs::default());
        assert_eq!(
            regenerations.states,
            btreemap! {
                regeneration(DerivableType::Unodes, 1) => State::Derived,
                regeneration(DerivableType::Unodes, 3) => State::Enabled,
                regeneration(DerivableType::HistoryManifests, 1) => State::Enabled,
                regeneration(DerivableType::HistoryManifests, 2) => State::Derived,
                regeneration(DerivableType::BlameV3, 1) => State::Enabled,
                regeneration(DerivableType::BlameV3, 2) => State::Derived,
            }
        );
        let enabled = &converted.available_configs[&converted.enabled_config_name];
        assert_eq!(
            enabled.mapping_key_prefixes,
            [(DerivableType::Unodes, "r3.".to_owned())].into(),
            "readers use the ENABLED regenerations: unodes r3, and regeneration 1 of the others"
        );
        assert_eq!(enabled.regenerations, [(DerivableType::Unodes, 3)].into());
        Ok(())
    }

    /// A regeneration derived from another regeneration of a dependency names
    /// it; a dependency it doesn't name is derived from at r1.
    #[mononoke::test]
    fn test_regeneration_inputs() -> Result<()> {
        let converted = convert_derived_data_states(btreemap! {
            "history_manifests".to_owned() => settings(&[
                ("r1", RawDerivedDataState::ENABLED),
                ("r2", RawDerivedDataState::DERIVED),
            ]),
            "blame_v3".to_owned() => RawDerivedTypeSettings {
                regenerations: Some(btreemap! {
                    "r1".to_owned() => regeneration(RawDerivedDataState::ENABLED, &[]),
                    "r2".to_owned() => regeneration(
                        RawDerivedDataState::DERIVED,
                        // A type this binary doesn't know yet is ignored.
                        &[("history_manifests", "r2"), ("not_a_type_yet", "r1")],
                    ),
                    // The inputs of a regeneration that is OFF aren't checked.
                    "r3".to_owned() => regeneration(RawDerivedDataState::OFF, &[("fastlog", "r1")]),
                }),
                ..Default::default()
            },
        })?;
        let regeneration = |derivable_type, number| {
            DerivedDataRegeneration::try_new(derivable_type, number).unwrap()
        };
        let inputs = &converted
            .regeneration_config
            .as_ref()
            .expect("written as states")
            .inputs;
        assert_eq!(
            inputs.dependencies(regeneration(DerivableType::BlameV3, 2))?,
            vec![regeneration(DerivableType::HistoryManifests, 2)]
        );
        assert_eq!(
            inputs.dependencies(regeneration(DerivableType::BlameV3, 1))?,
            vec![regeneration(DerivableType::HistoryManifests, 1)]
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

        // But a regeneration derived from one in an unknown state, while another
        // regeneration of that type is read, would derive from the read one.
        let err = convert_derived_data_states(btreemap! {
            "unodes".to_owned() => settings(&[
                ("r1", RawDerivedDataState::ENABLED),
                ("r2", RawDerivedDataState(7)),
            ]),
            "fastlog".to_owned() => RawDerivedTypeSettings {
                regenerations: Some(btreemap! {
                    "r1".to_owned() => regeneration(RawDerivedDataState::ENABLED, &[("unodes", "r2")]),
                }),
                ..Default::default()
            },
        })
        .expect_err("fastlog r1 would derive from unodes r1");
        assert!(
            format!("{err:#}").contains("but the configs read"),
            "{err:#}"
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
            "hgchangesets".to_owned() => settings(&[("r2", RawDerivedDataState::ENABLED)]),
        });
        assert!(message.contains("commit identity"), "{message}");

        let message = error(btreemap! {
            "history_manifests".to_owned() => settings(&[("r1", RawDerivedDataState::AVAILABLE)]),
            "blame_v3".to_owned() => settings(&[
                ("r1", RawDerivedDataState::AVAILABLE),
                ("r2", RawDerivedDataState::DERIVED),
            ]),
        });
        assert!(
            message.contains(
                "blame_v3 r2 is DERIVED, so its dependency history_manifests must be SHADOW, DERIVED or ENABLED, not AVAILABLE"
            ),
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
            "unodes".to_owned() => settings(&[
                ("r1", RawDerivedDataState::ENABLED),
                ("r2", RawDerivedDataState::ENABLED),
            ]),
            "blame".to_owned() => settings(&[("r1", RawDerivedDataState::ENABLED)]),
        });
        assert!(
            message.contains("blame is derived from unodes, but the configs read unodes r2"),
            "{message}"
        );

        let message = error(btreemap! {
            "blame".to_owned() => settings(&[("r1", RawDerivedDataState::AVAILABLE)]),
        });
        assert!(
            message.contains("must be BACKFILL, SHADOW, AVAILABLE, DERIVED or ENABLED, not OFF"),
            "{message}"
        );

        for name in ["r0", "r03", "R3", "3"] {
            let message = error(btreemap! {
                "unodes".to_owned() => settings(&[(name, RawDerivedDataState::ENABLED)]),
            });
            assert!(
                message.contains(&format!("unodes has {name:?}, which is not a regeneration")),
                "{message}"
            );
        }

        // The regeneration a dependent names must be on, and derived at least as
        // much as the dependent.
        let message = error(btreemap! {
            "history_manifests".to_owned() => settings(&[("r1", RawDerivedDataState::ENABLED)]),
            "blame_v3".to_owned() => RawDerivedTypeSettings {
                regenerations: Some(btreemap! {
                    "r2".to_owned() => regeneration(
                        RawDerivedDataState::BACKFILL,
                        &[("history_manifests", "r2")],
                    ),
                }),
                ..Default::default()
            },
        });
        assert!(
            message.contains(
                "blame_v3 r2 is BACKFILL, so its dependency history_manifests r2 must be"
            ),
            "{message}"
        );

        let message = error(btreemap! {
            "blame_v3".to_owned() => RawDerivedTypeSettings {
                regenerations: Some(btreemap! {
                    "r1".to_owned() => regeneration(RawDerivedDataState::ENABLED, &[("unodes", "r2")]),
                }),
                ..Default::default()
            },
        });
        assert!(
            message.contains(
                "blame_v3 r1 is derived from unodes, which is not one of its dependencies"
            ),
            "{message}"
        );

        // Readers read history_manifests r2, but blame_v3 r1 is derived from r1.
        let message = error(btreemap! {
            "history_manifests".to_owned() => settings(&[
                ("r1", RawDerivedDataState::ENABLED),
                ("r2", RawDerivedDataState::ENABLED),
            ]),
            "blame_v3".to_owned() => settings(&[("r1", RawDerivedDataState::ENABLED)]),
        });
        assert!(
            message.contains(
                "blame_v3 is derived from history_manifests, but the configs read history_manifests r2"
            ),
            "{message}"
        );

        // Nothing derives a FROZEN regeneration, so it may stay read.
        convert_derived_data_states(btreemap! {
            "history_manifests".to_owned() => settings(&[
                ("r1", RawDerivedDataState::DERIVED),
                ("r2", RawDerivedDataState::ENABLED),
            ]),
            "blame_v3".to_owned() => settings(&[("r1", RawDerivedDataState::FROZEN)]),
        })
        .expect("blame_v3 r1 is never derived");
    }
}
