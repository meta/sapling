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
use artillery_http_ext::continue_trace_from_context;
use artillery_http_ext::start_trace;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use bytes::Bytes;
#[cfg(fbcode_build)]
use context_prop_const::ContextpropCore::ArtilleryPropagatedContext;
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

/// Per-job (`TW_JOB_NAME` switch) killswitch for logging the caller's
/// identities on the continued service block.
fn attach_caller_identities_enabled() -> bool {
    justknobs::eval(
        "scm/artillery:attach_http_caller_identities",
        None,
        tw_job_name(),
    )
}

#[derive(StateData)]
pub(crate) struct ArtilleryTracingEnabled(pub(crate) bool);

/// Endpoint label chosen by the server's `RootTraceSelector`, or `None` if this
/// request was not selected for rooting. Bound to the `mononoke_endpoint` Luna
/// sample key so the policy scopes and rates roots per endpoint.
#[derive(StateData)]
pub(crate) struct ArtilleryRootEndpoint(pub(crate) Option<&'static str>);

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

/// The identities to log on the continued service block. `MetadataMiddleware`
/// runs earlier in every server's chain and leaves the authenticated identities
/// (mTLS or proxy-forwarded, merged with CATs) in state.
fn caller_identities(state: &State, attach: bool) -> Option<&MononokeIdentitySet> {
    if !attach {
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

    /// Continue the inbound trace from the decoded header. `None` means it held
    /// no usable context, so the caller roots instead.
    fn continued_trace(
        &self,
        context_bytes: &[u8],
        caller_identities: Option<&MononokeIdentitySet>,
    ) -> Option<ArtilleryTraceGuard> {
        let guard = continue_trace_from_context(self.fb, context_bytes, caller_identities);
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

        let context_bytes = HeaderMap::try_borrow_from(state)
            .and_then(|headers| headers.get(ARTILLERY_TRACE_IDS_HEADER))
            .and_then(|value| value.to_str().ok())
            .and_then(|encoded| {
                STANDARD
                    .decode(encoded)
                    .inspect_err(|e| {
                        tracing::warn!(error = %e, "Artillery: ignoring malformed APC trace header")
                    })
                    .ok()
            });

        // Continuation wins: rooting over an inbound trace would sever it. It
        // also bypasses the policy, so an inbound trace is continued whatever
        // the policy says about rooting.
        let root_endpoint = ArtilleryRootEndpoint::try_borrow_from(state).and_then(|e| e.0);
        let continued = context_bytes.as_deref().and_then(|bytes| {
            let identities = caller_identities(state, attach_caller_identities_enabled());
            self.continued_trace(bytes, identities)
        });
        let end_with_body = continued.is_some() && request_block_covers_response();
        if end_with_body
            && let Some(guard) = &continued
            && let Some(path) = client_request_path(state)
        {
            guard.name_request_block(path);
        }
        let guard = continued.or_else(|| start_trace(self.fb, ROOT_OPERATION_NAME, root_endpoint?));

        #[cfg(fbcode_build)]
        if let Some(bytes) = &context_bytes
            && justknobs::eval(
                "scm/artillery:handle_http_requests_with_rctx",
                None,
                Some("bridge_agent_id"),
            )
            && let Ok(context) =
                fbthrift::compact_protocol::deserialize::<ArtilleryPropagatedContext, _, _>(
                    bytes.as_slice(),
                )
            && let Some(agent_id) = context.agent_id.filter(|id| (1..=256).contains(&id.len()))
        {
            request_data::agent_id::set_if_absent(&agent_id);
        }

        if let Some(guard) = guard {
            state.put(ArtilleryTraceGuardState {
                guard,
                end_with_body,
            });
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
    use std::collections::HashMap;
    use std::pin::Pin;

    use artillery_http_ext::current_trace_id;
    use context_prop_const::ContextpropCore::ArtilleryPropagatedContextType;
    use futures::FutureExt;
    use futures::executor::block_on;
    use futures::future;
    use gotham::handler::Handler;
    use gotham::handler::HandlerFuture;
    use http::HeaderValue;
    use http::Request;
    use http_body_util::BodyExt;
    use justknobs::test_helpers::JustKnobsInMemory;
    use justknobs::test_helpers::KnobVal;
    use justknobs::test_helpers::with_just_knobs;
    use mononoke_macros::mononoke;
    use request_context_ext::with_fresh_request_context;

    use super::*;
    use crate::handler::MononokeHttpHandler;
    use crate::handler::MononokeHttpHandlerBuilder;

    const AGENT: &str = "AGENT:claude_code";

    #[derive(Clone)]
    struct Echo;

    impl Handler for Echo {
        fn handle(self, state: State) -> Pin<Box<HandlerFuture>> {
            let mut response = Response::new(Body::default());
            if let Some(agent_id) = request_data::agent_id::get() {
                let value = agent_id.parse().expect("agent id should be a header value");
                response.headers_mut().insert("agent-id", value);
            }
            if current_trace_id().is_some() {
                let value = HeaderValue::from_static("1");
                response.headers_mut().insert("traced", value);
            }
            future::ready(Ok((state, response))).boxed()
        }
    }

    struct PresetAgentId;

    #[async_trait::async_trait]
    impl Middleware for PresetAgentId {
        async fn inbound(&self, _state: &mut State) -> Option<Response<Body>> {
            request_data::agent_id::set("AGENT:attested");
            None
        }
    }

    fn apc(agent_id: Option<&str>) -> String {
        let context = ArtilleryPropagatedContext {
            trace_id: 1,
            edge_id: 2,
            r#type: ArtilleryPropagatedContextType::Continuation,
            agent_id: agent_id.map(str::to_owned),
            ..Default::default()
        };
        STANDARD.encode(fbthrift::compact_protocol::serialize(&context))
    }

    fn state(header: Option<&str>) -> State {
        let mut request = Request::new(Body::default());
        if let Some(header) = header {
            let value = header
                .parse()
                .expect("test header should be a header value");
            request
                .headers_mut()
                .insert(ARTILLERY_TRACE_IDS_HEADER, value);
        }
        State::from_request(request, "127.0.0.1:0".parse().expect("valid address"))
    }

    fn knobs(on: bool) -> JustKnobsInMemory {
        knobs_with_block_covering_response(on, false)
    }

    fn knobs_with_block_covering_response(on: bool, covers: bool) -> JustKnobsInMemory {
        JustKnobsInMemory::new(HashMap::from([
            (
                "scm/artillery:handle_http_requests_with_rctx".to_owned(),
                KnobVal::Bool(on),
            ),
            (
                "scm/artillery:request_block_covers_response".to_owned(),
                KnobVal::Bool(covers),
            ),
            (
                "scm/artillery:attach_http_caller_identities".to_owned(),
                KnobVal::Bool(false),
            ),
        ]))
    }

    fn handle(
        fb: FacebookInit,
        header: Option<&str>,
        builder: MononokeHttpHandlerBuilder,
    ) -> (Option<String>, bool) {
        handle_with_knobs(fb, header, builder, knobs(true))
    }

    fn handle_with_knobs(
        fb: FacebookInit,
        header: Option<&str>,
        builder: MononokeHttpHandlerBuilder,
        knobs: JustKnobsInMemory,
    ) -> (Option<String>, bool) {
        let handler = builder.add(ArtilleryMiddleware::new(fb)).build(Echo);
        let Ok((_, mut response)) =
            with_just_knobs(knobs, || block_on(handler.handle(state(header))))
        else {
            panic!("handler should succeed");
        };
        let body = block_on(response.body_mut().collect())
            .expect("the response body should be readable")
            .to_bytes();
        assert!(body.is_empty(), "Echo sends an empty body");
        let agent_id = response
            .headers()
            .get("agent-id")
            .map(|value| value.to_str().expect("agent id should be ASCII").to_owned());
        (agent_id, response.headers().contains_key("traced"))
    }

    #[mononoke::fbinit_test]
    fn agent_id_is_set_only_when_1_to_256_bytes(fb: FacebookInit) {
        let cases = [
            (None, None),
            (Some(apc(None)), None),
            (Some(apc(Some(""))), None),
            (Some(apc(Some("a"))), Some("a".to_owned())),
            (Some(apc(Some(&"a".repeat(256)))), Some("a".repeat(256))),
            (Some(apc(Some(&"a".repeat(257)))), None),
            (Some("%".to_owned()), None),
            (Some(STANDARD.encode([0xffu8])), None),
        ];
        for (header, expected) in cases {
            let builder = MononokeHttpHandler::builder();
            assert_eq!(handle(fb, header.as_deref(), builder).0, expected);
        }
    }

    #[mononoke::fbinit_test]
    fn a_request_block_covering_the_response_keeps_the_response(fb: FacebookInit) {
        for (header, traced) in [(Some(apc(Some(AGENT))), true), (None, false)] {
            for covers in [false, true] {
                let seen = handle_with_knobs(
                    fb,
                    header.as_deref(),
                    MononokeHttpHandler::builder(),
                    knobs_with_block_covering_response(true, covers),
                );
                assert_eq!(
                    seen,
                    (header.as_ref().map(|_| AGENT.to_owned()), traced),
                    "the knob changes only when the request block ends"
                );
            }
        }
    }

    #[mononoke::fbinit_test]
    fn existing_agent_id_is_not_overwritten(fb: FacebookInit) {
        let builder = MononokeHttpHandler::builder().add(PresetAgentId);
        let (agent_id, _) = handle(fb, Some(&apc(Some(AGENT))), builder);
        assert_eq!(agent_id.as_deref(), Some("AGENT:attested"));
    }

    #[mononoke::fbinit_test]
    fn bridge_gate_off_leaves_agent_id_unset(fb: FacebookInit) {
        let bridged = |tracing, on| {
            let mut s = state(Some(&apc(Some(AGENT))));
            s.put(ArtilleryTracingEnabled(tracing));
            with_just_knobs(knobs(on), || {
                block_on(with_fresh_request_context(async move {
                    ArtilleryMiddleware::new(fb).inbound(&mut s).await;
                    request_data::agent_id::get()
                }))
            })
        };
        assert_eq!(bridged(true, true).as_deref(), Some(AGENT));
        assert_eq!(bridged(true, false), None);
        assert_eq!(bridged(false, true), None);
    }

    #[mononoke::fbinit_test]
    fn agent_id_is_set_for_its_request_only(fb: FacebookInit) {
        let uncontinuable = ArtilleryPropagatedContext {
            agent_id: Some(AGENT.to_owned()),
            ..Default::default()
        };
        let uncontinuable = STANDARD.encode(fbthrift::compact_protocol::serialize(&uncontinuable));
        for (header, traced) in [(apc(Some(AGENT)), true), (uncontinuable, false)] {
            let seen = handle(fb, Some(&header), MononokeHttpHandler::builder());
            assert_eq!(seen, (Some(AGENT.to_owned()), traced));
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

    fn two_chunk_response() -> Response<Body> {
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
    use gotham::helpers::http::Body;
    use http::Request;
    use metadata::Metadata;
    use mononoke_macros::mononoke;
    use permission_checker::MononokeIdentity;

    use super::*;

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

        assert_eq!(caller_identities(&state, true), Some(&identities));
    }

    #[mononoke::test]
    fn attaches_nothing_when_the_knob_is_off() {
        let state = state_with(MononokeIdentitySet::from([
            MononokeIdentity::from_legacy_type_data("USER", "alice"),
        ]));

        assert_eq!(caller_identities(&state, false), None);
    }

    #[mononoke::test]
    fn attaches_nothing_without_metadata() {
        let state = State::from_request(
            Request::new(Body::default()),
            "127.0.0.1:0".parse().expect("valid socket address"),
        );

        assert_eq!(caller_identities(&state, true), None);
    }
}
