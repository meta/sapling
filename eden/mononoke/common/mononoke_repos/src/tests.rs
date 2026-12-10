/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Unit tests for `MononokeRepos`. `mod tests;` submodule so `super` is the crate root.

use std::future::Future;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use futures::FutureExt;
use mononoke_macros::mononoke;
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use super::*;

/// Loads `42`, and counts how often it was asked to.
#[derive(Default)]
struct CountingLoader {
    calls: AtomicUsize,
}

impl RepoLoader<i32> for CountingLoader {
    fn load(&self, _repo_name: String) -> BoxFuture<'static, Result<i32>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        async { Ok(42) }.boxed()
    }
}

/// For the cases answerable without a load: already there, or never assigned.
struct NeverLoads;

impl RepoLoader<i32> for NeverLoads {
    fn load(&self, repo_name: String) -> BoxFuture<'static, Result<i32>> {
        panic!("must not load {repo_name}")
    }
}

#[mononoke::test]
fn test_reload_if_present() {
    let repos: MononokeRepos<i32> = MononokeRepos::new();
    repos.add("foo", 1, 100);
    assert_eq!(repos.get_by_name("foo").as_deref(), Some(&100));

    // Present -> replaced.
    assert!(repos.reload_if_present(1, "foo".to_string(), 200));
    assert_eq!(repos.get_by_name("foo").as_deref(), Some(&200));

    // Absent -> no-op; must not be resurrected.
    assert!(!repos.reload_if_present(2, "bar".to_string(), 300));
    assert!(repos.get_by_name("bar").is_none());
}

#[mononoke::test]
fn test_placeholder_is_assigned_but_not_loaded() {
    let repos: MononokeRepos<i32> = MononokeRepos::new();
    repos.add_lazy_repo("foo", 1);

    // Assigned: the name and id are known to the service.
    assert_eq!(repos.iter_names().collect::<Vec<_>>(), vec!["foo"]);
    assert_eq!(repos.iter_ids().collect::<Vec<_>>(), vec![1]);

    // Not loaded: every repo accessor behaves as though it is absent.
    assert!(repos.get_by_name("foo").is_none());
    assert!(repos.get_by_id(1).is_none());
    assert_eq!(repos.iter().count(), 0);
}

#[mononoke::test]
fn test_placeholder_becomes_visible_once_built() {
    let repos: MononokeRepos<i32> = MononokeRepos::new();
    repos.add_lazy_repo("foo", 1);
    assert!(repos.get_by_name("foo").is_none());

    repos.add("foo", 1, 100);
    assert_eq!(repos.get_by_name("foo").as_deref(), Some(&100));
    assert_eq!(repos.get_by_id(1).as_deref(), Some(&100));
    assert_eq!(repos.iter().count(), 1);

    // The placeholder did not leave a duplicate entry behind.
    assert_eq!(repos.iter_names().count(), 1);
}

#[mononoke::test]
fn test_placeholder_counts_as_present_for_reload_if_present() {
    let repos: MononokeRepos<i32> = MononokeRepos::new();
    repos.add_lazy_repo("foo", 1);

    // A placeholder is an assigned repo, so a rebuild targeting it is not a
    // resurrection and must be applied.
    assert!(repos.reload_if_present(1, "foo".to_string(), 100));
    assert_eq!(repos.get_by_name("foo").as_deref(), Some(&100));
}

#[mononoke::test]
fn test_add_lazy_repo_does_not_unbuild_a_loaded_repo() {
    let repos: MononokeRepos<i32> = MononokeRepos::new();
    repos.add("foo", 1, 100);

    // An assignment arriving for a repo that is already built must leave it
    // alone. Only `unload_if_idle` un-builds a repo.
    repos.add_lazy_repo("foo", 1);

    assert_eq!(repos.get_by_name("foo").as_deref(), Some(&100));
    assert_eq!(repos.get_by_id(1).as_deref(), Some(&100));
    assert_eq!(repos.iter().count(), 1);
}

#[mononoke::test]
fn test_add_lazy_repo_twice_leaves_one_assignment() {
    let repos: MononokeRepos<i32> = MononokeRepos::new();
    repos.add_lazy_repo("foo", 1);
    repos.add_lazy_repo("foo", 1);

    assert_eq!(repos.iter_names().count(), 1);
    assert_eq!(repos.iter_ids().count(), 1);
    assert!(repos.get_by_name("foo").is_none());
}

