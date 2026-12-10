/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::collections::HashMap;
use std::fmt;
use std::fmt::Display;
use std::io::BufRead;
use std::io::BufReader;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use std::time::SystemTime;

use actions::UpdateAction;
use anyhow::Error;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use anyhow::format_err;
use async_runtime::block_on;
use atexit::AtExit;
use context::CoreContext;
use dag::Vertex;
use fs::File;
use manifest::FileMetadata;
use manifest::FileType;
use manifest::Manifest;
use manifest_tree::TreeManifest;
use minibytes::Bytes;
use parking_lot::Mutex;
use pathmatcher::AlwaysMatcher;
use pathmatcher::DynMatcher;
use pathmatcher::Matcher;
use pathmatcher::UnionMatcher;
use progress_model::ProgressBar;
use redacted::redact_if_needed;
use repo::repo::Repo;
use serde::Deserialize;
use slex::Items;
use storemodel::FileStore;
use tracing::debug;
use tracing::instrument;
use tracing::warn;
use treestate::dirstate;
use treestate::filestate::FileStateV2;
use treestate::filestate::StateFlags;
use treestate::treestate::TreeState;
use types::FetchCause;
use types::FetchContext;
use types::HgId;
use types::Key;
use types::RepoPath;
use types::RepoPathBuf;
use types::errors::KeyedError;
use types::errors::PermissionDenied;
use types::hgid::MF_ADDED_NODE_ID;
use types::hgid::MF_MODIFIED_NODE_ID;
use types::hgid::MF_UNTRACKED_NODE_ID;
use util::fs_err as fs;
use vfs::UpdateFlag;
use vfs::VFS;
use vfs::VfsBatchError;
use vfs::Work;
use workingcopy::sparse;
use workingcopy::workingcopy::LockedWorkingCopy;

use crate::watchman_state::WatchmanStateChange;

#[allow(dead_code)]
mod actions;
#[allow(dead_code)]
mod conflict;
pub mod edenfs;
pub mod errors;
#[allow(dead_code)]
mod merge;
mod watchman_state;

pub use actions::Action;
pub use actions::ActionMap;
use configmodel::Config;
use configmodel::ConfigExt;
pub use conflict::Conflict;
pub use merge::Merge;
pub use merge::MergeResult;
use status::FileStatus;
use status::Status;

// Affects progress update frequency and thread count for small checkout.
const VFS_BATCH_SIZE: usize = 128;

#[derive(PartialEq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckoutMode {
    RevertConflicts,
    AbortIfConflicts,
    MergeConflicts,
    AbortIfUncommittedChanges,
}

/// Contains lists of files to be removed / updated during checkout.
pub struct CheckoutPlan {
    /// Files to be removed.
    remove: Vec<RepoPathBuf>,
    /// Files that needs their content updated.
    /// `None` means the file was already written in a previous, interrupted checkout.
    update_content: HashMap<RepoPathBuf, Option<UpdateContentAction>>,
    /// Count of items in update_content we are skipping due to progress (i.e. count of
    /// `None` values in `update_content`).
    skipped_updates: usize,
    /// Files that only need X flag updated.
    update_meta: Vec<UpdateMetaAction>,
    progress: Option<Arc<Mutex<CheckoutProgress>>>,
    checkout: Checkout,
}

struct CheckoutProgress {
    file: File,
    vfs: VFS,
    /// Recording of the file time and size that have already been written.
    state: HashMap<RepoPathBuf, (HgId, u128, u64)>,
}

/// Update content and (possibly) metadata on the file
#[derive(Clone, Debug)]
struct UpdateContentAction {
    /// If content has changed, HgId of new content.
    content_hgid: HgId,
    /// New file type.
    file_type: FileType,
    /// File type of existing file, if any.
    from_file_type: Option<FileType>,
}

/// Only update metadata on the file, do not update content
#[derive(Debug)]
struct UpdateMetaAction {
    /// Path to file.
    path: RepoPathBuf,
    /// true if need to set executable flag, false if need to remove it.
    set_x_flag: bool,
}

/// Errors during checkout.
#[derive(Default, Debug)]
pub struct CheckoutStats {
    /// Error on doing `Work`.
    pub remove_failed: Vec<(RepoPathBuf, Error)>,
    set_exec_failed: Vec<(RepoPathBuf, Error)>,
    write_failed: Vec<(RepoPathBuf, Error)>,

    /// Store fetch errors
    fetch_failed: Vec<(RepoPathBuf, Error)>,

    /// Errors not associated with a path.
    other_failed: Vec<Error>,
}

const DEFAULT_CONCURRENCY: usize = 16;
const MAX_CHECK_UNKNOWN: usize = 5000;

#[derive(Clone)]
pub struct Checkout {
    vfs: VFS,
    concurrency: usize,
}

impl Checkout {
    pub fn default_config(vfs: VFS) -> Self {
        Self {
            vfs,
            concurrency: DEFAULT_CONCURRENCY,
        }
    }

    pub fn from_config(vfs: VFS, config: &dyn Config) -> Result<Self> {
        let concurrency = config
            .get_opt("nativecheckout", "concurrency")
            .map_err(|e| format_err!("Failed to parse nativecheckout.concurrency: {e}"))?;
        let concurrency = concurrency.unwrap_or(DEFAULT_CONCURRENCY);
        Ok(Self { vfs, concurrency })
    }

    pub fn plan_action_map(&self, map: ActionMap) -> CheckoutPlan {
        CheckoutPlan::from_action_map(self.clone(), map)
    }
}

impl CheckoutPlan {
    fn from_action_map(checkout: Checkout, map: ActionMap) -> Self {
        let mut remove = vec![];
        let mut update_content = HashMap::new();
        let mut update_meta = vec![];
        for (path, action) in map.into_iter() {
            match action {
                Action::Remove => remove.push(path),
                Action::UpdateExec(set_x_flag) => {
                    update_meta.push(UpdateMetaAction { path, set_x_flag })
                }
                Action::Update(up) => {
                    update_content.insert(path, Some(UpdateContentAction::new(up)));
                }
            }
        }
        Self {
            remove,
            update_content,
            update_meta,
            progress: None,
            checkout,
            skipped_updates: 0,
        }
    }

    pub fn add_progress(&mut self, path: &Path) -> Result<()> {
        let vfs = &self.checkout.vfs;
        let progress = if path.exists() {
            debug!(?path, "loading progress");
            match CheckoutProgress::load(path, vfs.clone()) {
                Ok(p) => p,
                Err(err) => {
                    warn!(?err, "failed loading progress");
                    CheckoutProgress::new(path, vfs.clone())?
                }
            }
        } else {
            CheckoutProgress::new(path, vfs.clone())?
        };
        self.skipped_updates = progress.filter_already_written(&mut self.update_content);
        self.progress = Some(Arc::new(Mutex::new(progress)));
        Ok(())
    }

