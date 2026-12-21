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

//! Rust Thrift client speaking the C++ Thrift wire protocol natively.
//!
//! The wire behavior is taken from the C++ implementation rather than from the
//! `RSocket` or Thrift specifications. Where C++ diverges from the spec we
//! diverge too. Where that costs something the reason is recorded.
//!
//! With the `wasm` feature it builds for wasm32 and runs on the JavaScript
//! event loop that loaded it, reaching sockets, files and the environment
//! through Node. See `runtime.rs`.
//!
//! The HTTP transport, compression and each codec are the `http`,
//! `compression`, `zstd`, `zlib` and `lz4` features, all on by default. A codec
//! needs `compression`.

#![deny(warnings)]

#[cfg(all(
    any(feature = "zstd", feature = "zlib", feature = "lz4"),
    not(feature = "compression")
))]
compile_error!("nativeclient's `zstd`, `zlib` and `lz4` features need its `compression` feature");

mod any_exception;
mod builder;
mod channel;
mod checksum;
mod compress;
mod envelope;
mod error;
mod fds;
mod header;
mod health;
#[cfg(feature = "http")]
mod http;
mod interaction;
mod interface_kind;
mod io;
mod reconnect;
mod response;
mod retry;
mod rocket;
mod rpc_options;
mod runtime;
mod stream;
mod tls;
mod wire;

pub use nativeclient_wire::rocket::ErrorCode as RocketErrorCode;

pub use crate::any_exception::AnyException;
pub use crate::builder::CaNamed;
pub use crate::builder::CaSettled;
pub use crate::builder::CallerCa;
pub use crate::builder::ChannelBuilder;
pub use crate::builder::DefaultCa;
pub use crate::builder::NativeChannelBuilder;
pub use crate::builder::Security;
pub use crate::builder::Transport;
pub use crate::builder::WireProtocol;
pub use crate::builder::native_channel_builder;
pub use crate::builder::native_channel_builder::SetSecurity;
pub use crate::channel::ChannelKind;
pub use crate::channel::NativeChannel;
pub use crate::channel::Observed;
pub use crate::channel::Plain;
pub use crate::compress::Codec;
#[cfg(feature = "compression")]
pub use crate::compress::CompressionConfig;
#[cfg(feature = "compression")]
pub use crate::compress::CompressionConfigBuilder;
#[cfg(feature = "compression")]
pub use crate::compress::CompressionLevel;
pub use crate::error::CertificateError;
pub use crate::error::ChunkDeadline;
pub use crate::error::CloseCause;
pub use crate::error::CodingError;
#[cfg(feature = "http")]
pub use crate::error::CorruptedStream;
pub use crate::error::ErrorFrame;
#[cfg(feature = "http")]
pub use crate::error::Http2Code;
#[cfg(feature = "http")]
pub use crate::error::Http2Error;
#[cfg(feature = "http")]
pub use crate::error::Http2Initiator;
pub use crate::error::IdentityMismatch;
pub use crate::error::Retry;
pub use crate::error::RetryableError;
pub use crate::error::RocketCall;
pub use crate::error::SecurityError;
pub use crate::error::SocketError;
pub use crate::error::SocketOp;
pub use crate::error::ThriftError;
pub use crate::error::ThriftErrorExt;
pub use crate::error::TlsAlert;
pub use crate::error::TlsError;
pub use crate::error::Transience;
pub use crate::error::TransportError;
pub use crate::fds::Fd;
pub use crate::interface_kind::InterfaceKind;
pub use crate::io::Endpoint;
pub use crate::reconnect::ChannelHealth;
pub use crate::reconnect::ReconnectingChannel;
pub use crate::response::FdHandle;
pub use crate::response::ResponseHandle;
pub use crate::response::ResponseObservation;
pub use crate::retry::RetryingChannel;
pub use crate::rpc_options::Checksum;
pub use crate::rpc_options::Priority;
pub use crate::rpc_options::RpcOptions;
pub use crate::rpc_options::RpcOptionsBuilder;
pub use crate::rpc_options::rpc_options_builder;
pub use crate::runtime::Executor;
pub use crate::tls::CertificatePaths;
pub use crate::tls::ClientAuth;
pub use crate::tls::ClientCertificate;
pub use crate::tls::HandshakeHandle;
pub use crate::tls::HandshakeObservation;
pub use crate::tls::TlsDefaults;
pub use crate::tls::TlsFile;
pub use crate::tls::builder::Check;
pub use crate::tls::builder::Tls;
pub use crate::tls::builder::TlsBuilder;
pub use crate::tls::builder::tls_builder;
pub use crate::tls::identity::ChannelDefaults;
pub use crate::tls::identity::CoreDefaults;
pub use crate::tls::identity::PeerContext;
pub use crate::tls::identity::PeerIdentityReader;
