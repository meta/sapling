/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Repos the manifest does not list, defined by their entity in the
//! `mononoke_repos` CPEntity tenant.

use anyhow::anyhow;
use async_trait::async_trait;
use metaconfig_repo_entity::RepoEntityId;

use super::*;

const UNLISTED_REPO: &str = "unlisted/repo";
const UNLISTED_REPO_ID: i32 = 7;

/// Finding repos the manifest does not list by name, switched `on` for every
/// repo.
fn unlisted_repos_knob(on: bool) -> JustKnobsInMemory {
    JustKnobsInMemory::new(HashMap::from([(
        "scm/mononoke:resolve_unlisted_repos_by_name".to_string(),
        KnobVal::Bool(on),
    )]))
}

/// The entity of `unlisted/repo`, serving this tier.
fn unlisted_entity() -> String {
    let mut entity: repos::RepoSpec =
        serde_json::from_str(&spec_json(UNLISTED_REPO_ID, UNLISTED_REPO, true)).unwrap();
    entity.tiers = vec![TIER.to_string()];
    serde_json::to_string(&entity).unwrap()
}

/// Manifest-mode configs listing only `a`, the entity of `unlisted/repo`
/// serving this tier, and a lazy collection over a counting loader.
fn unlisted_fixture() -> (
    Arc<MononokeRepos<i32>>,
    Arc<CountingLoader>,
    Arc<MononokeConfigs>,
) {
    let mut manifest: TierManifest =
        serde_json::from_str(&manifest_json(&[("a", git_path("a"))])).unwrap();
    manifest.repos[0].repo_id = 1;
    let source = Arc::new(TestSource::new());
    source.insert_config(
        MANIFEST_PATH,
        &serde_json::to_string(&manifest).unwrap(),
        ModificationTime::UnixTimestamp(0),
    );
    source.insert_config(
        &RepoEntityId::new(UNLISTED_REPO).config_path(),
        &unlisted_entity(),
        ModificationTime::UnixTimestamp(0),
    );
    let store = ConfigStore::new(source, Duration::from_secs(3600), None);
    let configs = Arc::new(
        MononokeConfigs::new(TIER, None, &store, tokio::runtime::Handle::current(), None)
            .expect("manifest mode constructs"),
    );
    let loader = Arc::new(CountingLoader::default());
    let repos = Arc::new(MononokeRepos::new_lazy(loader.clone()));
    (repos, loader, configs)
}

// A repo the manifest does not list is built from its entity while the knob is on for it and
// the entity serves this tier, under the entity's repo id, once.
#[mononoke::test]
async fn test_get_or_load_repo_builds_an_unlisted_repo_from_its_entity() {
    let (repos, loader, configs) = unlisted_fixture();
    with_just_knobs_async(
        unlisted_repos_knob(true),
        async {
            let repo = get_or_load_repo_in(&repos, &configs, UNLISTED_REPO)
                .await
                .unwrap()
                .expect("built from its entity");
            assert_eq!(*repo, 42);
            assert_eq!(
                repos.get_by_id(UNLISTED_REPO_ID).as_deref(),
                Some(&42),
                "the placeholder carries the entity's repo id",
            );
            let again = get_or_load_repo_in(&repos, &configs, UNLISTED_REPO)
                .await
                .unwrap()
                .expect("served");
            assert!(Arc::ptr_eq(&repo, &again), "the built repo is returned");
            assert_eq!(loader.loads.load(Ordering::SeqCst), 1, "built once");
        }
        .boxed(),
    )
    .await;
}

