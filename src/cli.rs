//! Command line definition.

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};

/// Manage a local folder tree of checked-out GitLab groups.
#[derive(Debug, Parser)]
#[command(name = "gg", version, about, long_about = None)]
pub struct Cli {
    #[command(flatten)]
    pub global: GlobalArgs,

    #[command(flatten)]
    pub filters: Filters,

    /// Subcommand to run. Launches the TUI when omitted.
    #[command(subcommand)]
    pub command: Option<Command>,
}

/// Flags shared by every subcommand.
#[derive(Debug, Args)]
pub struct GlobalArgs {
    /// Config file (default: gg.toml or .gg.toml searched upward from cwd, then ~/.config/gg/config.toml)
    #[arg(long, global = true, value_name = "PATH")]
    pub config: Option<PathBuf>,

    /// Maximum number of repositories processed in parallel (default: from config)
    #[arg(short, long, global = true, value_name = "N", value_parser = clap::value_parser!(u16).range(1..))]
    pub jobs: Option<u16>,

    /// Stop starting new repositories after the first failure
    #[arg(long, global = true)]
    pub fail_fast: bool,

    /// Fetch the GitLab group tree again instead of using the local cache
    #[arg(long, global = true)]
    pub refresh: bool,

    /// More logs on stderr (-v info, -vv debug, -vvv trace). GG_LOG overrides it.
    #[arg(short, long, global = true, action = clap::ArgAction::Count)]
    pub verbose: u8,

    /// Output format
    #[arg(short, long, global = true, value_enum, default_value_t = OutputFormat::Text)]
    pub output: OutputFormat,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum OutputFormat {
    /// Human readable output
    Text,
    /// Machine readable JSON
    Json,
}

/// Repository selection, shared by every subcommand.
#[derive(Debug, Default, Args)]
#[command(next_help_heading = "Filters")]
pub struct Filters {
    /// Path glob under the root group, repeatable (e.g. "backend", "backend/api-*", "web-*"): a group selects its subtree, no "/" matches at any depth
    #[arg(long = "filter", global = true, value_name = "GLOB")]
    pub path_globs: Vec<String>,

    /// Project name or path regex (e.g. "^api-")
    #[arg(long, global = true, value_name = "REGEX")]
    pub name: Option<String>,

    /// GitLab topic, repeatable (any of them)
    #[arg(long = "topic", global = true, value_name = "TOPIC")]
    pub topics: Vec<String>,

    /// Only repositories with local changes
    #[arg(long, global = true)]
    pub dirty: bool,

    /// Only repositories behind their upstream
    #[arg(long, global = true)]
    pub behind: bool,

    /// Only projects not cloned locally
    #[arg(long, global = true)]
    pub not_cloned: bool,

    /// Only repositories on the given branch
    #[arg(long, global = true, value_name = "BRANCH")]
    pub on_branch: Option<String>,

    /// Only repositories tracking this file, repeatable (path from the repo root, a folder, or a glob like "**/*.csproj")
    #[arg(long = "has-file", global = true, value_name = "PATH")]
    pub has_files: Vec<String>,

    /// Only repositories whose tracked files match this extended regex (git grep -E), repeatable
    #[arg(long = "contains", global = true, value_name = "PATTERN")]
    pub contains: Vec<String>,

    /// Named filter set from the config ([sets.<name>]), repeatable: combined with the other filters, all must match
    #[arg(long = "set", global = true, value_name = "NAME")]
    pub sets: Vec<String>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Launch the TUI (default)
    Ui,
    /// Initial recursive clone of the root group
    Checkout {
        /// Shallow clones: only the last N commits of the default branch (0: full history)
        #[arg(long, value_name = "N")]
        depth: Option<u32>,
        /// Partial clones, e.g. blob:none (file contents downloaded on demand)
        #[arg(
            long = "clone-filter",
            value_name = "SPEC",
            value_parser = parse_filter,
            conflicts_with = "no_filter"
        )]
        filter: Option<String>,
        /// Full clones even if `[clone] filter` is set
        #[arg(long = "no-clone-filter")]
        no_filter: bool,
    },
    /// Synchronize the folder hierarchy with GitLab groups
    Sync,
    /// Fetch and fast-forward the main branch (skips dirty / diverged repos)
    Pull,
    /// Compact table: branch, ahead/behind, dirty, last commit
    Status,
    /// Run a command in every repository
    Run {
        /// Shell command to run in each repository (sh -c), with GG_REPO_PATH, GG_REPO_DIR, GG_PROJECT_* variables
        #[arg(short, long)]
        command: String,
        /// Only print the output of the repositories where the command failed
        #[arg(short, long)]
        quiet: bool,
    },
    /// Branch, change, commit, push and open MRs across many repositories
    Change,
    /// Track merge requests of a change campaign
    Mr,
    /// Search across all repositories
    Grep {
        /// Pattern to search for
        pattern: String,
    },
    /// Collect one value per repository into a table
    Report {
        /// Shell command whose output is the value
        #[arg(short, long)]
        command: String,
    },
    /// Fuzzy-jump to a repository
    Cd {
        /// Repository name (fuzzy)
        name: String,
    },
    /// Open a repository in GitLab
    Open {
        /// Repository name (fuzzy)
        name: String,
    },
    /// Manage the GitLab token stored in the system keyring
    Auth {
        #[command(subcommand)]
        action: AuthCommand,
    },
}

