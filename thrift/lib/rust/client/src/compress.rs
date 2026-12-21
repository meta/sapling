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

#[cfg(feature = "zlib")]
use std::io::Read;
#[cfg(feature = "zlib")]
use std::io::Write;

use bon::Builder;
use bytes::Bytes;
use fbthrift::ApplicationException;
use fbthrift::ApplicationExceptionErrorCode;
use rpc_metadata::CodecConfig;
use rpc_metadata::CompressionAlgorithm;
#[cfg(feature = "lz4")]
use rpc_metadata::Lz4CompressionCodecConfig;
#[cfg(feature = "lz4")]
use rpc_metadata::Lz4CompressionLevelPreset;
#[cfg(feature = "zlib")]
use rpc_metadata::ZlibCompressionCodecConfig;
#[cfg(feature = "zlib")]
use rpc_metadata::ZlibCompressionLevelPreset;
#[cfg(feature = "zstd")]
use rpc_metadata::ZstdCompressionCodecConfig;
#[cfg(feature = "zstd")]
use rpc_metadata::ZstdCompressionLevelPreset;

use crate::error::CodingError;
use crate::error::ThriftError;

/// How much CPU and memory to spend, named the way the wire enum is rather than
/// by codec level, because each number maps to a folly decision that differs
/// per-codec.
#[cfg(feature = "compression")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CompressionLevel {
    #[default]
    Default,
    Less,
    More,
}

/// Which codec a [`CompressionConfig`] asks for.
///
/// [`Codec::Custom`] is here for completeness and is not usable. A custom
/// compressor has to be registered on both ends, and this client registers
/// none. C++ handles that case by silently swapping in a different codec (see
/// [`CompressionConfig`]), and so does this.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Codec {
    #[cfg(feature = "zlib")]
    Zlib(CompressionLevel),
    #[cfg(feature = "zstd")]
    Zstd(CompressionLevel),
    #[cfg(feature = "lz4")]
    Lz4(CompressionLevel),
    Custom(Vec<u8>),
}

/// What a request asks for, in both directions at once: `RpcMetadata.thrift`
/// gives the server one `CompressionConfig` and it governs the request body and
/// the response alike.
///
/// A C++ client compresses nothing until something calls
/// `HeaderChannel::setDesiredCompressionConfig`. The equivalents are
/// [`NativeChannelBuilder::compression`] for a channel-wide default and
/// [`RpcOptionsBuilder::compression`] per-request, which take precedence in that
/// same order. `HeaderChannel.cpp:68-70` fills in the channel's only when the
/// request has none..
///
/// The codec is not necessarily the one that goes out. `makeRequestRpcMetadata`
/// rewrites it three times in a fixed order (`RpcMetadataUtil.cpp:86-134`),
/// and the rewritten codec is what both the request body and the response
/// request are built from:
///
/// * a custom codec, with none registered, becomes zstd;
/// * lz4 becomes zlib when the peer has not advertised lz4, but only under a
///   thrift flag that ships off, so this client, like C++ today, sends lz4
///   regardless;
/// * zlib becomes zstd when the peer *has* advertised zstd.
///
/// Note what the second and third rules do together: asking for lz4 against a
/// peer that never advertised it still sends lz4, while asking for zlib against
/// any stock server sends zstd, because every stock server advertises zstd.
///
/// [`NativeChannelBuilder::compression`]: crate::NativeChannelBuilder::compression
/// [`RpcOptionsBuilder::compression`]: crate::RpcOptionsBuilder::compression
#[derive(Builder, Clone, Debug, PartialEq, Eq)]
pub struct CompressionConfig {
    /// Compress everything with this. A payload is compressed when it is
    /// strictly larger than the size limit, which absent behaves as zero. An
    /// empty payload is left alone, anything else is compressed.
    pub(crate) codec: Codec,
    /// Leave payloads of this many bytes or fewer alone. The comparison is
    /// strict, as `CompressionManager.cpp:25-38` does it, so a payload of
    /// exactly the limit is not compressed.
    pub(crate) size_limit: Option<i64>,
}

