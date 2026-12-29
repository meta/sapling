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

use std::mem::MaybeUninit;

use crate::ffi::ffi;

pub(crate) struct TaskToken {
    task: Option<usize>,
    run: fn(usize),
    cancel: fn(usize),
}

impl TaskToken {
    pub(crate) fn new(task: usize, run: fn(usize), cancel: fn(usize)) -> Self {
        Self {
            task: Some(task),
            run,
            cancel,
        }
    }

    #[cfg(test)]
    pub(crate) fn run(mut self) {
        (self.run)(self.task.take().expect("task token must own a task"));
    }

    fn into_parts(mut self) -> (usize, fn(usize), fn(usize)) {
        (
            self.task.take().expect("task token must own a task"),
            self.run,
            self.cancel,
        )
    }
}

impl Drop for TaskToken {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            (self.cancel)(task);
        }
    }
}

pub(crate) trait Scheduler: Send + Sync + 'static {
    fn enqueue(&self, task: TaskToken);
}

impl<F> Scheduler for F
where
    F: Fn(TaskToken) + Send + Sync + 'static,
{
    fn enqueue(&self, task: TaskToken) {
        self(task);
    }
}

/// Queues the polls of one task on its EventBase.
///
/// It also keeps the EventBase alive. A tail can cancel its task while a waker on
/// another thread queues a poll, and a cancelled task no longer keeps the
/// EventBase alive. Without the scheduler's `KeepAlive`, the waker could then use a
/// destroyed EventBase.
pub(crate) struct EventBaseScheduler {
    event_base_keep_alive: MaybeUninit<usize>,
}

impl EventBaseScheduler {
    /// # Safety
    ///
    /// `event_base` must be live.
    pub(crate) unsafe fn new(event_base: *mut ffi::EventBase) -> Self {
        let mut event_base_keep_alive = MaybeUninit::uninit();
        // SAFETY: the caller promises a live EventBase, and the storage has room
        // for one `usize`.
        unsafe {
            ffi::init_event_base_keep_alive(event_base, event_base_keep_alive.as_mut_ptr());
        }
        Self {
            event_base_keep_alive,
        }
    }
}

impl Drop for EventBaseScheduler {
    fn drop(&mut self) {
        // SAFETY: `new` constructed the `KeepAlive`, and only this call destroys
        // it.
        unsafe { ffi::destroy_event_base_keep_alive(self.event_base_keep_alive.as_mut_ptr()) };
    }
}

impl Scheduler for EventBaseScheduler {
    fn enqueue(&self, task: TaskToken) {
        let (task, run, cancel) = task.into_parts();
        // SAFETY: the `KeepAlive` is live until `self` is dropped. Native code
        // consumes the task's Arc reference exactly once through either run or
        // cancel.
        unsafe {
            ffi::enqueue_in_event_base(self.event_base_keep_alive.as_ptr(), task, run, cancel);
        }
    }
}
