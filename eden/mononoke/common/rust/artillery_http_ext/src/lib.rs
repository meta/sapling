/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#[cfg(fbcode_build)]
mod facebook;
#[cfg(not(fbcode_build))]
mod oss;

use fbinit::FacebookInit;
use itertools::Itertools;

pub const TRACING_TARGET: &str = "mononoke_artillery";

const LANDED_COMMIT_HASHES_KEY: &str = "commit.hashes";
const LAND_FAILURE_REASON_KEY: &str = "mononoke_land.failure_reason";
const LAND_FAILURE_EXCEPTION_KEY: &str = "mononoke_land.failure_exception";
const LAND_REJECTED_HOOKS_KEY: &str = "mononoke_land.rejected_hooks";
const LAND_OPERATION_KEY: &str = "mononoke_land.operation";
const ANNOTATION_VALUE_LIMIT: usize = 512;

#[cfg(fbcode_build)]
pub use facebook::ArtilleryTraceGuard;
#[cfg(fbcode_build)]
pub use facebook::LOG_TO_REQUEST_BLOCK;
#[cfg(fbcode_build)]
pub use facebook::PropagatedContext;
#[cfg(fbcode_build)]
pub use facebook::RequestBlockEnd;
#[cfg(fbcode_build)]
use facebook::annotate_request_block;
#[cfg(fbcode_build)]
pub use facebook::continue_trace_from_context;
#[cfg(fbcode_build)]
pub use facebook::current_originating_trace_id;
#[cfg(fbcode_build)]
pub use facebook::current_trace_id;
#[cfg(fbcode_build)]
pub use facebook::start_trace;
#[cfg(fbcode_build)]
pub use facebook::tracing_layer;
#[cfg(not(fbcode_build))]
pub use oss::ArtilleryTraceGuard;
#[cfg(not(fbcode_build))]
pub use oss::LOG_TO_REQUEST_BLOCK;
#[cfg(not(fbcode_build))]
pub use oss::PropagatedContext;
#[cfg(not(fbcode_build))]
pub use oss::RequestBlockEnd;
#[cfg(not(fbcode_build))]
use oss::annotate_request_block;
#[cfg(not(fbcode_build))]
pub use oss::continue_trace_from_context;
#[cfg(not(fbcode_build))]
pub use oss::current_originating_trace_id;
#[cfg(not(fbcode_build))]
pub use oss::current_trace_id;
#[cfg(not(fbcode_build))]
pub use oss::start_trace;
#[cfg(not(fbcode_build))]
pub use oss::tracing_layer;

pub fn landed_commit_hashes_enabled(repo_name: &str) -> bool {
    current_trace_id().is_some()
        && justknobs::eval(
            "scm/artillery:log_landed_commit_hash",
            None,
            Some(repo_name),
        )
}

pub fn annotate_landed_commits(fb: FacebookInit, commits: &[(String, String)]) {
    annotate_request_block(fb, &packed_annotations(LANDED_COMMIT_HASHES_KEY, commits));
}

pub fn annotate_packed(fb: FacebookInit, key: &str, entries: &[(String, String)]) {
    annotate_request_block(fb, &packed_annotations(key, entries));
}

/// Writes each `(id, value)` as its own annotation, `key.<id>` = `value`, in order. A value
/// longer than one annotation value is skipped and the call goes on. The budget counts each
/// written key, as formatted, plus its value: the call stops at the first entry that would
/// pass it, after pulling that one entry and no more. Writing an id again replaces only its
/// own key, so ids written by other calls stay.
pub fn annotate_keyed(
    fb: FacebookInit,
    key: &str,
    entries: impl IntoIterator<Item = (String, String)>,
    budget: usize,
) {
    annotate_request_block(fb, &keyed_annotations(key, entries, budget));
}

/// Whether a value of `len` bytes fits one annotation value.
pub fn annotation_value_fits(len: usize) -> bool {
    len <= ANNOTATION_VALUE_LIMIT
}

