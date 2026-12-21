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

//! The `upgradeToRocket` handshake a header channel opens with.
//!
//! `HeaderClientChannel::newChannel(transport)` does not return a `THeader`
//! channel. It returns a `RocketUpgradeChannel`
//! (`HeaderClientChannel.cpp:119-131`) that buffers the first request, offers
//! `upgradeToRocket`, and speaks rocket from then on if the peer takes it. That
//! is what every existing Rust caller of the header transport is actually on,
//! and what a current C++ server expects: a raw header connection is refused
//! by default, `server_header_reject_all` being compiled true
//! (`Cpp2Connection.cpp:40,704-712`).
//!
//! A peer that has never heard of the method, a Go `scribed`, an older server,
//! answers with an application exception, and the connection stays on `THeader`.
//! Only a transport failure is fatal, because then it is unknowable which of
//! the two the peer speaks.

use std::collections::BTreeMap;
use std::time::Duration;

use bytes::BufMut;
use bytes::BytesMut;
use fbthrift::MessageType;
use fbthrift::ProtocolID;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;

use crate::envelope;
use crate::error::CloseCause;
use crate::error::SocketOp;
use crate::error::ThriftError;
use crate::error::TransportError;
use crate::io::Stream;
use crate::protocol::FrameQueue;
use crate::runtime;
use crate::tls::socket_error;
use crate::transport::header::frame;

/// The name the server dispatches on (`Cpp2Connection.cpp:440`). It is not a
/// method of the service being called; the connection answers it itself.
const METHOD: &str = "upgradeToRocket";
/// `upgradeToRocket()` takes no arguments, and an empty struct is one stop byte
/// in both binary and compact.
const EMPTY_STRUCT: &[u8] = &[0x00];

/// Offer the upgrade and wait for the verdict. `true` means the peer accepted
/// and the socket now speaks rocket; `false` means stay on `THeader`.
///
/// The offer spends sequence id 1, so a connection that falls back starts its
/// real requests at 2.
pub(crate) async fn offer(
    stream: &mut Stream,
    protocol: ProtocolID,
    timeout: Duration,
) -> Result<bool, ThriftError> {
    runtime::timeout(timeout, exchange(stream, protocol))
        .await
        .map_err(|_| {
            ThriftError::Transport(TransportError::Closed(CloseCause::UpgradeUnanswered(
                timeout,
            )))
        })?
}

async fn exchange(stream: &mut Stream, protocol: ProtocolID) -> Result<bool, ThriftError> {
    let mut queue = FrameQueue::default();
    frame::encode_request(
        &mut queue,
        frame::Request {
            seq_id: 1,
            protocol,
            transforms: &[],
            headers: &BTreeMap::new(),
            payload: envelope::wrap(EMPTY_STRUCT, protocol, MessageType::Call, METHOD),
        },
    )?;
    let mut request = BytesMut::new();
    for chunk in queue.front_chunks() {
        request.put_slice(chunk);
    }
    let failed = |op: SocketOp| {
        move |error: std::io::Error| {
            ThriftError::Transport(TransportError::Closed(CloseCause::Socket {
                op,
                error: socket_error(error),
            }))
        }
    };
    let misframed =
        |said: String| ThriftError::Transport(TransportError::Closed(CloseCause::Frame(said)));
    stream
        .write_all(&request)
        .await
        .map_err(failed(SocketOp::Write))?;
    stream.flush().await.map_err(failed(SocketOp::Flush))?;

    let mut buf = BytesMut::with_capacity(1024);
    loop {
        if let nativeclient_wire::Framed::Body(body) = nativeclient_wire::next_frame(
            &mut buf,
            nativeclient_wire::header::frame_len,
            frame::MAX_ACCEPTED_FRAME_LEN,
        ) {
            // The peer hands its socket to a rocket handler only after this
            // reply is flushed and says nothing else until we speak, so
            // anything trailing means it is not the peer we think it is.
            if !buf.is_empty() {
                return Err(misframed(format!(
                    "the peer sent {} bytes after its {METHOD} reply",
                    buf.len()
                )));
            }
            let reply = frame::parse(&body).map_err(|error| misframed(error.to_string()))?;
            let payload = body.freeze().slice(reply.payload_start..);
            // A `T_REPLY` is the acceptance (`Cpp2Connection.h:118-128`).
            // Anything else — an application exception from a peer with no such
            // method, or from one with no rocket routing handler — leaves the
            // connection on THeader.
            return Ok(envelope::parse(&payload)
                .is_ok_and(|parsed| parsed.message_type == MessageType::Reply));
        }
        if stream
            .read_buf(&mut buf)
            .await
            .map_err(failed(SocketOp::Read))?
            == 0
        {
            return Err(ThriftError::Transport(TransportError::Closed(
                CloseCause::UpgradePeerClosed,
            )));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_offer_names_the_method_the_server_dispatches_on() {
        for protocol in [ProtocolID::CompactProtocol, ProtocolID::BinaryProtocol] {
            let mut queue = FrameQueue::default();
            frame::encode_request(
                &mut queue,
                frame::Request {
                    seq_id: 1,
                    protocol,
                    transforms: &[],
                    headers: &BTreeMap::new(),
                    payload: envelope::wrap(EMPTY_STRUCT, protocol, MessageType::Call, METHOD),
                },
            )
            .expect("an offer carries no headers");
            let mut out = BytesMut::new();
            for chunk in queue.front_chunks() {
                out.put_slice(chunk);
            }

            let nativeclient_wire::Peek::Need { prefix, total } =
                nativeclient_wire::header::frame_len(&out)
            else {
                panic!("a length prefix");
            };
            assert_eq!(total, out.len() as u64, "{protocol:?}");
            let reply = frame::parse(&out[prefix..]).expect("parse");
            assert_eq!(reply.seq_id, 1);

            let payload = &out[prefix + reply.payload_start..];
            let parsed = envelope::parse(payload).expect("envelope");
            assert_eq!(parsed.method_name, METHOD);
            assert_eq!(parsed.message_type, MessageType::Call);
            assert_eq!(parsed.protocol, protocol);
            assert_eq!(&payload[parsed.len..], EMPTY_STRUCT, "empty args struct");
        }
    }

    #[test]
    fn the_offer_waits_at_least_the_flag_default() {
        use crate::transport::header::connection::upgrade_timeout;

        assert_eq!(upgrade_timeout(None), Duration::from_millis(2000));
        assert_eq!(
            upgrade_timeout(Some(Duration::from_millis(50))),
            Duration::from_millis(2000)
        );
        assert_eq!(
            upgrade_timeout(Some(Duration::from_millis(9000))),
            Duration::from_millis(9000)
        );
    }
}