#[derive(Debug, Subcommand)]
pub enum AuthCommand {
    /// Store a token in the system keyring (prompted, or read from stdin when piped)
    Login,
    /// Remove the token from the system keyring
    Logout,
    /// Show where the token is read from
    Status,
}

fn parse_filter(spec: &str) -> Result<String, String> {
    crate::git::validate_filter(spec).map(|()| spec.to_string())
}

impl Command {
    pub fn name(&self) -> &'static str {
        match self {
            Command::Ui => "ui",
            Command::Checkout { .. } => "checkout",
            Command::Sync => "sync",
            Command::Pull => "pull",
            Command::Status => "status",
            Command::Run { .. } => "run",
            Command::Change => "change",
            Command::Mr => "mr",
            Command::Grep { .. } => "grep",
            Command::Report { .. } => "report",
            Command::Cd { .. } => "cd",
            Command::Open { .. } => "open",
            Command::Auth { .. } => "auth",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    fn parse(args: &[&str]) -> Cli {
        Cli::try_parse_from(std::iter::once("gg").chain(args.iter().copied())).unwrap()
    }

    #[test]
    fn verify_cli() {
        Cli::command().debug_assert();
    }

    #[test]
    fn no_subcommand_means_tui() {
        let cli = parse(&[]);
        assert!(cli.command.is_none());
        assert_eq!(cli.global.output, OutputFormat::Text);
        assert_eq!(cli.global.jobs, None);
        assert_eq!(cli.global.config, None);
        assert_eq!(cli.global.verbose, 0);
        assert!(!cli.global.refresh);
        assert!(!cli.global.fail_fast);
    }

    #[test]
    fn global_flags_after_subcommand() {
        let cli = parse(&["status", "--jobs", "8", "--output", "json", "--dirty"]);
        assert!(matches!(cli.command, Some(Command::Status)));
        assert_eq!(cli.global.jobs, Some(8));
        assert_eq!(cli.global.output, OutputFormat::Json);
        assert!(cli.filters.dirty);
    }

    #[test]
    fn global_flags_before_subcommand() {
        let cli = parse(&["-j", "4", "--filter", "backend/**", "pull"]);
        assert!(matches!(cli.command, Some(Command::Pull)));
        assert_eq!(cli.global.jobs, Some(4));
        assert_eq!(cli.filters.path_globs, vec!["backend/**"]);
    }

    #[test]
    fn verbose_is_counted() {
        assert_eq!(parse(&["-vv", "status"]).global.verbose, 2);
        assert_eq!(parse(&["status", "-v", "-v", "-v"]).global.verbose, 3);
    }

    #[test]
    fn repeatable_filters() {
        let cli = parse(&["status", "--topic", "deps", "--topic", "node"]);
        assert_eq!(cli.filters.topics, vec!["deps", "node"]);
    }

    #[test]
    fn run_requires_command() {
        assert!(Cli::try_parse_from(["gg", "run"]).is_err());
        let cli = parse(&["run", "--command", "ls"]);
        assert!(
            matches!(cli.command, Some(Command::Run { command, quiet: false }) if command == "ls")
        );
    }

    #[test]
    fn auth_subcommands() {
        let cli = parse(&["auth", "login"]);
        assert!(matches!(
            cli.command,
            Some(Command::Auth {
                action: AuthCommand::Login
            })
        ));
        assert!(Cli::try_parse_from(["gg", "auth"]).is_err());
    }

    #[test]
    fn checkout_clone_options() {
        let cli = parse(&["checkout", "--depth", "1", "--clone-filter", "blob:none"]);
        assert!(matches!(
            cli.command,
            Some(Command::Checkout { depth: Some(1), filter: Some(ref f), no_filter: false }) if f == "blob:none"
        ));
        assert!(Cli::try_parse_from(["gg", "checkout", "--clone-filter", "nope"]).is_err());
        assert!(
            Cli::try_parse_from([
                "gg",
                "checkout",
                "--clone-filter",
                "blob:none",
                "--no-clone-filter"
            ])
            .is_err()
        );
    }

    #[test]
    fn jobs_must_be_positive() {
        assert!(Cli::try_parse_from(["gg", "--jobs", "0"]).is_err());
    }
}