fn keyed_annotations(
    key: &str,
    entries: impl IntoIterator<Item = (String, String)>,
    budget: usize,
) -> Vec<(String, String)> {
    let mut used = 0;
    entries
        .into_iter()
        .filter(|(_, value)| annotation_value_fits(value.len()))
        .map(|(id, value)| (format!("{key}.{id}"), value))
        .take_while(|(key, value)| {
            used += key.len() + value.len();
            used <= budget
        })
        .collect()
}

fn packed_annotations(key: &str, entries: &[(String, String)]) -> Vec<(String, String)> {
    entries
        .iter()
        .map(|(changeset_id, hash)| format!("{changeset_id}:{hash}"))
        .fold(Vec::<String>::new(), |mut values, entry| {
            match values.last_mut() {
                Some(value) if value.len() + 1 + entry.len() <= ANNOTATION_VALUE_LIMIT => {
                    value.push(',');
                    value.push_str(&entry);
                }
                _ => values.push(entry),
            }
            values
        })
        .into_iter()
        .enumerate()
        .map(|(i, value)| match i {
            0 => (key.to_owned(), value),
            i => (format!("{key}.{i}"), value),
        })
        .collect()
}

/// Whether `annotate_land_failure` would write for this request, for callers that collect before they know.
pub fn land_failure_reason_enabled(repo_name: &str) -> bool {
    current_trace_id().is_some()
        && justknobs::eval(
            "scm/artillery:log_land_failure_reason",
            None,
            Some(repo_name),
        )
}

/// The Mononoke write a failure record belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LandOperation {
    LandStack,
    Land,
    SetBookmark,
    CreateBookmark,
    MoveBookmark,
    GitPush,
}

impl LandOperation {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LandStack => "land_stack",
            Self::Land => "land",
            Self::SetBookmark => "set_bookmark",
            Self::CreateBookmark => "create_bookmark",
            Self::MoveBookmark => "move_bookmark",
            Self::GitPush => "git_push",
        }
    }
}

/// Why a land or bookmark write failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LandFailureReason {
    CommitNotFound,
    FileNotFound,
    HookRejected,
    InternalError,
    InvalidRequest,
    InvalidRequestInputTooBig,
    InvalidRequestTooManyPaths,
    LargeRepoNotFound,
    ManifestNotDerived,
    MergeConflicts,
    NotAvailable,
    NotImplemented,
    OverloadError,
    PermissionDenied,
    PollError,
    PushrebaseConflict,
    Redacted,
    RepoNotFound,
    TreeNotFound,
    Unknown,
}

impl LandFailureReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CommitNotFound => "commit_not_found",
            Self::FileNotFound => "file_not_found",
            Self::HookRejected => "hook_rejected",
            Self::InternalError => "internal_error",
            Self::InvalidRequest => "invalid_request",
            Self::InvalidRequestInputTooBig => "invalid_request_input_too_big",
            Self::InvalidRequestTooManyPaths => "invalid_request_too_many_paths",
            Self::LargeRepoNotFound => "large_repo_not_found",
            Self::ManifestNotDerived => "manifest_not_derived",
            Self::MergeConflicts => "merge_conflicts",
            Self::NotAvailable => "not_available",
            Self::NotImplemented => "not_implemented",
            Self::OverloadError => "overload_error",
            Self::PermissionDenied => "permission_denied",
            Self::PollError => "poll_error",
            Self::PushrebaseConflict => "pushrebase_conflict",
            Self::Redacted => "redacted",
            Self::RepoNotFound => "repo_not_found",
            Self::TreeNotFound => "tree_not_found",
            Self::Unknown => "unknown",
        }
    }
}

/// A failed land or bookmark write, as its request's trace records it.
#[derive(Debug, PartialEq, Eq)]
pub struct LandFailure<'a> {
    operation: LandOperation,
    reason: LandFailureReason,
    exception: &'static str,
    rejected_hooks: Vec<&'a str>,
}