#[mononoke::test]
fn test_iter_loaded_names_excludes_a_placeholder() {
    let repos: MononokeRepos<i32> = MononokeRepos::new();
    repos.add("built", 1, 100);
    repos.add_lazy_repo("assigned", 2);

    let mut assigned: Vec<_> = repos.iter_names().collect();
    assigned.sort();
    assert_eq!(
        assigned,
        vec!["assigned", "built"],
        "iter_names reports assignment, so both are listed"
    );

    assert_eq!(
        repos.iter_loaded_names().collect::<Vec<_>>(),
        vec!["built"],
        "an assigned-but-unbuilt repo must not be reported as loaded"
    );
}

#[mononoke::test]
fn test_iter_loaded_names_includes_a_placeholder_once_built() {
    let repos: MononokeRepos<i32> = MononokeRepos::new();
    repos.add_lazy_repo("foo", 1);
    assert_eq!(repos.iter_loaded_names().count(), 0);

    repos.add("foo", 1, 100);
    assert_eq!(repos.iter_loaded_names().collect::<Vec<_>>(), vec!["foo"]);
}

#[mononoke::test]
fn test_remove_drops_a_placeholder() {
    let repos: MononokeRepos<i32> = MononokeRepos::new();
    repos.add_lazy_repo("foo", 1);
    repos.remove("foo");

    assert_eq!(repos.iter_names().count(), 0);
    assert_eq!(repos.iter_ids().count(), 0);
    assert!(!repos.reload_if_present(1, "foo".to_string(), 100));
}

#[mononoke::test]
async fn test_an_unassigned_repo_is_absent_rather_than_an_error() {
    let repos: MononokeRepos<i32> = MononokeRepos::new_lazy(Arc::new(NeverLoads));

    assert!(
        repos.get("nope").await.unwrap().is_none(),
        "a repo this service was never assigned is absent, not an error"
    );
}

#[mononoke::test]
async fn test_a_built_repo_is_served_without_building() {
    let repos: MononokeRepos<i32> = MononokeRepos::new_lazy(Arc::new(NeverLoads));
    repos.add("foo", 1, 100);

    let repo = repos.get("foo").await.unwrap().expect("foo is built");
    assert_eq!(*repo, 100);
}

#[mononoke::test]
async fn test_an_unbuilt_repo_is_absent_without_a_loader() {
    let repos: MononokeRepos<i32> = MononokeRepos::new();
    repos.add_lazy_repo("foo", 1);

    // Pins the absence of a second error state: a caller never has to tell
    // this apart from a routing problem.
    assert!(repos.get("foo").await.unwrap().is_none());
}

#[mononoke::test]
async fn test_an_unbuilt_repo_is_built_on_first_request() {
    let loader = Arc::new(CountingLoader::default());
    let repos: MononokeRepos<i32> = MononokeRepos::new_lazy(loader.clone());
    repos.add_lazy_repo("foo", 1);

    let repo = repos.get("foo").await.unwrap().expect("foo is assigned");
    assert_eq!(*repo, 42);
    assert_eq!(loader.calls.load(Ordering::SeqCst), 1);

    // The second request is served from the slot the first one filled.
    let repo = repos.get("foo").await.unwrap().expect("foo is built now");
    assert_eq!(*repo, 42);
    assert_eq!(
        loader.calls.load(Ordering::SeqCst),
        1,
        "a repo that is already built must not be built again"
    );
}

/// Loads `42`, but not until the test releases it, so a build can be held in
/// flight while the repo is dropped underneath it.
#[derive(Default)]
struct Gate {
    calls: AtomicUsize,
    started: Notify,
    release: Notify,
}

struct GatedLoader(Arc<Gate>);

impl RepoLoader<i32> for GatedLoader {
    fn load(&self, _repo_name: String) -> BoxFuture<'static, Result<i32>> {
        let gate = Arc::clone(&self.0);
        async move {
            gate.calls.fetch_add(1, Ordering::SeqCst);
            gate.started.notify_one();
            gate.release.notified().await;
            Ok(42)
        }
        .boxed()
    }
}