    /// Applies plan to the root using store to fetch data.
    ///
    /// Fails fast on critical errors like unable to create threads.
    /// Otherwise, try to keep going as much as possible.
    ///
    /// Returning `Ok` when there is no fatal errors.
    /// Not able to remove files are considered not fatal.
    /// The returned error could also be `CheckoutStats` when there are fatal errors.
    #[instrument(skip_all, err)]
    pub fn apply_store(&self, store: &dyn FileStore) -> Result<CheckoutStats> {
        let vfs = &self.checkout.vfs;

        debug!(
            skipped_count = self.skipped_updates,
            "skipped files based on progress"
        );

        let total = (self.update_content.len() - self.skipped_updates)
            + self.remove.len()
            + self.update_meta.len();
        let bar = ProgressBar::new_adhoc("Updating", total as u64, "files");
        let bar = &bar.bar();

        // Checkout result.
        let mut stats = CheckoutStats::default();

        // Task to write file contents using threads.
        let actions: HashMap<_, _> = self
            .update_content
            .iter()
            .filter_map(|(p, u)| u.as_ref().map(|u| (p.clone(), u.clone())))
            .collect();
        let keys: Vec<_> = actions
            .iter()
            .map(|(p, u)| Key::new(p.clone(), u.content_hgid.clone()))
            .collect();
        let actions = Arc::new(actions);
        let fetch_data_iter = store.get_content_iter(
            FetchContext::new_with_cause(FetchCause::SaplingCheckout),
            keys,
        )?;

        // On Ctrl+C or error, write the "progress" file to help resume.
        let progress = self.progress.clone();
        let support_resume = progress.is_some();
        tracing::debug!(support_resume = support_resume, "apply_store");

        let (progress_tx, progress_rx) = flume::unbounded();

        let on_abort = AtExit::new(
            "checkout progress",
            Box::new(move || {
                if let Some(progress) = progress {
                    tracing::debug!("writing progress (on abort)");
                    let id_paths: Vec<_> = progress_rx.into_iter().collect();
                    progress.lock().record_writes(&id_paths);
                }
            }),
        );

        let mut ready_work = Vec::with_capacity(self.remove.len() + self.update_meta.len());
        ready_work.extend(self.remove.iter().cloned().map(Work::Remove));
        ready_work.extend(
            self.update_meta
                .iter()
                .map(|action| Work::SetExecutable(action.path.to_owned(), action.set_x_flag)),
        );
        let ready_work_items = if ready_work.is_empty() {
            Items::empty()
        } else {
            Items::ready(ready_work)
        };
        let fetch_work_items = fetch_data_iter
            .map_batch(|batch| batch.map_err(VfsBatchError::Batch))
            .try_map_item({
                let actions = Arc::clone(&actions);
                move |(key, data)| {
                    let data = redact_if_needed(data);
                    let Some(action) = actions.get(&key.path) else {
                        return Err(VfsBatchError::Batch(format_err!(
                            "Storage returned unknown key {key}"
                        )));
                    };
                    let flag = type_to_flag(&action.file_type);
                    Ok(Work::Write(
                        key.path.clone(),
                        data,
                        flag,
                        action.from_file_type.as_ref().map(type_to_flag),
                    ))
                }
            });

        // Use slex for parallel VFS writes.
        let n = self.vfs_worker_count(total);
        let result_items = vfs.batch_items(n, ready_work_items.chain(fetch_work_items));

        // Error.
        if fail::eval("checkout-post-progress", |_| ()).is_some() {
            stats.other_failed.push(anyhow::format_err!(
                "Error set by checkout-post-progress FAILPOINTS"
            ));
        }

        // Collect results. The result stream closes when all workers exit.
        for result_batch in result_items.into_batches() {
            match result_batch {
                Ok(result_batch) => {
                    for work in result_batch {
                        // Only record successful writes to progress.
                        if let Work::Write(path, ..) = work {
                            if let Some(action) = actions.get(&path) {
                                let _ = progress_tx.send((action.content_hgid, path));
                            }
                        }
                    }
                }
                Err(VfsBatchError::Work(work, err)) => match work {
                    Work::Remove(path) => stats.remove_failed.push((path, err)),
                    Work::SetExecutable(path, _) => stats.set_exec_failed.push((path, err)),
                    Work::Write(path, ..) => stats.write_failed.push((path, err)),
                    Work::Batch(_) => unreachable!(),
                },
                Err(VfsBatchError::Batch(err)) => match err
                    .chain()
                    .filter_map(|err| err.downcast_ref::<KeyedError>())
                    .next()
                    .map(|ke| ke.0.path.clone())
                {
                    Some(path) => stats.fetch_failed.push((path, err)),
                    None => stats.other_failed.push(err),
                },
            }
        }
        drop(progress_tx);

        // Update progress bar with total count
        bar.increase_position(total as u64);

        // Sort errors for stable output order.
        for errs in [
            &mut stats.write_failed,
            &mut stats.set_exec_failed,
            &mut stats.remove_failed,
            &mut stats.fetch_failed,
        ] {
            errs.sort_by(|(path_a, _), (path_b, _)| path_a.cmp(path_b));
        }

        let is_fatal = stats.is_fatal();
        tracing::debug!(is_fatal = is_fatal, "apply_store");
        if is_fatal {
            return Err(stats.into());
        } else {
            // No need to write progress file on success.
            on_abort.cancel();
        }

        Ok(stats)
    }

    fn vfs_worker_count(&self, total: usize) -> usize {
        match thread::available_parallelism() {
            Ok(v) => v
                .get()
                .min(self.checkout.concurrency)
                .min(total / VFS_BATCH_SIZE),
            Err(_) => 1,
        }
        .max(1)
    }

    pub fn apply_store_dry_run(&self, store: &dyn FileStore) -> Result<(usize, u64)> {
        let keys = self.update_content.iter().filter_map(|(p, u)| {
            u.as_ref()
                .map(|u| Key::new(p.clone(), u.content_hgid.clone()))
        });
        let keys: Vec<_> = keys.collect();
        let (mut count, mut size) = (0, 0);
        let iter = store.get_content_iter(
            FetchContext::new_with_cause(FetchCause::SaplingCheckout),
            keys,
        )?;
        for result in iter {
            let (_key, data) = result?;
            count += 1;
            size += data.len() as u64;
        }
        Ok((count, size))
    }

    pub fn check_conflicts(&self, status: &Status) -> Vec<&RepoPath> {
        let mut conflicts = vec![];

        for file in self.removed_files() {
            if status.status(file).is_some() {
                // Include "unknown" files as conflicts. When generating the diff, we skip
                // unknown files that don't conflict. So, if the diff said to remove an
                // unknown file, it must have had a path conflict.
                conflicts.push(file.as_repo_path());
            }
        }

        for file in self
            .update_content
            .keys()
            .chain(self.update_meta.iter().map(|u| &u.path))
        {
            // Unknown files are handled separately in check_unknown_files
            if !matches!(status.status(file), None | Some(FileStatus::Unknown)) {
                conflicts.push(file.as_repo_path());
            }
        }
        conflicts
    }

