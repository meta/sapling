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

use std::sync::Mutex;
use std::sync::atomic::AtomicI64;
use std::sync::atomic::Ordering;

use bytes::Bytes;
use rpc_metadata::ClientPushMetadata;
use rpc_metadata::InteractionCreate;
use rpc_metadata::InteractionTerminate;

use crate::transport::rocket::connection::Command;
use crate::transport::rocket::connection::Connection;

// C++ does a counter per-channel (see `RequestChannel.cpp:189-193`) so this is
// stricter than it needs to be. The wire contract only asks for uniqueness per-
// connection.
fn next_id() -> i64 {
    static NEXT: AtomicI64 = AtomicI64::new(0);
    1 + NEXT.fetch_add(1, Ordering::Relaxed)
}

pub(crate) struct Interaction {
    id: i64,
    /// C++ keeps pending interactions in a map and *erases* the entry as it
    /// builds the `InteractionCreate` (see
    /// `RocketClientChannelBase.cpp:1410-1429`), so the name travels exactly
    /// once and everything later only carries the bare id.
    ///
    /// Taking it and enqueueing the request must not be interleaved, or a
    /// second request could reach the peer before the one carrying the create.
    /// C++ gets that for free by doing both on the `EventBase` thread.
    pending: Mutex<Option<String>>,
    connection: Connection,
}

impl Interaction {
    pub(crate) fn new(name: &str, connection: Connection) -> Self {
        Interaction {
            id: next_id(),
            pending: Mutex::new(Some(name.to_owned())),
            connection,
        }
    }

    pub(crate) fn dispatch<T>(
        &self,
        send: impl FnOnce(Option<i64>, Option<InteractionCreate>) -> T,
    ) -> T {
        let mut pending = self.pending.lock().unwrap_or_else(|error| {
            self.pending.clear_poison();
            error.into_inner()
        });
        match pending.take() {
            Some(name) => send(
                None,
                Some(InteractionCreate {
                    interactionId: self.id,
                    interactionName: name,
                    ..Default::default()
                }),
            ),
            None => send(Some(self.id), None),
        }
    }
}

impl Drop for Interaction {
    fn drop(&mut self) {
        // Nothing to terminate if the interaction was never used. See C++
        // behavior: the id is still in `pendingInteractions_`
        // (`RocketClientChannelBase.cpp:1525-1535`), and the SETUP frame is
        // still unsent (`RocketClient.cpp:1849-1852`).
        let never_sent = match self.pending.get_mut() {
            Ok(pending) => pending.is_some(),
            Err(poisoned) => poisoned.into_inner().is_some(),
        };
        if never_sent {
            return;
        }
        let push = ClientPushMetadata::interactionTerminate(InteractionTerminate {
            interactionId: self.id,
            ..Default::default()
        });
        // C++ uses `packCompact` (see `RocketClient.cpp:1862-1866`), so we
        // use that for metadata too.
        let metadata: Bytes = fbthrift::compact_protocol::serialize(&push);
        let _ = self.connection.send(Command::MetadataPush(metadata));
    }
}
