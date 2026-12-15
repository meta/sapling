/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

use std::ffi::CStr;
use std::fmt::Debug;
use std::io::Cursor;
use std::sync::Arc;
use std::sync::Mutex;

use async_trait::async_trait;
use fbthrift::ApplicationException;
use fbthrift::ApplicationExceptionErrorCode;
use fbthrift::BinaryProtocol;
use fbthrift::DummyRequestContext;
use fbthrift::FramingDecoded;
use fbthrift::FramingEncodedFinal;
use fbthrift::MessageType;
use fbthrift::Protocol;
use fbthrift::ProtocolID;
use fbthrift::ProtocolWriter;
use fbthrift::ReplyState;
use fbthrift::SerializedStreamElement;
use fbthrift::ThriftService;
use fbthrift::builtin_types::Bytes;
use futures::executor::block_on;
use futures::stream;
use futures::stream::BoxStream;
use thrift_test::ClientFault;
use thrift_test::ServerFault;
use thrift_test::UnclassifiedFault;
use thrift_test_services::Faults;
use thrift_test_services::FaultsProcessor;
use thrift_test_services::errors::faults::ApplicationFaultExn;
use thrift_test_services::errors::faults::ClientFaultExn;
use thrift_test_services::errors::faults::PanicsExn;
use thrift_test_services::errors::faults::ServerFaultExn;
use thrift_test_services::errors::faults::UnclassifiedFaultExn;
use tracing::Event;
use tracing::Level;
use tracing::Subscriber;
use tracing::field::Field;
use tracing::field::Visit;
use tracing_subscriber::Layer;
use tracing_subscriber::layer::Context;
use tracing_subscriber::layer::SubscriberExt;

type RequestContext = DummyRequestContext<CStr, <BinaryProtocol as Protocol>::Frame>;

struct DiscardReplies;

impl ReplyState<Bytes> for DiscardReplies {
    type RequestContext = RequestContext;

    fn send_reply(&self, _reply: FramingEncodedFinal<Bytes>) {}

    fn send_stream_reply(
        &self,
        _response: FramingEncodedFinal<Bytes>,
        _stream: Option<BoxStream<'static, SerializedStreamElement<FramingEncodedFinal<Bytes>>>>,
        _protocol_id: ProtocolID,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    fn send_sink_reply(
        &self,
        _first_response: FramingEncodedFinal<Bytes>,
        _buffer_size: u64,
        _chunk_timeout: std::time::Duration,
        _protocol_id: ProtocolID,
    ) -> (
        BoxStream<'static, Result<FramingDecoded<Bytes>, ApplicationException>>,
        impl FnOnce(SerializedStreamElement<FramingEncodedFinal<Bytes>>) + Send,
    ) {
        (Box::pin(stream::empty()), |_| {})
    }

    fn send_bidirectional_reply(
        &self,
        _first_response: FramingEncodedFinal<Bytes>,
        _stream: BoxStream<'static, SerializedStreamElement<FramingEncodedFinal<Bytes>>>,
        _protocol_id: ProtocolID,
    ) -> BoxStream<'static, Result<FramingDecoded<Bytes>, ApplicationException>> {
        Box::pin(stream::empty())
    }
}

struct Handler;

#[async_trait]
impl Faults for Handler {
    async fn client_fault(&self) -> Result<(), ClientFaultExn> {
        Err(ClientFaultExn::ex(ClientFault {
            message: "not found".to_owned(),
            ..Default::default()
        }))
    }

    async fn server_fault(&self) -> Result<(), ServerFaultExn> {
        Err(ServerFaultExn::ex(ServerFault {
            message: "backend down".to_owned(),
            ..Default::default()
        }))
    }

    async fn unclassified_fault(&self) -> Result<(), UnclassifiedFaultExn> {
        Err(UnclassifiedFaultExn::ex(UnclassifiedFault {
            message: "unknown".to_owned(),
            ..Default::default()
        }))
    }

    async fn application_fault(&self) -> Result<(), ApplicationFaultExn> {
        Err(ApplicationFaultExn::ApplicationException(
            ApplicationException::new(
                ApplicationExceptionErrorCode::InternalError,
                "oops".to_owned(),
            ),
        ))
    }

    async fn panics(&self) -> Result<(), PanicsExn> {
        panic!("handler panicked")
    }
}

/// Records the level of each event that names a `method` field, as the
/// generated server's success, exception and panic logs do.
#[derive(Clone, Default)]
struct MethodEvents(Arc<Mutex<Vec<(String, Level)>>>);

struct MethodField(Option<String>);

impl Visit for MethodField {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "method" {
            self.0 = Some(value.to_owned());
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        if field.name() == "method" && self.0.is_none() {
            self.0 = Some(format!("{value:?}").trim_matches('"').to_owned());
        }
    }
}

impl<S: Subscriber> Layer<S> for MethodEvents {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let mut method = MethodField(None);
        event.record(&mut method);
        if let Some(method) = method.0 {
            self.0
                .lock()
                .expect("lock should not be poisoned")
                .push((method, *event.metadata().level()));
        }
    }
}

/// Calls `method` on the generated processor and returns the levels it logged
/// for that method, excluding TRACE.
fn logged_levels(method: &str) -> Vec<Level> {
    let events = MethodEvents::default();
    let subscriber = tracing_subscriber::registry().with(events.clone());
    let processor =
        FaultsProcessor::<BinaryProtocol, _, RequestContext, DiscardReplies>::new(Handler);
    let request = fbthrift::serialize!(BinaryProtocol, |p| {
        p.write_message_begin(method, MessageType::Call, 0);
        p.write_struct_begin("args");
        p.write_field_stop();
        p.write_struct_end();
        p.write_message_end();
    });

    tracing::subscriber::with_default(subscriber, || {
        block_on(processor.call(
            Cursor::new(request),
            &RequestContext::new(),
            Arc::new(DiscardReplies),
        ))
        .expect("the processor should reply with the exception, not fail the call");
    });

    let full_name = format!("Faults.{method}");
    events
        .0
        .lock()
        .expect("lock should not be poisoned")
        .iter()
        .filter(|(m, level)| *m == full_name && *level != Level::TRACE)
        .map(|(_, level)| *level)
        .collect()
}

#[test]
fn client_blamed_declared_exception_logs_warn() {
    assert_eq!(logged_levels("client_fault"), vec![Level::WARN]);
}

#[test]
fn server_blamed_declared_exception_logs_error() {
    assert_eq!(logged_levels("server_fault"), vec![Level::ERROR]);
}

#[test]
fn unclassified_declared_exception_logs_error() {
    assert_eq!(logged_levels("unclassified_fault"), vec![Level::ERROR]);
}

#[test]
fn application_exception_logs_error() {
    assert_eq!(logged_levels("application_fault"), vec![Level::ERROR]);
}

#[test]
fn handler_panic_logs_error() {
    assert_eq!(logged_levels("panics"), vec![Level::ERROR]);
}
