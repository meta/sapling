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

use bytes::Bytes;
use fbthrift::ApplicationException;
use fbthrift::ApplicationExceptionErrorCode;
use fbthrift::Deserialize;
use fbthrift::ProtocolID;
use fbthrift::Serialize;
use fbthrift::binary_protocol::BinaryProtocol;
use fbthrift::binary_protocol::BinaryProtocolDeserializer;
use fbthrift::compact_protocol::CompactProtocol;
use fbthrift::compact_protocol::CompactProtocolDeserializer;
use rpc_metadata::ClientMetadata;
use rpc_metadata::CompressionAlgorithm;
use rpc_metadata::CompressionConfig;
use rpc_metadata::InteractionCreate;
use rpc_metadata::PayloadDeclaredExceptionMetadata;
use rpc_metadata::PayloadExceptionMetadata;
use rpc_metadata::PayloadExceptionMetadataBase;
use rpc_metadata::PayloadMetadata;
use rpc_metadata::PayloadResponseMetadata;
use rpc_metadata::ProtocolId as WireProtocolId;
use rpc_metadata::RequestRpcMetadata;
use rpc_metadata::RequestSetupMetadata;
use rpc_metadata::ResponseRpcError;
use rpc_metadata::ResponseRpcErrorCode;
use rpc_metadata::ResponseRpcMetadata;
use rpc_metadata::RpcKind;
use rpc_metadata::RpcPriority;
use rpc_metadata::StreamPayloadMetadata;
use rpc_metadata::StreamRpcError;
use rpc_metadata::StreamRpcErrorCode;

use crate::checksum;
use crate::compress;
use crate::compress::Negotiated;
use crate::compress::ServerSupport;
use crate::error::ThriftError;
use crate::interface_kind::InterfaceKind;
use crate::rpc_options::Checksum;
use crate::rpc_options::Priority;
use crate::rpc_options::RpcOptions;
use crate::transport::rocket::connection::RequestMetadata;

pub(crate) const ROCKET_PROTOCOL_KEY: u32 = rpc_metadata::consts::kRocketProtocolKey as u32;
pub(crate) const CLIENT_MIN_VERSION: i32 = 8;
pub(crate) const CLIENT_MAX_VERSION: i32 = 10;

/// See `makeRequestRpcMetadata` (`RpcMetadataUtil.cpp:168-207`).
const LOAD_HEADER: &str = "load";
const SECONDARY_LOAD_HEADER: &str = "secondary_load";
const STOPPER_METRIC_HEADER: &str = "stopper_metric";
const GR_LOAD_HEADER: &str = "gr_load";
const GR_SECONDARY_LOAD_HEADER: &str = "gr_secondary_load";
const GR_HEALTH_HEADER: &str = "gr_health";

pub(crate) const LOAD_HEADERS: [&str; 6] = [
    LOAD_HEADER,
    SECONDARY_LOAD_HEADER,
    STOPPER_METRIC_HEADER,
    GR_LOAD_HEADER,
    GR_SECONDARY_LOAD_HEADER,
    GR_HEALTH_HEADER,
];

pub(crate) struct RequestSpec<'a> {
    pub(crate) method_name: &'a str,
    pub(crate) protocol: ProtocolID,
    pub(crate) kind: RpcKind,
    pub(crate) options: &'a RpcOptions,
    pub(crate) data: &'a [u8],
    pub(crate) default_timeout: Option<std::time::Duration>,
    pub(crate) interaction_id: Option<i64>,
    pub(crate) interaction_create: Option<InteractionCreate>,
    pub(crate) compression: Option<Negotiated>,
}

pub(crate) fn wire_protocol(protocol: ProtocolID) -> Result<WireProtocolId, ThriftError> {
    match protocol {
        ProtocolID::BinaryProtocol => Ok(WireProtocolId::BINARY),
        ProtocolID::CompactProtocol => Ok(WireProtocolId::COMPACT),
        other => Err(ThriftError::Protocol(format!(
            "rocket carries binary or compact only, not {other:?}"
        ))),
    }
}