    pub fn check_unknown_files(
        &self,
        manifest: &impl Manifest,
        store: &dyn FileStore,
        tree_state: &mut TreeState,
        status: &Status,
    ) -> Result<Vec<RepoPathBuf>> {
        let vfs = &self.checkout.vfs;

        let unknown: Vec<&RepoPathBuf> = status.unknown().collect();
        if unknown.is_empty() {
            return Ok(Vec::new());
        }

        let case_sensitive = vfs.case_sensitive();

        // If case insensitive, the case of files in `unknown` might be different from
        // that of `filtered_update_content`. When we look up the file in the manifest, we
        // need to use case of `filtered_update_content`. So, create a map of normalized
        // (lower case) name to manifest name.
        let mut update_content_lower_case = HashMap::new();
        if !case_sensitive {
            update_content_lower_case = self
                .update_content
                .keys()
                .map(|p| (p.to_lower_case(), p))
                .collect::<HashMap<_, _>>();
        }

        let mut check_content = vec![];
        let mut paths = Vec::new();

        let bar = ProgressBar::new_adhoc("Checking untracked", unknown.len() as u64, "files");

        for file in unknown {
            bar.increase_position(1);
            bar.set_message(file.to_string());

            let (going_to_overwrite, file) = if case_sensitive {
                (self.update_content.contains_key(file), file)
            } else {
                match update_content_lower_case.get(&file.to_lower_case()) {
                    Some(file) => (true, *file),
                    None => (false, file),
                }
            };

            if !going_to_overwrite {
                continue;
            }

            let state = if vfs.case_sensitive() {
                tree_state.get(file)?
            } else {
                let matches = tree_state.get_keys_ignorecase(file)?;
                let mut matches = matches.into_iter();
                let next = matches.next();
                match next {
                    None => None,
                    Some(next) => {
                        if let Some(extra) = matches.next() {
                            warn!(
                                "TreeState::get_ignorecase found multiple files on case insensitive fs for {}: {:?}, {:?}",
                                file, next, extra
                            );
                        }
                        tree_state.get(next)?
                    }
                }
            };
            let unknown = state.is_none_or(|state| !state.state.is_tracked());

            if unknown && matches!(vfs.is_file(file), Ok(true)) {
                let repo_path = file.as_repo_path();
                let hgid = match manifest.get_file(repo_path) {
                    Err(err) if err.downcast_ref::<PermissionDenied>().is_some() => {
                        paths.push(file.clone());
                        continue;
                    }
                    Err(err) => return Err(err),
                    Ok(Some(m)) => m.hgid,
                    Ok(None) => {
                        bail!("{repo_path} not found in manifest when checking for unknown files")
                    }
                };
                let key = Key::new(file.clone(), hgid);
                check_content.push(key);
            }
        }

        if check_content.len() > MAX_CHECK_UNKNOWN {
            warn!(
                "Working directory has {} untracked files, not going to check their content. Use --clean to overwrite files without checking",
                check_content.len()
            );
            let unknowns = check_content.into_iter().map(|k| k.path).collect();
            return Ok(unknowns);
        }

        for entry in store.get_content_iter(
            FetchContext::new_with_cause(FetchCause::SaplingCheckout),
            check_content,
        )? {
            let (key, data) = entry?;
            if let Some(path) = Self::check_content(vfs, key, data.into_bytes()) {
                paths.push(path);
            }
        }
        Ok(paths)
    }

    fn check_content(vfs: &VFS, key: Key, data: Bytes) -> Option<RepoPathBuf> {
        let path = &key.path;
        match Self::check_file(vfs, data, path) {
            Err(err) => {
                warn!("Can not check {}: {}", path, err);
                Some(key.path)
            }
            Ok(false) => Some(key.path),
            Ok(true) => None,
        }
    }

    fn check_file(vfs: &VFS, expected_content: Bytes, path: &RepoPath) -> Result<bool> {
        let actual_content = vfs.read(path)?;
        Ok(actual_content.eq(&expected_content))
    }

    pub fn removed_files(&self) -> impl Iterator<Item = &RepoPathBuf> {
        self.remove.iter()
    }

    pub fn updated_content_files(&self) -> impl Iterator<Item = &RepoPathBuf> {
        self.update_content.keys()
    }

    pub fn updated_meta_files(&self) -> impl Iterator<Item = &RepoPathBuf> {
        self.update_meta.iter().map(|u| &u.path)
    }

    pub fn all_files(&self) -> impl Iterator<Item = &RepoPathBuf> {
        self.update_content
            .keys()
            .chain(self.remove.iter())
            .chain(self.update_meta.iter().map(|u| &u.path))
    }

    /// Returns (updated, removed)
    pub fn stats(&self) -> (usize, usize) {
        (
            self.update_meta.len() + self.update_content.len(),
            self.remove.len(),
        )
    }

    pub fn vfs(&self) -> &VFS {
        &self.checkout.vfs
    }

    #[cfg(test)]
    pub fn empty(vfs: VFS) -> Self {
        Self {
            remove: vec![],
            update_content: HashMap::new(),
            skipped_updates: 0,
            update_meta: vec![],
            progress: None,
            checkout: Checkout::default_config(vfs),
        }
    }
}

impl CheckoutStats {
    fn is_fatal(&self) -> bool {
        !self.write_failed.is_empty()
            || !self.fetch_failed.is_empty()
            || !self.other_failed.is_empty()
            || !self.set_exec_failed.is_empty()
    }
}

fn display_path_prefixed_error(error: &Error) -> String {
    let mut message = String::new();

    for cause in error.chain() {
        if !message.is_empty() {
            message.push_str(": ");
        }

        match cause
            .downcast_ref::<std::io::Error>()
            .and_then(|err| util::path_error_details(err).map(|details| details.original_io_error))
        {
            Some(original) => message.push_str(&original.to_string()),
            None => message.push_str(&cause.to_string()),
        }
    }

    message
}

impl fmt::Display for CheckoutStats {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let mut printed_something = false;

        if !self.write_failed.is_empty() {
            printed_something = true;

            write!(
                f,
                "error writing files:\n {}",
                truncated_error_list(
                    self.write_failed
                        .iter()
                        .map(|(path, err)| format!("{path}: {}", display_path_prefixed_error(err))),
                    5
                )
                .join("\n "),
            )?;
        }

        if !self.set_exec_failed.is_empty() {
            if printed_something {
                write!(f, "\n")?;
            }
            printed_something = true;

            write!(
                f,
                "error setting execute bit:\n {}",
                truncated_error_list(
                    self.set_exec_failed
                        .iter()
                        .map(|(path, err)| format!("{path}: {}", display_path_prefixed_error(err))),
                    5
                )
                .join("\n "),
            )?;
        }

        if !self.remove_failed.is_empty() {
            if printed_something {
                write!(f, "\n")?;
            }
            printed_something = true;

            write!(
                f,
                "error removing files:\n {}",
                truncated_error_list(
                    self.remove_failed
                        .iter()
                        .map(|(path, err)| format!("{path}: {}", display_path_prefixed_error(err))),
                    5
                )
                .join("\n "),
            )?;
        }

        if !self.fetch_failed.is_empty() {
            if printed_something {
                write!(f, "\n")?;
            }
            printed_something = true;

            write!(
                f,
                "error fetching files:\n {}",
                truncated_error_list(
                    self.fetch_failed
                        .iter()
                        .filter_map(|(_path, err)| {
                            err.chain()
                                .filter_map(|err| err.downcast_ref::<KeyedError>())
                                .next()
                        })
                        .map(|KeyedError(key, err)| format!("{key}: {err}")),
                    5
                )
                .join("\n "),
            )?;
        }

        if !self.other_failed.is_empty() {
            if printed_something {
                write!(f, "\n")?;
            }

            write!(
                f,
                "checkout errors:\n {}",
                truncated_error_list(self.other_failed.iter().map(|err| format!("{err:#}")), 5)
                    .join("\n "),
            )?;
        }

        Ok(())
    }
}

impl std::error::Error for CheckoutStats {}

impl CheckoutProgress {
    pub fn new(path: &Path, vfs: VFS) -> Result<Self> {
        Ok(CheckoutProgress {
            file: util::file::create(path)?,
            vfs,
            state: HashMap::new(),
        })
    }

