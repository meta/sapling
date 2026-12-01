/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Reuse of stored content by MD5 and size. A record in the repo blobstore maps the MD5 and
//! size describe gives for a revision to the content id stored for it, so a later copy of
//! that content can skip `p4 print`. Its uploader is also the one for approved unreadable
//! revisions (see `crate::unreadable`), with or without reuse.

use std::collections::HashMap;
use std::collections::HashSet;
use std::fmt;
use std::hash::DefaultHasher;
use std::hash::Hash;
use std::hash::Hasher;
use std::pin::pin;
use std::str::FromStr;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::Context;
use anyhow::Result;
use blobstore::BlobstoreBytes;
use blobstore::BlobstoreGetData;
use blobstore::KeyedBlobstore;
use bytes::Bytes;
use context::CoreContext;
use filestore::FetchKey;
use filestore::FilestoreConfigRef;
use futures::Stream;
use futures::StreamExt;
use futures::TryStreamExt;
use futures::future;
use futures::stream;
use futures_stats::TimedFutureExt;
use md5::Digest;
use md5::Md5;
use mononoke_types::ContentId;
use mononoke_types::ContentMetadataV2;
use mononoke_types::FileType;
use p4_types::Action;
use p4_types::ChangeSource;
use p4_types::Changelist;
use p4_types::ContentMismatch;
use p4_types::FileRevision;
use p4_types::Md5Digest;
use repo_blobstore::RepoBlobstoreRef;
use stats::prelude::*;
use tokio::sync::Mutex;

use crate::STATS;
use crate::in_depot;
use crate::mismatched;
use crate::mismatched::SkipMismatched;
use crate::store_printed;
use crate::unreadable;
use crate::unreadable::SkipReason;
use crate::unreadable::SkipUnreadable;
use crate::unreadable::SkippedRevision;
use crate::unreadable::Unapproved;
use crate::unreadable::UnreadableRevision;

/// Whether the import skips `p4 print` for content it has already stored.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ContentReuse {
    /// Prints every revision and keeps no records.
    #[default]
    Off,
    /// Looks records up and writes them, but prints every revision, and counts the
    /// revisions `On` would not have printed.
    Verify,
    /// Does not print a branch, move/add or integrate whose MD5 and size have a record of
    /// stored content of that size, unless the MD5 and size have collided before.
    On,
}

/// What content reuse did for one changelist.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ContentReuseReport {
    /// Revisions not printed: their content was found by MD5 and size (`ContentReuse::On`).
    pub reused_files: usize,
    pub reused_bytes: u64,
    /// Revisions printed that `ContentReuse::On` would not have printed, and whose printed
    /// content is the content their record names (`ContentReuse::Verify`).
    pub reusable_files: usize,
    pub reusable_bytes: u64,
    /// The record lookups that decide whether a revision is reused, summed over the
    /// revisions looked up at once.
    pub lookup: Duration,
}

/// How `upload_changelist_contents_reusing` treats records.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    /// Prints every revision and keeps no records, as `ContentReuse::Off`.
    Off,
    Verify,
    On,
}

/// A changelist's stored contents, keyed by depot path, and how they were stored.
#[derive(Debug, Default)]
pub(crate) struct Uploaded {
    pub(crate) contents: HashMap<String, ContentMetadataV2>,
    /// Revisions printed and stored.
    pub(crate) printed_files: usize,
    pub(crate) report: ContentReuseReport,
    /// The revisions not printed, for `reprint_collided`.
    pub(crate) reused: Vec<FileRevision>,
    /// The revisions whose archive the server cannot read, or whose prints all return the
    /// same content that is not describe's: they have no content.
    pub(crate) skipped: Vec<SkippedRevision>,
}

impl Uploaded {
    fn add(&mut self, revision: FileRevision, stored: StoredRevision) {
        let bytes = stored.metadata.total_size;
        self.report.lookup += stored.lookup;
        self.contents
            .insert(revision.depot_path.clone(), stored.metadata);
        match stored.stored {
            Stored::Printed => self.printed_files += 1,
            Stored::PrintedReusable => {
                self.printed_files += 1;
                self.report.reusable_files += 1;
                self.report.reusable_bytes += bytes;
            }
            Stored::Reused => {
                self.report.reused_files += 1;
                self.report.reused_bytes += bytes;
                self.reused.push(revision);
            }
        }
    }
}

