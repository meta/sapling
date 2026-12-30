/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! `mononoke_admin config convert`: rewrite repo specs' hooks and derived data
//! config into the forms that layer, checking that every service of the
//! deployment that serves each repo still loads an equivalent config.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::fmt::Debug;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use bookmarks::BookmarkKey;
use clap::Parser;
use hooks::typed_options_as_json;
use metaconfig_parser::ConfigFor;
use metaconfig_parser::Presets;
use metaconfig_parser::parse_repo_spec;
use metaconfig_parser::resolve_repo_config_with_provenance;
use metaconfig_types::BookmarkOrRegex;
use metaconfig_types::BookmarkParams;
use metaconfig_types::BookmarkPattern;
use metaconfig_types::DEFAULT_GIT_DELTA_MANIFEST_V2_CONFIG;
use metaconfig_types::DEFAULT_GIT_DELTA_MANIFEST_V3_CONFIG;
use metaconfig_types::DERIVED_DATA_AVAILABLE_CONFIG;
use metaconfig_types::DERIVED_DATA_DEFAULT_CONFIG;
use metaconfig_types::DerivedDataConfig;
use metaconfig_types::DerivedDataTypesConfig;
use metaconfig_types::HookConfig;
use metaconfig_types::HookParams;
use metaconfig_types::RepoConfig;
use metaconfig_types::ShardedService;
use metaconfig_types::default_inferred_copy_from_config;
use mononoke_app::MononokeApp;
use mononoke_types::DerivableType;
use mononoke_types::DerivedDataRegeneration;
use regex_syntax::hir::Class;
use regex_syntax::hir::Hir;
use regex_syntax::hir::HirKind;
use regex_syntax::hir::Literal;
use repos::MononokeService;
use repos::RawBlameRegenerationConfig;
use repos::RawBookmarkConfig;
use repos::RawBookmarkMatcher;
use repos::RawBookmarkRule;
use repos::RawDerivedDataConfig;
use repos::RawDerivedDataRegeneration;
use repos::RawDerivedDataState;
use repos::RawDerivedDataTypesConfig;
use repos::RawDerivedTypeSettings;
use repos::RawGitDeltaManifestV2RegenerationConfig;
use repos::RawGitDeltaManifestV3RegenerationConfig;
use repos::RawHgChangesetsRegenerationConfig;
use repos::RawHookBypassActor;
use repos::RawHookBypassCondition;
use repos::RawHookConfig;
use repos::RawHookDefinition;
use repos::RawInferredCopyFromRegenerationConfig;
use repos::RawLoadingConfig;
use repos::RawMetadataCacheConfig;
use repos::RawMetadataCacheUpdateMode;
use repos::RawPerServiceBool;
use repos::RawRepoConfig;
use repos::RawServiceBools;
use repos::RawShardedService;
use repos::RawStorageConfig;
use repos::RepoSpec;
use serde::Serialize;
use serde_json::Value;

use super::deployment_specs::DeploymentSpecs;
use super::strip_nulls;

#[derive(Parser)]
pub struct ConvertArgs {
    /// The repos to convert.
    #[clap(long, required_unless_present = "all")]
    repo: Vec<String>,

    /// Convert every repo of the deployment.
    #[clap(long, conflicts_with = "repo")]
    all: bool,

    /// Print one JSON object per repo instead of a summary.
    #[clap(long)]
    json: bool,

    /// Leave derived data in the `types` form alone, dropping the named configs
    /// of specs that set both. Use it once every repo uses `_default`
    /// (`scm/mononoke:derived_data_migration_configs`); until then, `types` is
    /// added beside the named configs.
    #[clap(long)]
    drop_named_configs: bool,

    /// Also fold tier overrides into per-service settings, checking each
    /// service of the deployment that serves the repo instead of each tier.
    #[clap(long)]
    per_service: bool,
}

/// The outcome for one repo.
#[derive(Serialize)]
struct Outcome {
    repo: String,
    config_path: String,
    /// The converted spec, if every service loads an equivalent config from it.
    spec: Option<Value>,
    /// What was converted.
    converted: Vec<String>,
    /// Why the converted spec is not equivalent.
    problems: Vec<String>,
}

/// Bookmarks every check tries, beside those the config names.
const SAMPLE_BOOKMARKS: &[&str] = &[
    "master",
    "main",
    "heads/main",
    "heads/master",
    "release",
    "releases/v1",
    "import/x",
    "scratch/x",
    "heads/scratch/x",
    "users/x/scratch/y",
    "x/scratch",
    "tags/v1",
    "fbcode/warm",
    "mononoke_commit_throughput_test",
    "x",
];

pub async fn run(app: MononokeApp, args: ConvertArgs) -> Result<()> {
    let configs = app.configs();
    let specs = DeploymentSpecs::new(&configs, "convert")?;
    let storage = specs.storage();
    let repos = specs.select(&args.repo, args.all)?;

    let (mut converted, mut unchanged, mut not_converted) = (0usize, 0usize, 0usize);
    for repo in repos {
        let outcome = (|| -> Result<Outcome> {
            let (config_path, spec) = specs.spec(repo)?;
            let services = specs.services(repo)?;
            convert(
                &spec,
                &config_path,
                &services,
                args.per_service,
                &storage,
                specs.deployment.presets.as_ref(),
                args.drop_named_configs,
            )
        })()
        .unwrap_or_else(|err| Outcome {
            repo: repo.repo_name.clone(),
            config_path: String::new(),
            spec: None,
            converted: Vec::new(),
            problems: vec![format!("{err:#}")],
        });
        if outcome.spec.is_some() {
            converted += 1;
        } else if outcome.problems.is_empty() {
            unchanged += 1;
        } else {
            not_converted += 1;
        }
        if args.json {
            println!("{}", serde_json::to_string(&outcome)?);
        } else if outcome.spec.is_some() {
            println!(
                "{}: converted {}",
                outcome.repo,
                outcome.converted.join(", ")
            );
        } else if outcome.problems.is_empty() {
            println!("{}: nothing to convert", outcome.repo);
        } else {
            println!(
                "{}: not converted ({})",
                outcome.repo,
                outcome.problems.join("; ")
            );
        }
    }
    if !args.json {
        println!(
            "Converted {converted} specs; {unchanged} had nothing to convert; {not_converted} not converted"
        );
    }
    Ok(())
}

/// Converts a spec's hooks and derived data, and with `per_service` also folds
/// its tier overrides into per-service settings, then checks every service
/// (with `per_service`) or every tier (without) loads an equivalent config.
fn convert(
    spec: &RepoSpec,
    config_path: &str,
    services: &[(MononokeService, String)],
    per_service: bool,
    storage: &HashMap<String, RawStorageConfig>,
    presets: Option<&Presets>,
    drop_named_configs: bool,
) -> Result<Outcome> {
    let mut outcome = Outcome {
        repo: spec.repo_name.clone(),
        config_path: config_path.to_owned(),
        spec: None,
        converted: Vec::new(),
        problems: Vec::new(),
    };
    let mut candidate = spec.clone();
    let mut layers: Vec<(String, &mut RawRepoConfig)> = Vec::new();
    if let Some(config) = candidate.repo_config.as_mut() {
        layers.push(("spec".to_owned(), config));
    }
    for (tier, config) in candidate.tier_overrides.iter_mut().flatten() {
        layers.push((format!("tier {tier}"), config));
    }
    for (layer, config) in layers {
        if let Err(err) = convert_layer(config, &layer, drop_named_configs, &mut outcome.converted)
        {
            outcome.problems.push(format!("{layer}: {err:#}"));
        }
    }
    if per_service {
        match fold_tier_overrides(&mut candidate, services, presets) {
            Ok(folded) => outcome.converted.extend(folded),
            Err(err) => outcome.problems.push(format!("{err:#}")),
        }
        if let Some(config) = candidate.repo_config.as_mut() {
            match convert_loading(config) {
                Ok(converted) => outcome.converted.extend(converted),
                Err(err) => outcome.problems.push(format!("{err:#}")),
            }
        }
    }
    if outcome.converted.is_empty() || !outcome.problems.is_empty() {
        return Ok(outcome);
    }
    if services.is_empty() {
        outcome.problems.push(
            "no service of the deployment serves it, so nothing checks the conversion".to_owned(),
        );
        return Ok(outcome);
    }

    // Each service, or each distinct tier, loads the same config as before.
    let checks: Vec<(String, ConfigFor)> = if per_service {
        services
            .iter()
            .map(|(service, tier)| {
                (
                    format!("service {service}"),
                    ConfigFor {
                        tier: tier.clone(),
                        service: Some(*service),
                    },
                )
            })
            .collect()
    } else {
        services
            .iter()
            .map(|(_, tier)| tier)
            .collect::<BTreeSet<&String>>()
            .into_iter()
            .map(|tier| (format!("tier {tier}"), tier.into()))
            .collect()
    };
    for (name, config_for) in checks {
        let mut before = parse_repo_spec(spec.clone(), &config_for.tier, storage, presets)
            .with_context(|| format!("parsing the spec for {name}"))?;
        // What the repo loads once it uses `_default`.
        let types_only = parse_repo_spec(
            without_named_configs(&candidate),
            config_for.clone(),
            storage,
            presets,
        );
        match &types_only {
            Ok(after) => {
                // A service that doesn't preload or tail still sees the key and
                // the update modes its tier override left out, so compare what it
                // does with them.
                if per_service {
                    if preloaded_key(&before) == preloaded_key(after) {
                        // Only what decides the preloaded graph: the rest of
                        // the commit graph config is still compared.
                        let commit_graph = &after.commit_graph_config;
                        before.commit_graph_config.preload = commit_graph.preload;
                        before
                            .commit_graph_config
                            .preloaded_commit_graph_blobstore_key =
                            commit_graph.preloaded_commit_graph_blobstore_key.clone();
                    }
                    if tailed_categories(&before) == tailed_categories(after) {
                        before.metadata_cache_config = after.metadata_cache_config.clone();
                    }
                }
                outcome.problems.extend(
                    differences(&before, after)
                        .into_iter()
                        .map(|problem| format!("{name}: {problem}")),
                )
            }
            Err(err) => outcome
                .problems
                .push(format!("{name}: the converted spec fails to load: {err:#}")),
        }
        // What it loads until then, if it keeps its named configs.
        if drop_named_configs {
            continue;
        }
        match parse_repo_spec(candidate.clone(), config_for, storage, presets) {
            Ok(both)
                if without_generated_configs(&both.derived_data_config)
                    != without_generated_configs(&before.derived_data_config) =>
            {
                outcome.problems.push(format!(
                    "{name}: beside the named configs, the derived data config changes"
                ))
            }
            Ok(both) => {
                // With `scm/mononoke:derived_data_migration_configs` on, the
                // repo uses the `types` form. A spec without its named configs
                // that fails to load is reported above.
                if let Ok(types_only) = &types_only
                    && !types_form_matches(
                        &both.derived_data_config,
                        &types_only.derived_data_config,
                    )
                {
                    outcome.problems.push(format!(
                        "{name}: with the migration knob on, the derived data config differs \
                         from the spec without its named configs"
                    ))
                }
            }
            Err(err) => outcome
                .problems
                .push(format!("{name}: the converted spec fails to load: {err:#}")),
        }
    }
    if outcome.problems.is_empty() {
        let mut value = serde_json::to_value(&candidate)?;
        strip_nulls(&mut value);
        outcome.spec = Some(value);
    }
    Ok(outcome)
}

