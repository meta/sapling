/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::path::Path;
use std::time::Duration;
use std::time::Instant;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use git_source_of_truth::SqlGitSourceOfTruthConfigBuilder;
use git_symbolic_refs::SqlGitSymbolicRefsBuilder;
use sql_construct::SqlConstruct;

use crate::config;
use crate::deployment::DeploymentLock;
use crate::deployment::LocalDeployment;
use crate::services;
use crate::services::Service;

/// How long running servers get to start serving a new repo.
const SERVE_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(clap::Args)]
pub(crate) struct Args {
    pub(crate) name: String,
    /// Mercurial personality
    #[arg(long, group = "personality")]
    pub(crate) hg: bool,
    /// Git personality
    #[arg(long, group = "personality")]
    pub(crate) git: bool,
    /// Repo id (default: next free id in the local deployment)
    #[arg(long)]
    pub(crate) id: Option<i32>,
}

pub(crate) fn run(deployment: &LocalDeployment, Args { name, hg, git, id }: &Args) -> Result<()> {
    let name = name.as_str();
    let id = *id;
    if !*hg && !*git {
        bail!("one of --hg or --git is required");
    }
    let repo_id = create(deployment, name, *git, id)?;
    println!("created repo {name} (id {repo_id})");
    // A client uses the git server for a git repo and SLAPI otherwise.
    let client_service = if *git { Service::Git } else { Service::Slapi };
    wait_until_served(deployment, name, &[client_service, Service::Scs])
}

/// Write the repo's config, and for a git repo what a plain git clone and
/// push need. Returns the repo id.
fn create(deployment: &LocalDeployment, name: &str, git: bool, id: Option<i32>) -> Result<i32> {
    let _lock = DeploymentLock::acquire(&deployment.dir)?;
    let mut manifest = config::read_json(&deployment.deployment_path())?;
    if config::repo_names(&manifest).iter().any(|n| n == name) {
        bail!("repo {name} already exists in this local deployment");
    }
    let repo_id = config::allocate_repo_id(&manifest, id)?;
    let spec_path = config::repo_spec_path(&deployment.config_dir(), name);
    let spec = if git {
        config::git_repo_spec(name, repo_id)
    } else {
        config::hg_repo_spec(name, repo_id)
    };
    config::validate(&manifest, std::slice::from_ref(&spec))?;
    manifest["repos"]
        .as_array_mut()
        .ok_or_else(|| anyhow!("manifest repos is not an array"))?
        .push(config::deployment_repo(name, repo_id));
    config::validate(&manifest, &[])?;
    // A git server loads a repo's symrefs once, when it builds the repo, so
    // they are written before the manifest lists the repo. Rows left behind
    // by a failure are replaced when the repo is created again.
    if git {
        let db = config::sqlite_db_path(&deployment.dir);
        record_mononoke_as_source_of_truth(&db, repo_id, name)?;
        create_head_symref(&db, repo_id)?;
    }
    config::write_json_atomic(&spec_path, &spec)?;
    config::write_json_atomic(&deployment.deployment_path(), &manifest)?;
    Ok(repo_id)
}

/// Record Mononoke as the source of truth for a git repo: the git server
/// refuses pushes to a repo without that row. The name is stored as bytes,
/// as the server looks it up.
fn record_mononoke_as_source_of_truth(db: &Path, repo_id: i32, name: &str) -> Result<()> {
    let conn =
        rusqlite::Connection::open(db).with_context(|| format!("opening {}", db.display()))?;
    // A running server may hold the database.
    conn.busy_timeout(Duration::from_secs(30))?;
    conn.execute_batch(SqlGitSourceOfTruthConfigBuilder::CREATION_QUERY)
        .context("creating the git source-of-truth table")?;
    conn.execute(
        "REPLACE INTO git_repositories_source_of_truth (repo_id, repo_name, source_of_truth) \
         VALUES (?1, ?2, 'mononoke')",
        rusqlite::params![repo_id, name.as_bytes()],
    )
    .with_context(|| format!("recording Mononoke as the source of truth for {name}"))?;
    Ok(())
}

/// Point the repo's `HEAD` at the `main` branch, so a plain git clone
/// checks it out. The names are stored as bytes, as Mononoke writes them:
/// a text row would not be replaced when `gitimport` or `admin` sets `HEAD`.
fn create_head_symref(db: &Path, repo_id: i32) -> Result<()> {
    let conn =
        rusqlite::Connection::open(db).with_context(|| format!("opening {}", db.display()))?;
    // A running server may hold the database.
    conn.busy_timeout(Duration::from_secs(30))?;
    conn.execute_batch(SqlGitSymbolicRefsBuilder::CREATION_QUERY)
        .context("creating the git symbolic refs table")?;
    conn.execute(
        "REPLACE INTO git_symbolic_refs (repo_id, symref_name, ref_name, ref_type) \
         VALUES (?1, ?2, ?3, ?4)",
        rusqlite::params![repo_id, &b"HEAD"[..], &b"main"[..], &b"branch"[..]],
    )
    .context("creating the HEAD symref")?;
    Ok(())
}

