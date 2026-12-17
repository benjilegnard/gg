mod auth;
mod cache;
mod cli;
mod config;
// Some endpoints and fields are used by later roadmap items (checkout, sync).
#[allow(dead_code, unused_imports)]
mod gitlab;
mod logging;
mod tui;
// Entry paths / projects and subgroups are used by `gg checkout` and the TUI tree.
#[allow(dead_code)]
mod workspace;

use std::{
    io::{self, BufRead, IsTerminal},
    process::ExitCode,
};

use anyhow::{Context, bail};
use clap::Parser;

use cli::{AuthCommand, Cli, Command};
use config::LoadedConfig;
use workspace::{EntryState, TreeOrigin};

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli).await {
        Ok(code) => code,
        Err(err) => {
            // `{:#}` prints the whole cause chain: `a: b: c`.
            eprintln!("gg: {err:#}");
            ExitCode::FAILURE
        }
    }
}

async fn run(cli: Cli) -> anyhow::Result<ExitCode> {
    let command = match cli.command {
        None | Some(Command::Ui) => {
            // No logging in the TUI: stderr output would break the screen.
            tui::run().context("TUI failed")?;
            return Ok(ExitCode::SUCCESS);
        }
        Some(command) => command,
    };
    logging::init(cli.global.verbose);

    let loaded = config::load(cli.global.config.as_deref())?;
    match command {
        Command::Auth { action } => auth_command(&action, &loaded).await,
        Command::Status => status_command(&loaded, cli.global.refresh).await,
        command => bail!("`{}` is not implemented yet", command.name()),
    }
}

/// Minimal status: GitLab projects mapped to local repositories.
/// Git state columns come with milestone 2.
async fn status_command(loaded: &LoadedConfig, refresh: bool) -> anyhow::Result<ExitCode> {
    let gitlab_config = &loaded.config.gitlab;
    let root = loaded.workspace_root()?;
    let token = auth::resolve(&gitlab_config.host)?;
    let client = gitlab::Client::new(&gitlab_config.host, token)?;
    let options = gitlab::ProjectListOptions::default();
    let cache_options = cache_options(loaded, options, refresh);
    let ws =
        workspace::Workspace::load(&client, &gitlab_config.group, root, options, &cache_options)
            .await?;

    let (mut cloned, mut not_cloned, mut local_only) = (0, 0, 0);
    for entry in &ws.entries {
        let (symbol, note) = match entry.state {
            EntryState::Cloned(_) => {
                cloned += 1;
                ("●", "")
            }
            EntryState::NotCloned(_) => {
                not_cloned += 1;
                ("○", "  (not cloned)")
            }
            EntryState::LocalOnly => {
                local_only += 1;
                ("?", "  (not on GitLab)")
            }
        };
        println!("{symbol} {}{note}", entry.relative_path);
    }
    for (path, err) in &ws.skipped {
        tracing::warn!("skipped {}: {err}", path.display());
    }
    println!(
        "\n{} › {}: {cloned} cloned, {not_cloned} not cloned, {local_only} not on GitLab",
        root.join(workspace::group_folder(&ws.group.full_path))
            .display(),
        ws.group.full_path,
    );
    if let TreeOrigin::Cached { age } = ws.origin {
        println!(
            "(GitLab data cached {}, --refresh to update)",
            cache::format_age(age)
        );
    }
    Ok(ExitCode::SUCCESS)
}

/// Cache settings for the group tree of the loaded config.
fn cache_options(
    loaded: &LoadedConfig,
    options: gitlab::ProjectListOptions,
    refresh: bool,
) -> workspace::CacheOptions {
    let gitlab = &loaded.config.gitlab;
    workspace::CacheOptions {
        cache: cache::TreeCache::new(&gitlab.host, &gitlab.group, options.include_archived),
        max_age: loaded.config.cache.max_age,
        refresh,
    }
}

async fn auth_command(action: &AuthCommand, loaded: &LoadedConfig) -> anyhow::Result<ExitCode> {
    let host = &loaded.config.gitlab.host;
    match action {
        AuthCommand::Login => {
            let token = read_token(host).context("cannot read the token")?;
            auth::store(host, &token)?;
            println!("Token for {host} stored in the system keyring.");
            if std::env::var_os(auth::TOKEN_ENV_VAR).is_some() {
                tracing::warn!(
                    "{} is set and takes precedence over the keyring",
                    auth::TOKEN_ENV_VAR
                );
            }
        }
        AuthCommand::Logout => {
            if auth::delete(host)? {
                println!("Token for {host} removed from the system keyring.");
            } else {
                println!("No token for {host} in the system keyring.");
            }
        }
        AuthCommand::Status => {
            let token = auth::resolve(host)?;
            let source = token.source;
            let user = gitlab::Client::new(host, token)?.current_user().await?;
            println!(
                "Logged in to {host} as @{} ({}), token from the {source}.",
                user.username, user.name
            );
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// Prompt for the token without echo, or read the first line of stdin when it is piped.
fn read_token(host: &str) -> io::Result<String> {
    if io::stdin().is_terminal() {
        rpassword::prompt_password(format!("GitLab token for {host}: "))
    } else {
        let mut line = String::new();
        io::stdin().lock().read_line(&mut line)?;
        Ok(line)
    }
}
