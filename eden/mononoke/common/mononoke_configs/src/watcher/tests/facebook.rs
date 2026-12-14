/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! The watcher with repos found by name from their CPEntity entity.

use justknobs::test_helpers::with_just_knobs;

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

/// What the per-repo arm does when the spec of `name` fires.
fn drop_if_stopped_serving(fx: &ReloadFixture, name: &str) -> bool {
    with_just_knobs(unlisted_repos_knob(true), || {
        drop_repo_that_stopped_serving(
            name,
            "test_tier",
            fx.state.prev_manifest.as_deref(),
            &fx.repo_handles,
            &fx.repo_configs,
        )
    })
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

// A spec change that stops an unlisted repo serving this tier drops it without waiting for a
// manifest change.
#[mononoke::test]
async fn test_spec_change_drops_unlisted_repo_that_stopped_serving() {
    let mut fx = ReloadFixture::new(&good_manifest("tier_v0", vec![]), &[]);
    serve_unlisted(&fx, &unlisted_spec(&["test_tier"]));
    with_just_knobs_async(unlisted_repos_knob(true), fx.run().boxed()).await;
    assert!(
        !drop_if_stopped_serving(&fx, UNLISTED_REPO),
        "a spec that still serves this tier must keep the repo",
    );

    fx.put_spec(
        &unlisted_entity_path(),
        &spec_json(&unlisted_spec(&["other_tier"])),
        1,
    );

    assert!(drop_if_stopped_serving(&fx, UNLISTED_REPO));
    assert_eq!(handle_source(&fx, UNLISTED_REPO), None);
    assert!(!fx.repo_configs.load().repos.contains_key(UNLISTED_REPO));
}

// A flush drops an unlisted repo whose spec stopped serving this tier before applying the
// rest, as the spec change would, and keeps the repos that still serve.
#[mononoke::test]
async fn test_flush_drops_unlisted_repo_that_stopped_serving() {
    const X_PATH: &str = "test/repos/x";

    let v0 = good_manifest("tier_v0", vec![spec_entry("repo/x", 1, X_PATH)]);
    let mut fx = ReloadFixture::new(&v0, &[]);
    fx.put_spec(X_PATH, &valid_repo_spec_json(1, "repo/x"), 0);
    serve_unlisted(&fx, &unlisted_spec(&["test_tier"]));
    with_just_knobs_async(unlisted_repos_knob(true), fx.run().boxed()).await;
    let mut prev_specs: HashMap<String, Arc<RepoSpec>> =
        HashMap::from([(UNLISTED_REPO.to_string(), Arc::new(RepoSpec::default()))]);
    let drop_stopped = |fx: &ReloadFixture, prev_specs: &mut HashMap<String, Arc<RepoSpec>>| {
        with_just_knobs(unlisted_repos_knob(true), || {
            drop_repos_that_stopped_serving(
                "test_tier",
                fx.state.prev_manifest.as_deref(),
                &fx.repo_handles,
                &fx.repo_configs,
                prev_specs,
            )
        })
    };
    assert!(
        !drop_stopped(&fx, &mut prev_specs),
        "repos that still serve this tier must be kept",
    );

    fx.put_spec(
        &unlisted_entity_path(),
        &spec_json(&unlisted_spec(&["other_tier"])),
        1,
    );

    assert!(drop_stopped(&fx, &mut prev_specs));
    assert_eq!(handle_source(&fx, UNLISTED_REPO), None);
    assert!(!fx.repo_configs.load().repos.contains_key(UNLISTED_REPO));
    assert!(
        !prev_specs.contains_key(UNLISTED_REPO),
        "a dropped repo's applied spec must be forgotten, so a later return re-applies it",
    );
    assert_eq!(
        handle_source(&fx, "repo/x"),
        Some(SpecSource::Listed),
        "a listed repo is the manifest's to drop",
    );
}

// A spec change never drops a listed repo, even one whose spec no longer names this tier:
// the manifest decides.
#[mononoke::test]
async fn test_spec_change_keeps_listed_repo() {
    const X_PATH: &str = "test/repos/x";

    let v0 = good_manifest("tier_v0", vec![spec_entry("repo/x", 1, X_PATH)]);
    let mut fx = ReloadFixture::new(&v0, &[]);
    fx.put_spec(X_PATH, &valid_repo_spec_json(1, "repo/x"), 0);
    with_just_knobs_async(unlisted_repos_knob(true), fx.run().boxed()).await;

    assert!(!drop_if_stopped_serving(&fx, "repo/x"));
    assert_eq!(handle_source(&fx, "repo/x"), Some(SpecSource::Listed));
}

// A spec change of an unlisted repo that still serves this tier is applied at once: no
// manifest pass reloads a repo the manifest does not list.
#[mononoke::test]
async fn test_spec_change_reloads_unlisted_repo() {
    let spec = spec_json(&unlisted_spec(&["test_tier"]));
    let handles: Arc<RepoHandles> = Arc::new(RwLock::new(HashMap::from([(
        UNLISTED_REPO.to_string(),
        RepoSpecHandle {
            config_path: unlisted_entity_path(),
            handle: ConfigHandle::from_json(&spec).expect("spec parses"),
            source: SpecSource::CpEntity,
        },
    )])));
    let configs = empty_repo_configs();
    let receivers = empty_receivers();
    let mut futs: FuturesUnordered<PerRepoFuture> = FuturesUnordered::new();
    let mut prev_specs: HashMap<String, Arc<RepoSpec>> = HashMap::new();

    handle_per_repo_fire(
        UNLISTED_REPO.to_string(),
        Ok(Arc::new(RepoSpec::default())),
        fresh_watcher(),
        &handles,
        Some("test_tier".into()),
        Some(&ServiceManifest::from(good_manifest("tier", vec![]))),
        &configs,
        &receivers,
        &mut futs,
        &mut prev_specs,
    )
    .await;

    assert_eq!(
        configs
            .load()
            .get(UNLISTED_REPO)
            .map(|config| config.repoid.id()),
        Some(3),
        "the spec of a repo found by name must be applied without a manifest entry",
    );
}