/// Folds `spec`'s tier overrides into its own config, as the per-service
/// settings each service of `services` needs. Returns what it folded.
fn fold_tier_overrides(
    spec: &mut RepoSpec,
    services: &[(MononokeService, String)],
    presets: Option<&Presets>,
) -> Result<Vec<String>> {
    let mut folded = Vec::new();
    // What a service without an override sees: the spec layered over its preset.
    let without_overrides = RepoSpec {
        tier_overrides: None,
        ..spec.clone()
    };
    let mut shared = serde_json::to_value(
        resolve_repo_config_with_provenance(&without_overrides, "", presets)?.value,
    )?;
    strip_nulls(&mut shared);
    let overrides = spec.tier_overrides.take().unwrap_or_default();
    if let Some(tier) = overrides
        .keys()
        .find(|tier| !services.iter().any(|(_, served)| served == *tier))
    {
        bail!("tier {tier} has an override but no service in the deployment that serves the repo");
    }
    let mut base = serde_json::to_value(spec.repo_config.take().unwrap_or_default())?;
    strip_nulls(&mut base);
    let overrides: BTreeMap<String, Value> = overrides
        .into_iter()
        .map(|(tier, config)| {
            let mut value = serde_json::to_value(config)?;
            strip_nulls(&mut value);
            Ok((tier, value))
        })
        .collect::<Result<_>>()?;
    // What each service sees of `field`: its tier's override, else the shared
    // value.
    let effective = |field: &str| -> Vec<(MononokeService, Option<Value>)> {
        services
            .iter()
            .map(|(service, tier)| {
                let value = overrides
                    .get(tier)
                    .and_then(|config| config.get(field))
                    .or_else(|| shared.get(field))
                    .cloned();
                (*service, value)
            })
            .collect()
    };
    let fields: BTreeSet<String> = overrides
        .values()
        .filter_map(Value::as_object)
        .flat_map(|config| config.keys().cloned())
        .collect();
    let mut updates: Vec<(String, Option<Value>)> = Vec::new();

    // Bookmark rules and hook definitions go together: every service must see
    // the same ones.
    if fields.contains("bookmark_rules") || fields.contains("hook_definitions") {
        let rules = effective("bookmark_rules");
        let definitions = effective("hook_definitions");
        let applied: Vec<(MononokeService, (Option<Value>, Option<Value>))> = rules
            .into_iter()
            .zip(definitions)
            .map(|((service, rules), (_, definitions))| (service, (rules, definitions)))
            .collect();
        let empty = |rules: &Option<Value>| {
            rules
                .as_ref()
                .and_then(Value::as_object)
                .is_none_or(|rules| rules.is_empty())
        };
        let applying: BTreeSet<String> = applied
            .iter()
            .filter(|(_, (rules, _))| !empty(rules))
            .map(|(_, value)| serde_json::to_string(value).unwrap_or_default())
            .collect();
        if applying.len() > 1 {
            bail!("services apply different bookmark rules");
        }
        if !applying.is_empty() && applied.iter().any(|(_, (rules, _))| empty(rules)) {
            bail!("only some services apply bookmark rules");
        }
        if let Some((_, (rules, definitions))) =
            applied.iter().find(|(_, (rules, _))| !empty(rules))
        {
            updates.push(("bookmark_rules".to_owned(), rules.clone()));
            updates.push(("hook_definitions".to_owned(), definitions.clone()));
            folded.push("bookmark rules".to_owned());
        }
    }

    for field in &fields {
        if field == "bookmark_rules" || field == "hook_definitions" {
            continue;
        }
        let values = effective(field);
        let distinct: BTreeSet<String> = values
            .iter()
            .map(|(_, value)| serde_json::to_string(value).unwrap_or_default())
            .collect();
        if distinct.len() == 1 {
            updates.push((field.clone(), values[0].1.clone()));
            continue;
        }
        match field.as_str() {
            "infinitepush" => {
                let (common, by_service) = split_field(&values, "allow_writes")?;
                let others = shared
                    .pointer("/infinitepush/allow_writes")
                    .and_then(Value::as_bool)
                    .unwrap_or_default();
                let services: BTreeMap<MononokeService, bool> = by_service
                    .into_iter()
                    .map(|(service, value)| {
                        (service, value.and_then(|v| v.as_bool()).unwrap_or_default())
                    })
                    .filter(|(_, writes)| *writes != others)
                    .collect();
                let mut common = common.unwrap_or_else(|| Value::Object(Default::default()));
                common["allow_writes"] = Value::Bool(others);
                updates.push((field.clone(), Some(common)));
                updates.push((
                    "draft_writes".to_owned(),
                    Some(serde_json::to_value(RawPerServiceBool::per_service(
                        RawServiceBools {
                            others: Some(others),
                            services: Some(services),
                            ..Default::default()
                        },
                    ))?),
                ));
                folded.push("draft writes per service".to_owned());
            }
            "commit_graph_config" => {
                let (common, by_service) =
                    split_field(&values, "preloaded_commit_graph_blobstore_key")?;
                let keys: BTreeSet<String> = by_service
                    .iter()
                    .filter_map(|(_, key)| key.as_ref()?.as_str().map(str::to_owned))
                    .collect();
                let key = match keys.into_iter().collect::<Vec<_>>()[..] {
                    [ref key] => Value::String(key.clone()),
                    _ => bail!("services preload different commit graph keys"),
                };
                // Unset, `preload` is on for every service.
                let spec_preloads = shared
                    .pointer("/commit_graph_config/preloaded_commit_graph_blobstore_key")
                    .is_some();
                let services: BTreeMap<MononokeService, bool> = by_service
                    .iter()
                    .map(|(service, key)| (*service, key.is_some()))
                    .filter(|(_, preloads)| *preloads != spec_preloads)
                    .collect();
                let mut common = common.unwrap_or_else(|| Value::Object(Default::default()));
                common["preloaded_commit_graph_blobstore_key"] = key;
                common["preload"] =
                    serde_json::to_value(RawPerServiceBool::per_service(RawServiceBools {
                        others: (!spec_preloads).then_some(false),
                        services: Some(services),
                        ..Default::default()
                    }))?;
                updates.push((field.clone(), Some(common)));
                folded.push("commit graph preloading per service".to_owned());
            }
            "metadata_cache_config" => {
                updates.push((
                    field.clone(),
                    Some(serde_json::to_value(per_service_metadata_cache(values)?)?),
                ));
                folded.push("metadata cache tailing per service".to_owned());
            }
            _ => bail!("{field} differs by service"),
        }
    }

    let fields_object = base
        .as_object_mut()
        .context("a repo config serializes as an object")?;
    for (field, value) in updates {
        match value {
            Some(value) => fields_object.insert(field, value),
            None => fields_object.remove(&field),
        };
    }
    spec.repo_config = Some(serde_json::from_value(base)?);
    if !overrides.is_empty() {
        folded.push("tier overrides".to_owned());
    }
    Ok(folded)
}

/// Replaces `config`'s deep-sharding and lazy-loading maps with
/// `loading_config`'s `deep_sharded` and `lazy_loading`, which name the
/// services registered with ShardManager under each sharded service. Returns
/// what it converted.
fn convert_loading(config: &mut RawRepoConfig) -> Result<Vec<String>> {
    let mut converted = Vec::new();
    let mut loading = RawLoadingConfig::default();
    if let Some(deep) = config.deep_sharding_config.take() {
        loading.deep_sharded = services_on(deep.status, "deep sharding", &mut converted)?;
        converted.push("deep sharding per service".to_owned());
    }
    if let Some(lazy) = config.lazy_loading_config.take() {
        if lazy.unsharded == Some(true) {
            bail!("lazy loading without ShardManager has no per-service form");
        }
        loading.lazy_loading = services_on(
            lazy.sharded.unwrap_or_default(),
            "lazy loading",
            &mut converted,
        )?;
        converted.push("lazy loading per service".to_owned());
    }
    if loading.deep_sharded.is_some() || loading.lazy_loading.is_some() {
        config.loading_config = Some(loading);
    }
    Ok(converted)
}

/// The services registered under the sharded services `values` turns on, as a
/// per-service bool; unset when it turns none on.
fn services_on(
    values: BTreeMap<RawShardedService, bool>,
    what: &str,
    converted: &mut Vec<String>,
) -> Result<Option<RawPerServiceBool>> {
    let mut services = BTreeMap::new();
    for (sharded, on) in values {
        if !on {
            continue;
        }
        let registered = services_of_sharded(sharded)?;
        if registered.is_empty() {
            converted.push(format!("drops {what} for {sharded}, which no service uses"));
        }
        services.extend(registered.into_iter().map(|service| (service, true)));
    }
    Ok((!services.is_empty()).then(|| {
        RawPerServiceBool::per_service(RawServiceBools {
            services: Some(services),
            ..Default::default()
        })
    }))
}

/// The services that register with ShardManager as `sharded`.
fn services_of_sharded(sharded: RawShardedService) -> Result<Vec<MononokeService>> {
    use MononokeService as S;
    Ok(match sharded {
        RawShardedService::EDEN_API => vec![S::SLAPI_SERVER],
        RawShardedService::SOURCE_CONTROL_SERVICE => vec![S::SCS_SERVER],
        RawShardedService::DERIVED_DATA_SERVICE => vec![S::DERIVED_DATA_SERVICE],
        RawShardedService::LAND_SERVICE => vec![S::LAND_SERVICE],
        RawShardedService::DERIVATION_WORKER => vec![S::DERIVATION_WORKER],
        RawShardedService::LARGE_FILES_SERVICE => vec![S::LFS_SERVER, S::GIT_LFS_SERVER],
        RawShardedService::ASYNC_REQUESTS_WORKER => {
            vec![S::ASYNC_REQUESTS_WORKER, S::BACKFILL_WORKER]
        }
        RawShardedService::WALKER_SCRUB_ALL => vec![S::WALKER_SCRUB],
        RawShardedService::WALKER_VALIDATE_ALL => vec![S::WALKER_VALIDATE],
        RawShardedService::DERIVED_DATA_TAILER => vec![S::DERIVED_DATA_TAILER],
        RawShardedService::MONONOKE_GIT_SERVER => vec![S::GIT_SERVER],
        RawShardedService::REPO_METADATA_LOGGER => vec![S::REPO_METADATA_LOGGER],
        RawShardedService::BOOKMARK_SERVICE => vec![S::BOOKMARK_SERVICE],
        RawShardedService::DIFF_SERVICE => vec![S::DIFF_SERVICE],
        RawShardedService::DERIVATION_PIPELINE_TAILER => vec![S::DERIVATION_PIPELINE_TAILER],
        RawShardedService::DERIVATION_PIPELINE_WORKER => vec![S::DERIVATION_PIPELINE_WORKER],
        RawShardedService::P4_SYNC => vec![S::P4_SYNC],
        RawShardedService::ALIAS_VERIFY
        | RawShardedService::DRAFT_COMMIT_DELETION
        | RawShardedService::HG_SYNC
        | RawShardedService::HG_SYNC_BACKUP => vec![],
        other => bail!("unknown sharded service {other}"),
    })
}

/// The preloaded commit graph a job builds from, if any.
fn preloaded_key(config: &RepoConfig) -> Option<&str> {
    let commit_graph = &config.commit_graph_config;
    commit_graph
        .preload
        .then_some(commit_graph.preloaded_commit_graph_blobstore_key.as_deref())
        .flatten()
}

/// The tag and content-ref categories a job tails. Nothing reads the warm
/// bookmark cache's mode any more.
fn tailed_categories(config: &RepoConfig) -> (Option<String>, Option<String>) {
    match &config.metadata_cache_config {
        Some(cache) if cache.tailing => (
            cache.tags_scribe_category(),
            cache.content_refs_scribe_category(),
        ),
        _ => (None, None),
    }
}

/// One metadata cache config for every service in place of each service's
/// own: every tailing mode any service uses, tailed by the services that tail
/// the tag or content-ref categories. A service must tail all of those or
/// none.
fn per_service_metadata_cache(
    values: Vec<(MononokeService, Option<Value>)>,
) -> Result<RawMetadataCacheConfig> {
    let configs: Vec<(MononokeService, RawMetadataCacheConfig)> = values
        .into_iter()
        .filter_map(|(service, value)| Some((service, value?)))
        .map(|(service, value)| Ok((service, serde_json::from_value(value)?)))
        .collect::<Result<_>>()?;
    let merged = merged_tailing_modes(configs.iter().map(|(_, config)| config))?;
    let tailed = |config: &RawMetadataCacheConfig| {
        let tailing = |mode: &Option<RawMetadataCacheUpdateMode>| {
            mode.clone()
                .filter(|mode| matches!(mode, RawMetadataCacheUpdateMode::tailing(_)))
        };
        (
            tailing(&config.tags_update_mode),
            tailing(&config.content_refs_update_mode),
        )
    };
    let all = tailed(&merged);
    let mut services = BTreeMap::new();
    for (service, config) in &configs {
        match tailed(config) {
            (None, None) => {}
            modes if modes == all => {
                services.insert(*service, true);
            }
            _ => bail!("{service} tails only some of the metadata other services tail"),
        }
    }
    Ok(RawMetadataCacheConfig {
        tailing: (!services.is_empty()).then(|| {
            RawPerServiceBool::per_service(RawServiceBools {
                others: Some(false),
                services: Some(services),
                ..Default::default()
            })
        }),
        ..merged
    })
}

