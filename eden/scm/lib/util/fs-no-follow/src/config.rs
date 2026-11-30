/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::io;
use std::ops::ControlFlow;
use std::sync::OnceLock;

/// Per-root configuration for no-follow filesystem operations.
#[derive(Clone, Copy, Debug)]
pub struct Config {
    /// Called after an I/O error to decide whether to retry.
    ///
    /// Return [`ControlFlow::Continue`] to retry, or [`ControlFlow::Break`] to
    /// return the original error. `retries` counts the retries already made:
    /// it is `0` on the first error.
    pub on_error: Option<fn(&io::Error, retries: usize) -> ControlFlow<()>>,
    /// Called when an operation succeeds after one or more retries.
    ///
    /// `retries` is the number of retries made before success.
    pub on_success: Option<fn(retries: usize)>,
    /// Mode used by directory-creating operations when no explicit mode is provided.
    pub default_dir_mode: u32,
}

static DEFAULT: OnceLock<Config> = OnceLock::new();

impl Config {
    /// Set the process-wide default config.
    ///
    /// Existing [`NoFollowRoot`](crate::NoFollowRoot) values keep the config
    /// they were created with. This returns `Err(config)` if the default was
    /// already set.
    pub fn set_default(config: Config) -> Result<(), Config> {
        DEFAULT.set(config)
    }
}

impl Default for Config {
    fn default() -> Self {
        const BUILTIN_DEFAULT: Config = Config {
            on_error: None,
            on_success: None,
            default_dir_mode: 0o755,
        };
        *DEFAULT.get().unwrap_or(&BUILTIN_DEFAULT)
    }
}