// With the knob off for it, a repo the manifest does not list stays unknown and its entity is
// not read.
#[mononoke::test]
async fn test_get_or_load_repo_reads_no_entity_with_the_knob_off() {
    let (repos, loader, configs) = unlisted_fixture();
    with_just_knobs_async(
        unlisted_repos_knob(false),
        async {
            assert!(
                get_or_load_repo_in(&repos, &configs, UNLISTED_REPO)
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(
                configs.live_repo_spec(UNLISTED_REPO).is_none(),
                "its entity must not be subscribed",
            );
            assert!(repos.iter_names().next().is_none(), "no placeholder");
            assert_eq!(loader.loads.load(Ordering::SeqCst), 0);
        }
        .boxed(),
    )
    .await;
}

/// The repos manager's reconcile and first-request loader over a manifest
/// listing only `a`, with the entity of `unlisted/repo` serving this tier.
fn unlisted_reconcile_fixture(fb: FacebookInit) -> Result<ReconcileFixture> {
    let fx: ReconcileFixture =
        ReconcileFixture::new(fb, true, &spec_json(1, "a", true), |inner| Arc::new(inner))?;
    fx.source.insert_config(
        &RepoEntityId::new(UNLISTED_REPO).config_path(),
        &unlisted_entity(),
        ModificationTime::UnixTimestamp(0),
    );
    Ok(fx)
}

// A request for a repo the manifest does not list, as the SCS, SLAPI and Git servers make one
// through `MononokeRepos::get`, adds the repo's slot and builds it from its entity while the knob
// is on for it and the entity serves this tier, under the entity's repo id. With the knob off, it
// finds nothing and adds no slot.
#[mononoke::fbinit_test]
async fn test_a_request_builds_an_unlisted_repo(fb: FacebookInit) -> Result<()> {
    let fx = unlisted_reconcile_fixture(fb)?;
    // The build reads the knob again on a task of its own, outside `with_just_knobs_async`.
    justknobs::test_helpers::override_just_knobs(unlisted_repos_knob(true));
    let get =
        |on| with_just_knobs_async(unlisted_repos_knob(on), fx.repos.get(UNLISTED_REPO).boxed());

    assert!(get(false).await?.is_none(), "not found with the knob off");
    assert!(
        !fx.repos.contains(UNLISTED_REPO),
        "no slot with the knob off"
    );

    let repo = get(true).await?.expect("built from its entity");
    assert_eq!(repo.repo_config.repoid.id(), UNLISTED_REPO_ID);
    assert!(
        fx.repos.get_by_id(UNLISTED_REPO_ID).is_some(),
        "the slot carries the entity's repo id"
    );
    let again = get(true).await?.expect("served");
    assert!(Arc::ptr_eq(&repo, &again), "the built repo is returned");
    Ok(())
}

// Reconcile keeps a repo the manifest does not list that a request built while the knob finds it,
// and drops it, with its subscription, once the knob is off for it.
#[mononoke::fbinit_test]
async fn test_reconcile_keeps_an_unlisted_repo_while_the_knob_finds_it(
    fb: FacebookInit,
) -> Result<()> {
    let fx = unlisted_reconcile_fixture(fb)?;
    justknobs::test_helpers::override_just_knobs(unlisted_repos_knob(true));
    let built = fx
        .repos
        .get(UNLISTED_REPO)
        .await?
        .expect("built on request");

    fx.pass().await?;
    let kept = fx
        .repos
        .get_by_name(UNLISTED_REPO)
        .expect("kept while the knob is on for it");
    assert!(Arc::ptr_eq(&built, &kept), "kept as built, not rebuilt");

    justknobs::test_helpers::override_just_knobs(unlisted_repos_knob(false));
    fx.pass().await?;
    assert!(
        !fx.repos.contains(UNLISTED_REPO),
        "dropped once the knob is off for it"
    );
    assert!(
        fx.driver.configs.live_repo_spec(UNLISTED_REPO).is_none(),
        "its subscription ended"
    );
    Ok(())
}

// A repo found by name that the manifest then lists is reported once, as the manifest lists it,
// not also as found by name. The manifest names its entity's path, so its subscription keeps the
// entity as its source.
#[mononoke::fbinit_test]
async fn test_a_found_repo_the_manifest_lists_is_not_also_found_by_name(
    fb: FacebookInit,
) -> Result<()> {
    let fx = unlisted_reconcile_fixture(fb)?;
    justknobs::test_helpers::override_just_knobs(unlisted_repos_knob(true));
    fx.repos
        .get(UNLISTED_REPO)
        .await?
        .expect("built on request");
    assert_eq!(
        fx.driver.configs.found_unlisted_repo_names(),
        [UNLISTED_REPO],
        "found by name while unlisted"
    );

    let mut manifest: TierManifest =
        serde_json::from_str(&manifest_with_a_at(&git_path("a"), true)?)?;
    manifest.repos.push(TierRepoEntry {
        repo_name: UNLISTED_REPO.to_owned(),
        repo_id: UNLISTED_REPO_ID,
        config_path: RepoEntityId::new(UNLISTED_REPO).config_path(),
        is_deep_sharded: true,
        ..Default::default()
    });
    fx.update(MANIFEST_PATH, &serde_json::to_string(&manifest)?, 1);

    assert!(
        fx.driver.configs.found_unlisted_repo_names().is_empty(),
        "listed, so not also found by name"
    );
    Ok(())
}

// A repo the manifest does not list that a request built is unloaded once nothing has used it for
// its idle window, as an idle deep-sharded repo is: its slot stays, and the next request builds
// it again.
#[mononoke::fbinit_test]
async fn test_an_idle_unlisted_repo_is_unloaded(fb: FacebookInit) -> Result<()> {
    let fx = unlisted_reconcile_fixture(fb)?;
    justknobs::test_helpers::override_just_knobs(JustKnobsInMemory::new(HashMap::from([
        (
            "scm/mononoke:resolve_unlisted_repos_by_name".to_string(),
            KnobVal::Bool(true),
        ),
        (
            "scm/mononoke:lazy_repo_idle_unload_secs".to_string(),
            KnobVal::Int(1),
        ),
    ])));
    fx.repos
        .get(UNLISTED_REPO)
        .await?
        .expect("built on request");

    fx.pass().await?;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    fx.pass().await?;
    assert!(
        fx.repos.peek_by_name(UNLISTED_REPO).is_none(),
        "the idle repo is unloaded"
    );
    assert!(fx.repos.contains(UNLISTED_REPO), "its slot stays");
    fx.repos
        .get(UNLISTED_REPO)
        .await?
        .expect("built again on its next request");
    Ok(())
}

/// The production first-request loader, finding repos as it does, whose
/// builds all fail.
struct FailingLoader(FactoryRepoLoader<ConfigOnlyRepo>);

#[async_trait]
impl RepoLoader<ConfigOnlyRepo> for FailingLoader {
    fn load(&self, repo_name: String) -> BoxFuture<'static, Result<ConfigOnlyRepo>> {
        async move { Err(anyhow!("{repo_name} does not build")) }.boxed()
    }

    async fn find(&self, repo_name: &str) -> Result<Option<i32>> {
        RepoLoader::<ConfigOnlyRepo>::find(&self.0, repo_name).await
    }
}

