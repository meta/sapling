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

use std::fmt;
use std::io;
use std::str::Utf8Error;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use fbthrift::MessageType;
#[cfg(feature = "http")]
use http::header::InvalidHeaderName;
#[cfg(feature = "http")]
use http::header::InvalidHeaderValue;
#[cfg(feature = "http")]
use http::uri::Authority;
#[cfg(feature = "http")]
use http::uri::InvalidUri;
use rpc_metadata::CompressionAlgorithm;
#[cfg(feature = "http")]
use rustls::pki_types::InvalidDnsNameError;
use thiserror::Error;

use crate::io::Endpoint;
use crate::rocket::frame::ErrorCode;

#[derive(Debug, Error, PartialEq, Eq)]
pub(crate) enum ProtocolError {
    #[error("frame truncated")]
    Truncated,
    #[error("unknown rocket frame type {0:#x}")]
    UnknownFrameType(u16),
    #[error("invalid rocket frame flags {0:#x}")]
    InvalidFlags(u16),
    #[error("payload declared {declared} metadata bytes but {consumed} were read")]
    MetadataSizeMismatch { declared: usize, consumed: usize },
    #[error("unsupported thrift protocol byte {0:#x} in message envelope")]
    UnknownEnvelopeProtocol(u8),
    #[error("malformed thrift message envelope: {0}")]
    BadEnvelope(String),
}

