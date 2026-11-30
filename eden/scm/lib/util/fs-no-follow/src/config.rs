/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::io;
use std::ops::ControlFlow;
use std::sync::OnceLock;

#[derive(Clone, Copy, Debug)]
pub struct Config {
    pub on_error: Option<fn(&io::Error, retries: usize) -> ControlFlow<()>>,
    pub on_success: Option<fn(retries: usize)>,
    pub default_dir_mode: u32,
}

static DEFAULT: OnceLock<Config> = OnceLock::new();

impl Config {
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
