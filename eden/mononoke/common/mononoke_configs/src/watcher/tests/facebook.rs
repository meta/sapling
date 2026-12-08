/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! The watcher with repos found by name from their CPEntity entity.

use super::*;
use crate::spec_provider::RESOLVE_UNLISTED_REPOS_KNOB;
use crate::spec_provider::facebook::tests::UNLISTED_REPO;
use crate::spec_provider::facebook::tests::unlisted_entity_path;
use crate::spec_provider::facebook::tests::unlisted_spec;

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

// A manifest pass keeps an unlisted repo whose spec still serves this tier, and serves the
// same entry, so the repo is not rebuilt.
#[mononoke::test]
async fn test_manifest_reload_keeps_unlisted_repo() {
    let mut fx = ReloadFixture::new(&good_manifest("tier_v0", vec![]), &[]);
    let served = serve_unlisted(&fx, &unlisted_spec(&["test_tier"]));

    with_just_knobs_async(unlisted_repos_knob(true), fx.run().boxed()).await;

    assert_eq!(
        handle_source(&fx, UNLISTED_REPO),
        Some(SpecSource::CpEntity),
        "the handle of an unlisted repo whose spec serves this tier must be kept",
    );
    assert!(
        Arc::ptr_eq(&served, &served_entry(&fx, UNLISTED_REPO)),
        "an unlisted repo whose spec serves this tier must stay served, unchanged",
    );
}

// With the knob off, a manifest pass drops an unlisted repo.
#[mononoke::test]
async fn test_manifest_reload_drops_unlisted_repo_with_knob_off() {
    let mut fx = ReloadFixture::new(&good_manifest("tier_v0", vec![]), &[]);
    serve_unlisted(&fx, &unlisted_spec(&["test_tier"]));

    with_just_knobs_async(unlisted_repos_knob(false), fx.run().boxed()).await;

    assert_eq!(handle_source(&fx, UNLISTED_REPO), None);
    assert!(!fx.repo_configs.load().repos.contains_key(UNLISTED_REPO));
}

// An unlisted repo whose spec no longer serves this tier is dropped at the next manifest pass.
#[mononoke::test]
async fn test_manifest_reload_drops_unlisted_repo_that_stopped_serving() {
    let mut fx = ReloadFixture::new(&good_manifest("tier_v0", vec![]), &[]);
    serve_unlisted(&fx, &unlisted_spec(&["other_tier"]));

    with_just_knobs_async(unlisted_repos_knob(true), fx.run().boxed()).await;

    assert_eq!(handle_source(&fx, UNLISTED_REPO), None);
    assert!(!fx.repo_configs.load().repos.contains_key(UNLISTED_REPO));
}

// A manifest pass drops an unlisted repo once the manifest lists another repo with its repo
// id, so the two never share that id's storage.
#[mononoke::test]
async fn test_manifest_reload_drops_unlisted_repo_whose_id_gets_listed() {
    const OTHER_PATH: &str = "test/repos/other";

    let mut fx = ReloadFixture::new(&good_manifest("tier_v0", vec![]), &[]);
    serve_unlisted(&fx, &unlisted_spec(&["test_tier"]));
    with_just_knobs_async(unlisted_repos_knob(true), fx.run().boxed()).await;

    fx.put_spec(OTHER_PATH, &valid_repo_spec_json(3, "other/repo"), 0);
    fx.swap_manifest(
        &good_manifest("tier_v0", vec![spec_entry("other/repo", 3, OTHER_PATH)]),
        1,
    );
    with_just_knobs_async(unlisted_repos_knob(true), fx.run().boxed()).await;

    assert_eq!(handle_source(&fx, UNLISTED_REPO), None);
    assert!(!fx.repo_configs.load().repos.contains_key(UNLISTED_REPO));
    assert!(fx.repo_configs.load().repos.contains_key("other/repo"));
}

/// Where the manifest lists `unlisted/repo` once it does.
const LISTED_PATH: &str = "test/repos/unlisted";

/// Serve `unlisted/repo` by name, then run a manifest pass with `knobs` after the manifest
/// starts listing it at `LISTED_PATH`, where its spec is put if `listed_spec_readable`.
async fn list_unlisted_repo(knobs: JustKnobsInMemory, listed_spec_readable: bool) -> ReloadFixture {
    let mut fx = ReloadFixture::new(&good_manifest("tier_v0", vec![]), &[]);
    serve_unlisted(&fx, &unlisted_spec(&["test_tier"]));
    with_just_knobs_async(unlisted_repos_knob(true), fx.run().boxed()).await;

    if listed_spec_readable {
        fx.put_spec(LISTED_PATH, &spec_json(&unlisted_spec(&["test_tier"])), 0);
    }
    fx.swap_manifest(
        &good_manifest("tier_v0", vec![spec_entry(UNLISTED_REPO, 3, LISTED_PATH)]),
        1,
    );
    with_just_knobs_async(knobs, fx.run().boxed()).await;
    fx
}

/// The knob on, and following moved specs switched `follow`.
fn follow_moved_specs_knobs(follow: bool) -> JustKnobsInMemory {
    JustKnobsInMemory::new(HashMap::from([
        (RESOLVE_UNLISTED_REPOS_KNOB.to_string(), KnobVal::Bool(true)),
        (FOLLOW_MOVED_SPECS_KNOB.to_string(), KnobVal::Bool(follow)),
    ]))
}

// Once the manifest lists a repo found by name, its handle moves to the spec at its manifest
// path, as any moved spec does.
#[mononoke::test]
async fn test_manifest_reload_moves_entity_handle_once_listed() {
    let fx = list_unlisted_repo(follow_moved_specs_knobs(true), true).await;

    assert_eq!(handle_source(&fx, UNLISTED_REPO), Some(SpecSource::Listed));
    assert_eq!(subscribed_path(&fx, UNLISTED_REPO), LISTED_PATH);
    assert!(fx.repo_configs.load().repos.contains_key(UNLISTED_REPO));
}

// With moved specs not followed, or the spec at its manifest path unreadable, a repo found by
// name keeps its entity handle once the manifest lists it, as a moved spec keeps its old
// path, and stays served.
#[mononoke::test]
async fn test_manifest_reload_keeps_entity_handle_once_listed_when_not_moved() {
    for (case, knobs, listed_spec_readable) in [
        (
            "moved specs not followed",
            follow_moved_specs_knobs(false),
            true,
        ),
        (
            "listed spec unreadable",
            follow_moved_specs_knobs(true),
            false,
        ),
    ] {
        let fx = list_unlisted_repo(knobs, listed_spec_readable).await;

        assert_eq!(
            handle_source(&fx, UNLISTED_REPO),
            Some(SpecSource::CpEntity),
            "{case}: the entity handle must be kept",
        );
        assert_eq!(
            subscribed_path(&fx, UNLISTED_REPO),
            unlisted_entity_path(),
            "{case}"
        );
        assert!(
            fx.repo_configs.load().repos.contains_key(UNLISTED_REPO),
            "{case}: the repo must stay served",
        );
    }
}