/// Assigns `foo` and starts its first request, returning once the build is
/// in flight.
async fn start_build(
    gate: &Arc<Gate>,
) -> (
    Arc<MononokeRepos<i32>>,
    JoinHandle<Result<Option<Arc<i32>>>>,
) {
    let repos = Arc::new(MononokeRepos::new_lazy(Arc::new(GatedLoader(Arc::clone(
        gate,
    )))));
    repos.add_lazy_repo("foo", 1);
    let request = {
        let repos = Arc::clone(&repos);
        mononoke::spawn_task(async move { repos.get("foo").await })
    };
    gate.started.notified().await;
    (repos, request)
}

#[mononoke::test]
async fn test_a_shard_dropped_mid_build_is_not_resurrected() {
    let gate = Arc::new(Gate::default());
    let (repos, request) = start_build(&gate).await;

    // `on_drop_shard` while the build is in flight.
    repos.remove("foo");
    gate.release.notify_one();

    // The request that started the build is still answered with it.
    assert_eq!(request.await.unwrap().unwrap().as_deref(), Some(&42));

    assert!(repos.get_by_name("foo").is_none(), "dropped repo came back");
    assert!(repos.get_by_id(1).is_none());
    assert_eq!(repos.iter_names().count(), 0);
    assert_eq!(repos.iter_ids().count(), 0);
    assert_eq!(repos.iter_loaded_names().count(), 0);
    assert!(repos.get("foo").await.unwrap().is_none());
    assert_eq!(
        gate.calls.load(Ordering::SeqCst),
        1,
        "a request after the drop must not build the dropped repo"
    );
}

#[mononoke::test]
async fn test_a_shard_reassigned_mid_build_gets_a_fresh_build() {
    let gate = Arc::new(Gate::default());
    let (repos, request) = start_build(&gate).await;

    // Dropped and reassigned while the first build is in flight.
    repos.remove("foo");
    repos.add_lazy_repo("foo", 1);
    gate.release.notify_one();
    assert_eq!(request.await.unwrap().unwrap().as_deref(), Some(&42));

    // The old build landed in the detached slot, not in the new assignment.
    assert!(repos.get_by_name("foo").is_none());
    assert_eq!(repos.iter_loaded_names().count(), 0);
    assert_eq!(repos.iter_names().collect::<Vec<_>>(), vec!["foo"]);

    // The duplicate build `claim_build` documents, and no more than that.
    gate.release.notify_one();
    assert_eq!(repos.get("foo").await.unwrap().as_deref(), Some(&42));
    assert_eq!(gate.calls.load(Ordering::SeqCst), 2);
}

struct FailingLoader;

impl RepoLoader<i32> for FailingLoader {
    fn load(&self, repo_name: String) -> BoxFuture<'static, Result<i32>> {
        async move { anyhow::bail!("no config for {repo_name}") }.boxed()
    }
}

/// For a rebuild that must not run.
async fn never_built() -> Result<i32> {
    panic!("must not build")
}

#[mononoke::test]
async fn test_rebuild_if_present_rebuilds_a_built_repo() {
    let repos: MononokeRepos<i32> = MononokeRepos::new();
    repos.add("foo", 1, 100);
    let serving = repos.get_by_name("foo").unwrap();

    let repo = repos
        .rebuild_if_present("foo", &serving, async { Ok(42) })
        .await
        .unwrap();
    assert_eq!(repo.as_deref(), Some(&42));
    assert_eq!(repos.get_by_name("foo").as_deref(), Some(&42));
}

#[mononoke::test]
async fn test_rebuild_if_present_leaves_an_absent_or_unbuilt_repo_alone() {
    let repos: MononokeRepos<i32> = MononokeRepos::new();
    repos.add_lazy_repo("foo", 1);
    let serving = Arc::new(100);

    assert!(
        repos
            .rebuild_if_present("bar", &serving, never_built())
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        repos
            .rebuild_if_present("foo", &serving, never_built())
            .await
            .unwrap()
            .is_none()
    );
    assert!(repos.get_by_name("bar").is_none());
    assert!(
        repos.get_by_name("foo").is_none(),
        "a rebuild must not build a lazy placeholder"
    );
}