impl<'a> LandFailure<'a> {
    /// A failure that names no hooks; `exception` is the error variant's name.
    pub fn new(
        operation: LandOperation,
        reason: LandFailureReason,
        exception: &'static str,
    ) -> Self {
        Self {
            operation,
            reason,
            exception,
            rejected_hooks: Vec::new(),
        }
    }

    /// A write the named hooks rejected.
    pub fn hook_rejected(
        operation: LandOperation,
        exception: &'static str,
        hooks: impl IntoIterator<Item = &'a str>,
    ) -> Self {
        Self {
            operation,
            reason: LandFailureReason::HookRejected,
            exception,
            rejected_hooks: hooks.into_iter().collect(),
        }
    }

    /// A refused push: its first refused ref's failure, plus every hook that rejected one of its refs.
    pub fn refused_push<'b>(first: &Self, failures: impl IntoIterator<Item = &'b Self>) -> Self
    where
        'a: 'b,
    {
        Self {
            operation: first.operation,
            reason: first.reason,
            exception: first.exception,
            rejected_hooks: failures
                .into_iter()
                .flat_map(|failure| failure.rejected_hooks.iter().copied())
                .collect(),
        }
    }
}

/// Writes `failure` on a traced request's block when the switch is on for `repo_name`.
pub fn annotate_land_failure(fb: FacebookInit, repo_name: &str, failure: LandFailure<'_>) -> bool {
    land_failure_reason_enabled(repo_name)
        && annotate_request_block(fb, &land_failure_annotations(failure))
}

fn land_failure_annotations(failure: LandFailure<'_>) -> Vec<(String, String)> {
    let hooks = rejected_hooks(failure.rejected_hooks);
    let hooks = (!hooks.is_empty()).then(|| (LAND_REJECTED_HOOKS_KEY.to_owned(), hooks));
    [
        (LAND_OPERATION_KEY, failure.operation.as_str()),
        (LAND_FAILURE_REASON_KEY, failure.reason.as_str()),
        (LAND_FAILURE_EXCEPTION_KEY, failure.exception),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_owned(), value.to_owned()))
    .chain(hooks)
    .collect()
}

/// Each hook once, sorted and comma-joined, cut after the last whole name within 512 bytes.
fn rejected_hooks<'a>(hooks: impl IntoIterator<Item = &'a str>) -> String {
    let joined = hooks.into_iter().sorted_unstable().dedup().join(",");
    if joined.len() <= ANNOTATION_VALUE_LIMIT {
        return joined;
    }
    let cut = joined.as_bytes()[..=ANNOTATION_VALUE_LIMIT]
        .iter()
        .rposition(|byte| *byte == b',')
        .unwrap_or(0);
    joined[..cut].to_owned()
}

#[cfg(test)]
mod tests {
    use fbinit::FacebookInit;
    use mononoke_macros::mononoke;

    use super::*;

    /// Kept in step with `gotham_ext`'s `ROOT_OPERATION_NAME`.
    const ROOT_OPERATION_NAME_FOR_TEST: &str = "mononoke_http_request_root";

    /// Exercises the start path. Under `fbcode_build` that goes through the
    /// Artillery cxx bridge; otherwise it hits the OSS stub. Asserts nothing
    /// about the outcome either way: sampling is the policy's decision and the
    /// policy lives in configerator, out of reach of a unit test. What is being
    /// checked is that the start path cannot be made to panic.
    #[mononoke::fbinit_test]
    fn start_trace_for_land_endpoint_is_infallible(fb: FacebookInit) {
        let _ = start_trace(fb, ROOT_OPERATION_NAME_FOR_TEST, "land_stack");
    }

    fn commits(n: u8) -> Vec<(String, String)> {
        (0..n)
            .map(|i| (format!("{i:02x}").repeat(32), format!("{i:02x}").repeat(20)))
            .collect()
    }

