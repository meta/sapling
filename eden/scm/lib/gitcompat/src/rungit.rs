/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::io;
use std::ops::Deref;
use std::ops::DerefMut;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::ExitStatus;
use std::process::Output;
use std::sync::RwLock;

use configmodel::Config;
use configmodel::ConfigExt;
use identity::dotgit::follow_dotgit_path;
use identity::dotgit::resolve_git_common_dir;
use spawn_ext::CommandExt;

use crate::refs::ReftableRefCache;

/// Run `git` outside a repo.
#[derive(Default, Clone)]
pub struct GlobalGit {
    config: RunGitConfig,

    /// Extra Git configs, "foo.bar=baz".
    pub extra_git_configs: Vec<String>,
}

/// Run `git` in a "bare" git repo, without a working copy.
pub struct BareGit {
    /// Git's `GIT_DIR`. This is usually `root/.git`. For a linked worktree,
    /// this is the worktree's private Git directory named by its `.git`
    /// gitfile, such as `<GIT_COMMON_DIR>/worktrees/<name>`. A submodule also
    /// uses a `.git` gitfile, typically pointing to `<superproject
    /// GIT_DIR>/modules/<path>`.
    pub(crate) git_dir: PathBuf,
    /// Git's `GIT_COMMON_DIR`, containing repository-wide state shared by all
    /// worktrees. This is the same as `git_dir` unless this is a linked
    /// worktree. Resolved once at construction time, so constructing before the
    /// worktree exists on disk (ex. before `git worktree add`) will not pick it
    /// up.
    pub(crate) common_dir: PathBuf,
    pub(crate) parent: GlobalGit,
    pub(crate) reftable_ref_cache: RwLock<Option<ReftableRefCache>>,
}

/// Run `git` in a "regular" repo with a working copy.
pub struct RepoGit {
    /// cwd used when running commands.
    /// This is the working copy root.
    root: PathBuf,
    pub(crate) parent: BareGit,
    /// TODO: remove after fast path rollout
    pub index_fast_path: bool,
}

/// Config related to run git.
#[derive(Clone)]
struct RunGitConfig {
    /// Path to the "git" command.
    pub git_binary: String,

    /// Whether to use --verbose.
    pub verbose: bool,

    /// Whether to use --quiet.
    pub quiet: bool,
}

impl Default for RunGitConfig {
    fn default() -> Self {
        if let Ok(config) = DEFAULT_CONFIG.read() {
            if let Some(config) = config.as_ref() {
                return config.clone();
            }
        }
        Self {
            git_binary: GIT.to_owned(),
            verbose: false,
            quiet: false,
        }
    }
}

impl RunGitConfig {
    fn from_config(config: &dyn Config) -> Self {
        let (git_binary, verbose, quiet) = (
            config
                .get_or("ui", "git", || GIT.to_owned())
                .unwrap_or_else(|_| GIT.to_owned()),
            config.get_or_default("ui", "verbose").unwrap_or_default(),
            config.get_or_default("ui", "quiet").unwrap_or_default(),
        );
        Self {
            git_binary,
            verbose,
            quiet,
        }
    }
}

static DEFAULT_CONFIG: RwLock<Option<RunGitConfig>> = RwLock::new(None);

impl GlobalGit {
    /// Construct from config.
    pub fn from_config(config: &dyn Config) -> Self {
        let config = RunGitConfig::from_config(config);
        Self {
            config,
            ..Default::default()
        }
    }

    /// Associate with a bare repo.
    pub fn with_bare(self, git_dir: PathBuf) -> BareGit {
        BareGit::new(git_dir, self)
    }

    /// Set default config. Affects constructors without `config` like `GlobalGit::default`.
    pub fn set_default_config(config: &dyn Config) {
        *DEFAULT_CONFIG.write().unwrap() = Some(RunGitConfig::from_config(config));
    }
}

impl BareGit {
    fn new(git_dir: PathBuf, parent: GlobalGit) -> Self {
        let git_dir = follow_dotgit_path(git_dir);
        let common_dir = match resolve_git_common_dir(&git_dir) {
            Ok(path) => path,
            Err(err) => {
                tracing::warn!(
                    path = %git_dir.join("commondir").display(),
                    error = %err,
                    "failed to read Git commondir; falling back to git dir"
                );
                git_dir.clone()
            }
        };
        Self {
            git_dir,
            common_dir,
            parent,
            reftable_ref_cache: RwLock::new(None),
        }
    }

    /// Construct from git_dir (".git" path) and config.
    pub fn from_git_dir_and_config(git_dir: PathBuf, config: &dyn Config) -> Self {
        Self::new(git_dir, GlobalGit::from_config(config))
    }

    /// Construct from git_dir (".git" path) and default config.
    pub fn from_git_dir(git_dir: PathBuf) -> Self {
        Self::new(git_dir, GlobalGit::default())
    }

    /// Associate with a working copy.
    pub fn with_working_copy(self, root: PathBuf) -> RepoGit {
        RepoGit {
            root,
            parent: self,
            index_fast_path: false,
        }
    }

    /// Git's `GIT_DIR`, usually ".git" or "<name>.git".
    pub fn git_dir(&self) -> &Path {
        &self.git_dir
    }

    /// Git's `GIT_COMMON_DIR`, containing repository-wide state shared by all worktrees.
    pub fn common_dir(&self) -> &Path {
        &self.common_dir
    }
}

