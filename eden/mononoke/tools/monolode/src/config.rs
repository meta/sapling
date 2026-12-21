/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Production-format config generation for a local deployment: one
//! Deployment plus one RepoSpec per repo, written as JSON under the
//! deployment's `--config` root (`deployments/` and `repos/`).
//!
//! Configs are built as the generated thrift types and written as thrift
//! SimpleJSON (the format the servers read), then run through
//! `metaconfig_parser` before anything is written, so a bad config fails
//! in Monolode instead of in a server.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use fbthrift::ThriftEnum;
use fbthrift::simplejson_protocol;
use metaconfig_parser::parse_manifest_common_and_storage;
use metaconfig_parser::parse_repo_spec;
use repos::Deployment;
use repos::DeploymentRepo;
use repos::LoadingProfile;
use repos::MononokeService;
use repos::RawAllowlistIdentity;
use repos::RawAsyncRequestsConfig;
use repos::RawBlobstoreConfig;
use repos::RawBlobstoreFilePath;
use repos::RawBubbleDeletionMode;
use repos::RawCommitCloudConfig;
use repos::RawCommitIdentityScheme;
use repos::RawCommonConfig;
use repos::RawDbConfig;
use repos::RawDbLocal;
use repos::RawDerivedDataConfig;
use repos::RawDerivedDataRegeneration;
use repos::RawDerivedDataState;
use repos::RawDerivedTypeSettings;
use repos::RawEphemeralBlobstoreConfig;
use repos::RawFilestoreParams;
use repos::RawGitBundleURIConfig;
use repos::RawGitConfigs;
use repos::RawGitDeltaManifestV3RegenerationConfig;
use repos::RawHgChangesetsRegenerationConfig;
use repos::RawHookManagerParams;
use repos::RawInfinitepushParams;
use repos::RawMetadataConfig;
use repos::RawPerServiceBool;
use repos::RawRedactionConfig;
use repos::RawRepoConfig;
use repos::RawSourceControlServiceParams;
use repos::RawStorageConfig;
use repos::RawUriGeneratorType;
use repos::RepoSpec;
use repos::ServiceConfig;
use repos::ShardingRegions;
use repos::TShirtSize;
use repos::TierManifest;
use serde_json::Value;
use strum::VariantArray;

use crate::deployment::write_atomic;
use crate::services::Service;

/// Derived data types every Monolode repo derives. Mirrors the production
/// new-repo template (`scm/mononoke/repos/common/default_git_repo_spec`)
/// plus `ccsm` (pushrebase's case-conflict check reads it under the test
/// JustKnobs) and `skeleton_manifests_v2`. The smoke test derives all of
/// these; if this list drifts from what the servers can derive, that
/// test is what fails.
const DERIVED_DATA_TYPES: &[&str] = &[
    "blame",
    "blame_v3",
    "bssm_v3",
    "changeset_info",
    "content_manifests",
    "deleted_manifest",
    "fastlog",
    "fastlog_v2",
    "fsnodes",
    "git_commits",
    "git_delta_manifests_v3",
    "history_manifests",
    "skeleton_manifests",
    "unodes",
    "ccsm",
    "skeleton_manifests_v2",
];

/// The loading profile of every repo of a local deployment: every local
/// service serves it and builds it at startup.
const LOCAL_LOADING_PROFILE: &str = "local";

/// The Mercurial types Mercurial-personality repos derive as well.
const HG_DERIVED_DATA_TYPES: &[&str] = &[
    "hgchangesets",
    "filenodes",
    "hg_augmented_manifests",
    "acl_manifests",
];

/// A config value as JSON in the format the servers read: thrift
/// SimpleJSON, which leaves unset optional fields out.
pub(crate) fn to_json<T: simplejson_protocol::Serializable>(value: T) -> Value {
    serde_json::from_slice(&simplejson_protocol::serialize(value))
        .expect("thrift SimpleJSON is valid JSON")
}

