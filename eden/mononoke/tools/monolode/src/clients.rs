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

/// Generated Sapling config for a repo. A clone made with `monolode clone`
/// includes the file, so later changes reach existing clones.
///
/// - The `experimental` and `remotenames.forceto` settings are the ones
///   production clients get as the wire protocol is retired: lookups,
///   bookmark pushes and merge pushes all go over SLAPI, which already has
///   the local deployment's certificates, and a bare `sl push` asks for
///   `--to` instead of falling back to the wire protocol.
/// - `treemanifest.pullprefetchrevs` is empty because the production
///   default names `master`, which local repos do not have.
/// - `commitcloud.supported-url-regex` admits the local server: the
///   production pattern only matches production hosts.
/// - `auth.mononoke.priority` beats the priorities (up to 99) of the
///   production auth entries, so a command that still opens a
///   wire-protocol connection presents the test certificate. `sl bookmarks
///   --remote` does: its remote peer does not see repo-level
///   `experimental` settings, lazy connect included.
pub(crate) fn sapling_config(deployment: &LocalDeployment, repo: &str) -> Result<String> {
    let addr = read_addr(deployment, Service::Slapi)
        .ok_or_else(|| anyhow!("mononoke is not running (no bound address)"))?;
    let port = parse_port(&addr).ok_or_else(|| anyhow!("could not parse port from {addr}"))?;
    let certs = deployment.certs_dir();
    Ok(format!(
        "[paths]\ndefault = mononoke://localhost:{port}/{repo}\n\n\
         [edenapi]\nurl = https://localhost:{port}/edenapi/\n\n\
         [remotefilelog]\nreponame = {repo}\ncachepath = {}\n\n\
         [remotenames]\nselectivepulldefault = main\nforceto = true\n\n\
         [experimental]\nmononokepeer-lazy-connect = true\nslapi-bookmark-push = true\n\
         edenapi-push-merges = true\n\n\
         [treemanifest]\npullprefetchrevs =\n\n\
         [web]\ncacerts = {}\n\n\
         [auth]\nmononoke.prefix = *\nmononoke.schemes = https mononoke\n\
         mononoke.cert = {}\nmononoke.key = {}\nmononoke.cn = localhost\n\
         mononoke.priority = 1000\n\n\
         [commitcloud]\nautomigrate = false\nsupported-url-regex = .*\n",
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deployment::BinaryMode;
    use crate::deployment::DeploymentState;

    #[test]
    fn sapling_config_keeps_clients_off_the_wire_protocol() {
        let dir = tempfile::tempdir().expect("tempdir");
        let deployment = LocalDeployment {
            dir: dir.path().to_path_buf(),
            state: DeploymentState {
                version: 1,
                deployment: "test".to_owned(),
                binary_mode: BinaryMode::BinDir,
                buck_mode: None,
                checkout: None,
                ports: Default::default(),
            },
        };
        std::fs::create_dir_all(deployment.run_dir()).expect("run dir");
        std::fs::write(deployment.run_dir().join("slapi.addr"), "[::1]:4321\n")
            .expect("slapi.addr");
        let config = sapling_config(&deployment, "repo").expect("config");
        for line in [
            "default = mononoke://localhost:4321/repo",
            "forceto = true",
            "mononokepeer-lazy-connect = true",
            "slapi-bookmark-push = true",
            "edenapi-push-merges = true",
            "pullprefetchrevs =",
            "mononoke.priority = 1000",
            "supported-url-regex = .*",
        ] {
            assert!(
                config.lines().any(|l| l == line),
                "{line:?} missing from:\n{config}"
            );
        }
    }
}