#[derive(Clone, Debug, Error)]
#[non_exhaustive]
pub enum ThriftError {
    #[error(transparent)]
    Transport(#[from] TransportError),
    #[error(transparent)]
    Security(#[from] SecurityError),
    #[error("{0}")]
    Protocol(String),
    #[error("server error [{code}]: {message}")]
    Server { code: ErrorCode, message: String },
    #[error(transparent)]
    YourCode(#[from] CodingError),
    #[error(transparent)]
    Other(Arc<dyn std::error::Error + Send + Sync>),
}

#[derive(Clone, Debug, Error)]
#[non_exhaustive]
pub enum TransportError {
    #[error("connect to {peer} failed: {error}")]
    ConnectFailed { peer: String, error: Arc<io::Error> },
    /// Nothing listens at the peer: the connection was refused, or no socket
    /// exists at a unix path.
    #[error("connect to {peer} failed: {error}")]
    ConnectRefused { peer: String, error: Arc<io::Error> },
    #[error("connect to {peer} failed: timed out after {after:?}")]
    ConnectTimeout { peer: String, after: Duration },
    #[error("connection closed: {0}")]
    Closed(CloseCause),
    /// mirrors `TTransportException::STREAMING_CONTRACT_VIOLATION`
    #[error("{0}")]
    StreamingContractViolation(String),
    /// HTTP/2 failed under the call. A reset stream fails that call alone, a
    /// `TTransportException` as C++ raises for anything an HTTP/2 stream fails
    /// with (`HTTPClientChannel.cpp:302-315`); anything else closed the
    /// connection.
    #[cfg(feature = "http")]
    #[error("{}{}", .0.prefix(), .0)]
    Http2(Http2Error),
    /// mirrors `HTTPClientChannel.cpp:262-270`
    #[cfg(feature = "http")]
    #[error("Empty HTTP response, {status}, {reason}")]
    EmptyHttpResponse { status: u16, reason: &'static str },
    /// mirrors `HTTPClientChannel.cpp:272-279`
    #[cfg(feature = "http")]
    #[error("HTTP response error status, {status}, {reason}")]
    HttpErrorStatus { status: u16, reason: &'static str },
    /// mirrors `TTransportException::CORRUPTED_DATA`
    #[cfg(feature = "http")]
    #[error("{0}")]
    CorruptedStream(CorruptedStream),
    /// mirrors `HTTPStreamCallback.cpp:117-123`
    #[cfg(feature = "http")]
    #[error("Stream response ended before the stream did")]
    StreamEndedEarly,
    /// Verbatim `TTransportException(TIMED_OUT)::what()` mirroring C++. The
    /// duration is left out to keep the string byte-identical. Note that C++
    /// prints it twice because `folly::exception_wrapper::what()` prepends the
    /// demangled class name.
    #[error("TTransportException: Timed out")]
    Timeout(Duration),
    /// Verbatim `TTransportException(TIMED_OUT)::what()` mirroring C++. See
    /// `RocketStreamServerCallbackWithChunkTimeout.cpp:67-78`
    #[error("TTransportException: stream {deadline} timeout after {} ms.", .after.as_millis())]
    StreamTimeout {
        deadline: ChunkDeadline,
        after: Duration,
    },
    #[error("the kernel refused the call's file descriptors: {0}")]
    FdsRefused(Arc<io::Error>),
}

#[derive(Clone, Debug, Error)]
#[non_exhaustive]
pub enum CloseCause {
    #[error("peer closed the connection")]
    PeerClosed,
    #[error("{op} failed: {error}")]
    Socket { op: SocketOp, error: SocketError },
    #[error("{0}")]
    Frame(String),
    #[error("connection rejected with {}: {message}", .frame.code)]
    ErrorFrame { frame: ErrorFrame, message: String },
    #[error("connection task has exited")]
    TaskExited,
    #[error("no response was delivered")]
    NoResponse,
    #[error("no final response was delivered")]
    NoFinalResponse,
    #[error("the peer did not answer upgradeToRocket within {} ms", .0.as_millis())]
    UpgradeUnanswered(Duration),
    #[error("the peer closed the connection while answering upgradeToRocket")]
    UpgradePeerClosed,
}

/// A rocket ERROR frame: its code and its data, undecoded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ErrorFrame {
    pub(crate) code: ErrorCode,
    pub(crate) data: Bytes,
}

impl ErrorFrame {
    #[must_use]
    pub fn code(&self) -> ErrorCode {
        self.code
    }

    #[must_use]
    pub fn data(&self) -> &Bytes {
        &self.data
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SocketOp {
    Read,
    Write,
    Flush,
}

impl fmt::Display for SocketOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            SocketOp::Read => "read",
            SocketOp::Write => "write",
            SocketOp::Flush => "flush",
        })
    }
}

#[derive(Clone, Debug, Error)]
#[non_exhaustive]
pub enum SocketError {
    #[error("{0}")]
    Tls(TlsError),
    #[error("{0}")]
    Io(Arc<io::Error>),
}

/// The deadline a stream's next chunk missed.
/// `RocketStreamServerCallbackWithChunkTimeout::timeoutExpired` names the
/// first chunk's apart only when it differs from the chunk deadline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChunkDeadline {
    FirstChunk,
    Chunk,
}

impl fmt::Display for ChunkDeadline {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            ChunkDeadline::FirstChunk => "first chunk",
            ChunkDeadline::Chunk => "chunk",
        })
    }
}

/// An HTTP/2 failure in terms of HTTP/2, whichever library speaks it.
#[cfg(feature = "http")]
#[derive(Clone, Debug, Error)]
#[non_exhaustive]
pub enum Http2Error {
    /// An `RST_STREAM`, which ends one stream and leaves the connection up.
    #[error("stream error {by}: {code}")]
    Reset { code: Http2Code, by: Http2Initiator },
    /// A `GOAWAY`, which ends the connection.
    #[error("connection error {by}: {code}")]
    GoAway { code: Http2Code, by: Http2Initiator },
    /// A protocol error found outside any frame that ended something.
    #[error("protocol error: {0}")]
    Protocol(Http2Code),
    /// The socket under HTTP/2 failed.
    #[error("{0}")]
    Io(Arc<io::Error>),
    /// The library refused what nativeclient asked of it.
    #[error("{0}")]
    User(String),
}

#[cfg(feature = "http")]
impl Http2Error {
    fn prefix(&self) -> &'static str {
        match self {
            Http2Error::Reset { .. } => "TTransportException: ",
            _ => "connection closed: ",
        }
    }
}