impl CompressionConfig {
    /// The codec the peer will be told about, after the three rewrites
    /// `RpcMetadataUtil.cpp:86-134` applies. Order matters: the lz4 downgrade
    /// has to run before the zlib upgrade so that lz4 lands on zstd rather than
    /// stopping at zlib.
    pub(crate) fn negotiated(&self, server: ServerSupport) -> Codec {
        let codec = match &self.codec {
            // No custom compressor is registered, and
            // `thrift_client_custom_compression_fallback_to_zstd` ships true.
            #[cfg(feature = "zstd")]
            Codec::Custom(_) => Codec::Zstd(CompressionLevel::Default),
            other => other.clone(),
        };
        zlib_upgrade(lz4_downgrade(codec, server), server)
    }

    /// Whether a payload of `len` bytes is large enough to compress. The
    /// algorithm still travels in `compressionConfig` when this is false. That
    /// field asks for a compressed *response* and is set either way
    /// (`RpcMetadataUtil.cpp:130-133`).
    pub(crate) fn compresses(&self, len: usize) -> bool {
        len as i64 > self.size_limit.unwrap_or(0)
    }
}

/// `THRIFT_FLAG(thrift_client_lz4_downgrade_when_unsupported)`, defined false
/// (`RpcMetadataUtil.cpp:47`).
#[cfg(all(feature = "lz4", feature = "zlib"))]
const LZ4_DOWNGRADE_WHEN_UNSUPPORTED: bool = false;

#[cfg(all(feature = "lz4", feature = "zlib"))]
fn lz4_downgrade(codec: Codec, server: ServerSupport) -> Codec {
    // `thrift_client_lz4_downgrade_when_unsupported` ships false, so C++
    // does not take this branch either, and an lz4 request reaches a peer
    // that never said it could decode one.
    match codec {
        Codec::Lz4(level) if LZ4_DOWNGRADE_WHEN_UNSUPPORTED && !server.lz4 => Codec::Zlib(level),
        other => other,
    }
}

#[cfg(not(all(feature = "lz4", feature = "zlib")))]
fn lz4_downgrade(codec: Codec, _: ServerSupport) -> Codec {
    codec
}

#[cfg(all(feature = "zlib", feature = "zstd"))]
fn zlib_upgrade(codec: Codec, server: ServerSupport) -> Codec {
    match codec {
        Codec::Zlib(level) if server.zstd => Codec::Zstd(level),
        other => other,
    }
}

