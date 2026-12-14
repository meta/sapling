/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Subscriptions, checked against a model over random histories.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use proptest::prop_assert;
use proptest::prop_assert_eq;
use proptest::test_runner::Config as ProptestConfig;
use proptest::test_runner::TestCaseError;
use proptest::test_runner::TestRunner;

use super::*;
use crate::MononokeConfigs;
use crate::SubscriptionDrift;

/// The repos of the model; all but `out` are in the job's scope.
const MODEL_REPOS: [&str; 4] = ["r0", "r1", "r2", "out"];
const OUT_OF_SCOPE: usize = 3;

fn model_spec_path(repo: usize, path: u8) -> String {
    format!("test/repos/{}/{path}", MODEL_REPOS[repo])
}

/// A spec whose version shows in the repo config as its ACL.
fn model_spec_json(repo: usize, version: u8) -> String {
    serde_json::to_string(&RepoSpec {
        repo_id: repo as i32 + 1,
        repo_name: MODEL_REPOS[repo].to_owned(),
        hipster_acl: format!("v{version}"),
        enabled: true,
        default_commit_identity_scheme: repos::RawCommitIdentityScheme::GIT,
        repo_config: Some(repos::RawRepoConfig {
            storage_config: Some(TEST_STORAGE.to_owned()),
            ..Default::default()
        }),
        ..Default::default()
    })
    .expect("RepoSpec serializes")
}

#[derive(Clone, Debug)]
enum ModelOp {
    /// Put the repo in the manifest, deep-sharded or not and at one of two
    /// spec paths, or take it out.
    Manifest(usize, Option<(bool, u8)>),
    /// Write a new version of the spec at one of the repo's paths.
    Spec(usize, u8, u8),
    /// ShardManager assigns the repo here, or a request loads it.
    Hold(usize),
    /// ShardManager drops the repo, if it is deep-sharded.
    Release(usize),
}

fn model_op() -> impl proptest::strategy::Strategy<Value = ModelOp> {
    use proptest::prelude::*;
    prop_oneof![
        (0..4usize, proptest::option::of((any::<bool>(), 0..2u8)))
            .prop_map(|(repo, entry)| ModelOp::Manifest(repo, entry)),
        (0..4usize, 0..2u8, 0..3u8)
            .prop_map(|(repo, path, version)| ModelOp::Spec(repo, path, version)),
        (0..4usize).prop_map(ModelOp::Hold),
        (0..4usize).prop_map(ModelOp::Release),
    ]
}

/// The repos the repos manager holds, as the model sees them: the shallow
/// manifest repos in scope, which reconcile builds, and the repos assigned or
/// loaded here, until they leave the manifest or ShardManager drops them.
#[derive(Default)]
struct Model {
    manifest: BTreeMap<usize, (bool, u8)>,
    versions: HashMap<(usize, u8), u8>,
    held: BTreeSet<usize>,
}

impl Model {
    fn manifest(&self) -> TierManifest {
        good_manifest(
            "tier",
            self.manifest
                .iter()
                .map(|(&repo, &(is_deep_sharded, path))| TierRepoEntry {
                    repo_name: MODEL_REPOS[repo].to_owned(),
                    repo_id: repo as i32 + 1,
                    config_path: model_spec_path(repo, path),
                    is_deep_sharded,
                    ..Default::default()
                })
                .collect(),
        )
    }

    fn names(repos: impl IntoIterator<Item = usize>) -> Vec<String> {
        let mut names: Vec<String> = repos
            .into_iter()
            .map(|repo| MODEL_REPOS[repo].to_owned())
            .collect();
        names.sort();
        names
    }
}

