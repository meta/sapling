/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Monolode: local Mononoke deployments.
//!
//! A local deployment is one directory holding a complete Mononoke
//! deployment: production-format config (a Deployment plus RepoSpecs and
//! presets) in a local `--config` tree, binaries recorded in
//! `binaries.txt`, TLS material, data, pidfiles and logs. There is no
//! resident supervisor: state comes from the local deployment, and
//! `start` blocks until each service actually answers.
//!
//! The binary is a thin dispatcher: argument parsing and dispatch live
//! here, each subcommand in `commands/`, and the shared domain logic in
//! `deployment`, `config`, `services`, `clients` and `buck` — the layout the
//! SCSC client uses, minus its async Thrift machinery.

mod clients;
mod commands;
mod config;
mod deployment;
mod facebook;
mod git_db;
mod json_path;
mod reload;
mod services;
#[cfg(test)]
mod test_util;

use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::Result;
use clap::Parser;
use clap::Subcommand;

use crate::deployment::find_deployment;

#[derive(Parser)]
#[command(name = "monolode", about = "Local Mononoke deployments")]
struct Cli {
    /// Local deployment directory (default: $MONOLODE_DIR, else search upwards for monolode.json)
    #[arg(long, global = true)]
    deployment_dir: Option<PathBuf>,
    /// Machine-readable output where supported
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Create a new local deployment
    Init(commands::init::Args),
    /// Inspect or rebuild the local deployment's binaries
    Binaries {
        #[command(subcommand)]
        command: commands::binaries::Commands,
    },
    /// Create a repo in the local deployment
    CreateRepo(commands::create_repo::Args),
    /// Inspect and modify the manifest and RepoSpecs
    Config {
        #[command(subcommand)]
        command: commands::config::Commands,
    },
    /// Inspect and modify the local JustKnobs file
    Knobs {
        #[command(subcommand)]
        command: commands::knobs::Commands,
    },
    /// Inspect and modify the local ACL file
    Acls {
        #[command(subcommand)]
        command: commands::acls::Commands,
    },
    /// Start services (slapi, scs and git by default); waits until each is up
    Start(commands::start::StartArgs),
    /// Stop services (every running service by default)
    Stop(commands::start::ServicesArgs),
    /// Restart services (every running service by default, else slapi, scs and git; reuses the previous ports where possible)
    Restart(commands::start::ServicesArgs),
    /// Show service status
    Status,
    /// Stop every service, unmount production packages and delete the local deployment
    Destroy(commands::destroy::Args),
    /// Print a service's log (last 100 lines, or follow with -f)
    Logs(commands::logs::Args),
    /// Print shell exports for clients (ports, scsc variables)
    Env,
    /// Write the Sapling config for a repo and print its path
    Saplingrc(commands::client::SaplingrcArgs),
    /// Clone a repo from the local deployment (with Sapling, or git for a git repo)
    Clone(commands::client::CloneArgs),
    /// Run mononoke_admin with the local deployment's config flags
    Admin(commands::passthrough::Args),
    /// Run testtool with the local deployment's config flags
    Testtool(commands::passthrough::Args),
    /// Run scsc against the local deployment's SCS server
    Scsc(commands::passthrough::Args),
    /// Run gitimport with the local deployment's config flags
    Gitimport(commands::passthrough::Args),
    /// Run gitexport with the local deployment's config flags
    Gitexport(commands::passthrough::Args),
    /// Run the git bundle generator with the local deployment's config flags (Meta builds)
    GitBundleGenerator(commands::passthrough::Args),
    /// Print the port a service is bound to
    Port(commands::port::Args),
    /// Show or set which system takes pushes for a git repo
    SourceOfTruth(commands::source_of_truth::Args),
    /// Observe server state (waits, debug interfaces)
    Debug {
        #[command(subcommand)]
        command: DebugCommand,
    },
}

#[derive(clap::Subcommand)]
enum DebugCommand {
    /// SCS debug interfaces
    Scs(commands::debug::ScsArgs),
    /// Wait until running services have applied changes to their config,
    /// ACLs or knobs (every reload when no NAME is given)
    Reload(commands::debug::ReloadArgs),
}