#[cfg(not(all(feature = "zlib", feature = "zstd")))]
fn zlib_upgrade(codec: Codec, _: ServerSupport) -> Codec {
    codec
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ServerSupport {
    pub(crate) zstd: bool,
    pub(crate) lz4: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Negotiated {
    /// Goes in `RequestRpcMetadata.compressionConfig`, which asks for a
    /// compressed *response*. Sent whenever a config exists, even when the
    /// request body itself stayed uncompressed for being too small.
    pub(crate) codec: Codec,
    pub(crate) size_limit: Option<i64>,
    /// Goes in `RequestRpcMetadata.compression`, and is what the body is
    /// encoded with. `None` leaves the body alone.
    pub(crate) algorithm: Option<CompressionAlgorithm>,
}

impl Negotiated {
    /// The algorithm for a payload of `len` bytes, which is decided each time.
    /// C++ runs `setCompressionCodec` against every sink item's own length
    /// (`client/RocketSinkServerCallback.cpp:25-34`), so a small item in a
    /// large sink travels uncompressed.
    pub(crate) fn for_len(&self, len: usize) -> Option<CompressionAlgorithm> {
        (len as i64 > self.size_limit.unwrap_or(0)).then(|| self.codec.algorithm())
    }
}

pub(crate) fn negotiate(
    config: &CompressionConfig,
    server: ServerSupport,
    payload_len: usize,
) -> Negotiated {
    let codec = config.negotiated(server);
    Negotiated {
        algorithm: config.compresses(payload_len).then(|| codec.algorithm()),
        size_limit: config.size_limit,
        codec,
    }
}

impl Codec {
    /// `CompressionAlgorithmSelector::fromCodecConfig`. A level preset that is
    /// absent reads as `DEFAULT`, so the three-way split is total.
    pub(crate) fn algorithm(&self) -> CompressionAlgorithm {
        match self {
            #[cfg(feature = "zlib")]
            Codec::Zlib(level) => match level {
                CompressionLevel::Default => CompressionAlgorithm::ZLIB,
                CompressionLevel::Less => CompressionAlgorithm::ZLIB_LESS,
                CompressionLevel::More => CompressionAlgorithm::ZLIB_MORE,
            },
            #[cfg(feature = "zstd")]
            Codec::Zstd(level) => match level {
                CompressionLevel::Default => CompressionAlgorithm::ZSTD,
                CompressionLevel::Less => CompressionAlgorithm::ZSTD_LESS,
                CompressionLevel::More => CompressionAlgorithm::ZSTD_MORE,
            },
            #[cfg(feature = "lz4")]
            Codec::Lz4(level) => match level {
                CompressionLevel::Default => CompressionAlgorithm::LZ4,
                CompressionLevel::Less => CompressionAlgorithm::LZ4_LESS,
                CompressionLevel::More => CompressionAlgorithm::LZ4_MORE,
            },
            Codec::Custom(_) => CompressionAlgorithm::CUSTOM,
        }
    }

    /// The inverse, for reading back what a reply says it was compressed with.
    /// `NONE` is `None`, and `CUSTOM` is a payload-less [`Codec::Custom`]: a
    /// response announces the algorithm and never the configuration that chose
    /// it.
    pub(crate) fn from_algorithm(algorithm: CompressionAlgorithm) -> Option<Codec> {
        Some(match algorithm {
            CompressionAlgorithm::NONE => return None,
            #[cfg(feature = "zlib")]
            CompressionAlgorithm::ZLIB => Codec::Zlib(CompressionLevel::Default),
            #[cfg(feature = "zlib")]
            CompressionAlgorithm::ZLIB_LESS => Codec::Zlib(CompressionLevel::Less),
            #[cfg(feature = "zlib")]
            CompressionAlgorithm::ZLIB_MORE => Codec::Zlib(CompressionLevel::More),
            #[cfg(feature = "zstd")]
            CompressionAlgorithm::ZSTD => Codec::Zstd(CompressionLevel::Default),
            #[cfg(feature = "zstd")]
            CompressionAlgorithm::ZSTD_LESS => Codec::Zstd(CompressionLevel::Less),
            #[cfg(feature = "zstd")]
            CompressionAlgorithm::ZSTD_MORE => Codec::Zstd(CompressionLevel::More),
            #[cfg(feature = "lz4")]
            CompressionAlgorithm::LZ4 => Codec::Lz4(CompressionLevel::Default),
            #[cfg(feature = "lz4")]
            CompressionAlgorithm::LZ4_LESS => Codec::Lz4(CompressionLevel::Less),
            #[cfg(feature = "lz4")]
            CompressionAlgorithm::LZ4_MORE => Codec::Lz4(CompressionLevel::More),
            _ => Codec::Custom(Vec::new()),
        })
    }

    pub(crate) fn to_wire(&self) -> CodecConfig {
        match self {
            #[cfg(feature = "zlib")]
            Codec::Zlib(level) => CodecConfig::zlibConfig(ZlibCompressionCodecConfig {
                levelPreset: Some(match level {
                    CompressionLevel::Default => ZlibCompressionLevelPreset::DEFAULT,
                    CompressionLevel::Less => ZlibCompressionLevelPreset::LESS,
                    CompressionLevel::More => ZlibCompressionLevelPreset::MORE,
                }),
                ..Default::default()
            }),
            #[cfg(feature = "zstd")]
            Codec::Zstd(level) => CodecConfig::zstdConfig(ZstdCompressionCodecConfig {
                levelPreset: Some(match level {
                    CompressionLevel::Default => ZstdCompressionLevelPreset::DEFAULT,
                    CompressionLevel::Less => ZstdCompressionLevelPreset::LESS,
                    CompressionLevel::More => ZstdCompressionLevelPreset::MORE,
                }),
                ..Default::default()
            }),
            #[cfg(feature = "lz4")]
            Codec::Lz4(level) => CodecConfig::lz4Config(Lz4CompressionCodecConfig {
                levelPreset: Some(match level {
                    CompressionLevel::Default => Lz4CompressionLevelPreset::DEFAULT,
                    CompressionLevel::Less => Lz4CompressionLevelPreset::LESS,
                    CompressionLevel::More => Lz4CompressionLevelPreset::MORE,
                }),
                ..Default::default()
            }),
            Codec::Custom(payload) => {
                CodecConfig::customConfig(rpc_metadata::CustomCompressionCodecConfig {
                    payload: Some(payload.clone()),
                    ..Default::default()
                })
            }
        }
    }
}

/// The levels `CompressionAlgorithmSelector::toCodecTypeAndLevel` picks, run
/// through folly's per-codec conversion. Two are worth naming because they are
/// not what the enum name suggests: plain `ZSTD` is level 1, not zstd's own
/// default of 3, and `ZSTD_LESS` is a *negative* level, folly having split
/// those out into a `ZSTD_FAST` codec whose positive level 7 means -7.
#[cfg(feature = "zstd")]
fn zstd_level(algorithm: CompressionAlgorithm) -> i32 {
    match algorithm {
        CompressionAlgorithm::ZSTD_LESS => -7,
        CompressionAlgorithm::ZSTD_MORE => 19,
        _ => 1,
    }
}

#[cfg(feature = "zlib")]
fn zlib_level(algorithm: CompressionAlgorithm) -> flate2::Compression {
    match algorithm {
        CompressionAlgorithm::ZLIB_LESS => flate2::Compression::fast(),
        CompressionAlgorithm::ZLIB_MORE => flate2::Compression::best(),
        _ => flate2::Compression::default(),
    }
}

/// Encode `payload` for `algorithm`. `NONE` and `CUSTOM` pass through, which is
/// what `DefaultPayloadSerializerStrategy` does with them: both map to folly's
/// `NO_COMPRESSION`, and a request that names `CUSTOM` without a registered
/// compressor sends its payload in the clear under a header that claims
/// otherwise.
pub(crate) fn compress(
    algorithm: CompressionAlgorithm,
    payload: Bytes,
) -> Result<Bytes, ThriftError> {
    match algorithm {
        CompressionAlgorithm::NONE | CompressionAlgorithm::CUSTOM => Ok(payload),
        #[cfg(feature = "zstd")]
        CompressionAlgorithm::ZSTD
        | CompressionAlgorithm::ZSTD_LESS
        | CompressionAlgorithm::ZSTD_MORE => {
            zstd::stream::encode_all(payload.as_ref(), zstd_level(algorithm))
                .map(Bytes::from)
                .map_err(|error| encode_failure("zstd", &error))
        }
        #[cfg(feature = "zlib")]
        CompressionAlgorithm::ZLIB
        | CompressionAlgorithm::ZLIB_LESS
        | CompressionAlgorithm::ZLIB_MORE => {
            let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), zlib_level(algorithm));
            encoder
                .write_all(&payload)
                .and_then(|()| encoder.finish())
                .map(Bytes::from)
                .map_err(|error| encode_failure("zlib", &error))
        }
        #[cfg(feature = "lz4")]
        CompressionAlgorithm::LZ4
        | CompressionAlgorithm::LZ4_LESS
        | CompressionAlgorithm::LZ4_MORE => Ok(lz4_encode(&payload)),
        other => Err(CodingError::CannotCompress(other).into()),
    }
}

