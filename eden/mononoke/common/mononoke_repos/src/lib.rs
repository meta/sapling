/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use anyhow::Ok;
use anyhow::Result;
use anyhow::bail;
use arc_swap::ArcSwap;
use async_trait::async_trait;
use futures::future::BoxFuture;
use parking_lot::Mutex;

mod slot;

pub use crate::slot::RepoSlot;

/// The future is owned rather than borrowing the loader: the load runs on a
/// task that outlives the call that started it.
#[async_trait]
pub trait RepoLoader<R>: Send + Sync {
    fn load(&self, repo_name: String) -> BoxFuture<'static, Result<R>>;

    /// The repo id of the repo called `repo_name`, if this loader serves it
    /// without anything having added it: [`MononokeRepos::get`] then adds its
    /// slot and builds it.
    async fn find(&self, _repo_name: &str) -> Result<Option<i32>> {
        Ok(None)
    }
}

/// Set of repos currently associated with an instance of Mononoke
/// service or command. This type doesn't derive clone and thus
/// sharing of MononokeRepo should occur under Arc / Rc clones.
pub struct MononokeRepos<R> {
    name_to_repo_map: ArcSwap<HashMap<String, Arc<RepoSlot<R>>>>,
    id_to_name_map: ArcSwap<HashMap<i32, String>>,
    update_lock: Arc<Mutex<()>>, // Dedicated lock for guarding update operations.
    /// Absent for a collection whose repos are all built elsewhere and handed
    /// in through `add` and friends.
    loader: Option<Arc<dyn RepoLoader<R>>>,
}

impl<R> MononokeRepos<R> {
    /// Creates a new instance of MononokeRepos that starts out
    /// with zero repos.
    pub fn new() -> Self {
        Self {
            name_to_repo_map: ArcSwap::from_pointee(HashMap::new()),
            id_to_name_map: ArcSwap::from_pointee(HashMap::new()),
            update_lock: Arc::new(Mutex::new(())),
            loader: None,
        }
    }

    /// Set once, at construction, so a collection never exists in a state
    /// where it is meant to build but cannot.
    pub fn new_lazy(loader: Arc<dyn RepoLoader<R>>) -> Self {
        Self {
            loader: Some(loader),
            ..Self::new()
        }
    }

    /// Whether this collection can build a placeholder on request, i.e. was
    /// constructed with a loader.
    pub fn loads_on_demand(&self) -> bool {
        self.loader.is_some()
    }

    /// Whether the repo is present here, built or not.
    pub fn contains(&self, repo_name: &str) -> bool {
        self.name_to_repo_map.load().contains_key(repo_name)
    }

    /// Get the repo corresponding to the repo-name if the repo
    /// has been loaded for the service/command, else return None.
    pub fn get_by_name(&self, repo_name: &str) -> Option<Arc<R>> {
        self.name_to_repo_map.load().get(repo_name)?.loaded()
    }

    /// Like [`Self::get_by_name`], but not a read of the repo: for checks,
    /// which must not keep it from being unloaded as idle.
    pub fn peek_by_name(&self, repo_name: &str) -> Option<Arc<R>> {
        self.name_to_repo_map.load().get(repo_name)?.peek_loaded()
    }

    /// Get the repo corresponding to the repo-id if the repo
    /// has been loaded for the service/command, else return None.
    pub fn get_by_id(&self, repo_id: i32) -> Option<Arc<R>> {
        self.id_to_name_map
            .load()
            .get(&repo_id)
            .and_then(|repo_name| self.name_to_repo_map.load().get(repo_name)?.loaded())
    }

    /// Returns an iterator over the set of repos currently loaded
    /// for the service/command.
    pub fn iter(&self) -> impl Iterator<Item = Arc<R>> + use<R> {
        let result: Vec<_> = self
            .name_to_repo_map
            .load()
            .values()
            .filter_map(|repo_slot| repo_slot.peek_loaded())
            .collect();
        result.into_iter()
    }