pub(crate) fn make_request_metadata(
    spec: RequestSpec<'_>,
) -> Result<RequestRpcMetadata, ThriftError> {
    let options = spec.options;
    let mut metadata = RequestRpcMetadata {
        protocol: Some(wire_protocol(spec.protocol)?),
        name: Some(spec.method_name.to_owned()),
        kind: Some(spec.kind),
        ..Default::default()
    };

    if !options.client_only_timeouts.unwrap_or_default() {
        if let Some(timeout) = options.timeout.or(spec.default_timeout) {
            metadata.clientTimeoutMs = Some(clamp_millis(timeout));
        }
        if let Some(queue_timeout) = options.queue_timeout {
            metadata.queueTimeoutMs = Some(clamp_millis(queue_timeout));
        }
    }

    if let Some(priority) = options.priority {
        metadata.priority = Some(match priority {
            Priority::HighImportant => RpcPriority::HIGH_IMPORTANT,
            Priority::High => RpcPriority::HIGH,
            Priority::Important => RpcPriority::IMPORTANT,
            Priority::Normal => RpcPriority::NORMAL,
            Priority::BestEffort => RpcPriority::BEST_EFFORT,
        });
    }

    metadata.checksum = checksum::compute(options.checksum.unwrap_or_default(), spec.data);
    if options.checksum == Some(Checksum::ServerOnlyCrc32) {
        metadata.crc32c = Some(checksum::scalar(spec.data));
    }

    let mut other: BTreeMap<String, String> = options.write_headers.clone();
    metadata.loadMetric = other.remove(LOAD_HEADER);
    metadata.secondaryLoadMetric = other.remove(SECONDARY_LOAD_HEADER);
    metadata.stopperMetric = other.remove(STOPPER_METRIC_HEADER);
    metadata.grLoadMetric = other.remove(GR_LOAD_HEADER);
    metadata.grSecondaryLoadMetric = other.remove(GR_SECONDARY_LOAD_HEADER);
    metadata.grHealthMetric = other.remove(GR_HEALTH_HEADER);
    if !other.is_empty() {
        metadata.otherMetadata = Some(other.into_iter().collect());
    }

    metadata.clientId.clone_from(&options.client_id);
    metadata
        .serviceTraceMeta
        .clone_from(&options.service_trace_meta);
    metadata.tenantId.clone_from(&options.tenant_id);
    metadata
        .frameworkMetadata
        .clone_from(&options.framework_metadata);

    if let Some(compression) = spec.compression {
        metadata.compression = compression.algorithm;
        metadata.compressionConfig = Some(CompressionConfig {
            codecConfig: Some(compression.codec.to_wire()),
            compressionSizeLimit: compression.size_limit,
            ..Default::default()
        });
    }

    match (spec.interaction_id, spec.interaction_create) {
        (_, Some(create)) => metadata.interactionCreate = Some(create),
        (Some(id), None) => metadata.interactionId = Some(id),
        (None, None) => {}
    }

    Ok(metadata)
}

pub(crate) struct Request {
    pub(crate) method_name: String,
    pub(crate) protocol: ProtocolID,
    pub(crate) kind: RpcKind,
    pub(crate) options: RpcOptions,
    pub(crate) data: Bytes,
    pub(crate) default_timeout: Option<std::time::Duration>,
    pub(crate) server: ServerSupport,
    pub(crate) metadata_binary: bool,
}

impl Request {
    /// The request's own config, or the channel's (`HeaderChannel.cpp:68-70`),
    /// resolved against what the peer said it can decode.
    pub(crate) fn compression(&self) -> Option<Negotiated> {
        let config = self.options.compression.as_ref()?;
        Some(compress::negotiate(config, self.server, self.data.len()))
    }

    pub(crate) fn build(
        &self,
        interaction_id: Option<i64>,
        interaction_create: Option<InteractionCreate>,
    ) -> Result<(RequestMetadata, Bytes), ThriftError> {
        let compression = self.compression();
        let metadata = make_request_metadata(RequestSpec {
            method_name: &self.method_name,
            protocol: self.protocol,
            kind: self.kind,
            options: &self.options,
            data: &self.data,
            default_timeout: self.default_timeout,
            interaction_id,
            interaction_create,
            compression: compression.clone(),
        })?;
        let metadata = match &self.options.fds_to_send {
            None => RequestMetadata::Encoded(encode(&metadata, self.metadata_binary)),
            Some(fds) => RequestMetadata::WithFds {
                metadata: Box::new(metadata),
                fds: Arc::clone(fds),
            },
        };
        Ok((
            metadata,
            compress_data(compression.as_ref(), self.data.clone())?,
        ))
    }
}

