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

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::Mutex;

use rpc_metadata::ResponseRpcMetadata;

use crate::any_exception::AnyException;
use crate::compress::Codec;
use crate::error::ErrorFrame;
use crate::transport::rocket::metadata::LOAD_HEADERS;

/// Response observation beyond the payload.
///
/// C++ fills a `THeader` the caller already holds (see
/// `RpcMetadataUtil.cpp:263-315`). `fbthrift::Transport::call` returns nothing
/// but the payload buffer. The observation is handed over through
/// [`RpcOptions::observe_response`] instead.
///
/// [`RpcOptions::observe_response`]: crate::RpcOptions::observe_response
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResponseObservation {
    headers: BTreeMap<String, String>,
    load: Option<i64>,
    secondary_load: Option<i64>,
    stopper_metric: Option<i64>,
    gr_load: Option<i64>,
    gr_secondary_load: Option<i64>,
    gr_health: Option<i64>,
    queueing_time_ms: Option<i32>,
    queue_timeout_ms: Option<i32>,
    framework_metadata: Option<Vec<u8>>,
    compression: Option<Codec>,
    any_exception: Option<AnyException>,
    error_frame: Option<ErrorFrame>,
}

impl ResponseObservation {
    pub(crate) fn of(metadata: &ResponseRpcMetadata) -> Self {
        let mut headers: BTreeMap<String, String> = metadata
            .otherMetadata
            .iter()
            .flatten()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();

        // The six load counters arrive in fields of their own and C++ puts each
        // one *back* into the read-header map under the same `QUERY_*` key the
        // request asked with, on top of whatever `otherMetadata` already held
        // (`RpcMetadataUtil.cpp:265-307`).
        let counters = [
            metadata.load,
            metadata.secondaryLoad,
            metadata.stopperMetric,
            metadata.grLoad,
            metadata.grSecondaryLoad,
            metadata.grHealth,
        ];
        for (key, value) in LOAD_HEADERS.iter().zip(counters) {
            if let Some(value) = value {
                headers.insert((*key).to_owned(), value.to_string());
            }
        }

        ResponseObservation {
            headers,
            load: metadata.load,
            secondary_load: metadata.secondaryLoad,
            stopper_metric: metadata.stopperMetric,
            gr_load: metadata.grLoad,
            gr_secondary_load: metadata.grSecondaryLoad,
            gr_health: metadata.grHealth,
            queueing_time_ms: metadata.queueMetadata.as_ref().map(|q| q.queueingTimeMs),
            queue_timeout_ms: metadata
                .queueMetadata
                .as_ref()
                .and_then(|q| q.queueTimeoutMs),
            framework_metadata: metadata.frameworkMetadata.clone(),
            compression: metadata.compression.and_then(Codec::from_algorithm),
            // Rocket carries it in the payload, which is only decoded once the
            // reply has been checked. See [`ResponseHandle::record_any_exception`].
            any_exception: None,
            error_frame: None,
        }
    }

    /// The same observation taken off a `THeader` reply, where there are no typed
    /// fields to read: everything the server said arrives as an info header.
    ///
    /// So the load counters travel the other way round from rocket. C++ writes
    /// them straight into the header map (`Cpp2Connection.cpp:264-319`) and
    /// they are lifted back out into the typed accessors here, which keeps
    /// [`Self::load`] and friends answering the same question on both
    /// transports. A value the server wrote that will not parse as an integer
    /// stays readable as a header and reads as `None` as a counter. An any
    /// exception is lifted out the same way.
    pub(crate) fn of_headers(headers: BTreeMap<String, String>) -> Self {
        let counter = |key: &str| headers.get(key).and_then(|value| value.parse().ok());
        ResponseObservation {
            any_exception: AnyException::from_headers(&headers),
            load: counter(LOAD_HEADERS[0]),
            secondary_load: counter(LOAD_HEADERS[1]),
            stopper_metric: counter(LOAD_HEADERS[2]),
            gr_load: counter(LOAD_HEADERS[3]),
            gr_secondary_load: counter(LOAD_HEADERS[4]),
            gr_health: counter(LOAD_HEADERS[5]),
            queueing_time_ms: None,
            queue_timeout_ms: None,
            framework_metadata: None,
            // THeader names its compression in the frame's transform list
            // rather than in a header, and the driver has already undone it by
            // the time a reply reaches here.
            compression: None,
            error_frame: None,
            headers,
        }
    }

    #[must_use]
    pub fn headers(&self) -> &BTreeMap<String, String> {
        &self.headers
    }