    /// Loads the serialized checkout progress from disk. The format is one row per file written,
    /// consisting of space separated hg file hash, mtime in milliseconds, file length, and file
    /// path and a trailing \0 character.
    ///
    ///   <40_char_hg_hash> <mtime_in_millis> <written_file_length> <file_path>\0
    pub fn load(path: &Path, vfs: VFS) -> Result<Self> {
        let mut state: HashMap<RepoPathBuf, (HgId, u128, u64)> = HashMap::new();

        let file = util::file::open(path, "r")?;
        let mut reader = BufReader::new(file);
        let mut buffer = vec![];

        let deserialize_buffer = |buffer: &mut Vec<u8>| -> Result<_> {
            let mut split = buffer.splitn(4, |c| *c == b' ');
            let hgid = HgId::from_hex(
                split
                    .next()
                    .ok_or_else(|| anyhow!("invalid checkout update hgid format"))?,
            )?;

            let time = std::str::from_utf8(
                split
                    .next()
                    .ok_or_else(|| anyhow!("invalid checkout update time format"))?,
            )?
            .parse::<u128>()?;

            let size = std::str::from_utf8(
                split
                    .next()
                    .ok_or_else(|| anyhow!("invalid checkout update size format"))?,
            )?
            .parse::<u64>()?;

            let path = split
                .next()
                .ok_or_else(|| anyhow!("invalid checkout update path format"))?;
            let path = &path[..path.len() - 1];
            let path = RepoPathBuf::from_string(std::str::from_utf8(path)?.to_string())?;

            Ok((path, (hgid, time, size)))
        };

        loop {
            reader.read_until(0, &mut buffer)?;
            if buffer.is_empty() {
                break;
            }
            let (path, (hgid, time, size)) = match deserialize_buffer(&mut buffer) {
                Ok(entry) => entry,
                Err(_) => {
                    buffer.clear();
                    continue;
                }
            };

            state.insert(path, (hgid, time, size));
            buffer.clear();
        }

        Ok(CheckoutProgress {
            file: util::file::open(path, "ca")?,
            vfs,
            state,
        })
    }

    // PERF: vfs.metadata should not require mut self.
    fn record_writes(&mut self, paths: &[(HgId, RepoPathBuf)]) {
        for (hgid, path) in paths {
            // Don't report write failures, just let the checkout continue.
            let _ = (|| -> Result<()> {
                let stat = self.vfs.metadata(path)?;
                let time = stat
                    .mtime()
                    .duration_since(SystemTime::UNIX_EPOCH)?
                    .as_millis();

                self.file
                    .write_all(
                        format!("{} {} {} {}\0", hgid.to_hex(), time, stat.len(), path).as_bytes(),
                    )
                    .map_err(|e| e.into())
            })();
        }
    }

    // Set values in `actions` to `None` if `self.state` indicates the file has already been checked out.
    fn filter_already_written(
        &self,
        actions: &mut HashMap<RepoPathBuf, Option<UpdateContentAction>>,
    ) -> usize {
        let mut skipped_count = 0;

        // TODO: This should be done in parallel. Maybe with the new vfs async batch APIs?
        let bar = ProgressBar::new_adhoc("filtering existing", self.state.len() as u64, "files");
        for (path, (hgid, time, size)) in self.state.iter() {
            bar.increase_position(1);
            bar.set_message(path.to_string());

            let action = match actions.get_mut(path) {
                Some(action) => action,
                None => continue,
            };

            if action
                .as_ref()
                .is_none_or(|action| *hgid != action.content_hgid)
            {
                // hgid doesn't match - leave it alone so we check it out again
                continue;
            }

            if let Ok(stat) = self.vfs.metadata(path) {
                let time_matches = stat
                    .mtime()
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .map(|d| d.as_millis() == *time)
                    .unwrap_or(false);
                if time_matches && &stat.len() == size {
                    // Everything matches - clear out action indicating we don't need to check out the file.
                    *action = None;
                    skipped_count += 1;
                }
            }
        }

        skipped_count
    }
}

fn type_to_flag(ft: &FileType) -> UpdateFlag {
    match ft {
        FileType::Regular => UpdateFlag::Regular,
        FileType::Executable => UpdateFlag::Executable,
        FileType::Symlink => UpdateFlag::Symlink,
        FileType::GitSubmodule => {
            panic!("bug: GitSubmodule should be filtered out earlier by ActionMap")
        }
    }
}

impl UpdateContentAction {
    pub fn new(up: UpdateAction) -> Self {
        Self {
            content_hgid: up.to.hgid,
            file_type: up.to.file_type,
            from_file_type: up.from.map(|from| from.file_type),
        }
    }
}

impl AsRef<RepoPath> for UpdateMetaAction {
    fn as_ref(&self) -> &RepoPath {
        &self.path
    }
}

impl fmt::Display for CheckoutPlan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for r in &self.remove {
            writeln!(f, "rm {r}")?;
        }
        for (p, u) in &self.update_content {
            match u {
                None => writeln!(f, "skipped {p}")?,
                Some(u) => {
                    let ft = match u.file_type {
                        FileType::Executable => "(x)",
                        FileType::Symlink => "(s)",
                        FileType::Regular => "",
                        FileType::GitSubmodule => continue,
                    };
                    writeln!(f, "up {}=>{}{}", p, u.content_hgid, ft)?;
                }
            }
        }
        for u in &self.update_meta {
            let ch = if u.set_x_flag { "+x" } else { "-x" };
            writeln!(f, "{} {}", ch, u.path)?;
        }
        Ok(())
    }
}

pub fn file_state(vfs: &VFS, path: &RepoPath) -> Result<FileStateV2> {
    let meta = vfs.metadata(path)?;
    let mode = meta.mode();
    let mtime = meta
        .mtime()
        .duration_since(SystemTime::UNIX_EPOCH)?
        .as_secs();
    let mtime = truncate_u64("mtime", path, mtime);
    let size = meta.len();
    let size = truncate_u64("size", path, size);
    let state = StateFlags::EXIST_P1 | StateFlags::EXIST_NEXT;
    Ok(FileStateV2 {
        mode,
        size,
        mtime,
        state,
        copied: None,
    })
}

fn truncate_u64(f: &str, path: &RepoPath, v: u64) -> i32 {
    const RANGE_MASK: u64 = 0x7FFFFFFF;
    let truncated = v & RANGE_MASK;
    if truncated != v {
        warn!("{} for {} is truncated {}=>{}", f, path, v, truncated);
    }
    truncated as i32
}

#[derive(PartialEq, Deserialize)]
#[serde(rename_all = "snake_case", tag = "action", content = "maybe_bookmark")]
pub enum BookmarkAction {
    // Don't touch active bookmark.
    None,
    // Unset active bookmark if set.
    UnsetActive,
    // Update active bookmark if value is a valid bookmark, else unset active.
    SetActiveIfValid(String),
}

#[derive(PartialEq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReportMode {
    // No informational output.
    Quiet,
    // Report all file counts if any are greater than zero.
    IfChanged,
    // Always print message.
    Always,
    // Only report counts greater than zero.
    Minimal,
}