/// The deployment file under a `--config` root.
pub(crate) fn deployment_path(config_dir: &Path, deployment: &str) -> std::path::PathBuf {
    config_dir
        .join("deployments")
        .join(format!("{deployment}.json"))
}

/// A repo's RepoSpec path within `repos/`, as the deployment records it.
pub(crate) fn spec_path(repo_name: &str) -> String {
    format!("local/{repo_name}")
}

pub(crate) fn repo_spec_path(config_dir: &Path, repo_name: &str) -> std::path::PathBuf {
    config_dir
        .join("repos")
        .join(format!("{}.json", spec_path(repo_name)))
}

fn blob_files(path: &Path) -> RawBlobstoreConfig {
    RawBlobstoreConfig::blob_files(RawBlobstoreFilePath {
        path: path.display().to_string(),
    })
}

fn local_db(path: &Path) -> RawDbLocal {
    RawDbLocal {
        local_db_path: path.display().to_string(),
    }
}

/// The SQLite file holding the local deployment's metadata tables:
/// Mononoke keeps a local database as `sqlite_dbs` in its directory.
pub(crate) fn sqlite_db_path(deployment_dir: &Path) -> PathBuf {
    deployment_dir.join("data/sqlite/sqlite_dbs")
}

fn storage_config(deployment_dir: &Path) -> RawStorageConfig {
    let data = deployment_dir.join("data");
    let sqlite = data.join("sqlite");
    RawStorageConfig {
        blobstore: blob_files(&data.join("blobs")),
        mutable_blobstore: blob_files(&data.join("mutable_blobs")),
        metadata: RawMetadataConfig::local(local_db(&sqlite)),
        ephemeral_blobstore: Some(RawEphemeralBlobstoreConfig {
            blobstore: blob_files(&data.join("ephemeral_blobs")),
            metadata: RawDbConfig::local(local_db(&sqlite)),
            initial_bubble_lifespan_secs: 1000,
            bubble_expiration_grace_secs: 1000,
            bubble_deletion_mode: RawBubbleDeletionMode::DISABLED,
        }),
        ..Default::default()
    }
}

/// The identity the servers trust as each other: the test certificates'
/// `proxy` service identity.
fn proxy_identity() -> RawAllowlistIdentity {
    RawAllowlistIdentity {
        identity_type: "SERVICE_IDENTITY".to_owned(),
        identity_data: "proxy".to_owned(),
    }
}

fn common_config(deployment_dir: &Path) -> RawCommonConfig {
    let data = deployment_dir.join("data");
    RawCommonConfig {
        enable_http_control_api: Some(true),
        redaction_config: Some(RawRedactionConfig {
            blobstore: "repodata".to_owned(),
            redaction_sets_location: "scm/mononoke/redaction/redaction_sets".to_owned(),
            ..Default::default()
        }),
        internal_identity: Some(proxy_identity()),
        trusted_parties_allowlist: Some(vec![proxy_identity()]),
        async_requests_config: Some(RawAsyncRequestsConfig {
            db_config: RawDbConfig::local(local_db(&data.join("sqlite"))),
            blobstore_config: blob_files(&data.join("async_requests_blobs")),
        }),
        ..Default::default()
    }
}