    pub fn header(&self, key: &str) -> Option<&str> {
        self.headers.get(key).map(String::as_str)
    }

    #[must_use]
    pub fn load(&self) -> Option<i64> {
        self.load
    }

    #[must_use]
    pub fn secondary_load(&self) -> Option<i64> {
        self.secondary_load
    }

    #[must_use]
    pub fn stopper_metric(&self) -> Option<i64> {
        self.stopper_metric
    }

    #[must_use]
    pub fn gr_load(&self) -> Option<i64> {
        self.gr_load
    }

    #[must_use]
    pub fn gr_secondary_load(&self) -> Option<i64> {
        self.gr_secondary_load
    }

    #[must_use]
    pub fn gr_health(&self) -> Option<i64> {
        self.gr_health
    }

    #[must_use]
    pub fn queueing_time_ms(&self) -> Option<i32> {
        self.queueing_time_ms
    }

    #[must_use]
    pub fn queue_timeout_ms(&self) -> Option<i32> {
        self.queue_timeout_ms
    }

    /// The reply's compact-serialized `ThriftFrameworkMetadata`, undecoded for
    /// the same reason the request side takes bytes. See
    /// [`RpcOptionsBuilder::framework_metadata`].
    ///
    /// [`RpcOptionsBuilder::framework_metadata`]: crate::RpcOptionsBuilder::framework_metadata
    #[must_use]
    pub fn framework_metadata(&self) -> Option<&[u8]> {
        self.framework_metadata.as_deref()
    }

    #[must_use]
    pub fn compression(&self) -> Option<&Codec> {
        self.compression.as_ref()
    }

    /// The exception the server sent inside a Thrift `Any`.. The call itself
    /// fails with an `ApplicationException` carrying the exception's message.
    #[must_use]
    pub fn any_exception(&self) -> Option<&AnyException> {
        self.any_exception.as_ref()
    }

    /// The rocket ERROR frame we received instead of a response. The call
    /// itself fails with the middling `TApplicationException` with no code.
    #[must_use]
    pub fn error_frame(&self) -> Option<&ErrorFrame> {
        self.error_frame.as_ref()
    }
}

/// Where a reply's file descriptors are left, for a caller that asked for
/// them with [`RpcOptionsBuilder::receive_fds`].
///
/// Kept apart from [`ResponseHandle`] because an open descriptor is not
/// copyable and an observation is: handing one out twice would either close it
/// under the first caller or leak it. C++ splits it the same way, putting
/// received descriptors on `THeader::fds` rather than in the response metadata
/// a caller reads (`RocketClientChannelBase.cpp:851-854`).
///
/// A reply that carries descriptors nobody asked for has them closed, which is
/// also what C++ does: an unclaimed `folly::File` is destroyed with the header
/// that held it.
///
/// [`RpcOptionsBuilder::receive_fds`]: crate::RpcOptionsBuilder::receive_fds
#[derive(Clone, Debug, Default)]
pub struct FdHandle(Arc<Mutex<Vec<crate::transport::fds::Fd>>>);

impl FdHandle {
    pub(crate) fn record(&self, fds: Vec<crate::transport::fds::Fd>) {
        if let Ok(mut held) = self.0.lock() {
            *held = fds;
        }
    }

    #[must_use]
    pub fn take(&self) -> Vec<crate::transport::fds::Fd> {
        self.0
            .lock()
            .map_or_default(|mut held| std::mem::take(&mut *held))
    }
}

/// Where one call's [`ResponseObservation`] will be left. Handed to
/// [`RpcOptionsBuilder::observe_response`] before the call and read after it.
///
/// [`RpcOptionsBuilder::observe_response`]: crate::RpcOptionsBuilder::observe_response
#[derive(Clone, Debug, Default)]
pub struct ResponseHandle(Arc<Mutex<Option<ResponseObservation>>>);

impl ResponseHandle {
    pub(crate) fn record(&self, metadata: &ResponseRpcMetadata) {
        if let Ok(mut held) = self.0.lock() {
            *held = Some(ResponseObservation::of(metadata));
        }
    }

    pub(crate) fn record_headers(&self, headers: BTreeMap<String, String>) {
        if let Ok(mut held) = self.0.lock() {
            *held = Some(ResponseObservation::of_headers(headers));
        }
    }

    /// Adds rocket's any exception to the observation [`Self::record`] left.
    pub(crate) fn record_any_exception(&self, any_exception: AnyException) {
        if let Ok(mut held) = self.0.lock()
            && let Some(observation) = held.as_mut()
        {
            observation.any_exception = Some(any_exception);
        }
    }