#[mononoke::test]
async fn test_rebuild_if_present_does_not_resurrect_a_repo_removed_mid_build() {
    let gate = Arc::new(Gate::default());
    let repos = Arc::new(MononokeRepos::new());
    repos.add("foo", 1, 100);

    let rebuild = {
        let repos = Arc::clone(&repos);
        let serving = repos.get_by_name("foo").unwrap();
        let build = GatedLoader(Arc::clone(&gate)).load("foo".to_string());
        mononoke::spawn_task(async move { repos.rebuild_if_present("foo", &serving, build).await })
    };
    gate.started.notified().await;

    repos.remove("foo");
    gate.release.notify_one();

    assert!(rebuild.await.unwrap().unwrap().is_none());
    assert!(repos.get_by_name("foo").is_none(), "removed repo came back");
    assert_eq!(repos.iter_names().count(), 0);
}

#[mononoke::test]
async fn test_rebuild_if_present_serves_the_old_repo_until_the_new_one_is_built() {
    let gate = Arc::new(Gate::default());
    let repos = Arc::new(MononokeRepos::new());
    repos.add("foo", 1, 100);

    let rebuild = {
        let repos = Arc::clone(&repos);
        let serving = repos.get_by_name("foo").unwrap();
        let build = GatedLoader(Arc::clone(&gate)).load("foo".to_string());
        mononoke::spawn_task(async move { repos.rebuild_if_present("foo", &serving, build).await })
    };
    gate.started.notified().await;
    assert_eq!(
        repos.get_by_name("foo").as_deref(),
        Some(&100),
        "readers keep the old repo while its replacement builds"
    );

    gate.release.notify_one();
    assert_eq!(rebuild.await.unwrap().unwrap().as_deref(), Some(&42));
    assert_eq!(repos.get_by_name("foo").as_deref(), Some(&42));
}

#[mononoke::test]
async fn test_a_failed_rebuild_keeps_the_old_repo_without_a_hold() {
    let repos: MononokeRepos<i32> = MononokeRepos::new();
    repos.add("foo", 1, 100);
    let serving = repos.get_by_name("foo").unwrap();

    assert!(
        repos
            .rebuild_if_present("foo", &serving, FailingLoader.load("foo".to_string()))
            .await
            .is_err()
    );
    assert_eq!(repos.get_by_name("foo").as_deref(), Some(&100));

    // No failure hold: the next rebuild runs.
    let repo = repos
        .rebuild_if_present("foo", &serving, async { Ok(42) })
        .await
        .unwrap();
    assert_eq!(repo.as_deref(), Some(&42));
}

const IDLE_WINDOW: Duration = Duration::from_secs(60);

/// A lazy collection with `foo` built as `100`.
/// Hands out `100` for any name.
struct LoadsHundred;

impl RepoLoader<i32> for LoadsHundred {
    fn load(&self, _repo_name: String) -> BoxFuture<'static, Result<i32>> {
        async { Ok(100) }.boxed()
    }
}

/// A lazy repo as its first request leaves it: registered unbuilt, then built.
async fn built_lazy_repo(loader: Arc<dyn RepoLoader<i32>>) -> MononokeRepos<i32> {
    let repos = MononokeRepos::new_lazy(loader);
    repos.add_lazy_repo("foo", 1);
    let repo_slot = repos.name_to_repo_map.load().get("foo").cloned().unwrap();
    repo_slot
        .get_or_build(Arc::new(LoadsHundred))
        .await
        .unwrap();
    repos
}

#[mononoke::test]
async fn test_unload_if_idle_unloads_an_idle_repo() {
    let repos = built_lazy_repo(Arc::new(NeverLoads)).await;

    assert!(repos.unload_if_idle("foo", IDLE_WINDOW, Instant::now() + IDLE_WINDOW));

    // Back to a placeholder: still assigned, no longer built.
    assert!(repos.get_by_name("foo").is_none());
    assert!(repos.get_by_id(1).is_none());
    assert_eq!(repos.iter().count(), 0);
    assert_eq!(repos.iter_loaded_names().count(), 0);
    assert_eq!(repos.iter_names().collect::<Vec<_>>(), vec!["foo"]);
    assert_eq!(repos.iter_ids().collect::<Vec<_>>(), vec![1]);
}