/// Every type of `types` ENABLED, keyed as the production template keys it
/// (git delta manifests v3 at r5, the others at r1). On local storage every
/// XDB-mapped type takes shard 0.
fn derived_data_types(types: &[&[&str]]) -> BTreeMap<String, RawDerivedTypeSettings> {
    types
        .iter()
        .flat_map(|types| types.iter())
        .map(|derived_type| {
            let (regeneration, settings) = match *derived_type {
                "git_delta_manifests_v3" => (
                    "r5",
                    RawDerivedDataRegeneration {
                        git_delta_manifest_v3_config: Some(
                            RawGitDeltaManifestV3RegenerationConfig {
                                max_inlined_object_size: Some(100_000),
                                max_inlined_delta_size: Some(100_000),
                                delta_chunk_size: Some(1_000_000),
                                entry_chunk_size: Some(1_000_000),
                            },
                        ),
                        ..Default::default()
                    },
                ),
                "hgchangesets" => (
                    "r1",
                    RawDerivedDataRegeneration {
                        hg_changesets_config: Some(RawHgChangesetsRegenerationConfig {
                            set_committer_extra: Some(true),
                        }),
                        ..Default::default()
                    },
                ),
                _ => ("r1", RawDerivedDataRegeneration::default()),
            };
            let regeneration_settings = RawDerivedDataRegeneration {
                state: Some(RawDerivedDataState::ENABLED),
                ..settings
            };
            (
                derived_type.to_string(),
                RawDerivedTypeSettings {
                    regenerations: Some(BTreeMap::from([(
                        regeneration.to_owned(),
                        regeneration_settings,
                    )])),
                    ..Default::default()
                },
            )
        })
        .collect()
}

/// The shared repo config a preset name selects: storage, derived data,
/// hooks and service settings. Each RepoSpec then only adds its identity
/// and the preset name.
fn preset_config(types: &[&[&str]]) -> RawRepoConfig {
    RawRepoConfig {
        storage_config: Some("repodata".to_owned()),
        derived_data_config: Some(RawDerivedDataConfig {
            types: Some(derived_data_types(types)),
            ..Default::default()
        }),
        hook_manager_params: Some(RawHookManagerParams {
            disable_acl_checker: true,
            all_hooks_bypassed: false,
            ..Default::default()
        }),
        infinitepush: Some(RawInfinitepushParams {
            allow_writes: None,
            namespace_pattern: Some("(^scratch/.*)".to_owned()),
        }),
        draft_writes: Some(RawPerServiceBool::all(true)),
        source_control_service: Some(RawSourceControlServiceParams {
            permit_writes: true,
            permit_service_writes: true,
            permit_commits_without_parents: true,
            ..Default::default()
        }),
        git_configs: Some(RawGitConfigs {
            git_bundle_uri_config: Some(RawGitBundleURIConfig {
                uri_generator_type: RawUriGeneratorType::local_fs(Default::default()),
                trusted_only: false,
            }),
            ..Default::default()
        }),
        filestore: Some(RawFilestoreParams {
            chunk_size: 786432,
            concurrency: 24,
        }),
        // Commit cloud would otherwise announce every workspace update to the
        // production notification service. Drop this once Mononoke stops
        // publishing those notifications.
        commit_cloud_config: Some(RawCommitCloudConfig {
            mocked_employees: Vec::new(),
            disable_interngraph_notification: true,
        }),
        ..Default::default()
    }
}

/// The MononokeServices a local deployment runs: COMMAND for one-shot
/// tools, each service, and the services gitimport and the git bundle
/// generator load as.
fn local_services() -> Vec<MononokeService> {
    let mut services = vec![MononokeService::COMMAND];
    services.extend(Service::VARIANTS.iter().map(|s| s.mononoke_service()));
    services.extend([
        MononokeService::GITIMPORT,
        MononokeService::GIT_BUNDLE_GENERATOR,
    ]);
    services
}

pub(crate) fn empty_deployment(deployment_dir: &Path, deployment: &str) -> Value {
    let services = local_services();
    to_json(&Deployment {
        common: common_config(deployment_dir),
        storage: BTreeMap::from([("repodata".to_owned(), storage_config(deployment_dir))]),
        services: services
            .iter()
            .map(|service| {
                let config = ServiceConfig {
                    legacy_tier: deployment.to_owned(),
                    ..Default::default()
                };
                (*service, config)
            })
            .collect(),
        repos: Vec::new(),
        loading_profiles: BTreeMap::from([(
            LOCAL_LOADING_PROFILE.to_owned(),
            LoadingProfile {
                services,
                ..Default::default()
            },
        )]),
        presets: Some(BTreeMap::from([
            (
                "hg".to_owned(),
                preset_config(&[DERIVED_DATA_TYPES, HG_DERIVED_DATA_TYPES]),
            ),
            ("git".to_owned(), preset_config(&[DERIVED_DATA_TYPES])),
        ])),
        ..Default::default()
    })
}