/// Every tailing mode in `configs`. Polling is the default, so only tailing
/// modes carry over.
fn merged_tailing_modes<'a>(
    configs: impl Iterator<Item = &'a RawMetadataCacheConfig> + Clone,
) -> Result<RawMetadataCacheConfig> {
    fn tailing(
        name: &str,
        modes: impl Iterator<Item = Option<RawMetadataCacheUpdateMode>>,
    ) -> Result<Option<RawMetadataCacheUpdateMode>> {
        let tailed: BTreeSet<String> = modes
            .flatten()
            .filter(|mode| matches!(mode, RawMetadataCacheUpdateMode::tailing(_)))
            .map(|mode| serde_json::to_string(&mode))
            .collect::<Result<_, _>>()?;
        match tailed.into_iter().collect::<Vec<_>>()[..] {
            [] => Ok(None),
            [ref mode] => Ok(Some(serde_json::from_str(mode)?)),
            _ => bail!("services tail different categories for {name}"),
        }
    }
    Ok(RawMetadataCacheConfig {
        wbc_update_mode: tailing(
            "wbc_update_mode",
            configs.clone().map(|config| config.wbc_update_mode.clone()),
        )?,
        tags_update_mode: tailing(
            "tags_update_mode",
            configs
                .clone()
                .map(|config| config.tags_update_mode.clone()),
        )?,
        content_refs_update_mode: tailing(
            "content_refs_update_mode",
            configs.map(|config| config.content_refs_update_mode.clone()),
        )?,
        ..Default::default()
    })
}

/// Splits each service's value of an object field into what every service
/// shares, which must agree, and each service's `key`.
fn split_field(
    values: &[(MononokeService, Option<Value>)],
    key: &str,
) -> Result<(Option<Value>, Vec<(MononokeService, Option<Value>)>)> {
    let mut shared: Option<Option<Value>> = None;
    let mut by_service = Vec::new();
    for (service, value) in values {
        let mut rest = value.clone();
        let own = rest
            .as_mut()
            .and_then(Value::as_object_mut)
            .and_then(|fields| fields.remove(key));
        match &shared {
            None => shared = Some(rest),
            Some(seen) if *seen == rest => {}
            Some(_) => bail!("fields other than {key} differ by service"),
        }
        by_service.push((*service, own));
    }
    Ok((shared.flatten(), by_service))
}

fn convert_layer(
    config: &mut RawRepoConfig,
    layer: &str,
    drop_named_configs: bool,
    converted: &mut Vec<String>,
) -> Result<()> {
    if config.hooks.is_some() || config.bookmarks.is_some() {
        let hooks = config.hooks.take().unwrap_or_default();
        let bookmarks = config.bookmarks.take().unwrap_or_default();
        converted.extend(
            hooks
                .iter()
                .filter(|hook| {
                    hook.config_json.is_some() && typed_config(hook) != HookConfig::default()
                })
                .map(|hook| {
                    format!(
                        "{layer} hook {} drops its typed options, which its config_json overrides",
                        hook.name
                    )
                }),
        );
        config.hook_definitions = Some(
            hooks
                .into_iter()
                .map(|hook| Ok((hook.name.clone(), hook_definition(hook)?)))
                .collect::<Result<_>>()?,
        );
        config.bookmark_rules = Some(bookmark_rules(bookmarks)?);
        converted.push(format!("{layer} hooks"));
    }
    if let Some(derived_data) = config.derived_data_config.as_mut()
        && has_named_configs(derived_data)
    {
        if derived_data.types.is_none() {
            let mut types = derived_data.clone();
            let frozen = convert_derived_data(&mut types)?;
            if !frozen.is_empty() {
                converted.push(format!(
                    "{layer} derived data: {} FROZEN, as a dependency isn't derived",
                    frozen.into_iter().collect::<Vec<_>>().join(", ")
                ));
            }
            if drop_named_configs {
                *derived_data = types;
                converted.push(format!("{layer} derived data"));
            } else {
                derived_data.types = types.types;
                converted.push(format!("{layer} derived data (beside its named configs)"));
            }
        } else if drop_named_configs {
            drop_named(derived_data);
            converted.push(format!("{layer} derived data (named configs dropped)"));
        }
    }
    Ok(())
}

fn has_named_configs(config: &RawDerivedDataConfig) -> bool {
    config.available_configs.is_some() || config.enabled_config_name.is_some()
}

/// Drops the fields `types` replaces.
fn drop_named(config: &mut RawDerivedDataConfig) {
    config.available_configs = None;
    config.enabled_config_name = None;
    config.extra_types_available_for_read = None;
    config.wbc_excluded_types = None;
}

/// `spec` with each layer that sets `types` in the `types` form alone.
fn without_named_configs(spec: &RepoSpec) -> RepoSpec {
    let mut spec = spec.clone();
    spec.repo_config
        .iter_mut()
        .chain(
            spec.tier_overrides
                .iter_mut()
                .flat_map(|overrides| overrides.values_mut()),
        )
        .filter_map(|config| config.derived_data_config.as_mut())
        .filter(|derived_data| derived_data.types.is_some())
        .for_each(drop_named);
    spec
}

/// `config` without the configs and regenerations `types` generates beside
/// named configs.
fn without_generated_configs(config: &DerivedDataConfig) -> DerivedDataConfig {
    let mut config = config.clone();
    if config.enabled_config_name != DERIVED_DATA_DEFAULT_CONFIG {
        config.types_form_reads = None;
        config.available_configs.remove(DERIVED_DATA_DEFAULT_CONFIG);
        config
            .available_configs
            .remove(DERIVED_DATA_AVAILABLE_CONFIG);
        config.regeneration_config = None;
    }
    config
}

/// Whether a spec with both forms, with the migration knob on, derives and
/// reads as the spec without its named configs. The named configs stay, for
/// requests that name them.
fn types_form_matches(both: &DerivedDataConfig, types_only: &DerivedDataConfig) -> bool {
    let Some(mut types_form) = both.types_form() else {
        return true;
    };
    types_form
        .available_configs
        .retain(|name, _| types_only.available_configs.contains_key(name));
    types_form == *types_only
}

/// The legacy typed option maps of `hook`.
fn typed_config(hook: &RawHookConfig) -> HookConfig {
    HookConfig {
        strings: hook
            .config_strings
            .clone()
            .unwrap_or_default()
            .into_iter()
            .collect(),
        ints: hook
            .config_ints
            .clone()
            .unwrap_or_default()
            .into_iter()
            .collect(),
        ints_64: hook
            .config_ints_64
            .clone()
            .unwrap_or_default()
            .into_iter()
            .collect(),
        string_lists: hook
            .config_string_lists
            .clone()
            .unwrap_or_default()
            .into_iter()
            .collect(),
        int_lists: hook
            .config_int_lists
            .clone()
            .unwrap_or_default()
            .into_iter()
            .collect(),
        int_64_lists: hook
            .config_int_64_lists
            .clone()
            .unwrap_or_default()
            .into_iter()
            .collect(),
        ..Default::default()
    }
}

fn hook_definition(hook: RawHookConfig) -> Result<RawHookDefinition> {
    let implementation = hook
        .implementation
        .clone()
        .unwrap_or_else(|| hook.name.clone());
    let typed = typed_config(&hook);
    let has_typed = typed != HookConfig::default();
    let options_json = match hook.config_json.clone() {
        Some(json) => Some(json),
        None if has_typed => typed_options_as_json(&implementation, &typed)
            .with_context(|| format!("hook {}", hook.name))?,
        None => None,
    };
    if has_typed && options_json.is_none() {
        bail!(
            "hook {} has typed options that {implementation} has no JSON form for",
            hook.name
        );
    }
    let bypasses = match hook.bypasses.clone() {
        Some(bypasses) => bypasses,
        None => legacy_bypasses(&hook),
    };
    Ok(RawHookDefinition {
        implementation: hook
            .implementation
            .filter(|implementation| *implementation != hook.name),
        options_json,
        log_only: hook.log_only.filter(|log_only| *log_only),
        prerequisite: hook.prerequisite.filter(|prerequisite| *prerequisite),
        messages: hook
            .messages
            .map(|messages| messages.into_iter().collect())
            .filter(|messages: &BTreeMap<_, _>| !messages.is_empty()),
        bypasses: Some(bypasses).filter(|bypasses| !bypasses.is_empty()),
        ..Default::default()
    })
}

/// The bypass conditions the legacy bypass fields mean.
fn legacy_bypasses(hook: &RawHookConfig) -> Vec<RawHookBypassCondition> {
    let group = hook.bypass_permission_group.clone();
    let actor = (group.is_none() || hook.allow_agent_bypass == Some(true))
        .then_some(RawHookBypassActor::ANY);
    let restrict = |condition: RawHookBypassCondition| RawHookBypassCondition {
        permission_group: group.clone(),
        actor,
        ..condition
    };
    let mut conditions = Vec::new();
    if let Some(pushvar) = &hook.bypass_pushvar {
        conditions.push(restrict(RawHookBypassCondition {
            pushvar: Some(pushvar.clone()),
            ..Default::default()
        }));
    }
    if let Some(marker) = &hook.bypass_commit_string {
        conditions.push(restrict(RawHookBypassCondition {
            commit_message: Some(marker.clone()),
            ..Default::default()
        }));
    }
    if hook.bypass_implicit_for_group == Some(true) && group.is_some() {
        conditions.push(restrict(RawHookBypassCondition::default()));
    }
    conditions
}

fn bookmark_rules(bookmarks: Vec<RawBookmarkConfig>) -> Result<BTreeMap<String, RawBookmarkRule>> {
    // Entries that repeat an exact name apply their hooks last-wins, where every rule applies.
    // No spec repeats one, so this isn't modelled.
    let mut names = HashSet::new();
    if let Some(name) = bookmarks
        .iter()
        .filter_map(|bookmark| bookmark.name.as_deref())
        .find(|name| !names.insert(*name))
    {
        bail!(
            "bookmarks repeat the exact name {name}, whose hooks come only from its last entry: \
             merge its entries before converting"
        );
    }

    // The scratch pair that nearly every git repo has: hooks on every
    // bookmark, and policies on every bookmark that isn't scratch.
    if let [scratch, protected] = &bookmarks[..]
        && scratch.regex.as_deref() == Some(".*scratch.*")
        && protected.inverse_regex.as_deref() == Some(".*scratch.*")
        && !scratch.only_fast_forward
        && scratch.allowed_users.is_none()
        && scratch.allowed_hipster_group.is_none()
        && scratch.ensure_ancestor_of.is_none()
        && scratch.rewrite_dates == protected.rewrite_dates
        && scratch
            .hooks
            .iter()
            .all(|hook| protected.hooks.contains(hook))
    {
        let protected_only = protected
            .hooks
            .iter()
            .filter(|hook| !scratch.hooks.contains(hook))
            .cloned()
            .collect();
        let all = RawBookmarkConfig {
            regex: Some(".*".to_owned()),
            ..scratch.clone()
        };
        let protected = RawBookmarkConfig {
            hooks: protected_only,
            rewrite_dates: None,
            ..protected.clone()
        };
        return Ok(BTreeMap::from([
            ("all".to_owned(), bookmark_rule(all)?),
            ("protected".to_owned(), bookmark_rule(protected)?),
        ]));
    }

    let mut rules = BTreeMap::new();
    for bookmark in bookmarks {
        let base = label(&bookmark);
        let mut label = base.clone();
        let mut suffix = 2;
        while rules.contains_key(&label) {
            label = format!("{base}_{suffix}");
            suffix += 1;
        }
        rules.insert(label, bookmark_rule(bookmark)?);
    }
    Ok(rules)
}

fn bookmark_rule(bookmark: RawBookmarkConfig) -> Result<RawBookmarkRule> {
    let (includes, excludes) = match (bookmark.name, bookmark.regex, bookmark.inverse_regex) {
        (Some(name), None, None) => (vec![RawBookmarkMatcher::name(name)], vec![]),
        (None, Some(regex), None) => (vec![RawBookmarkMatcher::regex(full_match(&regex))], vec![]),
        (None, None, Some(regex)) => (
            vec![RawBookmarkMatcher::regex(".*".to_owned())],
            vec![RawBookmarkMatcher::regex(full_match(&regex))],
        ),
        _ => bail!("a bookmark entry sets more than one of name, regex and inverse_regex"),
    };
    let preserves_dates = match bookmark.rewrite_dates {
        Some(false) => Some(true),
        // Rules can't force dates to be rewritten: the check catches a repo
        // whose default doesn't.
        Some(true) | None => None,
    };
    Ok(RawBookmarkRule {
        includes: Some(includes),
        excludes: Some(excludes).filter(|excludes| !excludes.is_empty()),
        hooks: Some(
            bookmark
                .hooks
                .into_iter()
                .map(|hook| (hook.hook_name, true))
                .collect(),
        )
        .filter(|hooks: &BTreeMap<_, _>| !hooks.is_empty()),
        only_fast_forward: bookmark.only_fast_forward.then_some(true),
        allowed_users: bookmark.allowed_users,
        allowed_hipster_group: bookmark.allowed_hipster_group,
        ensure_ancestor_of: bookmark.ensure_ancestor_of,
        pushrebase_preserves_dates: preserves_dates,
        ..Default::default()
    })
}