    fn unpacked(annotations: &[(String, String)]) -> Vec<(String, String)> {
        annotations
            .iter()
            .flat_map(|(_, value)| value.split(','))
            .map(|entry| {
                let (changeset_id, hash) = entry.split_once(':').expect("entry is id:hash");
                (changeset_id.to_owned(), hash.to_owned())
            })
            .collect()
    }

    #[mononoke::test]
    fn one_landed_commit_is_one_annotation() {
        let commits = commits(1);
        assert_eq!(
            packed_annotations(LANDED_COMMIT_HASHES_KEY, &commits),
            vec![(
                "commit.hashes".to_owned(),
                format!("{}:{}", commits[0].0, commits[0].1)
            )]
        );
    }

    #[mononoke::test]
    fn a_stack_past_512_bytes_continues_in_numbered_keys() {
        let four = packed_annotations(LANDED_COMMIT_HASHES_KEY, &commits(4));
        assert_eq!(four.len(), 1, "four 105-byte entries fit in 512 bytes");
        assert_eq!(four[0].1.len(), 423);

        let five = packed_annotations(LANDED_COMMIT_HASHES_KEY, &commits(5));
        assert_eq!(
            five.iter().map(|(key, _)| key.as_str()).collect::<Vec<_>>(),
            vec!["commit.hashes", "commit.hashes.1"],
            "the fifth entry would pass 512 bytes, so it starts the next key"
        );

        let hundred = commits(100);
        let annotations = packed_annotations(LANDED_COMMIT_HASHES_KEY, &hundred);
        assert_eq!(annotations.len(), 25);
        assert_eq!(annotations[24].0, "commit.hashes.24");
        assert!(annotations.iter().all(|(_, value)| value.len() <= 512));
        assert_eq!(
            unpacked(&annotations),
            hundred,
            "every commit appears once, whole, in landed order"
        );
    }

    #[mononoke::test]
    fn each_id_is_its_own_key_within_the_budget() {
        let entry = "k.".len() + 64 + 40;
        let oversize = ("o".repeat(64), "v".repeat(513));
        let mut pulled = 0;
        let annotations = keyed_annotations(
            "k",
            std::iter::once(oversize)
                .chain(commits(10))
                .inspect(|_| pulled += 1),
            3 * entry,
        );
        assert_eq!(
            annotations,
            commits(3)
                .into_iter()
                .map(|(id, value)| (format!("k.{id}"), value))
                .collect::<Vec<_>>(),
            "one key per id, in order, within the budget; a value past 512 bytes is left out"
        );
        assert_eq!(
            pulled, 5,
            "one entry is pulled past those that fit, and no more"
        );
        assert!(annotation_value_fits(512));
        assert!(!annotation_value_fits(513));

        assert_eq!(
            keyed_annotations("k", commits(10), 3 * entry - 1).len(),
            2,
            "a budget one byte short of three entries keeps two"
        );
    }

    #[mononoke::test]
    fn entries_continue_under_the_callers_key() {
        let entries: Vec<_> = (0..7u8)
            .map(|i| {
                (
                    format!("{i:02x}").repeat(32),
                    (7_050_337_640 + u64::from(i)).to_string(),
                )
            })
            .collect();
        let annotations = packed_annotations("some.key", &entries);
        assert_eq!(
            annotations
                .iter()
                .map(|(key, _)| key.as_str())
                .collect::<Vec<_>>(),
            vec!["some.key", "some.key.1"],
            "six 75-byte entries fill 455 bytes, so the seventh starts the next key"
        );
        assert_eq!(unpacked(&annotations), entries);
    }

    #[mononoke::test]
    fn no_landed_commits_no_annotation() {
        assert!(packed_annotations(LANDED_COMMIT_HASHES_KEY, &[]).is_empty());
    }

