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

//! Checks that a call that makes no sense on a tail does not compile.
//!
//! These are doctests, because only a doctest can expect a compile error. Each
//! call has a block of its own, because one block passes as soon as one call in it
//! fails. The first block compiles, so the others fail because of their call.
//!
//! ```no_run
//! use channel_pipeline::BytesPtr;
//! use channel_pipeline::HandlerResult;
//! use channel_pipeline::TailContext;
//!
//! fn call(context: &mut TailContext<'_>, message: BytesPtr) -> HandlerResult {
//!     context.fire_write(message)
//! }
//! ```
//!
//! ```compile_fail,E0599
//! fn call(context: &mut channel_pipeline::TailContext<'_>) {
//!     context.fire_read(todo!());
//! }
//! ```
//!
//! ```compile_fail,E0599
//! fn call(context: &mut channel_pipeline::TailContext<'_>) {
//!     context.forward_read(todo!());
//! }
//! ```
//!
//! ```compile_fail,E0599
//! fn call(context: &mut channel_pipeline::TailContext<'_>) {
//!     context.defer_read(todo!());
//! }
//! ```
//!
//! ```compile_fail,E0599
//! fn call(context: &mut channel_pipeline::TailContext<'_>) {
//!     context.context_handle();
//! }
//! ```
//!
//! ```compile_fail,E0599
//! fn call(context: &mut channel_pipeline::TailContext<'_>) {
//!     context.handler_id();
//! }
//! ```
//!
//! ```compile_fail,E0599
//! fn call(context: &mut channel_pipeline::TailContext<'_>) {
//!     context.await_read_ready();
//! }
//! ```
//!
//! ```compile_fail,E0599
//! fn call(context: &mut channel_pipeline::TailContext<'_>) {
//!     context.cancel_read_ready();
//! }
//! ```
//!
//! ```compile_fail,E0599
//! fn call(context: &mut channel_pipeline::TailContext<'_>) {
//!     context.is_awaiting_read_ready();
//! }
//! ```
//!
//! ```compile_fail,E0599
//! fn call(context: &mut channel_pipeline::TailContext<'_>) {
//!     context.await_write_ready();
//! }
//! ```
//!
//! ```compile_fail,E0599
//! fn call(context: &mut channel_pipeline::TailContext<'_>) {
//!     context.cancel_write_ready();
//! }
//! ```
//!
//! ```compile_fail,E0599
//! fn call(context: &mut channel_pipeline::TailContext<'_>) {
//!     context.is_awaiting_write_ready();
//! }
//! ```
