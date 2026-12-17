//! `gg auth login | logout | status`.

use std::{
    io::{self, BufRead, IsTerminal},
    process::ExitCode,
};

use anyhow::Context;

use crate::{auth, cli::AuthCommand, config::LoadedConfig, gitlab};

pub async fn run(action: &AuthCommand, loaded: &LoadedConfig) -> anyhow::Result<ExitCode> {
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
