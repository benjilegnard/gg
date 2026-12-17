//! Subcommand implementations.

pub mod auth;
pub mod checkout;
pub mod pull;
pub mod status;

use std::{path::PathBuf, process::ExitCode, time::Duration};

use anyhow::bail;

use crate::{
    auth as token, cache,
    config::LoadedConfig,
    engine::{self, Finished, Stop},
    filter::{self, Filter},
    gitlab,
    local::{self, StateSlot},
    workspace::{self, CacheOptions, Entry, EntryState, Workspace},
};

/// Load the workspace of the config: GitLab tree (cache or API) mapped to the
/// local folder tree, keeping only the entries matching `filter`.
///
/// With git state filters, the local state of the entries is read to filter
/// them and returned (aligned with `ws.entries`), so that commands do not read
/// it again.
pub async fn open_workspace(
    loaded: &LoadedConfig,
    refresh: bool,
    filter: &Filter,
) -> anyhow::Result<(Workspace, Option<Vec<StateSlot>>)> {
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
    let states = if filter.needs_local_state() {
        let (mut states, stopped) = read_states(&ws.entries, loaded.config.run.timeout()).await;
        if stopped == Some(Stop::Interrupted) {
            bail!("interrupted while reading the repositories for the filters");
        }
        ws.filtered_out += filter.apply_states(&mut ws.entries, &mut states);
        Some(states)
    } else {
        None
    };
    let mut states = states;
    if filter.needs_content() {
        let (results, stopped) =
            check_content(&ws.entries, filter, loaded.config.run.timeout()).await;
        if stopped == Some(Stop::Interrupted) {
            bail!("interrupted while reading the repositories for the filters");
        }
        // Same error everywhere (e.g. invalid regex for git grep): stop.
        let errors: Vec<&String> = results.iter().filter_map(|r| r.as_ref().err()).collect();
        if !errors.is_empty() && errors.len() == results.len() {
            bail!("content filter failed: {}", errors[0]);
        }
        let keep: Vec<bool> = ws
            .entries
            .iter()
            .zip(&results)
            .map(|(entry, result)| match result {
                Ok(matched) => *matched,
                Err(err) => {
                    tracing::warn!("cannot search {}: {err}", entry.relative_path);
                    false
                }
            })
            .collect();
        ws.filtered_out += filter::retain_aligned(&mut ws.entries, states.as_mut(), &keep);
    }
    if !filter.is_empty() && ws.entries.is_empty() {
        tracing::warn!(
            "no project matches the filters ({} filtered out)",
            ws.filtered_out
        );
    }
    Ok((ws, states))
}

/// Content filters on every entry (all on disk at this point), in parallel,
/// aligned with `entries`. Not run (interrupted): `Ok(false)`.
async fn check_content(
    entries: &[Entry],
    filter: &Filter,
    timeout: Option<Duration>,
) -> (Vec<Result<bool, String>>, Option<Stop>) {
    let options = engine::Options {
        jobs: std::thread::available_parallelism().map_or(4, |n| n.get()),
        timeout,
        fail_fast: false,
    };
    let items: Vec<(usize, PathBuf)> = entries
        .iter()
        .enumerate()
        .map(|(index, e)| (index, e.path.clone()))
        .collect();
    let report = engine::run(
        items,
        options,
        |(_, path)| {
            let path = path.clone();
            async move { filter.matches_content(&path).await }
        },
        Result::is_err,
        |_, _, _| {},
    )
    .await;
    let mut results = vec![Ok(false); entries.len()];
    for ((index, _), finished) in report.results {
        results[index] = match finished {
            Finished::Done(result) => result,
            Finished::TimedOut(limit) => Err(format!(
                "timed out after {}",
                engine::format_duration(limit)
            )),
        };
    }
    (results, report.stopped)
}

/// Read the local git state of the entries on disk (cloned and local-only),
/// in parallel: one read per CPU core (local disk and CPU work). The result is
/// aligned with `entries`.
pub async fn read_states(
    entries: &[Entry],
    timeout: Option<Duration>,
) -> (Vec<StateSlot>, Option<Stop>) {
    let options = engine::Options {
        jobs: std::thread::available_parallelism().map_or(4, |n| n.get()),
        timeout,
        fail_fast: false,
    };
    let on_disk: Vec<(usize, PathBuf)> = entries
        .iter()
        .enumerate()
        .filter(|(_, e)| matches!(e.state, EntryState::Cloned(_) | EntryState::LocalOnly))
        .map(|(index, e)| (index, e.path.clone()))
        .collect();
    let report = engine::run(
        on_disk,
        options,
        |(_, path)| {
            let path = path.clone();
            async move { local::read(&path).await.map_err(|err| format!("{err:#}")) }
        },
        Result::is_err,
        |_, _, _| {},
    )
    .await;
    let mut states: Vec<StateSlot> = vec![None; entries.len()];
    for ((index, _), finished) in report.results {
        states[index] = Some(match finished {
            Finished::Done(state) => state,
            Finished::TimedOut(limit) => Err(format!(
                "timed out after {}",
                engine::format_duration(limit)
            )),
        });
    }
    (states, report.stopped)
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

    #[tokio::test]
    async fn reads_states_of_entries_on_disk_in_order() {
        use crate::git::tests::{bare_repo, run_git};
        let tmp = tempfile::TempDir::new().unwrap();
        let bare = bare_repo(&tmp.path().join("remote"), "r");
        run_git(
            tmp.path(),
            &["clone", "--quiet", bare.to_str().unwrap(), "a"],
        );
        run_git(tmp.path(), &["init", "--quiet", "local"]);
        let project: Box<gitlab::Project> = Box::new(
            serde_json::from_value(serde_json::json!({
                "id": 1, "name": "p", "path": "p", "path_with_namespace": "g/p",
                "ssh_url_to_repo": "s", "http_url_to_repo": "h", "web_url": "w"
            }))
            .unwrap(),
        );
        let entry = |name: &str, state| Entry {
            relative_path: name.to_string(),
            path: tmp.path().join(name),
            state,
        };
        let entries = [
            entry("a", EntryState::Cloned(project.clone())),
            entry("missing", EntryState::NotCloned(project.clone())),
            entry("local", EntryState::LocalOnly),
            entry("gone", EntryState::Cloned(project)),
        ];
        let (states, stopped) = read_states(&entries, None).await;
        assert_eq!(stopped, None);
        assert_eq!(states.len(), 4);
        assert!(matches!(&states[0], Some(Ok(s)) if s.status.ahead_behind == Some((0, 0))));
        assert!(states[1].is_none(), "not cloned: not read");
        assert!(matches!(&states[2], Some(Ok(s)) if s.last_commit.is_none()));
        assert!(matches!(&states[3], Some(Err(_))), "folder missing on disk");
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