/// A regex that matches whole names where `regex` matches anywhere in them,
/// as the old entries' regexes do.
fn full_match(regex: &str) -> String {
    if regex.contains('|') {
        return format!(".*(?:{regex}).*");
    }
    let (start, body) = match regex.strip_prefix('^') {
        Some(body) => (true, body),
        None => (false, regex),
    };
    let (end, body) = match unescaped_suffix(body, "$") {
        Some(body) => (true, body),
        None => (false, body),
    };
    let prefix = if start || body.starts_with(".*") {
        ""
    } else {
        ".*"
    };
    let suffix = if end || unescaped_suffix(body, ".*").is_some() {
        ""
    } else {
        ".*"
    };
    format!("{prefix}{body}{suffix}")
}

/// `regex` without `suffix`, if it ends with `suffix` and an even number of
/// backslashes precede it, so that its first character isn't escaped.
fn unescaped_suffix<'a>(regex: &'a str, suffix: &str) -> Option<&'a str> {
    regex
        .strip_suffix(suffix)
        .filter(|rest| rest.chars().rev().take_while(|c| *c == '\\').count() % 2 == 0)
}

/// A label for an old entry, from what it matches.
fn label(bookmark: &RawBookmarkConfig) -> String {
    let pattern = match (&bookmark.name, &bookmark.regex, &bookmark.inverse_regex) {
        (Some(name), _, _)
            if ["master", "main", "heads/main", "heads/master"].contains(&name.as_str()) =>
        {
            return "main".to_owned();
        }
        (_, Some(regex), _) if regex == ".*" || regex == ".+" => return "all".to_owned(),
        (_, Some(regex), _) if regex == ".*scratch.*" => return "scratch".to_owned(),
        (_, _, Some(regex)) if regex == ".*scratch.*" => return "protected".to_owned(),
        (Some(name), _, _) => name,
        (_, Some(regex), _) => regex,
        (_, _, Some(regex)) => regex,
        _ => "bookmark",
    };
    let slug: String = pattern
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    let slug = slug
        .split('_')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("_");
    if slug.is_empty() {
        "bookmark".to_owned()
    } else if bookmark.inverse_regex.is_some() {
        format!("not_{slug}")
    } else if slug.starts_with(|c: char| c.is_ascii_digit()) {
        format!("bookmark_{slug}")
    } else {
        slug
    }
}

/// Converts named configs to types and their states, and returns the types made
/// FROZEN.
fn convert_derived_data(config: &mut RawDerivedDataConfig) -> Result<BTreeSet<String>> {
    let named = config.available_configs.take().unwrap_or_default();
    let enabled_name = config.enabled_config_name.take().unwrap_or_default();
    let Some(enabled) = named.get(&enabled_name) else {
        bail!("the enabled config {enabled_name:?} is not defined");
    };
    let gdm_version = enabled.git_delta_manifest_version.unwrap_or(2);

    // Readers use the newest ENABLED git delta manifest version, so v3 is
    // served only where it is the version read.
    let served = |name: &str| name != "git_delta_manifests_v3" || gdm_version == 3;
    let mut types: BTreeMap<String, RawDerivedTypeSettings> = BTreeMap::new();
    for name in &enabled.types {
        let state = if served(name) {
            RawDerivedDataState::ENABLED
        } else {
            RawDerivedDataState::DERIVED
        };
        set_state(&mut types, name, &enabled.mapping_key_prefixes, state)?;
    }
    // A served type that the enabled config can't derive, because a dependency
    // isn't in it, is FROZEN: read, but never derived. One that isn't served
    // stays DERIVED, so loading the spec names the missing dependency.
    let frozen: BTreeSet<String> = underivable(&enabled.types)
        .into_iter()
        .filter(|name| served(name))
        .collect();
    for name in &frozen {
        if types.contains_key(name) {
            set_state(
                &mut types,
                name,
                &enabled.mapping_key_prefixes,
                RawDerivedDataState::FROZEN,
            )?;
        }
    }
    // Types read beyond the enabled config's are READABLE, or AVAILABLE if
    // another config derives them; that config's other types are BACKFILL.
    let in_other_config = |name: &String| named.values().any(|other| other.types.contains(name));
    for name in config
        .extra_types_available_for_read
        .take()
        .unwrap_or_default()
    {
        if !enabled.types.contains(&name) {
            let state = if in_other_config(&name) {
                RawDerivedDataState::AVAILABLE
            } else {
                RawDerivedDataState::READABLE
            };
            set_state(&mut types, &name, &enabled.mapping_key_prefixes, state)?;
        }
    }
    for other in named.values() {
        for name in &other.types {
            if !types.contains_key(name) {
                set_state(
                    &mut types,
                    name,
                    &other.mapping_key_prefixes,
                    RawDerivedDataState::BACKFILL,
                )?;
            }
        }
    }
    // Every named config that derives a type must derive it from the same
    // regenerations.
    for other in named.values() {
        for name in &other.types {
            set_inputs(&mut types, name, &other.mapping_key_prefixes)?;
        }
    }

    for (name, size) in enabled.derivation_batch_sizes.iter().flatten() {
        if enabled.types.contains(name) {
            types.entry(name.clone()).or_default().batch_size = Some(*size);
        }
    }
    // A type only other configs derive keeps the batch size they give it, if
    // they agree; if they don't, the check reports the difference.
    for (name, settings) in &mut types {
        if settings.batch_size.is_some() || enabled.types.contains(name) {
            continue;
        }
        let sizes: BTreeSet<i64> = named
            .values()
            .filter(|other| other.types.contains(name))
            .filter_map(|other| other.derivation_batch_sizes.as_ref()?.get(name).copied())
            .collect();
        if let [size] = sizes.into_iter().collect::<Vec<_>>()[..] {
            settings.batch_size = Some(size);
        }
    }
    for name in enabled.ephemeral_bubbles_disabled_types.iter().flatten() {
        types.entry(name.clone()).or_default().ephemeral_bubbles = Some(false);
    }
    for name in config.wbc_excluded_types.take().unwrap_or_default() {
        types.entry(name).or_default().warm_bookmarks_cache = Some(false);
    }
    // Each regeneration takes its settings from the first config that derives
    // it, the enabled one first, or for a type only read from the enabled
    // config, whose settings readers use; the check reports where configs
    // disagree.
    for (name, settings) in &mut types {
        for (regeneration_name, regeneration) in settings.regenerations.iter_mut().flatten() {
            let source = std::iter::once(enabled)
                .chain(named.values())
                .filter(|config| config.types.contains(name))
                .chain(std::iter::once(enabled))
                .find(|config| {
                    prefix_regeneration(name, &config.mapping_key_prefixes)
                        .is_ok_and(|number| format!("r{number}") == *regeneration_name)
                });
            if let Some(source) = source {
                set_regeneration_settings(name, source, regeneration);
            }
            // r1 is the default input; it was written only to compare configs.
            if let Some(inputs) = regeneration.derived_from.as_mut() {
                inputs.retain(|_, input| input != "r1");
            }
            regeneration.derived_from = regeneration
                .derived_from
                .take()
                .filter(|inputs| !inputs.is_empty());
        }
    }
    config.types = Some(types);
    Ok(frozen)
}

/// The types `config_types` can't derive: those with a dependency it doesn't
/// list, or can't derive.
fn underivable(config_types: &BTreeSet<String>) -> BTreeSet<String> {
    let known: BTreeMap<&String, DerivableType> = config_types
        .iter()
        .filter_map(|name| Some((name, DerivableType::from_name(name).ok()?)))
        .collect();
    let mut underivable: BTreeSet<DerivableType> = BTreeSet::new();
    loop {
        let more: Vec<DerivableType> = known
            .values()
            .filter(|derivable_type| !underivable.contains(*derivable_type))
            .filter(|derivable_type| {
                derivable_type.dependencies().iter().any(|dependency| {
                    underivable.contains(dependency)
                        || !known.values().any(|known| known == dependency)
                })
            })
            .copied()
            .collect();
        if more.is_empty() {
            break;
        }
        underivable.extend(more);
    }
    known
        .into_iter()
        .filter(|(_, derivable_type)| underivable.contains(derivable_type))
        .map(|(name, _)| name.clone())
        .collect()
}

/// Sets on a regeneration the settings that `config`, a named config that
/// derives it, gives its type `name`: only those that differ from Mononoke's
/// defaults.
fn set_regeneration_settings(
    name: &str,
    config: &RawDerivedDataTypesConfig,
    regeneration: &mut RawDerivedDataRegeneration,
) {
    // Each field that differs from its default.
    fn changed<T: PartialEq>(value: T, default: T) -> Option<T> {
        (value != default).then_some(value)
    }
    match name {
        "blame" | "blame_v3" => {
            regeneration.blame_config =
                config
                    .blame_filesize_limit
                    .map(|limit| RawBlameRegenerationConfig {
                        filesize_limit: Some(limit),
                    });
        }
        "hgchangesets" => {
            regeneration.hg_changesets_config = config
                .hg_set_committer_extra
                .filter(|extra| *extra)
                .map(|extra| RawHgChangesetsRegenerationConfig {
                    set_committer_extra: Some(extra),
                });
        }
        "git_delta_manifests_v2" => {
            let default = DEFAULT_GIT_DELTA_MANIFEST_V2_CONFIG;
            regeneration.git_delta_manifest_v2_config = config
                .git_delta_manifest_v2_config
                .as_ref()
                .map(|format| RawGitDeltaManifestV2RegenerationConfig {
                    max_inlined_object_size: changed(
                        format.max_inlined_object_size,
                        default.max_inlined_object_size as i64,
                    ),
                    max_inlined_delta_size: changed(
                        format.max_inlined_delta_size,
                        default.max_inlined_delta_size as i64,
                    ),
                    delta_chunk_size: changed(
                        format.delta_chunk_size,
                        default.delta_chunk_size as i64,
                    ),
                })
                .filter(|format| *format != Default::default());
        }
        "git_delta_manifests_v3" => {
            let default = DEFAULT_GIT_DELTA_MANIFEST_V3_CONFIG;
            regeneration.git_delta_manifest_v3_config = config
                .git_delta_manifest_v3_config
                .as_ref()
                .map(|format| RawGitDeltaManifestV3RegenerationConfig {
                    max_inlined_object_size: changed(
                        format.max_inlined_object_size,
                        default.max_inlined_object_size as i64,
                    ),
                    max_inlined_delta_size: changed(
                        format.max_inlined_delta_size,
                        default.max_inlined_delta_size as i64,
                    ),
                    delta_chunk_size: changed(
                        format.delta_chunk_size,
                        default.delta_chunk_size as i64,
                    ),
                    entry_chunk_size: changed(
                        format.entry_chunk_size,
                        default.entry_chunk_size as i64,
                    ),
                })
                .filter(|format| *format != Default::default());
        }
        "inferred_copy_from" => {
            let default = default_inferred_copy_from_config();
            regeneration.inferred_copy_from_config = config
                .inferred_copy_from_config
                .as_ref()
                .map(|format| RawInferredCopyFromRegenerationConfig {
                    dir_level_for_basename_lookup: changed(
                        format.dir_level_for_basename_lookup,
                        default.dir_level_for_basename_lookup as i32,
                    ),
                    basename_match_max_candidates: changed(
                        format.basename_match_max_candidates,
                        default.basename_match_max_candidates as i32,
                    ),
                    partial_match_max_file_size: changed(
                        format.partial_match_max_file_size,
                        default.partial_match_max_file_size as i64,
                    ),
                    max_num_changed_files: changed(
                        format.max_num_changed_files,
                        default.max_num_changed_files as i32,
                    ),
                    partial_match_skip_file_extensions: changed(
                        format
                            .partial_match_skip_file_extensions
                            .iter()
                            .cloned()
                            .collect(),
                        default
                            .partial_match_skip_file_extensions
                            .into_iter()
                            .collect(),
                    ),
                })
                .filter(|format| *format != Default::default());
        }
        _ => {}
    }
}

/// Sets a type's state on the regeneration its mapping prefix stands for, and
/// the regenerations of its dependencies it is derived from, as their prefixes
/// give them.
fn set_state(
    types: &mut BTreeMap<String, RawDerivedTypeSettings>,
    name: &str,
    prefixes: &BTreeMap<String, String>,
    state: RawDerivedDataState,
) -> Result<()> {
    let regeneration = prefix_regeneration(name, prefixes)?;
    types
        .entry(name.to_owned())
        .or_default()
        .regenerations
        .get_or_insert_default()
        .entry(format!("r{regeneration}"))
        .or_default()
        .state = Some(state);
    set_inputs(types, name, prefixes)
}

