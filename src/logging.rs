//! Logging setup (`tracing`), written to stderr.
//!
//! Verbosity comes from `-v` flags, or from the `GG_LOG` environment variable,
//! which takes a full `tracing` filter (e.g. `GG_LOG=gg=trace,reqwest=debug`).
//! Secrets (tokens) must never be logged.

use std::io::{self, IsTerminal};

use tracing_subscriber::{EnvFilter, fmt};

/// Environment variable overriding the log filter.
pub const LOG_ENV_VAR: &str = "GG_LOG";

/// Install the global subscriber. `verbosity` is the number of `-v` flags.
pub fn init(verbosity: u8) {
    let filter = match std::env::var(LOG_ENV_VAR) {
        Ok(directives) => EnvFilter::try_new(&directives).unwrap_or_else(|err| {
            eprintln!("gg: ignoring invalid {LOG_ENV_VAR}={directives:?}: {err}");
            EnvFilter::new(default_directives(verbosity))
        }),
        Err(_) => EnvFilter::new(default_directives(verbosity)),
    };
    let builder = fmt()
        .with_env_filter(filter)
        .with_writer(io::stderr)
        .with_ansi(io::stderr().is_terminal())
        .with_target(verbosity >= 2);
    // Timings only matter when debugging.
    if verbosity >= 2 {
        builder.with_timer(fmt::time::uptime()).init();
    } else {
        builder.without_time().init();
    }
}

/// Filter for `-v` count: warnings by default, more `gg` details with each `-v`.
/// Dependencies stay at `warn` (`info` at `-vvv`).
fn default_directives(verbosity: u8) -> &'static str {
    match verbosity {
        0 => "warn",
        1 => "warn,gg=info",
        2 => "warn,gg=debug",
        _ => "info,gg=trace",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_directives_are_valid() {
        for verbosity in 0..5 {
            EnvFilter::try_new(default_directives(verbosity)).unwrap();
        }
    }
}
