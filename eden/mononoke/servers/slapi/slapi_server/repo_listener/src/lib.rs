/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#![cfg_attr(not(fbcode_build), allow(unused_crate_dependencies))]
#![recursion_limit = "256"]

mod connection_acceptor;
mod http_service;
mod netspeedtest;
mod repo_handlers;
mod request_handler;
mod wireproto_sink;

use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use anyhow::Context as _;
use anyhow::Result;
use cached_config::ConfigStore;
use fbinit::FacebookInit;
use futures::channel::oneshot;
use metaconfig_types::CommonConfig;
use mononoke_api::Mononoke;
use mononoke_api::Repo;
use mononoke_app::monitoring::ReadyFlagService;
use ods_counters::OdsCounterManager;
use openssl::ssl::SslAcceptor;
use permission_checker::AclProvider;
use rate_limiting::RateLimitEnvironment;
use scribe_ext::Scribe;
use scuba_ext::MononokeScubaSampleBuilder;

use crate::connection_acceptor::connection_acceptor;
pub use crate::connection_acceptor::wait_for_connections_closed;

pub async fn create_repo_listeners<'a>(
    fb: FacebookInit,
    common_config: CommonConfig,
    mononoke: Arc<Mononoke<Repo>>,
    sockname: String,
    tls_acceptor: SslAcceptor,
    service: ReadyFlagService,
    terminate_process: oneshot::Receiver<()>,
    config_store: &'a ConfigStore,
    scribe: Scribe,
    scuba: &'a MononokeScubaSampleBuilder,
    will_exit: Arc<AtomicBool>,
    cslb_config: Option<String>,
    bound_addr_file: Option<PathBuf>,
    acl_provider: &dyn AclProvider,
    readonly: bool,
    mtls_disabled: bool,
    is_shadow_tier: bool,
    tls_ca_path: Option<&Path>,
    rate_limit_config_path: Option<String>,
    rim_backend: Option<i32>,
    rim_regional_resources: bool,
) -> Result<()> {
    let rate_limiter = {
        let handle = config_store
            .get_config_handle_DEPRECATED(
                rate_limit_config_path.context("rate_limit_config_path is None")?,
            )
            .ok();

        let ods_counter_manager = OdsCounterManager::new(fb);

        handle.and_then(|handle| {
            common_config.loadlimiter_category.clone().map(|category| {
                RateLimitEnvironment::new(fb, category, handle, ods_counter_manager)
            })
        })
    };

    let edenapi = {
        let mut scuba = scuba.clone();
        scuba.add("service", "edenapi");

        slapi_service::build(
            fb,
            scuba,
            Arc::clone(&mononoke),
            will_exit.clone(),
            false,
            None,
            rate_limiter.clone(),
            &common_config,
            readonly,
            mtls_disabled,
            config_store,
            is_shadow_tier,
            tls_ca_path,
            rim_backend,
            rim_regional_resources,
        )
        .context("Error instantiating SaplingRemoteAPI")?
    };

    connection_acceptor(
        fb,
        common_config,
        sockname,
        service,
        mononoke,
        tls_acceptor,
        terminate_process,
        rate_limiter,
        scribe,
        edenapi,
        will_exit,
        config_store,
        cslb_config,
        {
            let mut scuba = scuba.clone();
            scuba.add("service", "wireproto");
            scuba
        },
        bound_addr_file,
        acl_provider,
        readonly,
        mtls_disabled,
    )
    .await
}