/// Sets `derived_from` for the regeneration of `name` that `prefixes` give, if
/// it has a state: the regeneration of each dependency that `prefixes` give.
fn set_inputs(
    types: &mut BTreeMap<String, RawDerivedTypeSettings>,
    name: &str,
    prefixes: &BTreeMap<String, String>,
) -> Result<()> {
    let Ok(derivable_type) = DerivableType::from_name(name) else {
        return Ok(());
    };
    let regeneration_name = format!("r{}", prefix_regeneration(name, prefixes)?);
    let Some(regeneration) = types
        .get_mut(name)
        .and_then(|settings| settings.regenerations.as_mut())
        .and_then(|regenerations| regenerations.get_mut(&regeneration_name))
    else {
        return Ok(());
    };
    // r1 is recorded too, so that configs that disagree about it are caught,
    // and dropped once every config is read.
    for dependency in derivable_type.dependencies() {
        let input = format!("r{}", prefix_regeneration(dependency.name(), prefixes)?);
        let previous = regeneration
            .derived_from
            .get_or_insert_default()
            .insert(dependency.name().to_owned(), input.clone());
        if let Some(previous) = previous
            && previous != input
        {
            bail!(
                "{name} {regeneration_name} is derived from {} {previous} in one named config and {input} in another",
                dependency.name()
            );
        }
    }
    Ok(())
}

/// The regeneration a named config's mapping prefixes give the type `name`.
fn prefix_regeneration(name: &str, prefixes: &BTreeMap<String, String>) -> Result<u32> {
    let prefix = prefixes.get(name).map_or("", String::as_str);
    DerivableType::from_name(name)
        .ok()
        .and_then(|derivable_type| regeneration_of_prefix(derivable_type, prefix))
        .ok_or_else(|| {
            anyhow!("{name} has mapping prefix {prefix:?}, which is no known regeneration")
        })
}

/// The regeneration whose keys a named config's mapping prefix gives: none
/// for regeneration 1, then `r<N>.`.
fn regeneration_of_prefix(derivable_type: DerivableType, prefix: &str) -> Option<u32> {
    let regeneration = match prefix {
        "" => 1,
        prefix => prefix.strip_prefix('r')?.strip_suffix('.')?.parse().ok()?,
    };
    let candidate = DerivedDataRegeneration::try_new(derivable_type, regeneration).ok()?;
    (candidate.key_prefix() == prefix).then_some(regeneration)
}

/// How the converted config differs from the original in what any service
/// does with it.
fn differences(before: &RepoConfig, after: &RepoConfig) -> Vec<String> {
    let mut problems = Vec::new();
    let unconverted = |config: &RepoConfig| RepoConfig {
        bookmarks: Vec::new(),
        hooks: Vec::new(),
        derived_data_config: DerivedDataConfig::default(),
        deep_sharding_config: None,
        lazy_loading_config: None,
        ..config.clone()
    };
    if unconverted(before) != unconverted(after) {
        problems.push("fields other than hooks, derived data and repo loading changed".to_owned());
    }
    if loading(before) != loading(after) {
        problems.push("deep sharding or lazy loading changed".to_owned());
    }
    problems.extend(hook_differences(before, after));
    problems.extend(derived_data_differences(
        &before.derived_data_config,
        &after.derived_data_config,
    ));
    problems
}

/// The sharded services a config deep-shards and loads lazily for, and whether
/// it loads lazily without ShardManager.
fn loading(config: &RepoConfig) -> (BTreeSet<String>, BTreeSet<String>, bool) {
    fn on<'a>(status: impl Iterator<Item = (&'a ShardedService, &'a bool)>) -> BTreeSet<String> {
        status
            .filter(|(_, on)| **on)
            .map(|(sharded, _)| format!("{sharded:?}"))
            .collect()
    }
    let lazy = config.lazy_loading_config.as_ref();
    (
        on(config.deep_sharding_config.iter().flat_map(|c| &c.status)),
        on(lazy.into_iter().flat_map(|c| &c.sharded)),
        lazy.is_some_and(|c| c.unsharded),
    )
}

/// What applies to one bookmark.
#[derive(Debug, PartialEq)]
struct BookmarkView {
    hooks: BTreeMap<String, (String, Option<Value>, HookConfig)>,
    only_fast_forward: bool,
    gates: BTreeSet<(Option<String>, Option<String>)>,
    ensure_ancestor_of: BTreeSet<String>,
    rewrite_dates: bool,
}

fn hook_differences(before: &RepoConfig, after: &RepoConfig) -> Vec<String> {
    let mut names: BTreeSet<String> = SAMPLE_BOOKMARKS
        .iter()
        .map(|name| name.to_string())
        .collect();
    for params in before.bookmarks.iter().chain(&after.bookmarks) {
        match &params.bookmark {
            BookmarkOrRegex::Bookmark(name) => {
                names.insert(name.to_string());
            }
            BookmarkOrRegex::Rule(rule) => {
                for pattern in rule.includes.iter().chain(&rule.excludes) {
                    match pattern {
                        BookmarkPattern::Name(name) => {
                            names.insert(name.to_string());
                        }
                        BookmarkPattern::Regex(regex) => names.extend(probes(regex.as_str())),
                    }
                }
            }
            BookmarkOrRegex::Regex(regex) | BookmarkOrRegex::InverseRegex(regex) => {
                names.extend(probes(regex.as_str()))
            }
        }
    }
    names
        .iter()
        .filter_map(|name| BookmarkKey::new(name).ok())
        .filter_map(|bookmark| {
            let (old, new) = (
                bookmark_view(before, &bookmark),
                bookmark_view(after, &bookmark),
            );
            (old != new).then(|| format!("bookmark {bookmark}: {old:?} became {new:?}"))
        })
        .collect()
}

/// Bookmark names that exercise `regex`: names it matches, and each of them
/// with something before and after, which an anchoring mistake treats
/// differently.
fn probes(regex: &str) -> Vec<String> {
    let Ok(hir) = regex_syntax::Parser::new().parse(regex) else {
        return Vec::new();
    };
    matching_names(&hir)
        .into_iter()
        .flat_map(|name| [format!("x/{name}"), format!("{name}/x"), name])
        .collect()
}

/// A few strings `hir` matches.
fn matching_names(hir: &Hir) -> Vec<String> {
    const LIMIT: usize = 8;
    match hir.kind() {
        HirKind::Empty | HirKind::Look(_) => vec![String::new()],
        HirKind::Literal(Literal(bytes)) => vec![String::from_utf8_lossy(bytes).into_owned()],
        HirKind::Class(Class::Unicode(class)) => class
            .ranges()
            .iter()
            .find(|range| range.start() <= 'x' && 'x' <= range.end())
            .or_else(|| class.ranges().first())
            .map(|range| {
                if range.start() <= 'x' && 'x' <= range.end() {
                    'x'
                } else {
                    range.start()
                }
            })
            .map(String::from)
            .into_iter()
            .collect(),
        HirKind::Class(Class::Bytes(class)) => class
            .ranges()
            .first()
            .map(|range| char::from(range.start()).to_string())
            .into_iter()
            .collect(),
        HirKind::Repetition(repetition) => {
            let count = usize::try_from(repetition.min.max(1)).unwrap_or(1);
            let repeated = matching_names(&repetition.sub)
                .into_iter()
                .map(|name| name.repeat(count));
            if repetition.min == 0 {
                std::iter::once(String::new()).chain(repeated).collect()
            } else {
                repeated.collect()
            }
        }
        HirKind::Capture(capture) => matching_names(&capture.sub),
        HirKind::Concat(parts) => parts.iter().fold(vec![String::new()], |prefixes, part| {
            let suffixes = matching_names(part);
            prefixes
                .iter()
                .flat_map(|prefix| {
                    suffixes
                        .iter()
                        .map(move |suffix| format!("{prefix}{suffix}"))
                })
                .take(LIMIT)
                .collect()
        }),
        HirKind::Alternation(branches) => branches
            .iter()
            .flat_map(matching_names)
            .take(LIMIT)
            .collect(),
    }
}

fn bookmark_view(config: &RepoConfig, bookmark: &BookmarkKey) -> BookmarkView {
    let matching: Vec<&BookmarkParams> = config
        .bookmarks
        .iter()
        .filter(|params| params.bookmark.matches(bookmark))
        .collect();
    let hooks_by_name: HashMap<&str, &HookParams> = config
        .hooks
        .iter()
        .map(|hook| (hook.name.as_str(), hook))
        .collect();
    let hooks = matching
        .iter()
        .flat_map(|params| &params.hooks)
        .filter_map(|name| hooks_by_name.get(name.as_str()))
        .map(|hook| (hook.name.clone(), normalised_hook(hook)))
        .collect();
    BookmarkView {
        hooks,
        only_fast_forward: matching.iter().any(|params| params.only_fast_forward),
        gates: matching
            .iter()
            .filter(|params| {
                params.allowed_users.is_some() || params.allowed_hipster_group.is_some()
            })
            .map(|params| {
                (
                    params
                        .allowed_users
                        .as_ref()
                        .map(|users| users.as_str().to_owned()),
                    params.allowed_hipster_group.clone(),
                )
            })
            .collect(),
        ensure_ancestor_of: matching
            .iter()
            .filter_map(|params| params.ensure_ancestor_of.as_ref())
            .map(|ancestor| ancestor.to_string())
            .collect(),
        rewrite_dates: matching
            .iter()
            .find_map(|params| params.rewrite_dates)
            .unwrap_or(config.pushrebase.flags.rewritedates),
    }
}

/// A hook's implementation, its options as JSON (from its typed maps if it
/// has no JSON), and the rest of its config.
fn normalised_hook(hook: &HookParams) -> (String, Option<Value>, HookConfig) {
    let options = hook.config.options.clone().or_else(|| {
        typed_options_as_json(&hook.implementation, &hook.config)
            .ok()
            .flatten()
    });
    let options = options.map(|json| serde_json::from_str(&json).unwrap_or(Value::String(json)));
    let rest = HookConfig {
        bypasses: hook.config.bypasses.clone(),
        log_only: hook.config.log_only,
        prerequisite: hook.config.prerequisite,
        name: hook.config.name.clone(),
        messages: hook.config.messages.clone(),
        ..Default::default()
    };
    (hook.implementation.clone(), options, rest)
}

fn derived_data_differences(before: &DerivedDataConfig, after: &DerivedDataConfig) -> Vec<String> {
    let mut problems = Vec::new();
    let rest = |config: &DerivedDataConfig| DerivedDataConfig {
        enabled_config_name: String::new(),
        available_configs: HashMap::new(),
        extra_types_available_for_read: HashSet::new(),
        wbc_excluded_types: HashSet::new(),
        regeneration_config: None,
        ..config.clone()
    };
    if rest(before) != rest(after) {
        problems.push("derived data fields other than types changed".to_owned());
    }
    let enabled = |config: &DerivedDataConfig| {
        config
            .available_configs
            .get(&config.enabled_config_name)
            .cloned()
            .unwrap_or_default()
    };
    let (old, new) = (enabled(before), enabled(after));
    if let Some(problem) = enabled_config_difference(&old, &new) {
        problems.push(problem);
    }
    problems.extend(on_request_differences(before, after));
    if readable(before) != readable(after) {
        problems.push(format!(
            "readable types changed from {:?} to {:?}",
            readable(before),
            readable(after)
        ));
    }
    if storage_of_types(before) != storage_of_types(after) {
        problems.push(format!(
            "where types are stored changed from {:?} to {:?}",
            storage_of_types(before),
            storage_of_types(after)
        ));
    }
    if before.wbc_excluded_types != after.wbc_excluded_types {
        problems.push(format!(
            "warm bookmarks cache exclusions changed from {:?} to {:?}",
            before.wbc_excluded_types, after.wbc_excluded_types
        ));
    }
    let available = |config: &DerivedDataConfig| -> BTreeSet<DerivableType> {
        config
            .available_configs
            .values()
            .flat_map(|named| named.types.iter().copied())
            .chain(config.extra_types_available_for_read.iter().copied())
            .collect()
    };
    if available(before) != available(after) {
        problems.push(format!(
            "available types changed from {:?} to {:?}",
            available(before),
            available(after)
        ));
    }
    problems
}

