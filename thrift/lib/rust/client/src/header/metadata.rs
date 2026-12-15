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

use rpc_metadata::ClientMetadata;
use rpc_metadata::CompressionAlgorithm;

use crate::rpc_options::RpcOptions;

const PRIORITY_HEADER: &str = "thrift_priority";
const CLIENT_TIMEOUT_HEADER: &str = "client_timeout";
const QUEUE_TIMEOUT_HEADER: &str = "queue_timeout";
const CLIENT_ID_HEADER: &str = "client_id";
const SERVICE_TRACE_META_HEADER: &str = "service_trace_meta";
const TENANT_ID_HEADER: &str = "tenant_id";
pub(crate) const CLIENT_METADATA_HEADER: &str = "client_metadata";

/// The info headers a request carries, on top of whatever the caller set.
///
/// `addRpcOptionHeaders` (`HeaderChannel.cpp:22-60`) writes these with
/// `setHeader`, which overwrites, so a caller's header of the same name loses.
/// That is the opposite of how persistent headers merge, and it is deliberate
/// in C++.
pub(crate) fn request_headers(options: &RpcOptions) -> BTreeMap<String, String> {
    let mut headers = options.write_headers.clone();

    if let Some(priority) = options.priority {
        headers.insert(PRIORITY_HEADER.to_owned(), (priority as i32).to_string());
    }

    if !options.client_only_timeouts.unwrap_or_default() {
        // The per-call timeout only. The channel's own timeout arms the local
        // timer and is never announced: `addRpcOptionHeaders` reads
        // `rpcOptions.getTimeout()` and nothing else (`HeaderChannel.cpp:36`),
        // while `HeaderClientChannel::timeout_` is read once, to arm
        // `TwowayCallback` (`HeaderClientChannel.cpp:304-306`). Sending it
        // would hand the server a deadline C++ keeps to itself, and the
        // 500ms default would shed load that C++ would not.
        if let Some(timeout) = options.timeout {
            headers.insert(
                CLIENT_TIMEOUT_HEADER.to_owned(),
                timeout.as_millis().to_string(),
            );
        }
        if let Some(timeout) = options.queue_timeout {
            headers.insert(
                QUEUE_TIMEOUT_HEADER.to_owned(),
                timeout.as_millis().to_string(),
            );
        }
    }

    // C++ sends these three only when it announces timeouts, because it writes
    // them inside the same `if (!getClientOnlyTimeouts())` as the two timeouts
    // (`HeaderChannel.cpp:35-60`). They have nothing to do with timeouts, and
    // rocket sends them either way (`RpcMetadataUtil.cpp:180-189`), so here
    // they always go out.
    if let Some(client_id) = &options.client_id {
        headers.insert(CLIENT_ID_HEADER.to_owned(), client_id.clone());
    }
    if let Some(trace) = &options.service_trace_meta {
        headers.insert(SERVICE_TRACE_META_HEADER.to_owned(), trace.clone());
    }
    if let Some(tenant_id) = &options.tenant_id {
        headers.insert(TENANT_ID_HEADER.to_owned(), tenant_id.clone());
    }

    headers
}

/// The `client_metadata` header, which C++ attaches to the first request on a
/// connection and no other (`HeaderClientChannel.cpp:252-264`). `SimpleJSON`, not
/// compact: `THeader::setClientMetadata` puts readable text in a string header
/// (`THeader.cpp:1074-1078`).
pub(crate) fn encode_client_metadata(agent: &str, hostname: Option<String>) -> String {
    let metadata = ClientMetadata {
        agent: Some(agent.to_owned()),
        hostname,
        ..Default::default()
    };
    let encoded = fbthrift::simplejson_protocol::serialize(&metadata);
    String::from_utf8_lossy(&encoded).into_owned()
}

/// A `TTransform` id as the compression it names.
///
/// Written out rather than transmuted: `TTransform` and `CompressionAlgorithm`
/// happen to share their numbering today, and C++ still converts between them
/// through a switch (`CompressionAlgorithmSelector.cpp:224-282`), so nothing
/// guarantees they stay aligned. `NONE` and `CUSTOM` both decode to nothing in
/// C++, which makes a `CUSTOM` transform a silent no-op rather than an error.
pub(crate) fn transform_algorithm(transform: u32) -> Option<CompressionAlgorithm> {
    Some(match transform {
        0 | 7 => CompressionAlgorithm::NONE,
        1 => CompressionAlgorithm::ZLIB,
        5 => CompressionAlgorithm::ZSTD,
        6 => CompressionAlgorithm::LZ4,
        8 => CompressionAlgorithm::ZLIB_LESS,
        9 => CompressionAlgorithm::ZSTD_LESS,
        10 => CompressionAlgorithm::LZ4_LESS,
        11 => CompressionAlgorithm::ZLIB_MORE,
        12 => CompressionAlgorithm::ZSTD_MORE,
        13 => CompressionAlgorithm::LZ4_MORE,
        _ => return None,
    })
}

