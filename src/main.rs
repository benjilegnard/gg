mod auth;
mod cache;
mod cli;
mod commands;
mod config;
mod engine;
mod filter;
mod git;
// Some endpoints and fields are used by later roadmap items (sync, MRs).
#[allow(dead_code, unused_imports)]
mod gitlab;
mod local;
mod logging;
mod runlog;
mod tui;
mod workspace;

use std::process::ExitCode;

use anyhow::{Context, bail};
use clap::Parser;

use cli::{Cli, Command};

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
    let filter = filter::Filter::with_sets(&cli.filters, &loaded.config.sets)?;
    let refresh = cli.global.refresh;
    let run_args = commands::RunArgs {
        refresh,
        jobs: cli.global.jobs,
        fail_fast: cli.global.fail_fast,
        filter: &filter,
        output: cli.global.output,
    };
    match command {
        Command::Auth { action } => commands::auth::run(&action, &loaded, cli.global.output).await,
        Command::Status => {
            commands::status::run(&loaded, refresh, &filter, cli.global.output).await
        }
        Command::Checkout {
            depth,
            filter,
            no_filter,
        } => {
            let checkout = commands::checkout::CheckoutArgs {
                depth,
                filter,
                no_filter,
            };
            commands::checkout::run(&loaded, run_args, checkout).await
        }
        Command::Pull => commands::pull::run(&loaded, run_args).await,
        Command::Run { command, quiet } => {
            commands::run::run(
                &loaded,
                run_args,
                commands::run::RunCommandArgs { command, quiet },
            )
            .await
        }
        command => bail!("`{}` is not implemented yet", command.name()),
    }
}