#[mononoke::test]
async fn test_unload_if_idle_keeps_a_recently_looked_up_repo() {
    let repos = built_lazy_repo(Arc::new(NeverLoads)).await;
    let before_lookup = Instant::now();
    let _ = repos.get_by_name("foo");
    assert!(
        !repos.unload_if_idle("foo", IDLE_WINDOW, before_lookup + IDLE_WINDOW),
        "get_by_name must count as use"
    );

    let repos = built_lazy_repo(Arc::new(NeverLoads)).await;
    let before_lookup = Instant::now();
    let _ = repos.get_by_id(1);
    assert!(
        !repos.unload_if_idle("foo", IDLE_WINDOW, before_lookup + IDLE_WINDOW),
        "get_by_id must count as use"
    );

    let repos = built_lazy_repo(Arc::new(NeverLoads)).await;
    let before_lookup = Instant::now();
    let _ = repos.get("foo").await.unwrap();
    assert!(
        !repos.unload_if_idle("foo", IDLE_WINDOW, before_lookup + IDLE_WINDOW),
        "get must count as use"
    );
}

#[mononoke::test]
async fn test_unload_if_idle_ignores_listing() {
    let repos = built_lazy_repo(Arc::new(NeverLoads)).await;
    let before_listing = Instant::now();

    // What periodic jobs do to every repo. None of it is a request for `foo`,
    // so none of it may keep `foo` loaded.
    assert_eq!(repos.iter().count(), 1);
    assert_eq!(repos.iter_loaded_names().count(), 1);

    assert!(repos.unload_if_idle("foo", IDLE_WINDOW, before_listing + IDLE_WINDOW));
}

#[mononoke::test]
async fn test_unload_if_idle_keeps_a_repo_someone_holds() {
    let repos = built_lazy_repo(Arc::new(NeverLoads)).await;
    let held = repos.get_by_name("foo").expect("foo is built");

    assert!(
        !repos.unload_if_idle("foo", IDLE_WINDOW, Instant::now() + IDLE_WINDOW),
        "unloading a held repo would leave a second copy once it is rebuilt"
    );
    assert_eq!(repos.get_by_name("foo").as_deref(), Some(&100));

    drop(held);
    assert!(repos.unload_if_idle("foo", IDLE_WINDOW, Instant::now() + IDLE_WINDOW));
}

#[mononoke::test]
async fn test_an_unloaded_repo_is_rebuilt_on_the_next_get() {
    let loader = Arc::new(CountingLoader::default());
    let repos = built_lazy_repo(loader.clone()).await;
    assert!(repos.unload_if_idle("foo", IDLE_WINDOW, Instant::now() + IDLE_WINDOW));

    // Only `get` builds, exactly as for a placeholder.
    assert!(repos.get_by_name("foo").is_none());
    assert_eq!(loader.calls.load(Ordering::SeqCst), 0);

    assert_eq!(repos.get("foo").await.unwrap().as_deref(), Some(&42));
    assert_eq!(loader.calls.load(Ordering::SeqCst), 1);
    assert_eq!(repos.get_by_name("foo").as_deref(), Some(&42));
}

#[mononoke::test]
async fn test_unload_if_idle_leaves_unbuilt_and_unknown_repos_alone() {
    let later = Instant::now() + IDLE_WINDOW;

    let repos: MononokeRepos<i32> = MononokeRepos::new_lazy(Arc::new(NeverLoads));
    repos.add_lazy_repo("foo", 1);
    assert!(!repos.unload_if_idle("foo", IDLE_WINDOW, later));
    assert!(!repos.unload_if_idle("nope", IDLE_WINDOW, later));
    assert_eq!(repos.iter_names().collect::<Vec<_>>(), vec!["foo"]);

    // Building: the build still lands in the slot.
    let gate = Arc::new(Gate::default());
    let (repos, request) = start_build(&gate).await;
    assert!(!repos.unload_if_idle("foo", IDLE_WINDOW, later));
    gate.release.notify_one();
    assert_eq!(request.await.unwrap().unwrap().as_deref(), Some(&42));
    assert_eq!(repos.get_by_name("foo").as_deref(), Some(&42));

    // Failed: the failure stays cached rather than the slot going back to
    // `Empty`, which would let the next request retry at once.
    let repos: MononokeRepos<i32> = MononokeRepos::new_lazy(Arc::new(FailingLoader));
    repos.add_lazy_repo("foo", 1);
    assert!(repos.get("foo").await.is_err());
    assert!(!repos.unload_if_idle("foo", IDLE_WINDOW, later));
    let err = repos.get("foo").await.unwrap_err();
    assert!(
        err.to_string().contains("Not retrying build of repo foo"),
        "unexpected error: {err:#}"
    );
}

