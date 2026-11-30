/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#![deny(missing_docs)]

//! File operations that do not follow symlinks below a root directory.
//!
//! The root path itself is opened normally and may traverse symlinks. All
//! paths passed to [`NoFollowRoot`] methods are converted to [`CheckedRelPath`]
//! before any filesystem operation.

use std::ffi::OsStr;
use std::io;
use std::ops::ControlFlow;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;

mod config;
mod path_error;
#[cfg(test)]
mod tests;
mod types;
#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

pub use config::Config;
pub use path_error::PathErrorDetails;
pub use path_error::is_symlink_traversal_error;
pub use path_error::path_error_details;
pub use types::LiteMetadata;
pub use types::OpenFlags;
#[cfg(unix)]
pub use unix::AtomicReplaceFile;
#[cfg(unix)]
pub use unix::NoFollowRoot;
#[cfg(windows)]
pub use windows::AtomicReplaceFile;
#[cfg(windows)]
pub use windows::NoFollowRoot;

/// A verified repository-relative path that cannot escape upward.
///
/// This path is relative, non-empty, and contains no `..` components. It may be
/// constructed by validating a [`Path`], or by another crate from a stronger
/// path type that already enforces the same invariant.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct CheckedRelPath<'a>(&'a Path);

impl<'a> CheckedRelPath<'a> {
    /// Construct a path from an already-verified relative path.
    ///
    /// This is intended for stronger path newtypes, such as repository path
    /// types, that already reject absolute paths and `..`. Callers must be
    /// aware of platform-specific path separators and platform-specific file
    /// name syntax: on Windows, every component must reject `:` so the path
    /// cannot name an NTFS alternate data stream.
    pub fn from_verified_relative(path: &'a Path) -> Self {
        Self(path)
    }

    /// Return the checked relative path.
    pub fn as_path(&self) -> &Path {
        self.0
    }
}

impl<'a> TryFrom<&'a Path> for CheckedRelPath<'a> {
    type Error = io::Error;

    fn try_from(path: &'a Path) -> io::Result<Self> {
        let has_normal_component =
            path.components()
                .try_fold(false, |has_normal, component| match component {
                    Component::Normal(component) => {
                        reject_ntfs_ads_component(path, component)?;
                        Ok(true)
                    }
                    Component::CurDir => Ok(has_normal),
                    Component::ParentDir => Err(invalid_path(path, "path contains `..`")),
                    Component::RootDir | Component::Prefix(_) => {
                        Err(invalid_path(path, "path must be relative"))
                    }
                })?;

        if !has_normal_component {
            return Err(invalid_path(path, "path must name a file or directory"));
        }

        Ok(Self(path))
    }
}

impl<'a> TryFrom<&'a PathBuf> for CheckedRelPath<'a> {
    type Error = io::Error;

    fn try_from(path: &'a PathBuf) -> io::Result<Self> {
        path.as_path().try_into()
    }
}

fn invalid_path(path: &Path, message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, format!("{message}: {path:?}"))
}

fn reject_ntfs_ads_component(path: &Path, component: &OsStr) -> io::Result<()> {
    #[cfg(windows)]
    if component.as_encoded_bytes().contains(&b':') {
        return Err(invalid_path(
            path,
            "path component contains NTFS alternate data stream separator `:`",
        ));
    }

    #[cfg(not(windows))]
    let _ = component;

    let _ = path;
    Ok(())
}

fn retry_io<F, T>(config: &Config, mut io_operation: F) -> io::Result<T>
where
    F: FnMut() -> io::Result<T>,
{
    let mut retries = 0;
    loop {
        match io_operation() {
            Ok(value) => {
                if retries > 0
                    && let Some(on_success) = config.on_success
                {
                    on_success(retries);
                }
                return Ok(value);
            }
            Err(err) => {
                let Some(on_error) = config.on_error else {
                    return Err(err);
                };
                match on_error(&err, retries) {
                    ControlFlow::Continue(()) => retries += 1,
                    ControlFlow::Break(()) => return Err(err),
                }
            }
        }
    }
}

#[cfg(any(unix, windows))]
#[doc(hidden)]
/// Convert platform-specific "not a directory" errors to `NotFound`.
pub fn normalize_not_directory(err: io::Error) -> io::Error {
    // Used by `symlink_metadata(path)`.
    // If `path` contains a directory that doesn't actually exist on disk, it surfaces as a
    // NotADirectory error. This error type is unstable and can't actually be matched on.
    // See https://github.com/rust-lang/rust/issues/86442
    // For now, let's convert it to a NotFound error, users probably want to treat it as such.
    #[cfg(unix)]
    const NOTDIR: i32 = 20; // ENOTDIR
    #[cfg(windows)]
    const NOTDIR: i32 = 267; // ERROR_DIRECTORY
    #[cfg(windows)]
    const PATH_NOT_FOUND: i32 = 3; // ERROR_PATH_NOT_FOUND

    match err.raw_os_error() {
        Some(errno) if errno == NOTDIR => io::Error::new(io::ErrorKind::NotFound, err),
        #[cfg(windows)]
        Some(errno) if errno == PATH_NOT_FOUND => io::Error::new(io::ErrorKind::NotFound, err),
        _ => err,
    }
}

#[cfg(not(any(unix, windows)))]
#[doc(hidden)]
/// Return the error unchanged on unsupported platforms.
pub fn normalize_not_directory(err: io::Error) -> io::Error {
    err
}

#[cfg(test)]
mod retry_tests {
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;

    use super::*;

    static SUCCESS_RETRIES: AtomicUsize = AtomicUsize::new(0);

    fn retry_once(_err: &io::Error, retries: usize) -> ControlFlow<()> {
        if retries == 0 {
            ControlFlow::Continue(())
        } else {
            ControlFlow::Break(())
        }
    }

    fn record_success(retries: usize) {
        SUCCESS_RETRIES.store(retries, Ordering::SeqCst);
    }

    #[test]
    fn retry_io_reports_success_after_retry() -> io::Result<()> {
        SUCCESS_RETRIES.store(0, Ordering::SeqCst);
        let config = Config {
            on_error: Some(retry_once),
            on_success: Some(record_success),
            default_dir_mode: Config::default().default_dir_mode,
        };
        let mut calls = 0;

        retry_io(&config, || {
            calls += 1;
            if calls == 1 {
                Err(io::Error::new(io::ErrorKind::TimedOut, "try again"))
            } else {
                Ok(())
            }
        })?;

        assert_eq!(calls, 2);
        assert_eq!(SUCCESS_RETRIES.load(Ordering::SeqCst), 1);
        Ok(())
    }
}
