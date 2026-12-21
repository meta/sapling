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

//! The `THeader` transport: a length prefix, a key/value header block, and one
//! whole thrift envelope per frame.
//!
//! Simpler than rocket. There is no metadata struct, so per-request options use
//! string headers; there is no payload-metadata classification, so an exception
//! is just an envelope whose message type says so and the transport hands it
//! straight to the caller; and there are no streams, sinks, or interactions,
//! because the framing has nowhere to put them.
//!
//! What it does have is out-of-order replies. Requests are demultiplexed by the
//! sequence id in the header, and the peer may answer in any order.
//!
//! A connection does not necessarily stay here. By default it opens with the
//! `upgradeToRocket` offer that C++ makes, and speaks rocket instead if the
//! peer takes it; see [`upgrade`].

pub(crate) mod connection;
pub(crate) mod frame;
pub(crate) mod metadata;
pub(crate) mod upgrade;
