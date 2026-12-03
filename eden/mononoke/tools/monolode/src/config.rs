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
//! Values are built as JSON, then deserialized into the generated thrift
//! types and run through `metaconfig_parser` before anything is written, so
//! a bad config fails in Monolode instead of in a server.

use std::collections::HashMap;
use std::path::Path;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use metaconfig_parser::parse_manifest_common_and_storage;
use metaconfig_parser::parse_repo_spec;
use repos::Deployment;
use repos::RepoSpec;
use repos::TierManifest;
use serde_json::Value;
use serde_json::json;

/// Derived data types every Monolode repo derives. Mirrors the production
/// new-repo template (`scm/mononoke/repos/common/default_git_repo_spec`)
/// plus the Mercurial types, `ccsm` (pushrebase's case-conflict check reads
/// it under the test JustKnobs) and `skeleton_manifests_v2`. The smoke test
/// derives all of these; if this list drifts from what the servers can
/// derive, that test is what fails.
pub(crate) const DERIVED_DATA_TYPES: &[&str] = &[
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
    "hgchangesets",
    "filenodes",
    "hg_augmented_manifests",
    "acl_manifests",
    "ccsm",
    "skeleton_manifests_v2",
];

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

pub(crate) fn storage_config(deployment_dir: &Path) -> Value {
    let data = deployment_dir.join("data");
    let sqlite = data.join("sqlite");
    json!({
        "repodata": {
            "blobstore": {"blob_files": {"path": data.join("blobs")}},
            "mutable_blobstore": {"blob_files": {"path": data.join("mutable_blobs")}},
            "metadata": {"local": {"local_db_path": sqlite}},
            "ephemeral_blobstore": {
                "blobstore": {"blob_files": {"path": data.join("ephemeral_blobs")}},
                "metadata": {"local": {"local_db_path": data.join("sqlite")}},
                "initial_bubble_lifespan_secs": 1000,
                "bubble_expiration_grace_secs": 1000,
                "bubble_deletion_mode": 0
            }
        }
    })
}

pub(crate) fn common_config(deployment_dir: &Path) -> Value {
    let data = deployment_dir.join("data");
    json!({
        "enable_http_control_api": true,
        "redaction_config": {
            "blobstore": "repodata",
            "redaction_sets_location": "scm/mononoke/redaction/redaction_sets"
        },
        "internal_identity": {"identity_type": "SERVICE_IDENTITY", "identity_data": "proxy"},
        "trusted_parties_allowlist": [
            {"identity_type": "SERVICE_IDENTITY", "identity_data": "proxy"}
        ],
        "async_requests_config": {
            "db_config": {"local": {"local_db_path": data.join("sqlite")}},
            "blobstore_config": {"blob_files": {"path": data.join("async_requests_blobs")}}
        }
    })
}

/// The shared repo config a preset name selects: storage, derived data,
/// hooks and service settings. Each RepoSpec then only adds its identity
/// and the preset name.
fn preset_config(types: &[&str]) -> Value {
    json!({
        "storage_config": "repodata",
        "derived_data_config": {
            "enabled_config_name": "default",
            "available_configs": {
                "default": {
                    "types": types,
                    "hg_set_committer_extra": true,
                    "mapping_key_prefixes": {"git_delta_manifests_v3": "r5."},
                    "git_delta_manifest_version": 3,
                    "git_delta_manifest_v3_config": {
                        "max_inlined_object_size": 100000,
                        "max_inlined_delta_size": 100000,
                        "delta_chunk_size": 1000000,
                        "entry_chunk_size": 1000000
                    },
                    // Local SQLite has one connection: every sharded
                    // mapping must use shard 0 (the production
                    // template's 1 and 2 fail to load).
                    "xdb_mapping_shard_ids": {
                        "history_manifests": 0,
                        "blame_v3": 0,
                        "fastlog_v2": 0
                    }
                }
            }
        },
        "hook_manager_params": {"disable_acl_checker": true, "all_hooks_bypassed": false},
        "infinitepush": {"allow_writes": true, "namespace_pattern": "(^scratch/.*)"},
        "source_control_service": {
            "permit_writes": true,
            "permit_service_writes": true,
            "permit_commits_without_parents": true
        },
        "git_configs": {
            "git_bundle_uri_config": {
                "uri_generator_type": {"local_fs": {}},
                "trusted_only": false
            }
        },
        "filestore": {"chunk_size": 786432, "concurrency": 24}
    })
}

