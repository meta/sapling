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

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use bytes::Bytes;
use fbthrift::ProtocolID;
use http::HeaderMap;
use http::HeaderName;
use http::HeaderValue;
use http::Method;
use http::Request;
use http::StatusCode;
use http::Uri;
use http::header::CONTENT_TYPE;
use http::header::USER_AGENT;
use http::uri::Authority;
use http::uri::Scheme;
use rustls::pki_types::ServerName;

use crate::error::CodingError;
use crate::error::ThriftError;
use crate::error::TransportError;

const THRIFT_CONTENT_TYPE: &str = "application/x-thrift";
const PROTOCOL_HEADER: &str = "x-thrift-protocol";

pub(crate) fn authority(host: &str) -> Result<Authority, CodingError> {
    host.parse::<Authority>()
        .map_err(|error| CodingError::HttpHost {
            host: host.to_owned(),
            error: Arc::new(error),
        })
}

pub(crate) fn address(authority: &Authority, url: &str, secure: bool) -> Result<Uri, CodingError> {
    Uri::builder()
        .scheme(if secure { Scheme::HTTPS } else { Scheme::HTTP })
        .authority(authority.clone())
        .path_and_query(url)
        .build()
        .map_err(|error| CodingError::HttpUrl {
            authority: authority.clone(),
            url: url.to_owned(),
            error: Arc::new(error),
        })
}

/// `host` without its port, which a secure channel holds the server to and offers
/// as SNI. C++ does neither (`bridge.cpp:529-534`).
pub(crate) fn server_name(authority: &Authority) -> Result<ServerName<'static>, CodingError> {
    let host = authority.host();
    let bare = host
        .strip_prefix('[')
        .and_then(|ip| ip.strip_suffix(']'))
        .unwrap_or(host);
    ServerName::try_from(bare.to_owned()).map_err(|error| CodingError::HttpServerName {
        authority: authority.clone(),
        error: Arc::new(error),
    })
}

/// See `HTTPClientChannel.cpp:527-544`
fn protocol_name(protocol: ProtocolID) -> Option<&'static str> {
    match protocol {
        ProtocolID::BinaryProtocol
        | ProtocolID::JSONProtocol
        | ProtocolID::CompactProtocol
        | ProtocolID::SimpleJSONProtocol => Some(protocol.into()),
        ProtocolID::DebugProtocol | ProtocolID::VirtualProtocol => None,
    }
}

/// See `HTTPClientChannel.cpp:461-488` for how header names containing `:` are
/// encoded.
fn encoded(name: &str, value: &str) -> (String, String) {
    let name = URL_SAFE_NO_PAD.encode(name);
    let value = format!("{name}_{}", URL_SAFE_NO_PAD.encode(value));
    (format!("encode_{name}"), value)
}

fn insert(headers: &mut HeaderMap, name: &str, value: &str) -> Result<(), CodingError> {
    let (sent_name, sent_value) = if name.contains(':') {
        encoded(name, value)
    } else {
        (name.to_owned(), value.to_owned())
    };
    headers.insert(
        HeaderName::try_from(sent_name.as_str()).map_err(|error| CodingError::HttpHeaderName {
            name: name.to_owned(),
            error: Arc::new(error),
        })?,
        HeaderValue::try_from(sent_value.as_str()).map_err(|error| {
            CodingError::HttpHeaderValue {
                name: name.to_owned(),
                error: Arc::new(error),
            }
        })?,
    );
    Ok(())
}

pub(crate) fn request(
    uri: &Uri,
    protocol: ProtocolID,
    agent: &str,
    write_headers: &BTreeMap<String, String>,
) -> Result<Request<()>, ThriftError> {
    let mut headers = HeaderMap::new();
    for (name, value) in write_headers {
        insert(&mut headers, name, value)?;
    }
    headers.insert(
        USER_AGENT,
        HeaderValue::from_str(agent).map_err(|_| {
            ThriftError::Protocol(format!("{agent:?} cannot be sent as a user agent"))
        })?,
    );
    headers.insert(CONTENT_TYPE, HeaderValue::from_static(THRIFT_CONTENT_TYPE));
    if let Some(name) = protocol_name(protocol) {
        headers.insert(
            HeaderName::from_static(PROTOCOL_HEADER),
            HeaderValue::from_static(name),
        );
    }

    let mut request = Request::builder()
        .method(Method::POST)
        .uri(uri.clone())
        .body(())
        .map_err(|error| ThriftError::Protocol(format!("building the HTTP request: {error}")))?;
    *request.headers_mut() = headers;
    Ok(request)
}