#[instrument(skip_all)]
pub fn checkout(
    ctx: &CoreContext,
    repo: &Repo,
    wc: &LockedWorkingCopy,
    target_commit: HgId,
    bookmark_action: BookmarkAction,
    update_mode: CheckoutMode,
    report_mode: ReportMode,
    flush_dirstate: bool,
) -> Result<Option<(usize, usize)>> {
    if update_mode == CheckoutMode::MergeConflicts {
        unimplemented!("Rust checkout doesn't support merging files");
    }

    if update_mode == CheckoutMode::AbortIfUncommittedChanges {
        let status = wc.status(ctx, Arc::new(AlwaysMatcher::new()), false)?;
        if status.dirty() {
            bail!("uncommitted changes");
        }
    }

    let revert_conflicts = update_mode == CheckoutMode::RevertConflicts;

    let mut state_change = WatchmanStateChange::maybe_open(wc, target_commit);

    let preupdate_hooks = hook::Hooks::from_config(repo.config(), &ctx.io, "preupdate");
    preupdate_hooks.run_hooks(
        Some(repo),
        true,
        Some(&HashMap::from([
            ("parent1".to_string(), wc.first_parent()?.to_hex()),
            ("parent2".to_string(), target_commit.to_hex()),
        ])),
    )?;

    if let Err(err) = prefetch_children(repo, &target_commit) {
        tracing::warn!(target: "checkout::prefetch", ?err, "unexpected error prefetching lazy children");
    }

    let source_commit = wc.first_parent()?;

    if ctx
        .config
        .get_or("merge", "recordupdatedistance", || true)?
    {
        match update_distance(repo, &source_commit, &target_commit) {
            Ok(update_distance) => tracing::info!(target: "update_size", update_distance),
            Err(err) => tracing::warn!(?err, "error calculating update distance"),
        }
    }

    let stats = if repo.requirements.contains("eden") || repo.requirements.contains("dotgit") {
        edenfs::edenfs_checkout(
            ctx,
            repo,
            wc,
            target_commit,
            revert_conflicts,
            flush_dirstate,
        )?;
        None
    } else {
        Some(filesystem_checkout(
            ctx,
            repo,
            wc,
            target_commit,
            revert_conflicts,
            flush_dirstate,
        )?)
    };

    let mut update_hooks = hook::Hooks::from_config(repo.config(), &ctx.io, "update");
    // No need to run this hook as it was part of `edenfs::edenfs_checkout`.
    update_hooks.ignore("python:sapling.hooks.edenfs_redirect_fixup");
    update_hooks.run_hooks(
        Some(repo),
        false,
        Some(&HashMap::from([
            ("parent1".to_string(), target_commit.to_hex()),
            ("parent2".to_string(), "".to_string()),
            // This is number of unresolved files. We don't support leaving unresolved
            // files in Rust yet, so hard code to "0" for now.
            ("error".to_string(), "0".to_string()),
        ])),
    )?;

    let current_bookmark = wc.active_bookmark()?;
    let new_bookmark = match bookmark_action {
        BookmarkAction::None => current_bookmark.clone(),
        BookmarkAction::UnsetActive => None,
        BookmarkAction::SetActiveIfValid(bm) => {
            if repo.local_bookmarks()?.contains_key(&bm) {
                Some(bm)
            } else {
                None
            }
        }
    };

    if report_mode != ReportMode::Quiet {
        if let Some((updated, removed)) = &stats {
            let mut items = vec![
                (*updated, "updated"),
                (0, "merged"),
                (*removed, "removed"),
                (0, "unresolved"),
            ];

            if report_mode == ReportMode::Minimal {
                items.retain(|(c, _)| *c > 0);
            }

            if report_mode == ReportMode::Always || items.iter().any(|(c, _)| *c > 0) {
                ctx.logger.info(
                    items
                        .into_iter()
                        .map(|(c, n)| format!("{c} files {n}"))
                        .collect::<Vec<_>>()
                        .join(", "),
                );
            }
        } else if report_mode == ReportMode::Always {
            ctx.logger.info("update complete");
        }
    }

    if new_bookmark != current_bookmark {
        if report_mode != ReportMode::Quiet {
            match (&current_bookmark, &new_bookmark) {
                // TODO: color bookmark name
                (Some(old), Some(new)) => ctx
                    .logger
                    .info(format!("(changing active bookmark from {old} to {new})")),
                (None, Some(new)) => ctx.logger.info(format!("(activating bookmark {new})")),
                (Some(old), None) => ctx.logger.info(format!("(leaving bookmark {old})")),
                (None, None) => {}
            }
        }

        wc.set_active_bookmark(new_bookmark)?;
    }

    if flush_dirstate {
        wc.journal.record_new_entry(
            &ctx.raw_args,
            "wdirparent",
            ".",
            &[source_commit],
            &[target_commit],
        )?;
    }

    state_change.mark_success();

    Ok(stats)
}

/// Prefetch lazy children of `node`. This makes it possible to "commit" offline.
/// See D30004908 for context.
fn prefetch_children(repo: &Repo, node: &HgId) -> Result<()> {
    if !repo.store_requirements.contains("lazychangelog") {
        tracing::debug!(target: "checkout::prefetch", "skip prefetch for non-lazychangelog");
        return Ok(());
    }

    let vertex = Vertex::copy_from(node.as_ref());

    let dag = repo.dag_commits()?;
    let mut dag = dag.write();

    let id = match block_on(dag.vertex_id_with_max_group(&vertex, dag::Group::MASTER))? {
        None => {
            tracing::debug!(target: "checkout::prefetch", "skip prefetch because {node} is not in master (lazy) group");
            return Ok(());
        }
        Some(id) => id,
    };

    let id_dag = dag.id_dag_snapshot()?;
    let id_children = id_dag.children(id.into())?;
    let id_children: Vec<dag::Id> = id_children.iter_desc().collect();

    // Prefetch children.
    let children = block_on(dag.vertex_name_batch(&id_children))?
        .into_iter()
        .collect::<dag::Result<Vec<_>>>()?;

    tracing::debug!(target: "checkout::prefetch", "children of {node}: {:?}", children);

    block_on(dag.flush(&[]))?;

    Ok(())
}

#[instrument(skip(repo))]
fn update_distance(repo: &Repo, source: &HgId, dest: &HgId) -> Result<u64> {
    let dag = repo.dag_commits()?;
    let dag = dag.read();

    let to_nameset = |id: &HgId| -> dag::Set {
        if id.is_null() {
            dag::Set::empty()
        } else {
            Vertex::copy_from(id.as_ref()).into()
        }
    };

    let source = to_nameset(source);
    let dest = to_nameset(dest);

    block_on(async {
        Ok(dag
            .only(source.clone(), dest.clone())
            .await?
            .count()
            .await?
            + dag.only(dest, source).await?.count().await?)
    })
}

fn file_type(vfs: &VFS, path: &RepoPath) -> FileType {
    match vfs.metadata(path) {
        Err(err) => {
            tracing::warn!(?err, %path, "error statting modified file");
            FileType::Regular
        }
        Ok(md) => {
            let md: workingcopy::metadata::Metadata = md.into();
            if md.is_symlink(vfs) {
                FileType::Symlink
            } else if md.is_executable(vfs) {
                FileType::Executable
            } else {
                FileType::Regular
            }
        }
    }
}