/// Runs `ops` against `MononokeConfigs` and the watcher's manifest pass, and
/// checks after each that the subscriptions are those the model holds, at the
/// paths the manifest names, that nothing unsubscribed is cached, that the
/// served repos are the manifest's repos in scope, and that a repo loaded
/// afresh reads its spec as it is then.
async fn check_model_history(ops: Vec<ModelOp>) -> Result<(), TestCaseError> {
    let mut fx = ReloadFixture::new_narrowed(
        &good_manifest("tier", vec![]),
        // Every model repo but `out`.
        RepoScope::Matching(Regex::new("^r[0-2]$").unwrap()),
    );
    for repo in 0..MODEL_REPOS.len() {
        for path in 0..2 {
            fx.source.insert_config(
                &model_spec_path(repo, path),
                &model_spec_json(repo, 0),
                ModificationTime::UnixTimestamp(0),
            );
        }
    }
    fx.run().await;
    let configs = MononokeConfigs {
        repo_configs: fx.repo_configs.clone(),
        storage_configs: fx.storage_configs.clone(),
        update_receivers: fx.receivers.clone(),
        maybe_config_updater: None,
        maybe_liveness_updater: None,
        manifest_source: Some(fx.manifest.clone()),
        repo_handles: fx.repo_handles.clone(),
        config_store: Some(fx.store.clone()),
        repo_config_store: Some(fx.store.clone()),
        tier_name: Some("test_tier".to_owned()),
        settings_service: None,
        repo_handle_event_tx: None,
    };

    let mut model = Model::default();
    for (step, op) in ops.into_iter().enumerate() {
        let timestamp = step as u64 + 1;
        match op.clone() {
            ModelOp::Manifest(repo, entry) => {
                match entry {
                    Some(entry) => {
                        model.manifest.insert(repo, entry);
                    }
                    None => {
                        model.manifest.remove(&repo);
                        model.held.remove(&repo);
                    }
                }
                let shallow_in_scope: Vec<usize> = model
                    .manifest
                    .iter()
                    .filter(|(repo, (deep, _))| !deep && **repo != OUT_OF_SCOPE)
                    .map(|(repo, _)| *repo)
                    .collect();
                model.held.extend(shallow_in_scope);
                fx.swap_manifest(&model.manifest(), timestamp);
                fx.run().await;
            }
            ModelOp::Spec(repo, path, version) => {
                model.versions.insert((repo, path), version);
                fx.put_spec(
                    &model_spec_path(repo, path),
                    &model_spec_json(repo, version),
                    timestamp,
                );
            }
            ModelOp::Hold(repo) => {
                let Some(&(_, path)) = model.manifest.get(&repo) else {
                    continue;
                };
                let name = MODEL_REPOS[repo];
                if repo == OUT_OF_SCOPE {
                    prop_assert!(
                        configs.get_or_load_repo_config(name).is_err(),
                        "{:?}: a repo outside the scope is not in the manifest",
                        op
                    );
                    continue;
                }
                let cached = configs.repo_configs.load().repos.contains_key(name);
                let config = configs
                    .get_or_load_repo_config(name)
                    .map_err(|e| TestCaseError::fail(format!("{op:?}: {e:#}")))?;
                model.held.insert(repo);
                if !cached {
                    let version = model.versions.get(&(repo, path)).copied().unwrap_or(0);
                    prop_assert_eq!(
                        config.hipster_acl,
                        Some(format!("v{version}")),
                        "{:?}: a repo loaded afresh reads its spec as it is now",
                        op
                    );
                }
            }
            ModelOp::Release(repo) => {
                let deep = model.manifest.get(&repo).is_some_and(|(deep, _)| *deep);
                if !deep || !model.held.remove(&repo) {
                    continue;
                }
                configs.remove_repo_config_handle(MODEL_REPOS[repo]);
            }
        }

        let held: HashSet<String> = Model::names(model.held.iter().copied())
            .into_iter()
            .collect();
        prop_assert_eq!(
            configs.subscription_drift(&held),
            Some(SubscriptionDrift {
                subscriptions: held.len(),
                missing: vec![],
                extra: vec![],
            }),
            "{:?}: the subscriptions are the repos held",
            op
        );
        let subscribed: HashMap<String, String> = configs
            .repo_handles
            .read()
            .expect("not poisoned")
            .iter()
            .map(|(name, subscription)| (name.clone(), subscription.config_path.clone()))
            .collect();
        for (repo, (_, path)) in &model.manifest {
            if let Some(config_path) = subscribed.get(MODEL_REPOS[*repo]) {
                prop_assert_eq!(
                    config_path,
                    &model_spec_path(*repo, *path),
                    "{:?}: a subscription reads the path the manifest names",
                    op
                );
            }
        }
        for name in configs.repo_configs.load().repos.keys() {
            prop_assert!(
                subscribed.contains_key(name),
                "{:?}: {} is cached but not subscribed",
                op,
                name
            );
        }
        let mut served = configs.enabled_repo_names();
        served.sort();
        prop_assert_eq!(
            served,
            Model::names(
                model
                    .manifest
                    .keys()
                    .copied()
                    .filter(|repo| *repo != OUT_OF_SCOPE)
            ),
            "{:?}: the served repos are the manifest's repos in scope",
            op
        );
    }
    Ok(())
}

#[mononoke::test]
fn test_subscriptions_follow_the_model() {
    let mut runner = TestRunner::new(ProptestConfig {
        cases: 64,
        failure_persistence: None,
        ..ProptestConfig::default()
    });
    runner
        .run(&proptest::collection::vec(model_op(), 1..24), |ops| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("a runtime")
                .block_on(check_model_history(ops))
        })
        .expect("the subscriptions match the model");
}
