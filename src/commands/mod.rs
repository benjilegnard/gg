//! Subcommand implementations.

pub mod auth;
pub mod checkout;
pub mod pull;
pub mod status;

use std::process::ExitCode;

use crate::{
    auth as token, cache,
    config::LoadedConfig,
    engine::{self, Stop},
    filter::Filter,
    gitlab,
    workspace::{self, CacheOptions, Workspace},
};

/// Load the workspace of the config: GitLab tree (cache or API) mapped to the
/// local folder tree, keeping only the entries matching `filter`.
pub async fn open_workspace(
    loaded: &LoadedConfig,
    refresh: bool,
    filter: &Filter,
) -> anyhow::Result<Workspace> {
    let gitlab_config = &loaded.config.gitlab;
    let root = loaded.workspace_root()?;
    let token = token::resolve(&gitlab_config.host)?;
    let client = gitlab::Client::new(&gitlab_config.host, token)?;
    let options = gitlab::ProjectListOptions::default();
    let cache_options = CacheOptions {
        cache: cache::TreeCache::new(
            &gitlab_config.host,
            &gitlab_config.group,
            options.include_archived,
        ),
        max_age: loaded.config.cache.max_age,
        refresh,
    };
    let mut ws =
        Workspace::load(&client, &gitlab_config.group, root, options, &cache_options).await?;
    for (path, err) in &ws.skipped {
        tracing::warn!("skipped {}: {err}", path.display());
    }
    ws.filtered_out = filter.apply(
        &mut ws.entries,
        workspace::group_folder(&ws.group.full_path),
    );
    if !filter.is_empty() && ws.entries.is_empty() {
        tracing::warn!(
            "no project matches the filters ({} filtered out)",
            ws.filtered_out
        );
    }
    Ok(ws)
}

/// Note printed after the output when the GitLab tree came from the cache.
pub fn print_cache_note(ws: &Workspace) {
    if let crate::workspace::TreeOrigin::Cached { age } = ws.origin {
        println!(
            "(GitLab data cached {}, --refresh to update)",
            cache::format_age(age)
        );
    }
}

/// Global flags used by commands working on many repositories.
#[derive(Debug, Clone, Copy)]
pub struct RunArgs<'a> {
    pub refresh: bool,
    pub jobs: Option<u16>,
    pub fail_fast: bool,
    pub filter: &'a Filter,
}

impl RunArgs<'_> {
    pub fn engine_options(&self, loaded: &LoadedConfig) -> engine::Options {
        engine::Options {
            jobs: self.jobs.map_or(loaded.config.run.jobs, usize::from),
            timeout: loaded.config.run.timeout(),
            fail_fast: self.fail_fast,
        }
    }
}

/// End-of-run summary: failures repeated (they scroll away on long runs),
/// counts line with run time, why the run stopped early. Returns the exit
/// code: 130 when interrupted, 1 when something failed.
pub fn print_summary<R>(
    report: &engine::Report<R>,
    counts: &str,
    failures: &[(&str, &str)],
) -> ExitCode {
    if !failures.is_empty() {
        println!("\nFailed:");
        for (path, reason) in failures {
            println!("  ✗ {path}: {reason}");
        }
    }
    println!("\n{counts} in {}", engine::format_elapsed(report.elapsed));
    match report.stopped {
        Some(Stop::FailFast) => println!(
            "Stopped after the first failure (--fail-fast): {} not run.",
            report.not_run
        ),
        Some(Stop::Interrupted) => println!(
            "Interrupted: {} cancelled, {} not run.",
            report.interrupted, report.not_run
        ),
        None => {}
    }
    if report.stopped == Some(Stop::Interrupted) {
        ExitCode::from(130)
    } else if failures.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn report(stopped: Option<Stop>) -> engine::Report<()> {
        engine::Report {
            results: vec![],
            not_run: 2,
            interrupted: 1,
            stopped,
            elapsed: Duration::from_millis(1500),
        }
    }

    #[test]
    fn summary_exit_codes() {
        let failure = [("g/a", "fatal: boom")];
        assert_eq!(print_summary(&report(None), "ok", &[]), ExitCode::SUCCESS);
        assert_eq!(
            print_summary(&report(None), "ko", &failure),
            ExitCode::FAILURE
        );
        assert_eq!(
            print_summary(&report(Some(Stop::FailFast)), "ko", &failure),
            ExitCode::FAILURE
        );
        assert_eq!(
            print_summary(&report(Some(Stop::Interrupted)), "int", &[]),
            ExitCode::from(130)
        );
    }
}
