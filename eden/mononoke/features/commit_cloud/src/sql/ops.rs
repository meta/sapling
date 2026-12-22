/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use async_trait::async_trait;
use context::CoreContext;
use sql_ext::Connection;
use sql_ext::SqlConnections;
use sql_ext::Transaction;

use crate::ctx::CommitCloudContext;

/// How up to date a read must be.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Freshness {
    /// Read from the primary database, which has every committed write. Use
    /// it only for reads that must see the latest writes.
    MostRecent,
    /// Read from a replica, which can lag behind the primary.
    MaybeStale,
}

pub struct SqlCommitCloud {
    pub connections: SqlConnections,
}

impl SqlCommitCloud {
    pub fn new(connections: SqlConnections) -> Self {
        Self { connections }
    }

    /// The connection for a read of the given freshness.
    pub fn read_connection(&self, freshness: Freshness) -> &Connection {
        match freshness {
            Freshness::MaybeStale => &self.connections.read_connection,
            Freshness::MostRecent => &self.connections.read_master_connection,
        }
    }
}

#[async_trait]
pub trait Get<T = Self> {
    async fn get(
        &self,
        ctx: &CoreContext,
        freshness: Freshness,
        reponame: String,
        workspace: String,
    ) -> anyhow::Result<Vec<T>>;
}

#[async_trait]
pub trait GetAsMap<T = Self> {
    async fn get_as_map(
        &self,
        ctx: &CoreContext,
        reponame: String,
        workspace: String,
    ) -> anyhow::Result<T>;
}

#[async_trait]
pub trait GenericGet<T = Self> {
    type GetArgs;
    type GetOutput;
    async fn get(
        &self,
        ctx: &CoreContext,
        freshness: Freshness,
        reponame: String,
        workspace: String,
        args: Self::GetArgs,
    ) -> anyhow::Result<Vec<Self::GetOutput>>;
}

#[async_trait]
pub trait Insert<T = Self> {
    async fn insert(
        &self,
        txn: Transaction,
        reponame: String,
        workspace: String,
        data: T,
    ) -> anyhow::Result<Transaction>;
}

#[async_trait]
pub trait Update<T = Self> {
    type UpdateArgs;
    async fn update(
        &self,
        txn: Transaction,
        _ctx: &CoreContext,
        cc_ctx: CommitCloudContext,
        args: Self::UpdateArgs,
    ) -> anyhow::Result<(Transaction, u64)>;
}

#[async_trait]
pub trait Delete<T = Self> {
    type DeleteArgs;
    async fn delete(
        &self,
        txn: Transaction,
        reponame: String,
        workspace: String,
        args: Self::DeleteArgs,
    ) -> anyhow::Result<Transaction>;
}

trait SqlCommitCloudOps<T> = Get<T> + Update<T> + Insert<T> + Delete<T>;
trait ImmutableSqlCommitCloudOps<T> = Get<T> + Update<T> + Insert<T>;
