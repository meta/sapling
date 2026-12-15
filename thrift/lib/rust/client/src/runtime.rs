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

//! What nativeclient takes from its host: tasks, timers and sockets, and the
//! certificate files, environment variables, host name and random numbers that
//! std, `hostname` and `rand` cannot reach on wasm32.
//!
//! By default that is tokio and std (`runtime/native.rs`). With the `wasm`
//! feature it is the JavaScript event loop a WebAssembly module was loaded
//! into, and Node behind it, reached through `wasm-bindgen`
//! (`runtime/wasm.rs`). The rest of the crate names these only through here,
//! so the protocol code is the same on both.
//!
//! Both backends export the same names. Under `wasm` nothing has to be `Send`,
//! because the event loop is one thread and its sockets are JavaScript objects
//! bound to it; tokio's backend keeps tokio's bounds.

#[cfg(not(feature = "wasm"))]
mod native;
#[cfg(feature = "wasm")]
mod wasm;

pub use self::backend::Executor;
pub(crate) use self::backend::Instant;
pub(crate) use self::backend::Sleep;
pub(crate) use self::backend::Spawner;
pub(crate) use self::backend::TcpStream;
pub(crate) use self::backend::env_var;
pub(crate) use self::backend::file_stamp;
pub(crate) use self::backend::hostname;
pub(crate) use self::backend::random_u64;
pub(crate) use self::backend::read_file;
pub(crate) use self::backend::sleep;
pub(crate) use self::backend::spawn;
pub(crate) use self::backend::timeout;
#[cfg(not(feature = "wasm"))]
use self::native as backend;
#[cfg(feature = "wasm")]
use self::wasm as backend;