/// The Deployment's entry for a repo, served by every local service.
pub(crate) fn deployment_repo(repo_name: &str, repo_id: i32) -> Value {
    to_json(&DeploymentRepo {
        repo_name: repo_name.to_owned(),
        repo_id,
        spec_path: spec_path(repo_name),
        enabled: Some(true),
        loading_profile: LOCAL_LOADING_PROFILE.to_owned(),
        ..Default::default()
    })
}

fn repo_spec(
    repo_name: &str,
    repo_id: i32,
    scheme: RawCommitIdentityScheme,
    preset: &str,
) -> Value {
    to_json(&RepoSpec {
        repo_id,
        repo_name: repo_name.to_owned(),
        hipster_acl: "default".to_owned(),
        enabled: true,
        readonly: false,
        default_commit_identity_scheme: scheme,
        tiers: Vec::new(),
        t_shirt_size: TShirtSize::SMALL,
        sharding_regions: ShardingRegions::BGM_ONLY_REGIONS,
        preset: Some(preset.to_owned()),
        ..Default::default()
    })
}

/// A Mercurial-personality RepoSpec.
pub(crate) fn hg_repo_spec(repo_name: &str, repo_id: i32) -> Value {
    repo_spec(repo_name, repo_id, RawCommitIdentityScheme::HG, "hg")
}

/// A Git-personality RepoSpec. Bookmarks for git repos live under
/// `heads/` (the git server serves only `heads/*` as branches).
pub(crate) fn git_repo_spec(repo_name: &str, repo_id: i32) -> Value {
    repo_spec(repo_name, repo_id, RawCommitIdentityScheme::GIT, "git")
}

/// A repo's personality: the commit identity scheme its RepoSpec names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RepoScheme {
    Hg,
    Git,
}

pub(crate) fn repo_scheme(config_dir: &Path, repo_name: &str) -> Result<RepoScheme> {
    let spec: RepoSpec = serde_json::from_value(read_json(&repo_spec_path(config_dir, repo_name))?)
        .with_context(|| format!("RepoSpec for {repo_name} does not deserialize"))?;
    match spec.default_commit_identity_scheme {
        RawCommitIdentityScheme::HG => Ok(RepoScheme::Hg),
        RawCommitIdentityScheme::GIT => Ok(RepoScheme::Git),
        other => Err(anyhow!(
            "RepoSpec for {repo_name} has commit identity scheme {}, which Monolode does not serve",
            other
                .variant_name()
                .map_or_else(|| other.inner_value().to_string(), str::to_owned)
        )),
    }
}

/// Deserialize into the generated thrift types and run the same parsing the
/// servers run, so an invalid manifest or RepoSpec is rejected here.
pub(crate) fn validate(deployment: &Value, specs: &[Value]) -> Result<()> {
    let deployment: Deployment = serde_json::from_value(deployment.clone())
        .context("deployment does not deserialize as a Deployment")?;
    let manifest = TierManifest {
        repos: vec![],
        common: deployment.common.clone(),
        storage: deployment.storage.clone().into_iter().collect(),
        p4_servers: deployment.p4_servers.clone(),
        ..Default::default()
    };
    parse_manifest_common_and_storage(&manifest)
        .context("deployment common/storage config does not parse")?;
    let storage: HashMap<String, repos::RawStorageConfig> =
        deployment.storage.clone().into_iter().collect();
    let presets: metaconfig_parser::Presets = deployment
        .presets
        .clone()
        .unwrap_or_default()
        .into_iter()
        .collect();
    for spec in specs {
        let spec: RepoSpec =
            serde_json::from_value(spec.clone()).context("RepoSpec does not deserialize")?;
        let name = spec.repo_name.clone();
        parse_repo_spec(spec, "local", &storage, Some(&presets))
            .with_context(|| format!("RepoSpec for repo {name} does not parse"))?;
    }
    Ok(())
}