    #[mononoke::test]
    fn a_land_failure_is_its_reason_and_variant() {
        assert_eq!(
            land_failure_annotations(LandFailure::new(
                LandOperation::LandStack,
                LandFailureReason::PushrebaseConflict,
                "PushrebaseConflicts",
            )),
            vec![
                (
                    "mononoke_land.operation".to_owned(),
                    "land_stack".to_owned()
                ),
                (
                    "mononoke_land.failure_reason".to_owned(),
                    "pushrebase_conflict".to_owned()
                ),
                (
                    "mononoke_land.failure_exception".to_owned(),
                    "PushrebaseConflicts".to_owned()
                ),
            ],
            "no rejected hooks, no rejected_hooks key"
        );
    }

    #[mononoke::test]
    fn each_operation_is_named_for_its_write() {
        use LandOperation::*;
        let names = [
            (LandStack, "land_stack"),
            (Land, "land"),
            (SetBookmark, "set_bookmark"),
            (CreateBookmark, "create_bookmark"),
            (MoveBookmark, "move_bookmark"),
            (GitPush, "git_push"),
        ];
        for (operation, name) in names {
            assert_eq!(
                land_failure_annotations(LandFailure::new(
                    operation,
                    LandFailureReason::InternalError,
                    "InternalError",
                ))
                .into_iter()
                .find(|(key, _)| key == "mononoke_land.operation"),
                Some(("mononoke_land.operation".to_owned(), name.to_owned())),
                "every record names the write it came from"
            );
        }
    }

    #[mononoke::test]
    fn each_reason_is_written_as_its_snake_case_name() {
        use LandFailureReason::*;
        let names = [
            (CommitNotFound, "commit_not_found"),
            (FileNotFound, "file_not_found"),
            (HookRejected, "hook_rejected"),
            (InternalError, "internal_error"),
            (InvalidRequest, "invalid_request"),
            (InvalidRequestInputTooBig, "invalid_request_input_too_big"),
            (InvalidRequestTooManyPaths, "invalid_request_too_many_paths"),
            (LargeRepoNotFound, "large_repo_not_found"),
            (ManifestNotDerived, "manifest_not_derived"),
            (MergeConflicts, "merge_conflicts"),
            (NotAvailable, "not_available"),
            (NotImplemented, "not_implemented"),
            (OverloadError, "overload_error"),
            (PermissionDenied, "permission_denied"),
            (PollError, "poll_error"),
            (PushrebaseConflict, "pushrebase_conflict"),
            (Redacted, "redacted"),
            (RepoNotFound, "repo_not_found"),
            (TreeNotFound, "tree_not_found"),
            (Unknown, "unknown"),
        ];
        for (reason, name) in names {
            assert_eq!(
                land_failure_annotations(LandFailure::new(LandOperation::Land, reason, "Variant"))
                    .into_iter()
                    .find(|(key, _)| key == "mononoke_land.failure_reason"),
                Some(("mononoke_land.failure_reason".to_owned(), name.to_owned())),
            );
        }
    }

    #[mononoke::test]
    fn rejected_hooks_are_unique_sorted_whole_names_within_512_bytes() {
        let hooks = |names: &[&str]| {
            land_failure_annotations(LandFailure::hook_rejected(
                LandOperation::GitPush,
                "HookFailure",
                names.iter().copied(),
            ))
            .into_iter()
            .find(|(key, _)| key == "mononoke_land.rejected_hooks")
            .map(|(_, value)| value)
        };
        assert_eq!(
            hooks(&["limit_filesize", "block_agentic_pushes", "limit_filesize"]).as_deref(),
            Some("block_agentic_pushes,limit_filesize"),
            "each hook once, sorted, whatever the number of commits it rejected"
        );

        let (a, b) = ("a".repeat(255), "b".repeat(256));
        assert_eq!(
            hooks(&[&a, &b, "c"]),
            Some(format!("{a},{b}")),
            "255 + 1 + 256 = 512 bytes fit; the next whole name would not"
        );

        let many = (0..40)
            .map(|i| format!("hook_{i:02}_{}", "x".repeat(20)))
            .collect::<Vec<_>>();
        let packed = hooks(&many.iter().map(String::as_str).collect::<Vec<_>>())
            .expect("the first names fit");
        assert_eq!(
            packed,
            many[..17].join(","),
            "17 names of 28 bytes plus commas are 492 bytes; an 18th would make 521"
        );

        let long = "m".repeat(513);
        assert_eq!(
            hooks(&["block_agentic_pushes", &long, "verify_integrity"]).as_deref(),
            Some("block_agentic_pushes"),
            "the list stops before the first name that does not fit; no name is cut"
        );
        assert_eq!(hooks(&[&long]), None, "no name fits, no rejected_hooks key");
    }

