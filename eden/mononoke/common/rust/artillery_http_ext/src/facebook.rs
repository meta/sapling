/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::sync::OnceLock;

use cxx::UniquePtr;
use fbinit::FacebookInit;
use permission_checker::MononokeIdentitySet;
use trace_context::ObservabilityFlags;
use trace_context::TraceContext;
use trace_context::TraceContextStore;
use trace_objects::Block;
use trace_objects::BlockProperties;
use trace_objects::Properties;
use trace_objects::Timestamp;
use tracer::ArtilleryPropagatedContext;
use tracer::IncomingRequestProperties;
use tracer::ManagedTraceScopeGuard;
use tracer::SampleValue;
use tracer::TraceStartParams;
use tracer::Tracer;
use tracer::deserialize_artillery_propagated_context;
use tracer::propagated_context_agent_id;
use tracer::sample_key_from_name;
use tracing::Subscriber;
use tracing_artillery::ArtillerySubscriberBuilder;
use tracing_artillery::ObsFlagsFilter;
pub use tracing_artillery::action::LOG_TO_REQUEST_BLOCK;
use tracing_subscriber::Layer;
use tracing_subscriber::filter::Targets;
use tracing_subscriber::registry::LookupSpan;

use crate::TRACING_TARGET;

const ARTILLERY_POLICY: &str = "mononoke_scm";

/// Luna sample key carrying the endpoint that is starting the trace, so the
/// policy can scope and rate roots per endpoint without a code change.
const LUNA_KEY_ENDPOINT: &str = "mononoke_endpoint";

/// `sample_key_from_name` interns under a global write lock on first call for
/// a name, so resolve once per process rather than per request.
fn endpoint_sample_key() -> i64 {
    static KEY: OnceLock<i64> = OnceLock::new();
    *KEY.get_or_init(|| sample_key_from_name(LUNA_KEY_ENDPOINT))
}

/// Building a tracer reads the policy out of Configerator synchronously, so it
/// must happen once at first use rather than per request — `start_trace` is on
/// the path of every request that arrives without inbound context, which is
/// nearly all of them. This is the Rust SDK's own guidance: `ArtilleryLayer`
/// exists so that `continue_trace_with` can take a tracer "built once, by the
/// caller" instead of calling `Tracer::new` per request.
fn tracer(fb: FacebookInit) -> &'static Tracer {
    static TRACER: OnceLock<Tracer> = OnceLock::new();
    TRACER.get_or_init(|| Tracer::new(fb, ARTILLERY_POLICY))
}

pub struct ArtilleryTraceGuard {
    #[expect(
        dead_code,
        reason = "RAII guard — held for its Drop impl to keep the Artillery trace active for the request lifetime"
    )]
    trace: ManagedTraceScopeGuard,

    /// Ended on drop rather than left to the SDK, which ends it only once the
    /// last `TraceContext` reference goes. Spawned tasks inherit that context,
    /// so background work outliving the request would hold the block open and
    /// the trace would be built with its end equal to its start.
    request_block: Option<RequestBlock>,
}

/// A request block and the trace context whose request block it is. The
/// context ends the block when its last reference goes, so whoever is to end
/// the block holds the context until then.
struct RequestBlock {
    block: Block,
    _context: TraceContext,
}

impl ArtilleryTraceGuard {
    /// Must be called on the thread that started or continued the trace, while
    /// its context is still current.
    pub(crate) fn new(fb: FacebookInit, trace: ManagedTraceScopeGuard) -> Self {
        let request_block = TraceContextStore::get_default(fb)
            .get_current_trace_context()
            .and_then(|context| {
                let block = context.get_request_block().upgrade()?;
                Some(RequestBlock {
                    block,
                    _context: context,
                })
            });

        Self {
            trace,
            request_block,
        }
    }

    /// Names the request block. A continued trace's request block has no name
    /// of its own, so trace readers fall back to the caller's edge or to the
    /// service id.
    pub fn name_request_block(&self, name: &str) {
        if let Some(request_block) = &self.request_block {
            let mut props = BlockProperties::new();
            props.set_name(name);
            request_block.block.annotate(&props);
        }
    }

    /// Hands the end of the request block to the caller, so that it can end
    /// the block when the response body is sent rather than when the guard
    /// drops.
    pub fn take_request_block_end(&mut self) -> Option<RequestBlockEnd> {
        self.request_block.take().map(RequestBlockEnd)
    }
}

impl Drop for ArtilleryTraceGuard {
    fn drop(&mut self) {
        if let Some(request_block) = &self.request_block {
            request_block.block.end_block(Timestamp::now());
        }
    }
}

/// The end of a request block taken from its [`ArtilleryTraceGuard`]: the
/// block ends when this drops.
pub struct RequestBlockEnd(RequestBlock);

impl Drop for RequestBlockEnd {
    fn drop(&mut self) {
        self.0.block.end_block(Timestamp::now());
    }
}

/// An inbound `ArtilleryPropagatedContext`, parsed once from the
/// `propagated-artillery-trace-ids` HTTP header.
pub struct PropagatedContext(UniquePtr<ArtilleryPropagatedContext>);

impl PropagatedContext {
    /// `None` if `bytes` are not a compact-Thrift `ArtilleryPropagatedContext`.
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        deserialize_artillery_propagated_context(bytes).map(Self)
    }

    /// The agent id reported by the caller, not an authenticated identity.
    pub fn self_reported_agent_id(&self) -> Option<&str> {
        propagated_context_agent_id(&self.0)
    }
}

