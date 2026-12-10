/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Git repo state Monolode keeps in the deployment's SQLite database.

use std::path::Path;
use std::time::Duration;

use anyhow::Context;
use anyhow::Result;
use git_source_of_truth::SqlGitSourceOfTruthConfigBuilder;
use sql_construct::SqlConstruct;

/// Which system takes pushes for a git repo. The git server refuses pushes
/// to a repo whose source of truth is not Mononoke, or that has none.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum, strum::Display)]
#[strum(serialize_all = "snake_case")]
pub(crate) enum SourceOfTruth {
    Mononoke,
    Metagit,
    Locked,
    Reserved,
}

fn open(db: &Path) -> Result<rusqlite::Connection> {
    let conn =
        rusqlite::Connection::open(db).with_context(|| format!("opening {}", db.display()))?;
    // A running server may hold the database.
    conn.busy_timeout(Duration::from_secs(30))?;
    conn.execute_batch(SqlGitSourceOfTruthConfigBuilder::CREATION_QUERY)
        .context("creating the git source-of-truth table")?;
    Ok(conn)
}

/// Record `value` as the source of truth for the git repo `name`, or with
/// `None` remove its record. The name is stored as bytes, as the server
/// looks it up.
pub(crate) fn record_source_of_truth(
    db: &Path,
    repo_id: i32,
    name: &str,
    value: Option<SourceOfTruth>,
) -> Result<()> {
    let conn = open(db)?;
    match value {
        Some(value) => conn.execute(
            "REPLACE INTO git_repositories_source_of_truth (repo_id, repo_name, source_of_truth) \
             VALUES (?1, ?2, ?3)",
            rusqlite::params![repo_id, name.as_bytes(), value.to_string()],
        ),
        None => conn.execute(
            "DELETE FROM git_repositories_source_of_truth WHERE repo_id = ?1",
            rusqlite::params![repo_id],
        ),
    }
    .with_context(|| format!("recording the source of truth for {name}"))?;
    Ok(())
}

/// The recorded source of truth for the git repo with `repo_id`, as stored.
pub(crate) fn source_of_truth(db: &Path, repo_id: i32) -> Result<Option<String>> {
    let conn = open(db)?;
    let mut stmt = conn.prepare(
        "SELECT CAST(source_of_truth AS TEXT) FROM git_repositories_source_of_truth WHERE repo_id = ?1",
    )?;
    let mut rows = stmt.query_map(rusqlite::params![repo_id], |row| row.get::<_, String>(0))?;
    rows.next()
        .transpose()
        .context("reading the git source of truth")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(db: &Path) -> Vec<(i32, Vec<u8>, String)> {
        let conn = rusqlite::Connection::open(db).expect("open");
        conn.prepare(
            "SELECT repo_id, repo_name, CAST(source_of_truth AS TEXT) FROM git_repositories_source_of_truth",
        )
        .expect("prepare")
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .expect("query")
        .collect::<rusqlite::Result<_>>()
        .expect("rows")
    }

    #[test]
    fn source_of_truth_is_replaced_and_removed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = dir.path().join("sqlite_dbs");
        record_source_of_truth(&db, 7, "gitrepo", Some(SourceOfTruth::Mononoke)).expect("record");
        assert_eq!(
            rows(&db),
            vec![(7, b"gitrepo".to_vec(), "mononoke".to_owned())],
            "one row, with the name stored as bytes"
        );
        record_source_of_truth(&db, 7, "gitrepo", Some(SourceOfTruth::Metagit))
            .expect("record again");
        assert_eq!(
            source_of_truth(&db, 7).expect("read"),
            Some("metagit".to_owned()),
            "recording again replaces the row"
        );
        record_source_of_truth(&db, 7, "gitrepo", None).expect("remove");
        assert!(rows(&db).is_empty(), "None removes the record");
        assert_eq!(source_of_truth(&db, 7).expect("read"), None);
    }
}
