/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::env;
use std::io;
use std::pin::Pin;
use std::sync::OnceLock;
use std::task::Context;
use std::task::Poll;
use std::task::ready;

use artillery_http_ext::ArtilleryTraceGuard;
use artillery_http_ext::PropagatedContext;
use artillery_http_ext::continue_trace_from_context;
use artillery_http_ext::start_trace;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use bytes::Bytes;
use fbinit::FacebookInit;
use gotham::helpers::http::Body;
use gotham::state::FromState;
use gotham::state::State;
use gotham_derive::StateData;
use http::HeaderMap;
use http::Response;
use http::Uri;
use http_body::Frame;
use http_body::SizeHint;
use permission_checker::MononokeIdentitySet;
use pin_project::pin_project;

use crate::handler::ClientRequestPath;
use crate::middleware::MetadataState;
use crate::middleware::Middleware;

/// Inbound HTTP header carrying a base64(compact-thrift) `ArtilleryPropagatedContext`.
pub(crate) const ARTILLERY_TRACE_IDS_HEADER: &str = "propagated-artillery-trace-ids";

fn tw_job_name() -> Option<&'static str> {
    static TW_JOB_NAME: OnceLock<Option<String>> = OnceLock::new();
    TW_JOB_NAME
        .get_or_init(|| env::var("TW_JOB_NAME").ok())
        .as_deref()
}

pub(crate) fn artillery_http_tracing_enabled() -> bool {
    justknobs::eval(
        "scm/artillery:handle_http_requests_with_rctx",
        None,
        tw_job_name(),
    )
}

/// Whether a continued trace's request block is named after the request path
/// and lasts until the response body is sent.
fn request_block_covers_response() -> bool {
    justknobs::eval(
        "scm/artillery:request_block_covers_response",
        None,
        tw_job_name(),
    )
}

/// Operation name for traces rooted here rather than continued. Distinct by
/// design: it marks requests that arrived with no inbound context.
const ROOT_OPERATION_NAME: &str = "mononoke_http_request_root";

#[derive(StateData)]
pub(crate) struct ArtilleryTracingEnabled(pub(crate) bool);