const KEY_PREFIX: &str = "p4.content_by_md5.v1";

/// What a record is keyed by: the MD5 and size describe gives for the bytes `p4 print`
/// sends.
#[derive(Clone, Copy, Debug)]
struct Identity {
    digest: Md5Digest,
    size: u64,
}

impl Identity {
    /// `None` for a revision whose stored bytes need not be the bytes its digest covers (a
    /// symlink, stored without its trailing newline, and a type that expands keywords), and
    /// for one without a digest or size.
    fn of(revision: &FileRevision) -> Option<Self> {
        if p4_transform::file_type(&revision.file_type) == FileType::Symlink
            || expands_keywords(&revision.file_type)
        {
            return None;
        }
        Some(Self {
            digest: revision.digest?,
            size: revision.size?,
        })
    }

    fn record_key(&self) -> String {
        format!("{KEY_PREFIX}.{}.{}", self.digest, self.size)
    }

    fn collision_key(&self) -> String {
        format!("{KEY_PREFIX}.collision.{}.{}", self.digest, self.size)
    }
}

/// `ktext`, `kxtext`, or a `k` among the modifiers (`text+k`, `text+ko`).
fn expands_keywords(file_type: &str) -> bool {
    let (base, modifiers) = file_type.split_once('+').unwrap_or((file_type, ""));
    matches!(base, "ktext" | "kxtext") || modifiers.contains('k')
}

/// Copies, whose content is usually stored already. Every other action prints.
fn may_reuse(action: Action) -> bool {
    matches!(action, Action::Branch | Action::MoveAdd | Action::Integrate)
}

/// A record's value: the content id stored for its MD5 and size, or whatever else is there.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Record {
    Content(ContentId),
    Unparsable(String),
}

impl Record {
    fn parse(data: BlobstoreGetData) -> Self {
        let bytes = data.into_raw_bytes();
        match std::str::from_utf8(&bytes).map(ContentId::from_str) {
            Ok(Ok(id)) => Record::Content(id),
            _ => Record::Unparsable(String::from_utf8_lossy(&bytes).into_owned()),
        }
    }
}

impl fmt::Display for Record {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Record::Content(id) => write!(f, "{id}"),
            Record::Unparsable(text) => write!(f, "unparsable record {text:?}"),
        }
    }
}

/// The stored content `identity`'s record names, unless a collision marker exists, or the
/// record is missing or unparsable, or names content that is not stored or is of another
/// size.
async fn look_up(
    ctx: &CoreContext,
    repo: &impl RepoBlobstoreRef,
    identity: Identity,
) -> Result<Option<ContentMetadataV2>> {
    let blobstore = repo.repo_blobstore();
    let (record, marker) = future::try_join(
        blobstore.get(ctx, &identity.record_key()),
        blobstore.get(ctx, &identity.collision_key()),
    )
    .await?;
    match (record.map(Record::parse), marker) {
        (Some(Record::Content(id)), None) => {
            Ok(
                filestore::get_metadata(blobstore, ctx, &FetchKey::Canonical(id))
                    .await?
                    .filter(|metadata| metadata.total_size == identity.size),
            )
        }
        _ => Ok(None),
    }
}

/// How a revision's content was stored.
#[derive(Debug, PartialEq, Eq)]
enum Stored {
    Printed,
    /// Printed, but `ContentReuse::On` would have reused the same content.
    PrintedReusable,
    Reused,
}

struct StoredRevision {
    metadata: ContentMetadataV2,
    stored: Stored,
    lookup: Duration,
}

/// How `upload_changelist_contents_reusing` stores a changelist's contents.
pub(crate) struct Upload<'a> {
    pub(crate) concurrency: usize,
    pub(crate) progress: &'a AtomicU64,
    pub(crate) mode: Mode,
    /// Revisions that have no content if the server cannot read their archive.
    pub(crate) approved_unreadable: &'a HashSet<UnreadableRevision>,
    /// Whether any other revision has no content if the server still cannot read its archive
    /// after retries.
    pub(crate) skip_unreadable: Option<SkipUnreadable>,
    /// Whether a revision has no content if every print of it returns the same content,
    /// which is not the one describe's digest is of.
    pub(crate) skip_mismatched: Option<SkipMismatched>,
}