    #[mononoke::test]
    fn only_a_hook_rejection_or_a_refused_push_names_hooks() {
        let annotations = |failure| {
            land_failure_annotations(failure)
                .into_iter()
                .map(|(key, value)| format!("{key}={value}"))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            annotations(LandFailure::new(
                LandOperation::SetBookmark,
                LandFailureReason::PermissionDenied,
                "AuthorizationError",
            )),
            [
                "mononoke_land.operation=set_bookmark",
                "mononoke_land.failure_reason=permission_denied",
                "mononoke_land.failure_exception=AuthorizationError",
            ],
            "a failure that names no hooks has no rejected_hooks key"
        );
        assert_eq!(
            annotations(LandFailure::hook_rejected(
                LandOperation::Land,
                "HookFailure",
                ["limit_filesize"],
            )),
            [
                "mononoke_land.operation=land",
                "mononoke_land.failure_reason=hook_rejected",
                "mononoke_land.failure_exception=HookFailure",
                "mononoke_land.rejected_hooks=limit_filesize",
            ]
        );
        let non_fast_forward = LandFailure::new(
            LandOperation::GitPush,
            LandFailureReason::InvalidRequest,
            "NonFastForwardMove",
        );
        let rejected = LandFailure::hook_rejected(
            LandOperation::GitPush,
            "HookFailure",
            ["limit_filesize", "block_new_bookmark_creations_by_name"],
        );
        let also_rejected =
            LandFailure::hook_rejected(LandOperation::GitPush, "HookFailure", ["limit_filesize"]);
        assert_eq!(
            annotations(LandFailure::refused_push(
                &non_fast_forward,
                [&rejected, &non_fast_forward, &also_rejected],
            )),
            [
                "mononoke_land.operation=git_push",
                "mononoke_land.failure_reason=invalid_request",
                "mononoke_land.failure_exception=NonFastForwardMove",
                "mononoke_land.rejected_hooks=block_new_bookmark_creations_by_name,limit_filesize",
            ],
            "a push names its first refused ref and every hook that rejected one of its refs"
        );
        assert_eq!(
            LandFailure::refused_push(&non_fast_forward, [&non_fast_forward]),
            non_fast_forward,
            "a push with one refused ref records that ref's failure"
        );
        assert_eq!(
            LandFailure::refused_push(&rejected, [&rejected]),
            rejected,
            "a push with one rejected ref records that rejection"
        );
    }

    #[cfg(fbcode_build)]
    #[mononoke::fbinit_test]
    fn landed_commit_hashes_need_a_traced_request_and_the_switch(fb: FacebookInit) {
        use std::collections::HashMap;

        use justknobs::test_helpers::JustKnobsInMemory;
        use justknobs::test_helpers::KnobVal;
        use justknobs::test_helpers::with_just_knobs;

        let knob = |on| {
            JustKnobsInMemory::new(HashMap::from([(
                "scm/artillery:log_landed_commit_hash".to_owned(),
                KnobVal::Bool(on),
            )]))
        };
        assert!(
            !with_just_knobs(knob(true), || landed_commit_hashes_enabled("repo")),
            "an untraced request logs nothing"
        );
        annotate_landed_commits(fb, &commits(1));

        let mut inbound = tracer::parse_traceparent_to_context(
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
        )
        .expect("a well-formed traceparent should parse");
        tracer::add_policy_to_context(inbound.pin_mut(), "mononoke_scm");
        let _trace = tracer::Tracer::new(fb, "mononoke_scm")
            .continue_managed_trace(&inbound)
            .expect("continuation bypasses sampling, so it must succeed");
        assert!(
            !with_just_knobs(knob(false), || landed_commit_hashes_enabled("repo")),
            "switch off logs nothing"
        );
        assert!(with_just_knobs(
            knob(true),
            || landed_commit_hashes_enabled("repo")
        ));
        annotate_landed_commits(fb, &commits(5));
    }