/// Compress the arguments, once the metadata that announces it has been built.
/// The checksum in there covers the payload before compression, see
/// (`ChecksumPayloadSerializerStrategy.h:104-108`).
fn compress_data(compression: Option<&Negotiated>, data: Bytes) -> Result<Bytes, ThriftError> {
    match compression.and_then(|it| it.algorithm) {
        Some(algorithm) => compress::compress(algorithm, data),
        None => Ok(data),
    }
}

/// What rides with one item on a sink's sending half.
///
/// `payloadMetadata` is what tells an ordinary item from the declared exception
/// that ends the sink; there is no envelope on these payloads to carry the
/// distinction, and the server reads exactly this field
/// (`server/RocketSinkClientCallback.cpp:349-359`). The exception arm is left
/// empty: the type is already known from the method, and the payload is the
/// matching arm of its sink-error union.
pub(crate) fn sink_item_metadata(
    compression: Option<CompressionAlgorithm>,
    declared_exception: bool,
) -> StreamPayloadMetadata {
    StreamPayloadMetadata {
        compression,
        payloadMetadata: Some(if declared_exception {
            PayloadMetadata::exceptionMetadata(PayloadExceptionMetadataBase {
                metadata: Some(PayloadExceptionMetadata::declaredException(
                    PayloadDeclaredExceptionMetadata::default(),
                )),
                ..Default::default()
            })
        } else {
            PayloadMetadata::responseMetadata(PayloadResponseMetadata::default())
        }),
        ..Default::default()
    }
}

fn clamp_millis(duration: std::time::Duration) -> i32 {
    i32::try_from(duration.as_millis()).unwrap_or(i32::MAX)
}

pub(crate) fn make_setup_metadata(
    interface_kind: InterfaceKind,
    agent: &str,
    hostname: Option<String>,
) -> RequestSetupMetadata {
    RequestSetupMetadata {
        interfaceKind: match interface_kind {
            InterfaceKind::User => None,
            other => Some(other.to_wire()),
        },
        minVersion: Some(CLIENT_MIN_VERSION),
        maxVersion: Some(CLIENT_MAX_VERSION),
        clientMetadata: Some(ClientMetadata {
            agent: Some(agent.to_owned()),
            hostname,
            ..Default::default()
        }),
        ..Default::default()
    }
}

pub(crate) fn encode_setup_payload(metadata: &RequestSetupMetadata, binary: bool) -> Bytes {
    let body = encode(metadata, binary);
    let mut out = Vec::with_capacity(4 + body.len());
    out.extend_from_slice(&ROCKET_PROTOCOL_KEY.to_be_bytes());
    out.extend_from_slice(&body);
    Bytes::from(out)
}

pub(crate) fn encode<T>(value: &T, binary: bool) -> Bytes
where
    T: Serialize<<BinaryProtocol<Bytes> as fbthrift::Protocol>::Sizer>
        + Serialize<<BinaryProtocol<Bytes> as fbthrift::Protocol>::Serializer>
        + Serialize<<CompactProtocol<Bytes> as fbthrift::Protocol>::Sizer>
        + Serialize<<CompactProtocol<Bytes> as fbthrift::Protocol>::Serializer>,
{
    if binary {
        fbthrift::serialize!(BinaryProtocol<Bytes>, |p| value.rs_thrift_write(p))
    } else {
        fbthrift::serialize!(CompactProtocol<Bytes>, |p| value.rs_thrift_write(p))
    }
}