impl RepoGit {
    /// Construct from root (parent of ".git") and config.
    pub fn from_root_and_config(root: PathBuf, config: &dyn Config) -> Self {
        let git_dir = root.join(".git");
        Self::from_root_git_dir_and_config(root, git_dir, config)
    }

    /// Construct from root, explicit git dir, and config.
    pub fn from_root_git_dir_and_config(
        root: PathBuf,
        git_dir: PathBuf,
        config: &dyn Config,
    ) -> Self {
        Self {
            root,
            parent: BareGit::from_git_dir_and_config(git_dir, config),
            index_fast_path: config
                .get_or("experimental", "git-index-fast-path", || true)
                .unwrap_or_default(),
        }
    }

    /// Construct from root (parent of ".git") and default config.
    pub fn from_root(root: PathBuf) -> Self {
        let git_dir = root.join(".git");
        Self {
            root,
            parent: BareGit::from_git_dir(git_dir),
            index_fast_path: false,
        }
    }

    /// The working copy root, without ".git".
    pub fn root(&self) -> &Path {
        &self.root
    }
}

impl Deref for BareGit {
    type Target = GlobalGit;

    fn deref(&self) -> &Self::Target {
        &self.parent
    }
}

impl Deref for RepoGit {
    type Target = BareGit;

    fn deref(&self) -> &Self::Target {
        &self.parent
    }
}

impl DerefMut for BareGit {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.parent
    }
}

impl DerefMut for RepoGit {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.parent
    }
}

pub trait GitCmd {
    /// Prepare the `Command` for `git`.
    ///
    /// `cmd_name` is the "main" git command, like "fetch", "bundle crate".
    /// `args` contains the git command arguments.
    /// `opts` provides extra configs, like what is the `git`, verbose, and quiet.
    fn git_cmd(&self, cmd_name: &str, args: &[impl ToString]) -> Command;

    /// Call `git`. Check exit code. Capture output.
    fn call(&self, cmd_name: &str, args: &[impl ToString]) -> io::Result<Output> {
        let mut cmd = self.git_cmd(cmd_name, args);
        cmd.checked_output()
    }

    /// Run `git`. Check exit code.
    fn run(&self, cmd_name: &str, args: &[impl ToString]) -> io::Result<ExitStatus> {
        let mut cmd = self.git_cmd(cmd_name, args);
        cmd.checked_run()
    }
}

impl GitCmd for GlobalGit {
    fn git_cmd(&self, cmd_name: &str, args: &[impl ToString]) -> Command {
        let args = args.iter().map(ToString::to_string).collect();
        git_cmd_impl(cmd_name, args, self, None, None)
    }
}

impl GitCmd for BareGit {
    fn git_cmd(&self, cmd_name: &str, args: &[impl ToString]) -> Command {
        let args = args.iter().map(ToString::to_string).collect();
        git_cmd_impl(cmd_name, args, self, Some(self.git_dir()), None)
    }
}

impl GitCmd for RepoGit {
    fn git_cmd(&self, cmd_name: &str, args: &[impl ToString]) -> Command {
        let args = args.iter().map(ToString::to_string).collect();
        git_cmd_impl(
            cmd_name,
            args,
            self,
            Some(self.git_dir()),
            Some(self.root()),
        )
    }
}

const GIT: &str = "git";

/// Test if a flag is global or not. For cgit, global flags must be positioned
/// before the command name.
fn is_global_flag(arg: &str) -> bool {
    arg == "--no-optional-locks"
}

fn git_cmd_impl(
    cmd_name: &str,
    args: Vec<String>,
    opts: &GlobalGit,
    git_dir: Option<&Path>,
    root: Option<&Path>,
) -> Command {
    let cfg = &opts.config;
    let mut cmd = Command::new(&cfg.git_binary);
    cmd.envs(distributed_tracing::outgoing_env());

    // -c foo.bar=baz ...
    for c in &opts.extra_git_configs {
        cmd.arg("-c");
        cmd.arg(c);
    }

    if let Some(git_dir) = git_dir {
        // Git for Windows rejects `\\?\` paths in `--git-dir`.
        let git_dir = dunce::simplified(git_dir);
        cmd.arg(format!("--git-dir={}", git_dir.display()));
        if git_dir.file_name().unwrap_or_default() == ".git" {
            // Run `git` from the repo root. This avoids issues like `git status` being over smart
            // and uses relative paths.
            if let Some(cwd) = root.as_ref() {
                cmd.current_dir(cwd);
            }
        }
    }

    // global flags like --no-optional-locks
    let global_arg_count = args.iter().take_while(|arg| is_global_flag(arg)).count();
    cmd.args(&args[..global_arg_count]);

    // command name, space-separated name like "bundle create" is split to multiple args.
    for arg in cmd_name.split_ascii_whitespace() {
        cmd.arg(arg);
    }

    // insert --verbose and --quiet between the git command name and its arguments
    // not all commands support --verbose or --quiet
    let verbose = cfg.verbose && ["fetch", "push"].contains(&cmd_name);
    if verbose {
        cmd.arg("--verbose");
    }
    let quiet =
        cfg.quiet && ["fetch", "init", "checkout", "push", "bundle create"].contains(&cmd_name);
    if quiet {
        cmd.arg("--quiet");
    }
    cmd.args(&args[global_arg_count..]);

    tracing::debug!("git command: {:?}", &cmd.get_args().collect::<Vec<_>>());

    cmd
}
