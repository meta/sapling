/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! `source-of-truth`: show or set which system takes pushes for a git repo.

use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;

use crate::config;
use crate::deployment::DeploymentLock;
use crate::deployment::LocalDeployment;
use crate::git_db;
use crate::git_db::SourceOfTruth;

#[derive(clap::Args)]
pub(crate) struct Args {
    /// A git repo of the local deployment
    pub(crate) repo: String,
    /// The source of truth to record; prints the current one when omitted
    #[arg(value_enum, conflicts_with = "clear")]
    pub(crate) value: Option<SourceOfTruth>,
    /// Remove the repo's record, as for a repo no system has claimed
    #[arg(long)]
    pub(crate) clear: bool,
}

pub(crate) fn run(deployment: &LocalDeployment, args: Args) -> Result<()> {
    let manifest = config::read_json(&deployment.deployment_path())?;
    let repo_id = manifest["repos"]
        .as_array()
        .and_then(|repos| repos.iter().find(|r| r["repo_name"] == args.repo.as_str()))
        .and_then(|r| r["repo_id"].as_i64())
        .ok_or_else(|| anyhow!("no repo {} in this local deployment", args.repo))?;
    let repo_id = i32::try_from(repo_id)?;
    if config::repo_scheme(&deployment.config_dir(), &args.repo)? != config::RepoScheme::Git {
        bail!("{} is not a git repo", args.repo);
    }
    let db = config::sqlite_db_path(&deployment.dir);
    if args.value.is_none() && !args.clear {
        let current = git_db::source_of_truth(&db, repo_id)?;
        println!("{}", current.as_deref().unwrap_or("none"));
        return Ok(());
    }
    let _lock = DeploymentLock::acquire(&deployment.dir)?;
    git_db::record_source_of_truth(&db, repo_id, &args.repo, args.value)?;
    match args.value {
        Some(value) => println!("set the source of truth for {} to {value}", args.repo),
        None => println!("cleared the source of truth for {}", args.repo),
    }
    Ok(())
}