/// For each named config other than the enabled one, how the types only it
/// derives would be derived differently by the config that now derives them on
/// request, or that no config does.
fn on_request_differences(before: &DerivedDataConfig, after: &DerivedDataConfig) -> Vec<String> {
    let enabled_types = before
        .available_configs
        .get(&before.enabled_config_name)
        .map(|enabled| enabled.types.clone())
        .unwrap_or_default();
    let on_request: Vec<&DerivedDataTypesConfig> = after
        .available_configs
        .iter()
        .filter(|(name, _)| **name != after.enabled_config_name)
        .collect::<BTreeMap<_, _>>()
        .into_values()
        .collect();
    before
        .available_configs
        .iter()
        .filter(|(name, _)| **name != before.enabled_config_name)
        .collect::<BTreeMap<_, _>>()
        .into_iter()
        .filter_map(|(name, old)| {
            let only_here =
                |t: &DerivableType| old.types.contains(t) && !enabled_types.contains(t);
            if !old.types.iter().any(only_here) {
                return None;
            }
            let Some(new) = on_request
                .iter()
                .find(|new| old.types.iter().filter(|t| only_here(t)).all(|t| new.types.contains(t)))
            else {
                return Some(format!(
                    "no config derives on request every type only {name} derives"
                ));
            };
            let (old_settings, new_settings) = (
                derivation_settings(old, &only_here),
                derivation_settings(new, &only_here),
            );
            (old_settings != new_settings).then(|| {
                format!(
                    "the types only {name} derives would be derived with {new_settings:?}, not {old_settings:?}"
                )
            })
        })
        .collect()
}

/// What a config derives the types `on` keeps with, other than where they are
/// stored: their own settings, and the shared settings those types use.
fn derivation_settings(
    config: &DerivedDataTypesConfig,
    on: &dyn Fn(&DerivableType) -> bool,
) -> impl Debug + PartialEq {
    (
        owned_for(&config.derivation_batch_sizes, on),
        config
            .ephemeral_bubbles_disabled_types
            .iter()
            .copied()
            .filter(|t| on(t))
            .collect::<BTreeSet<_>>(),
        on(&DerivableType::BlameV2).then_some(config.blame_v2_filesize_limit),
        on(&DerivableType::BlameV3).then_some(config.blame_v3_filesize_limit),
        on(&DerivableType::HgChangesets).then_some(config.hg_set_committer_extra),
        // A format left unset is the default, which a converted regeneration
        // takes too.
        on(&DerivableType::GitDeltaManifestsV2).then(|| {
            config
                .git_delta_manifest_v2_config
                .unwrap_or(DEFAULT_GIT_DELTA_MANIFEST_V2_CONFIG)
        }),
        on(&DerivableType::GitDeltaManifestsV3).then(|| {
            config
                .git_delta_manifest_v3_config
                .unwrap_or(DEFAULT_GIT_DELTA_MANIFEST_V3_CONFIG)
        }),
        on(&DerivableType::InferredCopyFrom).then(|| {
            config
                .inferred_copy_from_config
                .clone()
                .unwrap_or_else(default_inferred_copy_from_config)
        }),
    )
}

/// The types reads may fetch: the enabled config's, and those available for
/// read.
fn readable(config: &DerivedDataConfig) -> BTreeSet<DerivableType> {
    config
        .available_configs
        .get(&config.enabled_config_name)
        .into_iter()
        .flat_map(|enabled| enabled.types.iter().copied())
        .chain(config.extra_types_available_for_read.iter().copied())
        .collect()
}

/// Where each type any named config lists is stored: its mapping key prefixes
/// across the named configs.
fn storage_of_types(config: &DerivedDataConfig) -> BTreeMap<DerivableType, BTreeSet<String>> {
    let mut storage: BTreeMap<_, BTreeSet<_>> = BTreeMap::new();
    for named in config.available_configs.values() {
        for derivable_type in &named.types {
            storage.entry(*derivable_type).or_default().insert(
                named
                    .mapping_key_prefixes
                    .get(derivable_type)
                    .cloned()
                    .unwrap_or_default(),
            );
        }
    }
    storage
}

/// The entries of `map` for the types `on` keeps.
fn owned_for<V: Clone>(
    map: &HashMap<DerivableType, V>,
    on: impl Fn(&DerivableType) -> bool,
) -> BTreeMap<DerivableType, V> {
    map.iter()
        .filter(|(derivable_type, _)| on(derivable_type))
        .map(|(derivable_type, value)| (*derivable_type, value.clone()))
        .collect()
}

/// How the configs new commits are derived with differ, for the types they
/// derive.
fn enabled_config_difference(
    old: &DerivedDataTypesConfig,
    new: &DerivedDataTypesConfig,
) -> Option<String> {
    let types = &old.types;
    let on = |derivable_type: &DerivableType| types.contains(derivable_type);
    let restrict = |config: &DerivedDataTypesConfig| {
        let gdm =
            on(&DerivableType::GitDeltaManifestsV2) || on(&DerivableType::GitDeltaManifestsV3);
        (
            owned_for(&config.mapping_key_prefixes, on),
            owned_for(&config.derivation_batch_sizes, on),
            config
                .ephemeral_bubbles_disabled_types
                .iter()
                .copied()
                .filter(|t| on(t))
                .collect::<BTreeSet<_>>(),
            on(&DerivableType::HgChangesets).then_some(config.hg_set_committer_extra),
            on(&DerivableType::BlameV2).then_some(config.blame_v2_filesize_limit),
            on(&DerivableType::BlameV3).then_some(config.blame_v3_filesize_limit),
            gdm.then_some(config.git_delta_manifest_version),
        )
    };
    if old.types != new.types {
        return Some(format!(
            "derived types changed from {:?} to {:?}",
            old.types, new.types
        ));
    }
    if restrict(old) != restrict(new) {
        return Some(format!(
            "derived type settings changed from {:?} to {:?}",
            restrict(old),
            restrict(new)
        ));
    }
    // A format the old config leaves unset is the code's default, which a
    // converted regeneration takes too.
    let formats_differ = (on(&DerivableType::GitDeltaManifestsV2)
        && old.git_delta_manifest_v2_config.is_some()
        && old.git_delta_manifest_v2_config != new.git_delta_manifest_v2_config)
        || (on(&DerivableType::GitDeltaManifestsV3)
            && old.git_delta_manifest_v3_config.is_some()
            && old.git_delta_manifest_v3_config != new.git_delta_manifest_v3_config)
        || (on(&DerivableType::InferredCopyFrom)
            && old.inferred_copy_from_config.is_some()
            && old.inferred_copy_from_config != new.inferred_copy_from_config);
    formats_differ.then(|| "a derived type's format changes".to_owned())
}

#[cfg(test)]
mod tests {
    use metaconfig_types::BookmarkRuleMatcher;
    use metaconfig_types::ComparableRegex;
    use metaconfig_types::GitDeltaManifestV3Config;
    use mononoke_macros::mononoke;

    use super::*;

    #[mononoke::test]
    fn test_full_match() {
        assert_eq!(full_match(".*scratch.*"), ".*scratch.*");
        assert_eq!(full_match("^master$"), "master");
        assert_eq!(full_match("^heads/scratch/.*"), "heads/scratch/.*");
        assert_eq!(full_match("release"), ".*release.*");
        assert_eq!(full_match("^a|b$"), ".*(?:^a|b$).*");
        assert_eq!(full_match(r"^a\$"), r"a\$.*");
        assert_eq!(full_match(r"^a\\$"), r"a\\");
        assert_eq!(full_match(r"^a\.*"), r"a\.*.*");
        assert_eq!(full_match(r"^a\\.*"), r"a\\.*");
    }

    #[mononoke::test]
    fn test_probes() {
        let release = probes("^release");
        for name in ["release", "x/release", "release/x"] {
            assert!(release.contains(&name.to_owned()), "{name} in {release:?}");
        }
        assert!(probes("^(heads/)?(main|master)$").contains(&"heads/master".to_owned()));
    }

    #[mononoke::test]
    fn test_anchoring_mistake_is_caught() -> Result<()> {
        let old = config(
            BookmarkOrRegex::Regex(ComparableRegex::new("^release")?),
            "{}",
        );
        let wrong = config(
            BookmarkOrRegex::Rule(BookmarkRuleMatcher {
                includes: vec![BookmarkPattern::full_match_regex("release")?],
                excludes: Vec::new(),
            }),
            "{}",
        );
        let problems = hook_differences(&old, &wrong);
        assert!(
            problems.iter().any(|problem| problem.contains("release/x")),
            "{problems:?}"
        );
        Ok(())
    }

    fn config(bookmark: BookmarkOrRegex, options: &str) -> RepoConfig {
        RepoConfig {
            bookmarks: vec![BookmarkParams {
                bookmark,
                hooks: vec!["limit".to_owned()],
                only_fast_forward: false,
                rewrite_dates: None,
                allowed_users: None,
                allowed_hipster_group: None,
                ensure_ancestor_of: None,
            }],
            hooks: vec![HookParams {
                name: "limit".to_owned(),
                implementation: "limit_filesize".to_owned(),
                config: HookConfig {
                    options: Some(options.to_owned()),
                    name: "limit".to_owned(),
                    ..Default::default()
                },
            }],
            ..Default::default()
        }
    }