#[mononoke::test]
async fn test_unload_if_idle_keeps_a_lazy_repo_lazy_across_a_reload() {
    let repos = built_lazy_repo(Arc::new(NeverLoads)).await;
    assert!(repos.reload_if_present(1, "foo".to_string(), 7));

    assert!(
        repos.unload_if_idle("foo", IDLE_WINDOW, Instant::now() + IDLE_WINDOW),
        "a config rebuild leaves the repo unloadable"
    );
}

#[mononoke::test]
async fn test_unload_if_idle_keeps_a_repo_after_a_shallow_reload() {
    let repos = built_lazy_repo(Arc::new(NeverLoads)).await;
    repos.add("foo", 1, 7);

    assert!(
        !repos.unload_if_idle("foo", IDLE_WINDOW, Instant::now() + IDLE_WINDOW),
        "reconcile reloads only shallow repos, which it keeps built"
    );
}

#[mononoke::test]
fn test_unload_if_idle_keeps_an_eager_repo() {
    let repos: MononokeRepos<i32> = MononokeRepos::new_lazy(Arc::new(NeverLoads));
    repos.add("foo", 1, 100);

    assert!(
        !repos.unload_if_idle("foo", IDLE_WINDOW, Instant::now() + IDLE_WINDOW),
        "its readers may use `get_by_name` alone, which never builds it again"
    );
    assert_eq!(repos.get_by_name("foo").as_deref(), Some(&100));
}

#[mononoke::test]
async fn test_unload_if_idle_keeps_a_submodule_dependency() {
    let repos = built_lazy_repo(Arc::new(NeverLoads)).await;
    // How the push redirector and cross-repo lookups read a submodule
    // dependency.
    let _ = repos.get_sticky_by_id(1);

    assert!(
        !repos.unload_if_idle("foo", IDLE_WINDOW, Instant::now() + IDLE_WINDOW),
        "a repo read as a submodule dependency stays built"
    );
    assert!(repos.reload_if_present(1, "foo".to_string(), 7));
    assert!(
        !repos.unload_if_idle("foo", IDLE_WINDOW, Instant::now() + IDLE_WINDOW),
        "and stays built across a config rebuild"
    );
}

#[mononoke::test]
async fn test_a_rebuild_keeps_a_dependency_made_sticky_during_it() {
    let repos = built_lazy_repo(Arc::new(NeverLoads)).await;
    // A dependent that looked the repo up just before a config rebuild swapped
    // its slot out makes the old slot sticky.
    let old_slot = repos.name_to_repo_map.load().get("foo").cloned().unwrap();
    assert!(repos.reload_if_present(1, "foo".to_string(), 7));
    old_slot.make_sticky();

    assert!(
        !repos.unload_if_idle("foo", IDLE_WINDOW, Instant::now() + IDLE_WINDOW),
        "the rebuilt repo is sticky too"
    );
}

#[mononoke::test]
fn test_unload_if_idle_never_unloads_without_a_loader() {
    let repos: MononokeRepos<i32> = MononokeRepos::new();
    repos.add("foo", 1, 100);

    assert!(
        !repos.unload_if_idle("foo", IDLE_WINDOW, Instant::now() + IDLE_WINDOW),
        "nothing could build the repo again"
    );
    assert_eq!(repos.get_by_name("foo").as_deref(), Some(&100));
}

#[mononoke::test]
async fn test_add_eager_repo_builds_now_and_keeps_the_repo_built() {
    let loader = Arc::new(CountingLoader::default());
    let repos: MononokeRepos<i32> = MononokeRepos::new_lazy(Arc::new(NeverLoads));

    let repo = repos
        .add_eager_repo("foo", 1, loader.clone())
        .await
        .unwrap();
    assert_eq!(*repo, 42);
    assert_eq!(loader.calls.load(Ordering::SeqCst), 1);
    drop(repo);

    assert_eq!(repos.get_by_name("foo").as_deref(), Some(&42));
    assert_eq!(repos.get_by_id(1).as_deref(), Some(&42));
    assert!(
        !repos.unload_if_idle("foo", IDLE_WINDOW, Instant::now() + IDLE_WINDOW),
        "its readers may use `get_by_name` alone, which never builds it again"
    );
}

