mod cli;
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
            eprintln!("gg: `{}` is not implemented yet", command.name());
            ExitCode::FAILURE
        }
    }
}
