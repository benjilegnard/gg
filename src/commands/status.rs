//! `gg status`: GitLab projects mapped to local repositories, with the local
//! git state of cloned ones (branch, behind / ahead, local changes, last
//! commit).

use std::{
    path::PathBuf,
    process::ExitCode,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use crate::{
    cache,
    config::LoadedConfig,
    engine::{self, Finished},
    git::RepoStatus,
    local::{self, LocalState},
    workspace::{self, EntryState},
};

pub async fn run(loaded: &LoadedConfig, refresh: bool) -> anyhow::Result<ExitCode> {
    let ws = super::open_workspace(loaded, refresh).await?;

    // Local reads: disk and CPU bound, one per core.
    let options = engine::Options {
        jobs: std::thread::available_parallelism().map_or(4, |n| n.get()),
        timeout: loaded.config.run.timeout(),
        fail_fast: false,
    };
    let cloned: Vec<(usize, PathBuf)> = ws
        .entries
        .iter()
        .enumerate()
        .filter(|(_, e)| matches!(e.state, EntryState::Cloned(_)))
        .map(|(index, e)| (index, e.path.clone()))
        .collect();
    let report = engine::run(
        cloned,
        options,
        |(_, path)| {
            let path = path.clone();
            async move { local::read(&path).await.map_err(|err| format!("{err:#}")) }
        },
        Result::is_err,
        |_, _, _| {},
    )
    .await;
    let mut states: Vec<Option<Result<LocalState, String>>> = vec![None; ws.entries.len()];
    for ((index, _), finished) in report.results {
        states[index] = Some(match finished {
            Finished::Done(state) => state,
            Finished::TimedOut(limit) => Err(format!(
                "timed out after {}",
                engine::format_duration(limit)
            )),
        });
    }

    let now = SystemTime::now();
    let (mut cloned, mut not_cloned, mut local_only, mut failed) = (0, 0, 0, 0);
    for (entry, state) in ws.entries.iter().zip(&states) {
        let line = match (&entry.state, state) {
            (EntryState::Cloned(_), Some(Ok(state))) => {
                cloned += 1;
                format!("● {}  {}", entry.relative_path, describe(state, now))
            }
            (EntryState::Cloned(_), Some(Err(err))) => {
                cloned += 1;
                failed += 1;
                format!("✗ {}  {err}", entry.relative_path)
            }
            // Not read: run interrupted.
            (EntryState::Cloned(_), None) => {
                cloned += 1;
                format!("● {}", entry.relative_path)
            }
            (EntryState::NotCloned(_), _) => {
                not_cloned += 1;
                format!("○ {}  (not cloned)", entry.relative_path)
            }
            (EntryState::LocalOnly, _) => {
                local_only += 1;
                format!("? {}  (not on GitLab)", entry.relative_path)
            }
        };
        println!("{line}");
    }
    println!(
        "\n{} › {}: {cloned} cloned, {not_cloned} not cloned, {local_only} not on GitLab",
        ws.root
            .join(workspace::group_folder(&ws.group.full_path))
            .display(),
        ws.group.full_path,
    );
    if failed > 0 {
        println!("{failed} repositories could not be read.");
    }
    super::print_cache_note(&ws);
    Ok(if report.stopped == Some(engine::Stop::Interrupted) {
        ExitCode::from(130)
    } else if failed > 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

/// `main ↓2 ↑1 ✚  3 days ago`, symbols from the README legend.
fn describe(state: &LocalState, now: SystemTime) -> String {
    let mut out = match &state.status.branch {
        Some(branch) => branch.clone(),
        None => "(detached)".to_string(),
    };
    let symbols = symbols(&state.status);
    if !symbols.is_empty() {
        out.push(' ');
        out.push_str(&symbols);
    }
    if let Some(commit) = &state.last_commit {
        let time = UNIX_EPOCH + Duration::from_secs(commit.time.max(0) as u64);
        let age = now.duration_since(time).unwrap_or_default();
        out.push_str(&format!("  {}", cache::format_age(age)));
    }
    out
}

fn symbols(status: &RepoStatus) -> String {
    let mut parts = Vec::new();
    match (
        status.branch.is_some(),
        &status.upstream,
        status.ahead_behind,
    ) {
        (true, None, _) => parts.push("(no upstream)".to_string()),
        (true, Some(upstream), None) => parts.push(format!("({upstream} gone)")),
        (_, _, Some((ahead, behind))) => {
            if behind > 0 {
                parts.push(format!("↓{behind}"));
            }
            if ahead > 0 {
                parts.push(format!("↑{ahead}"));
            }
        }
        _ => {}
    }
    if status.dirty {
        parts.push("✚".to_string());
    }
    if parts.is_empty() && status.ahead_behind.is_some() {
        parts.push("✓".to_string());
    }
    parts.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(upstream: Option<&str>, ab: Option<(u32, u32)>, dirty: bool) -> RepoStatus {
        RepoStatus {
            branch: Some("main".into()),
            upstream: upstream.map(String::from),
            ahead_behind: ab,
            dirty,
        }
    }

    #[test]
    fn status_symbols() {
        let up = Some("origin/main");
        assert_eq!(symbols(&status(up, Some((0, 0)), false)), "✓");
        assert_eq!(symbols(&status(up, Some((1, 2)), true)), "↓2 ↑1 ✚");
        assert_eq!(symbols(&status(up, Some((0, 3)), false)), "↓3");
        assert_eq!(symbols(&status(None, None, true)), "(no upstream) ✚");
        assert_eq!(symbols(&status(up, None, false)), "(origin/main gone)");
        let detached = RepoStatus {
            branch: None,
            upstream: None,
            ahead_behind: None,
            dirty: false,
        };
        assert_eq!(symbols(&detached), "");
    }

    #[test]
    fn describes_state() {
        let now = UNIX_EPOCH + Duration::from_secs(10 * 86_400);
        let state = LocalState {
            status: status(Some("origin/main"), Some((0, 2)), false),
            last_commit: Some(local::Commit {
                short_id: "abcd1234".into(),
                summary: "fix".into(),
                author: "me".into(),
                time: 7 * 86_400,
            }),
        };
        assert_eq!(describe(&state, now), "main ↓2  3 days ago");
    }
}