// A request whose build of a repo the manifest does not list fails leaves the repo's slot, unbuilt.
// Reconcile keeps that slot while the knob finds the repo, and removes it, with its subscription,
// once the knob is off for the repo, as it drops a built one: the next request finds nothing.
#[mononoke::fbinit_test]
async fn test_reconcile_removes_the_slot_of_an_unlisted_repo_it_no_longer_finds(
    fb: FacebookInit,
) -> Result<()> {
    let fx: ReconcileFixture =
        ReconcileFixture::new(fb, true, &spec_json(1, "a", true), |inner| {
            Arc::new(FailingLoader(inner))
        })?;
    fx.source.insert_config(
        &RepoEntityId::new(UNLISTED_REPO).config_path(),
        &unlisted_entity(),
        ModificationTime::UnixTimestamp(0),
    );
    justknobs::test_helpers::override_just_knobs(unlisted_repos_knob(true));
    assert!(
        fx.repos.get(UNLISTED_REPO).await.is_err(),
        "its build fails"
    );

    fx.pass().await?;
    assert!(
        fx.repos.contains(UNLISTED_REPO),
        "the slot stays while the knob finds the repo"
    );

    justknobs::test_helpers::override_just_knobs(unlisted_repos_knob(false));
    fx.pass().await?;
    assert!(
        !fx.repos.contains(UNLISTED_REPO),
        "the slot is removed once the knob is off for the repo"
    );
    assert!(
        fx.driver.configs.live_repo_spec(UNLISTED_REPO).is_none(),
        "its subscription ended"
    );
    assert!(
        fx.repos.get(UNLISTED_REPO).await?.is_none(),
        "the next request finds nothing"
    );
    Ok(())
}