/// What became of a revision's content.
enum Fetched {
    /// Stored, or failed: the rules for unreadable revisions decide on a failure.
    Tried(Result<StoredRevision>),
    /// Every print returned this content, which is not describe's.
    Mismatched(ContentMismatch),
    /// A print after a mismatch failed, or returned yet another content.
    Inconclusive(anyhow::Error),
}

/// Like `upload_changelist_contents`, but each revision that the mode allows to be reused is
/// looked up by MD5 and size first, and the content of each revision printed is recorded
/// under its MD5 and size if its own MD5 is describe's. Adds one to `progress` per file
/// stored, reused or skipped. A revision whose archive the server cannot read has no content
/// if it is approved, or if `skip_unreadable` is set and its retries fail too; otherwise the
/// rest are stored and the changelist fails with `UnreadableRevisions`, at once after
/// `MAX_REPORTED` of them. A revision whose print runs clean but returns other content than
/// describe's has no content if `skip_mismatched` is set, no print of it has verified, and
/// its other prints return that same content (see `reprint_mismatched`). Any other error
/// fails the changelist at once.
pub(crate) async fn upload_changelist_contents_reusing(
    ctx: &CoreContext,
    repo: &(impl RepoBlobstoreRef + FilestoreConfigRef),
    source: &impl ChangeSource,
    depot_root: &str,
    changelist: &Changelist,
    upload: Upload<'_>,
) -> Result<Uploaded> {
    let Upload {
        concurrency,
        progress,
        mode,
        approved_unreadable,
        skip_unreadable,
        skip_mismatched,
    } = upload;
    let change = changelist.number;
    let revisions = in_depot(depot_root, changelist, |revision| {
        revision.action.has_content()
    })?;
    // Owned items, as in `upload_changelist_contents`.
    let mut stored = pin!(
        stream::iter(revisions.into_iter().cloned())
            .map(|revision| async move {
                let approved = unreadable::is_approved(approved_unreadable, change, &revision);
                let verified = AtomicBool::new(false);
                let how = How {
                    mode,
                    approved,
                    verified: &verified,
                };
                let (skip, retried, stored) = if approved {
                    let stored = store_revision_noting(ctx, repo, source, &revision, how).await;
                    (Some(SkipReason::Approved), 0, stored)
                } else if let Some(policy) = skip_unreadable {
                    let (retried, stored) =
                        store_revision_retrying(ctx, repo, source, &revision, how, policy).await;
                    (Some(SkipReason::RetriesFailed), retried, stored)
                } else {
                    let stored = store_revision_noting(ctx, repo, source, &revision, how).await;
                    (None, 0, stored)
                };
                // Only a mismatch on the revision's first try, none of whose prints has
                // verified: one that follows a retry or a print that verified comes from a
                // server that has answered in two ways already.
                let consistent = retried == 0 && !verified.load(Ordering::Relaxed);
                let first = match (&stored, skip_mismatched) {
                    (Err(error), Some(policy)) if consistent => {
                        mismatched::content_mismatch(error, &revision)
                            .cloned()
                            .map(|first| (first, policy))
                    }
                    _ => None,
                };
                let fetched = match first {
                    Some((first, policy)) => {
                        let reprint = Reprint {
                            mode,
                            approved,
                            policy,
                        };
                        reprint_mismatched(ctx, repo, source, &revision, reprint, first).await
                    }
                    None => Fetched::Tried(stored),
                };
                (revision, skip, fetched)
            })
            .buffer_unordered(concurrency)
    );
    let mut uploaded = Uploaded::default();
    let mut unapproved = Unapproved::new(change);
    while let Some((revision, skip, fetched)) = stored.next().await {
        let stored = match fetched {
            Fetched::Tried(stored) => stored,
            Fetched::Mismatched(mismatch) => {
                progress.fetch_add(1, Ordering::Relaxed);
                uploaded.skipped.push(SkippedRevision {
                    depot_path: revision.depot_path,
                    revision: revision.revision,
                    reason: SkipReason::Mismatched {
                        described: mismatch.described,
                        printed: mismatch.printed,
                    },
                });
                continue;
            }
            Fetched::Inconclusive(error) => return Err(error),
        };
        let error = match stored {
            Ok(stored) => {
                progress.fetch_add(1, Ordering::Relaxed);
                uploaded.add(revision, stored);
                continue;
            }
            Err(error) if !unreadable::is_archive_unreadable(&error, &revision) => {
                return Err(error);
            }
            Err(error) => error,
        };
        // Retries are only for an archive the server says is not there.
        let skip = skip.filter(|reason| match reason {
            SkipReason::Approved => true,
            SkipReason::RetriesFailed => unreadable::is_archive_missing(&error, &revision),
            // Never `skip`, which is the reason an unreadable revision would be skipped for.
            SkipReason::Mismatched { .. } | SkipReason::Dropped => false,
        });
        match skip {
            Some(reason) => {
                progress.fetch_add(1, Ordering::Relaxed);
                uploaded.skipped.push(SkippedRevision {
                    depot_path: revision.depot_path,
                    revision: revision.revision,
                    reason,
                });
            }
            None => unapproved.add(&revision)?,
        }
    }
    unapproved.finish()?;
    Ok(uploaded)
}