#[mononoke::test]
async fn test_add_eager_repo_returns_a_built_repo_without_building() {
    let repos: MononokeRepos<i32> = MononokeRepos::new_lazy(Arc::new(NeverLoads));
    repos.add("foo", 1, 100);

    let repo = repos
        .add_eager_repo("foo", 1, Arc::new(NeverLoads))
        .await
        .unwrap();
    assert_eq!(*repo, 100);
}

#[mononoke::test]
async fn test_add_eager_repo_keeps_a_lazy_repo_built() {
    let repos = built_lazy_repo(Arc::new(NeverLoads)).await;

    let repo = repos
        .add_eager_repo("foo", 1, Arc::new(NeverLoads))
        .await
        .unwrap();
    assert_eq!(*repo, 100);
    drop(repo);
    assert!(
        !repos.unload_if_idle("foo", IDLE_WINDOW, Instant::now() + IDLE_WINDOW),
        "an eager assignment keeps the repo built, even when a request built it first"
    );
}

#[mononoke::test]
async fn test_add_eager_repo_during_a_first_request_builds_once() {
    let gate = Arc::new(Gate::default());
    let (repos, request) = bounded(start_build(&gate)).await;

    let add = {
        let repos = Arc::clone(&repos);
        mononoke::spawn_task(
            async move { repos.add_eager_repo("foo", 1, Arc::new(NeverLoads)).await },
        )
    };
    gate.release.notify_one();

    let requested = bounded(request)
        .await
        .unwrap()
        .unwrap()
        .expect("foo is assigned");
    let added = bounded(add).await.unwrap().unwrap();
    assert!(Arc::ptr_eq(&requested, &added), "one build serves both");
    assert_eq!(gate.calls.load(Ordering::SeqCst), 1);
}

/// Fails the test rather than hanging it if `future` never finishes.
async fn bounded<F: Future>(future: F) -> F::Output {
    tokio::time::timeout(Duration::from_secs(60), future)
        .await
        .expect("timed out")
}

/// Starts an eager add of `foo` with a gated build, returning once the build
/// is in flight.
async fn start_eager_add(
    gate: &Arc<Gate>,
    repos: &Arc<MononokeRepos<i32>>,
) -> JoinHandle<Result<Arc<i32>>> {
    let add = {
        let repos = Arc::clone(repos);
        let loader = Arc::new(GatedLoader(Arc::clone(gate)));
        mononoke::spawn_task(async move { repos.add_eager_repo("foo", 1, loader).await })
    };
    bounded(gate.started.notified()).await;
    add
}

#[mononoke::test]
async fn test_concurrent_eager_adds_share_one_build() {
    let gate = Arc::new(Gate::default());
    let repos = Arc::new(MononokeRepos::new_lazy(Arc::new(NeverLoads)));
    let add = start_eager_add(&gate, &repos).await;
    // `NeverLoads` panics if reached: the second add joins the build in flight.
    let mut joined = Box::pin(repos.add_eager_repo("foo", 1, Arc::new(NeverLoads)));
    assert!(futures::poll!(joined.as_mut()).is_pending());

    gate.release.notify_one();
    let added = bounded(add).await.unwrap().unwrap();
    let joined = bounded(joined).await.unwrap();
    assert!(Arc::ptr_eq(&added, &joined), "one build serves both");
    assert_eq!(gate.calls.load(Ordering::SeqCst), 1);
}

#[mononoke::test]
async fn test_a_repo_removed_during_its_eager_add_is_not_resurrected() {
    let gate = Arc::new(Gate::default());
    let repos = Arc::new(MononokeRepos::new_lazy(Arc::new(NeverLoads)));
    let add = start_eager_add(&gate, &repos).await;

    // `on_drop_shard` while the build is in flight.
    repos.remove("foo");
    gate.release.notify_one();

    // The caller that started the build fails, as the repo is not served.
    let err = bounded(add).await.unwrap().unwrap_err();
    assert!(
        err.to_string().contains("Repo foo was removed"),
        "unexpected error: {err:#}"
    );
    assert!(repos.get_by_name("foo").is_none(), "removed repo came back");
    assert_eq!(repos.iter_names().count(), 0);
}

