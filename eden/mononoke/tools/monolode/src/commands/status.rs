/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! `status`: what is running, from pidfiles, with a guard against pid
//! reuse (the pid must be the expected binary).

use anyhow::Result;
use serde_json::json;

use crate::deployment::LocalDeployment;
use crate::services;
use crate::services::SERVICES;

pub(crate) fn run(deployment: &LocalDeployment, json_output: bool) -> Result<()> {
    let mut rows = Vec::new();
    for service in SERVICES {
        let pid = services::read_pid(deployment, service);
        let running = pid
            .is_some_and(|pid| services::is_service_pid(deployment, service, pid).unwrap_or(false));
        rows.push(json!({
            "service": service,
            "running": running,
            "pid": if running { pid } else { None },
            "address": if running { services::read_addr(deployment, service) } else { None },
        }));
    }
    if json_output {
        println!("{}", serde_json::to_string_pretty(&rows)?);
    } else {
        for row in &rows {
            let state = if row["running"].as_bool().unwrap_or(false) {
                format!(
                    "up pid {} at {}",
                    row["pid"],
                    row["address"].as_str().unwrap_or("?")
                )
            } else {
                "down".to_owned()
            };
            println!("{} server: {state}", row["service"].as_str().unwrap_or("?"));
        }
    }
    Ok(())
}
