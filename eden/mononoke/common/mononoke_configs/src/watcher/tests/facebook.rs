/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! The watcher with repos found by name from their CPEntity entity.

use super::*;
use crate::spec_provider::facebook::tests::UNLISTED_REPO;
use crate::spec_provider::facebook::tests::unlisted_entity_path;
use crate::spec_provider::facebook::tests::unlisted_spec;
use crate::tests::unlisted_repos_knob;

/// Subscribe and serve `unlisted/repo` the way an on-demand load does, with `spec` as its
/// entity; returns the served entry.
fn serve_unlisted(fx: &ReloadFixture, spec: &RepoSpec) -> Arc<RepoConfigEntry> {
    let path = unlisted_entity_path();
    fx.put_spec(&path, &spec_json(spec), 0);
    let handle = fx
        .store
        .get_config_handle::<RepoSpec>(path.clone())
        .expect("spec handle for inserted path");
    fx.repo_handles.write().unwrap().insert(
        UNLISTED_REPO.to_string(),
        RepoSpecHandle {
            config_path: path,
            handle,
            source: SpecSource::CpEntity,
        },
    );
    fx.repo_configs.rcu(|current| {
        let mut next = (**current).clone();
        next.insert_repo(UNLISTED_REPO.to_string(), repo_config_with_id(3));
        next
    });
    served_entry(fx, UNLISTED_REPO)
}

fn handle_source(fx: &ReloadFixture, name: &str) -> Option<SpecSource> {
    fx.repo_handles
        .read()
        .unwrap()
        .get(name)
        .map(|handle| handle.source)
}

// FIXME: a manifest pass drops an unlisted repo even while its spec serves this tier, so a
// repo found by name is served only until the next manifest change.
#[mononoke::test]
async fn test_manifest_reload_keeps_unlisted_repo() {
    let mut fx = ReloadFixture::new(&good_manifest("tier_v0", vec![]), &[]);
    serve_unlisted(&fx, &unlisted_spec(&["test_tier"]));

    with_just_knobs_async(unlisted_repos_knob(true), fx.run().boxed()).await;

    assert_eq!(
        handle_source(&fx, UNLISTED_REPO),
        None,
        "FIXME: the handle of an unlisted repo whose spec serves this tier should be kept",
    );
    assert!(
        !fx.repo_configs.load().repos.contains_key(UNLISTED_REPO),
        "FIXME: an unlisted repo whose spec serves this tier should stay served",
    );
}
