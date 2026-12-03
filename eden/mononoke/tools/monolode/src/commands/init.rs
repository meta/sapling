/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use serde_json::json;

use crate::config;
use crate::deployment::BINARY_NAMES;
use crate::deployment::DeploymentState;
use crate::deployment::LocalDeployment;
use crate::deployment::OPTIONAL_BINARY_NAMES;
use crate::deployment::find_checkout_file;
use crate::deployment::parse_binaries_file;
use crate::deployment::write_atomic;
use crate::deployment::write_binaries_file;
use crate::facebook::buck::buck_build_binaries;
use crate::facebook::buck::find_fbsource_root;

#[derive(clap::Args)]
pub(crate) struct Args {
    /// Where to create the local deployment
    pub(crate) path: PathBuf,
    /// Build binaries with Buck and record their paths
    #[arg(long, group = "binary_mode")]
    pub(crate) buck: bool,
    /// Build with Buck, then copy stripped binaries into the deployment
    #[arg(long, group = "binary_mode")]
    pub(crate) save: bool,
    /// Fetch production packages for the servers (tools still Buck-built)
    #[arg(long, group = "binary_mode")]
    pub(crate) prod: bool,
    /// Use binaries from this directory (mononoke, scs_server, admin, testtool, scsc)
    #[arg(long, group = "binary_mode")]
    pub(crate) bin_dir: Option<PathBuf>,
    /// Use a file listing binary paths (`name=path` per line), as the
    /// integration tests provide
    #[arg(long, group = "binary_mode")]
    pub(crate) binaries_file: Option<PathBuf>,
    /// Deployment name (default: the directory name)
    #[arg(long)]
    pub(crate) deployment: Option<String>,
    /// Build with the open-source Rust mode (@fbcode//mode/dev-rust-oss)
    #[arg(long, group = "buck_mode")]
    pub(crate) oss: bool,
    /// Build with the dev mode (@fbcode//mode/dev)
    #[arg(long, group = "buck_mode")]
    pub(crate) dev: bool,
    /// Build with this Buck mode (name under @fbcode//mode/, or a full @mode)
    #[arg(long, group = "buck_mode")]
    pub(crate) mode: Option<String>,
    /// Directory holding test certificates (localhost/client0/proxy/root-ca)
    #[arg(long)]
    pub(crate) certs_dir: Option<PathBuf>,
    /// just_knobs.json to seed the deployment with
    #[arg(long)]
    pub(crate) just_knobs: Option<PathBuf>,
}