/// See `HTTPClientChannel.cpp:276-282`
pub(crate) fn read_headers(headers: &HeaderMap) -> BTreeMap<String, String> {
    headers
        .iter()
        .map(|(name, value)| {
            (
                name.as_str().to_owned(),
                String::from_utf8_lossy(value.as_bytes()).into_owned(),
            )
        })
        .collect()
}

pub(crate) fn reply(status: StatusCode, body: Bytes) -> Result<Bytes, ThriftError> {
    let reason = status.canonical_reason().unwrap_or_default();
    // See `HTTPClientChannel.cpp:253-274`. An empty body is reported as an
    // empty body even when the status already said why.
    if body.is_empty() {
        return Err(ThriftError::Transport(TransportError::EmptyHttpResponse {
            status: status.as_u16(),
            reason,
        }));
    }
    if !status.is_success() {
        return Err(ThriftError::Transport(TransportError::HttpErrorStatus {
            status: status.as_u16(),
            reason,
        }));
    }
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect()
    }

    fn built(host: &str, url: &str, write_headers: &BTreeMap<String, String>) -> Request<()> {
        let uri = address(&authority(host).expect("an authority"), url, true).expect("addressable");
        request(
            &uri,
            ProtocolID::CompactProtocol,
            "thrift/nativeclient",
            write_headers,
        )
        .expect("built")
    }

    #[test]
    fn the_authority_and_the_path_are_the_two_things_a_proxy_routes_on() {
        let request = built("buzz-lightyear.mrpc.fbinfra.net", "/thrift", &headers(&[]));
        assert_eq!(request.method(), Method::POST);
        assert_eq!(
            request.uri().authority().map(http::uri::Authority::as_str),
            Some("buzz-lightyear.mrpc.fbinfra.net"),
            "the authority names the virtual host, not the fleet that was dialled"
        );
        assert_eq!(request.uri().path(), "/thrift");
        assert_eq!(
            request.uri().scheme_str(),
            Some("https"),
            "a secure channel says so, because h2 writes :scheme from the uri"
        );
        assert_eq!(
            request
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|it| it.to_str().ok()),
            Some("application/x-thrift")
        );
        assert_eq!(
            request
                .headers()
                .get(PROTOCOL_HEADER)
                .and_then(|it| it.to_str().ok()),
            Some("compact")
        );
    }

    #[test]
    fn a_header_name_holding_a_colon_is_encoded_into_one_that_does_not() {
        let request = built(
            "example.facebook.com",
            "/",
            &headers(&[("a:b", "value"), ("plain", "kept")]),
        );
        // base64url of "a:b" is "YTpi" and of "value" is "dmFsdWU".
        assert_eq!(
            request
                .headers()
                .get("encode_YTpi")
                .and_then(|it| it.to_str().ok()),
            Some("YTpi_dmFsdWU"),
            "both halves are encoded and the value repeats the encoded name"
        );
        assert_eq!(
            request
                .headers()
                .get("plain")
                .and_then(|it| it.to_str().ok()),
            Some("kept"),
            "a name HTTP can carry is left alone"
        );
    }

    #[test]
    fn a_host_that_is_not_addressable_is_refused_rather_than_sent() {
        let error = authority("not a host").expect_err("a space is not an authority");
        assert!(matches!(error, CodingError::HttpHost { .. }), "{error}");
    }

    #[test]
    fn an_insecure_channel_says_so_in_the_scheme() {
        let uri = address(
            &authority("example.facebook.com").expect("an authority"),
            "/thrift",
            false,
        )
        .expect("addressable");
        assert_eq!(uri.scheme_str(), Some("http"));
    }

    #[test]
    fn an_empty_body_is_reported_as_one_even_when_the_status_already_said_why() {
        let error = reply(StatusCode::SERVICE_UNAVAILABLE, Bytes::new()).expect_err("no body");
        assert_eq!(
            error.to_string(),
            "Empty HTTP response, 503, Service Unavailable",
            "C++ checks the body before the status, so this is not the status error"
        );
    }

    #[test]
    fn a_non_2xx_carrying_a_body_is_the_status_error() {
        let error = reply(StatusCode::BAD_GATEWAY, Bytes::from_static(b"nope"))
            .expect_err("the proxy answered for the backend");
        assert_eq!(
            error.to_string(),
            "HTTP response error status, 502, Bad Gateway"
        );
    }

    #[test]
    fn a_2xx_body_is_handed_back_whole() {
        let envelope = Bytes::from_static(b"\x82\x41\x00\x04ping");
        assert_eq!(
            reply(StatusCode::OK, envelope.clone()).expect("served"),
            envelope
        );
    }
}
