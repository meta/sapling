/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! `status`: what is running, from pidfiles, with a guard against pid
//! reuse (the pid must be the expected binary).

use anyhow::Result;
use serde::Serialize;
use strum::VariantArray;

use crate::deployment::LocalDeployment;
use crate::services;
use crate::services::Service;

#[derive(Serialize)]
struct Row {
    service: Service,
    running: bool,
    pid: Option<i32>,
    address: Option<String>,
}

fn row(deployment: &LocalDeployment, service: Service) -> Row {
    let running_pid = services::read_pid(deployment, service)
        .filter(|pid| services::is_service_pid(deployment, service, *pid).unwrap_or(false));
    Row {
        service,
        running: running_pid.is_some(),
        pid: running_pid,
        address: running_pid.and_then(|_| services::read_addr(deployment, service)),
    }
}

pub(crate) fn run(deployment: &LocalDeployment, json_output: bool) -> Result<()> {
    let rows: Vec<Row> = Service::VARIANTS
        .iter()
        .map(|service| row(deployment, *service))
        .collect();
    if json_output {
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }
    for row in rows {
        match row.pid {
            Some(pid) => println!(
                "{} server: up pid {pid} at {}",
                row.service,
                row.address.as_deref().unwrap_or("?")
            ),
            None => println!("{} server: down", row.service),
        }
    }
    Ok(())
}
