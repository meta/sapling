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

pub const TRACING_TARGET: &str = "mononoke_artillery";

const LANDED_COMMIT_HASHES_KEY: &str = "commit.hashes";
const ANNOTATION_VALUE_LIMIT: usize = 512;

#[cfg(fbcode_build)]
pub use facebook::ArtilleryTraceGuard;
#[cfg(fbcode_build)]
pub use facebook::LOG_TO_REQUEST_BLOCK;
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
    annotate_request_block(fb, &landed_commit_annotations(commits));
}

fn landed_commit_annotations(commits: &[(String, String)]) -> Vec<(String, String)> {
    commits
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
            0 => (LANDED_COMMIT_HASHES_KEY.to_owned(), value),
            i => (format!("{LANDED_COMMIT_HASHES_KEY}.{i}"), value),
        })
        .collect()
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
            landed_commit_annotations(&commits),
            vec![(
                "commit.hashes".to_owned(),
                format!("{}:{}", commits[0].0, commits[0].1)
            )]
        );
    }

    #[mononoke::test]
    fn a_stack_past_512_bytes_continues_in_numbered_keys() {
        let four = landed_commit_annotations(&commits(4));
        assert_eq!(four.len(), 1, "four 105-byte entries fit in 512 bytes");
        assert_eq!(four[0].1.len(), 423);

        let five = landed_commit_annotations(&commits(5));
        assert_eq!(
            five.iter().map(|(key, _)| key.as_str()).collect::<Vec<_>>(),
            vec!["commit.hashes", "commit.hashes.1"],
            "the fifth entry would pass 512 bytes, so it starts the next key"
        );

        let hundred = commits(100);
        let annotations = landed_commit_annotations(&hundred);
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
    fn no_landed_commits_no_annotation() {
        assert!(landed_commit_annotations(&[]).is_empty());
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

        let hashes = landed_commit_annotations(&commits(1));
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
}