/// An HTTP/2 error code, RFC 9113 section 7.
#[cfg(feature = "http")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Http2Code {
    NoError,
    ProtocolError,
    InternalError,
    FlowControlError,
    SettingsTimeout,
    StreamClosed,
    FrameSizeError,
    RefusedStream,
    Cancel,
    CompressionError,
    ConnectError,
    EnhanceYourCalm,
    InadequateSecurity,
    Http11Required,
    Unknown(u32),
}

#[cfg(feature = "http")]
impl From<u32> for Http2Code {
    fn from(code: u32) -> Self {
        match code {
            0x0 => Http2Code::NoError,
            0x1 => Http2Code::ProtocolError,
            0x2 => Http2Code::InternalError,
            0x3 => Http2Code::FlowControlError,
            0x4 => Http2Code::SettingsTimeout,
            0x5 => Http2Code::StreamClosed,
            0x6 => Http2Code::FrameSizeError,
            0x7 => Http2Code::RefusedStream,
            0x8 => Http2Code::Cancel,
            0x9 => Http2Code::CompressionError,
            0xa => Http2Code::ConnectError,
            0xb => Http2Code::EnhanceYourCalm,
            0xc => Http2Code::InadequateSecurity,
            0xd => Http2Code::Http11Required,
            other => Http2Code::Unknown(other),
        }
    }
}

/// mirrors h2's `Reason::description`
#[cfg(feature = "http")]
impl fmt::Display for Http2Code {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Http2Code::NoError => "not a result of an error",
            Http2Code::ProtocolError => "unspecific protocol error detected",
            Http2Code::InternalError => "unexpected internal error encountered",
            Http2Code::FlowControlError => "flow-control protocol violated",
            Http2Code::SettingsTimeout => "settings ACK not received in timely manner",
            Http2Code::StreamClosed => "received frame when stream half-closed",
            Http2Code::FrameSizeError => "frame with invalid size",
            Http2Code::RefusedStream => "refused stream before processing any application logic",
            Http2Code::Cancel => "stream no longer needed",
            Http2Code::CompressionError => "unable to maintain the header compression context",
            Http2Code::ConnectError => {
                "connection established in response to a CONNECT request was reset or abnormally \
                 closed"
            }
            Http2Code::EnhanceYourCalm => "detected excessive load generating behavior",
            Http2Code::InadequateSecurity => "security properties do not meet minimum requirements",
            Http2Code::Http11Required => "endpoint requires HTTP/1.1",
            Http2Code::Unknown(_) => "unknown reason",
        })
    }
}

#[cfg(feature = "http")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum CorruptedStream {
    EmptyFrame,
    NoFirstResponse,
    UnexpectedFrame,
    UnknownFrame,
}

/// mirrors `HTTPStreamFraming.cpp:96-97` and `HTTPStreamCallback.cpp:186,196,320`
#[cfg(feature = "http")]
impl fmt::Display for CorruptedStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            CorruptedStream::EmptyFrame => "Empty stream frame",
            CorruptedStream::NoFirstResponse => "Stream response without a first response",
            CorruptedStream::UnexpectedFrame => "Unexpected stream frame",
            CorruptedStream::UnknownFrame => "Unknown stream frame",
        })
    }
}

/// Who ended an HTTP/2 stream or connection.
#[cfg(feature = "http")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Http2Initiator {
    /// The peer, in a frame it sent.
    Remote,
    /// The HTTP/2 library, on a protocol error it found.
    Library,
    /// nativeclient itself.
    User,
}

/// mirrors h2's `Display for Error`
#[cfg(feature = "http")]
impl fmt::Display for Http2Initiator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Http2Initiator::Remote => "received",
            Http2Initiator::Library => "detected",
            Http2Initiator::User => "sent by user",
        })
    }
}

#[derive(Clone, Debug, Error)]
#[non_exhaustive]
pub enum SecurityError {
    #[error("could not load TLS credentials from {path}: {source}")]
    NoCredentials {
        path: String,
        #[source]
        source: Arc<dyn std::error::Error + Send + Sync>,
    },
    /// The TLS handshake failed even though we got the peer's certificate
    #[error("TLS handshake with {peer} failed: {error}")]
    Tls { peer: String, error: TlsError },
    /// The peer's certificate was valid but did not match the expected identity
    #[error("TLS peer identity {peer} did not match: {mismatch}")]
    PeerIdentity {
        peer: String,
        mismatch: IdentityMismatch,
    },
    /// The peer's identity failed additional verification in
    /// [`verify_peer`](crate::PeerIdentityReader::verify_peer)
    #[error("TLS peer verification with {endpoint} failed: {source}")]
    PeerVerification {
        endpoint: Endpoint,
        #[source]
        source: Arc<dyn std::error::Error + Send + Sync>,
    },
}