/// Prints each of `reused` whose MD5 and size have a collision marker by now, or whose
/// marker cannot be read, and returns what was stored for them by depot path. A changelist
/// is looked up while earlier ones are still printing, so before one of those could find a
/// collision: this is for when every earlier changelist has been fetched.
pub(crate) async fn reprint_collided(
    ctx: &CoreContext,
    repo: &(impl RepoBlobstoreRef + FilestoreConfigRef),
    source: &impl ChangeSource,
    reused: Vec<FileRevision>,
    concurrency: usize,
) -> Result<Vec<(String, ContentMetadataV2)>> {
    stream::iter(reused)
        .map(|revision| async move {
            let marked = match Identity::of(&revision) {
                Some(identity) => repo
                    .repo_blobstore()
                    .get(ctx, &identity.collision_key())
                    .await
                    .map_or(true, |marker| marker.is_some()),
                None => true,
            };
            if !marked {
                return anyhow::Ok(None);
            }
            // Its lookup misses, with the marker there: it prints and checks its record.
            let stored = store_revision(ctx, repo, source, &revision, Mode::Verify, false).await?;
            Ok(Some((revision.depot_path, stored.metadata)))
        })
        .buffer_unordered(concurrency)
        .try_filter_map(|reprinted| async move { Ok(reprinted) })
        .try_collect()
        .await
}

/// `store_revision_noting`, tried again up to `policy.retries` times for as long as the
/// server says it has no archive of the revision. Any other failure is returned at once.
/// Returns the number of retries made with the last try's result.
async fn store_revision_retrying(
    ctx: &CoreContext,
    repo: &(impl RepoBlobstoreRef + FilestoreConfigRef),
    source: &impl ChangeSource,
    revision: &FileRevision,
    how: How<'_>,
    policy: SkipUnreadable,
) -> (u32, Result<StoredRevision>) {
    let mut delay = policy.first_retry_delay;
    let mut retried = 0;
    loop {
        match store_revision_noting(ctx, repo, source, revision, how).await {
            Err(error)
                if retried < policy.retries && unreadable::is_archive_missing(&error, revision) =>
            {
                tokio::time::sleep(delay).await;
                delay = delay.saturating_mul(2);
                retried += 1;
            }
            stored => return (retried, stored),
        }
    }
}

/// How `reprint_mismatched` prints a revision again.
struct Reprint {
    mode: Mode,
    /// As `store_revision` takes it.
    approved: bool,
    policy: SkipMismatched,
}