/// The keys the production server reads to find which services serve each
/// repo, until it reads loading profiles: each profile as a service group of
/// the same name, and each repo naming its profile's group. Monolode writes
/// them beside the profiles and drops them on reading, so the production
/// server it can run (`init --prod`, the prod Trinity smoke tests) still finds
/// the repos. Delete once the production server reads loading profiles.
const LEGACY_SERVICE_GROUPS: &str = "service_groups";

fn add_legacy_service_groups(deployment: &mut Value) {
    let groups: serde_json::Map<String, Value> = deployment["loading_profiles"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(name, profile)| (name.clone(), profile["services"].clone()))
        .collect();
    deployment[LEGACY_SERVICE_GROUPS] = Value::Object(groups);
    for repo in deployment["repos"].as_array_mut().into_iter().flatten() {
        let profile = repo["loading_profile"].clone();
        repo[LEGACY_SERVICE_GROUPS] = Value::Array(vec![profile]);
    }
}

fn remove_legacy_service_groups(deployment: &mut Value) {
    if let Some(deployment) = deployment.as_object_mut() {
        deployment.remove(LEGACY_SERVICE_GROUPS);
    }
    for repo in deployment["repos"].as_array_mut().into_iter().flatten() {
        if let Some(repo) = repo.as_object_mut() {
            repo.remove(LEGACY_SERVICE_GROUPS);
        }
    }
}

/// The deployment at `path`, without the keys only the production server
/// reads.
pub(crate) fn read_deployment(path: &Path) -> Result<Value> {
    let mut deployment = read_json(path)?;
    remove_legacy_service_groups(&mut deployment);
    Ok(deployment)
}

/// Write `deployment` atomically, with the keys the production server reads.
pub(crate) fn write_deployment(path: &Path, deployment: &Value) -> Result<()> {
    let mut deployment = deployment.clone();
    add_legacy_service_groups(&mut deployment);
    write_json_atomic(path, &deployment)
}

pub(crate) fn read_json(path: &Path) -> Result<Value> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
}

/// Write JSON atomically: a sibling temp file renamed into place, so a
/// reader (including a running server's config watcher) never sees a
/// partial file.
pub(crate) fn write_json_atomic(path: &Path, value: &Value) -> Result<()> {
    write_atomic(path, &format!("{}\n", serde_json::to_string_pretty(value)?))
}