/// A TLS failure in terms of TLS, whichever library speaks it.
#[derive(Clone, Debug, Error)]
#[non_exhaustive]
pub enum TlsError {
    /// The peer ended the handshake with this alert
    #[error("received fatal alert: {0}")]
    AlertReceived(TlsAlert),
    /// The peer's certificate did not verify.
    #[error("invalid peer certificate: {detail}")]
    InvalidCertificate {
        problem: CertificateError,
        detail: String,
    },
    #[error("peer sent no certificates")]
    NoCertificatesPresented,
    #[error("peer is incompatible: {0}")]
    PeerIncompatible(String),
    #[error("peer misbehaved: {0}")]
    PeerMisbehaved(String),
    #[error("peer doesn't support any known protocol")]
    NoApplicationProtocol,
    /// The socket failed before the handshake finished.
    #[error("{0}")]
    Io(Arc<io::Error>),
    #[error("{0}")]
    Other(String),
}

/// Why a peer's certificate did not verify.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum CertificateError {
    BadEncoding,
    Expired,
    NotValidYet,
    Revoked,
    UnknownIssuer,
    BadSignature,
    UnsupportedSignatureAlgorithm,
    InvalidPurpose,
    UnhandledCriticalExtension,
    Other,
}

/// A TLS alert, RFC 8446 section 6, named as rustls names it so the text of
/// an alert reads as it always has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum TlsAlert {
    CloseNotify,
    UnexpectedMessage,
    BadRecordMac,
    DecryptionFailed,
    RecordOverflow,
    DecompressionFailure,
    HandshakeFailure,
    NoCertificate,
    BadCertificate,
    UnsupportedCertificate,
    CertificateRevoked,
    CertificateExpired,
    CertificateUnknown,
    IllegalParameter,
    UnknownCA,
    AccessDenied,
    DecodeError,
    DecryptError,
    ExportRestriction,
    ProtocolVersion,
    InsufficientSecurity,
    InternalError,
    InappropriateFallback,
    UserCanceled,
    NoRenegotiation,
    MissingExtension,
    UnsupportedExtension,
    CertificateUnobtainable,
    UnrecognisedName,
    BadCertificateStatusResponse,
    BadCertificateHashValue,
    UnknownPSKIdentity,
    CertificateRequired,
    NoApplicationProtocol,
    EncryptedClientHelloRequired,
    Unknown(u8),
}

impl From<u8> for TlsAlert {
    fn from(code: u8) -> Self {
        match code {
            0x00 => TlsAlert::CloseNotify,
            0x0a => TlsAlert::UnexpectedMessage,
            0x14 => TlsAlert::BadRecordMac,
            0x15 => TlsAlert::DecryptionFailed,
            0x16 => TlsAlert::RecordOverflow,
            0x1e => TlsAlert::DecompressionFailure,
            0x28 => TlsAlert::HandshakeFailure,
            0x29 => TlsAlert::NoCertificate,
            0x2a => TlsAlert::BadCertificate,
            0x2b => TlsAlert::UnsupportedCertificate,
            0x2c => TlsAlert::CertificateRevoked,
            0x2d => TlsAlert::CertificateExpired,
            0x2e => TlsAlert::CertificateUnknown,
            0x2f => TlsAlert::IllegalParameter,
            0x30 => TlsAlert::UnknownCA,
            0x31 => TlsAlert::AccessDenied,
            0x32 => TlsAlert::DecodeError,
            0x33 => TlsAlert::DecryptError,
            0x3c => TlsAlert::ExportRestriction,
            0x46 => TlsAlert::ProtocolVersion,
            0x47 => TlsAlert::InsufficientSecurity,
            0x50 => TlsAlert::InternalError,
            0x56 => TlsAlert::InappropriateFallback,
            0x5a => TlsAlert::UserCanceled,
            0x64 => TlsAlert::NoRenegotiation,
            0x6d => TlsAlert::MissingExtension,
            0x6e => TlsAlert::UnsupportedExtension,
            0x6f => TlsAlert::CertificateUnobtainable,
            0x70 => TlsAlert::UnrecognisedName,
            0x71 => TlsAlert::BadCertificateStatusResponse,
            0x72 => TlsAlert::BadCertificateHashValue,
            0x73 => TlsAlert::UnknownPSKIdentity,
            0x74 => TlsAlert::CertificateRequired,
            0x78 => TlsAlert::NoApplicationProtocol,
            0x79 => TlsAlert::EncryptedClientHelloRequired,
            other => TlsAlert::Unknown(other),
        }
    }
}

