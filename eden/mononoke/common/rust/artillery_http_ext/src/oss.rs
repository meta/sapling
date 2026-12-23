/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use fbinit::FacebookInit;
use permission_checker::MononokeIdentitySet;
use tracing::Subscriber;
use tracing_subscriber::Layer;
use tracing_subscriber::registry::LookupSpan;

/// Mirrors `tracing_artillery::action::LOG_TO_REQUEST_BLOCK`, which is not
/// built in OSS. Nothing consumes the directive there.
pub const LOG_TO_REQUEST_BLOCK: &str = "log_to_request_block";

pub struct ArtilleryTraceGuard;

impl ArtilleryTraceGuard {
    pub fn name_request_block(&self, _name: &str) {}

    pub fn take_request_block_end(&mut self) -> Option<RequestBlockEnd> {
        None
    }
}

pub struct RequestBlockEnd;

pub struct PropagatedContext(());

impl PropagatedContext {
    pub fn parse(_bytes: &[u8]) -> Option<Self> {
        None
    }

    pub fn self_reported_agent_id(&self) -> Option<&str> {
        None
    }
}

pub fn tracing_layer<S>(_fb: FacebookInit) -> Option<Box<dyn Layer<S> + Send + Sync + 'static>>
where
    S: Subscriber + for<'a> LookupSpan<'a> + Send + Sync,
{
    None
}

pub fn continue_trace_from_context(
    _fb: FacebookInit,
    _context: &PropagatedContext,
    _caller_identities: Option<&MononokeIdentitySet>,
) -> Option<ArtilleryTraceGuard> {
    None
}

pub fn start_trace(
    _fb: FacebookInit,
    _operation_name: &'static str,
    _endpoint: &'static str,
) -> Option<ArtilleryTraceGuard> {
    None
}

pub fn annotate_request_block(_fb: FacebookInit, _annotations: &[(String, String)]) -> bool {
    false
}

pub fn current_trace_id() -> Option<String> {
    None
}

pub fn current_originating_trace_id() -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use mononoke_macros::mononoke;
    use permission_checker::MononokeIdentity;

    use super::*;

    #[mononoke::test]
    fn does_not_parse_a_propagated_context() {
        // A compact-Thrift struct with no fields.
        assert!(PropagatedContext::parse(&[0]).is_none());
    }

    #[mononoke::fbinit_test]
    fn continues_nothing_even_with_caller_identities(fb: FacebookInit) {
        let identities =
            MononokeIdentitySet::from([MononokeIdentity::from_legacy_type_data("USER", "alice")]);

        let context = PropagatedContext(());
        assert!(continue_trace_from_context(fb, &context, Some(&identities)).is_none());
    }
}