pub(crate) fn repo_names(deployment: &Value) -> Vec<String> {
    deployment["repos"]
        .as_array()
        .map(|repos| {
            repos
                .iter()
                .filter_map(|r| r["repo_name"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) fn allocate_repo_id(deployment: &Value, requested: Option<i32>) -> Result<i32> {
    let used: Vec<i32> = deployment["repos"]
        .as_array()
        .map(|repos| {
            repos
                .iter()
                .filter_map(|r| r["repo_id"].as_i64().map(|id| id as i32))
                .collect()
        })
        .unwrap_or_default();
    match requested {
        Some(id) => {
            if used.contains(&id) {
                bail!("repo id {id} is already in use in this local deployment");
            }
            Ok(id)
        }
        None => Ok(used.iter().max().map_or(1, |max| max + 1)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn deployment_dir() -> std::path::PathBuf {
        Path::new("/tmp/example-deployment").to_path_buf()
    }

    #[test]
    fn empty_deployment_validates() {
        let deployment = empty_deployment(&deployment_dir(), "test");
        validate(&deployment, &[]).expect("empty deployment should validate");
        assert!(
            !deployment.to_string().contains("null"),
            "unset optional fields are left out, as in production configs"
        );
        assert_eq!(
            deployment["loading_profiles"]["local"]["services"],
            serde_json::json!([1, 2, 3, 4, 5, 7, 24, 20]),
            "COMMAND, the MononokeService of each local service, then GITIMPORT and GIT_BUNDLE_GENERATOR"
        );
    }

    #[test]
    fn written_deployments_name_service_groups_for_the_production_server() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("deployment");
        let mut deployment = empty_deployment(dir.path(), "test");
        deployment["repos"] = serde_json::json!([deployment_repo("repo", 1)]);
        write_deployment(&path, &deployment).expect("write");

        let written = read_json(&path).expect("read");
        assert_eq!(
            written["service_groups"]["local"], written["loading_profiles"]["local"]["services"],
            "each loading profile is a service group of the same name"
        );
        assert_eq!(
            written["repos"][0]["service_groups"],
            serde_json::json!(["local"])
        );
        validate(&written, &[]).expect("readers of loading profiles ignore the groups");
        assert_eq!(
            read_deployment(&path).expect("read"),
            deployment,
            "Monolode drops the groups on reading"
        );
    }

    #[test]
    fn presets_turn_off_commit_cloud_notifications() {
        let deployment = empty_deployment(&deployment_dir(), "test");
        for preset in ["hg", "git"] {
            assert_eq!(
                deployment["presets"][preset]["commit_cloud_config"]["disable_interngraph_notification"],
                true,
                "the {preset} preset sends no commit cloud notifications"
            );
        }
    }

    #[test]
    fn hg_preset_adds_the_mercurial_types() {
        let deployment = empty_deployment(&deployment_dir(), "test");
        let types = |preset: &str| {
            deployment["presets"][preset]["derived_data_config"]["types"]
                .as_object()
                .expect("types")
                .len()
        };
        assert_eq!(types("git"), DERIVED_DATA_TYPES.len());
        assert_eq!(
            types("hg"),
            DERIVED_DATA_TYPES.len() + HG_DERIVED_DATA_TYPES.len()
        );
    }

    #[test]
    fn repo_scheme_reads_the_spec() {
        let dir = tempfile::tempdir().expect("tempdir");
        for (name, spec, scheme) in [
            ("hgrepo", hg_repo_spec("hgrepo", 1), RepoScheme::Hg),
            ("gitrepo", git_repo_spec("gitrepo", 2), RepoScheme::Git),
        ] {
            write_json_atomic(&repo_spec_path(dir.path(), name), &spec).expect("write spec");
            assert_eq!(repo_scheme(dir.path(), name).expect("scheme"), scheme);
        }
    }

    #[test]
    fn hg_repo_spec_validates() {
        let deployment = empty_deployment(&deployment_dir(), "test");
        let spec = hg_repo_spec("repo", 1);
        validate(&deployment, &[spec]).expect("hg RepoSpec should validate");
    }

    #[test]
    fn git_repo_spec_validates() {
        let deployment = empty_deployment(&deployment_dir(), "test");
        let spec = git_repo_spec("gitrepo", 1);
        assert_eq!(spec["default_commit_identity_scheme"], 3);
        validate(&deployment, &[spec]).expect("git RepoSpec should validate");
    }

    #[test]
    fn repo_ids_allocate_sequentially_from_one() {
        let mut manifest = empty_deployment(&deployment_dir(), "test");
        assert_eq!(allocate_repo_id(&manifest, None).unwrap(), 1);
        manifest["repos"] = serde_json::json!([{"repo_name": "a", "repo_id": 1}]);
        assert_eq!(allocate_repo_id(&manifest, None).unwrap(), 2);
        assert!(allocate_repo_id(&manifest, Some(1)).is_err());
        assert_eq!(allocate_repo_id(&manifest, Some(7)).unwrap(), 7);
    }
}