    /// Returns an iterator over the set of repo-names corresponding
    /// to the repos currently loaded for the service / command.
    pub fn iter_names(&self) -> impl Iterator<Item = String> + use<R> {
        let result: Vec<_> = self
            .id_to_name_map
            .load()
            .values()
            .map(|name| name.to_string())
            .collect();
        result.into_iter()
    }

    /// Names of the repos that are **built**, unlike [`Self::iter_names`],
    /// which also reports repos that are merely assigned. Rebuild decisions
    /// need this one: an unbuilt repo has no resolved config to compare
    /// against, so counting it as loaded makes it look permanently drifted.
    pub fn iter_loaded_names(&self) -> impl Iterator<Item = String> + use<R> {
        let result: Vec<_> = self
            .name_to_repo_map
            .load()
            .iter()
            .filter(|(_, repo_slot)| repo_slot.peek_loaded().is_some())
            .map(|(name, _)| name.to_string())
            .collect();
        result.into_iter()
    }

    /// Returns an iterator over the set of repo-ids corresponding
    /// to the repos currently loaded for the service / command.
    pub fn iter_ids(&self) -> impl Iterator<Item = i32> + use<R> {
        let result: Vec<_> = self.id_to_name_map.load().keys().copied().collect();
        result.into_iter()
    }

    /// Private method that performs the add/update operations without lock-related
    /// logic. The public accessors to this method ensure that the lock is
    /// acquired before this method is invoked. Returns the slot it added.
    fn add_or_update_inner(
        &self,
        repo_name: &str,
        repo_id: i32,
        repo_slot: RepoSlot<R>,
    ) -> Arc<RepoSlot<R>> {
        // First, add the repo-id to repo-name mapping since the actual
        // repo addition should be the last step.
        let id_to_name_map = self.id_to_name_map.load();
        let mut new_id_to_name_map = HashMap::from_iter(
            id_to_name_map
                .iter()
                .map(|(id, name)| (*id, name.to_string())),
        );
        new_id_to_name_map.insert(repo_id, repo_name.to_string());
        self.id_to_name_map.store(Arc::new(new_id_to_name_map));

        // Add the repo-name to repo mapping.
        let name_to_repo_map = self.name_to_repo_map.load();
        let mut new_name_to_repo_map = HashMap::from_iter(
            name_to_repo_map
                .iter()
                .map(|(name, repo_slot)| (name.to_string(), Arc::clone(repo_slot))),
        );
        let repo_slot = Arc::new(repo_slot);
        new_name_to_repo_map.insert(repo_name.to_string(), Arc::clone(&repo_slot));
        self.name_to_repo_map.store(Arc::new(new_name_to_repo_map));
        repo_slot
    }

    /// Adds a new repo corresponding to the provided repo-name
    /// and repo-id. If a repo already exists for that combination,
    /// then it is replaced by the passed in new repo.
    /// NOTE: This is a mutex guarded operation that can induce wait times for
    /// the caller thread. If this isn't desired, use try_add instead.
    /// Before calling this method ensure that the caller is not holding additional
    /// locks. If the caller does hold additional locks, ensure that the locks are
    /// acquired in proper sequence to avoid deadlock or starvation.
    pub fn add(&self, repo_name: &str, repo_id: i32, repo: R) {
        // Acquire the lock to avoid race conditions during update.
        let lock = self.update_lock.lock();
        self.add_or_update_inner(
            repo_name,
            repo_id,
            RepoSlot::eager(repo_name.to_string(), Arc::new(repo)),
        );
        // Drop the lock to allow other threads to update the repos.
        drop(lock);
    }

    /// Registers a repo as assigned to this service without building it. The
    /// repo is reported by `iter_names` and `iter_ids`, but `get_by_name` and
    /// `get_by_id` return `None` for it until something builds it.
    ///
    /// No-op if the repo is already present: registering an assignment only
    /// ever adds one, and never un-builds a repo that is already loaded.
    pub fn add_lazy_repo(&self, repo_name: &str, repo_id: i32) {
        self.get_or_add_lazy_slot(repo_name, repo_id);
    }