impl From<TlsAlert> for u8 {
    fn from(alert: TlsAlert) -> Self {
        match alert {
            TlsAlert::CloseNotify => 0x00,
            TlsAlert::UnexpectedMessage => 0x0a,
            TlsAlert::BadRecordMac => 0x14,
            TlsAlert::DecryptionFailed => 0x15,
            TlsAlert::RecordOverflow => 0x16,
            TlsAlert::DecompressionFailure => 0x1e,
            TlsAlert::HandshakeFailure => 0x28,
            TlsAlert::NoCertificate => 0x29,
            TlsAlert::BadCertificate => 0x2a,
            TlsAlert::UnsupportedCertificate => 0x2b,
            TlsAlert::CertificateRevoked => 0x2c,
            TlsAlert::CertificateExpired => 0x2d,
            TlsAlert::CertificateUnknown => 0x2e,
            TlsAlert::IllegalParameter => 0x2f,
            TlsAlert::UnknownCA => 0x30,
            TlsAlert::AccessDenied => 0x31,
            TlsAlert::DecodeError => 0x32,
            TlsAlert::DecryptError => 0x33,
            TlsAlert::ExportRestriction => 0x3c,
            TlsAlert::ProtocolVersion => 0x46,
            TlsAlert::InsufficientSecurity => 0x47,
            TlsAlert::InternalError => 0x50,
            TlsAlert::InappropriateFallback => 0x56,
            TlsAlert::UserCanceled => 0x5a,
            TlsAlert::NoRenegotiation => 0x64,
            TlsAlert::MissingExtension => 0x6d,
            TlsAlert::UnsupportedExtension => 0x6e,
            TlsAlert::CertificateUnobtainable => 0x6f,
            TlsAlert::UnrecognisedName => 0x70,
            TlsAlert::BadCertificateStatusResponse => 0x71,
            TlsAlert::BadCertificateHashValue => 0x72,
            TlsAlert::UnknownPSKIdentity => 0x73,
            TlsAlert::CertificateRequired => 0x74,
            TlsAlert::NoApplicationProtocol => 0x78,
            TlsAlert::EncryptedClientHelloRequired => 0x79,
            TlsAlert::Unknown(code) => code,
        }
    }
}

impl fmt::Display for TlsAlert {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self, f)
    }
}

#[derive(Clone, Debug, Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum IdentityMismatch {
    #[error("peer identity {} is none of the {expected} expected", .presented.join(", "))]
    NotExpected {
        presented: Vec<String>,
        expected: usize,
    },
    #[error("peer certificate names nobody: {0}")]
    NamesNobody(String),
    #[error("{0}")]
    NotValidForName(String),
}