#[mononoke::test]
async fn test_a_failed_eager_add_leaves_the_repo_registered_and_eager() {
    let repos: MononokeRepos<i32> = MononokeRepos::new_lazy(Arc::new(CountingLoader::default()));

    let err = repos
        .add_eager_repo("foo", 1, Arc::new(FailingLoader))
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("no config for foo"),
        "unexpected error: {err:#}"
    );
    assert_eq!(repos.iter_names().collect::<Vec<_>>(), vec!["foo"]);
    assert!(repos.get_by_name("foo").is_none(), "the repo is not built");

    // `NeverLoads` panics if reached: the failure is held, not built again.
    let err = repos
        .add_eager_repo("foo", 1, Arc::new(NeverLoads))
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("Not retrying build of repo foo"),
        "unexpected error: {err:#}"
    );

    // Once the hold expires, a first request builds the repo, which stays
    // built: the failed adds made it eager.
    let repo_slot = repos.name_to_repo_map.load().get("foo").cloned().unwrap();
    repo_slot.expire_cached_failure();
    assert_eq!(repos.get("foo").await.unwrap().as_deref(), Some(&42));
    assert!(
        !repos.unload_if_idle("foo", IDLE_WINDOW, Instant::now() + IDLE_WINDOW),
        "the failed adds made the repo eager"
    );
}

#[mononoke::test]
async fn test_a_dropped_eager_add_leaves_an_eager_repo_and_its_build() {
    let gate = Arc::new(Gate::default());
    let repos = Arc::new(MononokeRepos::new_lazy(Arc::new(NeverLoads)));
    let add = start_eager_add(&gate, &repos).await;

    // The caller gives up on the add while its build is in flight, such as a
    // Git server request whose rescue adds the repo.
    add.abort();
    assert!(bounded(add).await.unwrap_err().is_cancelled());
    assert_eq!(repos.iter_names().collect::<Vec<_>>(), vec!["foo"]);

    // The build carries on, and lands in the repo's slot.
    gate.release.notify_one();
    let repo = bounded(repos.get("foo"))
        .await
        .unwrap()
        .expect("foo is assigned");
    assert_eq!(*repo, 42);
    assert_eq!(gate.calls.load(Ordering::SeqCst), 1);
    drop(repo);
    assert!(
        !repos.unload_if_idle("foo", IDLE_WINDOW, Instant::now() + IDLE_WINDOW),
        "the add made the repo eager before it was dropped"
    );
}

#[mononoke::test]
fn test_a_rebuild_finishing_after_its_repo_was_added_again() {
    let repos: MononokeRepos<i32> = MononokeRepos::new();
    repos.add("foo", 1, 100);
    // Reconcile starts rebuilding `foo` here. ShardManager drops it and
    // assigns it again while the new build is in flight.
    repos.remove("foo");
    repos.add_lazy_repo("foo", 1);

    // FIXME: the rebuild is installed over the new assignment, as
    // `reload_if_present` finds the repo by name.
    assert!(repos.reload_if_present(1, "foo".to_string(), 200));
    assert_eq!(repos.get_by_name("foo").as_deref(), Some(&200));
}

#[mononoke::test]
fn test_a_rebuild_of_a_repo_added_again_before_it_started() {
    let repos: MononokeRepos<i32> = MononokeRepos::new();
    repos.add("foo", 1, 100);
    // Reconcile compares `foo`'s live config with the repo serving it.
    // ShardManager drops `foo` and assigns it again before the rebuild
    // starts, and the new assignment builds it from a newer config.
    repos.remove("foo");
    repos.add("foo", 1, 300);

    // FIXME: the older rebuild replaces the newer repo, as
    // `reload_if_present` finds the repo by name.
    assert!(repos.reload_if_present(1, "foo".to_string(), 200));
    assert_eq!(repos.get_by_name("foo").as_deref(), Some(&200));
}

#[mononoke::test]
fn test_a_shallow_build_finishing_after_a_request_registered_the_repo() {
    let repos: MononokeRepos<i32> = MononokeRepos::new();
    // Reconcile starts building `foo`, which is enabled but not loaded here. A
    // request registers it meanwhile, as Multi-Repo Land's `get_or_load_repo`
    // does for a repo that joined the tier.
    repos.add_lazy_repo("foo", 1);

    // The build is added only where the repo is still absent: the slot the
    // request registered is kept, unbuilt.
    assert!(!repos.add_if_absent("foo", 1, 200));
    assert!(repos.contains("foo"));
    assert!(repos.get_by_name("foo").is_none());
    assert!(repos.add_if_absent("bar", 2, 300));
    assert_eq!(repos.get_by_name("bar").as_deref(), Some(&300));
}
