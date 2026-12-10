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
use anyhow::bail;

use crate::config;
use crate::deployment::LocalDeployment;
use crate::deployment::write_atomic;
use crate::services::Service;
use crate::services::parse_port;
use crate::services::read_addr;

/// Generated Sapling config for every repo of the deployment
/// (`client/saplingrc`): what a clone needs to reach the deployment's SLAPI
/// server. A config that includes it can clone any repo with `sl clone`.
///
/// - The `monolode` scheme maps `monolode:<repo>` to the server's current
///   port, and `mono` does the same under the name Mononoke's integration
///   tests use. `sl clone` writes the path it was given into the clone's
///   own config, so a path with a port would pin the clone to it.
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
pub(crate) fn deployment_sapling_config(deployment: &LocalDeployment) -> Result<String> {
    let addr = read_addr(deployment, Service::Slapi)
        .ok_or_else(|| anyhow!("mononoke is not running (no bound address)"))?;
    let port = parse_port(&addr).ok_or_else(|| anyhow!("could not parse port from {addr}"))?;
    let certs = deployment.certs_dir();
    Ok(format!(
        "[schemes]\nmonolode = mononoke://localhost:{port}/\nmono = mononoke://localhost:{port}/\n\n\
         [edenapi]\nurl = https://localhost:{port}/edenapi/\n\n\
         [remotefilelog]\ncachepath = {}\n\n\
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

/// Where the generated Sapling config for every repo lives.
pub(crate) fn deployment_sapling_config_path(deployment: &LocalDeployment) -> PathBuf {
    deployment.dir.join("client").join("saplingrc")
}

/// Generated Sapling config for a repo (`client/<repo>.saplingrc`): the
/// deployment's, with the repo's path, `monolode:<repo>`, and name. A clone
/// made with `monolode clone` includes the file, so later changes reach
/// existing clones.
pub(crate) fn sapling_config(deployment: &LocalDeployment, repo: &str) -> Result<String> {
    Ok(format!(
        "[paths]\ndefault = monolode:{repo}\n\n[remotefilelog]\nreponame = {repo}\n\n{}",
        deployment_sapling_config(deployment)?
    ))
}

/// The test certificate clients present unless a clone picks another.
pub(crate) const DEFAULT_IDENTITY: &str = "client0";

/// Generated git config, included by git clones made with `monolode
/// clone`: the certificates for the git server (`identity`'s), and the
/// rewrite of `monolode:` URLs to its current port. Clones keep
/// `monolode:<repo>.git` as their remote, so regenerating this file at
/// each start keeps them working when the port changes.
pub(crate) fn git_config(deployment: &LocalDeployment, identity: &str) -> Result<String> {
    let addr = read_addr(deployment, Service::Git)
        .ok_or_else(|| anyhow!("git server is not running (no bound address)"))?;
    let port = parse_port(&addr).ok_or_else(|| anyhow!("could not parse port from {addr}"))?;
    let certs = deployment.certs_dir();
    Ok(format!(
        "[http \"https://localhost:{port}/\"]\n\
         \tsslCAInfo = {}\n\tsslCert = {}\n\tsslKey = {}\n\
         [url \"https://localhost:{port}/repos/git/ro/\"]\n\tinsteadOf = monolode:\n",
        certs.join("root-ca.crt").display(),
        certs.join(format!("{identity}.crt")).display(),
        certs.join(format!("{identity}.key")).display(),
    ))
}

/// Where the generated git config for `identity` lives:
/// `client/gitconfig`, or `client/gitconfig-<identity>` for clones made
/// as another identity.
pub(crate) fn git_config_path(deployment: &LocalDeployment, identity: &str) -> PathBuf {
    let name = if identity == DEFAULT_IDENTITY {
        "gitconfig".to_owned()
    } else {
        format!("gitconfig-{identity}")
    };
    deployment.dir.join("client").join(name)
}

/// Generated git config for a git repo (`client/<repo>.gitconfig`),
/// included by its clones made with `monolode clone`: while the LFS server
/// runs, `lfs.url` points at the repo on it. Regenerated at each start, so
/// clones follow the LFS server's port, and lose the setting when it is
/// no longer running.
pub(crate) fn git_repo_config(deployment: &LocalDeployment, repo: &str) -> Result<String> {
    let Some(addr) = read_addr(deployment, Service::Lfs) else {
        return Ok(String::new());
    };
    let port = parse_port(&addr).ok_or_else(|| anyhow!("could not parse port from {addr}"))?;
    Ok(format!("[lfs]\n\turl = http://localhost:{port}/{repo}\n"))
}

pub(crate) fn git_repo_config_path(deployment: &LocalDeployment, repo: &str) -> PathBuf {
    deployment
        .dir
        .join("client")
        .join(format!("{repo}.gitconfig"))
}

/// Write the generated git config for `repo`, returning its path.
pub(crate) fn write_git_repo_config(deployment: &LocalDeployment, repo: &str) -> Result<PathBuf> {
    let path = git_repo_config_path(deployment, repo);
    write_atomic(&path, &git_repo_config(deployment, repo)?)?;
    Ok(path)
}

/// The identities git configs have been generated for besides the
/// default: clones made `--as` them include those files.
fn other_git_identities(deployment: &LocalDeployment) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(deployment.dir.join("client")) else {
        return Vec::new();
    };
    let mut identities: Vec<String> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let identity = name.strip_prefix("gitconfig-")?;
            // Skips the temporary files of atomic writes.
            (!identity.contains('.')).then(|| identity.to_owned())
        })
        .collect();
    identities.sort();
    identities
}