/// Folly maps every ZSTD/ZLIB level preset onto the same wire format, so only
/// the family matters when decoding. `CUSTOM` needs a registered C++
/// compressor, so it cannot be decoded here.
pub(crate) fn decompress(
    algorithm: CompressionAlgorithm,
    payload: Bytes,
) -> Result<Bytes, ApplicationException> {
    if let Some(codec) = missing(algorithm) {
        return Err(ApplicationException::new(
            ApplicationExceptionErrorCode::ProtocolError,
            format!("server used {algorithm:?}, which needs nativeclient's `{codec}` feature"),
        ));
    }
    match algorithm {
        CompressionAlgorithm::NONE => Ok(payload),
        #[cfg(feature = "zstd")]
        CompressionAlgorithm::ZSTD
        | CompressionAlgorithm::ZSTD_LESS
        | CompressionAlgorithm::ZSTD_MORE => zstd::stream::decode_all(payload.as_ref())
            .map(Bytes::from)
            .map_err(decode_failure),
        #[cfg(feature = "zlib")]
        CompressionAlgorithm::ZLIB
        | CompressionAlgorithm::ZLIB_LESS
        | CompressionAlgorithm::ZLIB_MORE => {
            let mut out = Vec::new();
            flate2::read::ZlibDecoder::new(payload.as_ref())
                .read_to_end(&mut out)
                .map_err(decode_failure)?;
            Ok(Bytes::from(out))
        }
        #[cfg(feature = "lz4")]
        CompressionAlgorithm::LZ4
        | CompressionAlgorithm::LZ4_LESS
        | CompressionAlgorithm::LZ4_MORE => lz4_decode(&payload),
        CompressionAlgorithm::CUSTOM => Err(ApplicationException::new(
            ApplicationExceptionErrorCode::ProtocolError,
            "server used unsupported compression CUSTOM".to_owned(),
        )),
        other => Err(unknown_algorithm(other)),
    }
}