pub(crate) fn run(
    Args {
        path,
        buck,
        save,
        prod,
        bin_dir,
        binaries_file,
        deployment,
        certs_dir,
        just_knobs,
        oss,
        dev,
        mode,
    }: Args,
) -> Result<()> {
    let dir = if path.is_absolute() {
        path
    } else {
        std::env::current_dir()?.join(path)
    };
    if dir.join("deployment.json").exists() {
        bail!("{} is already a local deployment", dir.display());
    }
    let deployment = deployment.unwrap_or_else(|| {
        dir.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "local".to_owned())
    });

    for sub in [
        "bin",
        "certs",
        "configerator",
        "config/deployments",
        "config/repos/local",
        "data/blobs",
        "data/mutable_blobs",
        "data/ephemeral_blobs",
        "data/async_requests_blobs",
        "data/sqlite",
        "run",
        "logs",
        "scribe",
        "client",
    ] {
        let path = dir.join(sub);
        std::fs::create_dir_all(&path).with_context(|| format!("creating {}", path.display()))?;
    }

    // Config: the deployment (no repos yet) under the --config root,
    // plus the ancillary configerator files the servers read by path.
    let cfgr = dir.join("configerator");
    let deployment_config = config::empty_deployment(&dir, &deployment);
    config::validate(&deployment_config, &[])?;
    config::write_json_atomic(
        &config::deployment_path(&dir.join("config"), &deployment),
        &deployment_config,
    )?;
    config::write_json_atomic(
        &cfgr.join("scm/mononoke/redaction/redaction_sets"),
        &json!({"all_redactions": []}),
    )?;
    config::write_json_atomic(
        &cfgr.join("scm/mononoke/observability/observability_config"),
        &json!({
            "slog_config": {"level": 4},
            "scuba_config": {"level": 1, "verbose_sessions": [], "verbose_unixnames": [], "verbose_source_hostnames": []},
            "enabled_experiments_jk": []
        }),
    )?;
    for name in ["all", "current"] {
        config::write_json_atomic(
            &cfgr.join(format!("scm/mononoke/repos/commitsyncmaps/{name}")),
            &json!({}),
        )?;
    }

    // Certificates and JustKnobs seed.
    let certs_src = certs_dir
        .or_else(|| find_checkout_file("eden/mononoke/tests/integration/certs/facebook"))
        .ok_or_else(|| anyhow!("could not find test certificates; pass --certs-dir"))?;
    for entry in std::fs::read_dir(&certs_src)
        .with_context(|| format!("reading certs in {}", certs_src.display()))?
    {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.ends_with(".crt") || name.ends_with(".key") || name.ends_with(".seeds") {
            let dest = dir.join("certs").join(name.as_ref());
            std::fs::copy(entry.path(), &dest).with_context(|| {
                format!("copying {} to {}", entry.path().display(), dest.display())
            })?;
        }
    }
    let knobs_src = just_knobs
        .or_else(|| {
            find_checkout_file(
                "eden/mononoke/common/mononoke_macros/test_just_knobs/just_knobs.json",
            )
        })
        .ok_or_else(|| anyhow!("could not find test just_knobs.json; pass --just-knobs"))?;
    // Seed the test JustKnobs verbatim; parse once so a malformed seed
    // fails at init rather than at server start. Servers read knobs at
    // start; RepoSpec edits reload live through the reconcile loop.
    let knobs_text = std::fs::read_to_string(&knobs_src)
        .with_context(|| format!("reading just_knobs.json from {}", knobs_src.display()))?;
    serde_json::from_str::<serde_json::Value>(&knobs_text).context("parsing just_knobs.json")?;
    write_atomic(&cfgr.join("just_knobs.json"), &knobs_text)?;

    // The file ACL provider matches the identities in the test
    // certificates: the facebook certs carry Mononoke identities, the
    // open-source certs are plain X.509 subjects.
    let client_identities = if cfg!(fbcode_build) {
        ["USER:myusername0", "SERVICE_IDENTITY:proxy"]
    } else {
        [
            "X509_SUBJECT_NAME:CN=client0,O=Mononoke,C=US,ST=CA",
            "X509_SUBJECT_NAME:CN=proxy,O=Mononoke,C=US,ST=CA",
        ]
    };
    write_atomic(
        &dir.join("acls.json"),
        &serde_json::to_string_pretty(&json!({
            "repos": {"default": {"actions": {
                "read": client_identities,
                "write": client_identities
            }}}
        }))?,
    )?;

    // Binaries.
    let buck_mode = crate::facebook::buck::buck_mode(oss, dev, mode.as_deref());
    let (mode, binaries) = if buck {
        let root = find_fbsource_root()?;
        ("buck", buck_build_binaries(&root, &buck_mode)?)
    } else if save {
        let root = find_fbsource_root()?;
        (
            "save",
            crate::facebook::buck::save_binaries(&root, &dir, &buck_mode)?,
        )
    } else if prod {
        let root = find_fbsource_root()?;
        let tools = crate::facebook::buck::buck_build_tools(&root, &buck_mode)?;
        (
            "prod",
            crate::facebook::prod::prod_binaries(&dir, tools, false)?,
        )
    } else if let Some(bin_dir) = bin_dir {
        // Absolute, so services start from it whatever the caller's cwd.
        let bin_dir = std::path::absolute(&bin_dir)
            .with_context(|| format!("resolving --bin-dir {}", bin_dir.display()))?;
        let mut binaries = BTreeMap::new();
        for name in BINARY_NAMES {
            let p = bin_dir.join(name);
            if p.exists() {
                binaries.insert(name.to_owned(), p);
            } else if !OPTIONAL_BINARY_NAMES.contains(&name) {
                bail!("--bin-dir {} has no {name} binary", bin_dir.display());
            }
        }
        let binaries = binaries;
        ("bin-dir", binaries)
    } else if let Some(file) = binaries_file {
        // As with --bin-dir: record absolute paths (so services start
        // whatever the caller's cwd) and check the required binaries
        // are actually there.
        let binaries = parse_binaries_file(&file)?
            .into_iter()
            .map(|(name, path)| {
                let path = std::path::absolute(&path)
                    .with_context(|| format!("resolving {name} binary {}", path.display()))?;
                if !path.exists() {
                    bail!(
                        "--binaries-file entry for {name} does not exist: {}",
                        path.display()
                    );
                }
                Ok((name, path))
            })
            .collect::<Result<BTreeMap<_, _>>>()?;
        if let Some(name) = BINARY_NAMES
            .iter()
            .find(|name| !binaries.contains_key(**name) && !OPTIONAL_BINARY_NAMES.contains(name))
        {
            bail!("--binaries-file {} has no {name} entry", file.display());
        }
        ("file", binaries)
    } else {
        bail!("one of --buck, --save, --prod, --bin-dir or --binaries-file is required");
    };
    write_binaries_file(&dir, &binaries)?;

    let state = DeploymentState {
        version: 1,
        deployment: deployment.clone(),
        binary_mode: mode.to_owned(),
        buck_mode: matches!(mode, "buck" | "save" | "prod").then_some(buck_mode),
        ports: BTreeMap::new(),
    };
    if mode == "buck" {
        crate::deployment::link_self_into_bin(&dir)?;
    }
    let local = LocalDeployment { dir, state };
    local.save_state()?;
    println!(
        "created local deployment {} (deployment {deployment}, binaries: {mode})",
        local.dir.display()
    );
    Ok(())
}