#[derive(Clone, Debug, Error)]
#[non_exhaustive]
pub enum CodingError {
    #[cfg(feature = "http")]
    #[error("HTTP host {host:?} is not addressable")]
    HttpHost {
        host: String,
        #[source]
        error: Arc<InvalidUri>,
    },
    #[cfg(feature = "http")]
    #[error("an HTTP request to host {authority:?} at url {url:?} is not addressable")]
    HttpUrl {
        authority: Authority,
        url: String,
        #[source]
        error: Arc<http::Error>,
    },
    #[cfg(feature = "http")]
    #[error("HTTP host {authority:?} names no server")]
    HttpServerName {
        authority: Authority,
        #[source]
        error: Arc<InvalidDnsNameError>,
    },
    #[cfg(feature = "http")]
    #[error("header name {name:?} cannot be sent as an HTTP header")]
    HttpHeaderName {
        name: String,
        #[source]
        error: Arc<InvalidHeaderName>,
    },
    #[cfg(feature = "http")]
    #[error("the value of header {name:?} cannot be sent as an HTTP header")]
    HttpHeaderValue {
        name: String,
        #[source]
        error: Arc<InvalidHeaderValue>,
    },
    #[error("the request's headers are {len} bytes past the {max} a THeader frame can declare")]
    HeaderBlockTooLarge { len: usize, max: usize },
    #[error("the header transport has no transform for {0:?}")]
    NoHeaderTransform(CompressionAlgorithm),
    #[error("cannot compress with {0:?}")]
    CannotCompress(CompressionAlgorithm),
    #[error(
        "the {transport} transport cannot carry {call}; build the channel with Transport::Rocket"
    )]
    NeedsRocket {
        transport: &'static str,
        call: RocketCall,
    },
    #[error("interaction name is not UTF-8")]
    InteractionName(#[source] Utf8Error),
    #[error("expected a T_CALL envelope, got {0:?}")]
    NotACall(MessageType),
    #[error("file descriptors can only be passed by Transport::Rocket over a unix socket")]
    FdsNeedUnixSocket,
    #[error("{count} file descriptors are more than the {max} the kernel passes in one message")]
    TooManyFds { count: usize, max: usize },
    #[error("no CA bundle to verify the peer with: set `CertificatePaths::ca_path`")]
    NoCaBundle,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RocketCall {
    Stream,
    BidirectionalStream,
    Sink,
    Interaction,
}

impl fmt::Display for RocketCall {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            RocketCall::Stream => "a stream",
            RocketCall::BidirectionalStream => "a bidirectional stream",
            RocketCall::Sink => "a sink",
            RocketCall::Interaction => "an interaction",
        })
    }
}

/// What a caller asks of a failure, the same way of a [`ThriftError`] as of
/// the `anyhow::Error` a generated client hands back, without downcasting.
pub trait ThriftErrorExt {
    /// The nativeclient failure this is or carries.
    fn thrift_error(&self) -> Option<&ThriftError>;

    /// A deadline passed: the connect's, a call's or a stream chunk's.
    fn is_timeout(&self) -> bool {
        matches!(
            self.thrift_error(),
            Some(ThriftError::Transport(
                TransportError::ConnectTimeout { .. }
                    | TransportError::Timeout(_)
                    | TransportError::StreamTimeout { .. }
            ))
        )
    }

    /// The TLS failure, when TLS is what failed
    fn tls(&self) -> Option<&TlsError> {
        match self.thrift_error()? {
            ThriftError::Security(SecurityError::Tls { error, .. })
            | ThriftError::Transport(TransportError::Closed(CloseCause::Socket {
                error: SocketError::Tls(error),
                ..
            })) => Some(error),
            _ => None,
        }
    }
}

impl ThriftErrorExt for ThriftError {
    fn thrift_error(&self) -> Option<&ThriftError> {
        Some(self)
    }
}