/// Thrift's `LZ4` is folly's `LZ4_VARINT_SIZE`, not plain LZ4. An unsigned
/// LEB128 of the decoded length in front of a raw LZ4 block. The length is
/// there because a raw block cannot be decoded without knowing how big it
/// expands to.
///
/// Only one compressor is used for all three levels. `LZ4_MORE` asks folly for
/// `LZ4_compress_HC`, which spends more time finding matches but emits the same
/// block format, so a peer decodes either.
#[cfg(feature = "lz4")]
fn lz4_encode(payload: &[u8]) -> Bytes {
    let mut out = Vec::with_capacity(varint_len(payload.len() as u64) + payload.len());
    put_varint(&mut out, payload.len() as u64);
    out.extend_from_slice(&lz4_flex::block::compress(payload));
    Bytes::from(out)
}

#[cfg(feature = "lz4")]
fn lz4_decode(payload: &[u8]) -> Result<Bytes, ApplicationException> {
    let (len, consumed) = take_varint(payload)
        .ok_or_else(|| decode_failure("lz4 payload has no decoded-length prefix"))?;
    check_lz4_uncompressed_length(len, payload)?;
    let len =
        usize::try_from(len).map_err(|_| decode_failure("lz4 decoded length does not fit"))?;
    let decoded = lz4_flex::block::decompress(&payload[consumed..], len).map_err(decode_failure)?;
    if decoded.len() != len {
        return Err(decode_failure(format!(
            "LZ4 decompression returned invalid value {}",
            decoded.len()
        )));
    }
    Ok(Bytes::from(decoded))
}

#[cfg(feature = "lz4")]
const MAX_LZ4_EXPANSION_RATIO: u64 = 255;

/// mirrors `checkLz4UncompressedLength`
#[cfg(feature = "lz4")]
fn check_lz4_uncompressed_length(length: u64, buffer: &[u8]) -> Result<(), ApplicationException> {
    let max_length = MAX_LZ4_EXPANSION_RATIO * buffer.len() as u64;
    if length > max_length {
        return Err(decode_failure(format!(
            "LZ4 uncompressed length {length} exceeds the {max_length} bytes its input can expand to"
        )));
    }
    Ok(())
}