/// Prints `revision` again, after a print that ran clean but returned `first`, which is not
/// the content describe's digest is of: `mismatched::PRINTS` prints in all,
/// `policy.reprint_delay` apart, each read to its end and none of it kept. The revision is
/// mismatched only if every print returned `first`, length and MD5, unless its content
/// turns out to be stored already (see `reuse_mismatched`). Once a print verifies,
/// the revision is stored as usual, and fails its changelist if that fails. A print that
/// fails in any other way, an archive the server cannot read included, or that returns yet
/// another content, is inconclusive.
async fn reprint_mismatched(
    ctx: &CoreContext,
    repo: &(impl RepoBlobstoreRef + FilestoreConfigRef),
    source: &impl ChangeSource,
    revision: &FileRevision,
    reprint: Reprint,
    first: ContentMismatch,
) -> Fetched {
    let Reprint {
        mode,
        approved,
        policy,
    } = reprint;
    for _ in 1..mismatched::PRINTS {
        tokio::time::sleep(policy.reprint_delay).await;
        let Err(error) = print_to_its_end(source, revision).await else {
            return match store_revision(ctx, repo, source, revision, mode, approved).await {
                Ok(stored) => Fetched::Tried(Ok(stored)),
                Err(error) => Fetched::Inconclusive(error),
            };
        };
        match mismatched::content_mismatch(&error, revision) {
            Some(again) if *again == first => {}
            Some(_) => {
                let differs = format!(
                    "an earlier print of {}#{} returned {} bytes with MD5 {}",
                    first.depot_path, first.revision, first.printed.size, first.printed.digest,
                );
                return Fetched::Inconclusive(error.context(differs));
            }
            None => return Fetched::Inconclusive(error),
        }
    }
    Fetched::Mismatched(first)
}

/// Prints `revision` and reads all of its content, which the source checks, keeping none.
async fn print_to_its_end(source: &impl ChangeSource, revision: &FileRevision) -> Result<()> {
    source
        .print(revision)
        .await?
        .try_for_each(|_chunk| future::ok(()))
        .await
        .with_context(|| {
            format!(
                "printing {}#{} again",
                revision.depot_path, revision.revision
            )
        })
}

/// The mismatched revisions among `skipped` whose content is stored by now, under the MD5
/// and size describe gives for them, with that content: each is taken out of `skipped`. A
/// revision is looked up when it is fetched, which can be before the revision it is a copy of
/// has been stored: this is for when every earlier changelist has been fetched. Only the
/// revisions `ContentReuse::On` would not have printed with their record there: those that
/// may be reused and are not approved. A record that cannot be looked up fails the
/// changelist, which would otherwise lose the revision for not knowing.
pub(crate) async fn reuse_mismatched(
    ctx: &CoreContext,
    repo: &impl RepoBlobstoreRef,
    changelist: &Changelist,
    approved_unreadable: &HashSet<UnreadableRevision>,
    skipped: &mut Vec<SkippedRevision>,
    concurrency: usize,
) -> Result<Vec<(FileRevision, ContentMetadataV2)>> {
    let mismatched: HashSet<&str> = skipped
        .iter()
        .filter(|skipped| matches!(skipped.reason, SkipReason::Mismatched { .. }))
        .map(|skipped| skipped.depot_path.as_str())
        .collect();
    if mismatched.is_empty() {
        return Ok(Vec::new());
    }
    let reusable: Vec<(FileRevision, Identity)> = changelist
        .files
        .iter()
        .filter(|revision| {
            mismatched.contains(revision.depot_path.as_str())
                && may_reuse(revision.action)
                && !unreadable::is_approved(approved_unreadable, changelist.number, revision)
        })
        .filter_map(|revision| Some((revision.clone(), Identity::of(revision)?)))
        .collect();
    let stored: Vec<(FileRevision, ContentMetadataV2)> = stream::iter(reusable)
        .map(|(revision, identity)| async move {
            let metadata = look_up(ctx, repo, identity).await.with_context(|| {
                format!(
                    "looking up the content of {}#{} again",
                    revision.depot_path, revision.revision
                )
            })?;
            anyhow::Ok(metadata.map(|metadata| (revision, metadata)))
        })
        .buffer_unordered(concurrency)
        .try_filter_map(|stored| async move { Ok(stored) })
        .try_collect()
        .await?;
    skipped.retain(|skipped| {
        !stored
            .iter()
            .any(|(revision, _)| revision.depot_path == skipped.depot_path)
    });
    Ok(stored)
}

