/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::path::PathBuf;

use clap::Args;

/// Command line arguments for the debug socket
#[derive(Args, Debug)]
pub struct DebugSocketArgs {
    /// Serve debug commands, such as waiting for config changes to apply, on a
    /// Unix domain socket at this path. For local deployments and tests.
    #[clap(long, value_name = "PATH", help_heading = "DEBUG OPTIONS")]
    pub debug_socket: Option<PathBuf>,
}