pub fn filesystem_checkout(
    ctx: &CoreContext,
    repo: &Repo,
    wc: &LockedWorkingCopy,
    target_commit: HgId,
    revert_conflicts: bool,
    flush_dirstate: bool,
) -> Result<(usize, usize)> {
    let current_commit = wc.first_parent()?;

    if !revert_conflicts && target_commit == current_commit {
        return Ok((0, 0));
    }

    let tree_resolver = repo.tree_resolver()?;
    let mut current_mf = tree_resolver.get(&current_commit)?;
    let target_mf = tree_resolver.get(&target_commit)?;

    let (sparse_matcher, sparse_change) = create_sparse_matchers(
        repo,
        wc.vfs(),
        &current_mf,
        &target_mf,
        current_commit.is_null(),
    )?;

    let status = wc.status(ctx, sparse_matcher.clone(), false)?;
    let ts = wc.treestate();

    // Overlay working copy changes so they are "undone" by the diff w/ target manifest.
    overlay_working_changes(
        &ctx.config,
        wc.vfs(),
        &mut current_mf,
        &status,
        revert_conflicts,
    )?;

    if revert_conflicts {
        // --clean clears out any merge state
        wc.clear_merge_state()?;

        // Downgrade added files into untracked files. We keep them around for "--clean"
        // to avoid accidental data loss.
        let mut ts = ts.lock();
        for add in status.added() {
            ts.insert(
                add,
                &FileStateV2 {
                    state: StateFlags::NEED_CHECK,
                    mode: 0,
                    size: 0,
                    mtime: 0,
                    copied: None,
                },
            )?;
        }
    }

    let progress_path: Option<PathBuf> = if repo.config().get_or_default("checkout", "resumable")? {
        Some(wc.dot_hg_path().join("updateprogress"))
    } else {
        None
    };

    // 1. Create the plan
    let plan = create_plan(
        wc.vfs(),
        repo.config(),
        &current_mf,
        &target_mf,
        sparse_matcher,
        sparse_change,
        progress_path.clone(),
    )?;

    if !revert_conflicts {
        // 2. Check if status is dirty
        check_conflicts(repo, wc, &plan, &target_mf, &status)?;
    }

    // 3. Signal that an update is being performed

    let updatestate_path = wc.dot_hg_path().join("updatestate");

    util::file::atomic_write(&updatestate_path, |f| {
        write!(f, "{}", target_commit.to_hex())
    })?;

    // 4. Execute the plan
    let apply_result = plan.apply_store(repo.file_store()?.as_ref())?;

    for (path, err) in apply_result.remove_failed {
        ctx.logger
            .warn(format!("update failed to remove {path}: {err:#}!\n"));
    }

    // 5. Update the treestate parents, dirstate
    wc.set_parents(vec![target_commit], None)?;
    record_updates(&plan, wc.vfs(), &mut ts.lock(), &status, revert_conflicts)?;
    if flush_dirstate {
        dirstate::flush(wc.vfs().root(), &mut ts.lock(), repo.locker(), None, None)?;
    }

    util::file::unlink_if_exists(&updatestate_path)?;
    if let Some(progress_path) = progress_path {
        util::file::unlink_if_exists(progress_path)?;
    }

    Ok(plan.stats())
}

// Apply outstanding working copy changes to the current manifest. This causes the working
// copy changes to be included in the diff between the working copy manifest and the
// checkout target manifest. This allows the diff to naturally revert pending changes for
// "sl go --clean".
fn overlay_working_changes(
    config: &dyn Config,
    vfs: &VFS,
    mf: &mut TreeManifest,
    status: &Status,
    // Corresponds to "--clean", meaning we want to "clean" pending changes as we check out.
    clean: bool,
) -> Result<()> {
    use FileStatus::*;

    if clean {
        // Handle deletes first to avoid path conflicts inserting into manifest.
        for (p, s) in status.iter() {
            if matches!(s, Deleted | Removed) {
                mf.remove(p).map(|_| ())?;
            }
        }
    }

    for (p, s) in status.iter() {
        match s {
            Modified => {
                // If we want --clean, insert special modified node id for this file. This
                // forces the diff to say that the file differs and must be overwritten.
                // It might be slightly more correct to compute the real node for the
                // pending change, but doesn't seem necessary.
                if clean {
                    mf.insert(
                        p.to_owned(),
                        FileMetadata::new(MF_MODIFIED_NODE_ID, file_type(vfs, p)),
                    )?;
                }
            }
            Added => {
                // Insert pending adds into manifest. This allows path conflicts to be
                // detected (e.g. you add file "foo", other side adds file "foo/bar").

                // Ignore "path already a directory" insertion errors. They happen when
                // you've removed file "foo" and added file "foo/bar". The update will
                // conflict on the removed file, so it isn't important to have a path
                // conflict for the added file as well.
                let _ = mf.insert(
                    p.to_owned(),
                    FileMetadata {
                        hgid: MF_ADDED_NODE_ID,
                        file_type: file_type(vfs, p),
                        ignore_unless_conflict: true,
                    },
                );
            }
            Unknown => {
                // If we want to catch path conflicts (unknown files), add unknown files
                // into the manifest so the diff operation can notice they have a path
                // conflict with the other side.
                if config.get_or("experimental", "checkout.rust-path-conflicts", || true)? {
                    let _ = mf.insert(
                        p.to_owned(),
                        FileMetadata {
                            hgid: MF_UNTRACKED_NODE_ID,
                            file_type: file_type(vfs, p),
                            ignore_unless_conflict: true,
                        },
                    );
                }
            }

            // Handled above.
            Removed | Deleted => {}

            // We could support path conflicts for ignored files, but we would have to
            // generate status including ignored files (which can be expensive).
            Ignored => {}

            // Nothing to do (and shouldn't happen since we don't request clean files).
            Clean => {}
        }
    }

    Ok(())
}

#[derive(Debug)]
pub struct CheckoutConflictsError {
    pub conflicts: Vec<RepoPathBuf>,
}

impl std::fmt::Display for CheckoutConflictsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{:?} conflicting file changes:\n {}\n(commit, shelve, goto --clean to discard all your changes, or goto --merge to merge them)",
            self.conflicts.len(),
            truncated_error_list(&self.conflicts, 5).join("\n "),
        )
    }
}

impl std::error::Error for CheckoutConflictsError {}

pub(crate) fn check_conflicts(
    repo: &Repo,
    wc: &LockedWorkingCopy,
    plan: &CheckoutPlan,
    target_mf: &TreeManifest,
    status: &Status,
) -> Result<()> {
    let mut conflicts = plan.check_unknown_files(
        target_mf,
        repo.file_store()?.as_ref(),
        &mut wc.treestate().lock(),
        status,
    )?;

    conflicts.extend(
        plan.check_conflicts(status)
            .into_iter()
            .map(|c| c.to_owned()),
    );

    conflicts.sort();

    if conflicts.is_empty() {
        Ok(())
    } else {
        Err(CheckoutConflictsError { conflicts }.into())
    }
}

pub(crate) fn truncated_error_list(
    errors: impl IntoIterator<Item = impl Display>,
    limit: usize,
) -> Vec<String> {
    let mut output = Vec::with_capacity(limit);

    let mut dropped = 0;
    for error in errors {
        if output.len() < limit {
            output.push(format!("{error}"));
        } else {
            dropped += 1;
        }
    }
    if dropped > 0 {
        output.push(format!("...and {dropped} more"));
    }
    output
}