impl ThriftErrorExt for anyhow::Error {
    fn thrift_error(&self) -> Option<&ThriftError> {
        self.chain().find_map(|cause| cause.downcast_ref())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Retry {
    Immediately,
    MaybeTransient(Transience),
    Never,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transience {
    /// C++ retries it like any `TTransportException`, but with no backoff every
    /// retry waits out the whole connect timeout again on a peer that already did
    /// not answer.
    ConnectTimeout(Duration),
}

/// [`Retry::Immediately`] when C++ would have raised it as a `TTransportException`,
/// which is the only kind `RetryingRequestChannel` sends again
/// (`RetryingRequestChannel.cpp:42-48`). Everything the server said on purpose
/// arrives as a `TApplicationException` instead, every `ResponseRpcErrorCode`,
/// overload and queue timeout included (`RocketClientChannelBase.cpp:150-231`)
/// is not retried, because it would just be said again.
pub trait RetryableError {
    fn retry(&self) -> Retry;
}

impl RetryableError for ThriftError {
    fn retry(&self) -> Retry {
        match self {
            ThriftError::Transport(error) => error.retry(),
            ThriftError::Security(error) => error.retry(),
            ThriftError::Protocol(_)
            | ThriftError::Server { .. }
            | ThriftError::YourCode(_)
            | ThriftError::Other(_) => Retry::Never,
        }
    }
}

impl RetryableError for TransportError {
    fn retry(&self) -> Retry {
        match self {
            TransportError::ConnectFailed { .. }
            | TransportError::ConnectRefused { .. }
            | TransportError::Closed(_)
            | TransportError::StreamingContractViolation(_)
            | TransportError::Timeout(_)
            | TransportError::StreamTimeout { .. } => Retry::Immediately,
            #[cfg(feature = "http")]
            TransportError::Http2(_)
            | TransportError::EmptyHttpResponse { .. }
            | TransportError::HttpErrorStatus { .. }
            | TransportError::CorruptedStream(_)
            | TransportError::StreamEndedEarly => Retry::Immediately,
            TransportError::ConnectTimeout { after, .. } => {
                Retry::MaybeTransient(Transience::ConnectTimeout(*after))
            }
            TransportError::FdsRefused(_) => Retry::Never,
        }
    }
}

impl RetryableError for SecurityError {
    fn retry(&self) -> Retry {
        match self {
            SecurityError::Tls { .. }
            | SecurityError::PeerIdentity { .. }
            | SecurityError::PeerVerification { .. } => Retry::Immediately,
            SecurityError::NoCredentials { .. } => Retry::Never,
        }
    }
}

impl RetryableError for anyhow::Error {
    fn retry(&self) -> Retry {
        self.thrift_error()
            .map_or(Retry::Never, RetryableError::retry)
    }
}

pub(crate) fn erased(error: anyhow::Error) -> Arc<dyn std::error::Error + Send + Sync> {
    Arc::from(Box::<dyn std::error::Error + Send + Sync>::from(error))
}

impl ThriftError {
    pub(crate) fn other(error: anyhow::Error) -> ThriftError {
        ThriftError::Other(erased(error))
    }
}

impl TransportError {
    pub(crate) fn connecting(peer: String, error: io::Error, unix: bool) -> TransportError {
        let refused = error.kind() == io::ErrorKind::ConnectionRefused
            || (unix && error.kind() == io::ErrorKind::NotFound);
        let error = Arc::new(error);
        if refused {
            TransportError::ConnectRefused { peer, error }
        } else {
            TransportError::ConnectFailed { peer, error }
        }
    }
}

impl From<nativeclient_wire::rocket::FrameError> for ProtocolError {
    fn from(error: nativeclient_wire::rocket::FrameError) -> Self {
        match error {
            nativeclient_wire::rocket::FrameError::Truncated => ProtocolError::Truncated,
            nativeclient_wire::rocket::FrameError::UnknownFrameType(code) => {
                ProtocolError::UnknownFrameType(code)
            }
            nativeclient_wire::rocket::FrameError::InvalidFlags(bits) => {
                ProtocolError::InvalidFlags(bits)
            }
        }
    }
}

impl From<nativeclient_wire::header::FrameError> for ProtocolError {
    fn from(error: nativeclient_wire::header::FrameError) -> Self {
        match error {
            nativeclient_wire::header::FrameError::Truncated => ProtocolError::Truncated,
            other => ProtocolError::BadEnvelope(other.to_string()),
        }
    }
}

impl From<ProtocolError> for ThriftError {
    fn from(error: ProtocolError) -> Self {
        ThriftError::Protocol(error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_alert_round_trips_its_wire_code() {
        for code in 0..=u8::MAX {
            assert_eq!(u8::from(TlsAlert::from(code)), code);
        }
    }
}