/// See `DefaultPayloadSerializerStrategy::unpackPayloadMetadata`
///
/// Takes the bytes rather than borrowing them because the deserializer reads
/// out of a `Cursor<Bytes>` either way: given a slice this had to copy one,
/// and every caller is holding a `Bytes` that already shares the frame.
pub(crate) fn decode<T>(bytes: Bytes, binary: bool) -> Result<T, ThriftError>
where
    T: Deserialize<BinaryProtocolDeserializer<std::io::Cursor<Bytes>>>
        + Deserialize<CompactProtocolDeserializer<std::io::Cursor<Bytes>>>,
{
    let declared = bytes.len();
    let cursor = std::io::Cursor::new(bytes);
    let (value, consumed) = if binary {
        let mut de = BinaryProtocolDeserializer::new(cursor);
        let value = T::rs_thrift_read(&mut de)
            .map_err(|error| ThriftError::Protocol(format!("bad binary metadata: {error:#}")))?;
        let consumed =
            <BinaryProtocol<Bytes> as fbthrift::Protocol>::into_buffer(de).position() as usize;
        (value, consumed)
    } else {
        let mut de = CompactProtocolDeserializer::new(cursor);
        let value = T::rs_thrift_read(&mut de)
            .map_err(|error| ThriftError::Protocol(format!("bad compact metadata: {error:#}")))?;
        let consumed =
            <CompactProtocol<Bytes> as fbthrift::Protocol>::into_buffer(de).position() as usize;
        (value, consumed)
    };
    if consumed != declared {
        return Err(
            crate::error::ProtocolError::MetadataSizeMismatch { declared, consumed }.into(),
        );
    }
    Ok(value)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Classified {
    /// Pass the payload through in a `T_REPLY` envelope. Declared exceptions
    /// land here too because they live as a field on the response struct.
    Reply,
    /// Discard the payload and send a serialized `TApplicationException` in a
    /// `T_EXCEPTION` envelope.
    Exception(ApplicationException),
    /// The same, but `processFirstResponse` returns it as an error rather than
    /// making the response of it.
    Rejected(ApplicationException),
}

/// Mirror of `processFirstResponse` in `RocketClientChannelBase.cpp`.
pub(crate) fn classify(metadata: &ResponseRpcMetadata) -> Classified {
    let Some(payload_metadata) = &metadata.payloadMetadata else {
        return Classified::Reply;
    };
    #[expect(
        clippy::match_wildcard_for_single_variants,
        reason = "C++ answers every other member the same way, including any added later"
    )]
    let base = match payload_metadata {
        PayloadMetadata::responseMetadata(_) => return Classified::Reply,
        PayloadMetadata::exceptionMetadata(base) => base,
        _ => {
            return Classified::Rejected(ApplicationException::new(
                ApplicationExceptionErrorCode::Unknown,
                "Invalid payload metadata type".to_owned(),
            ));
        }
    };
    let what = base.what_utf8.clone().unwrap_or_default();
    match &base.metadata {
        Some(PayloadExceptionMetadata::declaredException(_)) => Classified::Reply,
        // `anyException` lands here too. C++ fails the call with the same
        // message whether or not it decodes the `Any`
        // (`RocketClientChannelBase.cpp:309-345`). The exception inside goes
        // to the observation instead. See [`any_exception`].
        Some(_) => Classified::Exception(ApplicationException::new(
            ApplicationExceptionErrorCode::Unknown,
            what,
        )),
        None => Classified::Rejected(ApplicationException::new(
            ApplicationExceptionErrorCode::Unknown,
            "Missing payload exception metadata".to_owned(),
        )),
    }
}

