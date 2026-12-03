/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Subcommand registry. Each module owns its clap arguments and its
//! `run` function, following the layout of the SCSC client
//! (`eden/mononoke/clients/scsc/src/commands`): adding a command is a
//! new file here plus one variant in `main.rs`'s `Commands` enum.
//! Shared domain logic lives in the crate-level modules (`deployment`,
//! `config`, `services`, `clients`, `buck`), not in the commands.

pub(crate) mod binaries;
pub(crate) mod client;
pub(crate) mod config;
pub(crate) mod create_repo;
pub(crate) mod debug;
pub(crate) mod env;
pub(crate) mod init;
pub(crate) mod knobs;
pub(crate) mod logs;
pub(crate) mod passthrough;
pub(crate) mod port;
pub(crate) mod start;
pub(crate) mod status;