    pub(crate) fn record_error_frame(&self, frame: ErrorFrame) {
        if let Ok(mut held) = self.0.lock() {
            *held = Some(ResponseObservation {
                error_frame: Some(frame),
                ..ResponseObservation::default()
            });
        }
    }

    #[must_use]
    pub fn observation(&self) -> Option<ResponseObservation> {
        self.0.lock().ok()?.clone()
    }
}

#[cfg(test)]
mod tests {
    use rpc_metadata::QueueMetadata;

    use super::*;

    fn metadata() -> ResponseRpcMetadata {
        ResponseRpcMetadata {
            otherMetadata: Some(
                [("x-answer".to_owned(), "42".to_owned())]
                    .into_iter()
                    .collect(),
            ),
            load: Some(7),
            grHealth: Some(99),
            queueMetadata: Some(QueueMetadata {
                queueingTimeMs: 3,
                queueTimeoutMs: Some(1000),
                ..Default::default()
            }),
            frameworkMetadata: Some(vec![1, 2, 3]),
            ..Default::default()
        }
    }

    #[test]
    fn response_headers_survive() {
        let observed = ResponseObservation::of(&metadata());
        assert_eq!(observed.header("x-answer"), Some("42"));
    }

    #[test]
    fn load_counters_are_readable_as_fields_and_as_headers() {
        let observed = ResponseObservation::of(&metadata());
        assert_eq!(observed.load(), Some(7));
        assert_eq!(observed.header("load"), Some("7"));
        assert_eq!(observed.gr_health(), Some(99));
        assert_eq!(observed.header("gr_health"), Some("99"));
        assert_eq!(observed.secondary_load(), None);
        assert_eq!(observed.header("secondary_load"), None);
    }

    #[test]
    fn the_load_field_wins_over_a_header_of_the_same_name() {
        let mut metadata = metadata();
        metadata.otherMetadata = Some([("load".to_owned(), "from-the-map".to_owned())].into());
        let observed = ResponseObservation::of(&metadata);
        assert_eq!(observed.header("load"), Some("7"));
    }

    #[test]
    fn queue_and_framework_metadata_come_through() {
        let observed = ResponseObservation::of(&metadata());
        assert_eq!(observed.queueing_time_ms(), Some(3));
        assert_eq!(observed.queue_timeout_ms(), Some(1000));
        assert_eq!(observed.framework_metadata(), Some(&[1, 2, 3][..]));
    }

    #[test]
    fn an_empty_reply_observes_nothing() {
        let observed = ResponseObservation::of(&ResponseRpcMetadata::default());
        assert!(observed.headers().is_empty());
        assert_eq!(observed.load(), None);
        assert_eq!(observed.framework_metadata(), None);
    }

    fn forwarded_headers() -> BTreeMap<String, String> {
        [
            ("anyex".to_owned(), "eA==".to_owned()),
            (
                "anyext".to_owned(),
                "facebook.com/thrift/test/Forwarded".to_owned(),
            ),
        ]
        .into()
    }

    #[test]
    fn a_theader_reply_lifts_its_any_exception_out_of_the_headers() {
        let observed = ResponseObservation::of_headers(forwarded_headers());
        let any = observed.any_exception().expect("lifted");
        assert_eq!(any.type_uri(), Some("facebook.com/thrift/test/Forwarded"));
        assert_eq!(any.any().data, b"x");
        assert_eq!(
            observed.header("anyext"),
            Some("facebook.com/thrift/test/Forwarded"),
            "the headers stay readable as they arrived"
        );
        assert_eq!(
            ResponseObservation::of_headers(BTreeMap::new()).any_exception(),
            None
        );
    }

    #[test]
    fn a_rocket_any_exception_joins_the_observation_already_recorded() {
        let any = AnyException::from_headers(&forwarded_headers()).expect("any");
        let handle = ResponseHandle::default();
        handle.record_any_exception(any.clone());
        assert_eq!(handle.observation(), None, "there is nothing to join yet");

        handle.record(&metadata());
        handle.record_any_exception(any.clone());
        let observed = handle.observation().expect("observed");
        assert_eq!(observed.any_exception(), Some(&any));
        assert_eq!(observed.load(), Some(7), "and the rest is still there");
    }

    #[test]
    fn a_handle_is_empty_until_a_reply_lands() {
        let handle = ResponseHandle::default();
        assert_eq!(handle.observation(), None);
        handle.record(&metadata());
        assert_eq!(handle.observation().and_then(|o| o.load()), Some(7));
    }
}