/// How `store_revision_noting` stores a revision.
#[derive(Clone, Copy)]
struct How<'a> {
    mode: Mode,
    /// An approved revision is never looked up, so always printed: its archive may be one
    /// the server cannot read.
    approved: bool,
    /// Set once a print of the revision has ended without an error: the source has checked
    /// its content against describe by then.
    verified: &'a AtomicBool,
}

/// `content`, setting `verified` once it has ended without an error.
fn noting_a_clean_end<'a>(
    content: impl Stream<Item = Result<Bytes>> + Send + 'a,
    verified: &'a AtomicBool,
) -> impl Stream<Item = Result<Bytes>> + Send + 'a {
    let mut failed = false;
    content
        .map(Some)
        .chain(stream::iter([None]))
        .filter_map(move |item| {
            match &item {
                Some(Err(_)) => failed = true,
                None if !failed => verified.store(true, Ordering::Relaxed),
                Some(Ok(_)) | None => {}
            }
            future::ready(item)
        })
}

/// `store_revision_noting`, for a caller that has no use for what its prints did.
async fn store_revision(
    ctx: &CoreContext,
    repo: &(impl RepoBlobstoreRef + FilestoreConfigRef),
    source: &impl ChangeSource,
    revision: &FileRevision,
    mode: Mode,
    approved: bool,
) -> Result<StoredRevision> {
    let how = How {
        mode,
        approved,
        verified: &AtomicBool::new(false),
    };
    store_revision_noting(ctx, repo, source, revision, how).await
}

async fn store_revision_noting(
    ctx: &CoreContext,
    repo: &(impl RepoBlobstoreRef + FilestoreConfigRef),
    source: &impl ChangeSource,
    revision: &FileRevision,
    how: How<'_>,
) -> Result<StoredRevision> {
    let How {
        mode,
        approved,
        verified,
    } = how;
    let name = || format!("{}#{}", revision.depot_path, revision.revision);
    let size = revision
        .size
        .with_context(|| format!("describe gave no size for {}", name()))?;
    let identity = Identity::of(revision).filter(|_| mode != Mode::Off);
    let (lookup, reusable) = match identity.filter(|_| may_reuse(revision.action) && !approved) {
        Some(identity) => {
            let (stats, found) = look_up(ctx, repo, identity).timed().await;
            // A record that cannot be looked up is a record not found: the revision prints.
            let reusable = found.unwrap_or_else(|error| {
                STATS::content_reuse_lookup_failures.add_value(1);
                tracing::warn!(
                    "P4 content record for MD5 {} and size {} could not be looked up: {error:#}",
                    identity.digest,
                    identity.size,
                );
                None
            });
            (stats.completion_time, reusable)
        }
        None => (Duration::ZERO, None),
    };
    if mode == Mode::On
        && let Some(metadata) = reusable
    {
        return Ok(StoredRevision {
            metadata,
            stored: Stored::Reused,
            lookup,
        });
    }

    // Started again by each print: `store_printed` may print more than once.
    let md5 = identity.map(|_| std::sync::Mutex::new(Md5::new()));
    let md5_of_print = md5.as_ref();
    let print = move || async move {
        let content = source.print(revision).await?;
        if let Some(md5) = md5_of_print {
            *md5.lock().expect("md5 lock poisoned") = Md5::new();
        }
        let content = content.inspect_ok(move |chunk| {
            if let Some(md5) = md5_of_print {
                md5.lock().expect("md5 lock poisoned").update(chunk);
            }
        });
        anyhow::Ok(noting_a_clean_end(content, verified))
    };
    let file_type = p4_transform::file_type(&revision.file_type);
    let metadata = store_printed(ctx, repo, file_type, size, print)
        .await
        .with_context(|| format!("storing {}", name()))?;
    let printed = md5.map(|md5| {
        let md5 = md5.into_inner().expect("md5 lock poisoned");
        Md5Digest::new(md5.finalize().into())
    });

    if let Some(identity) = identity
        && let Some(printed) = printed
    {
        if printed == identity.digest {
            check_record(ctx, repo, revision, identity, metadata.content_id, mode)
                .await
                .with_context(|| format!("recording the content of {}", name()))?;
        } else {
            // A source that checks its prints has failed the stream before this.
            STATS::content_reuse_digest_mismatches.add_value(1);
            tracing::warn!(
                "P4 content printed with MD5 {printed} where describe gave {}; it is not recorded",
                identity.digest,
            );
        }
    }
    let stored = match reusable {
        Some(reusable) if reusable.content_id == metadata.content_id => Stored::PrintedReusable,
        _ => Stored::Printed,
    };
    Ok(StoredRevision {
        metadata,
        stored,
        lookup,
    })
}