/// Whether a first response is an exception sent inside a Thrift `Any`, and if
/// it is, whether a proxy forwarded it from the server behind it. C++ decides
/// the second by `proxiedPayloadMetadata` (`RocketClientChannelBase.cpp:258-259`).
///
/// Only a first response is looked at, as in C++: an `anyException` on a stream
/// chunk is an undeclared exception like any other.
pub(crate) fn any_exception(metadata: &ResponseRpcMetadata) -> Option<bool> {
    match &metadata.payloadMetadata {
        Some(PayloadMetadata::exceptionMetadata(PayloadExceptionMetadataBase {
            metadata: Some(PayloadExceptionMetadata::anyException(_)),
            ..
        })) => Some(metadata.proxiedPayloadMetadata.is_some()),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StreamClassified {
    Reply,
    DeclaredException,
    ApplicationException,
}

pub(crate) fn classify_stream(metadata: &StreamPayloadMetadata) -> StreamClassified {
    match &metadata.payloadMetadata {
        Some(PayloadMetadata::exceptionMetadata(base)) => match &base.metadata {
            Some(PayloadExceptionMetadata::declaredException(_)) => {
                StreamClassified::DeclaredException
            }
            _ => StreamClassified::ApplicationException,
        },
        _ => StreamClassified::Reply,
    }
}

/// An ERROR frame on a live stream carries a compact `StreamRpcError`, not the
/// `ResponseRpcError` a request-response gets, and C++ turns it into a
/// `TApplicationException` whose type comes from the stream code
/// (`GeneratedCodeHelper.h:1562-1580`).
pub(crate) fn classify_stream_error(error: &StreamRpcError) -> ApplicationException {
    let code = match error.code {
        Some(StreamRpcErrorCode::CREDIT_TIMEOUT | StreamRpcErrorCode::CHUNK_TIMEOUT) => {
            ApplicationExceptionErrorCode::Timeout
        }
        Some(StreamRpcErrorCode::SERVER_CLOSING_CONNECTION) => {
            ApplicationExceptionErrorCode::Interruption
        }
        _ => ApplicationExceptionErrorCode::Unknown,
    };
    ApplicationException::new(code, error.what_utf8.clone().unwrap_or_default())
}

/// What an undeclared stream exception says, which lives in the metadata
/// rather than the payload.
pub(crate) fn stream_exception_message(metadata: &StreamPayloadMetadata) -> String {
    match &metadata.payloadMetadata {
        Some(PayloadMetadata::exceptionMetadata(base)) => base.what_utf8.clone(),
        _ => None,
    }
    .unwrap_or_default()
}

/// Mirror of `decodeResponseError` in `RocketClientChannelBase.cpp`
pub(crate) fn classify_error(error: &ResponseRpcError) -> ApplicationException {
    let code = match error.code {
        Some(
            ResponseRpcErrorCode::OVERLOAD
            | ResponseRpcErrorCode::QUEUE_OVERLOADED
            | ResponseRpcErrorCode::SHUTDOWN
            | ResponseRpcErrorCode::APP_OVERLOAD
            | ResponseRpcErrorCode::TENANT_QUOTA_EXCEEDED
            | ResponseRpcErrorCode::INTERACTION_LOADSHEDDED
            | ResponseRpcErrorCode::INTERACTION_LOADSHEDDED_OVERLOAD
            | ResponseRpcErrorCode::INTERACTION_LOADSHEDDED_APP_OVERLOAD
            | ResponseRpcErrorCode::INTERACTION_LOADSHEDDED_QUEUE_TIMEOUT,
        ) => ApplicationExceptionErrorCode::Loadshedding,
        Some(ResponseRpcErrorCode::TASK_EXPIRED | ResponseRpcErrorCode::QUEUE_TIMEOUT) => {
            ApplicationExceptionErrorCode::Timeout
        }
        Some(ResponseRpcErrorCode::INJECTED_FAILURE) => {
            ApplicationExceptionErrorCode::InjectedFailure
        }
        Some(ResponseRpcErrorCode::REQUEST_PARSING_FAILURE) => {
            ApplicationExceptionErrorCode::UnsupportedClientType
        }
        Some(ResponseRpcErrorCode::RESPONSE_TOO_BIG) => {
            ApplicationExceptionErrorCode::InternalError
        }
        Some(
            ResponseRpcErrorCode::WRONG_RPC_KIND
            | ResponseRpcErrorCode::UNKNOWN_METHOD
            | ResponseRpcErrorCode::UNIMPLEMENTED_METHOD,
        ) => ApplicationExceptionErrorCode::UnknownMethod,
        Some(ResponseRpcErrorCode::CHECKSUM_MISMATCH) => {
            ApplicationExceptionErrorCode::ChecksumMismatch
        }
        Some(ResponseRpcErrorCode::INTERRUPTION) => ApplicationExceptionErrorCode::Interruption,
        _ => ApplicationExceptionErrorCode::Unknown,
    };
    ApplicationException::new(code, error.what_utf8.clone().unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use rpc_metadata::PayloadAnyExceptionMetadata;
    use rpc_metadata::PayloadAppUnknownExceptionMetdata;
    use rpc_metadata::PayloadDeclaredExceptionMetadata;
    use rpc_metadata::PayloadExceptionMetadataBase;
    use rpc_metadata::PayloadResponseMetadata;

    use super::*;

    fn options() -> RpcOptions {
        RpcOptions::default()
    }

    const PAYLOAD: &[u8] = b"serialized arguments";

    fn spec<'a>(method_name: &'a str, options: &'a RpcOptions) -> RequestSpec<'a> {
        RequestSpec {
            method_name,
            protocol: ProtocolID::CompactProtocol,
            kind: RpcKind::SINGLE_REQUEST_SINGLE_RESPONSE,
            options,
            data: PAYLOAD,
            default_timeout: None,
            interaction_id: None,
            interaction_create: None,
            compression: None,
        }
    }

    #[test]
    fn a_write_header_named_client_id_stays_in_other_metadata() {
        let options = RpcOptions::builder()
            .write_headers([
                ("client_id", "not-the-field"),
                ("tenant_id", "also-not"),
                ("service_trace_meta", "nor-this"),
            ])
            .build();
        let metadata = make_request_metadata(spec("Svc.method", &options)).expect("metadata");
        assert_eq!(metadata.clientId, None);
        assert_eq!(metadata.tenantId, None);
        assert_eq!(metadata.serviceTraceMeta, None);
        let other = metadata.otherMetadata.expect("other metadata");
        assert_eq!(
            other.get("client_id").map(String::as_str),
            Some("not-the-field")
        );
        assert_eq!(other.get("tenant_id").map(String::as_str), Some("also-not"));
        assert_eq!(
            other.get("service_trace_meta").map(String::as_str),
            Some("nor-this")
        );
    }

    #[test]
    fn the_identity_fields_fill_the_request_metadata() {
        let options = RpcOptions::builder()
            .client_id("cli")
            .tenant_id("tenant")
            .service_trace_meta("trace")
            .framework_metadata(vec![1, 2, 3])
            .build();
        let metadata = make_request_metadata(spec("Svc.method", &options)).expect("metadata");
        assert_eq!(metadata.clientId.as_deref(), Some("cli"));
        assert_eq!(metadata.tenantId.as_deref(), Some("tenant"));
        assert_eq!(metadata.serviceTraceMeta.as_deref(), Some("trace"));
        assert_eq!(metadata.frameworkMetadata, Some(vec![1, 2, 3]));
        assert_eq!(metadata.otherMetadata, None);
    }

    #[test]
    fn no_checksum_is_announced_unless_one_was_asked_for() {
        let metadata = make_request_metadata(spec("Svc.method", &options())).expect("metadata");
        assert_eq!(metadata.checksum, None);
        assert_eq!(metadata.crc32c, None);
    }

    #[test]
    fn a_requested_checksum_carries_a_real_value() {
        for (requested, expected) in [
            (Checksum::Crc32, rpc_metadata::ChecksumAlgorithm::CRC32),
            (Checksum::Xxh3_64, rpc_metadata::ChecksumAlgorithm::XXH3_64),
        ] {
            let options = RpcOptions::builder().checksum(requested).build();
            let metadata = make_request_metadata(spec("Svc.method", &options)).expect("metadata");
            let sent = metadata.checksum.expect("checksum");
            assert_eq!(sent.algorithm, expected);
            assert!(checksum::verify(&sent, PAYLOAD).is_none(), "{requested:?}");
            // The struct and the scalar are alternatives, not a pair.
            assert_eq!(metadata.crc32c, None, "{requested:?}");
        }
    }

    #[test]
    fn the_server_only_algorithm_fills_the_scalar_field_instead() {
        let options = RpcOptions::builder()
            .checksum(Checksum::ServerOnlyCrc32)
            .build();
        let metadata = make_request_metadata(spec("Svc.method", &options)).expect("metadata");
        assert_eq!(metadata.checksum, None);
        assert_eq!(metadata.crc32c, Some(checksum::scalar(PAYLOAD)));
    }

    #[test]
    fn sets_the_three_required_fields() {
        let options = options();
        let metadata = make_request_metadata(spec("Svc.method", &options)).expect("metadata");
        assert_eq!(metadata.protocol, Some(WireProtocolId::COMPACT));
        assert_eq!(metadata.name.as_deref(), Some("Svc.method"));
        assert_eq!(metadata.kind, Some(RpcKind::SINGLE_REQUEST_SINGLE_RESPONSE));
    }

    #[test]
    fn client_only_timeouts_suppresses_both_timeouts() {
        let timed = || {
            RpcOptions::builder()
                .timeout(Duration::from_millis(100))
                .queue_timeout(Duration::from_millis(50))
        };
        let options = timed().build();
        let metadata = make_request_metadata(spec("S.m", &options)).expect("metadata");
        assert_eq!(metadata.clientTimeoutMs, Some(100));
        assert_eq!(metadata.queueTimeoutMs, Some(50));

        let options = timed().client_only_timeouts(true).build();
        let metadata = make_request_metadata(spec("S.m", &options)).expect("metadata");
        assert_eq!(metadata.clientTimeoutMs, None);
        assert_eq!(metadata.queueTimeoutMs, None);
    }

    #[test]
    fn channel_timeout_is_the_default_client_timeout() {
        let options = options();
        let mut spec = spec("S.m", &options);
        spec.default_timeout = Some(std::time::Duration::from_millis(500));
        let metadata = make_request_metadata(spec).expect("metadata");
        assert_eq!(metadata.clientTimeoutMs, Some(500));
    }

    #[test]
    fn load_headers_are_lifted_out_of_other_metadata() {
        let options = RpcOptions::builder()
            .write_headers([
                ("load", "counter"),
                ("gr_health", "health"),
                ("custom", "value"),
            ])
            .build();
        let metadata = make_request_metadata(spec("S.m", &options)).expect("metadata");
        assert_eq!(metadata.loadMetric.as_deref(), Some("counter"));
        assert_eq!(metadata.grHealthMetric.as_deref(), Some("health"));
        let other = metadata.otherMetadata.expect("other metadata");
        assert_eq!(other.len(), 1);
        assert_eq!(other.get("custom").map(String::as_str), Some("value"));
    }

    #[test]
    fn no_other_metadata_when_every_header_was_lifted() {
        let options = RpcOptions::builder()
            .write_headers([("load", "counter")])
            .build();
        let metadata = make_request_metadata(spec("S.m", &options)).expect("metadata");
        assert_eq!(metadata.otherMetadata, None);
    }

    #[test]
    fn interaction_create_wins_over_interaction_id() {
        let options = options();
        let mut spec = spec("S.m", &options);
        spec.interaction_id = Some(7);
        spec.interaction_create = Some(InteractionCreate {
            interactionId: 7,
            interactionName: "Thing".to_owned(),
            ..Default::default()
        });
        let metadata = make_request_metadata(spec).expect("metadata");
        assert_eq!(metadata.interactionId, None);
        assert_eq!(metadata.interactionCreate.map(|c| c.interactionId), Some(7));
    }

    #[test]
    fn setup_payload_starts_with_the_rocket_protocol_key() {
        let setup = make_setup_metadata(InterfaceKind::User, "agent", None);
        let payload = encode_setup_payload(&setup, false);
        assert_eq!(&payload[..4], &ROCKET_PROTOCOL_KEY.to_be_bytes());
        let decoded: RequestSetupMetadata = decode(payload.slice(4..), false).expect("decode");
        assert_eq!(decoded.minVersion, Some(CLIENT_MIN_VERSION));
        assert_eq!(decoded.maxVersion, Some(CLIENT_MAX_VERSION));
        assert_eq!(decoded.interfaceKind, None);
    }

    #[test]
    fn non_user_interface_kind_is_sent() {
        let setup = make_setup_metadata(InterfaceKind::Monitoring, "agent", None);
        assert_eq!(
            setup.interfaceKind,
            Some(rpc_metadata::InterfaceKind::MONITORING)
        );
    }

    #[test]
    fn decode_rejects_trailing_bytes() {
        let setup = make_setup_metadata(InterfaceKind::User, "agent", None);
        let mut bytes = encode(&setup, false).to_vec();
        bytes.push(0xff);
        let decoded: Result<RequestSetupMetadata, _> = decode(Bytes::from(bytes), false);
        assert!(decoded.is_err(), "trailing byte must be rejected");
    }

    #[test]
    fn response_metadata_is_a_reply() {
        let metadata = ResponseRpcMetadata {
            payloadMetadata: Some(PayloadMetadata::responseMetadata(PayloadResponseMetadata {
                ..Default::default()
            })),
            ..Default::default()
        };
        assert_eq!(classify(&metadata), Classified::Reply);
    }

    #[test]
    fn absent_payload_metadata_is_a_reply() {
        assert_eq!(classify(&ResponseRpcMetadata::default()), Classified::Reply);
    }

    #[test]
    fn declared_exception_stays_a_reply() {
        let metadata = ResponseRpcMetadata {
            payloadMetadata: Some(PayloadMetadata::exceptionMetadata(
                PayloadExceptionMetadataBase {
                    name_utf8: Some("MyException".to_owned()),
                    what_utf8: Some("boom".to_owned()),
                    metadata: Some(PayloadExceptionMetadata::declaredException(
                        PayloadDeclaredExceptionMetadata {
                            ..Default::default()
                        },
                    )),
                    ..Default::default()
                },
            )),
            ..Default::default()
        };
        assert_eq!(classify(&metadata), Classified::Reply);
    }

    #[test]
    fn app_unknown_exception_becomes_an_application_exception() {
        let metadata = ResponseRpcMetadata {
            payloadMetadata: Some(PayloadMetadata::exceptionMetadata(
                PayloadExceptionMetadataBase {
                    what_utf8: Some("handler blew up".to_owned()),
                    metadata: Some(PayloadExceptionMetadata::appUnknownException(
                        PayloadAppUnknownExceptionMetdata::default(),
                    )),
                    ..Default::default()
                },
            )),
            ..Default::default()
        };
        assert_eq!(
            classify(&metadata),
            Classified::Exception(ApplicationException::new(
                ApplicationExceptionErrorCode::Unknown,
                "handler blew up".to_owned()
            ))
        );
    }

    fn any_exception_metadata(proxied: bool) -> ResponseRpcMetadata {
        ResponseRpcMetadata {
            payloadMetadata: Some(PayloadMetadata::exceptionMetadata(
                PayloadExceptionMetadataBase {
                    name_utf8: Some("facebook.com/thrift/test/Forwarded".to_owned()),
                    what_utf8: Some("forwarded".to_owned()),
                    metadata: Some(PayloadExceptionMetadata::anyException(
                        PayloadAnyExceptionMetadata::default(),
                    )),
                    ..Default::default()
                },
            )),
            proxiedPayloadMetadata: proxied.then(Default::default),
            ..Default::default()
        }
    }

    #[test]
    fn an_any_exception_fails_the_call_with_its_message() {
        assert_eq!(
            classify(&any_exception_metadata(false)),
            Classified::Exception(ApplicationException::new(
                ApplicationExceptionErrorCode::Unknown,
                "forwarded".to_owned()
            ))
        );
    }

    #[test]
    fn an_any_exception_is_recognized_and_says_whether_it_was_proxied() {
        assert_eq!(any_exception(&any_exception_metadata(false)), Some(false));
        assert_eq!(any_exception(&any_exception_metadata(true)), Some(true));
        assert_eq!(any_exception(&ResponseRpcMetadata::default()), None);
        let declared = ResponseRpcMetadata {
            payloadMetadata: Some(PayloadMetadata::exceptionMetadata(
                PayloadExceptionMetadataBase {
                    metadata: Some(PayloadExceptionMetadata::declaredException(
                        PayloadDeclaredExceptionMetadata::default(),
                    )),
                    ..Default::default()
                },
            )),
            ..Default::default()
        };
        assert_eq!(any_exception(&declared), None);
    }

    #[test]
    fn missing_exception_metadata_is_reported_like_cpp() {
        let metadata = ResponseRpcMetadata {
            payloadMetadata: Some(PayloadMetadata::exceptionMetadata(
                PayloadExceptionMetadataBase {
                    ..Default::default()
                },
            )),
            ..Default::default()
        };
        match classify(&metadata) {
            Classified::Rejected(exception) => {
                assert_eq!(exception.message, "Missing payload exception metadata");
            }
            other => panic!("expected a rejection, got {other:?}"),
        }
    }

    #[test]
    fn error_codes_map_to_the_same_application_exception_types_as_cpp() {
        let cases = [
            (
                ResponseRpcErrorCode::OVERLOAD,
                ApplicationExceptionErrorCode::Loadshedding,
            ),
            (
                ResponseRpcErrorCode::TASK_EXPIRED,
                ApplicationExceptionErrorCode::Timeout,
            ),
            (
                ResponseRpcErrorCode::QUEUE_TIMEOUT,
                ApplicationExceptionErrorCode::Timeout,
            ),
            (
                ResponseRpcErrorCode::UNKNOWN_METHOD,
                ApplicationExceptionErrorCode::UnknownMethod,
            ),
            (
                ResponseRpcErrorCode::WRONG_RPC_KIND,
                ApplicationExceptionErrorCode::UnknownMethod,
            ),
            (
                ResponseRpcErrorCode::CHECKSUM_MISMATCH,
                ApplicationExceptionErrorCode::ChecksumMismatch,
            ),
            (
                ResponseRpcErrorCode::INTERRUPTION,
                ApplicationExceptionErrorCode::Interruption,
            ),
            (
                ResponseRpcErrorCode::RESPONSE_TOO_BIG,
                ApplicationExceptionErrorCode::InternalError,
            ),
            (
                ResponseRpcErrorCode::UNKNOWN_INTERACTION_ID,
                ApplicationExceptionErrorCode::Unknown,
            ),
        ];
        for (code, expected) in cases {
            let error = ResponseRpcError {
                code: Some(code),
                what_utf8: Some("why".to_owned()),
                ..Default::default()
            };
            assert_eq!(classify_error(&error).type_, expected, "{code:?}");
            assert_eq!(classify_error(&error).message, "why");
        }
    }
}