/// Check that `identity` names a test certificate the deployment has.
pub(crate) fn check_identity(deployment: &LocalDeployment, identity: &str) -> Result<()> {
    let certs = deployment.certs_dir();
    let simple = !identity.is_empty()
        && identity
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if simple
        && certs.join(format!("{identity}.crt")).is_file()
        && certs.join(format!("{identity}.key")).is_file()
    {
        return Ok(());
    }
    let mut known: Vec<String> = std::fs::read_dir(&certs)
        .with_context(|| format!("reading {}", certs.display()))?
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let stem = name.strip_suffix(".crt")?;
            certs
                .join(format!("{stem}.key"))
                .is_file()
                .then(|| stem.to_owned())
        })
        .collect();
    known.sort();
    bail!(
        "no test certificate {identity:?} in {} (have: {})",
        certs.display(),
        known.join(", ")
    )
}

/// Write the generated git config for `identity`, returning its path.
pub(crate) fn write_git_config(deployment: &LocalDeployment, identity: &str) -> Result<PathBuf> {
    let path = git_config_path(deployment, identity);
    write_atomic(&path, &git_config(deployment, identity)?)?;
    Ok(path)
}

pub(crate) fn generate_client_configs(deployment: &LocalDeployment) -> Result<()> {
    let dir = deployment.dir.join("client");
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let manifest = config::read_json(&deployment.deployment_path())?;
    if read_addr(deployment, Service::Slapi).is_some() {
        write_atomic(
            &deployment_sapling_config_path(deployment),
            &deployment_sapling_config(deployment)?,
        )?;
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
        write_git_config(deployment, DEFAULT_IDENTITY)?;
        for identity in other_git_identities(deployment) {
            write_git_config(deployment, &identity)?;
        }
    }
    // A RepoSpec that does not deserialize is the servers' to report, not
    // a reason to fail the start.
    for repo in config::repo_names(&manifest) {
        if let Ok(config::RepoScheme::Git) = config::repo_scheme(&deployment.config_dir(), &repo) {
            write_git_repo_config(deployment, &repo)?;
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
    fn deployment_sapling_config_names_no_repo() {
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
        let config = deployment_sapling_config(&deployment).expect("config");
        for line in [
            "monolode = mononoke://localhost:4321/",
            "mono = mononoke://localhost:4321/",
            "url = https://localhost:4321/edenapi/",
        ] {
            assert!(
                config.lines().any(|l| l == line),
                "{line:?} missing from:\n{config}"
            );
        }
        assert!(
            !config.contains("[paths]") && !config.contains("reponame"),
            "the deployment's config names no repo:\n{config}"
        );
        let repo_config = sapling_config(&deployment, "repo").expect("repo config");
        assert!(
            repo_config.ends_with(&config),
            "a repo's config is the deployment's with the repo's path and name:\n{repo_config}"
        );
    }

    #[test]
    fn git_repo_config_points_lfs_at_the_running_server() {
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
        assert_eq!(
            git_repo_config(&deployment, "repo").expect("config"),
            "",
            "without an LFS server, the repo's config sets nothing"
        );
        std::fs::create_dir_all(deployment.run_dir()).expect("run dir");
        std::fs::write(deployment.run_dir().join("lfs.addr"), "[::1]:7890\n").expect("lfs.addr");
        assert_eq!(
            git_repo_config(&deployment, "repo").expect("config"),
            "[lfs]\n\turl = http://localhost:7890/repo\n",
            "with one, lfs.url names the repo on it"
        );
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
        assert!(
            git_config(&deployment, DEFAULT_IDENTITY).is_err(),
            "no git server, no config"
        );
        std::fs::create_dir_all(deployment.run_dir()).expect("run dir");
        std::fs::write(deployment.run_dir().join("git.addr"), "127.0.0.1:5678\n")
            .expect("git.addr");
        let config = git_config(&deployment, DEFAULT_IDENTITY).expect("config");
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

    #[test]
    fn clones_as_another_identity_get_their_own_git_config() {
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
        let certs = deployment.certs_dir();
        std::fs::create_dir_all(&certs).expect("certs dir");
        for name in ["client0", "client1"] {
            std::fs::write(certs.join(format!("{name}.crt")), "").expect("crt");
            std::fs::write(certs.join(format!("{name}.key")), "").expect("key");
        }
        std::fs::write(certs.join("root-ca.crt"), "").expect("ca");
        check_identity(&deployment, "client1").expect("client1 has a certificate");
        let err = check_identity(&deployment, "nobody").expect_err("no certificate");
        assert!(
            err.to_string().contains("(have: client0, client1)"),
            "the error lists the identities: {err:#}"
        );
        assert!(
            check_identity(&deployment, "../client1").is_err(),
            "an identity is a plain name"
        );

        std::fs::create_dir_all(deployment.run_dir()).expect("run dir");
        std::fs::write(deployment.run_dir().join("git.addr"), "127.0.0.1:5678\n")
            .expect("git.addr");
        let path = write_git_config(&deployment, "client1").expect("write");
        assert_eq!(path, dir.path().join("client/gitconfig-client1"));
        let config = std::fs::read_to_string(&path).expect("read");
        assert!(
            config.contains(&format!(
                "sslCert = {}",
                certs.join("client1.crt").display()
            )),
            "{config}"
        );
        assert_eq!(
            git_config_path(&deployment, DEFAULT_IDENTITY),
            dir.path().join("client/gitconfig"),
            "the default identity keeps the plain name"
        );
        std::fs::write(dir.path().join("client/gitconfig-client1.tmp"), "").expect("tmp");
        assert_eq!(
            other_git_identities(&deployment),
            ["client1"],
            "regenerated at each start, without temporary files"
        );
    }
}