/// Keep the returned guard for the duration of the request.
pub fn continue_trace_from_context(
    fb: FacebookInit,
    context: &PropagatedContext,
    caller_identities: Option<&MononokeIdentitySet>,
) -> Option<ArtilleryTraceGuard> {
    let tracer = tracer(fb);
    let continuation = match caller_identities.filter(|ids| !ids.is_empty()) {
        Some(ids) => {
            let props =
                IncomingRequestProperties::new().with_caller_identities(caller_identity_uris(ids));
            tracer.continue_managed_trace_with_properties(&context.0, &props)
        }
        None => tracer.continue_managed_trace(&context.0),
    };
    continuation
        .ok()
        .map(|trace| ArtilleryTraceGuard::new(fb, trace))
}

/// Serialize each identity to a `mid://` URI with all its attributes.
///
/// `loggingKey` is deliberately not used: it is the URI the identity was parsed
/// from, so it misses attributes `merge_identity_sets` adds later, such as an
/// `agent.id` carried by the TLS certificate but not by the CAT.
fn caller_identity_uris(identities: &MononokeIdentitySet) -> Vec<String> {
    identities
        .iter()
        .filter_map(|identity| {
            authenticated_identity_serializer::serialize(identity.inner().clone()).ok()
        })
        .collect()
}

/// Start a fresh Artillery trace for a request that arrived without inbound
/// context. Returned guard MUST be held for the duration of the request.
///
/// `endpoint` is bound to the `mononoke_endpoint` Luna sample key, so rates are
/// the policy's decision; `None` means it declined.
pub fn start_trace(
    fb: FacebookInit,
    operation_name: &'static str,
    endpoint: &'static str,
) -> Option<ArtilleryTraceGuard> {
    let key = endpoint_sample_key();
    let mut params = TraceStartParams::new();
    params.with_operation_name(operation_name);
    params.with_luna_sample_value(move |k| {
        if k == key {
            SampleValue::String(endpoint.to_owned())
        } else {
            SampleValue::None
        }
    });
    tracer(fb)
        .start_managed_trace(&params)
        .ok()
        .map(|trace| ArtilleryTraceGuard::new(fb, trace))
}

/// Scoped to [`TRACING_TARGET`]: an unscoped layer would put every span in the
/// process onto the trace, against the `mononoke_scm` byte budget.
pub fn tracing_layer<S>(fb: FacebookInit) -> Option<Box<dyn Layer<S> + Send + Sync + 'static>>
where
    S: Subscriber + for<'a> LookupSpan<'a> + Send + Sync,
{
    let layer = ArtillerySubscriberBuilder::new(fb)
        .build()
        .with_filter(ObsFlagsFilter::new(
            fb,
            ObservabilityFlags::ARTILLERY_TRACING_CUSTOM_INSTRUMENTATION,
        ))
        .with_filter(Targets::new().with_target(TRACING_TARGET, tracing::Level::INFO));

    Some(Box::new(layer))
}

pub fn annotate_request_block(fb: FacebookInit, annotations: &[(String, String)]) -> bool {
    let Some(context) = TraceContextStore::get_default(fb).get_current_trace_context() else {
        return false;
    };
    if annotations.is_empty() {
        return false;
    }
    let Some(block) = context.get_request_block().upgrade() else {
        return false;
    };
    let mut props = Properties::new();
    annotations.iter().for_each(|(key, value)| {
        props.set_custom(key, value);
    });
    block.annotate(&props);
    true
}

pub fn current_trace_id() -> Option<String> {
    let trace_id = service_tracing::get_trace_id();
    if trace_id.is_empty() {
        None
    } else {
        Some(trace_id)
    }
}

/// Incoming-activation trace ID recorded at this process, not transitive provenance.
/// `None` when no active arrival trace was recorded; this does not prove no context arrived.
pub fn current_originating_trace_id() -> Option<String> {
    let trace_id = service_tracing::get_originating_trace_id();
    if trace_id.is_empty() {
        None
    } else {
        Some(trace_id)
    }
}

// Tests live in `lib.rs` rather than here: this module is behind
// `#[cfg(fbcode_build)]`, so a test placed here does not exist in every build
// configuration, and its test-only deps read as unused in the ones where the
// module is compiled out.

#[cfg(test)]
mod tests {
    use mononoke_macros::mononoke;
    use permission_checker::MononokeIdentity;
    use permission_checker::merge_identity_sets;

    use super::*;

    fn identity(uri: &str) -> MononokeIdentity {
        MononokeIdentity::from(
            authenticated_identity_serializer::deserialize(uri)
                .expect("test identities are valid mid:// URIs"),
        )
    }

    #[mononoke::test]
    fn uris_keep_the_agent_attribute() {
        let uri = "mid://PROD/USER/alice?agent.id=AGENT%3atest_agent";

        assert_eq!(
            caller_identity_uris(&MononokeIdentitySet::from([identity(uri)])),
            [uri]
        );
    }

    #[mononoke::test]
    fn uris_include_attributes_merged_from_another_credential() {
        let from_cat = MononokeIdentitySet::from([identity("mid://PROD/USER/alice")]);
        let from_cert = MononokeIdentitySet::from([identity(
            "mid://PROD/USER/alice?agent.id=AGENT%3atest_agent",
        )]);

        assert_eq!(
            caller_identity_uris(&merge_identity_sets(from_cat, from_cert)),
            ["mid://PROD/USER/alice?agent.id=AGENT%3atest_agent"],
            "the CAT identity's own URI has no agent.id; the merged identity does"
        );
    }

    #[mononoke::test]
    fn identities_without_attributes_still_serialize() {
        let legacy = MononokeIdentity::from_legacy_type_data("SERVICE", "scm_service");

        assert_eq!(
            caller_identity_uris(&MononokeIdentitySet::from([legacy])),
            ["mid://PROD/SERVICE/scm_service"]
        );
    }
}