#[cfg(feature = "lz4")]
fn varint_len(mut value: u64) -> usize {
    let mut len = 1;
    while value >= 0x80 {
        value >>= 7;
        len += 1;
    }
    len
}

#[cfg(feature = "lz4")]
fn put_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push((value as u8) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

#[cfg(feature = "lz4")]
fn take_varint(buf: &[u8]) -> Option<(u64, usize)> {
    let mut value = 0u64;
    for (index, byte) in buf.iter().take(10).enumerate() {
        value |= u64::from(byte & 0x7f).checked_shl(7 * index as u32)?;
        if byte & 0x80 == 0 {
            return Some((value, index + 1));
        }
    }
    None
}

fn missing(algorithm: CompressionAlgorithm) -> Option<&'static str> {
    match algorithm {
        CompressionAlgorithm::ZSTD
        | CompressionAlgorithm::ZSTD_LESS
        | CompressionAlgorithm::ZSTD_MORE
            if !cfg!(feature = "zstd") =>
        {
            Some("zstd")
        }
        CompressionAlgorithm::ZLIB
        | CompressionAlgorithm::ZLIB_LESS
        | CompressionAlgorithm::ZLIB_MORE
            if !cfg!(feature = "zlib") =>
        {
            Some("zlib")
        }
        CompressionAlgorithm::LZ4
        | CompressionAlgorithm::LZ4_LESS
        | CompressionAlgorithm::LZ4_MORE
            if !cfg!(feature = "lz4") =>
        {
            Some("lz4")
        }
        _ => None,
    }
}

#[cfg(any(feature = "zstd", feature = "zlib"))]
fn encode_failure(codec: &str, error: &std::io::Error) -> ThriftError {
    ThriftError::Protocol(format!("{codec} compression failure: {error}"))
}

/// mirrors `CompressionManager::uncompressBuffer`
#[cfg(any(feature = "zstd", feature = "zlib", feature = "lz4"))]
fn decode_failure(error: impl std::fmt::Display) -> ApplicationException {
    ApplicationException::new(
        ApplicationExceptionErrorCode::InvalidTransform,
        format!("decompression failure: {error}"),
    )
}

/// mirrors `throwUnknownTEnumTApplicationException`
fn unknown_algorithm(algorithm: CompressionAlgorithm) -> ApplicationException {
    ApplicationException::new(
        ApplicationExceptionErrorCode::ProtocolError,
        format!("Unknown CompressionAlgorithm enum value: {}", algorithm.0),
    )
}

#[cfg(all(test, feature = "zstd", feature = "zlib", feature = "lz4"))]
mod tests {
    use super::*;

    const ALL: [CompressionAlgorithm; 9] = [
        CompressionAlgorithm::ZSTD,
        CompressionAlgorithm::ZSTD_LESS,
        CompressionAlgorithm::ZSTD_MORE,
        CompressionAlgorithm::ZLIB,
        CompressionAlgorithm::ZLIB_LESS,
        CompressionAlgorithm::ZLIB_MORE,
        CompressionAlgorithm::LZ4,
        CompressionAlgorithm::LZ4_LESS,
        CompressionAlgorithm::LZ4_MORE,
    ];

    #[test]
    fn every_algorithm_round_trips() {
        let plain = Bytes::from(b"the quick brown fox jumps over the lazy dog".repeat(10));
        for algorithm in ALL {
            let encoded = compress(algorithm, plain.clone()).expect("encode");
            assert!(encoded.len() < plain.len(), "{algorithm:?} did not shrink");
            assert_eq!(
                decompress(algorithm, encoded).expect("decode"),
                plain,
                "{algorithm:?}"
            );
        }
    }

