mod cli;
mod config;
mod tui;

use std::process::ExitCode;

use clap::Parser;

use cli::{Cli, Command};

fn main() -> ExitCode {
    let cli = Cli::parse();

    match cli.command {
        None | Some(Command::Ui) => match tui::run() {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("gg: {err}");
                ExitCode::FAILURE
            }
        },
        Some(command) => {
            let loaded = match config::load(cli.global.config.as_deref()) {
                Ok(loaded) => loaded,
                Err(err) => {
                    eprintln!("gg: {err}");
                    return ExitCode::FAILURE;
                }
            };
            let gitlab = &loaded.config.gitlab;
            eprintln!(
                "gg: `{}` is not implemented yet (config {}: {}/{})",
                command.name(),
                loaded.path.display(),
                gitlab.host,
                gitlab.group,
            );
            ExitCode::FAILURE
        }
    }
}
