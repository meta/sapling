/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! `env`: shell exports for clients (ports and the scsc variables), for
//! `eval "$(monolode env)"`.

use std::collections::BTreeMap;

use anyhow::Result;
use strum::VariantArray;

use crate::clients;
use crate::deployment::LocalDeployment;
use crate::services;
use crate::services::Service;

pub(crate) fn run(deployment: &LocalDeployment, json_output: bool) -> Result<()> {
    let mut vars: BTreeMap<String, String> = BTreeMap::new();
    vars.insert("MONOLODE_DIR".into(), deployment.dir.display().to_string());
    for service in Service::VARIANTS {
        // `<SERVICE>_ADDR` and `<SERVICE>_PORT`, e.g. LAND_SERVICE_PORT.
        let prefix = service.to_string().to_uppercase();
        if let Some(addr) = services::read_addr(deployment, *service) {
            if let Some(port) = services::parse_port(&addr) {
                vars.insert(format!("{prefix}_PORT"), port.to_string());
            }
            vars.insert(format!("{prefix}_ADDR"), addr);
        }
    }
    for (k, v) in clients::scsc_env(deployment) {
        vars.insert(k, v);
    }
    if json_output {
        println!("{}", serde_json::to_string_pretty(&vars)?);
    } else {
        for (k, v) in vars {
            println!("export {k}={}", shell_quote(&v));
        }
    }
    Ok(())
}

/// Single-quotes `value` for a POSIX shell, so `eval` sees it verbatim.
fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_quote_keeps_values_verbatim() {
        assert_eq!(shell_quote("[::1]:123"), "'[::1]:123'");
        assert_eq!(shell_quote("/a dir/x"), "'/a dir/x'");
        assert_eq!(shell_quote("it's"), r"'it'\''s'");
    }
}