    #[test]
    fn levels_share_a_wire_format() {
        let plain = Bytes::from(vec![7u8; 4096]);
        for family in [
            [
                CompressionAlgorithm::ZSTD,
                CompressionAlgorithm::ZSTD_LESS,
                CompressionAlgorithm::ZSTD_MORE,
            ],
            [
                CompressionAlgorithm::ZLIB,
                CompressionAlgorithm::ZLIB_LESS,
                CompressionAlgorithm::ZLIB_MORE,
            ],
            [
                CompressionAlgorithm::LZ4,
                CompressionAlgorithm::LZ4_LESS,
                CompressionAlgorithm::LZ4_MORE,
            ],
        ] {
            for wrote in family {
                let encoded = compress(wrote, plain.clone()).expect("encode");
                for reads in family {
                    assert_eq!(
                        decompress(reads, encoded.clone()).expect("decode"),
                        plain,
                        "{wrote:?} written, {reads:?} read"
                    );
                }
            }
        }
    }

    #[test]
    fn lz4_carries_the_decoded_length_as_a_varint() {
        for len in [0usize, 1, 127, 128, 16383, 16384] {
            let plain = Bytes::from(vec![0xabu8; len]);
            let encoded = lz4_encode(&plain);
            let (declared, consumed) = take_varint(&encoded).expect("varint");
            assert_eq!(declared, len as u64);
            assert_eq!(consumed, varint_len(len as u64));
            assert_eq!(lz4_decode(&encoded).expect("decode"), plain);
        }
    }

    fn lz4_claiming(claimed: u64, block: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        put_varint(&mut out, claimed);
        out.extend_from_slice(block);
        out
    }

    #[test]
    fn an_lz4_length_beyond_what_its_input_can_expand_to_is_refused() {
        let block = lz4_flex::block::compress(b"body");
        for claimed in [1 << 30, 1 << 62] {
            let exception = lz4_decode(&lz4_claiming(claimed, &block))
                .expect_err("a length beyond what its input can expand to");
            assert_eq!(
                exception.type_,
                ApplicationExceptionErrorCode::InvalidTransform,
                "{claimed}"
            );
        }
    }

    #[test]
    fn lz4_at_its_densest_still_decodes() {
        let plain = Bytes::from(vec![0u8; 16 << 20]);
        assert_eq!(lz4_decode(&lz4_encode(&plain)).expect("decode"), plain);
    }

    #[test]
    fn an_lz4_length_its_block_does_not_fill_is_refused() {
        let block = lz4_flex::block::compress(b"body");
        let exception =
            lz4_decode(&lz4_claiming(5, &block)).expect_err("a length its block does not fill");
        assert_eq!(
            exception.type_,
            ApplicationExceptionErrorCode::InvalidTransform
        );
    }

    #[test]
    fn passes_through_uncompressed() {
        let payload = Bytes::from_static(b"plain");
        assert_eq!(
            decompress(CompressionAlgorithm::NONE, payload.clone()).expect("decode"),
            payload
        );
        assert_eq!(
            compress(CompressionAlgorithm::NONE, payload.clone()).expect("encode"),
            payload
        );
        // CUSTOM writes the payload untouched under a header claiming it was
        // compressed, exactly as folly's NO_COMPRESSION codec does. Reading one
        // back is a different matter: nothing here can undo a compressor it
        // does not have.
        assert_eq!(
            compress(CompressionAlgorithm::CUSTOM, payload.clone()).expect("encode"),
            payload
        );
        assert!(decompress(CompressionAlgorithm::CUSTOM, payload).is_err());
    }

    #[test]
    fn corrupt_payloads_are_rejected_rather_than_panicking() {
        let junk = Bytes::from_static(b"\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff");
        for algorithm in ALL {
            let Err(exception) = decompress(algorithm, junk.clone()) else {
                panic!("{algorithm:?} accepted junk");
            };
            assert_eq!(
                exception.type_,
                ApplicationExceptionErrorCode::InvalidTransform,
                "{algorithm:?}"
            );
            assert!(
                exception.message.starts_with("decompression failure: "),
                "{algorithm:?}: {}",
                exception.message
            );
        }
    }