/// The inverse, for a request this client compresses itself.
///
/// `CUSTOM` maps to nothing. It names a compressor the peer would have to have
/// been told about some other way, and `THeader` has no `compressionConfig` to
/// tell it with; rocket's answer of quietly swapping in zstd has already been
/// applied by the time this is reached, so anything left here is unsendable.
pub(crate) fn algorithm_transform(algorithm: CompressionAlgorithm) -> Option<u32> {
    Some(match algorithm {
        CompressionAlgorithm::ZLIB => 1,
        CompressionAlgorithm::ZSTD => 5,
        CompressionAlgorithm::LZ4 => 6,
        CompressionAlgorithm::ZLIB_LESS => 8,
        CompressionAlgorithm::ZSTD_LESS => 9,
        CompressionAlgorithm::LZ4_LESS => 10,
        CompressionAlgorithm::ZLIB_MORE => 11,
        CompressionAlgorithm::ZSTD_MORE => 12,
        CompressionAlgorithm::LZ4_MORE => 13,
        // `NONE`, and anything without a transform id.
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::rpc_options::Priority;

    fn headers_of(options: &RpcOptions) -> BTreeMap<String, String> {
        request_headers(options)
    }

    #[test]
    fn a_bare_request_carries_nothing() {
        assert!(headers_of(&RpcOptions::default()).is_empty());
    }

    #[test]
    fn timeouts_and_priority_become_decimal_headers() {
        let options = RpcOptions::builder()
            .timeout(Duration::from_millis(250))
            .queue_timeout(Duration::from_millis(75))
            .priority(Priority::BestEffort)
            .build();
        let headers = headers_of(&options);
        assert_eq!(
            headers.get("client_timeout").map(String::as_str),
            Some("250")
        );
        assert_eq!(headers.get("queue_timeout").map(String::as_str), Some("75"));
        assert_eq!(
            headers.get("thrift_priority").map(String::as_str),
            Some("4")
        );
    }

    #[test]
    fn the_channel_timeout_is_never_announced() {
        assert_eq!(
            headers_of(&RpcOptions::default()).get("client_timeout"),
            None
        );
    }

    #[test]
    fn the_identity_fields_become_headers() {
        let options = RpcOptions::builder()
            .client_id("cli")
            .tenant_id("tenant")
            .service_trace_meta("trace")
            .build();
        let headers = headers_of(&options);
        assert_eq!(headers.get("client_id").map(String::as_str), Some("cli"));
        assert_eq!(headers.get("tenant_id").map(String::as_str), Some("tenant"));
        assert_eq!(
            headers.get("service_trace_meta").map(String::as_str),
            Some("trace")
        );
    }

    #[test]
    fn client_only_timeouts_leaves_the_identity_headers() {
        let options = RpcOptions::builder()
            .timeout(Duration::from_millis(250))
            .client_only_timeouts(true)
            .client_id("me")
            .tenant_id("tenant")
            .service_trace_meta("trace")
            .priority(Priority::High)
            .build();

        let headers = headers_of(&options);
        assert_eq!(headers.get("client_timeout"), None);
        assert_eq!(headers.get("client_id").map(String::as_str), Some("me"));
        assert_eq!(headers.get("tenant_id").map(String::as_str), Some("tenant"));
        assert_eq!(
            headers.get("service_trace_meta").map(String::as_str),
            Some("trace")
        );
        assert_eq!(
            headers.get("thrift_priority").map(String::as_str),
            Some("1"),
            "priority sits outside the guard"
        );
    }

    #[test]
    fn a_generated_header_overwrites_a_caller_header_of_the_same_name() {
        let options = RpcOptions::builder()
            .write_headers([("client_timeout", "mine")])
            .timeout(Duration::from_millis(30))
            .build();
        assert_eq!(
            headers_of(&options)
                .get("client_timeout")
                .map(String::as_str),
            Some("30")
        );
    }

    #[test]
    fn caller_headers_survive() {
        let options = RpcOptions::builder()
            .write_headers([("x-trace", "abc")])
            .build();
        assert_eq!(
            headers_of(&options).get("x-trace").map(String::as_str),
            Some("abc")
        );
    }

    #[test]
    fn client_metadata_is_simplejson() {
        let encoded = encode_client_metadata("thrift/nativeclient", Some("host".to_owned()));
        assert!(encoded.contains("\"agent\""), "{encoded}");
        assert!(encoded.contains("thrift/nativeclient"), "{encoded}");
        assert!(encoded.contains("host"), "{encoded}");
    }

    #[test]
    fn transform_ids_map_to_the_codecs_they_name() {
        assert_eq!(transform_algorithm(1), Some(CompressionAlgorithm::ZLIB));
        assert_eq!(transform_algorithm(5), Some(CompressionAlgorithm::ZSTD));
        assert_eq!(transform_algorithm(6), Some(CompressionAlgorithm::LZ4));
        // The deprecated HMAC/SNAPPY/QLZ ids, which C++ rejects outright.
        assert_eq!(transform_algorithm(2), None);
        assert_eq!(transform_algorithm(3), None);
        assert_eq!(transform_algorithm(4), None);
        assert_eq!(transform_algorithm(7), Some(CompressionAlgorithm::NONE));
    }
}
