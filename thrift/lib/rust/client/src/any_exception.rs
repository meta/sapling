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

use any_rep::AnyStruct;
use any_rep::SemiAnyStruct;
use base64::Engine;
use base64::alphabet::STANDARD;
use base64::engine::DecodePaddingMode;
use base64::engine::general_purpose::GeneralPurpose;
use base64::engine::general_purpose::GeneralPurposeConfig;
use fbthrift::ProtocolID;
use standard::StandardProtocol;
use standard::TypeName;
use standard::TypeUri;
use type_rep::ProtocolUnion;
use type_rep::TypeStruct;

/// The read headers C++ puts an `Any` exception in, which is the same for
/// `THeader` (`RpcMetadataUtil.h:72-78`). The data is the exception itself,
/// compact-serialized and base64-encoded, without an `Any` around it. The
/// proxied pair names an exception raised behind a proxy rather than by it.
const ANYEX: &str = "anyex";
const ANYEX_TYPE: &str = "anyext";
const PROXIED_ANYEX: &str = "panyex";
const PROXIED_ANYEX_TYPE: &str = "panyext";

/// `protocol::base64Encode` pads, and `protocol::base64Decode` strips the
/// padding before it decodes, so either form is accepted
/// (`TBase64Utils.cpp:83-110`).
const BASE64: GeneralPurpose = GeneralPurpose::new(
    &STANDARD,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

/// An exception the server sent inside a Thrift `Any` rather than as one the
/// method declares.
///
/// This is how an error the caller's IDL has no name for reaches it, usually
/// from a proxy: `SRProxy` reports a `ServiceRouterError` this way. Rocket
/// carries it as `PayloadExceptionMetadata::anyException` (protocol version 10
/// and up), with a `SemiAnyStruct` in place of the payload. `THeader` carries the
/// same exception in the `anyext` and `anyex` headers.
///
/// Either way the call fails with the `ApplicationException` a C++ client
/// raises, which carries only the exception's message. The exception itself is
/// read off [`ResponseObservation::any_exception`]. A C++ client decodes the
/// rocket form too, but only into its read headers
/// (`RocketClientChannelBase.cpp:309-345`), which never reach a Rust caller of
/// the bridged client.
///
/// [`ResponseObservation::any_exception`]: crate::ResponseObservation::any_exception
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AnyException {
    any: AnyStruct,
    proxied: bool,
}

impl AnyException {
    /// Decodes rocket's form, where `payload` is a `SemiAnyStruct` serialized
    /// with the request's own protocol. A protocol left unset inside it means
    /// the request's protocol too (`RpcMetadata.thrift:374-377`).
    ///
    /// The error is the message C++ fails the call with in place of the
    /// exception's own.
    pub(crate) fn decode(
        payload: &[u8],
        protocol: ProtocolID,
        proxied: bool,
    ) -> Result<Self, String> {
        // C++ decodes with compact for a compact request and with binary for
        // anything else, and the default protocol follows the same choice.
        let (semi, standard) = if protocol == ProtocolID::CompactProtocol {
            (
                fbthrift::compact_protocol::deserialize::<SemiAnyStruct, _, _>(payload),
                StandardProtocol::Compact,
            )
        } else {
            (
                fbthrift::binary_protocol::deserialize::<SemiAnyStruct, _, _>(payload),
                StandardProtocol::Binary,
            )
        };
        let semi =
            semi.map_err(|error| format!("anyException deserialization failure: {error:#}"))?;
        // A union with no arm set, or only arms this build does not know,
        // reads as `UnknownField`. C++ skips unknown arms the same way and is
        // left with `kNoProtocol`.
        let protocol = match semi.protocol {
            ProtocolUnion::UnknownField(_) => ProtocolUnion::standard(standard),
            protocol => protocol,
        };
        Ok(AnyException {
            any: AnyStruct {
                r#type: semi.r#type,
                protocol,
                data: semi.data,
                ..Default::default()
            },
            proxied,
        })
    }

    /// Recovers the exception from the headers it arrives in over `THeader`.
    /// The header pair carries only exceptions named by URI and encoded with
    /// compact as C++ writes. A header that does not decode is left readable
    /// as a header and yields nothing here.
    pub(crate) fn from_headers(headers: &BTreeMap<String, String>) -> Option<Self> {
        let found = |data: &str, type_uri: &str, proxied: bool| {
            let data = BASE64.decode(headers.get(data)?).ok()?;
            let type_uri = headers.get(type_uri)?;
            Some(AnyException {
                any: AnyStruct {
                    r#type: TypeStruct {
                        name: TypeName::exceptionType(TypeUri::uri(type_uri.clone())),
                        ..Default::default()
                    },
                    protocol: ProtocolUnion::standard(StandardProtocol::Compact),
                    data,
                    ..Default::default()
                },
                proxied,
            })
        };
        found(ANYEX, ANYEX_TYPE, false).or_else(|| found(PROXIED_ANYEX, PROXIED_ANYEX_TYPE, true))
    }

    /// The `Any` itself, with any protocol the server left unset filled in.
    /// `thrift_any::Any` is the same type.
    #[must_use]
    pub fn any(&self) -> &AnyStruct {
        &self.any
    }

    /// The universal name of the exception, if the `Any` names it by URI.
    #[must_use]
    pub fn type_uri(&self) -> Option<&str> {
        match &self.any.r#type.name {
            TypeName::exceptionType(TypeUri::uri(uri)) => Some(uri),
            _ => None,
        }
    }

    /// Whether a proxy forwarded the exception. A C++ client tells the two
    /// apart by which pair of read headers it fills in: `panyex` and `panyext`
    /// rather than `anyex` and `anyext`.
    #[must_use]
    pub fn proxied(&self) -> bool {
        self.proxied
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const URI: &str = "facebook.com/thrift/test/Forwarded";
    const EXCEPTION: &[u8] = b"the serialized exception";

    fn semi(protocol: ProtocolUnion) -> SemiAnyStruct {
        SemiAnyStruct {
            r#type: TypeStruct {
                name: TypeName::exceptionType(TypeUri::uri(URI.to_owned())),
                ..Default::default()
            },
            protocol,
            data: EXCEPTION.to_vec(),
            ..Default::default()
        }
    }

    #[test]
    fn an_unset_protocol_is_the_requests_own() {
        let payload = fbthrift::compact_protocol::serialize(semi(ProtocolUnion::default()));
        let decoded =
            AnyException::decode(&payload, ProtocolID::CompactProtocol, false).expect("decodes");
        assert_eq!(decoded.type_uri(), Some(URI));
        assert_eq!(
            decoded.any().protocol,
            ProtocolUnion::standard(StandardProtocol::Compact)
        );
        assert_eq!(decoded.any().data, EXCEPTION);
        assert!(!decoded.proxied());

        let payload = fbthrift::binary_protocol::serialize(semi(ProtocolUnion::default()));
        let decoded =
            AnyException::decode(&payload, ProtocolID::BinaryProtocol, true).expect("decodes");
        assert_eq!(
            decoded.any().protocol,
            ProtocolUnion::standard(StandardProtocol::Binary)
        );
        assert!(decoded.proxied());
    }

    /// What a C++ server sends to a binary client: the `SemiAnyStruct` itself
    /// in binary, naming the compact data inside it
    /// (`RocketThriftRequests.cpp:257-265`).
    #[test]
    fn a_named_protocol_is_kept() {
        let compact = ProtocolUnion::standard(StandardProtocol::Compact);
        let payload = fbthrift::binary_protocol::serialize(semi(compact.clone()));
        let decoded =
            AnyException::decode(&payload, ProtocolID::BinaryProtocol, false).expect("decodes");
        assert_eq!(decoded.any().protocol, compact);
        assert_eq!(decoded.any().data, EXCEPTION);
    }

    #[test]
    fn an_unreadable_payload_fails_with_the_message_cpp_uses() {
        let error = AnyException::decode(
            b"\xff\xff\xff not an any",
            ProtocolID::CompactProtocol,
            false,
        )
        .expect_err("garbage");
        assert!(
            error.starts_with("anyException deserialization failure: "),
            "{error}"
        );
    }

    #[test]
    fn an_exception_not_named_by_uri_has_no_type_uri() {
        let mut hashed = semi(ProtocolUnion::default());
        hashed.r#type.name = TypeName::exceptionType(TypeUri::typeHashPrefixSha2_256(vec![1; 16]));
        let payload = fbthrift::compact_protocol::serialize(&hashed);
        let decoded =
            AnyException::decode(&payload, ProtocolID::CompactProtocol, false).expect("decodes");
        assert_eq!(decoded.type_uri(), None);
    }

    fn headers(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn the_header_pair_is_a_compact_exception_named_by_uri() {
        let encoded = BASE64.encode(EXCEPTION);
        let found = AnyException::from_headers(&headers(&[
            (ANYEX, &encoded),
            (ANYEX_TYPE, URI),
            ("unrelated", "header"),
        ]))
        .expect("found");
        assert_eq!(found.type_uri(), Some(URI));
        assert_eq!(
            found.any().protocol,
            ProtocolUnion::standard(StandardProtocol::Compact)
        );
        assert_eq!(found.any().data, EXCEPTION);
        assert!(!found.proxied());
    }

    #[test]
    fn unpadded_base64_decodes_as_cpp_would() {
        let encoded = BASE64.encode(b"x");
        assert!(encoded.ends_with("=="));
        let found = AnyException::from_headers(&headers(&[
            (ANYEX, encoded.trim_end_matches('=')),
            (ANYEX_TYPE, URI),
        ]))
        .expect("found");
        assert_eq!(found.any().data, b"x");
    }

    #[test]
    fn the_proxied_pair_says_so() {
        let encoded = BASE64.encode(EXCEPTION);
        let found = AnyException::from_headers(&headers(&[
            (PROXIED_ANYEX, &encoded),
            (PROXIED_ANYEX_TYPE, URI),
        ]))
        .expect("found");
        assert!(found.proxied());
        assert_eq!(found.type_uri(), Some(URI));
    }

    #[test]
    fn half_a_pair_or_bad_base64_is_nothing() {
        let encoded = BASE64.encode(EXCEPTION);
        assert_eq!(
            AnyException::from_headers(&headers(&[(ANYEX, &encoded)])),
            None
        );
        assert_eq!(
            AnyException::from_headers(&headers(&[(ANYEX_TYPE, URI)])),
            None
        );
        assert_eq!(
            AnyException::from_headers(&headers(&[(ANYEX, "not base64!"), (ANYEX_TYPE, URI)])),
            None
        );
    }
}