#[instrument(skip_all)]
fn create_sparse_matchers(
    repo: &Repo,
    vfs: &VFS,
    current_mf: &TreeManifest,
    target_mf: &TreeManifest,
    is_clone: bool,
) -> Result<(DynMatcher, Option<(DynMatcher, DynMatcher)>)> {
    let dot_path = repo.dot_hg_path().to_owned();
    if util::file::exists(dot_path.join("sparse"))?.is_none() {
        return Ok((Arc::new(AlwaysMatcher::new()), None));
    }

    let overrides = sparse::config_overrides(repo.config());

    let (target_sparse, target_hash) = sparse::repo_matcher_with_overrides(
        vfs,
        &dot_path,
        target_mf,
        repo.file_store()?,
        &overrides,
    )?
    .unwrap_or_else(|| {
        let matcher: Arc<dyn Matcher + Sync + Send> = Arc::new(AlwaysMatcher::new());
        (matcher, 0)
    });

    // Optimization when checking out from "null" commit.
    if is_clone {
        return Ok((target_sparse, None));
    }

    let (current_sparse, current_hash) = sparse::repo_matcher_with_overrides(
        vfs,
        &dot_path,
        current_mf,
        repo.file_store()?,
        &overrides,
    )?
    .unwrap_or_else(|| {
        let matcher: Arc<dyn Matcher + Sync + Send> = Arc::new(AlwaysMatcher::new());
        (matcher, 0)
    });

    let sparse_matcher: DynMatcher = Arc::new(UnionMatcher::new(vec![
        current_sparse.clone(),
        target_sparse.clone(),
    ]));
    let sparse_change = if current_hash != target_hash {
        Some((current_sparse, target_sparse))
    } else {
        None
    };

    Ok((sparse_matcher, sparse_change))
}

#[instrument(skip_all)]
fn create_plan(
    vfs: &VFS,
    config: &dyn Config,
    current_mf: &TreeManifest,
    target_mf: &TreeManifest,
    matcher: DynMatcher,
    sparse_change: Option<(DynMatcher, DynMatcher)>,
    progress_path: Option<PathBuf>,
) -> Result<CheckoutPlan> {
    let diff = current_mf.diff(target_mf, matcher)?;
    let mut actions = ActionMap::from_diff(diff.into_iter())?;

    if let Some((old_sparse, new_sparse)) = sparse_change {
        actions =
            actions.with_sparse_profile_change(old_sparse, new_sparse, current_mf, target_mf)?;
    }
    let checkout = Checkout::from_config(vfs.clone(), &config)?;
    let mut plan = checkout.plan_action_map(actions);

    if let Some(progress_path) = progress_path {
        plan.add_progress(&progress_path)?;
    }

    Ok(plan)
}

fn record_updates(
    plan: &CheckoutPlan,
    vfs: &VFS,
    treestate: &mut TreeState,
    status: &Status,
    clean: bool,
) -> Result<()> {
    let bar = ProgressBar::new_adhoc("recording", plan.all_files().count() as u64, "files");

    for removed in plan.removed_files() {
        treestate.remove(removed)?;
        bar.increase_position(1);
    }

    let mut max_mtime = None;

    for updated in plan
        .updated_content_files()
        .chain(plan.updated_meta_files())
    {
        let fstate = file_state(vfs, updated)?;
        if fstate.mtime > max_mtime.unwrap_or(0) {
            max_mtime = Some(fstate.mtime);
        }
        treestate.insert(updated, &fstate)?;
        bar.increase_position(1);
    }

    if clean {
        for (p, s) in status.iter() {
            if matches!(s, FileStatus::Deleted | FileStatus::Removed) {
                // If a locally removed file wasn't updated via "sl go -C", that means it
                // was also deleted in the destination. Nothing else will remove it from
                // the treestate, so we do so here.
                if !plan.update_content.contains_key(p) {
                    treestate.remove(p)?;
                }
            }
        }
    }

    if let Some(max_mtime) = max_mtime {
        treestate.invalidate_mtime(max_mtime)?;
    }

    Ok(())
}

#[cfg(test)]
// todo - consider moving some of this code to vfs / separate test create
// todo parallel execution for the test
mod test {
    use std::collections::HashMap;
    use std::path::Path;

    use anyhow::Context;
    #[cfg(unix)]
    use anyhow::ensure;
    use blob::Blob;
    use fs::create_dir;
    use manifest_tree::testutil::TestStore;
    use manifest_tree::testutil::make_tree_manifest_from_meta;
    use pathmatcher::AlwaysMatcher;
    use quickcheck::Arbitrary;
    use quickcheck::Gen;
    use storemodel::KeyStore;
    use tempfile::TempDir;
    use types::testutil::generate_repo_paths;
    #[cfg(unix)]
    use util::fs_err as fs;
    use walkdir::DirEntry;
    use walkdir::WalkDir;

    use super::*;

    #[test]
    fn test_basic_checkout() -> Result<()> {
        // Pattern - lowercase_path_[hgid!=1]_[flags!=normal]
        let a = (rp("A"), FileMetadata::regular(hgid(1)));
        let a_2 = (rp("A"), FileMetadata::regular(hgid(2)));
        let a_e = (rp("A"), FileMetadata::executable(hgid(1)));
        let a_s = (rp("A"), FileMetadata::symlink(hgid(1)));
        let b = (rp("B"), FileMetadata::regular(hgid(1)));
        let ab = (rp("A/B"), FileMetadata::regular(hgid(1)));
        let cd = (rp("C/D"), FileMetadata::regular(hgid(1)));

        // update file
        assert_checkout(std::slice::from_ref(&a), std::slice::from_ref(&a_2))?;
        // mv file
        assert_checkout(std::slice::from_ref(&a), std::slice::from_ref(&b))?;
        // add / rm file
        assert_checkout_symmetrical(std::slice::from_ref(&a), &[a.clone(), b.clone()])?;
        // regular<->exec
        assert_checkout_symmetrical(std::slice::from_ref(&a), std::slice::from_ref(&a_e))?;
        // regular<->symlink
        assert_checkout_symmetrical(std::slice::from_ref(&a), std::slice::from_ref(&a_s))?;
        // dir <-> file with the same name
        assert_checkout_symmetrical(std::slice::from_ref(&ab), std::slice::from_ref(&a))?;
        // create / rm dir
        assert_checkout_symmetrical(std::slice::from_ref(&ab), std::slice::from_ref(&b))?;
        // mv file between dirs
        assert_checkout(std::slice::from_ref(&ab), std::slice::from_ref(&cd))?;

        Ok(())
    }

    #[test]
    fn test_checkout_generated() -> Result<()> {
        let trees = generate_trees(6, 50);
        for a in trees.iter() {
            for b in trees.iter() {
                if a == b {
                    continue;
                }
                assert_checkout(a, b)?;
            }
        }
        Ok(())
    }

    #[test]
    fn test_progress_parsing() -> Result<()> {
        let tempdir = tempfile::tempdir()?;
        let working_path = tempdir.path().to_path_buf().join("workingdir");
        create_dir(working_path.as_path()).unwrap();
        let vfs = VFS::new_destructive(working_path)?;
        let path = tempdir.path().to_path_buf().join("updateprogress");
        let mut progress = CheckoutProgress::new(&path, vfs.clone())?;
        let file_path = RepoPathBuf::from_string("file".to_string())?;
        vfs.write(
            file_path.as_repo_path(),
            Blob::from_static(&[0b0, 0b01]),
            UpdateFlag::Regular,
        )?;
        let id = hgid(1);
        progress.record_writes(&[(id, file_path.clone())]);

        let progress = CheckoutProgress::load(&path, vfs)?;
        assert_eq!(progress.state.len(), 1);
        assert_eq!(progress.state.get(&file_path).unwrap().0, id);
        Ok(())
    }

