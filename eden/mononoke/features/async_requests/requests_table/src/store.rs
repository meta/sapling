/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use async_trait::async_trait;
use context::CoreContext;
use metaconfig_types::OssRemoteDatabaseConfig;
use metaconfig_types::OssRemoteMetadataDatabaseConfig;
use metaconfig_types::RemoteDatabaseConfig;
use metaconfig_types::RemoteMetadataDatabaseConfig;
use mononoke_types::RepositoryId;
use mononoke_types::Timestamp;
use sql_construct::SqlConstruct;
use sql_construct::SqlConstructFromMetadataDatabaseConfig;
use sql_ext::Connection;
use sql_ext::SqlConnections;
use sql_ext::mononoke_queries;

use crate::AbandonedRequestAction;
use crate::BlobstoreKey;
use crate::ClaimedBy;
use crate::LongRunningRequestEntry;
use crate::LongRunningRequestsQueue;
use crate::QueueRepoFilter;
use crate::QueueRequestTypeFilter;
use crate::RecentBackfillEntry;
use crate::RequestId;
use crate::RequestStatus;
use crate::RequestType;
use crate::RowId;
use crate::types::QueueStats;
use crate::types::QueueStatsEntry;

mononoke_queries! {
    read TestGetRequest(id: RowId) -> (
        RowId,
        RequestType,
        Option<RepositoryId>,
        BlobstoreKey,
        Option<BlobstoreKey>,
        Timestamp,
        Option<Timestamp>,
        Option<Timestamp>,
        Option<Timestamp>,
        Option<Timestamp>,
        RequestStatus,
        Option<ClaimedBy>,
        Option<u8>,
        Option<Timestamp>,
        Option<RowId>,
        Option<String>,
    ) {
        "SELECT id,
            request_type,
            repo_id,
            args_blobstore_key,
            result_blobstore_key,
            created_at,
            started_processing_at,
            inprogress_last_updated_at,
            ready_at,
            polled_at,
            status,
            claimed_by,
            num_retries,
            failed_at,
            root_request_id,
            created_by
        FROM long_running_request_queue
        WHERE id = {id}"
    }

    read GetRequest(id: RowId, request_type: RequestType) -> (
        RowId,
        RequestType,
        Option<RepositoryId>,
        BlobstoreKey,
        Option<BlobstoreKey>,
        Timestamp,
        Option<Timestamp>,
        Option<Timestamp>,
        Option<Timestamp>,
        Option<Timestamp>,
        RequestStatus,
        Option<ClaimedBy>,
        Option<u8>,
        Option<Timestamp>,
        Option<RowId>,
        Option<String>,
    ) {
        "SELECT id,
            request_type,
            repo_id,
            args_blobstore_key,
            result_blobstore_key,
            created_at,
            started_processing_at,
            inprogress_last_updated_at,
            ready_at,
            polled_at,
            status,
            claimed_by,
            num_retries,
            failed_at,
            root_request_id,
            created_by
        FROM long_running_request_queue
        WHERE id = {id} AND request_type = {request_type}"
    }

    read GetOneNewRequestForReposWithDeps(>list supported_repo_ids: RepositoryId) -> (
        RowId,
        RequestType,
        Option<RepositoryId>,
        BlobstoreKey,
        Option<BlobstoreKey>,
        Timestamp,
        Option<Timestamp>,
        Option<Timestamp>,
        Option<Timestamp>,
        Option<Timestamp>,
        RequestStatus,
        Option<ClaimedBy>,
        Option<u8>,
        Option<Timestamp>,
        Option<RowId>,
        Option<String>,
    ) {
        mysql("SELECT
           q.id,
           q.request_type,
           q.repo_id,
           q.args_blobstore_key,
           q.result_blobstore_key,
           q.created_at,
           q.started_processing_at,
           q.inprogress_last_updated_at,
           q.ready_at,
           q.polled_at,
           q.status,
           q.claimed_by,
           q.num_retries,
           q.failed_at,
           q.root_request_id,
           q.created_by
         FROM long_running_request_queue q
         WHERE q.status = 'new'
           AND q.repo_id IN {supported_repo_ids}
           AND NOT EXISTS (
             SELECT 1 FROM long_running_request_dependencies dep
             JOIN long_running_request_queue parent
               ON dep.depends_on_request_id = parent.id
             WHERE dep.request_id = q.id
               AND parent.status NOT IN ('ready', 'polled')
            )
          ORDER BY q.created_at ASC
          LIMIT 1
          FOR UPDATE SKIP LOCKED
        ")
        sqlite("SELECT
           q.id,
           q.request_type,
           q.repo_id,
           q.args_blobstore_key,
           q.result_blobstore_key,
           q.created_at,
           q.started_processing_at,
           q.inprogress_last_updated_at,
           q.ready_at,
           q.polled_at,
           q.status,
           q.claimed_by,
           q.num_retries,
           q.failed_at,
           q.root_request_id,
           q.created_by
         FROM long_running_request_queue q
         WHERE q.status = 'new'
           AND q.repo_id IN {supported_repo_ids}
           AND NOT EXISTS (
             SELECT 1 FROM long_running_request_dependencies dep
             JOIN long_running_request_queue parent
               ON dep.depends_on_request_id = parent.id
             WHERE dep.request_id = q.id
               AND parent.status NOT IN ('ready', 'polled')
            )
          ORDER BY q.created_at ASC
          LIMIT 1
        ")
    }

    read GetOneNewRequestExcludingReposWithDeps(>list excluded_repo_ids: RepositoryId) -> (
        RowId,
        RequestType,
        Option<RepositoryId>,
        BlobstoreKey,
        Option<BlobstoreKey>,
        Timestamp,
        Option<Timestamp>,
        Option<Timestamp>,
        Option<Timestamp>,
        Option<Timestamp>,
        RequestStatus,
        Option<ClaimedBy>,
        Option<u8>,
        Option<Timestamp>,
        Option<RowId>,
        Option<String>,
    ) {
        mysql("SELECT
           q.id,
           q.request_type,
           q.repo_id,
           q.args_blobstore_key,
           q.result_blobstore_key,
           q.created_at,
           q.started_processing_at,
           q.inprogress_last_updated_at,
           q.ready_at,
           q.polled_at,
           q.status,
           q.claimed_by,
           q.num_retries,
           q.failed_at,
           q.root_request_id,
           q.created_by
         FROM long_running_request_queue q
         WHERE q.status = 'new'
           AND (q.repo_id IS NULL OR q.repo_id NOT IN {excluded_repo_ids})
           AND NOT EXISTS (
             SELECT 1 FROM long_running_request_dependencies dep
             JOIN long_running_request_queue parent
               ON dep.depends_on_request_id = parent.id
             WHERE dep.request_id = q.id
               AND parent.status NOT IN ('ready', 'polled')
            )
          ORDER BY q.created_at ASC
          LIMIT 1
          FOR UPDATE SKIP LOCKED
        ")
        sqlite("SELECT
           q.id,
           q.request_type,
           q.repo_id,
           q.args_blobstore_key,
           q.result_blobstore_key,
           q.created_at,
           q.started_processing_at,
           q.inprogress_last_updated_at,
           q.ready_at,
           q.polled_at,
           q.status,
           q.claimed_by,
           q.num_retries,
           q.failed_at,
           q.root_request_id,
           q.created_by
         FROM long_running_request_queue q
         WHERE q.status = 'new'
           AND (q.repo_id IS NULL OR q.repo_id NOT IN {excluded_repo_ids})
           AND NOT EXISTS (
             SELECT 1 FROM long_running_request_dependencies dep
             JOIN long_running_request_queue parent
               ON dep.depends_on_request_id = parent.id
             WHERE dep.request_id = q.id
               AND parent.status NOT IN ('ready', 'polled')
            )
          ORDER BY q.created_at ASC
          LIMIT 1
        ")
    }

    read GetOneNewRequestWithDeps() -> (
        RowId,
        RequestType,
        Option<RepositoryId>,
        BlobstoreKey,
        Option<BlobstoreKey>,
        Timestamp,
        Option<Timestamp>,
        Option<Timestamp>,
        Option<Timestamp>,
        Option<Timestamp>,
        RequestStatus,
        Option<ClaimedBy>,
        Option<u8>,
        Option<Timestamp>,
        Option<RowId>,
        Option<String>,
    ) {
        mysql("SELECT
           q.id,
           q.request_type,
           q.repo_id,
           q.args_blobstore_key,
           q.result_blobstore_key,
           q.created_at,
           q.started_processing_at,
           q.inprogress_last_updated_at,
           q.ready_at,
           q.polled_at,
           q.status,
           q.claimed_by,
           q.num_retries,
           q.failed_at,
           q.root_request_id,
           q.created_by
         FROM long_running_request_queue q
         WHERE q.status = 'new'
           AND NOT EXISTS (
             SELECT 1 FROM long_running_request_dependencies dep
             JOIN long_running_request_queue parent
               ON dep.depends_on_request_id = parent.id
             WHERE dep.request_id = q.id
               AND parent.status NOT IN ('ready', 'polled')
            )
          ORDER BY q.created_at ASC
          LIMIT 1
          FOR UPDATE SKIP LOCKED
        ")
        sqlite("SELECT
           q.id,
           q.request_type,
           q.repo_id,
           q.args_blobstore_key,
           q.result_blobstore_key,
           q.created_at,
           q.started_processing_at,
           q.inprogress_last_updated_at,
           q.ready_at,
           q.polled_at,
           q.status,
           q.claimed_by,
           q.num_retries,
           q.failed_at,
           q.root_request_id,
           q.created_by
         FROM long_running_request_queue q
         WHERE q.status = 'new'
           AND NOT EXISTS (
             SELECT 1 FROM long_running_request_dependencies dep
             JOIN long_running_request_queue parent
               ON dep.depends_on_request_id = parent.id
             WHERE dep.request_id = q.id
               AND parent.status NOT IN ('ready', 'polled')
            )
          ORDER BY q.created_at ASC
          LIMIT 1
        ")
    }

    // Claim queries with both repo and request type filtering.
    // The type filter is always resolved to an explicit IN-list by the caller
    // (via QueueRequestTypeFilter::resolve_to_include_list), avoiding the need
    // for separate IN/NOT IN query variants.
    read GetOneNewRequestForReposFilteredTypes(>list supported_repo_ids: RepositoryId >list request_types: RequestType) -> (
        RowId, RequestType, Option<RepositoryId>, BlobstoreKey, Option<BlobstoreKey>,
        Timestamp, Option<Timestamp>, Option<Timestamp>, Option<Timestamp>, Option<Timestamp>,
        RequestStatus, Option<ClaimedBy>, Option<u8>, Option<Timestamp>, Option<RowId>,
        Option<String>,
    ) {
        mysql("SELECT q.id, q.request_type, q.repo_id, q.args_blobstore_key, q.result_blobstore_key,
           q.created_at, q.started_processing_at, q.inprogress_last_updated_at, q.ready_at,
           q.polled_at, q.status, q.claimed_by, q.num_retries, q.failed_at, q.root_request_id,
           q.created_by
         FROM long_running_request_queue q
         WHERE q.status = 'new'
           AND q.repo_id IN {supported_repo_ids}
           AND q.request_type IN {request_types}
           AND NOT EXISTS (
             SELECT 1 FROM long_running_request_dependencies dep
             JOIN long_running_request_queue parent ON dep.depends_on_request_id = parent.id
             WHERE dep.request_id = q.id AND parent.status NOT IN ('ready', 'polled'))
         ORDER BY q.created_at ASC LIMIT 1 FOR UPDATE SKIP LOCKED")
        sqlite("SELECT q.id, q.request_type, q.repo_id, q.args_blobstore_key, q.result_blobstore_key,
           q.created_at, q.started_processing_at, q.inprogress_last_updated_at, q.ready_at,
           q.polled_at, q.status, q.claimed_by, q.num_retries, q.failed_at, q.root_request_id,
           q.created_by
         FROM long_running_request_queue q
         WHERE q.status = 'new'
           AND q.repo_id IN {supported_repo_ids}
           AND q.request_type IN {request_types}
           AND NOT EXISTS (
             SELECT 1 FROM long_running_request_dependencies dep
             JOIN long_running_request_queue parent ON dep.depends_on_request_id = parent.id
             WHERE dep.request_id = q.id AND parent.status NOT IN ('ready', 'polled'))
         ORDER BY q.created_at ASC LIMIT 1")
    }

    read GetOneNewRequestExcludingReposFilteredTypes(>list excluded_repo_ids: RepositoryId >list request_types: RequestType) -> (
        RowId, RequestType, Option<RepositoryId>, BlobstoreKey, Option<BlobstoreKey>,
        Timestamp, Option<Timestamp>, Option<Timestamp>, Option<Timestamp>, Option<Timestamp>,
        RequestStatus, Option<ClaimedBy>, Option<u8>, Option<Timestamp>, Option<RowId>,
        Option<String>,
    ) {
        mysql("SELECT q.id, q.request_type, q.repo_id, q.args_blobstore_key, q.result_blobstore_key,
           q.created_at, q.started_processing_at, q.inprogress_last_updated_at, q.ready_at,
           q.polled_at, q.status, q.claimed_by, q.num_retries, q.failed_at, q.root_request_id,
           q.created_by
         FROM long_running_request_queue q
         WHERE q.status = 'new'
           AND (q.repo_id IS NULL OR q.repo_id NOT IN {excluded_repo_ids})
           AND q.request_type IN {request_types}
           AND NOT EXISTS (
             SELECT 1 FROM long_running_request_dependencies dep
             JOIN long_running_request_queue parent ON dep.depends_on_request_id = parent.id
             WHERE dep.request_id = q.id AND parent.status NOT IN ('ready', 'polled'))
         ORDER BY q.created_at ASC LIMIT 1 FOR UPDATE SKIP LOCKED")
        sqlite("SELECT q.id, q.request_type, q.repo_id, q.args_blobstore_key, q.result_blobstore_key,
           q.created_at, q.started_processing_at, q.inprogress_last_updated_at, q.ready_at,
           q.polled_at, q.status, q.claimed_by, q.num_retries, q.failed_at, q.root_request_id,
           q.created_by
         FROM long_running_request_queue q
         WHERE q.status = 'new'
           AND (q.repo_id IS NULL OR q.repo_id NOT IN {excluded_repo_ids})
           AND q.request_type IN {request_types}
           AND NOT EXISTS (
             SELECT 1 FROM long_running_request_dependencies dep
             JOIN long_running_request_queue parent ON dep.depends_on_request_id = parent.id
             WHERE dep.request_id = q.id AND parent.status NOT IN ('ready', 'polled'))
         ORDER BY q.created_at ASC LIMIT 1")
    }

    read GetOneNewRequestFilteredTypes(>list request_types: RequestType) -> (
        RowId, RequestType, Option<RepositoryId>, BlobstoreKey, Option<BlobstoreKey>,
        Timestamp, Option<Timestamp>, Option<Timestamp>, Option<Timestamp>, Option<Timestamp>,
        RequestStatus, Option<ClaimedBy>, Option<u8>, Option<Timestamp>, Option<RowId>,
        Option<String>,
    ) {
        mysql("SELECT q.id, q.request_type, q.repo_id, q.args_blobstore_key, q.result_blobstore_key,
           q.created_at, q.started_processing_at, q.inprogress_last_updated_at, q.ready_at,
           q.polled_at, q.status, q.claimed_by, q.num_retries, q.failed_at, q.root_request_id,
           q.created_by
         FROM long_running_request_queue q
         WHERE q.status = 'new'
           AND q.request_type IN {request_types}
           AND NOT EXISTS (
             SELECT 1 FROM long_running_request_dependencies dep
             JOIN long_running_request_queue parent ON dep.depends_on_request_id = parent.id
             WHERE dep.request_id = q.id AND parent.status NOT IN ('ready', 'polled'))
         ORDER BY q.created_at ASC LIMIT 1 FOR UPDATE SKIP LOCKED")
        sqlite("SELECT q.id, q.request_type, q.repo_id, q.args_blobstore_key, q.result_blobstore_key,
           q.created_at, q.started_processing_at, q.inprogress_last_updated_at, q.ready_at,
           q.polled_at, q.status, q.claimed_by, q.num_retries, q.failed_at, q.root_request_id,
           q.created_by
         FROM long_running_request_queue q
         WHERE q.status = 'new'
           AND q.request_type IN {request_types}
           AND NOT EXISTS (
             SELECT 1 FROM long_running_request_dependencies dep
             JOIN long_running_request_queue parent ON dep.depends_on_request_id = parent.id
             WHERE dep.request_id = q.id AND parent.status NOT IN ('ready', 'polled'))
         ORDER BY q.created_at ASC LIMIT 1")
    }

    // Abandoned request queries with both repo and request type filtering.
    read FindAbandonedRequestsForReposFilteredTypes(abandoned_timestamp: Timestamp, >list repo_ids: RepositoryId >list request_types: RequestType) -> (RowId, RequestType) {
        "SELECT id, request_type FROM long_running_request_queue
         WHERE status = 'inprogress' AND inprogress_last_updated_at <= {abandoned_timestamp}
           AND repo_id IN {repo_ids} AND request_type IN {request_types}"
    }

    read FindAbandonedRequestsExcludingReposFilteredTypes(abandoned_timestamp: Timestamp, >list excluded_repo_ids: RepositoryId >list request_types: RequestType) -> (RowId, RequestType) {
        "SELECT id, request_type FROM long_running_request_queue
         WHERE status = 'inprogress' AND inprogress_last_updated_at <= {abandoned_timestamp}
           AND (repo_id IS NULL OR repo_id NOT IN {excluded_repo_ids})
           AND request_type IN {request_types}"
    }

    read FindAbandonedRequestsFilteredTypes(abandoned_timestamp: Timestamp, >list request_types: RequestType) -> (RowId, RequestType) {
        "SELECT id, request_type FROM long_running_request_queue
         WHERE status = 'inprogress' AND inprogress_last_updated_at <= {abandoned_timestamp}
           AND request_type IN {request_types}"
    }

    write AddRequestWithRepo(request_type: RequestType, repo_id: RepositoryId, args_blobstore_key: BlobstoreKey, created_at: Timestamp, created_by: Option<String>) {
        none,
        "INSERT INTO long_running_request_queue
         (request_type, repo_id, args_blobstore_key, status, created_at, created_by)
         VALUES ({request_type}, {repo_id}, {args_blobstore_key}, 'new', {created_at}, {created_by})
        "
    }

    write AddRequest(request_type: RequestType, args_blobstore_key: BlobstoreKey, created_at: Timestamp, created_by: Option<String>) {
        none,
        "INSERT INTO long_running_request_queue
         (request_type, args_blobstore_key, status, created_at, created_by)
         VALUES ({request_type}, {args_blobstore_key}, 'new', {created_at}, {created_by})
        "
    }

    write AddRequestWithRepoAndRoot(request_type: RequestType, repo_id: RepositoryId, args_blobstore_key: BlobstoreKey, created_at: Timestamp, root_request_id: RowId, created_by: Option<String>) {
        none,
        "INSERT INTO long_running_request_queue
         (request_type, repo_id, args_blobstore_key, status, created_at, root_request_id, created_by)
         VALUES ({request_type}, {repo_id}, {args_blobstore_key}, 'new', {created_at}, {root_request_id}, {created_by})
        "
    }

    read AddRequestWithRepoAndRootIfAbsent(request_type: RequestType, repo_id: RepositoryId, args_blobstore_key: BlobstoreKey, created_at: Timestamp, root_request_id: RowId, created_by: Option<String>) -> (RowId) {
        mysql("INSERT INTO long_running_request_queue
            (request_type, repo_id, args_blobstore_key, status, created_at, root_request_id, created_by)
         VALUES ({request_type}, {repo_id}, {args_blobstore_key}, 'new', {created_at}, {root_request_id}, {created_by})
         ON DUPLICATE KEY UPDATE id = id
         RETURNING id
        ")
        sqlite("INSERT INTO long_running_request_queue
            (request_type, repo_id, args_blobstore_key, status, created_at, root_request_id, created_by)
         VALUES ({request_type}, {repo_id}, {args_blobstore_key}, 'new', {created_at}, {root_request_id}, {created_by})
         ON CONFLICT(root_request_id, request_type, repo_id, args_blobstore_key) DO UPDATE SET id = id
         RETURNING id
        ")
    }

    write AddRequestWithRoot(request_type: RequestType, args_blobstore_key: BlobstoreKey, created_at: Timestamp, root_request_id: RowId, created_by: Option<String>) {
        none,
        "INSERT INTO long_running_request_queue
         (request_type, args_blobstore_key, status, created_at, root_request_id, created_by)
         VALUES ({request_type}, {args_blobstore_key}, 'new', {created_at}, {root_request_id}, {created_by})
        "
    }

    read FindAbandonedRequestsForAnyRepo(abandoned_timestamp: Timestamp) -> (RowId, RequestType) {
        "
        SELECT id, request_type
        FROM long_running_request_queue
        WHERE status = 'inprogress' AND inprogress_last_updated_at <= {abandoned_timestamp}
        "
    }

    read FindAbandonedRequestsForRepos(
        abandoned_timestamp: Timestamp,
        >list repo_ids: RepositoryId
    ) -> (RowId, RequestType) {
        "
        SELECT id, request_type
        FROM long_running_request_queue
        WHERE repo_id IN {repo_ids} AND status = 'inprogress' AND inprogress_last_updated_at <= {abandoned_timestamp}
        "
    }

    read FindAbandonedRequestsExcludingRepos(
        abandoned_timestamp: Timestamp,
        >list excluded_repo_ids: RepositoryId
    ) -> (RowId, RequestType) {
        "
        SELECT id, request_type
        FROM long_running_request_queue
        WHERE (repo_id IS NULL OR repo_id NOT IN {excluded_repo_ids})
          AND status = 'inprogress' AND inprogress_last_updated_at <= {abandoned_timestamp}
        "
    }

    write MarkRequestAsNewAgainIfAbandoned(
        id: RowId,
        request_type: RequestType,
        abandoned_timestamp: Timestamp,
        max_retry_allowed: u8,
    )
    {
        none,
        "UPDATE long_running_request_queue
         SET status = 'new', claimed_by = NULL, inprogress_last_updated_at = NULL, num_retries = COALESCE(num_retries, 0) + 1
         WHERE id = {id} AND request_type = {request_type} AND status = 'inprogress' AND inprogress_last_updated_at <= {abandoned_timestamp}
               AND COALESCE(num_retries, 0) < {max_retry_allowed}
        "
    }

    write MarkRequestInProgress(
        id: RowId,
        request_type: RequestType,
        started_processing_at: Timestamp,
        claimed_by: ClaimedBy,
    ) {
        none,
        "UPDATE long_running_request_queue
         SET started_processing_at = {started_processing_at},
             inprogress_last_updated_at = {started_processing_at},
             status = 'inprogress',
             claimed_by = {claimed_by}
         WHERE id = {id} AND request_type = {request_type} AND status = 'new'
        "
    }

    write UpdateInProgressTimestamp(
        id: RowId,
        request_type: RequestType,
        inprogress_last_updated_at: Timestamp,
    ) {
        none,
        "UPDATE long_running_request_queue
         SET inprogress_last_updated_at = {inprogress_last_updated_at}
         WHERE id = {id} AND request_type = {request_type} AND status = 'inprogress'
        "
    }

    write MarkRequestReady(id: RowId, request_type: RequestType, ready_at: Timestamp, result_blobstore_key: BlobstoreKey) {
        none,
        "UPDATE long_running_request_queue
         SET ready_at = {ready_at}, status = 'ready', result_blobstore_key = {result_blobstore_key}
         WHERE id = {id} AND request_type = {request_type} AND status = 'inprogress'
        "
    }

    write MarkRequestAsNew(id: RowId, request_type: RequestType) {
        none,
        "UPDATE long_running_request_queue
         SET status = 'new'
         WHERE id = {id} AND request_type = {request_type}
        "
    }

    write MarkRequestPolled(id: RowId, request_type: RequestType, polled_at: Timestamp) {
        none,
        "UPDATE long_running_request_queue
         SET polled_at = {polled_at}, status = 'polled'
         WHERE id = {id} AND request_type = {request_type} AND status = 'ready'
        "
    }

    write MarkRequestFailed(id: RowId, request_type: RequestType, failed_at: Timestamp) {
        none,
        "
        UPDATE long_running_request_queue
        SET status = 'failed', failed_at = {failed_at}
        WHERE id = {id} AND request_type = {request_type} AND status = 'inprogress'
        "
    }

    write MarkReadyRequestsFailed(failed_at: Timestamp, >list ids: RowId) {
        none,
        "
        UPDATE long_running_request_queue
        SET status = 'failed', failed_at = {failed_at}
        WHERE status = 'ready' AND id IN {ids}
        "
    }

    write MarkReadyRequestsPolled(polled_at: Timestamp, >list ids: RowId) {
        none,
        "
        UPDATE long_running_request_queue
        SET status = 'polled', polled_at = {polled_at}
        WHERE status = 'ready' AND result_blobstore_key IS NOT NULL AND id IN {ids}
        "
    }

    write MarkRequestAsNewForRetry(id: RowId, request_type: RequestType, num_retries: u8) {
        none,
        "
        UPDATE long_running_request_queue
        SET status = 'new', claimed_by = NULL, inprogress_last_updated_at = NULL, num_retries = {num_retries}
        WHERE id = {id} AND request_type = {request_type} AND status = 'inprogress'
        "
    }

    write TestMark(id: RowId, status: RequestStatus) {
        none,
        "UPDATE long_running_request_queue
         SET status = {status}
         WHERE id = {id}
        "
    }

    read ListRequestsForAnyRepo(last_update_newer_than: Timestamp) -> (
        RowId,
        RequestType,
        Option<RepositoryId>,
        BlobstoreKey,
        Option<BlobstoreKey>,
        Timestamp,
        Option<Timestamp>,
        Option<Timestamp>,
        Option<Timestamp>,
        Option<Timestamp>,
        RequestStatus,
        Option<ClaimedBy>,
        Option<u8>,
        Option<Timestamp>,
        Option<RowId>,
        Option<String>,
    ) {
       mysql( "SELECT id,
            request_type,
            repo_id,
            args_blobstore_key,
            result_blobstore_key,
            created_at,
            started_processing_at,
            inprogress_last_updated_at,
            ready_at,
            polled_at,
            status,
            claimed_by,
            num_retries,
            failed_at,
            root_request_id,
            created_by
        FROM long_running_request_queue
        FORCE INDEX (list_requests_any)
        WHERE (
            inprogress_last_updated_at > {last_update_newer_than} OR
            (status = 'new' AND created_at > {last_update_newer_than})
        )")
        sqlite( "SELECT id,
            request_type,
            repo_id,
            args_blobstore_key,
            result_blobstore_key,
            created_at,
            started_processing_at,
            inprogress_last_updated_at,
            ready_at,
            polled_at,
            status,
            claimed_by,
            num_retries,
            failed_at,
            root_request_id,
            created_by
        FROM long_running_request_queue
        WHERE (
            inprogress_last_updated_at > {last_update_newer_than} OR
            (status = 'new' AND created_at > {last_update_newer_than})
        )")
    }

    read ListRequestsForRepos(last_update_newer_than: Timestamp, >list repo_ids: RepositoryId) -> (
        RowId,
        RequestType,
        Option<RepositoryId>,
        BlobstoreKey,
        Option<BlobstoreKey>,
        Timestamp,
        Option<Timestamp>,
        Option<Timestamp>,
        Option<Timestamp>,
        Option<Timestamp>,
        RequestStatus,
        Option<ClaimedBy>,
        Option<u8>,
        Option<Timestamp>,
        Option<RowId>,
        Option<String>,
    ) {
        mysql("SELECT id,
            request_type,
            repo_id,
            args_blobstore_key,
            result_blobstore_key,
            created_at,
            started_processing_at,
            inprogress_last_updated_at,
            ready_at,
            polled_at,
            status,
            claimed_by,
            num_retries,
            failed_at,
            root_request_id,
            created_by
        FROM long_running_request_queue
        FORCE INDEX (list_requests)
        WHERE repo_id IN {repo_ids} AND (
            inprogress_last_updated_at > {last_update_newer_than} OR
            (status = 'new' AND created_at > {last_update_newer_than})
        )")
        sqlite("SELECT id,
            request_type,
            repo_id,
            args_blobstore_key,
            result_blobstore_key,
            created_at,
            started_processing_at,
            inprogress_last_updated_at,
            ready_at,
            polled_at,
            status,
            claimed_by,
            num_retries,
            failed_at,
            root_request_id,
            created_by
        FROM long_running_request_queue
        WHERE repo_id IN {repo_ids} AND (
            inprogress_last_updated_at > {last_update_newer_than} OR
            (status = 'new' AND created_at > {last_update_newer_than})
        )")
    }

    read ListRequestsExcludingRepos(last_update_newer_than: Timestamp, >list excluded_repo_ids: RepositoryId) -> (
        RowId,
        RequestType,
        Option<RepositoryId>,
        BlobstoreKey,
        Option<BlobstoreKey>,
        Timestamp,
        Option<Timestamp>,
        Option<Timestamp>,
        Option<Timestamp>,
        Option<Timestamp>,
        RequestStatus,
        Option<ClaimedBy>,
        Option<u8>,
        Option<Timestamp>,
        Option<RowId>,
        Option<String>,
    ) {
        mysql("SELECT id,
            request_type,
            repo_id,
            args_blobstore_key,
            result_blobstore_key,
            created_at,
            started_processing_at,
            inprogress_last_updated_at,
            ready_at,
            polled_at,
            status,
            claimed_by,
            num_retries,
            failed_at,
            root_request_id,
            created_by
        FROM long_running_request_queue
        FORCE INDEX (list_requests_any)
        WHERE (repo_id IS NULL OR repo_id NOT IN {excluded_repo_ids}) AND (
            inprogress_last_updated_at > {last_update_newer_than} OR
            (status = 'new' AND created_at > {last_update_newer_than})
        )")
        sqlite("SELECT id,
            request_type,
            repo_id,
            args_blobstore_key,
            result_blobstore_key,
            created_at,
            started_processing_at,
            inprogress_last_updated_at,
            ready_at,
            polled_at,
            status,
            claimed_by,
            num_retries,
            failed_at,
            root_request_id,
            created_by
        FROM long_running_request_queue
        WHERE (repo_id IS NULL OR repo_id NOT IN {excluded_repo_ids}) AND (
            inprogress_last_updated_at > {last_update_newer_than} OR
            (status = 'new' AND created_at > {last_update_newer_than})
        )")
    }

    read ListReadyRequestsAfterId(after_id: RowId, limit: usize) -> (
        RowId,
        RequestType,
        Option<RepositoryId>,
        BlobstoreKey,
        Option<BlobstoreKey>,
        Timestamp,
        Option<Timestamp>,
        Option<Timestamp>,
        Option<Timestamp>,
        Option<Timestamp>,
        RequestStatus,
        Option<ClaimedBy>,
        Option<u8>,
        Option<Timestamp>,
        Option<RowId>,
        Option<String>,
    ) {
        mysql("SELECT id,
            request_type,
            repo_id,
            args_blobstore_key,
            result_blobstore_key,
            created_at,
            started_processing_at,
            inprogress_last_updated_at,
            ready_at,
            polled_at,
            status,
            claimed_by,
            num_retries,
            failed_at,
            root_request_id,
            created_by
        FROM long_running_request_queue
        FORCE INDEX (PRIMARY)
        WHERE status = 'ready' AND id > {after_id}
        ORDER BY id ASC
        LIMIT {limit}")
        sqlite("SELECT id,
            request_type,
            repo_id,
            args_blobstore_key,
            result_blobstore_key,
            created_at,
            started_processing_at,
            inprogress_last_updated_at,
            ready_at,
            polled_at,
            status,
            claimed_by,
            num_retries,
            failed_at,
            root_request_id,
            created_by
        FROM long_running_request_queue
        WHERE status = 'ready' AND id > {after_id}
        ORDER BY id ASC
        LIMIT {limit}")
    }

    read ListOldReadyRequestsForRepos(ready_before: Timestamp, limit: usize, >list repo_ids: RepositoryId) -> (
        RowId,
        RequestType,
        Option<RepositoryId>,
        BlobstoreKey,
        Option<BlobstoreKey>,
        Timestamp,
        Option<Timestamp>,
        Option<Timestamp>,
        Option<Timestamp>,
        Option<Timestamp>,
        RequestStatus,
        Option<ClaimedBy>,
        Option<u8>,
        Option<Timestamp>,
        Option<RowId>,
        Option<String>,
    ) {
        "SELECT id,
            request_type,
            repo_id,
            args_blobstore_key,
            result_blobstore_key,
            created_at,
            started_processing_at,
            inprogress_last_updated_at,
            ready_at,
            polled_at,
            status,
            claimed_by,
            num_retries,
            failed_at,
            root_request_id,
            created_by
        FROM long_running_request_queue
        WHERE status = 'ready' AND repo_id IN {repo_ids} AND ready_at < {ready_before}
        ORDER BY ready_at ASC
        LIMIT {limit}"
    }

    read ListOldReadyRequestsForAllRepos(ready_before: Timestamp, limit: usize) -> (
        RowId,
        RequestType,
        Option<RepositoryId>,
        BlobstoreKey,
        Option<BlobstoreKey>,
        Timestamp,
        Option<Timestamp>,
        Option<Timestamp>,
        Option<Timestamp>,
        Option<Timestamp>,
        RequestStatus,
        Option<ClaimedBy>,
        Option<u8>,
        Option<Timestamp>,
        Option<RowId>,
        Option<String>,
    ) {
        "SELECT id,
            request_type,
            repo_id,
            args_blobstore_key,
            result_blobstore_key,
            created_at,
            started_processing_at,
            inprogress_last_updated_at,
            ready_at,
            polled_at,
            status,
            claimed_by,
            num_retries,
            failed_at,
            root_request_id,
            created_by
        FROM long_running_request_queue
        WHERE status = 'ready' AND ready_at < {ready_before}
        ORDER BY ready_at ASC
        LIMIT {limit}"
    }

    read ListOldReadyRequestsForReposExcludingTypes(ready_before: Timestamp, limit: usize, >list repo_ids: RepositoryId >list excluded_types: RequestType) -> (
        RowId,
        RequestType,
        Option<RepositoryId>,
        BlobstoreKey,
        Option<BlobstoreKey>,
        Timestamp,
        Option<Timestamp>,
        Option<Timestamp>,
        Option<Timestamp>,
        Option<Timestamp>,
        RequestStatus,
        Option<ClaimedBy>,
        Option<u8>,
        Option<Timestamp>,
        Option<RowId>,
        Option<String>,
    ) {
        "SELECT id,
            request_type,
            repo_id,
            args_blobstore_key,
            result_blobstore_key,
            created_at,
            started_processing_at,
            inprogress_last_updated_at,
            ready_at,
            polled_at,
            status,
            claimed_by,
            num_retries,
            failed_at,
            root_request_id,
            created_by
        FROM long_running_request_queue
        WHERE status = 'ready' AND repo_id IN {repo_ids} AND ready_at < {ready_before}
        AND request_type NOT IN {excluded_types}
        ORDER BY ready_at ASC
        LIMIT {limit}"
    }

    read ListOldReadyRequestsForAllReposExcludingTypes(ready_before: Timestamp, limit: usize, >list excluded_types: RequestType) -> (
        RowId,
        RequestType,
        Option<RepositoryId>,
        BlobstoreKey,
        Option<BlobstoreKey>,
        Timestamp,
        Option<Timestamp>,
        Option<Timestamp>,
        Option<Timestamp>,
        Option<Timestamp>,
        RequestStatus,
        Option<ClaimedBy>,
        Option<u8>,
        Option<Timestamp>,
        Option<RowId>,
        Option<String>,
    ) {
        "SELECT id,
            request_type,
            repo_id,
            args_blobstore_key,
            result_blobstore_key,
            created_at,
            started_processing_at,
            inprogress_last_updated_at,
            ready_at,
            polled_at,
            status,
            claimed_by,
            num_retries,
            failed_at,
            root_request_id,
            created_by
        FROM long_running_request_queue
        WHERE status = 'ready' AND ready_at < {ready_before}
        AND request_type NOT IN {excluded_types}
        ORDER BY ready_at ASC
        LIMIT {limit}"
    }

    read ListOldReadyRequestsExcludingRepos(ready_before: Timestamp, limit: usize, >list excluded_repo_ids: RepositoryId) -> (
        RowId,
        RequestType,
        Option<RepositoryId>,
        BlobstoreKey,
        Option<BlobstoreKey>,
        Timestamp,
        Option<Timestamp>,
        Option<Timestamp>,
        Option<Timestamp>,
        Option<Timestamp>,
        RequestStatus,
        Option<ClaimedBy>,
        Option<u8>,
        Option<Timestamp>,
        Option<RowId>,
        Option<String>,
    ) {
        "SELECT id,
            request_type,
            repo_id,
            args_blobstore_key,
            result_blobstore_key,
            created_at,
            started_processing_at,
            inprogress_last_updated_at,
            ready_at,
            polled_at,
            status,
            claimed_by,
            num_retries,
            failed_at,
            root_request_id,
            created_by
        FROM long_running_request_queue
        WHERE status = 'ready' AND (repo_id IS NULL OR repo_id NOT IN {excluded_repo_ids}) AND ready_at < {ready_before}
        ORDER BY ready_at ASC
        LIMIT {limit}"
    }

    read ListOldReadyRequestsExcludingReposExcludingTypes(ready_before: Timestamp, limit: usize, >list excluded_repo_ids: RepositoryId >list excluded_types: RequestType) -> (
        RowId,
        RequestType,
        Option<RepositoryId>,
        BlobstoreKey,
        Option<BlobstoreKey>,
        Timestamp,
        Option<Timestamp>,
        Option<Timestamp>,
        Option<Timestamp>,
        Option<Timestamp>,
        RequestStatus,
        Option<ClaimedBy>,
        Option<u8>,
        Option<Timestamp>,
        Option<RowId>,
        Option<String>,
    ) {
        "SELECT id,
            request_type,
            repo_id,
            args_blobstore_key,
            result_blobstore_key,
            created_at,
            started_processing_at,
            inprogress_last_updated_at,
            ready_at,
            polled_at,
            status,
            claimed_by,
            num_retries,
            failed_at,
            root_request_id,
            created_by
        FROM long_running_request_queue
        WHERE status = 'ready' AND (repo_id IS NULL OR repo_id NOT IN {excluded_repo_ids}) AND ready_at < {ready_before}
        AND request_type NOT IN {excluded_types}
        ORDER BY ready_at ASC
        LIMIT {limit}"
    }

    read GetQueueLengthForRepos(>list repo_ids: RepositoryId) -> (
        RequestStatus, u64
    ) {
        "SELECT status, count(*) FROM long_running_request_queue WHERE repo_id IN {repo_ids} GROUP BY status"
    }

    read GetQueueLengthByRepoForRepos(>list repo_ids: RepositoryId) -> (
        Option<RepositoryId>, RequestStatus, u64
    ) {
        "SELECT repo_id, status, count(*) FROM long_running_request_queue WHERE repo_id IN {repo_ids} GROUP BY repo_id, status"
    }

    read GetQueueLengthForAllRepos() -> (
        RequestStatus, u64
    ) {
        "SELECT status, count(*) FROM long_running_request_queue GROUP BY status"
    }

    read GetQueueLengthByRepoForAllRepos() -> (
        Option<RepositoryId>, RequestStatus, u64
    ) {
        "SELECT repo_id, status, count(*) FROM long_running_request_queue GROUP BY repo_id, status"
    }

    read GetQueueAgeForRepos(>list repo_ids: RepositoryId) -> (
        RequestStatus, u64, Option<u64>, Option<u64>
    ) {
        "SELECT status, min(created_at), min(inprogress_last_updated_at), min(ready_at)
        FROM long_running_request_queue
        WHERE repo_id IN {repo_ids} AND status NOT IN ('polled', 'failed')
        GROUP BY status
        "
    }

    read GetQueueAgeByRepoForRepos(>list repo_ids: RepositoryId) -> (
        Option<RepositoryId>, RequestStatus, u64, Option<u64>, Option<u64>
    ) {
        "SELECT repo_id, status, min(created_at), min(inprogress_last_updated_at), min(ready_at)
        FROM long_running_request_queue
        WHERE repo_id IN {repo_ids} AND status NOT IN ('polled', 'failed')
        GROUP BY repo_id, status
        "
    }

    read GetQueueAgeForAllRepos() -> (
        RequestStatus, u64, Option<u64>, Option<u64>
    ) {
        "SELECT status, min(created_at), min(inprogress_last_updated_at), min(ready_at)
        FROM long_running_request_queue
        WHERE status NOT IN ('polled', 'failed')
        GROUP BY status
        "
    }

    read GetQueueAgeByRepoForAllRepos() -> (
        Option<RepositoryId>, RequestStatus, u64, Option<u64>, Option<u64>
    ) {
        "SELECT repo_id, status, min(created_at), min(inprogress_last_updated_at), min(ready_at)
        FROM long_running_request_queue
        WHERE status NOT IN ('polled', 'failed')
        GROUP BY repo_id, status
        "
    }

    // Variants excluding derived data backfill request types
    read GetQueueLengthForReposExcludingBackfill(>list repo_ids: RepositoryId) -> (
        RequestStatus, u64
    ) {
        "SELECT status, count(*) FROM long_running_request_queue
        WHERE repo_id IN {repo_ids}
        AND request_type NOT IN ('derive_boundaries', 'derive_slice', 'derive_backfill', 'derive_backfill_repo')
        GROUP BY status"
    }

    read GetQueueLengthByRepoForReposExcludingBackfill(>list repo_ids: RepositoryId) -> (
        Option<RepositoryId>, RequestStatus, u64
    ) {
        "SELECT repo_id, status, count(*) FROM long_running_request_queue
        WHERE repo_id IN {repo_ids}
        AND request_type NOT IN ('derive_boundaries', 'derive_slice', 'derive_backfill', 'derive_backfill_repo')
        GROUP BY repo_id, status"
    }

    read GetQueueLengthForAllReposExcludingBackfill() -> (
        RequestStatus, u64
    ) {
        "SELECT status, count(*) FROM long_running_request_queue
        WHERE request_type NOT IN ('derive_boundaries', 'derive_slice', 'derive_backfill', 'derive_backfill_repo')
        GROUP BY status"
    }

    read GetQueueLengthByRepoForAllReposExcludingBackfill() -> (
        Option<RepositoryId>, RequestStatus, u64
    ) {
        "SELECT repo_id, status, count(*) FROM long_running_request_queue
        WHERE request_type NOT IN ('derive_boundaries', 'derive_slice', 'derive_backfill', 'derive_backfill_repo')
        GROUP BY repo_id, status"
    }

    read GetQueueAgeForReposExcludingBackfill(>list repo_ids: RepositoryId) -> (
        RequestStatus, u64, Option<u64>, Option<u64>
    ) {
        "SELECT status, min(created_at), min(inprogress_last_updated_at), min(ready_at)
        FROM long_running_request_queue
        WHERE repo_id IN {repo_ids}
        AND status NOT IN ('polled', 'failed')
        AND request_type NOT IN ('derive_boundaries', 'derive_slice', 'derive_backfill', 'derive_backfill_repo')
        GROUP BY status
        "
    }

    read GetQueueAgeByRepoForReposExcludingBackfill(>list repo_ids: RepositoryId) -> (
        Option<RepositoryId>, RequestStatus, u64, Option<u64>, Option<u64>
    ) {
        "SELECT repo_id, status, min(created_at), min(inprogress_last_updated_at), min(ready_at)
        FROM long_running_request_queue
        WHERE repo_id IN {repo_ids}
        AND status NOT IN ('polled', 'failed')
        AND request_type NOT IN ('derive_boundaries', 'derive_slice', 'derive_backfill', 'derive_backfill_repo')
        GROUP BY repo_id, status
        "
    }

    read GetQueueAgeForAllReposExcludingBackfill() -> (
        RequestStatus, u64, Option<u64>, Option<u64>
    ) {
        "SELECT status, min(created_at), min(inprogress_last_updated_at), min(ready_at)
        FROM long_running_request_queue
        WHERE status NOT IN ('polled', 'failed')
        AND request_type NOT IN ('derive_boundaries', 'derive_slice', 'derive_backfill', 'derive_backfill_repo')
        GROUP BY status
        "
    }

    read GetQueueAgeByRepoForAllReposExcludingBackfill() -> (
        Option<RepositoryId>, RequestStatus, u64, Option<u64>, Option<u64>
    ) {
        "SELECT repo_id, status, min(created_at), min(inprogress_last_updated_at), min(ready_at)
        FROM long_running_request_queue
        WHERE status NOT IN ('polled', 'failed')
        AND request_type NOT IN ('derive_boundaries', 'derive_slice', 'derive_backfill', 'derive_backfill_repo')
        GROUP BY repo_id, status
        "
    }

    write AddDependency(
        request_id: RowId,
        depends_on_request_id: RowId,
    ) {
        insert_or_ignore,
        "{insert_or_ignore} INTO long_running_request_dependencies
         (request_id, depends_on_request_id)
         VALUES ({request_id}, {depends_on_request_id})
        "
    }

    read GetDependencies(request_id: RowId) -> (RowId,) {
        "SELECT depends_on_request_id
         FROM long_running_request_dependencies
         WHERE request_id = {request_id}
        "
    }

    write FailRequestWithCascade(request_id: RowId, failed_at: Timestamp) {
        none,
        "WITH RECURSIVE to_fail(id) AS (
             SELECT {request_id}
             UNION
             SELECT dep.request_id FROM long_running_request_dependencies dep
             JOIN to_fail tf ON dep.depends_on_request_id = tf.id
         )
         UPDATE long_running_request_queue
         SET status = 'failed', failed_at = {failed_at}
         WHERE id IN (SELECT id FROM to_fail)
           AND status IN ('new', 'inprogress')
        "
    }

    read CountInProgressByTypes(>list request_types: RequestType) -> (i64,) {
        mysql("
            SELECT COUNT(*)
            FROM long_running_request_queue
            WHERE status = 'inprogress'
              AND request_type IN {request_types}
        ")
        sqlite("
            SELECT COUNT(*)
            FROM long_running_request_queue
            WHERE status = 'inprogress'
              AND request_type IN {request_types}
        ")
    }

    read GetRequestsByRootRequestId(root_request_id: RowId) -> (
        RowId,
        RequestType,
        Option<RepositoryId>,
        BlobstoreKey,
        Option<BlobstoreKey>,
        Timestamp,
        Option<Timestamp>,
        Option<Timestamp>,
        Option<Timestamp>,
        Option<Timestamp>,
        RequestStatus,
        Option<ClaimedBy>,
        Option<u8>,
        Option<Timestamp>,
        Option<RowId>,
        Option<String>,
    ) {
        "SELECT id,
            request_type,
            repo_id,
            args_blobstore_key,
            result_blobstore_key,
            created_at,
            started_processing_at,
            inprogress_last_updated_at,
            ready_at,
            polled_at,
            status,
            claimed_by,
            num_retries,
            failed_at,
            root_request_id,
            created_by
        FROM long_running_request_queue
        WHERE root_request_id = {root_request_id}"
    }

    write FailNewRequestsByRootId(root_request_id: RowId, failed_at: Timestamp) {
        none,
        "UPDATE long_running_request_queue
         SET status = 'failed', failed_at = {failed_at}
         WHERE root_request_id = {root_request_id} AND status = 'new'"
    }

    read GetBackfillStatsByStatus(root_request_id: RowId) -> (
        RequestType,
        RequestStatus,
        i64,
    ) {
        "SELECT request_type, status, COUNT(*) as count
         FROM long_running_request_queue
         WHERE root_request_id = {root_request_id}
         GROUP BY request_type, status"
    }

    read GetBackfillStatsByRepo(root_request_id: RowId) -> (
        Option<RepositoryId>,
        RequestStatus,
        i64,
    ) {
        "SELECT repo_id, status, COUNT(*) as count
         FROM long_running_request_queue
         WHERE root_request_id = {root_request_id}
           AND repo_id IS NOT NULL
         GROUP BY repo_id, status"
    }

    read GetBackfillTimingStats(root_request_id: RowId) -> (
        i64,
        Option<f64>,
        Option<Timestamp>,
        Option<Timestamp>,
    ) {
        mysql("SELECT
           COUNT(*) as total_completed,
           AVG(TIMESTAMPDIFF(SECOND, COALESCE(started_processing_at, created_at), ready_at)) as avg_duration_seconds,
           MIN(created_at) as min_created_at,
           MAX(ready_at) as max_ready_at
         FROM long_running_request_queue
         WHERE root_request_id = {root_request_id}
           AND status IN ('ready', 'polled')
           AND ready_at IS NOT NULL")

        sqlite("SELECT
           COUNT(*) as total_completed,
           AVG(ready_at - COALESCE(started_processing_at, created_at)) as avg_duration_seconds,
           MIN(created_at) as min_created_at,
           MAX(ready_at) as max_ready_at
         FROM long_running_request_queue
         WHERE root_request_id = {root_request_id}
           AND status IN ('ready', 'polled')
           AND ready_at IS NOT NULL")
    }

    read ListRecentBackfillsWithRepoCount(min_created_at: Timestamp) -> (
        RowId,
        Timestamp,
        RequestStatus,
        i64,
        Option<String>,
        BlobstoreKey,
        i64,
        i64,
        i64,
        i64,
    ) {
        // SUM(CASE WHEN ...) returns DECIMAL in MySQL — CAST to SIGNED so the
        // mysql_async driver decodes it as a long instead of bytes.
        mysql("SELECT root.id,
                root.created_at,
                root.status,
                COUNT(DISTINCT sub.repo_id) as repo_count,
                root.created_by,
                root.args_blobstore_key,
                CAST(SUM(CASE WHEN sub.status = 'new' THEN 1 ELSE 0 END) AS SIGNED) as child_new_count,
                CAST(SUM(CASE WHEN sub.status = 'inprogress' THEN 1 ELSE 0 END) AS SIGNED) as child_inprogress_count,
                CAST(SUM(CASE WHEN sub.status IN ('ready', 'polled') THEN 1 ELSE 0 END) AS SIGNED) as child_ready_count,
                CAST(SUM(CASE WHEN sub.status = 'failed' THEN 1 ELSE 0 END) AS SIGNED) as child_failed_count
         FROM long_running_request_queue root
         LEFT JOIN long_running_request_queue sub ON sub.root_request_id = root.id
         WHERE CAST(root.request_type AS CHAR) = 'derive_backfill'
           AND root.root_request_id IS NULL
           AND root.created_at >= {min_created_at}
         GROUP BY root.id, root.created_at, root.status, root.created_by, root.args_blobstore_key
         ORDER BY root.created_at DESC")

        sqlite("SELECT root.id,
                root.created_at,
                root.status,
                COUNT(DISTINCT sub.repo_id) as repo_count,
                root.created_by,
                root.args_blobstore_key,
                SUM(CASE WHEN sub.status = 'new' THEN 1 ELSE 0 END) as child_new_count,
                SUM(CASE WHEN sub.status = 'inprogress' THEN 1 ELSE 0 END) as child_inprogress_count,
                SUM(CASE WHEN sub.status IN ('ready', 'polled') THEN 1 ELSE 0 END) as child_ready_count,
                SUM(CASE WHEN sub.status = 'failed' THEN 1 ELSE 0 END) as child_failed_count
         FROM long_running_request_queue root
         LEFT JOIN long_running_request_queue sub ON sub.root_request_id = root.id
         WHERE CAST(root.request_type AS CHAR) = 'derive_backfill'
           AND root.root_request_id IS NULL
           AND root.created_at >= {min_created_at}
         GROUP BY root.id, root.created_at, root.status, root.created_by, root.args_blobstore_key
         ORDER BY root.created_at DESC")
    }

    read GetBackfillRepoStats(root_request_id: RowId, repo_id: RepositoryId) -> (
        RequestType,
        RequestStatus,
        i64,
    ) {
        "SELECT request_type, status, COUNT(*) as count
         FROM long_running_request_queue
         WHERE root_request_id = {root_request_id}
           AND repo_id = {repo_id}
         GROUP BY request_type, status"
    }

    read GetBackfillRootEntry(id: RowId) -> (
        RowId,
        RequestType,
        RequestStatus,
        Timestamp,
        BlobstoreKey,
        Option<String>,
    ) {
        "SELECT id, request_type, status, created_at, args_blobstore_key, created_by
         FROM long_running_request_queue
         WHERE id = {id}
           AND CAST(request_type AS CHAR) = 'derive_backfill'
           AND root_request_id IS NULL"
    }
}

fn row_to_entry(
    row: (
        RowId,
        RequestType,
        Option<RepositoryId>,
        BlobstoreKey,
        Option<BlobstoreKey>,
        Timestamp,
        Option<Timestamp>,
        Option<Timestamp>,
        Option<Timestamp>,
        Option<Timestamp>,
        RequestStatus,
        Option<ClaimedBy>,
        Option<u8>,
        Option<Timestamp>,
        Option<RowId>,
        Option<String>,
    ),
) -> LongRunningRequestEntry {
    let (
        id,
        request_type,
        repo_id,
        args_blobstore_key,
        result_blobstore_key,
        created_at,
        started_processing_at,
        inprogress_last_updated_at,
        ready_at,
        polled_at,
        status,
        claimed_by,
        num_retries,
        failed_at,
        root_request_id,
        created_by,
    ) = row;
    LongRunningRequestEntry {
        id,
        repo_id,
        request_type,
        args_blobstore_key,
        result_blobstore_key,
        created_at,
        started_processing_at,
        inprogress_last_updated_at,
        ready_at,
        polled_at,
        status,
        claimed_by,
        num_retries,
        failed_at,
        root_request_id,
        created_by,
    }
}

#[derive(Clone)]
pub struct SqlLongRunningRequestsQueue {
    pub(crate) connections: SqlConnections,
}

#[async_trait]
impl LongRunningRequestsQueue for SqlLongRunningRequestsQueue {
    async fn add_request(
        &self,
        ctx: &CoreContext,
        request_type: &RequestType,
        repo_id: Option<&RepositoryId>,
        args_blobstore_key: &BlobstoreKey,
        created_by: Option<&str>,
    ) -> Result<RowId> {
        let created_by_owned = created_by.map(|s| s.to_string());
        let res = match &repo_id {
            Some(repo_id) => {
                AddRequestWithRepo::query(
                    &self.connections.write_connection,
                    ctx.sql_query_telemetry(),
                    request_type,
                    repo_id,
                    args_blobstore_key,
                    &Timestamp::now(),
                    &created_by_owned,
                )
                .await?
            }
            None => {
                AddRequest::query(
                    &self.connections.write_connection,
                    ctx.sql_query_telemetry(),
                    request_type,
                    args_blobstore_key,
                    &Timestamp::now(),
                    &created_by_owned,
                )
                .await?
            }
        };

        match res.last_insert_id() {
            Some(last_insert_id) if res.affected_rows() == 1 => Ok(RowId(last_insert_id)),
            _ => bail!("Failed to insert a new request of type {request_type}"),
        }
    }

    /// Claim one of new requests. Mark it as in-progress and return it.
    async fn claim_and_get_new_request(
        &self,
        ctx: &CoreContext,
        claimed_by: &ClaimedBy,
        repo_filter: &QueueRepoFilter,
        request_type_filter: &QueueRequestTypeFilter,
    ) -> Result<Option<LongRunningRequestEntry>> {
        let request_types = request_type_filter.resolve_to_include_list();
        if request_types.is_empty() {
            return Ok(None);
        }

        // SELECT FOR UPDATE SKIP LOCKED ensures each worker gets a distinct
        // row (or no row), eliminating the thundering-herd retry loop.
        let txn = self
            .connections
            .write_connection
            .start_transaction(ctx.sql_query_telemetry())
            .await?;

        let (txn, rows) = match repo_filter {
            QueueRepoFilter::Only(repos) if repos.is_empty() => {
                return Ok(None);
            }
            QueueRepoFilter::Only(repos) => {
                GetOneNewRequestForReposFilteredTypes::query_with_transaction(
                    txn,
                    repos,
                    &request_types,
                )
                .await
            }
            QueueRepoFilter::Except(repos) if repos.is_empty() => {
                GetOneNewRequestFilteredTypes::query_with_transaction(txn, &request_types).await
            }
            QueueRepoFilter::Except(repos) => {
                GetOneNewRequestExcludingReposFilteredTypes::query_with_transaction(
                    txn,
                    repos,
                    &request_types,
                )
                .await
            }
        }
        .context("claiming new request")?;
        let mut entry = match rows.into_iter().next() {
            None => {
                txn.rollback().await?;
                return Ok(None);
            }
            Some(row) => row_to_entry(row),
        };

        let now = Timestamp::now();
        let (txn, _res) = MarkRequestInProgress::query_with_transaction(
            txn,
            &entry.id,
            &entry.request_type,
            &now,
            claimed_by,
        )
        .await?;
        txn.commit().await?;
        entry.status = RequestStatus::InProgress;
        Ok(Some(entry))
    }

    async fn get_request_entry_by_id(
        &self,
        ctx: &CoreContext,
        id: &RowId,
    ) -> Result<Option<LongRunningRequestEntry>> {
        let rows = TestGetRequest::query(
            &self.connections.read_connection,
            ctx.sql_query_telemetry(),
            id,
        )
        .await?;
        match rows.into_iter().next() {
            None => Ok(None),
            Some(row) => Ok(Some(row_to_entry(row))),
        }
    }

    async fn test_get_request_entry_by_id(
        &self,
        ctx: &CoreContext,
        id: &RowId,
    ) -> Result<Option<LongRunningRequestEntry>> {
        self.get_request_entry_by_id(ctx, id).await
    }

    async fn get_request_entry(
        &self,
        ctx: &CoreContext,
        req_id: &RequestId,
    ) -> Result<Option<LongRunningRequestEntry>> {
        let rows = GetRequest::query(
            &self.connections.read_master_connection,
            ctx.sql_query_telemetry(),
            &req_id.0,
            &req_id.1,
        )
        .await?;
        Ok(rows.into_iter().next().map(row_to_entry))
    }

    async fn mark_in_progress(
        &self,
        ctx: &CoreContext,
        req_id: &RequestId,
        claimed_by: &ClaimedBy,
    ) -> Result<bool> {
        let res = MarkRequestInProgress::query(
            &self.connections.write_connection,
            ctx.sql_query_telemetry(),
            &req_id.0,
            &req_id.1,
            &Timestamp::now(),
            claimed_by,
        )
        .await?;
        Ok(res.affected_rows() > 0)
    }

    async fn update_in_progress_timestamp(
        &self,
        ctx: &CoreContext,
        req_id: &RequestId,
    ) -> Result<bool> {
        let res = UpdateInProgressTimestamp::query(
            &self.connections.write_connection,
            ctx.sql_query_telemetry(),
            &req_id.0,
            &req_id.1,
            &Timestamp::now(),
        )
        .await?;
        Ok(res.affected_rows() > 0)
    }

    async fn find_abandoned_requests(
        &self,
        ctx: &CoreContext,
        repo_filter: &QueueRepoFilter,
        request_type_filter: &QueueRequestTypeFilter,
        abandoned_timestamp: Timestamp,
    ) -> Result<Vec<RequestId>> {
        let request_types = request_type_filter.resolve_to_include_list();
        if request_types.is_empty() {
            return Ok(vec![]);
        }

        let conn = &self.connections.write_connection;
        let tel = ctx.sql_query_telemetry();

        let rows = match repo_filter {
            QueueRepoFilter::Only(repos) if repos.is_empty() => {
                return Ok(vec![]);
            }
            QueueRepoFilter::Only(repos) => {
                FindAbandonedRequestsForReposFilteredTypes::query(
                    conn,
                    tel,
                    &abandoned_timestamp,
                    repos,
                    &request_types,
                )
                .await
            }
            QueueRepoFilter::Except(repos) if repos.is_empty() => {
                FindAbandonedRequestsFilteredTypes::query(
                    conn,
                    tel,
                    &abandoned_timestamp,
                    &request_types,
                )
                .await
            }
            QueueRepoFilter::Except(repos) => {
                FindAbandonedRequestsExcludingReposFilteredTypes::query(
                    conn,
                    tel,
                    &abandoned_timestamp,
                    repos,
                    &request_types,
                )
                .await
            }
        }?;
        Ok(rows.into_iter().map(|(id, ty)| RequestId(id, ty)).collect())
    }

    async fn mark_abandoned_request_as_new(
        &self,
        ctx: &CoreContext,
        request_id: RequestId,
        abandoned_timestamp: Timestamp,
        max_retry_allowed: u8,
    ) -> Result<AbandonedRequestAction> {
        let res = MarkRequestAsNewAgainIfAbandoned::query(
            &self.connections.write_connection,
            ctx.sql_query_telemetry(),
            &request_id.0,
            &request_id.1,
            &abandoned_timestamp,
            &max_retry_allowed,
        )
        .await?;
        if res.affected_rows() > 0 {
            return Ok(AbandonedRequestAction::Requeued);
        }

        // Nothing matched: the request either stopped being abandoned, or is out of retries.
        let txn = self
            .connections
            .write_connection
            .start_transaction(ctx.sql_query_telemetry())
            .await?;
        let (mut txn, rows) =
            GetRequest::query_with_transaction(txn, &request_id.0, &request_id.1).await?;
        let action = match rows.into_iter().next() {
            None => AbandonedRequestAction::Skipped,
            Some(row) => {
                let entry = row_to_entry(row);
                let still_abandoned = entry.status == RequestStatus::InProgress
                    && entry
                        .inprogress_last_updated_at
                        .is_some_and(|ts| ts <= abandoned_timestamp);
                if still_abandoned && entry.num_retries.unwrap_or(0) >= max_retry_allowed {
                    txn = FailRequestWithCascade::query_with_transaction(
                        txn,
                        &request_id.0,
                        &Timestamp::now(),
                    )
                    .await?
                    .0;
                    AbandonedRequestAction::Failed
                } else {
                    AbandonedRequestAction::Skipped
                }
            }
        };
        txn.commit().await?;

        Ok(action)
    }

    async fn mark_ready(
        &self,
        ctx: &CoreContext,
        req_id: &RequestId,
        blobstore_result_key: BlobstoreKey,
    ) -> Result<bool> {
        let res = MarkRequestReady::query(
            &self.connections.write_connection,
            ctx.sql_query_telemetry(),
            &req_id.0,
            &req_id.1,
            &Timestamp::now(),
            &blobstore_result_key,
        )
        .await?;

        Ok(res.affected_rows() > 0)
    }

    async fn mark_new(&self, ctx: &CoreContext, req_id: &RequestId) -> Result<bool> {
        let res = MarkRequestAsNew::query(
            &self.connections.write_connection,
            ctx.sql_query_telemetry(),
            &req_id.0,
            &req_id.1,
        )
        .await?;

        Ok(res.affected_rows() > 0)
    }

    async fn test_mark(
        &self,
        ctx: &CoreContext,
        row_id: &RowId,
        status: RequestStatus,
    ) -> Result<bool> {
        let res = TestMark::query(
            &self.connections.write_connection,
            ctx.sql_query_telemetry(),
            row_id,
            &status,
        )
        .await?;
        Ok(res.affected_rows() > 0)
    }

    async fn poll(
        &self,
        ctx: &CoreContext,
        req_id: &RequestId,
    ) -> Result<Option<(bool, LongRunningRequestEntry)>> {
        let txn = self
            .connections
            .write_connection
            .start_transaction(ctx.sql_query_telemetry())
            .await?;

        let (mut txn, rows) = GetRequest::query_with_transaction(txn, &req_id.0, &req_id.1).await?;
        let entry = match rows.into_iter().next() {
            None => bail!("unknown request polled: {req_id:?}"),
            Some(row) => {
                let mut entry = row_to_entry(row);

                match &entry.status {
                    RequestStatus::Ready | RequestStatus::Polled
                        if entry.result_blobstore_key.is_none() =>
                    {
                        bail!(
                            "no result stored for {:?} request {:?}",
                            entry.status,
                            req_id
                        );
                    }
                    RequestStatus::Ready => {
                        txn = MarkRequestPolled::query_with_transaction(
                            txn,
                            &req_id.0,
                            &req_id.1,
                            &Timestamp::now(),
                        )
                        .await?
                        .0;

                        entry.status = RequestStatus::Polled;
                        Some((true, entry))
                    }
                    RequestStatus::Polled => Some((false, entry)),
                    _ => None,
                }
            }
        };
        txn.commit().await?;
        Ok(entry)
    }

    async fn list_requests(
        &self,
        ctx: &CoreContext,
        repo_filter: &QueueRepoFilter,
        last_update_newer_than: Option<&Timestamp>,
    ) -> Result<Vec<LongRunningRequestEntry>> {
        let entries = match repo_filter {
            QueueRepoFilter::Only(repos) if repos.is_empty() => {
                return Ok(vec![]);
            }
            QueueRepoFilter::Only(repos) => {
                ListRequestsForRepos::query(
                    &self.connections.read_connection,
                    ctx.sql_query_telemetry(),
                    last_update_newer_than.unwrap_or(&Timestamp::from_timestamp_nanos(0)),
                    repos,
                )
                .await
            }
            QueueRepoFilter::Except(repos) if repos.is_empty() => {
                ListRequestsForAnyRepo::query(
                    &self.connections.read_connection,
                    ctx.sql_query_telemetry(),
                    last_update_newer_than.unwrap_or(&Timestamp::from_timestamp_nanos(0)),
                )
                .await
            }
            QueueRepoFilter::Except(repos) => {
                ListRequestsExcludingRepos::query(
                    &self.connections.read_connection,
                    ctx.sql_query_telemetry(),
                    last_update_newer_than.unwrap_or(&Timestamp::from_timestamp_nanos(0)),
                    repos,
                )
                .await
            }
        }
        .context("listing requests")?
        .into_iter()
        .map(row_to_entry)
        .collect();
        Ok(entries)
    }

    async fn list_ready_requests_after_id(
        &self,
        ctx: &CoreContext,
        after_id: &RowId,
        limit: usize,
    ) -> Result<Vec<LongRunningRequestEntry>> {
        let entries = ListReadyRequestsAfterId::query(
            &self.connections.read_connection,
            ctx.sql_query_telemetry(),
            after_id,
            &limit,
        )
        .await
        .context("listing ready requests after id")?
        .into_iter()
        .map(row_to_entry)
        .collect();
        Ok(entries)
    }

    async fn list_old_ready_requests(
        &self,
        ctx: &CoreContext,
        repo_filter: &QueueRepoFilter,
        ready_before: &Timestamp,
        limit: usize,
        exclude_backfill: bool,
    ) -> Result<Vec<LongRunningRequestEntry>> {
        // Same four types excluded by the worker stats queries, passed as
        // bound params (rather than SQL string literals) so the comparison
        // matches the stored column type on both MySQL and SQLite.
        let backfill_types: Vec<RequestType> = [
            "derive_boundaries",
            "derive_slice",
            "derive_backfill",
            "derive_backfill_repo",
        ]
        .into_iter()
        .map(|s| RequestType(s.to_string()))
        .collect();
        let rows = match (repo_filter, exclude_backfill) {
            (QueueRepoFilter::Only(repos), _) if repos.is_empty() => return Ok(vec![]),
            (QueueRepoFilter::Only(repos), false) => {
                ListOldReadyRequestsForRepos::query(
                    &self.connections.read_connection,
                    ctx.sql_query_telemetry(),
                    ready_before,
                    &limit,
                    repos,
                )
                .await
            }
            (QueueRepoFilter::Only(repos), true) => {
                ListOldReadyRequestsForReposExcludingTypes::query(
                    &self.connections.read_connection,
                    ctx.sql_query_telemetry(),
                    ready_before,
                    &limit,
                    repos,
                    &backfill_types,
                )
                .await
            }
            (QueueRepoFilter::Except(repos), _) if repos.is_empty() => {
                if exclude_backfill {
                    ListOldReadyRequestsForAllReposExcludingTypes::query(
                        &self.connections.read_connection,
                        ctx.sql_query_telemetry(),
                        ready_before,
                        &limit,
                        &backfill_types,
                    )
                    .await
                } else {
                    ListOldReadyRequestsForAllRepos::query(
                        &self.connections.read_connection,
                        ctx.sql_query_telemetry(),
                        ready_before,
                        &limit,
                    )
                    .await
                }
            }
            (QueueRepoFilter::Except(excluded), false) => {
                ListOldReadyRequestsExcludingRepos::query(
                    &self.connections.read_connection,
                    ctx.sql_query_telemetry(),
                    ready_before,
                    &limit,
                    excluded,
                )
                .await
            }
            (QueueRepoFilter::Except(excluded), true) => {
                ListOldReadyRequestsExcludingReposExcludingTypes::query(
                    &self.connections.read_connection,
                    ctx.sql_query_telemetry(),
                    ready_before,
                    &limit,
                    excluded,
                    &backfill_types,
                )
                .await
            }
        }
        .context("listing old ready requests")?;
        Ok(rows.into_iter().map(row_to_entry).collect())
    }

    async fn mark_ready_requests_failed(&self, ctx: &CoreContext, ids: &[RowId]) -> Result<u64> {
        if ids.is_empty() {
            return Ok(0);
        }
        let res = MarkReadyRequestsFailed::query(
            &self.connections.write_connection,
            ctx.sql_query_telemetry(),
            &Timestamp::now(),
            ids,
        )
        .await
        .context("marking ready requests as failed")?;
        Ok(res.affected_rows())
    }

    async fn mark_ready_requests_polled(&self, ctx: &CoreContext, ids: &[RowId]) -> Result<u64> {
        if ids.is_empty() {
            return Ok(0);
        }
        let res = MarkReadyRequestsPolled::query(
            &self.connections.write_connection,
            ctx.sql_query_telemetry(),
            &Timestamp::now(),
            ids,
        )
        .await
        .context("marking ready requests as polled")?;
        Ok(res.affected_rows())
    }

    async fn get_queue_stats(
        &self,
        ctx: &CoreContext,
        repo_filter: &QueueRepoFilter,
        exclude_backfill: bool,
    ) -> Result<QueueStats> {
        // Note: Except filtering is intentionally not implemented for stats
        // queries. Stats are used for monitoring/observability, and returning
        // stats across all repos is acceptable (and simpler than adding 8
        // additional SQL query variants). Only `Only` filtering is exact here.
        let repo_ids = match repo_filter {
            QueueRepoFilter::Only(repos) if repos.is_empty() => {
                return Ok(QueueStats {
                    queue_length_by_status: vec![],
                    queue_age_by_status: vec![],
                    queue_length_by_repo_and_status: vec![],
                    queue_age_by_repo_and_status: vec![],
                });
            }
            QueueRepoFilter::Only(repos) => Some(repos.as_slice()),
            QueueRepoFilter::Except(_) => None,
        };
        Ok(QueueStats {
            queue_length_by_status: get_queue_length(
                ctx,
                &self.connections.read_connection,
                repo_ids,
                exclude_backfill,
            )
            .await?,
            queue_age_by_status: get_queue_age(
                ctx,
                &self.connections.read_connection,
                repo_ids,
                exclude_backfill,
            )
            .await?,
            queue_length_by_repo_and_status: get_queue_length_by_repo(
                ctx,
                &self.connections.read_connection,
                repo_ids,
                exclude_backfill,
            )
            .await?,
            queue_age_by_repo_and_status: get_queue_age_by_repo(
                ctx,
                &self.connections.read_connection,
                repo_ids,
                exclude_backfill,
            )
            .await?,
        })
    }

    async fn update_for_retry_or_fail(
        &self,
        ctx: &CoreContext,
        req_id: &RequestId,
        max_retry_allowed: u8,
    ) -> Result<bool> {
        let txn = self
            .connections
            .write_connection
            .start_transaction(ctx.sql_query_telemetry())
            .await?;

        let (mut txn, rows) = GetRequest::query_with_transaction(txn, &req_id.0, &req_id.1).await?;
        let will_retry = match rows.into_iter().next() {
            None => bail!("Failed to get request: {req_id:?}"),
            Some(row) => {
                let entry = row_to_entry(row);
                match &entry.status {
                    RequestStatus::InProgress => {
                        let next_retry = entry.num_retries.unwrap_or(0) + 1;
                        if next_retry > max_retry_allowed {
                            txn = FailRequestWithCascade::query_with_transaction(
                                txn,
                                &req_id.0,
                                &Timestamp::now(),
                            )
                            .await?
                            .0;
                            Ok(false)
                        } else {
                            txn = MarkRequestAsNewForRetry::query_with_transaction(
                                txn,
                                &req_id.0,
                                &req_id.1,
                                &next_retry,
                            )
                            .await?
                            .0;
                            Ok(true)
                        }
                    }
                    _ => bail!("Request {req_id:?} is not in progress, it can't be retried"),
                }
            }
        };
        txn.commit().await?;

        will_retry
    }

    async fn add_request_with_dependencies(
        &self,
        ctx: &CoreContext,
        request_type: &RequestType,
        repo_id: Option<&RepositoryId>,
        args_blobstore_key: &BlobstoreKey,
        depends_on: &[RowId],
        created_by: Option<&str>,
    ) -> Result<RowId> {
        let txn = self
            .connections
            .write_connection
            .start_transaction(ctx.sql_query_telemetry())
            .await?;

        let created_by_owned = created_by.map(|s| s.to_string());
        let now = Timestamp::now();
        let (mut txn, res) = match &repo_id {
            Some(repo_id) => {
                AddRequestWithRepo::query_with_transaction(
                    txn,
                    request_type,
                    repo_id,
                    args_blobstore_key,
                    &now,
                    &created_by_owned,
                )
                .await?
            }
            None => {
                AddRequest::query_with_transaction(
                    txn,
                    request_type,
                    args_blobstore_key,
                    &now,
                    &created_by_owned,
                )
                .await?
            }
        };

        let row_id = match res.last_insert_id() {
            Some(last_insert_id) if res.affected_rows() == 1 => RowId(last_insert_id),
            _ => bail!("Failed to insert a new request of type {request_type}"),
        };

        for dep_id in depends_on {
            txn = AddDependency::query_with_transaction(txn, &row_id, dep_id)
                .await
                .with_context(|| format!("adding dependency {dep_id:?} to request {row_id:?}"))?
                .0;
        }

        txn.commit().await?;

        Ok(row_id)
    }

    async fn get_dependencies(&self, ctx: &CoreContext, request_id: &RowId) -> Result<Vec<RowId>> {
        let rows = GetDependencies::query(
            &self.connections.read_connection,
            ctx.sql_query_telemetry(),
            request_id,
        )
        .await
        .context("getting dependencies")?;

        Ok(rows.into_iter().map(|(dep_id,)| dep_id).collect())
    }

    async fn mark_failed_with_cascade(&self, ctx: &CoreContext, req_id: &RowId) -> Result<bool> {
        let now = Timestamp::now();
        let res = FailRequestWithCascade::query(
            &self.connections.write_connection,
            ctx.sql_query_telemetry(),
            req_id,
            &now,
        )
        .await
        .context("marking request and dependents as failed")?;
        Ok(res.affected_rows() > 0)
    }

    async fn count_inprogress_by_types(
        &self,
        ctx: &CoreContext,
        request_types: &[&str],
    ) -> Result<i64> {
        let types: Vec<RequestType> = request_types
            .iter()
            .map(|t| RequestType(t.to_string()))
            .collect();
        let rows = CountInProgressByTypes::query(
            &self.connections.read_connection,
            ctx.sql_query_telemetry(),
            &types[..],
        )
        .await?;
        Ok(rows.first().map(|(count,)| *count).unwrap_or(0))
    }

    async fn add_request_with_root(
        &self,
        ctx: &CoreContext,
        request_type: &RequestType,
        repo_id: Option<&RepositoryId>,
        args_blobstore_key: &BlobstoreKey,
        root_request_id: &RowId,
        created_by: Option<&str>,
    ) -> Result<RowId> {
        let created_by_owned = created_by.map(|s| s.to_string());
        let now = Timestamp::now();
        match repo_id {
            Some(repo_id) => {
                let rows = AddRequestWithRepoAndRootIfAbsent::query(
                    &self.connections.write_connection,
                    ctx.sql_query_telemetry(),
                    request_type,
                    repo_id,
                    args_blobstore_key,
                    &now,
                    root_request_id,
                    &created_by_owned,
                )
                .await?;
                rows.into_iter()
                    .next()
                    .map(|(row_id,)| row_id)
                    .ok_or_else(|| anyhow::anyhow!("Failed to find request of type {request_type}"))
            }
            None => {
                let res = AddRequestWithRoot::query(
                    &self.connections.write_connection,
                    ctx.sql_query_telemetry(),
                    request_type,
                    args_blobstore_key,
                    &now,
                    root_request_id,
                    &created_by_owned,
                )
                .await?;
                match res.last_insert_id() {
                    Some(last_insert_id) if res.affected_rows() == 1 => Ok(RowId(last_insert_id)),
                    _ => bail!("Failed to insert a new request of type {request_type}"),
                }
            }
        }
    }

    async fn add_request_with_dependencies_and_root(
        &self,
        ctx: &CoreContext,
        request_type: &RequestType,
        repo_id: Option<&RepositoryId>,
        args_blobstore_key: &BlobstoreKey,
        depends_on: &[RowId],
        root_request_id: &RowId,
        created_by: Option<&str>,
    ) -> Result<RowId> {
        let txn = self
            .connections
            .write_connection
            .start_transaction(ctx.sql_query_telemetry())
            .await?;

        let created_by_owned = created_by.map(|s| s.to_string());
        let now = Timestamp::now();
        let (mut txn, row_id) = match repo_id {
            Some(repo_id) => {
                let (txn, rows) = AddRequestWithRepoAndRootIfAbsent::query_with_transaction(
                    txn,
                    request_type,
                    repo_id,
                    args_blobstore_key,
                    &now,
                    root_request_id,
                    &created_by_owned,
                )
                .await?;
                let row_id = rows
                    .into_iter()
                    .next()
                    .map(|(row_id,)| row_id)
                    .ok_or_else(|| {
                        anyhow::anyhow!("Failed to find request of type {request_type}")
                    })?;
                (txn, row_id)
            }
            None => {
                let (txn, res) = AddRequestWithRoot::query_with_transaction(
                    txn,
                    request_type,
                    args_blobstore_key,
                    &now,
                    root_request_id,
                    &created_by_owned,
                )
                .await?;
                let row_id = match res.last_insert_id() {
                    Some(last_insert_id) if res.affected_rows() == 1 => RowId(last_insert_id),
                    _ => bail!("Failed to insert a new request of type {request_type}"),
                };
                (txn, row_id)
            }
        };

        for dep_id in depends_on {
            txn = AddDependency::query_with_transaction(txn, &row_id, dep_id)
                .await
                .with_context(|| format!("adding dependency {dep_id:?} to request {row_id:?}"))?
                .0;
        }

        txn.commit().await?;

        Ok(row_id)
    }

    async fn get_requests_by_root_id(
        &self,
        ctx: &CoreContext,
        root_request_id: &RowId,
    ) -> Result<Vec<LongRunningRequestEntry>> {
        let rows = GetRequestsByRootRequestId::query(
            &self.connections.read_connection,
            ctx.sql_query_telemetry(),
            root_request_id,
        )
        .await?;
        Ok(rows.into_iter().map(row_to_entry).collect())
    }

    async fn fail_new_requests_by_root_id(
        &self,
        ctx: &CoreContext,
        root_request_id: &RowId,
    ) -> Result<u64> {
        let res = FailNewRequestsByRootId::query(
            &self.connections.write_connection,
            ctx.sql_query_telemetry(),
            root_request_id,
            &Timestamp::now(),
        )
        .await?;
        Ok(res.affected_rows())
    }

    async fn get_backfill_stats(
        &self,
        ctx: &CoreContext,
        root_request_id: &RowId,
        repo_id: Option<&RepositoryId>,
    ) -> Result<Vec<(RequestType, RequestStatus, i64)>> {
        let rows = match repo_id {
            Some(repo_id) => {
                GetBackfillRepoStats::query(
                    &self.connections.read_connection,
                    ctx.sql_query_telemetry(),
                    root_request_id,
                    repo_id,
                )
                .await?
            }
            None => {
                GetBackfillStatsByStatus::query(
                    &self.connections.read_connection,
                    ctx.sql_query_telemetry(),
                    root_request_id,
                )
                .await?
            }
        };
        Ok(rows)
    }

    async fn get_backfill_stats_by_repo(
        &self,
        ctx: &CoreContext,
        root_request_id: &RowId,
    ) -> Result<Vec<(Option<RepositoryId>, RequestStatus, i64)>> {
        let rows = GetBackfillStatsByRepo::query(
            &self.connections.read_connection,
            ctx.sql_query_telemetry(),
            root_request_id,
        )
        .await?;
        Ok(rows)
    }

    async fn get_backfill_timing_stats(
        &self,
        ctx: &CoreContext,
        root_request_id: &RowId,
    ) -> Result<(i64, Option<f64>, Option<Timestamp>, Option<Timestamp>)> {
        let rows = GetBackfillTimingStats::query(
            &self.connections.read_connection,
            ctx.sql_query_telemetry(),
            root_request_id,
        )
        .await?;
        rows.into_iter().next().ok_or_else(|| {
            anyhow::anyhow!("No timing stats found for root_request_id {root_request_id}")
        })
    }

    async fn list_recent_backfills_with_repo_count(
        &self,
        ctx: &CoreContext,
        min_created_at: &Timestamp,
    ) -> Result<Vec<RecentBackfillEntry>> {
        let rows = ListRecentBackfillsWithRepoCount::query(
            &self.connections.read_connection,
            ctx.sql_query_telemetry(),
            min_created_at,
        )
        .await?;
        let entries = rows
            .into_iter()
            .map(
                |(
                    id,
                    created_at,
                    root_status,
                    repo_count,
                    created_by,
                    args_blobstore_key,
                    child_new_count,
                    child_inprogress_count,
                    child_ready_count,
                    child_failed_count,
                )| RecentBackfillEntry {
                    id,
                    created_at,
                    root_status,
                    repo_count,
                    created_by,
                    args_blobstore_key,
                    child_new_count,
                    child_inprogress_count,
                    child_ready_count,
                    child_failed_count,
                },
            )
            .collect();
        Ok(entries)
    }

    async fn get_backfill_root_entry(
        &self,
        ctx: &CoreContext,
        id: &RowId,
    ) -> Result<
        Option<(
            RowId,
            RequestType,
            RequestStatus,
            Timestamp,
            BlobstoreKey,
            Option<String>,
        )>,
    > {
        let rows = GetBackfillRootEntry::query(
            &self.connections.read_connection,
            ctx.sql_query_telemetry(),
            id,
        )
        .await?;
        Ok(rows.into_iter().next())
    }
}

async fn get_queue_length(
    ctx: &CoreContext,
    conn: &Connection,
    repo_ids: Option<&[RepositoryId]>,
    exclude_backfill: bool,
) -> Result<Vec<(RequestStatus, u64)>> {
    Ok(match (repo_ids, exclude_backfill) {
        (Some(repos), false) => {
            GetQueueLengthForRepos::query(conn, ctx.sql_query_telemetry(), repos).await
        }
        (None, false) => GetQueueLengthForAllRepos::query(conn, ctx.sql_query_telemetry()).await,
        (Some(repos), true) => {
            GetQueueLengthForReposExcludingBackfill::query(conn, ctx.sql_query_telemetry(), repos)
                .await
        }
        (None, true) => {
            GetQueueLengthForAllReposExcludingBackfill::query(conn, ctx.sql_query_telemetry()).await
        }
    }
    .context("fetching queue length stats")?
    .into_iter()
    .collect())
}

async fn get_queue_length_by_repo(
    ctx: &CoreContext,
    conn: &Connection,
    repo_ids: Option<&[RepositoryId]>,
    exclude_backfill: bool,
) -> Result<Vec<(QueueStatsEntry, u64)>> {
    Ok(match (repo_ids, exclude_backfill) {
        (Some(repos), false) => {
            GetQueueLengthByRepoForRepos::query(conn, ctx.sql_query_telemetry(), repos).await
        }
        (None, false) => {
            GetQueueLengthByRepoForAllRepos::query(conn, ctx.sql_query_telemetry()).await
        }
        (Some(repos), true) => {
            GetQueueLengthByRepoForReposExcludingBackfill::query(
                conn,
                ctx.sql_query_telemetry(),
                repos,
            )
            .await
        }
        (None, true) => {
            GetQueueLengthByRepoForAllReposExcludingBackfill::query(conn, ctx.sql_query_telemetry())
                .await
        }
    }
    .context("fetching queue length stats")?
    .into_iter()
    .map(|(repo_id, status, count)| (QueueStatsEntry { repo_id, status }, count))
    .collect())
}
async fn get_queue_age(
    ctx: &CoreContext,
    conn: &Connection,
    repo_ids: Option<&[RepositoryId]>,
    exclude_backfill: bool,
) -> Result<Vec<(RequestStatus, Timestamp)>> {
    Ok(match (repo_ids, exclude_backfill) {
        (Some(repos), false) => {
            GetQueueAgeForRepos::query(conn, ctx.sql_query_telemetry(), repos).await
        }
        (None, false) => GetQueueAgeForAllRepos::query(conn, ctx.sql_query_telemetry()).await,
        (Some(repos), true) => {
            GetQueueAgeForReposExcludingBackfill::query(conn, ctx.sql_query_telemetry(), repos)
                .await
        }
        (None, true) => {
            GetQueueAgeForAllReposExcludingBackfill::query(conn, ctx.sql_query_telemetry()).await
        }
    }
    .context("fetching queue age stats")?
    .into_iter()
    .map(
        |(status, created_at, inprogress_last_updated_at, ready_at)| {
            match &status {
                RequestStatus::New => (status, created_at),
                RequestStatus::InProgress => (status, inprogress_last_updated_at.unwrap_or(0)),
                RequestStatus::Ready => (status, ready_at.unwrap_or(0)),
                RequestStatus::Polled | RequestStatus::Failed => (status, 0), // should not happen, but if it does we'll ignore
            }
        },
    )
    .map(|(status, timestamp)| (status, Timestamp::from_timestamp_nanos(timestamp as i64)))
    .collect())
}

async fn get_queue_age_by_repo(
    ctx: &CoreContext,
    conn: &Connection,
    repo_ids: Option<&[RepositoryId]>,
    exclude_backfill: bool,
) -> Result<Vec<(QueueStatsEntry, Timestamp)>> {
    Ok(match (repo_ids, exclude_backfill) {
        (Some(repos), false) => {
            GetQueueAgeByRepoForRepos::query(conn, ctx.sql_query_telemetry(), repos).await
        }
        (None, false) => GetQueueAgeByRepoForAllRepos::query(conn, ctx.sql_query_telemetry()).await,
        (Some(repos), true) => {
            GetQueueAgeByRepoForReposExcludingBackfill::query(
                conn,
                ctx.sql_query_telemetry(),
                repos,
            )
            .await
        }
        (None, true) => {
            GetQueueAgeByRepoForAllReposExcludingBackfill::query(conn, ctx.sql_query_telemetry())
                .await
        }
    }
    .context("fetching queue age stats")?
    .into_iter()
    .map(
        |(repo_id, status, created_at, inprogress_last_updated_at, ready_at)| {
            match &status {
                RequestStatus::New => (repo_id, status, created_at),
                RequestStatus::InProgress => {
                    (repo_id, status, inprogress_last_updated_at.unwrap_or(0))
                }
                RequestStatus::Ready => (repo_id, status, ready_at.unwrap_or(0)),
                RequestStatus::Polled | RequestStatus::Failed => (repo_id, status, 0), // should not happen, but if it does we'll ignore
            }
        },
    )
    .map(|(repo_id, status, timestamp)| {
        (
            QueueStatsEntry { repo_id, status },
            Timestamp::from_timestamp_nanos(timestamp as i64),
        )
    })
    .collect())
}

impl SqlConstruct for SqlLongRunningRequestsQueue {
    const LABEL: &'static str = "long_running_requests_queue";

    const CREATION_QUERY: &'static str = concat!(
        include_str!("../schemas/sqlite-long_running_requests_queue.sql"),
        include_str!("../schemas/sqlite-long_running_request_dependencies.sql"),
    );

    fn from_sql_connections(connections: SqlConnections) -> Self {
        Self { connections }
    }
}

impl SqlConstructFromMetadataDatabaseConfig for SqlLongRunningRequestsQueue {
    fn remote_database_config(
        remote: &RemoteMetadataDatabaseConfig,
    ) -> Option<&RemoteDatabaseConfig> {
        Some(&remote.production)
    }
    fn oss_remote_database_config(
        remote: &OssRemoteMetadataDatabaseConfig,
    ) -> Option<&OssRemoteDatabaseConfig> {
        Some(&remote.production)
    }
}

#[cfg(test)]
mod test {
    use std::time::Duration;

    use fbinit::FacebookInit;
    use mononoke_macros::mononoke;

    use super::*;

    #[mononoke::fbinit_test]
    async fn test_claim_and_get_new_request_for_global_queue(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let queue = SqlLongRunningRequestsQueue::with_sqlite_in_memory()?;
        let id = queue
            .add_request(
                &ctx,
                &RequestType("megarepo_sync_changeset".to_string()),
                None,
                &BlobstoreKey("key".to_string()),
                None,
            )
            .await?;

        let request = queue.test_get_request_entry_by_id(&ctx, &id).await?;
        assert!(request.is_some());
        let request = request.unwrap();
        assert!(request.inprogress_last_updated_at.is_none());

        let result = queue
            .claim_and_get_new_request(
                &ctx,
                &ClaimedBy("me".to_string()),
                &QueueRepoFilter::Except(vec![]),
                &QueueRequestTypeFilter::All,
            )
            .await;
        assert!(result.is_ok());
        let result = result.unwrap();
        assert!(result.is_some());
        let result = result.unwrap();
        assert!(result.id == id);

        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn test_claim_and_get_new_request_by_repo_id(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let queue = SqlLongRunningRequestsQueue::with_sqlite_in_memory()?;
        let id = queue
            .add_request(
                &ctx,
                &RequestType("megarepo_sync_changeset".to_string()),
                Some(&RepositoryId::new(0)),
                &BlobstoreKey("key".to_string()),
                None,
            )
            .await?;

        let request = queue.test_get_request_entry_by_id(&ctx, &id).await?;
        assert!(request.is_some());
        let request = request.unwrap();
        assert!(request.inprogress_last_updated_at.is_none());

        // Dequeue picks up requests for any repo
        let result = queue
            .claim_and_get_new_request(
                &ctx,
                &ClaimedBy("me".to_string()),
                &QueueRepoFilter::Except(vec![]),
                &QueueRequestTypeFilter::All,
            )
            .await;
        assert!(result.is_ok());
        let result = result.unwrap();
        assert!(result.is_some());
        let result = result.unwrap();
        assert!(result.id == id);

        // Queue is now empty
        let result = queue
            .claim_and_get_new_request(
                &ctx,
                &ClaimedBy("me".to_string()),
                &QueueRepoFilter::Except(vec![]),
                &QueueRequestTypeFilter::All,
            )
            .await?;
        assert!(result.is_none());

        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn test_mark_inprogress(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let queue = SqlLongRunningRequestsQueue::with_sqlite_in_memory()?;
        let id = queue
            .add_request(
                &ctx,
                &RequestType("megarepo_sync_changeset".to_string()),
                None,
                &BlobstoreKey("key".to_string()),
                None,
            )
            .await?;

        let request = queue.test_get_request_entry_by_id(&ctx, &id).await?;
        assert!(request.is_some());
        let request = request.unwrap();
        assert!(request.inprogress_last_updated_at.is_none());

        queue
            .claim_and_get_new_request(
                &ctx,
                &ClaimedBy("me".to_string()),
                &QueueRepoFilter::Except(vec![]),
                &QueueRequestTypeFilter::All,
            )
            .await?;

        let request = queue.test_get_request_entry_by_id(&ctx, &id).await?;
        assert!(request.is_some());
        let request = request.unwrap();
        assert!(request.inprogress_last_updated_at.is_some());

        let timestamp = request.inprogress_last_updated_at.unwrap();

        tokio::time::sleep(Duration::from_secs(3)).await;

        let updated = queue
            .update_in_progress_timestamp(&ctx, &RequestId(request.id, request.request_type))
            .await?;
        assert!(updated);
        let request = queue.test_get_request_entry_by_id(&ctx, &id).await?;
        // Check that timestamp was updated
        assert!(request.unwrap().inprogress_last_updated_at.unwrap() > timestamp);

        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn test_find_abandoned_requests(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let queue = SqlLongRunningRequestsQueue::with_sqlite_in_memory()?;
        let repo_id = RepositoryId::new(1);
        let id = queue
            .add_request(
                &ctx,
                &RequestType("megarepo_sync_changeset".to_string()),
                Some(&repo_id),
                &BlobstoreKey("key".to_string()),
                None,
            )
            .await?;

        // This claims new request from queue and makes it inprogress
        let req = queue
            .claim_and_get_new_request(
                &ctx,
                &ClaimedBy("me".to_string()),
                &QueueRepoFilter::Except(vec![]),
                &QueueRequestTypeFilter::All,
            )
            .await?;
        assert!(req.is_some());

        tokio::time::sleep(Duration::from_secs(3)).await;

        let now = Timestamp::now();
        let abandoned_timestamp = Timestamp::from_timestamp_secs(now.timestamp_seconds() - 1);
        // Search in any repo
        let abandoned = queue
            .find_abandoned_requests(
                &ctx,
                &QueueRepoFilter::Except(vec![]),
                &QueueRequestTypeFilter::All,
                abandoned_timestamp,
            )
            .await?;
        assert_eq!(abandoned.len(), 1);
        assert_eq!(abandoned[0].0, id);

        // Verify abandoned request is still found
        let now = Timestamp::now();
        let abandoned_timestamp = Timestamp::from_timestamp_secs(now.timestamp_seconds() - 1);
        let abandoned = queue
            .find_abandoned_requests(
                &ctx,
                &QueueRepoFilter::Except(vec![]),
                &QueueRequestTypeFilter::All,
                abandoned_timestamp,
            )
            .await?;
        assert_eq!(abandoned.len(), 1);
        assert_eq!(abandoned[0].0, id);

        // Now update timestamp of the request, and check that it's not considered
        // abandoned anymore
        let updated = queue
            .update_in_progress_timestamp(&ctx, &abandoned[0])
            .await?;
        assert!(updated);
        assert_eq!(
            queue
                .find_abandoned_requests(
                    &ctx,
                    &QueueRepoFilter::Except(vec![]),
                    &QueueRequestTypeFilter::All,
                    abandoned_timestamp,
                )
                .await?,
            vec![]
        );

        // Now mark ready first, then make sure that update_in_progress_timestamp does nothing
        assert!(
            queue
                .mark_ready(&ctx, &abandoned[0], BlobstoreKey("key".to_string()))
                .await?
        );
        assert!(
            !queue
                .update_in_progress_timestamp(&ctx, &abandoned[0])
                .await?
        );

        // And also check that marking as new does nothing on a completed request
        tokio::time::sleep(Duration::from_secs(3)).await;
        let now = Timestamp::now();
        let abandoned_timestamp = Timestamp::from_timestamp_secs(now.timestamp_seconds() - 1);
        assert_eq!(
            queue
                .mark_abandoned_request_as_new(&ctx, abandoned[0].clone(), abandoned_timestamp, 3)
                .await?,
            AbandonedRequestAction::Skipped
        );

        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn test_mark_as_new(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let queue = SqlLongRunningRequestsQueue::with_sqlite_in_memory()?;
        let repo_id = RepositoryId::new(0);
        let id = queue
            .add_request(
                &ctx,
                &RequestType("megarepo_sync_changeset".to_string()),
                Some(&repo_id),
                &BlobstoreKey("key".to_string()),
                None,
            )
            .await?;

        // This claims new request from queue and makes it inprogress
        let req = queue
            .claim_and_get_new_request(
                &ctx,
                &ClaimedBy("me".to_string()),
                &QueueRepoFilter::Except(vec![]),
                &QueueRequestTypeFilter::All,
            )
            .await?;
        assert!(req.is_some());

        tokio::time::sleep(Duration::from_secs(3)).await;
        let now = Timestamp::now();
        let abandoned_timestamp = Timestamp::from_timestamp_secs(now.timestamp_seconds() - 1);
        let abandoned = queue
            .find_abandoned_requests(
                &ctx,
                &QueueRepoFilter::Except(vec![]),
                &QueueRequestTypeFilter::All,
                abandoned_timestamp,
            )
            .await?;
        assert_eq!(abandoned.len(), 1);
        assert_eq!(abandoned[0].0, id);

        let res = queue
            .mark_abandoned_request_as_new(&ctx, abandoned[0].clone(), abandoned_timestamp, 3)
            .await?;
        assert_eq!(res, AbandonedRequestAction::Requeued);

        let request = queue.test_get_request_entry_by_id(&ctx, &id).await?;
        assert!(request.is_some());
        let request = request.unwrap();
        assert_eq!(request.status, RequestStatus::New);
        assert_eq!(request.num_retries, Some(1));

        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn test_mark_as_new_stops_at_retry_limit(fb: FacebookInit) -> Result<()> {
        const MAX_RETRY_ALLOWED: u8 = 2;

        let ctx = CoreContext::test_mock(fb);
        let queue = SqlLongRunningRequestsQueue::with_sqlite_in_memory()?;
        let repo_id = RepositoryId::new(0);
        let request_type = RequestType("megarepo_sync_changeset".to_string());
        let id = queue
            .add_request(
                &ctx,
                &request_type,
                Some(&repo_id),
                &BlobstoreKey("key".to_string()),
                None,
            )
            .await?;
        let req_id = RequestId(id, request_type.clone());

        // Each round claims the request and then lets it go abandoned.
        for round in 1..=(MAX_RETRY_ALLOWED + 1) {
            let claimed = queue
                .claim_and_get_new_request(
                    &ctx,
                    &ClaimedBy("me".to_string()),
                    &QueueRepoFilter::Except(vec![]),
                    &QueueRequestTypeFilter::All,
                )
                .await?;
            assert!(claimed.is_some());

            let abandoned_timestamp =
                Timestamp::from_timestamp_secs(Timestamp::now().timestamp_seconds() + 1);
            let action = queue
                .mark_abandoned_request_as_new(
                    &ctx,
                    req_id.clone(),
                    abandoned_timestamp,
                    MAX_RETRY_ALLOWED,
                )
                .await?;

            let request = queue
                .test_get_request_entry_by_id(&ctx, &id)
                .await?
                .unwrap();
            if round <= MAX_RETRY_ALLOWED {
                assert_eq!(action, AbandonedRequestAction::Requeued);
                assert_eq!(request.status, RequestStatus::New);
                assert_eq!(request.num_retries, Some(round));
            } else {
                assert_eq!(action, AbandonedRequestAction::Failed);
                assert_eq!(request.status, RequestStatus::Failed);
                assert_eq!(request.num_retries, Some(MAX_RETRY_ALLOWED));
            }
        }

        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn test_get_stats(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let queue = SqlLongRunningRequestsQueue::with_sqlite_in_memory()?;
        let repo_id = RepositoryId::new(0);
        let now = Timestamp::now();
        let _ = queue
            .add_request(
                &ctx,
                &RequestType("megarepo_sync_changeset".to_string()),
                Some(&repo_id),
                &BlobstoreKey("key".to_string()),
                None,
            )
            .await?;

        let stats = queue
            .get_queue_stats(&ctx, &QueueRepoFilter::Except(vec![]), false)
            .await?;
        assert_eq!(stats.queue_length_by_status.len(), 1);
        let entry = &stats.queue_length_by_status[0];
        assert_eq!(entry.0, RequestStatus::New);
        assert_eq!(entry.1, 1);

        assert_eq!(stats.queue_age_by_status.len(), 1);
        let entry = &stats.queue_age_by_status[0];
        assert_eq!(entry.0, RequestStatus::New);
        assert!((entry.1.since_seconds() - now.since_seconds()) < 1);

        // This claims new request from queue and makes it inprogress
        let now = Timestamp::now();
        let req = queue
            .claim_and_get_new_request(
                &ctx,
                &ClaimedBy("me".to_string()),
                &QueueRepoFilter::Except(vec![]),
                &QueueRequestTypeFilter::All,
            )
            .await?;
        assert!(req.is_some());

        tokio::time::sleep(Duration::from_secs(3)).await;

        let stats = queue
            .get_queue_stats(&ctx, &QueueRepoFilter::Except(vec![]), false)
            .await?;
        assert_eq!(stats.queue_length_by_status.len(), 1);
        let entry = &stats.queue_length_by_status[0];
        assert_eq!(entry.0, RequestStatus::InProgress);
        assert_eq!(entry.1, 1);

        assert_eq!(stats.queue_age_by_status.len(), 1);
        let entry = &stats.queue_age_by_status[0];
        assert_eq!(entry.0, RequestStatus::InProgress);
        assert!((entry.1.since_seconds() - now.since_seconds()) < 1);

        assert_eq!(stats.queue_length_by_repo_and_status.len(), 1);
        let entry = &stats.queue_length_by_repo_and_status[0];
        assert_eq!(entry.0.repo_id.unwrap(), repo_id);
        assert_eq!(entry.0.status, RequestStatus::InProgress);
        assert_eq!(entry.1, 1);

        assert_eq!(stats.queue_age_by_repo_and_status.len(), 1);
        let entry = &stats.queue_age_by_repo_and_status[0];
        assert_eq!(entry.0.repo_id.unwrap(), repo_id);
        assert_eq!(entry.0.status, RequestStatus::InProgress);
        assert!((entry.1.since_seconds() - now.since_seconds()) < 1);

        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn test_root_request_enqueue_is_idempotent(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let queue = SqlLongRunningRequestsQueue::with_sqlite_in_memory()?;
        let repo_id = RepositoryId::new(0);
        let root_id = queue
            .add_request(
                &ctx,
                &RequestType("derive_backfill".to_string()),
                Some(&repo_id),
                &BlobstoreKey("root-key".to_string()),
                None,
            )
            .await?;
        let request_type = RequestType("derive_boundaries".to_string());
        let blobstore_key = BlobstoreKey("boundary-key".to_string());

        let first_id = queue
            .add_request_with_root(
                &ctx,
                &request_type,
                Some(&repo_id),
                &blobstore_key,
                &root_id,
                None,
            )
            .await?;
        let second_id = queue
            .add_request_with_root(
                &ctx,
                &request_type,
                Some(&repo_id),
                &blobstore_key,
                &root_id,
                None,
            )
            .await?;

        assert_eq!(first_id, second_id);

        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn test_root_request_dependencies_are_idempotent(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let queue = SqlLongRunningRequestsQueue::with_sqlite_in_memory()?;
        let repo_id = RepositoryId::new(0);
        let root_id = queue
            .add_request(
                &ctx,
                &RequestType("derive_backfill".to_string()),
                Some(&repo_id),
                &BlobstoreKey("root-key".to_string()),
                None,
            )
            .await?;
        let dep_id = queue
            .add_request(
                &ctx,
                &RequestType("derive_boundaries".to_string()),
                Some(&repo_id),
                &BlobstoreKey("boundary-key".to_string()),
                None,
            )
            .await?;
        let request_type = RequestType("derive_slice".to_string());
        let blobstore_key = BlobstoreKey("slice-key".to_string());

        let first_id = queue
            .add_request_with_dependencies_and_root(
                &ctx,
                &request_type,
                Some(&repo_id),
                &blobstore_key,
                &[dep_id],
                &root_id,
                None,
            )
            .await?;
        let second_id = queue
            .add_request_with_dependencies_and_root(
                &ctx,
                &request_type,
                Some(&repo_id),
                &blobstore_key,
                &[dep_id],
                &root_id,
                None,
            )
            .await?;
        let dependencies = queue.get_dependencies(&ctx, &first_id).await?;

        assert_eq!(first_id, second_id);
        assert_eq!(dependencies, vec![dep_id]);

        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn test_dependency_blocks_dequeue(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let queue = SqlLongRunningRequestsQueue::with_sqlite_in_memory()?;
        let repo_id = RepositoryId::new(0);

        // Add a parent request (no dependencies)
        let parent_id = queue
            .add_request(
                &ctx,
                &RequestType("megarepo_sync_changeset".to_string()),
                Some(&repo_id),
                &BlobstoreKey("parent_key".to_string()),
                None,
            )
            .await?;

        // Add a child request that depends on the parent
        let child_id = queue
            .add_request_with_dependencies(
                &ctx,
                &RequestType("derive_boundaries".to_string()),
                Some(&repo_id),
                &BlobstoreKey("child_key".to_string()),
                &[parent_id],
                None,
            )
            .await?;

        // Both should be in 'new' status
        let parent_entry = queue
            .test_get_request_entry_by_id(&ctx, &parent_id)
            .await?
            .unwrap();
        assert_eq!(parent_entry.status, RequestStatus::New);
        let child_entry = queue
            .test_get_request_entry_by_id(&ctx, &child_id)
            .await?
            .unwrap();
        assert_eq!(child_entry.status, RequestStatus::New);

        // Dequeue should return the parent (no unmet deps), not the child
        let claimed = queue
            .claim_and_get_new_request(
                &ctx,
                &ClaimedBy("test".to_string()),
                &QueueRepoFilter::Except(vec![]),
                &QueueRequestTypeFilter::All,
            )
            .await?;
        assert!(claimed.is_some());
        let claimed = claimed.unwrap();
        assert_eq!(claimed.id, parent_id);

        // Dequeue again — child should NOT be dequeued (parent is inprogress, not ready/polled)
        let claimed = queue
            .claim_and_get_new_request(
                &ctx,
                &ClaimedBy("test".to_string()),
                &QueueRepoFilter::Except(vec![]),
                &QueueRequestTypeFilter::All,
            )
            .await?;
        assert!(claimed.is_none());

        // Complete the parent (mark as ready)
        let parent_req_id = RequestId(
            parent_id,
            RequestType("megarepo_sync_changeset".to_string()),
        );
        queue
            .mark_ready(&ctx, &parent_req_id, BlobstoreKey("result_key".to_string()))
            .await?;

        // Now dequeue should return the child
        let claimed = queue
            .claim_and_get_new_request(
                &ctx,
                &ClaimedBy("test".to_string()),
                &QueueRepoFilter::Except(vec![]),
                &QueueRequestTypeFilter::All,
            )
            .await?;
        assert!(claimed.is_some());
        let claimed = claimed.unwrap();
        assert_eq!(claimed.id, child_id);

        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn test_failure_cascades_to_dependents(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let queue = SqlLongRunningRequestsQueue::with_sqlite_in_memory()?;
        let repo_id = RepositoryId::new(0);

        // Create parent request
        let parent_id = queue
            .add_request(
                &ctx,
                &RequestType("megarepo_sync_changeset".to_string()),
                Some(&repo_id),
                &BlobstoreKey("parent_key".to_string()),
                None,
            )
            .await?;

        // Create two children depending on parent
        let child1_id = queue
            .add_request_with_dependencies(
                &ctx,
                &RequestType("derive_boundaries".to_string()),
                Some(&repo_id),
                &BlobstoreKey("child1_key".to_string()),
                &[parent_id],
                None,
            )
            .await?;

        let child2_id = queue
            .add_request_with_dependencies(
                &ctx,
                &RequestType("derive_boundaries".to_string()),
                Some(&repo_id),
                &BlobstoreKey("child2_key".to_string()),
                &[parent_id],
                None,
            )
            .await?;

        // Fail the parent with cascade
        let failed = queue.mark_failed_with_cascade(&ctx, &parent_id).await?;
        assert!(failed);

        // Parent should be failed
        let parent_entry = queue
            .test_get_request_entry_by_id(&ctx, &parent_id)
            .await?
            .unwrap();
        assert_eq!(parent_entry.status, RequestStatus::Failed);

        // Both children should also be failed
        let child1_entry = queue
            .test_get_request_entry_by_id(&ctx, &child1_id)
            .await?
            .unwrap();
        assert_eq!(child1_entry.status, RequestStatus::Failed);

        let child2_entry = queue
            .test_get_request_entry_by_id(&ctx, &child2_id)
            .await?
            .unwrap();
        assert_eq!(child2_entry.status, RequestStatus::Failed);

        // Nothing should be dequeueable
        let claimed = queue
            .claim_and_get_new_request(
                &ctx,
                &ClaimedBy("test".to_string()),
                &QueueRepoFilter::Except(vec![]),
                &QueueRequestTypeFilter::All,
            )
            .await?;
        assert!(claimed.is_none());

        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn test_serial_slice_chaining(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let queue = SqlLongRunningRequestsQueue::with_sqlite_in_memory()?;
        let repo_id = RepositoryId::new(0);

        // Create a chain: boundary -> slice1 -> slice2 -> slice3
        let boundary_id = queue
            .add_request(
                &ctx,
                &RequestType("derive_boundaries".to_string()),
                Some(&repo_id),
                &BlobstoreKey("boundary_key".to_string()),
                None,
            )
            .await?;

        let slice1_id = queue
            .add_request_with_dependencies(
                &ctx,
                &RequestType("derive_slice".to_string()),
                Some(&repo_id),
                &BlobstoreKey("slice1_key".to_string()),
                &[boundary_id],
                None,
            )
            .await?;

        let slice2_id = queue
            .add_request_with_dependencies(
                &ctx,
                &RequestType("derive_slice".to_string()),
                Some(&repo_id),
                &BlobstoreKey("slice2_key".to_string()),
                &[boundary_id, slice1_id],
                None,
            )
            .await?;

        let slice3_id = queue
            .add_request_with_dependencies(
                &ctx,
                &RequestType("derive_slice".to_string()),
                Some(&repo_id),
                &BlobstoreKey("slice3_key".to_string()),
                &[boundary_id, slice2_id],
                None,
            )
            .await?;

        // Verify dependencies were recorded correctly
        let slice1_deps = queue.get_dependencies(&ctx, &slice1_id).await?;
        assert_eq!(slice1_deps, vec![boundary_id]);

        let slice2_deps = queue.get_dependencies(&ctx, &slice2_id).await?;
        assert_eq!(slice2_deps.len(), 2);
        assert!(slice2_deps.contains(&boundary_id));
        assert!(slice2_deps.contains(&slice1_id));

        let slice3_deps = queue.get_dependencies(&ctx, &slice3_id).await?;
        assert_eq!(slice3_deps.len(), 2);
        assert!(slice3_deps.contains(&boundary_id));
        assert!(slice3_deps.contains(&slice2_id));

        // Only boundary should be dequeueable initially
        let claimed = queue
            .claim_and_get_new_request(
                &ctx,
                &ClaimedBy("test".to_string()),
                &QueueRepoFilter::Except(vec![]),
                &QueueRequestTypeFilter::All,
            )
            .await?;
        assert!(claimed.is_some());
        assert_eq!(claimed.unwrap().id, boundary_id);

        // No more dequeueable (boundary is inprogress, slices blocked)
        let claimed = queue
            .claim_and_get_new_request(
                &ctx,
                &ClaimedBy("test".to_string()),
                &QueueRepoFilter::Except(vec![]),
                &QueueRequestTypeFilter::All,
            )
            .await?;
        assert!(claimed.is_none());

        // Complete boundary
        let boundary_req_id = RequestId(boundary_id, RequestType("derive_boundaries".to_string()));
        queue
            .mark_ready(
                &ctx,
                &boundary_req_id,
                BlobstoreKey("boundary_result".to_string()),
            )
            .await?;

        // Now slice1 should be dequeueable (boundary is ready)
        let claimed = queue
            .claim_and_get_new_request(
                &ctx,
                &ClaimedBy("test".to_string()),
                &QueueRepoFilter::Except(vec![]),
                &QueueRequestTypeFilter::All,
            )
            .await?;
        assert!(claimed.is_some());
        assert_eq!(claimed.unwrap().id, slice1_id);

        // slice2 still blocked (slice1 is inprogress)
        let claimed = queue
            .claim_and_get_new_request(
                &ctx,
                &ClaimedBy("test".to_string()),
                &QueueRepoFilter::Except(vec![]),
                &QueueRequestTypeFilter::All,
            )
            .await?;
        assert!(claimed.is_none());

        // Complete slice1
        let slice1_req_id = RequestId(slice1_id, RequestType("derive_slice".to_string()));
        queue
            .mark_ready(
                &ctx,
                &slice1_req_id,
                BlobstoreKey("slice1_result".to_string()),
            )
            .await?;

        // Now slice2 should be dequeueable
        let claimed = queue
            .claim_and_get_new_request(
                &ctx,
                &ClaimedBy("test".to_string()),
                &QueueRepoFilter::Except(vec![]),
                &QueueRequestTypeFilter::All,
            )
            .await?;
        assert!(claimed.is_some());
        assert_eq!(claimed.unwrap().id, slice2_id);

        // Complete slice2
        let slice2_req_id = RequestId(slice2_id, RequestType("derive_slice".to_string()));
        queue
            .mark_ready(
                &ctx,
                &slice2_req_id,
                BlobstoreKey("slice2_result".to_string()),
            )
            .await?;

        // Now slice3 should be dequeueable
        let claimed = queue
            .claim_and_get_new_request(
                &ctx,
                &ClaimedBy("test".to_string()),
                &QueueRepoFilter::Except(vec![]),
                &QueueRequestTypeFilter::All,
            )
            .await?;
        assert!(claimed.is_some());
        assert_eq!(claimed.unwrap().id, slice3_id);

        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn test_failure_cascade_multi_level(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let queue = SqlLongRunningRequestsQueue::with_sqlite_in_memory()?;
        let repo_id = RepositoryId::new(0);

        // Create the chain from backfill_enqueue:
        // Boundary (no deps)
        // Slice1 → [Boundary]
        // Slice2 → [Boundary, Slice1]
        // Slice3 → [Boundary, Slice2]
        let boundary_id = queue
            .add_request(
                &ctx,
                &RequestType("derive_boundaries".to_string()),
                Some(&repo_id),
                &BlobstoreKey("boundary_key".to_string()),
                None,
            )
            .await?;

        let slice1_id = queue
            .add_request_with_dependencies(
                &ctx,
                &RequestType("derive_slice".to_string()),
                Some(&repo_id),
                &BlobstoreKey("slice1_key".to_string()),
                &[boundary_id],
                None,
            )
            .await?;

        let slice2_id = queue
            .add_request_with_dependencies(
                &ctx,
                &RequestType("derive_slice".to_string()),
                Some(&repo_id),
                &BlobstoreKey("slice2_key".to_string()),
                &[boundary_id, slice1_id],
                None,
            )
            .await?;

        let slice3_id = queue
            .add_request_with_dependencies(
                &ctx,
                &RequestType("derive_slice".to_string()),
                Some(&repo_id),
                &BlobstoreKey("slice3_key".to_string()),
                &[boundary_id, slice2_id],
                None,
            )
            .await?;

        // Complete boundary so slice1 can be dequeued
        let boundary_req_id = RequestId(boundary_id, RequestType("derive_boundaries".to_string()));
        // Claim boundary first so we can mark it ready (needs inprogress status)
        let claimed = queue
            .claim_and_get_new_request(
                &ctx,
                &ClaimedBy("test".to_string()),
                &QueueRepoFilter::Except(vec![]),
                &QueueRequestTypeFilter::All,
            )
            .await?;
        assert_eq!(claimed.unwrap().id, boundary_id);
        queue
            .mark_ready(
                &ctx,
                &boundary_req_id,
                BlobstoreKey("boundary_result".to_string()),
            )
            .await?;

        // Claim slice1 and then fail it with cascade
        let claimed = queue
            .claim_and_get_new_request(
                &ctx,
                &ClaimedBy("test".to_string()),
                &QueueRepoFilter::Except(vec![]),
                &QueueRequestTypeFilter::All,
            )
            .await?;
        assert_eq!(claimed.unwrap().id, slice1_id);

        // Fail slice1 — should cascade to slice2 (direct dependent)
        // AND slice3 (transitive dependent via slice2)
        let failed = queue.mark_failed_with_cascade(&ctx, &slice1_id).await?;
        assert!(failed);

        // Slice1 should be failed
        let entry = queue
            .test_get_request_entry_by_id(&ctx, &slice1_id)
            .await?
            .unwrap();
        assert_eq!(entry.status, RequestStatus::Failed);

        // Slice2 should be failed (direct dependent of slice1)
        let entry = queue
            .test_get_request_entry_by_id(&ctx, &slice2_id)
            .await?
            .unwrap();
        assert_eq!(entry.status, RequestStatus::Failed);

        // Slice3 should ALSO be failed (transitive dependent via slice2)
        let entry = queue
            .test_get_request_entry_by_id(&ctx, &slice3_id)
            .await?
            .unwrap();
        assert_eq!(entry.status, RequestStatus::Failed);

        // Nothing should be dequeueable
        let claimed = queue
            .claim_and_get_new_request(
                &ctx,
                &ClaimedBy("test".to_string()),
                &QueueRepoFilter::Except(vec![]),
                &QueueRequestTypeFilter::All,
            )
            .await?;
        assert!(claimed.is_none());

        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn test_claim_repo_filter(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let queue = SqlLongRunningRequestsQueue::with_sqlite_in_memory()?;

        let repo_id = RepositoryId::new(0);
        let id = queue
            .add_request(
                &ctx,
                &RequestType("megarepo_sync_changeset".to_string()),
                Some(&repo_id),
                &BlobstoreKey("key".to_string()),
                None,
            )
            .await?;

        // Only([wrong_repo]) should not match
        let result = queue
            .claim_and_get_new_request(
                &ctx,
                &ClaimedBy("me".to_string()),
                &QueueRepoFilter::Only(vec![RepositoryId::new(1)]),
                &QueueRequestTypeFilter::All,
            )
            .await?;
        assert!(result.is_none());

        // Except([this_repo]) should not match
        let result = queue
            .claim_and_get_new_request(
                &ctx,
                &ClaimedBy("me".to_string()),
                &QueueRepoFilter::Except(vec![repo_id]),
                &QueueRequestTypeFilter::All,
            )
            .await?;
        assert!(result.is_none());

        // Only([correct_repo]) should match
        let result = queue
            .claim_and_get_new_request(
                &ctx,
                &ClaimedBy("me".to_string()),
                &QueueRepoFilter::Only(vec![repo_id]),
                &QueueRequestTypeFilter::All,
            )
            .await?;
        assert!(result.is_some());
        assert_eq!(result.unwrap().id, id);

        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn test_find_abandoned_repo_filter(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let queue = SqlLongRunningRequestsQueue::with_sqlite_in_memory()?;

        let repo_id = RepositoryId::new(5);
        let id = queue
            .add_request(
                &ctx,
                &RequestType("megarepo_sync_changeset".to_string()),
                Some(&repo_id),
                &BlobstoreKey("key".to_string()),
                None,
            )
            .await?;

        // Claim the request to make it inprogress
        queue
            .claim_and_get_new_request(
                &ctx,
                &ClaimedBy("me".to_string()),
                &QueueRepoFilter::Except(vec![]),
                &QueueRequestTypeFilter::All,
            )
            .await?;

        // Wait so the request becomes "abandoned"
        tokio::time::sleep(Duration::from_secs(3)).await;
        let now = Timestamp::now();
        let abandoned_timestamp = Timestamp::from_timestamp_secs(now.timestamp_seconds() - 1);

        // Except([this_repo]) should not find it
        let abandoned = queue
            .find_abandoned_requests(
                &ctx,
                &QueueRepoFilter::Except(vec![repo_id]),
                &QueueRequestTypeFilter::All,
                abandoned_timestamp,
            )
            .await?;
        assert!(abandoned.is_empty());

        // Only([wrong_repo]) should not find it
        let abandoned = queue
            .find_abandoned_requests(
                &ctx,
                &QueueRepoFilter::Only(vec![RepositoryId::new(99)]),
                &QueueRequestTypeFilter::All,
                abandoned_timestamp,
            )
            .await?;
        assert!(abandoned.is_empty());

        // Only([correct_repo]) should find it
        let abandoned = queue
            .find_abandoned_requests(
                &ctx,
                &QueueRepoFilter::Only(vec![repo_id]),
                &QueueRequestTypeFilter::All,
                abandoned_timestamp,
            )
            .await?;
        assert_eq!(abandoned.len(), 1);
        assert_eq!(abandoned[0].0, id);

        // Except([]) should also find it
        let abandoned = queue
            .find_abandoned_requests(
                &ctx,
                &QueueRepoFilter::Except(vec![]),
                &QueueRequestTypeFilter::All,
                abandoned_timestamp,
            )
            .await?;
        assert_eq!(abandoned.len(), 1);
        assert_eq!(abandoned[0].0, id);

        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn test_list_old_ready_requests(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let queue = SqlLongRunningRequestsQueue::with_sqlite_in_memory()?;

        let repo5 = RepositoryId::new(5);
        let repo6 = RepositoryId::new(6);
        let megarepo = RequestType("megarepo_sync_changeset".to_string());
        let backfill = RequestType("derive_backfill".to_string());

        for (ty, repo) in [
            (&megarepo, Some(&repo5)),
            (&backfill, Some(&repo5)),
            (&megarepo, Some(&repo6)),
            // A repo-less row: repo exclusion must not drop NULL repo_ids.
            (&megarepo, None),
        ] {
            queue
                .add_request(&ctx, ty, repo, &BlobstoreKey("key".to_string()), None)
                .await?;
        }

        // Claim all four and mark them ready.
        for _ in 0..4 {
            let entry = queue
                .claim_and_get_new_request(
                    &ctx,
                    &ClaimedBy("me".to_string()),
                    &QueueRepoFilter::Except(vec![]),
                    &QueueRequestTypeFilter::All,
                )
                .await?
                .expect("expected a new request to claim");
            let req_id = RequestId(entry.id, entry.request_type);
            queue
                .mark_ready(&ctx, &req_id, BlobstoreKey("result".to_string()))
                .await?;
        }

        // A cutoff in the future matches all ready requests.
        let future = Timestamp::from_timestamp_secs(Timestamp::now().timestamp_seconds() + 3600);
        let all = queue
            .list_old_ready_requests(&ctx, &QueueRepoFilter::Except(vec![]), &future, 100, false)
            .await?;
        assert_eq!(all.len(), 4, "future cutoff should match all ready");

        // A cutoff in the distant past matches none.
        let past = Timestamp::from_timestamp_secs(1);
        let none = queue
            .list_old_ready_requests(&ctx, &QueueRepoFilter::Except(vec![]), &past, 100, false)
            .await?;
        assert!(none.is_empty(), "past cutoff should match none");

        // Repo filtering.
        let repo5_only = queue
            .list_old_ready_requests(
                &ctx,
                &QueueRepoFilter::Only(vec![repo5]),
                &future,
                100,
                false,
            )
            .await?;
        assert_eq!(repo5_only.len(), 2);

        let repo5_excluded = queue
            .list_old_ready_requests(
                &ctx,
                &QueueRepoFilter::Except(vec![repo5]),
                &future,
                100,
                false,
            )
            .await?;
        assert_eq!(repo5_excluded.len(), 2);
        assert!(
            repo5_excluded
                .iter()
                .all(|entry| entry.repo_id != Some(repo5)),
            "excluded repo must not appear, NULL repo_id must be kept"
        );
        assert!(
            repo5_excluded.iter().any(|entry| entry.repo_id.is_none()),
            "NULL repo_id rows must survive repo exclusion"
        );

        // LIMIT must apply after repo exclusion: with two non-excluded rows a
        // limit of 1 still returns exactly one of them (an in-memory filter
        // after LIMIT could return zero here).
        let excluded_limited = queue
            .list_old_ready_requests(
                &ctx,
                &QueueRepoFilter::Except(vec![repo5]),
                &future,
                1,
                false,
            )
            .await?;
        assert_eq!(excluded_limited.len(), 1);
        assert_ne!(excluded_limited[0].repo_id, Some(repo5));

        // Repo exclusion composes with backfill exclusion.
        let excluded_no_backfill = queue
            .list_old_ready_requests(
                &ctx,
                &QueueRepoFilter::Except(vec![repo5]),
                &future,
                100,
                true,
            )
            .await?;
        assert_eq!(excluded_no_backfill.len(), 2);
        assert!(
            excluded_no_backfill
                .iter()
                .all(|entry| entry.request_type != backfill && entry.repo_id != Some(repo5)),
        );

        let empty_only = queue
            .list_old_ready_requests(&ctx, &QueueRepoFilter::Only(vec![]), &future, 100, false)
            .await?;
        assert!(empty_only.is_empty());

        // Backfill exclusion.
        let no_backfill = queue
            .list_old_ready_requests(&ctx, &QueueRepoFilter::Except(vec![]), &future, 100, true)
            .await?;
        assert_eq!(no_backfill.len(), 3);
        assert!(
            no_backfill
                .iter()
                .all(|entry| entry.request_type != backfill),
            "backfill types should be excluded"
        );

        // Limit applies.
        let limited = queue
            .list_old_ready_requests(&ctx, &QueueRepoFilter::Except(vec![]), &future, 1, false)
            .await?;
        assert_eq!(limited.len(), 1);

        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn test_mark_ready_requests_polled(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let queue = SqlLongRunningRequestsQueue::with_sqlite_in_memory()?;
        let ty = RequestType("megarepo_sync_changeset".to_string());

        // One row per state: new, inprogress, ready (with result), and a
        // ready row without a result (simulating corruption via test_mark).
        let new_id = queue
            .add_request(&ctx, &ty, None, &BlobstoreKey("key".to_string()), None)
            .await?;
        let inprogress_id = queue
            .add_request(&ctx, &ty, None, &BlobstoreKey("key".to_string()), None)
            .await?;
        let ready_id = queue
            .add_request(&ctx, &ty, None, &BlobstoreKey("key".to_string()), None)
            .await?;
        let resultless_id = queue
            .add_request(&ctx, &ty, None, &BlobstoreKey("key".to_string()), None)
            .await?;

        for id in [&inprogress_id, &ready_id] {
            let entry = queue.test_get_request_entry_by_id(&ctx, id).await?.unwrap();
            queue
                .mark_in_progress(
                    &ctx,
                    &RequestId(entry.id, entry.request_type),
                    &ClaimedBy("me".to_string()),
                )
                .await?;
        }
        let entry = queue
            .test_get_request_entry_by_id(&ctx, &ready_id)
            .await?
            .unwrap();
        queue
            .mark_ready(
                &ctx,
                &RequestId(entry.id, entry.request_type),
                BlobstoreKey("result".to_string()),
            )
            .await?;
        queue
            .test_mark(&ctx, &resultless_id, RequestStatus::Ready)
            .await?;

        // Empty input is a no-op.
        assert_eq!(queue.mark_ready_requests_polled(&ctx, &[]).await?, 0);

        // Only the ready row with a stored result is flipped.
        let marked = queue
            .mark_ready_requests_polled(
                &ctx,
                &[
                    new_id.clone(),
                    inprogress_id.clone(),
                    ready_id.clone(),
                    resultless_id.clone(),
                ],
            )
            .await?;
        assert_eq!(marked, 1);

        let entry = queue
            .test_get_request_entry_by_id(&ctx, &ready_id)
            .await?
            .unwrap();
        assert_eq!(entry.status, RequestStatus::Polled);
        assert!(entry.polled_at.is_some());

        // Everything else is untouched, and re-running is a no-op.
        for (id, status) in [
            (&new_id, RequestStatus::New),
            (&inprogress_id, RequestStatus::InProgress),
            (&resultless_id, RequestStatus::Ready),
        ] {
            let entry = queue.test_get_request_entry_by_id(&ctx, id).await?.unwrap();
            assert_eq!(entry.status, status);
        }
        assert_eq!(
            queue
                .mark_ready_requests_polled(&ctx, std::slice::from_ref(&ready_id))
                .await?,
            0
        );

        Ok(())
    }
}
