/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::time::Duration;

use anyhow::Error;
use mononoke_types::ChangesetId;
use mononoke_types::RepositoryId;
use shared_error::std::SharedError;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum DerivationError {
    #[error("Derivation of {0} is not enabled for repo={2} repoid={1}")]
    Disabled(&'static str, RepositoryId, String),
    #[error("Derivation of {0} timed out after {1:?}")]
    Timeout(&'static str, Duration),
    #[error("Derivation of {0} failed after {1} attempts")]
    Failed(&'static str, u32, #[source] Error),
    #[error("Derivation of {0} for {1} is blocked in config")]
    Blocked(&'static str, ChangesetId),
    #[error("{0} is FROZEN in repo={2} repoid={1}: it is read but never derived")]
    Frozen(&'static str, RepositoryId, String),
    #[error(transparent)]
    Error(#[from] Error),
}

pub type SharedDerivationError = SharedError<DerivationError>;