/// The MononokeService values (repos.thrift) a local deployment runs:
/// COMMAND for one-shot tools, then the servers.
pub(crate) const LOCAL_SERVICES: &[i32] = &[1, 2, 3, 4, 5, 7];

pub(crate) fn empty_deployment(deployment_dir: &Path, deployment: &str) -> Value {
    let services: serde_json::Map<String, Value> = LOCAL_SERVICES
        .iter()
        .map(|s| (s.to_string(), json!({"legacy_tier": deployment})))
        .collect();
    json!({
        "common": common_config(deployment_dir),
        "storage": storage_config(deployment_dir),
        "services": services,
        "repos": [],
        "service_groups": {"local": LOCAL_SERVICES},
        "presets": {
            "hg": preset_config(DERIVED_DATA_TYPES),
            "git": preset_config(GIT_DERIVED_DATA_TYPES)
        }
    })
}

pub(crate) const GIT_DERIVED_DATA_TYPES: &[&str] = &[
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

fn repo_spec(repo_name: &str, repo_id: i32, scheme: i32, preset: &str) -> Value {
    json!({
        "repo_id": repo_id,
        "repo_name": repo_name,
        "hipster_acl": "default",
        "enabled": true,
        "readonly": false,
        "default_commit_identity_scheme": scheme,
        "tiers": [],
        "t_shirt_size": 0,
        "sharding_regions": 1,
        "preset": preset
    })
}

/// A Mercurial-personality RepoSpec. Commit identity scheme 2 is
/// `RawCommitIdentityScheme::HG`.
pub(crate) fn hg_repo_spec(repo_name: &str, repo_id: i32) -> Value {
    repo_spec(repo_name, repo_id, 2, "hg")
}

/// A Git-personality RepoSpec. Commit identity scheme 3 is
/// `RawCommitIdentityScheme::GIT`. Bookmarks for git repos live under
/// `heads/` (the git server serves only `heads/*` as branches).
pub(crate) fn git_repo_spec(repo_name: &str, repo_id: i32) -> Value {
    repo_spec(repo_name, repo_id, 3, "git")
}

/// Commit identity scheme of a repo, from its RepoSpec
/// (`default_commit_identity_scheme`: 2 is Mercurial, 3 is Git).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RepoScheme {
    Hg,
    Git,
}

pub(crate) fn repo_scheme(config_dir: &Path, repo_name: &str) -> Result<RepoScheme> {
    let spec = read_json(&repo_spec_path(config_dir, repo_name))?;
    let scheme = spec["default_commit_identity_scheme"]
        .as_i64()
        .ok_or_else(|| anyhow::anyhow!("RepoSpec for {repo_name} has no commit identity scheme"))?;
    match scheme {
        2 => Ok(RepoScheme::Hg),
        3 => Ok(RepoScheme::Git),
        other => {
            anyhow::bail!("RepoSpec for {repo_name} has unknown commit identity scheme {other}")
        }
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

pub(crate) fn read_json(path: &Path) -> Result<Value> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
}

/// Write JSON atomically: a sibling temp file renamed into place, so a
/// reader (including a running server's config watcher) never sees a
/// partial file.
pub(crate) fn write_json_atomic(path: &Path, value: &Value) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    let tmp = path.with_extension("tmp");
    let text = serde_json::to_string_pretty(value)?;
    std::fs::write(&tmp, format!("{text}\n"))
        .with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("renaming into {}", path.display()))?;
    Ok(())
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
        manifest["repos"] = json!([{"repo_name": "a", "repo_id": 1}]);
        assert_eq!(allocate_repo_id(&manifest, None).unwrap(), 2);
        assert!(allocate_repo_id(&manifest, Some(1)).is_err());
        assert_eq!(allocate_repo_id(&manifest, Some(7)).unwrap(), 7);
    }
}
