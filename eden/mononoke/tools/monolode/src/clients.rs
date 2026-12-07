/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Generated client configuration: Sapling config files (saplingrc), the
//! git config git clones include, and the environment for scsc.

use std::path::PathBuf;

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
/// - The repo's path is `monolode:<repo>`, and the `monolode` scheme here
///   maps it to the server's current port. `sl clone` writes the path it
///   was given into the clone's own config, so a path with a port would
///   pin the clone to it.
/// - The `push.edenapi`, `experimental` and `remotenames.forceto` settings
///   are the ones production clients get as the wire protocol is retired:
///   lookups, pushes, bookmark pushes and merge pushes all go over SLAPI,
///   which already has the local deployment's certificates, and a bare
///   `sl push` asks for `--to` instead of falling back to the wire
///   protocol. Production clients get `push.edenapi` from dynamic config,
///   which other builds (tests included) do not load.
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
        "[paths]\ndefault = monolode:{repo}\n\n\
         [schemes]\nmonolode = mononoke://localhost:{port}/\n\n\
         [edenapi]\nurl = https://localhost:{port}/edenapi/\n\n\
         [remotefilelog]\nreponame = {repo}\ncachepath = {}\n\n\
         [remotenames]\nselectivepulldefault = main\nforceto = true\n\n\
         [push]\nedenapi = true\n\n\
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

/// Generated git config, included by git clones made with `monolode
/// clone`: the certificates for the git server, and the rewrite of
/// `monolode:` URLs to its current port. Clones keep `monolode:<repo>.git`
/// as their remote, so regenerating this file at each start keeps them
/// working when the port changes.
pub(crate) fn git_config(deployment: &LocalDeployment) -> Result<String> {
    let addr = read_addr(deployment, Service::Git)
        .ok_or_else(|| anyhow!("git server is not running (no bound address)"))?;
    let port = parse_port(&addr).ok_or_else(|| anyhow!("could not parse port from {addr}"))?;
    let certs = deployment.certs_dir();
    Ok(format!(
        "[http \"https://localhost:{port}/\"]\n\
         \tsslCAInfo = {}\n\tsslCert = {}\n\tsslKey = {}\n\
         [url \"https://localhost:{port}/repos/git/ro/\"]\n\tinsteadOf = monolode:\n",
        certs.join("root-ca.crt").display(),
        certs.join("client0.crt").display(),
        certs.join("client0.key").display(),
    ))
}

/// Where the generated git config lives.
pub(crate) fn git_config_path(deployment: &LocalDeployment) -> PathBuf {
    deployment.dir.join("client/gitconfig")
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
    if read_addr(deployment, Service::Git).is_some() {
        write_atomic(&git_config_path(deployment), &git_config(deployment)?)?;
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
            "default = monolode:repo",
            "monolode = mononoke://localhost:4321/",
            "forceto = true",
            "edenapi = true",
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

    #[test]
    fn git_config_rewrites_monolode_urls_to_the_current_port() {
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
        assert!(git_config(&deployment).is_err(), "no git server, no config");
        std::fs::create_dir_all(deployment.run_dir()).expect("run dir");
        std::fs::write(deployment.run_dir().join("git.addr"), "127.0.0.1:5678\n")
            .expect("git.addr");
        let config = git_config(&deployment).expect("config");
        for line in [
            "[http \"https://localhost:5678/\"]",
            "[url \"https://localhost:5678/repos/git/ro/\"]",
            "\tinsteadOf = monolode:",
        ] {
            assert!(
                config.lines().any(|l| l == line),
                "{line:?} missing from:\n{config}"
            );
        }
    }
}