    // A conversion that no service would check is refused, and typed options
    // that a hook's JSON overrides are reported as dropped.
    #[mononoke::test]
    fn test_conversion_that_nothing_checks() -> Result<()> {
        let spec = RepoSpec {
            repo_name: "repo".to_owned(),
            repo_config: Some(RawRepoConfig {
                hooks: Some(vec![RawHookConfig {
                    name: "limit_filesize".to_owned(),
                    config_json: Some("{}".to_owned()),
                    config_strings: Some([("k".to_owned(), "v".to_owned())].into_iter().collect()),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
            ..Default::default()
        };
        let outcome = convert(&spec, "repo", &[], false, &HashMap::new(), None, false)?;
        assert_eq!(
            outcome.converted,
            vec![
                "spec hook limit_filesize drops its typed options, which its config_json overrides",
                "spec hooks",
            ]
        );
        assert_eq!(
            outcome.problems,
            vec!["no service of the deployment serves it, so nothing checks the conversion"]
        );
        assert!(outcome.spec.is_none());
        Ok(())
    }

    #[mononoke::test]
    fn test_differences() -> Result<()> {
        let old = config(
            BookmarkOrRegex::Regex(metaconfig_types::ComparableRegex::new("scratch")?),
            r#"{"limits": []}"#,
        );
        let rule = |excludes| {
            BookmarkOrRegex::Rule(metaconfig_types::BookmarkRuleMatcher {
                includes: vec![BookmarkPattern::full_match_regex(".*scratch.*").unwrap()],
                excludes,
            })
        };
        // The same hook on the same bookmarks, with its JSON spelt differently.
        assert!(differences(&old, &config(rule(vec![]), r#"{ "limits" : [] }"#)).is_empty());

        let narrower = rule(vec![BookmarkPattern::full_match_regex("scratch/.*")?]);
        let problems = differences(&old, &config(narrower, r#"{"limits": []}"#));
        assert!(
            problems
                .iter()
                .any(|problem| problem.starts_with("bookmark scratch/x:")),
            "{problems:?}"
        );

        let problems = differences(&old, &config(rule(vec![]), r#"{"limits": [1]}"#));
        assert!(!problems.is_empty(), "changed options are a difference");
        Ok(())
    }

    #[mononoke::test]
    fn test_backfill_batch_size() -> Result<()> {
        let named = |types: &[&str], batch_sizes: &[(&str, i64)]| RawDerivedDataTypesConfig {
            types: types.iter().map(|t| t.to_string()).collect(),
            derivation_batch_sizes: Some(
                batch_sizes
                    .iter()
                    .map(|(t, size)| (t.to_string(), *size))
                    .collect(),
            ),
            ..Default::default()
        };
        let mut config = RawDerivedDataConfig {
            enabled_config_name: Some("default".to_owned()),
            available_configs: Some(
                [
                    ("default".to_owned(), named(&["unodes"], &[("blame", 5)])),
                    (
                        "backfill".to_owned(),
                        named(&["unodes", "blame"], &[("blame", 20)]),
                    ),
                ]
                .into(),
            ),
            ..Default::default()
        };
        convert_derived_data(&mut config)?;
        let blame = &config.types.as_ref().expect("converted")["blame"];
        assert_eq!(
            blame.batch_size,
            Some(20),
            "the backfill config's batch size, not that of the enabled config, which doesn't derive blame"
        );
        Ok(())
    }

    #[mononoke::test]
    fn test_underivable_types_are_frozen() -> Result<()> {
        // No ACL or augmented manifests, which Hg changesets depend on (as on
        // AWS), and no skeleton manifests, which bssm_v3 depends on.
        let mut config = RawDerivedDataConfig {
            enabled_config_name: Some("default".to_owned()),
            available_configs: Some(
                [(
                    "default".to_owned(),
                    RawDerivedDataTypesConfig {
                        types: ["unodes", "hgchangesets", "filenodes", "bssm_v3"]
                            .iter()
                            .map(|t| t.to_string())
                            .collect(),
                        ..Default::default()
                    },
                )]
                .into(),
            ),
            ..Default::default()
        };
        let frozen = convert_derived_data(&mut config)?;
        assert_eq!(
            frozen,
            ["bssm_v3", "filenodes", "hgchangesets"]
                .iter()
                .map(|t| t.to_string())
                .collect()
        );
        let types = config.types.expect("converted");
        let state = |name: &str| types[name].regenerations.as_ref().expect("on")["r1"].state;
        assert_eq!(state("unodes"), Some(RawDerivedDataState::ENABLED));
        for name in &frozen {
            assert_eq!(state(name), Some(RawDerivedDataState::FROZEN), "{name}");
        }

        // A Git delta manifest version that isn't read stays DERIVED, rather
        // than becoming read as FROZEN.
        let mut config = RawDerivedDataConfig {
            enabled_config_name: Some("default".to_owned()),
            available_configs: Some(
                [(
                    "default".to_owned(),
                    RawDerivedDataTypesConfig {
                        types: ["git_delta_manifests_v3".to_owned()].into(),
                        ..Default::default()
                    },
                )]
                .into(),
            ),
            ..Default::default()
        };
        assert!(convert_derived_data(&mut config)?.is_empty());
        let types = config.types.expect("converted");
        assert_eq!(
            types["git_delta_manifests_v3"]
                .regenerations
                .as_ref()
                .expect("on")["r1"]
                .state,
            Some(RawDerivedDataState::DERIVED)
        );
        Ok(())
    }

    #[mononoke::test]
    fn test_named_configs_kept_until_dropped() -> Result<()> {
        let named = RawRepoConfig {
            derived_data_config: Some(RawDerivedDataConfig {
                enabled_config_name: Some("default".to_owned()),
                available_configs: Some(
                    [(
                        "default".to_owned(),
                        RawDerivedDataTypesConfig {
                            types: ["unodes".to_owned()].into(),
                            ..Default::default()
                        },
                    )]
                    .into(),
                ),
                ..Default::default()
            }),
            ..Default::default()
        };
        let convert = |config: &RawRepoConfig, drop_named_configs| -> Result<_> {
            let mut config = config.clone();
            let mut converted = Vec::new();
            convert_layer(&mut config, "spec", drop_named_configs, &mut converted)?;
            let derived_data = config.derived_data_config.expect("still set");
            Ok((
                derived_data.types.is_some(),
                derived_data.available_configs.is_some(),
                converted,
            ))
        };

        assert_eq!(
            convert(&named, false)?,
            (
                true,
                true,
                vec!["spec derived data (beside its named configs)".to_owned()]
            )
        );
        assert_eq!(
            convert(&named, true)?,
            (true, false, vec!["spec derived data".to_owned()])
        );

        let mut both = named.clone();
        convert_layer(&mut both, "spec", false, &mut Vec::new())?;
        assert_eq!(
            convert(&both, false)?,
            (true, true, Vec::new()),
            "a spec with both forms is already converted"
        );
        assert_eq!(
            convert(&both, true)?,
            (
                true,
                false,
                vec!["spec derived data (named configs dropped)".to_owned()]
            )
        );
        Ok(())
    }

    #[mononoke::test]
    fn test_inputs_from_prefixes() -> Result<()> {
        let named = |types: &[&str], prefixes: &[(&str, &str)]| RawDerivedDataTypesConfig {
            types: types.iter().map(|t| t.to_string()).collect(),
            mapping_key_prefixes: prefixes
                .iter()
                .map(|(t, prefix)| (t.to_string(), prefix.to_string()))
                .collect(),
            ..Default::default()
        };
        let convert = |configs: Vec<(&str, RawDerivedDataTypesConfig)>| {
            let mut config = RawDerivedDataConfig {
                enabled_config_name: Some("default".to_owned()),
                available_configs: Some(
                    configs
                        .into_iter()
                        .map(|(name, config)| (name.to_owned(), config))
                        .collect(),
                ),
                ..Default::default()
            };
            convert_derived_data(&mut config).map(|_| config.types.expect("converted"))
        };

        let types = convert(vec![
            (
                "default",
                named(&["unodes", "fastlog"], &[("unodes", "r3.")]),
            ),
            (
                "backfill",
                named(&["unodes", "fastlog"], &[("unodes", "r3.")]),
            ),
        ])?;
        let fastlog = &types["fastlog"]
            .regenerations
            .as_ref()
            .expect("regenerations")["r1"];
        assert_eq!(
            fastlog.derived_from,
            Some([("unodes".to_owned(), "r3".to_owned())].into()),
            "fastlog r1 is derived from the unodes r3 its config gives it"
        );
        let unodes = &types["unodes"]
            .regenerations
            .as_ref()
            .expect("regenerations")["r3"];
        assert_eq!(unodes.derived_from, None, "unodes has no dependencies");

        let error = convert(vec![
            (
                "default",
                named(&["unodes", "fastlog"], &[("unodes", "r3.")]),
            ),
            ("backfill", named(&["fastlog"], &[("unodes", "r2.")])),
        ])
        .expect_err("two configs derive fastlog r1 from different unodes");
        assert!(
            format!("{error:#}").contains(
                "fastlog r1 is derived from unodes r3 in one named config and r2 in another"
            ),
            "{error:#}"
        );

        let error = convert(vec![
            ("default", named(&["unodes", "fastlog"], &[])),
            ("backfill", named(&["fastlog"], &[("unodes", "r2.")])),
        ])
        .expect_err("r1, the default input, counts too");
        assert!(
            format!("{error:#}").contains(
                "fastlog r1 is derived from unodes r1 in one named config and r2 in another"
            ),
            "{error:#}"
        );
        Ok(())
    }

    #[mononoke::test]
    fn test_regeneration_settings() -> Result<()> {
        let mut config = RawDerivedDataConfig {
            enabled_config_name: Some("default".to_owned()),
            available_configs: Some(
                [(
                    "default".to_owned(),
                    RawDerivedDataTypesConfig {
                        types: [
                            "blame",
                            "blame_v3",
                            "hgchangesets",
                            "git_delta_manifests_v2",
                        ]
                        .map(str::to_owned)
                        .into(),
                        blame_filesize_limit: Some(1 << 20),
                        hg_set_committer_extra: Some(true),
                        git_delta_manifest_v2_config: Some(repos::RawGitDeltaManifestV2Config {
                            max_inlined_object_size: 20,
                            max_inlined_delta_size: 2_000,
                            delta_chunk_size: 1_000_000,
                        }),
                        ..Default::default()
                    },
                )]
                .into(),
            ),
            ..Default::default()
        };
        convert_derived_data(&mut config)?;
        let types = config.types.expect("converted");
        let r1 = |name: &str| {
            types[name]
                .regenerations
                .as_ref()
                .expect("has regenerations")["r1"]
                .clone()
        };
        let blame = RawBlameRegenerationConfig {
            filesize_limit: Some(1 << 20),
        };
        assert_eq!(r1("blame").blame_config, Some(blame.clone()));
        assert_eq!(r1("blame_v3").blame_config, Some(blame));
        assert_eq!(
            r1("hgchangesets").hg_changesets_config,
            Some(RawHgChangesetsRegenerationConfig {
                set_committer_extra: Some(true),
            })
        );
        assert_eq!(
            r1("git_delta_manifests_v2").git_delta_manifest_v2_config,
            Some(RawGitDeltaManifestV2RegenerationConfig {
                max_inlined_object_size: Some(20),
                ..Default::default()
            }),
            "only what differs from Mononoke's defaults"
        );
        Ok(())
    }

    #[mononoke::test]
    fn test_settings_of_a_type_only_another_config_derives() -> Result<()> {
        let format = repos::RawInferredCopyFromConfig {
            dir_level_for_basename_lookup: 2,
            basename_match_max_candidates: 10_000,
            partial_match_max_file_size: 4 * 1024 * 1024,
            max_num_changed_files: 6_000,
            partial_match_skip_file_extensions: Default::default(),
        };
        let mut config = RawDerivedDataConfig {
            enabled_config_name: Some("default".to_owned()),
            available_configs: Some(
                [
                    (
                        "default".to_owned(),
                        RawDerivedDataTypesConfig {
                            types: ["unodes".to_owned()].into(),
                            ..Default::default()
                        },
                    ),
                    (
                        "backfill".to_owned(),
                        RawDerivedDataTypesConfig {
                            types: ["inferred_copy_from".to_owned()].into(),
                            inferred_copy_from_config: Some(format),
                            ..Default::default()
                        },
                    ),
                ]
                .into(),
            ),
            ..Default::default()
        };
        convert_derived_data(&mut config)?;
        let types = config.types.expect("converted");
        assert_eq!(
            types["inferred_copy_from"]
                .regenerations
                .as_ref()
                .expect("has regenerations")["r1"]
                .inferred_copy_from_config,
            Some(RawInferredCopyFromRegenerationConfig {
                dir_level_for_basename_lookup: Some(2),
                ..Default::default()
            }),
            "the format of the config that derives it, not the enabled config's"
        );
        Ok(())
    }

    #[mononoke::test]
    fn test_on_request_settings() {
        let types_config =
            |types: &[DerivableType], blame_v2_filesize_limit| DerivedDataTypesConfig {
                types: types.iter().copied().collect(),
                blame_v2_filesize_limit,
                ..Default::default()
            };
        let derived_data = |other: &str, limit| DerivedDataConfig {
            enabled_config_name: "default".to_owned(),
            available_configs: HashMap::from([
                (
                    "default".to_owned(),
                    types_config(&[DerivableType::Unodes], Some(10 << 20)),
                ),
                (
                    other.to_owned(),
                    types_config(&[DerivableType::Unodes, DerivableType::BlameV2], limit),
                ),
            ]),
            ..Default::default()
        };
        let before = derived_data("backfill", Some(1 << 20));

        // Blame, derived only by the backfill config, keeps its 1 MiB limit.
        assert!(
            on_request_differences(&before, &derived_data("available", Some(1 << 20))).is_empty()
        );

        // The available config would derive it with the enabled config's limit.
        let problems = on_request_differences(&before, &derived_data("available", Some(10 << 20)));
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(
            problems[0].starts_with("the types only backfill derives"),
            "{problems:?}"
        );

        // No config derives blame on request.
        let mut after = derived_data("available", Some(1 << 20));
        after
            .available_configs
            .get_mut("available")
            .expect("defined above")
            .types
            .remove(&DerivableType::BlameV2);
        assert_eq!(
            on_request_differences(&before, &after),
            vec!["no config derives on request every type only backfill derives"]
        );

        // A format counts too; one left unset is the default.
        let with_format = |format| DerivedDataConfig {
            enabled_config_name: "default".to_owned(),
            available_configs: HashMap::from([
                (
                    "default".to_owned(),
                    types_config(&[DerivableType::Unodes], None),
                ),
                (
                    "backfill".to_owned(),
                    DerivedDataTypesConfig {
                        git_delta_manifest_v3_config: format,
                        ..types_config(&[DerivableType::GitDeltaManifestsV3], None)
                    },
                ),
            ]),
            ..Default::default()
        };
        assert!(
            on_request_differences(
                &with_format(None),
                &with_format(Some(DEFAULT_GIT_DELTA_MANIFEST_V3_CONFIG))
            )
            .is_empty()
        );
        let small = GitDeltaManifestV3Config {
            max_inlined_object_size: 20,
            ..DEFAULT_GIT_DELTA_MANIFEST_V3_CONFIG
        };
        assert_eq!(
            on_request_differences(&with_format(Some(small)), &with_format(None)).len(),
            1
        );
    }

    #[mononoke::test]
    fn test_convert_loading() -> Result<()> {
        let mut config = RawRepoConfig {
            deep_sharding_config: Some(repos::RawShardingModeConfig {
                status: [
                    (RawShardedService::EDEN_API, false),
                    (RawShardedService::SOURCE_CONTROL_SERVICE, true),
                    (RawShardedService::ASYNC_REQUESTS_WORKER, true),
                    (RawShardedService::LARGE_FILES_SERVICE, true),
                    (RawShardedService::ALIAS_VERIFY, true),
                ]
                .into(),
                ..Default::default()
            }),
            lazy_loading_config: Some(repos::RawLazyLoadingConfig {
                sharded: Some([(RawShardedService::MONONOKE_GIT_SERVER, true)].into()),
                unsharded: Some(false),
                ..Default::default()
            }),
            ..Default::default()
        };
        let converted = convert_loading(&mut config)?;
        let on = |services: Vec<MononokeService>| {
            Some(RawPerServiceBool::per_service(RawServiceBools {
                services: Some(services.into_iter().map(|s| (s, true)).collect()),
                ..Default::default()
            }))
        };
        let loading = config.loading_config.clone().expect("converted");
        assert_eq!(
            loading.deep_sharded,
            on(vec![
                MononokeService::SCS_SERVER,
                MononokeService::ASYNC_REQUESTS_WORKER,
                MononokeService::BACKFILL_WORKER,
                MononokeService::LFS_SERVER,
                MononokeService::GIT_LFS_SERVER,
            ]),
            "the async worker's and the LFS server's names cover the backfill worker and the git \
             LFS server too"
        );
        assert_eq!(loading.lazy_loading, on(vec![MononokeService::GIT_SERVER]));
        assert!(config.deep_sharding_config.is_none() && config.lazy_loading_config.is_none());
        assert!(
            converted.contains(
                &"drops deep sharding for ALIAS_VERIFY, which no service uses".to_owned()
            ),
            "{converted:?}"
        );

        let mut unsharded = RawRepoConfig {
            lazy_loading_config: Some(repos::RawLazyLoadingConfig {
                unsharded: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(convert_loading(&mut unsharded).is_err());

        let deep = |status: Vec<ShardedService>| RepoConfig {
            deep_sharding_config: Some(metaconfig_types::ShardingModeConfig {
                status: status.into_iter().map(|s| (s, true)).collect(),
            }),
            ..Default::default()
        };
        assert_eq!(
            differences(
                &deep(vec![ShardedService::SourceControlService]),
                &deep(vec![])
            ),
            vec!["deep sharding or lazy loading changed".to_owned()]
        );
        Ok(())
    }

    #[mononoke::test]
    fn test_fold_tier_overrides() -> Result<()> {
        let config = |value: Value| -> RawRepoConfig { serde_json::from_value(value).unwrap() };
        fn json(value: impl Serialize) -> Value {
            let mut value = serde_json::to_value(value).unwrap();
            strip_nulls(&mut value);
            value
        }
        let polling = serde_json::json!({"wbc_update_mode": {"polling": {}}});
        let tailing = serde_json::json!({"tags_update_mode": {"tailing": {"category": "tags"}}});
        let mut spec = RepoSpec {
            repo_config: Some(config(serde_json::json!({
                "infinitepush": {"allow_writes": false, "namespace_pattern": "scratch/.+"},
                "commit_graph_config": {
                    "preloaded_commit_graph_blobstore_key": "preloaded",
                    "disable_commit_graph_v2_with_empty_common": false,
                },
                "bookmark_rules": {},
                "metadata_cache_config": polling,
            }))),
            tier_overrides: Some(
                [
                    (
                        "aosp_multi_repo_land".to_owned(),
                        config(serde_json::json!({
                            "infinitepush": {"allow_writes": true, "namespace_pattern": "scratch/.+"},
                            "bookmark_rules": {"all": {"includes": [{"regex": ".*"}]}},
                        })),
                    ),
                    (
                        "scs".to_owned(),
                        config(serde_json::json!({
                            "commit_graph_config": {"disable_commit_graph_v2_with_empty_common": false},
                            "bookmark_rules": {"all": {"includes": [{"regex": ".*"}]}},
                            "metadata_cache_config": tailing,
                        })),
                    ),
                ]
                .into(),
            ),
            ..Default::default()
        };
        let services = vec![
            (MononokeService::SCS_SERVER, "scs".to_owned()),
            (
                MononokeService::MULTI_REPO_LAND_SERVICE,
                "aosp_multi_repo_land".to_owned(),
            ),
        ];
        fold_tier_overrides(&mut spec, &services, None)?;
        assert!(spec.tier_overrides.is_none());
        let mut folded = serde_json::to_value(spec.repo_config.unwrap())?;
        strip_nulls(&mut folded);
        assert_eq!(
            folded["draft_writes"],
            json(RawPerServiceBool::per_service(RawServiceBools {
                others: Some(false),
                services: Some([(MononokeService::MULTI_REPO_LAND_SERVICE, true)].into()),
                ..Default::default()
            }))
        );
        assert_eq!(
            folded["commit_graph_config"]["preloaded_commit_graph_blobstore_key"],
            "preloaded"
        );
        assert_eq!(
            folded["commit_graph_config"]["preload"],
            json(RawPerServiceBool::per_service(RawServiceBools {
                services: Some([(MononokeService::SCS_SERVER, false)].into()),
                ..Default::default()
            }))
        );
        assert_eq!(
            folded["bookmark_rules"]["all"]["includes"][0]["regex"],
            ".*"
        );
        assert_eq!(
            folded["metadata_cache_config"]["tags_update_mode"], tailing["tags_update_mode"],
            "every service sees the modes any service used"
        );
        assert_eq!(
            folded["metadata_cache_config"]["tailing"],
            json(RawPerServiceBool::per_service(RawServiceBools {
                others: Some(false),
                services: Some([(MononokeService::SCS_SERVER, true)].into()),
                ..Default::default()
            })),
            "only the service whose tier tailed tails"
        );

        let mut some_rules = RepoSpec {
            tier_overrides: Some(
                [(
                    "scs".to_owned(),
                    config(serde_json::json!({
                        "bookmark_rules": {"all": {"includes": [{"regex": ".*"}]}},
                    })),
                )]
                .into(),
            ),
            ..Default::default()
        };
        let error = fold_tier_overrides(&mut some_rules, &services, None)
            .expect_err("every service applies the same bookmark rules");
        assert!(
            format!("{error}").contains("only some services apply bookmark rules"),
            "{error}"
        );

        let mut differing = RepoSpec {
            tier_overrides: Some(
                [(
                    "scs".to_owned(),
                    config(serde_json::json!({"phabricator_callsign": "SCS"})),
                )]
                .into(),
            ),
            ..Default::default()
        };
        let error = fold_tier_overrides(&mut differing, &services, None)
            .expect_err("a field with no per-service form can't differ by service");
        assert!(
            format!("{error}").contains("phabricator_callsign differs by service"),
            "{error}"
        );

        let mut unserved = RepoSpec {
            tier_overrides: Some([("gitimport".to_owned(), RawRepoConfig::default())].into()),
            ..Default::default()
        };
        let error = fold_tier_overrides(&mut unserved, &services, None)
            .expect_err("a tier without a service can't be folded");
        assert!(
            format!("{error}").contains("tier gitimport has an override"),
            "{error}"
        );

        // Services that preload a key the spec doesn't have turn preloading on.
        let preloading = |tier: &str, key: &str| {
            (
                tier.to_owned(),
                config(serde_json::json!({
                    "commit_graph_config": {
                        "preloaded_commit_graph_blobstore_key": key,
                        "disable_commit_graph_v2_with_empty_common": false,
                    },
                })),
            )
        };
        let mut spec = RepoSpec {
            repo_config: Some(config(serde_json::json!({
                "commit_graph_config": {"disable_commit_graph_v2_with_empty_common": false},
            }))),
            tier_overrides: Some([preloading("scs", "git_preloaded")].into()),
            ..Default::default()
        };
        fold_tier_overrides(&mut spec, &services, None)?;
        let folded = json(spec.repo_config.unwrap());
        assert_eq!(
            folded["commit_graph_config"]["preloaded_commit_graph_blobstore_key"],
            "git_preloaded"
        );
        assert_eq!(
            folded["commit_graph_config"]["preload"],
            json(RawPerServiceBool::per_service(RawServiceBools {
                others: Some(false),
                services: Some([(MononokeService::SCS_SERVER, true)].into()),
                ..Default::default()
            }))
        );

        let mut two_keys = RepoSpec {
            tier_overrides: Some(
                [
                    preloading("scs", "one"),
                    preloading("aosp_multi_repo_land", "two"),
                ]
                .into(),
            ),
            ..Default::default()
        };
        let error = fold_tier_overrides(&mut two_keys, &services, None)
            .expect_err("a repo has one preloaded key");
        assert!(
            format!("{error}").contains("different commit graph keys"),
            "{error}"
        );

        // A service without an override sees its preset's value: here the
        // land service tails the preset's category and SCS another.
        let tailing_to = |category: &str| {
            config(serde_json::json!({
                "metadata_cache_config": {"wbc_update_mode": {"tailing": {"category": category}}},
            }))
        };
        let presets: Presets = [("git".to_owned(), tailing_to("a"))].into();
        let mut over_preset = RepoSpec {
            preset: Some("git".to_owned()),
            tier_overrides: Some([("scs".to_owned(), tailing_to("b"))].into()),
            ..Default::default()
        };
        let error = fold_tier_overrides(&mut over_preset, &services, Some(&presets))
            .expect_err("the services tail different categories");
        assert!(
            format!("{error}").contains("different categories"),
            "{error}"
        );
        Ok(())
    }

    #[mononoke::test]
    fn test_per_service_metadata_cache() -> Result<()> {
        let config = |value: Value| Some(value);
        let tags = serde_json::json!({"tailing": {"category": "tags"}});
        let merged = per_service_metadata_cache(vec![
            (
                MononokeService::GIT_SERVER,
                config(serde_json::json!({"tags_update_mode": tags})),
            ),
            (
                MononokeService::BACKFILL_WORKER,
                config(serde_json::json!({
                    "wbc_update_mode": {"tailing": {"category": "bookmarks"}},
                    "tags_update_mode": {"polling": {}},
                })),
            ),
            (MononokeService::SCS_SERVER, None),
        ])?;
        assert_eq!(
            merged.tailing,
            Some(RawPerServiceBool::per_service(RawServiceBools {
                others: Some(false),
                services: Some([(MononokeService::GIT_SERVER, true)].into()),
                ..Default::default()
            })),
            "only the git server tails a category something reads"
        );
        let mut modes = serde_json::to_value(RawMetadataCacheConfig {
            tailing: None,
            ..merged
        })?;
        strip_nulls(&mut modes);
        assert_eq!(
            modes,
            serde_json::json!({
                "wbc_update_mode": {"tailing": {"category": "bookmarks"}},
                "tags_update_mode": tags,
            }),
            "every service sees every tailing mode"
        );

        let error = per_service_metadata_cache(vec![
            (
                MononokeService::GIT_SERVER,
                config(serde_json::json!({
                    "tags_update_mode": tags,
                    "content_refs_update_mode": {"tailing": {"category": "refs"}},
                })),
            ),
            (
                MononokeService::BACKFILL_WORKER,
                config(serde_json::json!({"tags_update_mode": tags})),
            ),
        ])
        .expect_err("a service tails all of the categories or none");
        assert!(format!("{error}").contains("tails only some"), "{error}");

        let error = per_service_metadata_cache(vec![
            (
                MononokeService::GIT_SERVER,
                config(serde_json::json!({"wbc_update_mode": {"tailing": {"category": "a"}}})),
            ),
            (
                MononokeService::BACKFILL_WORKER,
                config(serde_json::json!({"wbc_update_mode": {"tailing": {"category": "b"}}})),
            ),
        ])
        .expect_err("one category per mode");
        assert!(
            format!("{error}").contains("different categories for wbc_update_mode"),
            "{error}"
        );
        Ok(())
    }

    #[mononoke::test]
    fn test_labels() {
        let entry =
            |name: Option<&str>, regex: Option<&str>, inverse: Option<&str>| RawBookmarkConfig {
                name: name.map(str::to_owned),
                regex: regex.map(str::to_owned),
                inverse_regex: inverse.map(str::to_owned),
                ..Default::default()
            };
        assert_eq!(label(&entry(Some("heads/main"), None, None)), "main");
        assert_eq!(label(&entry(None, Some(".+"), None)), "all");
        assert_eq!(label(&entry(None, None, Some(".*scratch.*"))), "protected");
        assert_eq!(
            label(&entry(None, Some("^release/v[0-9]+$"), None)),
            "release_v_0_9"
        );
        assert_eq!(label(&entry(None, None, Some("^import/"))), "not_import");
        assert_eq!(
            label(&entry(Some("2024-branch"), None, None)),
            "bookmark_2024_branch"
        );
    }

    #[mononoke::test]
    fn test_repeated_exact_names_are_refused() -> Result<()> {
        let entry = |name: &str, hook: &str| RawBookmarkConfig {
            name: Some(name.to_owned()),
            hooks: vec![repos::RawBookmarkHook {
                hook_name: hook.to_owned(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let error = bookmark_rules(vec![entry("master", "a"), entry("master", "b")])
            .expect_err("only the last entry's hooks apply to master");
        assert!(
            format!("{error:#}").contains("bookmarks repeat the exact name master"),
            "{error:#}"
        );
        let rules = bookmark_rules(vec![entry("master", "a"), entry("release", "a")])?;
        assert_eq!(rules.len(), 2, "distinct names convert");
        Ok(())
    }
}