    /// The repo's slot, adding a lazy one if the repo is absent.
    fn get_or_add_lazy_slot(&self, repo_name: &str, repo_id: i32) -> Arc<RepoSlot<R>> {
        let _lock = self.update_lock.lock();
        // Presence check under update_lock is atomic vs add/remove/populate.
        if let Some(repo_slot) = self.name_to_repo_map.load().get(repo_name) {
            return Arc::clone(repo_slot);
        }
        self.add_or_update_inner(repo_name, repo_id, RepoSlot::lazy(repo_name.to_string()))
    }

    /// Adds a built repo only if the repo is absent: a repo already present,
    /// built or not, is kept. Returns whether it added the repo.
    pub fn add_if_absent(&self, repo_name: &str, repo_id: i32, repo: R) -> bool {
        let _lock = self.update_lock.lock();
        if self.contains(repo_name) {
            return false;
        }
        self.add_or_update_inner(
            repo_name,
            repo_id,
            RepoSlot::eager(repo_name.to_string(), Arc::new(repo)),
        );
        true
    }

    /// Attempts to add a new repo corresponding to the provided repo-name
    /// and repo-id. If a repo already exists for that combination, then
    /// it is replaced by the passed in new repo.
    /// NOTE: Repo changes are guarded by a mutex. This method attempts
    /// to acquire the lock if it is available, without getting blocked
    /// on the lock.
    pub fn try_add(&self, repo_name: &str, repo_id: i32, repo: R) -> Result<()> {
        // Attempt to acquire the lock before add, to avoid race condition.
        match self.update_lock.try_lock() {
            // Lock acquired, add repo.
            Some(lock) => {
                self.add_or_update_inner(
                    repo_name,
                    repo_id,
                    RepoSlot::eager(repo_name.to_string(), Arc::new(repo)),
                );
                drop(lock);
                Ok(())
            }
            // Someone else has the lock, bail.
            None => bail!("Lock could not be acquired for repo {repo_name}"),
        }
    }

    /// Private method that performs the remove operations without lock-related
    /// logic. The public accessors to this method ensure that the lock is
    /// acquired before this method is invoked.
    fn remove_inner(&self, repo_name: &str) {
        // First, remove the repo-id to repo-name mapping that exists
        // for this repo-name.
        let id_to_name_map = self.id_to_name_map.load();
        let new_id_to_name_map =
            HashMap::from_iter(id_to_name_map.iter().filter_map(|(id, name)| {
                if name != repo_name {
                    Some((*id, name.to_string()))
                } else {
                    None
                }
            }));
        self.id_to_name_map.store(Arc::new(new_id_to_name_map));
        // Remove the repo-name to repo mapping.
        let name_to_repo_map = self.name_to_repo_map.load();
        let new_name_to_repo_map =
            HashMap::from_iter(name_to_repo_map.iter().filter_map(|(name, repo_slot)| {
                if name != repo_name {
                    Some((name.to_string(), Arc::clone(repo_slot)))
                } else {
                    None
                }
            }));
        self.name_to_repo_map.store(Arc::new(new_name_to_repo_map));
    }

    /// Removes an existing repo if that repo exists. If it doesn't
    /// then this method is essentially a no-op.
    /// NOTE: This is a mutex guarded operation that can induce wait
    /// times for the caller thread. If this isn't desired, use
    /// try_remove instead.
    pub fn remove(&self, repo_name: &str) {
        // Acquire the lock to avoid race conditions during update.
        let lock = self.update_lock.lock();
        self.remove_inner(repo_name);
        // Drop the lock to allow other threads to update the repos.
        drop(lock);
    }

