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

use std::sync::Arc;
use std::sync::Mutex;

use nativeclient_wire::tap::Cutter;
use nativeclient_wire::tap::Direction;
use nativeclient_wire::tap::Protocol;
use nativeclient_wire::tap::ProtocolTap;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;
use tokio_util::io::InspectReader;
use tokio_util::io::InspectWriter;

/// Generic implementation provided by default, you can of course write
/// your own.
pub fn tapped(
    stream: impl AsyncRead + AsyncWrite + Send + Unpin + 'static,
    protocol: Protocol,
    tap: impl ProtocolTap + Send + 'static,
) -> impl AsyncRead + AsyncWrite + Send + Unpin + 'static {
    let cutter = Arc::new(Mutex::new(Cutter::new(protocol, tap)));
    let feed = |direction| {
        let cutter = Arc::clone(&cutter);
        move |bytes: &[u8]| {
            if let Ok(mut held) = cutter.lock() {
                held.feed(direction, bytes);
            }
        }
    };
    InspectWriter::new(
        InspectReader::new(stream, feed(Direction::Received)),
        feed(Direction::Sent),
    )
}