fn main() -> Result<ExitCode> {
    let cli = Cli::parse();
    let done = match cli.command {
        Commands::Init(args) => commands::init::run(args),
        Commands::Binaries { command } => {
            commands::binaries::run(&mut find_deployment(cli.deployment_dir)?, command, cli.json)
        }
        Commands::CreateRepo(args) => {
            commands::create_repo::run(&find_deployment(cli.deployment_dir)?, &args)
        }
        Commands::Config { command } => {
            commands::config::run(&find_deployment(cli.deployment_dir)?, command, cli.json)
        }
        Commands::Knobs { command } => {
            commands::knobs::run(&find_deployment(cli.deployment_dir)?, command)
        }
        Commands::Acls { command } => {
            commands::acls::run(&find_deployment(cli.deployment_dir)?, command)
        }
        Commands::Start(args) => {
            commands::start::start(&mut find_deployment(cli.deployment_dir)?, args)
        }
        Commands::Stop(args) => commands::start::stop(&find_deployment(cli.deployment_dir)?, args),
        Commands::Restart(args) => {
            commands::start::restart(&mut find_deployment(cli.deployment_dir)?, args)
        }
        Commands::Status => commands::status::run(&find_deployment(cli.deployment_dir)?, cli.json),
        Commands::Destroy(args) => {
            commands::destroy::run(&find_deployment(cli.deployment_dir)?, args)
        }
        Commands::Logs(args) => commands::logs::run(&find_deployment(cli.deployment_dir)?, args),
        Commands::Env => commands::env::run(&find_deployment(cli.deployment_dir)?, cli.json),
        Commands::Saplingrc(args) => {
            commands::client::saplingrc(&find_deployment(cli.deployment_dir)?, args)
        }
        // These run a client or tool and exit as it did.
        Commands::Clone(args) => {
            return commands::client::clone(&find_deployment(cli.deployment_dir)?, args);
        }
        Commands::Admin(args) => {
            return commands::passthrough::admin(&find_deployment(cli.deployment_dir)?, args);
        }
        Commands::Testtool(args) => {
            return commands::passthrough::testtool(&find_deployment(cli.deployment_dir)?, args);
        }
        Commands::Scsc(args) => {
            return commands::passthrough::scsc(&find_deployment(cli.deployment_dir)?, args);
        }
        Commands::Gitimport(args) => {
            return commands::passthrough::gitimport(&find_deployment(cli.deployment_dir)?, args);
        }
        Commands::Gitexport(args) => {
            return commands::passthrough::gitexport(&find_deployment(cli.deployment_dir)?, args);
        }
        Commands::GitBundleGenerator(args) => {
            return commands::passthrough::git_bundle_generator(
                &find_deployment(cli.deployment_dir)?,
                args,
            );
        }
        Commands::Port(args) => commands::port::run(&find_deployment(cli.deployment_dir)?, args),
        Commands::SourceOfTruth(args) => {
            commands::source_of_truth::run(&find_deployment(cli.deployment_dir)?, args)
        }
        Commands::Debug { command } => match command {
            DebugCommand::Scs(args) => {
                commands::debug::scs(&find_deployment(cli.deployment_dir)?, args)
            }
            DebugCommand::Reload(args) => {
                commands::debug::reload(&find_deployment(cli.deployment_dir)?, args, cli.json)
            }
        },
    };
    done.map(|()| ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(argv: &[&str]) -> Cli {
        Cli::try_parse_from(argv).expect("parses")
    }

    #[test]
    fn arguments_after_dashes_reach_the_tool_untouched() {
        let Commands::Scsc(args) = parse(&["monolode", "scsc", "--", "--json", "lookup"]).command
        else {
            panic!("expected scsc");
        };
        assert_eq!(
            args.args,
            ["--json", "lookup"],
            "the tool's --json is the tool's"
        );

        let cli = parse(&["monolode", "--json", "admin", "--", "--deployment-dir", "x"]);
        assert!(cli.json, "options before the subcommand are Monolode's");
        let Commands::Admin(args) = cli.command else {
            panic!("expected admin");
        };
        assert_eq!(args.args, ["--deployment-dir", "x"]);
    }

    #[test]
    fn tool_arguments_need_no_dashes_after_the_first() {
        let Commands::Admin(args) = parse(&["monolode", "admin", "blobstore", "--json"]).command
        else {
            panic!("expected admin");
        };
        assert_eq!(args.args, ["blobstore", "--json"]);
    }

    #[test]
    fn clone_passes_client_arguments_after_dashes() {
        let Commands::Clone(args) =
            parse(&["monolode", "clone", "repo", "dir", "--", "--mirror", "-q"]).command
        else {
            panic!("expected clone");
        };
        assert_eq!(args.client_args, ["--mirror", "-q"]);
    }
}
