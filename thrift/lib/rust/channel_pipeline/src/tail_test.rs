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

//! Tail endpoints for the C++ tests of [`crate::TailContext`], and the functions
//! that the CXX bridge in [`crate::ffi`] exports for them.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::atomic::AtomicI32;
use std::sync::atomic::Ordering;
use std::task::Poll;
use std::task::Waker;

use crate::BytesPtr;
use crate::HandlerResult;
use crate::LocalTaskHandle;
use crate::RustTypeErasedBox;
use crate::TailContext;
use crate::ffi::ffi;
use crate::tail::RustTailEndpoint;
use crate::tail::RustTailEndpointOpaque;
use crate::tail::box_tail_endpoint;

static LAST_WRITE_RESULT: AtomicI32 = AtomicI32::new(0);
static WAITING_TASK_WAKER: Mutex<Option<Waker>> = Mutex::new(None);

/// Writes the message of a read and then `second`, both in the same callback.
struct TwoWritesTail {
    second: Option<BytesPtr>,
}

/// Closes the pipeline and then writes the message of the read, both in the
/// same callback.
struct WriteAfterCloseTail;

/// Writes `answer` and leaves the message of the read in its box.
struct WriteBeforeTakeTail {
    answer: Option<BytesPtr>,
}

/// Starts a task that waits for [`rust_tail_endpoint_wake_waiting_task_test`].
/// The tail never cancels it, so the task still waits after the pipeline has
/// removed the tail.
struct WaitingTaskTail;

/// Starts the same task as [`WaitingTaskTail`], but cancels it when the pipeline
/// removes the tail.
#[derive(Default)]
struct CancelledTaskTail {
    task: Rc<Cell<Option<LocalTaskHandle>>>,
}

impl RustTailEndpoint for TwoWritesTail {
    fn on_read(
        &mut self,
        context: &mut TailContext<'_>,
        mut message: RustTypeErasedBox<'_>,
    ) -> HandlerResult {
        let _ = context.fire_write(message.take::<BytesPtr>());
        let second = self.second.take().unwrap_or_else(BytesPtr::null);
        context.fire_write(second)
    }
}

impl RustTailEndpoint for WriteAfterCloseTail {
    fn on_read(
        &mut self,
        context: &mut TailContext<'_>,
        mut message: RustTypeErasedBox<'_>,
    ) -> HandlerResult {
        context.local_pipeline_context().close();
        let result = context.fire_write(message.take::<BytesPtr>());
        LAST_WRITE_RESULT.store(result as i32, Ordering::Relaxed);
        result
    }
}

impl RustTailEndpoint for WriteBeforeTakeTail {
    fn on_read(
        &mut self,
        context: &mut TailContext<'_>,
        _message: RustTypeErasedBox<'_>,
    ) -> HandlerResult {
        let answer = self.answer.take().unwrap_or_else(BytesPtr::null);
        context.fire_write(answer)
    }
}

impl RustTailEndpoint for WaitingTaskTail {
    fn on_read(
        &mut self,
        context: &mut TailContext<'_>,
        _message: RustTypeErasedBox<'_>,
    ) -> HandlerResult {
        // The completion owns the handle, because a dropped handle cancels the task.
        let handle = Rc::new(Cell::new(None));
        let registered = Rc::clone(&handle);
        context.spawn_local_registered(
            wait_for_test_wake(),
            move |task| registered.set(Some(task)),
            move |()| drop(handle.take()),
        );
        HandlerResult::Success
    }
}

impl RustTailEndpoint for CancelledTaskTail {
    fn on_read(
        &mut self,
        context: &mut TailContext<'_>,
        _message: RustTypeErasedBox<'_>,
    ) -> HandlerResult {
        let registered = Rc::clone(&self.task);
        context.spawn_local_registered(
            wait_for_test_wake(),
            move |task| registered.set(Some(task)),
            |()| {},
        );
        HandlerResult::Success
    }

    fn handler_removed(&mut self) {
        drop(self.task.take());
    }
}

/// Completes after [`rust_tail_endpoint_wake_waiting_task_test`].
fn wait_for_test_wake() -> impl Future<Output = ()> {
    let mut is_first_poll = true;
    std::future::poll_fn(move |cx| {
        if std::mem::take(&mut is_first_poll) {
            *lock_waiting_task_waker() = Some(cx.waker().clone());
            Poll::Pending
        } else {
            Poll::Ready(())
        }
    })
}

fn lock_waiting_task_waker() -> MutexGuard<'static, Option<Waker>> {
    WAITING_TASK_WAKER
        .lock()
        .unwrap_or_else(|error| error.into_inner())
}

pub fn rust_tail_endpoint_new_two_writes_test(
    second: cxx::UniquePtr<ffi::IOBuf>,
) -> Box<RustTailEndpointOpaque> {
    box_tail_endpoint(TwoWritesTail {
        second: Some(BytesPtr::new(second)),
    })
}

pub fn rust_tail_endpoint_new_write_after_close_test() -> Box<RustTailEndpointOpaque> {
    box_tail_endpoint(WriteAfterCloseTail)
}

pub fn rust_tail_endpoint_new_write_before_take_test(
    answer: cxx::UniquePtr<ffi::IOBuf>,
) -> Box<RustTailEndpointOpaque> {
    box_tail_endpoint(WriteBeforeTakeTail {
        answer: Some(BytesPtr::new(answer)),
    })
}

pub fn rust_tail_endpoint_last_write_test_result() -> i32 {
    LAST_WRITE_RESULT.load(Ordering::Relaxed)
}

pub fn rust_tail_endpoint_new_waiting_task_test() -> Box<RustTailEndpointOpaque> {
    box_tail_endpoint(WaitingTaskTail)
}

pub fn rust_tail_endpoint_new_cancelled_task_test() -> Box<RustTailEndpointOpaque> {
    box_tail_endpoint(CancelledTaskTail::default())
}

/// Wakes the last waiting task on the calling thread, and drops its waker.
pub fn rust_tail_endpoint_wake_waiting_task_test() {
    let waker = lock_waiting_task_waker().take();
    waker.expect("a task must wait").wake();
}
