/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! `port`: print the port a service is bound to (for $() substitution).

use anyhow::Result;
use anyhow::anyhow;

use crate::deployment::LocalDeployment;
use crate::services;
use crate::services::Service;

#[derive(clap::Args)]
pub(crate) struct Args {
    #[arg(value_enum)]
    pub(crate) service: Service,
}

pub(crate) fn run(deployment: &LocalDeployment, args: Args) -> Result<()> {
    let addr = services::read_addr(deployment, args.service)
        .ok_or_else(|| anyhow!("{} is not running (no bound address)", args.service))?;
    let port =
        services::parse_port(&addr).ok_or_else(|| anyhow!("could not parse port from {addr}"))?;
    println!("{port}");
    Ok(())
}
