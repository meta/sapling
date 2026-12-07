/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Helpers for unit tests that start processes. Tests run as threads of one
//! process, so a child that one test forks briefly holds copies of every
//! file descriptor that other tests have open, until the child execs.

use std::path::PathBuf;
use std::process::Child;
use std::process::Command;
use std::time::Duration;
use std::time::Instant;

use crate::services;

/// Start `sleep 30`, returning it once `/proc/<pid>/exe` names it, with the
/// path it was started from. A child started without a `pre_exec` hook
/// lets its parent run on before its exec has replaced the test binary.
pub(crate) fn spawn_sleep() -> (Child, PathBuf) {
    let sleep = std::env::var_os("PATH")
        .and_then(|paths| {
            std::env::split_paths(&paths)
                .map(|dir| dir.join("sleep"))
                .find(|path| path.is_file())
        })
        .expect("sleep is on PATH");
    let mut child = Command::new(&sleep).arg("30").spawn().expect("spawn sleep");
    let pid = i32::try_from(child.id()).expect("a pid fits in an i32");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !services::exe_matches(pid, &sleep) {
        if Instant::now() >= deadline {
            child.kill().ok();
            child.wait().ok();
            panic!("pid {pid} never showed as {}", sleep.display());
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    (child, sleep)
}

/// Run `f` again while it fails with "Text file busy": a child another test
/// forks can hold a script this test has just written open for writing.
pub(crate) fn retry_while_busy<T>(mut f: impl FnMut() -> anyhow::Result<T>) -> anyhow::Result<T> {
    for _ in 0..100 {
        match f() {
            Err(err) if is_busy(&err) => std::thread::sleep(Duration::from_millis(10)),
            result => return result,
        }
    }
    f()
}

fn is_busy(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .and_then(std::io::Error::raw_os_error)
            == Some(libc::ETXTBSY)
    })
}