    /// Attempts to remove an existing repo if that repo exists. If it
    /// doesn't then this method is essentially a no-op.
    /// NOTE: Repo changes are guarded by a mutex. This method attempts
    /// to acquire the lock if it is available, without getting blocked
    /// on the lock.
    pub fn try_remove(&self, repo_name: &str) -> Result<()> {
        // Attempt to acquire the lock before remove, to avoid race condition.
        match self.update_lock.try_lock() {
            // Lock acquired, remove repo.
            Some(lock) => {
                self.remove_inner(repo_name);
                drop(lock);
                Ok(())
            }
            // Someone else has the lock, bail.
            None => bail!("Lock could not be acquired for repo {repo_name}"),
        }
    }

    /// Runs `f` if the repo is absent, while no repo can be added or removed,
    /// and returns what it returns, for the caller to drop once the collection
    /// is unlocked. `f` must not call back into this collection: `update_lock`
    /// is not re-entrant.
    pub fn if_absent<T>(&self, repo_name: &str, f: impl FnOnce() -> T) -> Option<T> {
        let _lock = self.update_lock.lock();
        (!self.contains(repo_name)).then(f)
    }

    /// Method responsible for bulk populating MononokeRepos from an
    /// input iterator of Repos. This method completely discards any previous
    /// repos that were part of MononokeRepos and uses the input to generate
    /// a new collection. Do not use for partial updates.
    /// NOTE: This is a mutex guarded operation that can induce wait times for
    /// the caller thread.
    /// Before calling this method ensure that the caller is not holding additional
    /// locks. If the caller does hold additional locks, ensure that the locks are
    /// acquired in proper sequence to avoid deadlock or starvation.
    pub fn populate<I>(&self, repos: I)
    where
        I: IntoIterator<Item = (i32, String, R)>,
    {
        // Acquire the lock to avoid race conditions during update.
        let lock = self.update_lock.lock();
        let mut id_to_name_map: HashMap<i32, String> = HashMap::new();
        let mut name_to_repo_map: HashMap<String, Arc<RepoSlot<R>>> = HashMap::new();
        for (id, name, repo) in repos.into_iter() {
            id_to_name_map.insert(id, name.to_string());
            let repo_slot = RepoSlot::eager(name.clone(), Arc::new(repo));
            name_to_repo_map.insert(name, Arc::new(repo_slot));
        }
        self.id_to_name_map.store(Arc::new(id_to_name_map));
        self.name_to_repo_map.store(Arc::new(name_to_repo_map));
        // Drop the lock to allow other threads to update the repos.
        drop(lock);
    }

    /// Concurrent callers for the same repo share a single build, and a caller
    /// that goes away neither cancels nor restarts it.
    ///
    /// An absent repo is added as a lazy repo first if the loader finds it
    /// ([`RepoLoader::find`]).
    ///
    /// `None` covers both "not assigned to this service" and "assigned, but
    /// this collection cannot load anything", deliberately: splitting them
    /// would send a reader looking at shard assignment over a wiring mistake.
    pub async fn get(&self, repo_name: &str) -> Result<Option<Arc<R>>>
    where
        R: Send + Sync + 'static,
    {
        let repo_slot = match self.name_to_repo_map.load().get(repo_name).cloned() {
            Some(repo_slot) => repo_slot,
            None => {
                let Some(loader) = &self.loader else {
                    return Ok(None);
                };
                let Some(repo_id) = loader.find(repo_name).await? else {
                    return Ok(None);
                };
                self.get_or_add_lazy_slot(repo_name, repo_id)
            }
        };

        if let Some(repo) = repo_slot.loaded() {
            return Ok(Some(repo));
        }

        let Some(loader) = self.loader.clone() else {
            return Ok(None);
        };

        repo_slot.get_or_build(loader).await.map(Some)
    }