const RECORD_LOCKS: usize = 64;

/// One of these is held while a record is read and then written, so that of two contents
/// with one MD5 and size printed at once in this process, the second finds the first's
/// record. A blobstore put is not a compare-and-set, and a caching layer can read back a
/// value the store did not keep, so a read after the put would not tell.
static RECORD_LOCK: [Mutex<()>; RECORD_LOCKS] = [const { Mutex::const_new(()) }; RECORD_LOCKS];

fn record_lock(identity: Identity) -> &'static Mutex<()> {
    let mut hasher = DefaultHasher::new();
    identity.digest.hash(&mut hasher);
    identity.size.hash(&mut hasher);
    &RECORD_LOCK[hasher.finish() as usize % RECORD_LOCKS]
}

/// Records `stored` as the content for `identity` unless a record exists, and reports a
/// record that names other content as a collision. Fails, and so fails the batch, if the
/// record cannot be read or written: content without its record would let a later content
/// with the same MD5 and size be recorded unseen.
async fn check_record(
    ctx: &CoreContext,
    repo: &impl RepoBlobstoreRef,
    revision: &FileRevision,
    identity: Identity,
    stored: ContentId,
    mode: Mode,
) -> Result<()> {
    let blobstore = repo.repo_blobstore();
    let key = identity.record_key();
    let _one_at_a_time = record_lock(identity).lock().await;
    let record = blobstore
        .get(ctx, &key)
        .await
        .context("reading the record")?
        .map(Record::parse);
    match record {
        None => {
            let value = BlobstoreBytes::from_bytes(stored.to_string());
            blobstore
                .put(ctx, key, value)
                .await
                .context("writing the record")
        }
        Some(Record::Content(id)) if id == stored => Ok(()),
        Some(record) => collision(ctx, repo, revision, identity, &record, stored, mode).await,
    }
}

/// Marks `identity` so its record is never reused, then logs that the record names other
/// content than `printed`. The printed content is what the import keeps. Fails, and so
/// fails the batch, if the marker cannot be written: the retry prints the revision again.
async fn collision(
    ctx: &CoreContext,
    repo: &impl RepoBlobstoreRef,
    revision: &FileRevision,
    identity: Identity,
    record: &Record,
    printed: ContentId,
    mode: Mode,
) -> Result<()> {
    repo.repo_blobstore()
        .put(
            ctx,
            identity.collision_key(),
            BlobstoreBytes::from_bytes(printed.to_string()),
        )
        .await
        .context("marking the collision")?;
    STATS::content_reuse_collisions.add_value(1);
    // Numbers and ids only, as in the rest of the job's log; the path goes to Scuba.
    tracing::error!(
        "P4 content digest collision: MD5 {} and size {} are recorded as {record}, but printed as content {printed}; importing the printed content",
        identity.digest,
        identity.size,
    );
    let mut scuba = ctx.scuba().clone();
    scuba
        .add("depot_path", revision.depot_path.as_str())
        .add("revision", revision.revision)
        .add("p4_action", revision.action.as_p4())
        .add("content_reuse", format!("{mode:?}").to_lowercase())
        .add("digest", identity.digest.to_string())
        .add("size", identity.size)
        .add("recorded_content_id", record.to_string())
        .add("printed_content_id", printed.to_string());
    scuba.log_with_msg("P4 content digest collision", None);
    Ok(())
}
