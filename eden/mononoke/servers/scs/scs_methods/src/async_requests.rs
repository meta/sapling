/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::sync::Arc;

use async_requests::AsyncMethodRequestQueue;
use async_requests::PollError;
use async_requests::types::Request;
use async_requests::types::ThriftParams;
use async_requests::types::Token;
use context::CoreContext;
use mononoke_api::RepositoryId;
use source_control as thrift;

use crate::source_control_impl::SourceControlServiceImpl;

fn async_requests_disabled() -> scs_errors::ServiceError {
    scs_errors::internal_error(
        "Method is not supported when async requests are disabled".to_string(),
    )
    .into()
}

pub(crate) async fn enqueue<P: ThriftParams>(
    ctx: &CoreContext,
    queue: &Option<Arc<AsyncMethodRequestQueue>>,
    repo_id: Option<&RepositoryId>,
    params: P,
) -> Result<<<P::R as Request>::Token as Token>::ThriftToken, scs_errors::ServiceError> {
    match queue {
        Some(queue) => queue
            .enqueue(ctx, repo_id, params)
            .await
            .map(|res| res.into_thrift())
            .map_err(|e| {
                scs_errors::internal_error(format!("Failed to enqueue the request: {e:#}")).into()
            }),
        None => Err(async_requests_disabled()),
    }
}

impl SourceControlServiceImpl {
    /// Poll for the result of an async request. Polling returns the result
    /// and marks the request as polled, so the caller must first be able to
    /// open the repo the request was enqueued for.
    pub(crate) async fn poll_async_request<T: Token>(
        &self,
        ctx: &CoreContext,
        token: T,
    ) -> Result<<T::R as Request>::PollResponse, scs_errors::ServiceError> {
        let queue = self
            .async_requests_queue
            .as_ref()
            .ok_or_else(async_requests_disabled)?;

        let repo_id = queue
            .request_repo_id(ctx, &token)
            .await
            .map_err(poll_error)?
            .ok_or_else(|| scs_errors::internal_error("async request has no repo"))?;
        let (repo_name, _) = self
            .configs
            .get_or_load_repo_config_by_id(repo_id.id())
            .map_err(|_| scs_errors::repo_not_found(repo_id.to_string()))?;
        self.repo(
            ctx.clone(),
            &thrift::RepoSpecifier {
                name: repo_name,
                ..Default::default()
            },
        )
        .await?;

        queue.poll(ctx, token).await.map_err(poll_error)
    }
}

fn poll_error(err: PollError) -> scs_errors::ServiceError {
    match err {
        PollError::Poll(err) => {
            scs_errors::poll_error(format!("Failed to poll the results: {err}")).into()
        }
        PollError::Fatal(err) => err.into(),
    }
}