    /// Builds the repo now with `loader`, through its slot, adding it as a
    /// lazy repo first if it is absent: concurrent callers share one build, and
    /// a built repo is returned as is. The repo is eager from the call on, like
    /// a repo added with [`Self::add`]: once built, it stays built however long
    /// it is idle, even if this call failed or was dropped and a request built
    /// it.
    ///
    /// A failed build leaves the repo registered but unbuilt, and its failure
    /// is held for 10 s, as for a first request: a call after that builds it
    /// again. Dropping the call revokes nothing, as the build carries on in the
    /// slot. A repo removed while it builds is not added back, and the call
    /// fails.
    pub async fn add_eager_repo(
        &self,
        repo_name: &str,
        repo_id: i32,
        loader: Arc<dyn RepoLoader<R>>,
    ) -> Result<Arc<R>>
    where
        R: Send + Sync + 'static,
    {
        let repo_slot = self.get_or_add_lazy_slot(repo_name, repo_id);
        repo_slot.make_sticky();
        let repo = repo_slot.get_or_build(loader).await?;
        if !self
            .name_to_repo_map
            .load()
            .get(repo_name)
            .is_some_and(|current| Arc::ptr_eq(current, &repo_slot))
        {
            bail!("Repo {repo_name} was removed");
        }
        Ok(repo)
    }

    /// Like [`Self::get_by_id`], for a repo that another repo depends on, such
    /// as a git submodule dependency: the repo is never unloaded from then on,
    /// as its dependents read it without building it.
    pub fn get_sticky_by_id(&self, repo_id: i32) -> Option<Arc<R>> {
        let id_to_name_map = self.id_to_name_map.load();
        let repo_slot = self
            .name_to_repo_map
            .load()
            .get(id_to_name_map.get(&repo_id)?)?
            .clone();
        repo_slot.make_sticky();
        repo_slot.loaded()
    }

    /// Resets a built repo to unbuilt if nothing has read it for `window`
    /// before `now` and nothing outside this collection holds it. The next
    /// `get` builds it again; until then `get_by_name` and `get_by_id` return
    /// `None`, as for a placeholder. Listing and rebuild checks do not count
    /// as reads. Never unloads without a loader, which nothing could rebuild,
    /// nor an eager repo, which its readers may not build again. Call it only
    /// while every reader of the repo goes through `get`.
    /// Returns whether the repo was unloaded.
    pub fn unload_if_idle(&self, repo_name: &str, window: Duration, now: Instant) -> bool {
        if self.loader.is_none() {
            return false;
        }
        let Some(repo_slot) = self.name_to_repo_map.load().get(repo_name).cloned() else {
            return false;
        };
        repo_slot.unload_if_idle(window, now)
    }

    /// Builds `serving`, the repo built here for `repo_name`, again with
    /// `build`, and swaps the new repo in. The old repo keeps serving until
    /// then, and stays if the build fails. `None`, without swapping, unless the
    /// repo's slot still serves `serving` once the build finishes, and without
    /// building if it no longer does when called: a rebuild never builds an
    /// unbuilt repo nor resurrects a removed one, and replaces only the repo
    /// its caller compared against, never one the repo was added again or
    /// rebuilt with meanwhile.
    ///
    /// Runs on the caller's task, outside the slot's single-flight: there is
    /// nothing to share, as a built slot has no build in flight.
    pub async fn rebuild_if_present(
        &self,
        repo_name: &str,
        serving: &Arc<R>,
        build: impl Future<Output = Result<R>>,
    ) -> Result<Option<Arc<R>>> {
        let Some(repo_slot) = self.name_to_repo_map.load().get(repo_name).cloned() else {
            return Ok(None);
        };
        if !repo_slot
            .peek_loaded()
            .is_some_and(|current| Arc::ptr_eq(&current, serving))
        {
            return Ok(None);
        }

        let repo = Arc::new(build.await?);
        let replaced = repo_slot.replace(serving, Arc::clone(&repo));
        let still_present = self
            .name_to_repo_map
            .load()
            .get(repo_name)
            .is_some_and(|current| Arc::ptr_eq(current, &repo_slot));
        Ok((replaced && still_present).then_some(repo))
    }
}

#[cfg(test)]
mod tests;