    #[test]
    fn a_custom_codec_is_swapped_for_zstd() {
        let config = CompressionConfig::builder()
            .codec(Codec::Custom(vec![1, 2, 3]))
            .build();
        assert_eq!(
            config.negotiated(ServerSupport::default()),
            Codec::Zstd(CompressionLevel::Default)
        );
    }

    #[test]
    fn zlib_is_upgraded_and_lz4_is_left_alone() {
        let zlib = CompressionConfig::builder()
            .codec(Codec::Zlib(CompressionLevel::More))
            .build();
        assert_eq!(
            zlib.negotiated(ServerSupport {
                zstd: true,
                lz4: false
            }),
            Codec::Zstd(CompressionLevel::More)
        );
        assert_eq!(
            zlib.negotiated(ServerSupport::default()),
            Codec::Zlib(CompressionLevel::More)
        );

        let lz4 = CompressionConfig::builder()
            .codec(Codec::Lz4(CompressionLevel::Default))
            .build();
        assert_eq!(
            lz4.negotiated(ServerSupport {
                zstd: true,
                lz4: false
            }),
            Codec::Lz4(CompressionLevel::Default)
        );
    }

    #[test]
    fn zstd_is_sent_to_a_peer_that_never_advertised_it() {
        let config = CompressionConfig::builder()
            .codec(Codec::Zstd(CompressionLevel::Default))
            .build();
        assert_eq!(
            config.negotiated(ServerSupport::default()),
            Codec::Zstd(CompressionLevel::Default)
        );
    }

    #[test]
    fn the_size_limit_is_strict() {
        let config = CompressionConfig::builder()
            .codec(Codec::Zstd(CompressionLevel::Default))
            .build();
        assert!(!config.compresses(0));
        assert!(config.compresses(1));

        let limited = CompressionConfig::builder()
            .codec(Codec::Zstd(CompressionLevel::Default))
            .size_limit(1024)
            .build();
        assert!(!limited.compresses(1024));
        assert!(limited.compresses(1025));
    }

    #[test]
    fn every_codec_maps_to_its_algorithm() {
        for (codec, algorithm) in [
            (
                Codec::Zlib(CompressionLevel::Default),
                CompressionAlgorithm::ZLIB,
            ),
            (
                Codec::Zlib(CompressionLevel::Less),
                CompressionAlgorithm::ZLIB_LESS,
            ),
            (
                Codec::Zlib(CompressionLevel::More),
                CompressionAlgorithm::ZLIB_MORE,
            ),
            (
                Codec::Zstd(CompressionLevel::Default),
                CompressionAlgorithm::ZSTD,
            ),
            (
                Codec::Zstd(CompressionLevel::Less),
                CompressionAlgorithm::ZSTD_LESS,
            ),
            (
                Codec::Zstd(CompressionLevel::More),
                CompressionAlgorithm::ZSTD_MORE,
            ),
            (
                Codec::Lz4(CompressionLevel::Default),
                CompressionAlgorithm::LZ4,
            ),
            (
                Codec::Lz4(CompressionLevel::Less),
                CompressionAlgorithm::LZ4_LESS,
            ),
            (
                Codec::Lz4(CompressionLevel::More),
                CompressionAlgorithm::LZ4_MORE,
            ),
            (Codec::Custom(Vec::new()), CompressionAlgorithm::CUSTOM),
        ] {
            assert_eq!(codec.algorithm(), algorithm, "{codec:?}");
        }
    }
}

#[cfg(all(test, not(feature = "zstd")))]
mod without_zstd {
    use super::*;

    #[test]
    fn a_reply_in_a_codec_left_out_names_the_feature() {
        let error = decompress(CompressionAlgorithm::ZSTD, Bytes::from_static(b"x"))
            .expect_err("no zstd in this build");
        assert!(
            error.message.contains("`zstd` feature"),
            "{}",
            error.message
        );
    }
}
