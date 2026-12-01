/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::collections::HashSet;
use std::sync::Arc;

use anyhow::Result;
use anyhow::ensure;
use clap::ArgGroup;
use clap::Parser;
use environment::MononokeEnvironment;
use mononoke_configs::RepoScope;
use regex::Regex;

use crate::AppExtension;

/// The repos a job loads by itself. Without these flags it loads every repo of
/// its tier or deployment view.
#[derive(Parser, Debug)]
#[clap(group(
    ArgGroup::new("repo_filter")
        .args(["filter_repos", "filter_repo_name"])
        .multiple(false)
))]
pub struct RepoFilterArgs {
    /// Load the repos whose names match this regex
    #[clap(long, value_parser = Regex::new)]
    pub filter_repos: Option<Regex>,

    /// Load the repo with this name; repeat it, or separate names with commas,
    /// for several
    #[clap(long, value_name = "NAME", value_delimiter = ',')]
    pub filter_repo_name: Vec<String>,
}

pub struct RepoFilterAppExtension;

impl AppExtension for RepoFilterAppExtension {
    type Args = RepoFilterArgs;

    fn environment_hook(&self, args: &Self::Args, env: &mut MononokeEnvironment) -> Result<()> {
        if let Some(scope) = args.scope()? {
            env.filter_repos = Some(scope);
        }
        Ok(())
    }
}

impl RepoFilterArgs {
    fn scope(&self) -> Result<Option<RepoScope>> {
        if let Some(filter_repos) = self.filter_repos.clone() {
            return Ok(Some(RepoScope::Matching(filter_repos)));
        }
        if self.filter_repo_name.is_empty() {
            return Ok(None);
        }
        // Empty names come from stray commas.
        let names: HashSet<String> = self
            .filter_repo_name
            .iter()
            .filter(|name| !name.is_empty())
            .cloned()
            .collect();
        ensure!(!names.is_empty(), "--filter-repo-name names no repo");
        Ok(Some(RepoScope::Named(Arc::new(names))))
    }
}

#[cfg(test)]
mod tests {
    use mononoke_macros::mononoke;

    use super::*;

    fn named(args: &[&str]) -> Result<Option<HashSet<String>>> {
        let args =
            RepoFilterArgs::try_parse_from(std::iter::once("job").chain(args.iter().copied()))?;
        Ok(args.scope()?.map(|scope| match scope {
            RepoScope::Named(names) => (*names).clone(),
            RepoScope::Matching(_) => panic!("--filter-repo-name must give a named scope"),
        }))
    }

    #[mononoke::test]
    fn test_filter_repo_name_ignores_empty_names() -> Result<()> {
        assert_eq!(
            named(&["--filter-repo-name", "a,,b,", "--filter-repo-name", "c"])?,
            Some(HashSet::from([
                "a".to_owned(),
                "b".to_owned(),
                "c".to_owned()
            ])),
        );
        assert_eq!(named(&[])?, None, "no flag loads every repo");
        assert!(
            named(&["--filter-repo-name", ","]).is_err(),
            "a list of only empty names is refused"
        );
        Ok(())
    }
}