/// Endpoint label chosen by the server's `RootTraceSelector`, or `None` if this
/// request was not selected for rooting. Bound to the `mononoke_endpoint` Luna
/// sample key so the policy scopes and rates roots per endpoint.
#[derive(StateData)]
pub(crate) struct ArtilleryRootEndpoint(pub(crate) Option<&'static str>);

#[cfg(fbcode_build)]
fn bridge_self_reported_agent_id_if_absent(context: &PropagatedContext) {
    if justknobs::eval(
        "scm/artillery:handle_http_requests_with_rctx",
        None,
        Some("bridge_agent_id"),
    ) && let Some(agent_id) = context
        .self_reported_agent_id()
        .filter(|id| (1..=256).contains(&id.len()))
    {
        request_data::agent_id::set_if_absent(agent_id);
    }
}

fn parse_inbound_context(state: &State) -> Option<PropagatedContext> {
    let encoded = HeaderMap::try_borrow_from(state)?
        .get(ARTILLERY_TRACE_IDS_HEADER)?
        .to_str()
        .ok()?;
    let bytes = STANDARD
        .decode(encoded)
        .inspect_err(
            |e| tracing::warn!(error = %e, "Artillery: ignoring malformed APC trace header"),
        )
        .ok()?;
    let context = PropagatedContext::parse(&bytes);
    if context.is_none() {
        tracing::warn!("Artillery: APC header decoded but held no usable context");
    }
    context
}

/// Holds the trace guard for the lifetime of the request.
#[derive(StateData)]
struct ArtilleryTraceGuardState {
    guard: ArtilleryTraceGuard,
    /// End the request block when the response body is sent, not when the
    /// handler returns: a streamed body is still being produced under the
    /// block then.
    end_with_body: bool,
}

/// A response body that drops `value` once its last frame has been read, or
/// when it is dropped before that.
#[pin_project]
struct DropAtBodyEnd<T> {
    #[pin]
    body: Body,
    value: Option<T>,
}

impl<T> http_body::Body for DropAtBodyEnd<T> {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, io::Error>>> {
        let this = self.project();
        let frame = ready!(this.body.poll_frame(cx));
        if frame.is_none() {
            this.value.take();
        }
        Poll::Ready(frame)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

/// The request path the client sent, which the caller's edge names the call
/// with.
fn client_request_path(state: &State) -> Option<&str> {
    ClientRequestPath::try_borrow_from(state)
        .map(|path| path.0.as_str())
        .or_else(|| Uri::try_borrow_from(state).map(|uri| uri.path()))
}

fn drop_at_body_end<T: Send + 'static>(response: &mut Response<Body>, value: T) {
    let body = std::mem::take(response.body_mut());
    *response.body_mut() = Body::new(DropAtBodyEnd {
        body,
        value: Some(value),
    });
}

/// Metadata middleware must run before Artillery: only its authenticated identities
/// (mTLS or proxy-forwarded, merged with CATs) may be logged on the service
/// block. The per-job switch controls attachment, not the self-reported agent id.
fn caller_identities_to_attach(state: &State) -> Option<&MononokeIdentitySet> {
    if !justknobs::eval(
        "scm/artillery:attach_http_caller_identities",
        None,
        tw_job_name(),
    ) {
        return None;
    }
    MetadataState::try_borrow_from(state).map(|metadata| metadata.metadata().identities())
}

/// Middleware that continues an inbound Artillery trace, and — when
/// `scm/artillery:root_trace_when_absent` is on — roots a fresh one for
/// requests that arrive without inbound context.
pub struct ArtilleryMiddleware {
    fb: FacebookInit,
}

impl ArtilleryMiddleware {
    pub fn new(fb: FacebookInit) -> Self {
        Self { fb }
    }

    fn continued_trace(
        &self,
        state: &State,
        context: &PropagatedContext,
    ) -> Option<ArtilleryTraceGuard> {
        let guard =
            continue_trace_from_context(self.fb, context, caller_identities_to_attach(state));
        if guard.is_none() {
            tracing::warn!("Artillery: APC header decoded but trace continuation failed");
        }
        guard
    }
}

#[async_trait::async_trait]
impl Middleware for ArtilleryMiddleware {
    async fn inbound(&self, state: &mut State) -> Option<Response<Body>> {
        let enabled = ArtilleryTracingEnabled::try_borrow_from(state)
            .map(|e| e.0)
            .unwrap_or(false);
        if !enabled {
            return None;
        }

        // Continuation wins: rooting over an inbound trace would sever it. It
        // also bypasses the policy, so an inbound trace is continued whatever
        // the policy says about rooting.
        let root_endpoint = ArtilleryRootEndpoint::try_borrow_from(state).and_then(|e| e.0);
        let context = parse_inbound_context(state);
        let continued = context
            .as_ref()
            .and_then(|ctx| self.continued_trace(state, ctx));
        let end_with_body = continued.is_some() && request_block_covers_response();
        if end_with_body
            && let Some(guard) = &continued
            && let Some(path) = client_request_path(state)
        {
            guard.name_request_block(path);
        }
        let guard = continued.or_else(|| start_trace(self.fb, ROOT_OPERATION_NAME, root_endpoint?));

        if let Some(guard) = guard {
            state.put(ArtilleryTraceGuardState {
                guard,
                end_with_body,
            });
        }

        // A parsed id is usable even if the SDK declined to continue the trace.
        #[cfg(fbcode_build)]
        if let Some(context) = &context {
            bridge_self_reported_agent_id_if_absent(context);
        }

        None
    }

    async fn outbound(&self, state: &mut State, response: &mut Response<Body>) {
        if let Some(end) = ArtilleryTraceGuardState::try_borrow_mut_from(state)
            .filter(|s| s.end_with_body)
            .and_then(|s| s.guard.take_request_block_end())
        {
            drop_at_body_end(response, end);
        }
    }
}

#[cfg(all(test, fbcode_build))]
mod tests {
    use std::iter;

    use artillery_http_ext::current_trace_id;
    use clientinfo::ClientEntryPoint;
    use context_prop_const::ContextpropCore::ArtilleryPropagatedContext;
    use context_prop_const::ContextpropCore::ArtilleryPropagatedContextType;
    use futures::FutureExt;
    use futures::executor::block_on;
    use futures::future;
    use gotham::handler::Handler;
    use gotham::handler::HandlerFuture;
    use http::HeaderValue;
    use http::Request;
    use http::StatusCode;
    use http_body_util::BodyExt;
    use justknobs::test_helpers::JustKnobsInMemory;
    use justknobs::test_helpers::KnobVal;
    use justknobs::test_helpers::with_just_knobs;
    use mononoke_macros::mononoke;
    use permission_checker::MononokeIdentity;
    use rusty_fork::rusty_fork_test;
    use tracer_test_utils::record_trace_events;

    use super::*;
    use crate::handler::MononokeHttpHandler;
    use crate::handler::MononokeHttpHandlerBuilder;
    use crate::middleware::MetadataMiddleware;
    use crate::socket_data::TlsCertificateIdentities;

    const AGENT: &str = "AGENT:claude_code";
    const INBOUND_TRACE_ID: &str = "AAAAAAAAAAB"; // Artillery encoding of trace_id = 1.
    const CALLER: &str = "mid://TEST/USER/alice?agent.id=AGENT%3aattested";

    #[derive(StateData)]
    struct Attribution {
        agent_id: Option<String>,
        trace_id: Option<String>,
    }

    impl Attribution {
        fn current() -> Self {
            Self {
                agent_id: request_data::agent_id::get(),
                trace_id: current_trace_id(),
            }
        }
    }

    struct RecordAttribution;

    impl Handler for RecordAttribution {
        fn handle(self, mut state: State) -> Pin<Box<HandlerFuture>> {
            state.put(Attribution::current());
            future::ready(Ok((state, body_end_tests::two_chunk_response()))).boxed()
        }
    }

    struct AuthenticatedCallerWithAttestedAgent;

    #[async_trait::async_trait]
    impl Middleware for AuthenticatedCallerWithAttestedAgent {
        async fn inbound(&self, state: &mut State) -> Option<Response<Body>> {
            let identities =
                MononokeIdentity::try_from_json_encoded(&format!(r#"{{"authn":["{CALLER}"]}}"#))
                    .expect("valid authenticated identity");
            state.put(TlsCertificateIdentities::Authenticated(identities));
            request_data::agent_id::set("AGENT:attested");
            None
        }
    }

    fn apc_bytes(agent_id: Option<&str>) -> Vec<u8> {
        let context = ArtilleryPropagatedContext {
            trace_id: 1,
            edge_id: 2,
            r#type: ArtilleryPropagatedContextType::Continuation,
            agent_id: agent_id.map(str::to_owned),
            ..Default::default()
        };
        fbthrift::compact_protocol::serialize(&context).to_vec()
    }

    fn encoded_header(bytes: impl AsRef<[u8]>) -> HeaderValue {
        STANDARD
            .encode(bytes)
            .parse()
            .expect("base64 is valid header text")
    }

    fn apc(agent_id: Option<&str>) -> HeaderValue {
        encoded_header(apc_bytes(agent_id))
    }

    fn knobs(
        tracing: bool,
        extra: impl IntoIterator<Item = (&'static str, bool)>,
    ) -> JustKnobsInMemory {
        JustKnobsInMemory::new(
            iter::once(("scm/artillery:handle_http_requests_with_rctx", tracing))
                .chain(extra)
                .map(|(name, value)| (name.to_owned(), KnobVal::Bool(value)))
                .collect(),
        )
    }

    fn handle(
        builder: MononokeHttpHandlerBuilder,
        header: Option<&HeaderValue>,
        knobs: JustKnobsInMemory,
    ) -> (Response<Body>, Attribution) {
        let mut request = Request::new(Body::default());
        if let Some(header) = header {
            request
                .headers_mut()
                .insert(ARTILLERY_TRACE_IDS_HEADER, header.clone());
        }
        let state = State::from_request(request, "127.0.0.1:0".parse().expect("valid address"));
        let handler = builder.build(RecordAttribution);
        let Ok((mut state, response)) = with_just_knobs(knobs, || block_on(handler.handle(state)))
        else {
            panic!("handler should succeed");
        };
        // As in the server, drop Gotham state (including the guard) before polling the body.
        (response, Attribution::take_from(&mut state))
    }

    fn observe(
        fb: FacebookInit,
        header: Option<&HeaderValue>,
        knobs: JustKnobsInMemory,
    ) -> Attribution {
        let (response, seen) = handle(
            MononokeHttpHandler::builder().add(ArtilleryMiddleware::new(fb)),
            header,
            knobs,
        );
        assert_eq!(response.status(), StatusCode::OK);
        seen
    }

    #[mononoke::fbinit_test]
    fn agent_id_is_set_only_when_1_to_256_bytes(fb: FacebookInit) {
        let max = "é".repeat(128);
        let too_long = format!("{max}a");
        for (id, expected) in [
            (None, None),
            (Some(""), None),
            (Some("a"), Some("a")),
            (Some(max.as_str()), Some(max.as_str())),
            (Some(too_long.as_str()), None),
        ] {
            let seen = observe(fb, Some(&apc(id)), knobs(true, []));
            assert_eq!(seen.trace_id.as_deref(), Some(INBOUND_TRACE_ID));
            assert_eq!(seen.agent_id.as_deref(), expected);
        }
    }

    #[mononoke::fbinit_test]
    fn missing_or_invalid_headers_continue_no_trace_and_set_no_agent_id(fb: FacebookInit) {
        for header in [
            None,
            Some(HeaderValue::from_static("")),
            Some(HeaderValue::from_bytes(b"\xff").expect("opaque header value")),
            Some(HeaderValue::from_static("%")),
            Some(encoded_header([0xff])),
        ] {
            let seen = observe(fb, header.as_ref(), knobs(true, []));
            assert_eq!(seen.trace_id, None, "header: {header:?}");
            assert_eq!(seen.agent_id, None, "header: {header:?}");
        }
    }

    #[mononoke::fbinit_test]
    fn non_utf8_agent_id_does_not_prevent_continuation(fb: FacebookInit) {
        let mut bytes = apc_bytes(Some(AGENT));
        let offset = bytes
            .windows(AGENT.len())
            .position(|s| s == AGENT.as_bytes())
            .expect("fixture contains the agent id");
        bytes[offset] = 0xff;
        let seen = observe(fb, Some(&encoded_header(bytes)), knobs(true, []));
        assert_eq!(seen.trace_id.as_deref(), Some(INBOUND_TRACE_ID));
        assert_eq!(seen.agent_id, None);
    }

    // The SDK's event recorder is process-wide. Other tests trace concurrently.
    rusty_fork_test! {
        #[mononoke::fbinit_test]
        fn continued_request_block_ends_with_state_or_response_body() {
            let fb = fbinit::expect_init();
            let mut recorded = record_trace_events();
            for (header, traced) in [(Some(apc(Some(AGENT))), true), (None, false)] {
                for covers in [false, true] {
                    recorded.pin_mut().clear();
                    let (mut response, seen) = handle(
                        MononokeHttpHandler::builder().add(ArtilleryMiddleware::new(fb)),
                        header.as_ref(),
                        knobs(true, [("scm/artillery:request_block_covers_response", covers)]),
                    );
                    assert_eq!(response.status(), StatusCode::OK);
                    assert_eq!(seen.trace_id.as_deref(), traced.then_some(INBOUND_TRACE_ID));
                    assert_eq!(seen.agent_id.as_deref(), header.as_ref().map(|_| AGENT));
                    if traced {
                        assert!(
                            recorded.pin_mut().initial_service_block_has_caller_identities(""),
                            "expected a service block without caller identities before body polling"
                        );
                    }
                    assert_eq!(recorded.pin_mut().take_initial_service_block_end(), traced && !covers,
                        "after state drop: traced={traced}, covers={covers}");
                    let body = response.body_mut();
                    for chunk in ["a", "b"] {
                        let frame = block_on(body.frame()).expect("a chunk").expect("no error");
                        assert_eq!(frame.into_data().expect("data"), Bytes::from(chunk));
                        assert!(!recorded.pin_mut().take_initial_service_block_end(),
                            "block ended before EOF");
                    }
                    assert!(block_on(body.frame()).is_none());
                    assert_eq!(recorded.pin_mut().take_initial_service_block_end(), traced && covers,
                        "at EOF: traced={traced}, covers={covers}");
                }
            }
        }

        #[mononoke::fbinit_test]
        fn continued_trace_caller_identities_and_agent_id() {
            let fb = fbinit::expect_init();
            let mut recorded = record_trace_events();
            for (authenticated, attach, expected) in [
                (true, true, CALLER),
                (true, false, ""),
                (false, true, ""),
            ] {
                let builder = MononokeHttpHandler::builder();
                let builder = if authenticated {
                    builder.add(AuthenticatedCallerWithAttestedAgent)
                } else {
                    builder
                };
                recorded.pin_mut().clear();
                let (response, seen) = handle(
                    builder
                        .add(MetadataMiddleware::new(
                            fb, None, ClientEntryPoint::MononokeGitServer, false, false,
                        ))
                        .add(ArtilleryMiddleware::new(fb)),
                    Some(&apc(Some(AGENT))),
                    knobs(true, [("scm/artillery:attach_http_caller_identities", attach)]),
                );
                assert_eq!(response.status(), StatusCode::OK);
                assert_eq!(seen.trace_id.as_deref(), Some(INBOUND_TRACE_ID));
                let agent = if authenticated { "AGENT:attested" } else { AGENT };
                assert_eq!(seen.agent_id.as_deref(), Some(agent));
                assert!(recorded.pin_mut().initial_service_block_has_caller_identities(expected),
                    "unexpected caller identities with authenticated={authenticated}, attach={attach}");
            }
        }
    }

    #[mononoke::fbinit_test]
    fn agent_id_requires_both_http_tracing_and_the_bridge_switch(fb: FacebookInit) {
        let header = apc(Some(AGENT));
        for (enabled, bridge, traced, agent_id) in [
            (true, true, true, Some(AGENT)),
            (true, false, true, None),
            (false, true, false, None),
        ] {
            let overrides = knobs(enabled, []).with_switch(
                "scm/artillery:handle_http_requests_with_rctx",
                "bridge_agent_id",
                KnobVal::Bool(bridge),
            );
            let seen = observe(fb, Some(&header), overrides);
            assert_eq!(seen.trace_id.as_deref(), traced.then_some(INBOUND_TRACE_ID));
            assert_eq!(seen.agent_id.as_deref(), agent_id);
        }
    }

    struct ObserveOutbound;

    #[async_trait::async_trait]
    impl Middleware for ObserveOutbound {
        async fn outbound(&self, state: &mut State, _response: &mut Response<Body>) {
            state.put(Attribution::current());
        }
    }

    struct Reject;

    #[async_trait::async_trait]
    impl Middleware for Reject {
        async fn inbound(&self, _state: &mut State) -> Option<Response<Body>> {
            let mut response = Response::new(Body::default());
            *response.status_mut() = StatusCode::FORBIDDEN;
            Some(response)
        }
    }

    #[mononoke::fbinit_test]
    fn only_rejections_after_artillery_have_outbound_attribution(fb: FacebookInit) {
        let header = apc(Some(AGENT));
        for (require_client_info, status, agent_id) in [
            (true, StatusCode::UNAUTHORIZED, None),
            (false, StatusCode::FORBIDDEN, Some(AGENT)),
        ] {
            let builder = MononokeHttpHandler::builder()
                .add(ObserveOutbound)
                .add(MetadataMiddleware::new(
                    fb,
                    None,
                    ClientEntryPoint::SaplingRemoteApi,
                    false,
                    require_client_info,
                ))
                .add(ArtilleryMiddleware::new(fb))
                .add(Reject);
            let (response, seen) = handle(builder, Some(&header), knobs(true, []));
            assert_eq!(response.status(), status);
            assert_eq!(seen.agent_id.as_deref(), agent_id);
            assert_eq!(seen.trace_id.as_deref(), agent_id.map(|_| INBOUND_TRACE_ID));
            assert_eq!(request_data::agent_id::get(), None);
        }
    }

    #[mononoke::fbinit_test]
    fn agent_id_is_set_for_its_request_only(fb: FacebookInit) {
        let uncontinuable = ArtilleryPropagatedContext {
            agent_id: Some(AGENT.to_owned()),
            ..Default::default()
        };
        let uncontinuable = encoded_header(fbthrift::compact_protocol::serialize(&uncontinuable));
        for (header, traced) in [(apc(Some(AGENT)), true), (uncontinuable, false)] {
            let seen = observe(fb, Some(&header), knobs(true, []));
            assert_eq!(seen.agent_id.as_deref(), Some(AGENT));
            assert_eq!(seen.trace_id.as_deref(), traced.then_some(INBOUND_TRACE_ID));
            assert_eq!(request_data::agent_id::get(), None);
        }
    }
}

#[cfg(test)]
mod body_end_tests {
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;

    use futures::executor::block_on;
    use futures::stream;
    use http_body_util::BodyExt;
    use http_body_util::StreamBody;
    use mononoke_macros::mononoke;

    use super::*;

    struct SetOnDrop(Arc<AtomicBool>);

    impl Drop for SetOnDrop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    pub(super) fn two_chunk_response() -> Response<Body> {
        let chunks = stream::iter(["a", "b"].map(|chunk| Ok(Frame::data(Bytes::from(chunk)))));
        Response::new(Body::new(StreamBody::new(chunks)))
    }

    #[mononoke::test]
    fn value_drops_after_the_last_frame_is_read() {
        let dropped = Arc::new(AtomicBool::new(false));
        let mut response = two_chunk_response();
        drop_at_body_end(&mut response, SetOnDrop(dropped.clone()));
        let body = response.body_mut();

        block_on(async {
            for chunk in ["a", "b"] {
                let frame = body.frame().await.expect("a chunk").expect("no error");
                assert_eq!(frame.into_data().expect("data"), Bytes::from(chunk));
                assert!(
                    !dropped.load(Ordering::SeqCst),
                    "the body is still being sent"
                );
            }
            assert!(body.frame().await.is_none(), "two chunks only");
        });
        assert!(
            dropped.load(Ordering::SeqCst),
            "the body has been sent, so the value is dropped"
        );
    }

    #[mononoke::test]
    fn value_drops_with_an_unsent_body() {
        let dropped = Arc::new(AtomicBool::new(false));
        let mut response = two_chunk_response();
        drop_at_body_end(&mut response, SetOnDrop(dropped.clone()));
        assert!(!dropped.load(Ordering::SeqCst));

        drop(response);
        assert!(
            dropped.load(Ordering::SeqCst),
            "a body dropped before its end still drops the value"
        );
    }
}

#[cfg(test)]
mod caller_identity_tests {
    use std::collections::HashMap;

    use gotham::helpers::http::Body;
    use http::Request;
    use justknobs::test_helpers::JustKnobsInMemory;
    use justknobs::test_helpers::KnobVal;
    use justknobs::test_helpers::with_just_knobs;
    use metadata::Metadata;
    use mononoke_macros::mononoke;
    use permission_checker::MononokeIdentity;

    use super::*;

    fn knobs(attach: bool) -> JustKnobsInMemory {
        JustKnobsInMemory::new(HashMap::from([(
            "scm/artillery:attach_http_caller_identities".to_owned(),
            KnobVal::Bool(attach),
        )]))
    }

    fn state_with(identities: MononokeIdentitySet) -> State {
        let mut state = State::from_request(
            Request::new(Body::default()),
            "127.0.0.1:0".parse().expect("valid socket address"),
        );
        state.put(MetadataState::new(
            Metadata::default().set_identities(identities),
        ));
        state
    }

    #[mononoke::test]
    fn attaches_the_identities_metadata_middleware_left_in_state() {
        let identities =
            MononokeIdentitySet::from([MononokeIdentity::from_legacy_type_data("USER", "alice")]);
        let state = state_with(identities.clone());

        assert_eq!(
            with_just_knobs(knobs(true), || caller_identities_to_attach(&state)),
            Some(&identities)
        );
    }

    #[mononoke::test]
    fn attaches_nothing_when_the_knob_is_off() {
        let state = state_with(MononokeIdentitySet::from([
            MononokeIdentity::from_legacy_type_data("USER", "alice"),
        ]));

        assert_eq!(
            with_just_knobs(knobs(false), || caller_identities_to_attach(&state)),
            None
        );
    }

    #[mononoke::test]
    fn attaches_nothing_without_metadata() {
        let state = State::from_request(
            Request::new(Body::default()),
            "127.0.0.1:0".parse().expect("valid socket address"),
        );

        assert_eq!(
            with_just_knobs(knobs(true), || caller_identities_to_attach(&state)),
            None
        );
    }
}