    fn generate_trees(tree_size: usize, count: usize) -> Vec<Vec<(RepoPathBuf, FileMetadata)>> {
        let mut result = vec![];
        let mut r#gen = Gen::new(5);
        let paths = generate_repo_paths(tree_size * count, &mut r#gen);

        for i in 0..count {
            let mut tree = vec![];
            for idx in 0..tree_size {
                let meta = FileMetadata::arbitrary(&mut r#gen);
                let path = paths.get(i * tree_size / 2 + idx).unwrap().clone();
                tree.push((path, meta));
            }
            result.push(tree)
        }
        result
    }

    fn rp(p: &str) -> RepoPathBuf {
        RepoPathBuf::from_string(p.to_string()).unwrap()
    }

    fn hgid(p: u8) -> HgId {
        let mut r = HgId::default().into_byte_array();
        r[0] = p;
        HgId::from_byte_array(r)
    }

    fn assert_checkout_symmetrical(
        a: &[(RepoPathBuf, FileMetadata)],
        b: &[(RepoPathBuf, FileMetadata)],
    ) -> Result<()> {
        assert_checkout(a, b)?;
        assert_checkout(b, a)
    }

    fn assert_checkout(
        from: &[(RepoPathBuf, FileMetadata)],
        to: &[(RepoPathBuf, FileMetadata)],
    ) -> Result<()> {
        let tempdir = tempfile::tempdir()?;
        if let Err(e) = assert_checkout_impl(from, to, &tempdir) {
            eprintln!("===");
            eprintln!("Failed transitioning from tree");
            print_tree(from);
            eprintln!("To tree");
            print_tree(to);
            eprintln!("===");
            eprintln!(
                "Working directory: {} (not deleted)",
                tempdir.keep().display()
            );
            return Err(e);
        }
        Ok(())
    }

    fn assert_checkout_impl(
        from: &[(RepoPathBuf, FileMetadata)],
        to: &[(RepoPathBuf, FileMetadata)],
        tempdir: &TempDir,
    ) -> Result<()> {
        let working_path = tempdir.path().to_path_buf().join("workingdir");
        create_dir(working_path.as_path()).unwrap();
        let vfs = VFS::new(working_path.clone())?;
        roll_out_fs(&vfs, from)?;

        let store = Arc::new(TestStore::new());
        let matcher = AlwaysMatcher::new();
        let left_tree = make_tree_manifest_from_meta(store.clone(), from.iter().cloned());
        let right_tree = make_tree_manifest_from_meta(store, to.iter().cloned());
        let diff = left_tree.diff(&right_tree, matcher).unwrap();
        let vfs = VFS::new_destructive(working_path.clone())?;
        let checkout = Checkout::default_config(vfs);
        let plan = checkout.plan_action_map(
            ActionMap::from_diff(diff.into_iter()).context("Plan construction failed")?,
        );

        // Use clean vfs for test
        plan.apply_store(&DummyFileContentStore)
            .context("Plan execution failed")?;

        assert_fs(&working_path, to)
    }

    fn print_tree(t: &[(RepoPathBuf, FileMetadata)]) {
        for (path, meta) in t {
            eprintln!("{path} [{meta:?}]");
        }
    }

    fn roll_out_fs(vfs: &VFS, files: &[(RepoPathBuf, FileMetadata)]) -> Result<()> {
        for (path, meta) in files {
            let flag = type_to_flag(&meta.file_type);
            let data = hgid_file(&meta.hgid);
            vfs.write(path.as_repo_path(), data.into(), flag)?;
        }
        Ok(())
    }

    fn assert_fs(root: &Path, expected: &[(RepoPathBuf, FileMetadata)]) -> Result<()> {
        let mut expected: HashMap<_, _> = expected.iter().cloned().collect();
        for dir in WalkDir::new(root).into_iter() {
            let dir = dir?;
            if dir.file_type().is_dir() {
                assert_not_empty_dir(&dir)?;
                continue;
            }
            let rel_path = dir.path().strip_prefix(root)?;
            let rel_path = into_repo_path(rel_path.to_string_lossy().into_owned());
            let rel_path = RepoPathBuf::from_string(rel_path)?;
            let expected_meta = if let Some(m) = expected.remove(&rel_path) {
                m
            } else {
                bail!("Checkout created unexpected file {rel_path}");
            };
            assert_metadata(&expected_meta, &dir)?;
        }
        if !expected.is_empty() {
            bail!(
                "Some files are not present after checkout: {:?}",
                expected.keys().collect::<Vec<_>>()
            );
        }
        Ok(())
    }

    #[cfg(not(windows))]
    fn into_repo_path(path: String) -> String {
        path
    }

    #[cfg(windows)]
    fn into_repo_path(path: String) -> String {
        path.replace("\\", "/")
    }

    fn assert_not_empty_dir(dir: &DirEntry) -> Result<()> {
        let mut rd = fs::read_dir(dir.path())?;
        if rd.next().is_none() {
            bail!("Unexpected empty dir: {}", dir.path().display())
        }
        Ok(())
    }

    fn assert_metadata(expected: &FileMetadata, actual: &DirEntry) -> Result<()> {
        match expected.file_type {
            FileType::Regular => assert_regular(actual),
            FileType::Executable => assert_exec(actual),
            FileType::Symlink => assert_symlink(actual),
            FileType::GitSubmodule => Ok(()),
        }
    }

    // When compiling on unknown platform will get function not defined compile error and will need to address it

    #[cfg(unix)] // This is where PermissionsExt is defined
    fn assert_regular(actual: &DirEntry) -> Result<()> {
        use walkdir::os::unix::PermissionsExt;
        let meta = actual.metadata()?;
        ensure!(
            meta.permissions().mode() & 0o111 == 0,
            "Expected {} to be a regular file, actual mode {:#o}",
            actual.path().display(),
            meta.permissions().mode()
        );
        Ok(())
    }

    #[cfg(unix)]
    fn assert_exec(actual: &DirEntry) -> Result<()> {
        use walkdir::os::unix::PermissionsExt;
        let meta = actual.metadata()?;
        ensure!(
            meta.permissions().mode() & 0o111 != 0,
            "Expected {} to be a executable file, actual mode {:#o}",
            actual.path().display(),
            meta.permissions().mode()
        );
        Ok(())
    }

    #[cfg(unix)]
    fn assert_symlink(actual: &DirEntry) -> Result<()> {
        ensure!(
            actual.path_is_symlink(),
            "Expected {} to be a symlink",
            actual.path().display()
        );
        Ok(())
    }

    #[cfg(windows)]
    fn assert_regular(_actual: &DirEntry) -> Result<()> {
        Ok(())
    }

    #[cfg(windows)]
    fn assert_exec(_actual: &DirEntry) -> Result<()> {
        Ok(())
    }

    #[cfg(windows)]
    fn assert_symlink(_actual: &DirEntry) -> Result<()> {
        Ok(())
    }

    struct DummyFileContentStore;

    #[async_trait::async_trait]
    impl KeyStore for DummyFileContentStore {
        fn get_local_content(&self, _path: &RepoPath, hgid: HgId) -> anyhow::Result<Option<Blob>> {
            Ok(Some(Blob::Bytes(hgid_file(&hgid).into())))
        }

        fn clone_key_store(&self) -> Box<dyn KeyStore> {
            Box::new(Self)
        }
    }

    #[async_trait::async_trait]
    impl FileStore for DummyFileContentStore {
        fn clone_file_store(&self) -> Box<dyn FileStore> {
            Box::new(Self)
        }
    }

    fn hgid_file(hgid: &HgId) -> Vec<u8> {
        hgid.to_string().into_bytes()
    }
}
