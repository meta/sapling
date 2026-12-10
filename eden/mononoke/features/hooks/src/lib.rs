/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#![cfg_attr(not(fbcode_build), allow(unused_crate_dependencies))]

pub mod errors;
#[cfg(fbcode_build)]
mod facebook;
pub mod hook_loader;
mod hook_messages;
mod hook_options;
mod implementations;
mod lua_pattern;
#[cfg(test)]
mod testlib;

pub use hook_manager::BookmarkHook;
pub use hook_manager::ChangesetHook;
pub use hook_manager::CrossRepoPushSource;
pub use hook_manager::FileHook;
pub use hook_manager::HookExecution;
pub use hook_manager::HookExecutionPurpose;
pub use hook_manager::HookManager;
pub use hook_manager::HookManagerError;
pub use hook_manager::HookOutcome;
pub use hook_manager::HookOutcomeSink;
pub use hook_manager::HookRejection;
pub use hook_manager::HookRejectionInfo;
pub use hook_manager::HookRejectionMessage;
pub use hook_manager::HookRepo;
pub use hook_manager::HookResult;
pub use hook_manager::HookRunSummary;
pub use hook_manager::LogOnlyRejections;
pub use hook_manager::PathContent;
pub use hook_manager::PushAuthoredBy;
pub use hook_manager::Pushvars;
pub use hook_messages::ImplementationMessages;
pub use hook_messages::MessageDescription;
pub use hook_messages::ParamDescription;
pub use hook_messages::all_hook_messages;
pub use hook_options::typed_options_as_json;
pub use implementations::deny_files::DenyFiles;
pub use metaconfig_types::HookConfig;