    #[cfg(fbcode_build)]
    #[mononoke::fbinit_test]
    fn a_continued_trace_hands_over_its_request_block_end(fb: FacebookInit) {
        let mut inbound = tracer::parse_traceparent_to_context(
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
        )
        .expect("a well-formed traceparent should parse");
        tracer::add_policy_to_context(inbound.pin_mut(), "mononoke_scm");
        let trace = tracer::Tracer::new(fb, "mononoke_scm")
            .continue_managed_trace(&inbound)
            .expect("continuation bypasses sampling, so it must succeed");
        let mut guard = facebook::ArtilleryTraceGuard::new(fb, trace);

        guard.name_request_block("/edenapi/repo/trees");
        assert!(
            guard.take_request_block_end().is_some(),
            "a continued trace has a request block"
        );
        assert!(
            guard.take_request_block_end().is_none(),
            "the end is handed over once, so the guard no longer ends the block"
        );
    }

    #[cfg(fbcode_build)]
    #[mononoke::fbinit_test]
    fn a_trace_without_custom_instrumentation_still_gets_the_hashes(fb: FacebookInit) {
        use trace_context::ObservabilityFlags;
        use trace_context::TraceContextStore;

        let hashes = packed_annotations(LANDED_COMMIT_HASHES_KEY, &commits(1));
        assert!(
            !annotate_request_block(fb, &hashes),
            "an untraced request has no block to annotate"
        );

        let inbound = tracer::parse_traceparent_to_context(
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
        )
        .expect("a well-formed traceparent should parse");
        let _trace = tracer::Tracer::new(fb, "mononoke_scm")
            .continue_managed_trace(&inbound)
            .expect("continuation bypasses sampling, so it must succeed");
        let context = TraceContextStore::get_default(fb)
            .get_current_trace_context()
            .expect("the continued trace is current");
        assert!(
            !context.is_observability_flag_on(
                ObservabilityFlags::ARTILLERY_TRACING_CUSTOM_INSTRUMENTATION
            ),
            "the caller's flags leave custom instrumentation off"
        );
        assert!(
            annotate_request_block(fb, &hashes),
            "the hashes are written whatever the caller's custom-instrumentation flag"
        );
    }

    #[cfg(fbcode_build)]
    #[mononoke::fbinit_test]
    fn land_failures_need_a_traced_request_and_the_switch(fb: FacebookInit) {
        use std::collections::HashMap;

        use justknobs::test_helpers::JustKnobsInMemory;
        use justknobs::test_helpers::KnobVal;
        use justknobs::test_helpers::with_just_knobs;

        let annotate = |on| {
            with_just_knobs(
                JustKnobsInMemory::new(HashMap::from([(
                    "scm/artillery:log_land_failure_reason".to_owned(),
                    KnobVal::Bool(on),
                )])),
                || {
                    annotate_land_failure(
                        fb,
                        "repo",
                        LandFailure::hook_rejected(
                            LandOperation::Land,
                            "HookFailure",
                            ["limit_filesize"],
                        ),
                    )
                },
            )
        };
        assert!(!annotate(true), "an untraced request gets nothing");

        let inbound = tracer::parse_traceparent_to_context(
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
        )
        .expect("a well-formed traceparent should parse");
        let _trace = tracer::Tracer::new(fb, "mononoke_scm")
            .continue_managed_trace(&inbound)
            .expect("continuation bypasses sampling, so it must succeed");
        assert!(!annotate(false), "switch off writes nothing");
        assert!(
            annotate(true),
            "the failure is written whatever the caller's custom-instrumentation flag"
        );
    }
}
