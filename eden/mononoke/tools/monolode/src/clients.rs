/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Generated client configuration: Sapling config files (saplingrc) and the
//! environment for scsc.

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;

use crate::config;
use crate::deployment::LocalDeployment;
use crate::deployment::write_atomic;
use crate::services::Service;
use crate::services::parse_port;
use crate::services::read_addr;

pub(crate) fn sapling_config(deployment: &LocalDeployment, repo: &str) -> Result<String> {
    let addr = read_addr(deployment, Service::Slapi)
        .ok_or_else(|| anyhow!("mononoke is not running (no bound address)"))?;
    let port = parse_port(&addr).ok_or_else(|| anyhow!("could not parse port from {addr}"))?;
    let certs = deployment.certs_dir();
    Ok(format!(
        "[paths]\ndefault = mononoke://localhost:{port}/{repo}\n\n\
         [edenapi]\nurl = https://localhost:{port}/edenapi/\n\n\
         [remotefilelog]\nreponame = {repo}\ncachepath = {}\n\n\
         [remotenames]\nselectivepulldefault = main\n\n\
         [web]\ncacerts = {}\n\n\
         [auth]\nmononoke.prefix = *\nmononoke.schemes = https mononoke\n\
         mononoke.cert = {}\nmononoke.key = {}\nmononoke.cn = localhost\n\n\
         [commitcloud]\nautomigrate = false\n",
        deployment.dir.join("client/remotefilelog-cache").display(),
        certs.join("root-ca.crt").display(),
        certs.join("client0.crt").display(),
        certs.join("client0.key").display(),
    ))
}

pub(crate) fn generate_client_configs(deployment: &LocalDeployment) -> Result<()> {
    let dir = deployment.dir.join("client");
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let manifest = config::read_json(&deployment.deployment_path())?;
    if read_addr(deployment, Service::Slapi).is_some() {
        for repo in config::repo_names(&manifest) {
            let content = sapling_config(deployment, &repo)?;
            write_atomic(
                &deployment
                    .dir
                    .join("client")
                    .join(format!("{repo}.saplingrc")),
                &content,
            )?;
        }
    }
    Ok(())
}

pub(crate) fn scsc_env(deployment: &LocalDeployment) -> Vec<(String, String)> {
    let certs = deployment.certs_dir();
    vec![
        ("MONONOKE_INTEGRATION_TEST_DISABLE_SR".into(), "true".into()),
        (
            "MONONOKE_INTEGRATION_TEST_EXPECTED_THRIFT_SERVER_IDENTITY".into(),
            "SERVICE_IDENTITY:server".into(),
        ),
        (
            "THRIFT_TLS_CL_CERT_PATH".into(),
            certs.join("client0.crt").display().to_string(),
        ),
        (
            "THRIFT_TLS_CL_KEY_PATH".into(),
            certs.join("client0.key").display().to_string(),
        ),
        (
            "THRIFT_TLS_CL_CA_PATH".into(),
            certs.join("root-ca.crt").display().to_string(),
        ),
    ]
}