/// Wait until those of `services` that are running serve `repo`: running
/// servers load a new repo through config reconcile, a few seconds later.
fn wait_until_served(deployment: &LocalDeployment, repo: &str, services: &[Service]) -> Result<()> {
    let running: Vec<Service> = services
        .iter()
        .copied()
        .filter(|s| services::is_running(deployment, *s))
        .filter(|s| services::serves_repo(deployment, *s, repo).is_some())
        .collect();
    if running.is_empty() {
        return Ok(());
    }
    let deadline = Instant::now() + SERVE_TIMEOUT;
    let mut waiting = running.clone();
    while !waiting.is_empty() {
        waiting.retain(|s| services::serves_repo(deployment, *s, repo) != Some(true));
        if waiting.is_empty() {
            break;
        }
        if Instant::now() > deadline {
            let names: Vec<String> = waiting.iter().map(Service::to_string).collect();
            bail!(
                "{repo} was created, but {} did not start serving it within {SERVE_TIMEOUT:?}; see `monolode logs`",
                names.join(" and ")
            );
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    let names: Vec<String> = running.iter().map(Service::to_string).collect();
    println!("{repo} is served by {}", names.join(" and "));
    Ok(())
}
#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::process::Command;

    use strum::VariantArray;

    use super::*;
    use crate::commands::init;
    use crate::deployment::Binary;
    use crate::deployment::DeploymentState;
    use crate::deployment::find_deployment;

    #[test]
    fn git_repos_get_mononoke_as_their_source_of_truth() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = dir.path().join("sqlite_dbs");
        record_mononoke_as_source_of_truth(&db, 7, "gitrepo").expect("record");
        // Recording again (a recreated repo) replaces the row.
        record_mononoke_as_source_of_truth(&db, 7, "gitrepo").expect("record again");
        let conn = rusqlite::Connection::open(&db).expect("open");
        let rows: Vec<(i32, Vec<u8>, String)> = conn
            .prepare(
                "SELECT repo_id, repo_name, source_of_truth FROM git_repositories_source_of_truth",
            )
            .expect("prepare")
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .expect("query")
            .collect::<rusqlite::Result<_>>()
            .expect("rows");
        assert_eq!(
            rows,
            vec![(7, b"gitrepo".to_vec(), "mononoke".to_owned())],
            "one row, with the name stored as bytes"
        );
    }

    /// Initialise a local deployment under `root` from placeholder binaries
    /// in `root/bins`, with `admin` a shell script running `admin_script`.
    /// Returns the deployment directory.
    fn init_test_deployment(root: &Path, admin_script: &str) -> PathBuf {
        let deployment_dir = root.join("deployment");
        let certs = root.join("certs");
        std::fs::create_dir_all(&certs).expect("certs dir");
        for name in [
            "root-ca.crt",
            "localhost.crt",
            "localhost.key",
            "server.pem.seeds",
        ] {
            std::fs::write(certs.join(name), "x").expect("cert");
        }
        let knobs = root.join("just_knobs.json");
        std::fs::write(&knobs, "{}").expect("knobs");
        let bin_dir = root.join("bins");
        std::fs::create_dir_all(&bin_dir).expect("bins");
        for binary in Binary::VARIANTS {
            std::fs::write(bin_dir.join(binary.to_string()), "x").expect("bin");
        }
        write_admin(root, admin_script);
        init::run(init::Args {
            path: deployment_dir.clone(),
            buck: false,
            save: false,
            prod: false,
            bin_dir: Some(bin_dir),
            binaries_file: None,
            deployment: Some("test".to_owned()),
            certs_dir: Some(certs),
            just_knobs: Some(knobs),
            no_commit_cloud_allow_list: false,
            oss: false,
            dev: false,
            mode: None,
        })
        .expect("init");
        deployment_dir
    }

    fn write_admin(root: &Path, script: &str) {
        let admin = root.join("bins").join(Binary::Admin.to_string());
        std::fs::write(&admin, format!("#!/bin/sh\n{script}\n")).expect("admin");
        std::fs::set_permissions(&admin, std::fs::Permissions::from_mode(0o755))
            .expect("make admin executable");
    }

    #[test]
    fn git_repos_get_a_head_before_they_are_listed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let deployment =
            find_deployment(Some(init_test_deployment(dir.path(), "exit 0"))).expect("deployment");
        let repo_id = create(&deployment, "gitrepo", true, None).expect("created");
        let conn =
            rusqlite::Connection::open(config::sqlite_db_path(&deployment.dir)).expect("open");
        assert_eq!(
            symrefs(&conn),
            vec![(
                repo_id,
                b"HEAD".to_vec(),
                b"main".to_vec(),
                b"branch".to_vec()
            )]
        );
    }

    #[test]
    fn imported_head_replaces_the_default_head() {
        let dir = tempfile::tempdir().expect("tempdir");
        let deployment =
            find_deployment(Some(init_test_deployment(dir.path(), "exit 0"))).expect("deployment");
        let repo_id = create(&deployment, "gitrepo", true, None).expect("created");
        let conn =
            rusqlite::Connection::open(config::sqlite_db_path(&deployment.dir)).expect("open");
        // As `gitimport` records the imported repo's `HEAD`: Mononoke binds
        // the names as bytes.
        conn.execute(
            "REPLACE INTO git_symbolic_refs (repo_id, symref_name, ref_name, ref_type) \
             VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![repo_id, &b"HEAD"[..], &b"other"[..], &b"branch"[..]],
        )
        .expect("set HEAD");
        assert_eq!(
            symrefs(&conn),
            vec![(
                repo_id,
                b"HEAD".to_vec(),
                b"other".to_vec(),
                b"branch".to_vec()
            )],
            "the default HEAD row is replaced, not kept beside the new one"
        );
    }

    fn symrefs(conn: &rusqlite::Connection) -> Vec<(i32, Vec<u8>, Vec<u8>, Vec<u8>)> {
        conn.prepare("SELECT repo_id, symref_name, ref_name, ref_type FROM git_symbolic_refs")
            .expect("prepare")
            .query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })
            .expect("query")
            .collect::<Result<_, _>>()
            .expect("rows")
    }

    #[test]
    fn failed_git_setup_leaves_no_half_created_repo() {
        let dir = tempfile::tempdir().expect("tempdir");
        let deployment =
            find_deployment(Some(init_test_deployment(dir.path(), "exit 0"))).expect("deployment");
        // The metadata database cannot be opened.
        let db = config::sqlite_db_path(&deployment.dir);
        std::fs::create_dir_all(&db).expect("a directory in the database's place");
        let err = create(&deployment, "gitrepo", true, None).expect_err("the git setup fails");
        assert!(
            format!("{err:#}").contains("unable to open database file"),
            "{err:#}"
        );
        let manifest = config::read_json(&deployment.deployment_path()).expect("deployment");
        assert!(
            config::repo_names(&manifest).is_empty(),
            "the repo is not listed"
        );
        assert!(
            !config::repo_spec_path(&deployment.config_dir(), "gitrepo").exists(),
            "and has no RepoSpec"
        );

        std::fs::remove_dir(&db).expect("remove the directory");
        create(&deployment, "gitrepo", true, None).expect("created once the database opens");
    }

    #[test]
    fn init_and_create_repo_in_temp_deployment() {
        let dir = tempfile::tempdir().expect("tempdir");
        let deployment_dir = init_test_deployment(dir.path(), "exit 0");
        let deployment = LocalDeployment {
            dir: deployment_dir,
            state: DeploymentState {
                version: 1,
                deployment: "test".to_owned(),
                binary_mode: crate::deployment::BinaryMode::BinDir,
                buck_mode: None,
                checkout: None,
                ports: BTreeMap::new(),
            },
        };
        let args = Args {
            name: "repo".to_owned(),
            hg: true,
            git: false,
            id: None,
        };
        run(&deployment, &args).expect("create repo");
        let manifest = config::read_json(&deployment.deployment_path()).expect("deployment");
        assert_eq!(config::repo_names(&manifest), vec!["repo".to_owned()]);
        let spec = config::read_json(&config::repo_spec_path(&deployment.config_dir(), "repo"))
            .expect("spec");
        config::validate(&manifest, &[spec]).expect("created config validates");
        assert!(run(&deployment, &args).is_err());
    }

    /// A local deployment with no config or binaries, enough for the
    /// pidfile checks.
    fn bare_deployment(dir: &Path) -> LocalDeployment {
        std::fs::create_dir_all(dir.join("config/deployments")).expect("config");
        std::fs::create_dir_all(dir.join("run")).expect("run");
        std::fs::write(
            dir.join("monolode.json"),
            r#"{"version": 1, "deployment": "test", "binary_mode": "bin-dir"}"#,
        )
        .expect("state");
        find_deployment(Some(dir.to_path_buf())).expect("deployment")
    }

    #[test]
    fn a_server_that_died_is_not_waited_for() {
        let dir = tempfile::tempdir().expect("tempdir");
        let deployment = bare_deployment(dir.path());
        // The pidfile and address a SLAPI server left when it died.
        let mut child = Command::new("true").spawn().expect("spawn true");
        let pid = child.id();
        child.wait().expect("wait true");
        std::fs::write(deployment.run_dir().join("slapi.pid"), format!("{pid}\n"))
            .expect("pidfile");
        std::fs::write(deployment.run_dir().join("slapi.addr"), "[::1]:1\n").expect("addr");

        let started = Instant::now();
        wait_until_served(&deployment, "repo", &[Service::Slapi]).expect("nothing to wait for");
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "a server that died is not waited for"
        );
    }
}
