//! `gg pull`: fetch every cloned repository and fast-forward its checked out
//! branch to the upstream. Repositories that cannot be fast-forwarded safely
//! are skipped with a reason, never changed:
//! - detached HEAD, no upstream, upstream branch gone,
//! - local changes to tracked files,
//! - diverged from the upstream (local commits and new remote commits).
//!
//! Repositories are fetched even when skipped, so `gg status` shows them behind.

use std::{
    path::{Path, PathBuf},
    process::ExitCode,
};

use serde::Serialize;

use crate::{
    cli::OutputFormat,
    config::LoadedConfig,
    engine::{self, Finished, Progress, Report},
    git::{self, RepoStatus},
    local,
    workspace::{Entry, EntryState},
};

/// Result of one repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Fast-forwarded by this many commits.
    Updated {
        branch: String,
        commits: u32,
    },
    UpToDate,
    Skipped(String),
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoResult {
    pub relative_path: String,
    pub outcome: Outcome,
}

pub async fn run(loaded: &LoadedConfig, args: super::RunArgs<'_>) -> anyhow::Result<ExitCode> {
    git::version().await?;
    let (ws, _) = super::open_workspace(loaded, args.refresh, args.filter).await?;
    let options = args.engine_options(loaded);

    let not_cloned = ws
        .entries
        .iter()
        .filter(|e| matches!(e.state, EntryState::NotCloned(_)))
        .count();
    let width = ws.entries.len().to_string().len();
    let text = args.output == OutputFormat::Text;
    let report = pull_all(&ws.entries, options, |progress, result| {
        if !text {
            return;
        }
        // Up to date repositories are the common case: only show the others.
        let line = match &result.outcome {
            Outcome::UpToDate => return,
            Outcome::Updated { branch, commits } => {
                let new = plural_commits(*commits);
                format!("✓ {}: {new} on {branch}", result.relative_path)
            }
            Outcome::Skipped(reason) => format!("- {}: {reason}", result.relative_path),
            Outcome::Failed(reason) => format!("✗ {}: {reason}", result.relative_path),
        };
        println!("[{:>width$}/{}] {line}", progress.done, progress.total);
    })
    .await;

    if !text {
        return print_json(&ws, &report, not_cloned);
    }
    if report.results.is_empty() && report.stopped.is_none() {
        println!(
            "Nothing to pull: no cloned repository ({not_cloned} not cloned, see `gg checkout`)."
        );
        super::print_cache_note(&ws);
        return Ok(ExitCode::SUCCESS);
    }
    let results = &report.results;
    let count = |f: fn(&Outcome) -> bool| results.iter().filter(|r| f(&r.outcome)).count();
    let updated = count(|o| matches!(o, Outcome::Updated { .. }));
    let up_to_date = count(|o| matches!(o, Outcome::UpToDate));
    let skipped = count(|o| matches!(o, Outcome::Skipped(_)));
    let failures: Vec<(&str, &str)> = results
        .iter()
        .filter_map(|r| match &r.outcome {
            Outcome::Failed(reason) => Some((r.relative_path.as_str(), reason.as_str())),
            _ => None,
        })
        .collect();
    let mut counts = format!(
        "{updated} updated, {up_to_date} up to date, {skipped} skipped, {} failed",
        failures.len()
    );
    if not_cloned > 0 {
        counts.push_str(&format!(" ({not_cloned} not cloned, see `gg checkout`)"));
    }
    let code = super::print_summary(&report, &counts, &failures);
    super::print_cache_note(&ws);
    Ok(code)
}

/// `gg pull --output json`.
#[derive(Serialize)]
struct PullJson<'a> {
    workspace: super::WorkspaceJson,
    results: Vec<ResultJson<'a>>,
    summary: SummaryJson,
    run: super::RunJson,
}

#[derive(Serialize)]
struct ResultJson<'a> {
    path: &'a str,
    dir: PathBuf,
    /// `updated`, `up_to_date`, `skipped` or `failed`.
    outcome: &'static str,
    /// Updated branch.
    branch: Option<&'a str>,
    /// New commits on the updated branch.
    commits: Option<u32>,
    /// Why skipped or failed.
    message: Option<&'a str>,
}

#[derive(Serialize)]
struct SummaryJson {
    updated: usize,
    up_to_date: usize,
    skipped: usize,
    failed: usize,
    not_cloned: usize,
}

fn print_json(
    ws: &crate::workspace::Workspace,
    report: &Report<RepoResult>,
    not_cloned: usize,
) -> anyhow::Result<ExitCode> {
    let json = json_output(ws, report, not_cloned);
    let code = super::exit_code(report.stopped, json.summary.failed > 0);
    super::print_json(&json)?;
    Ok(code)
}

fn json_output<'a>(
    ws: &'a crate::workspace::Workspace,
    report: &'a Report<RepoResult>,
    not_cloned: usize,
) -> PullJson<'a> {
    let workspace = super::WorkspaceJson::new(ws);
    let results: Vec<ResultJson> = report
        .results
        .iter()
        .map(|r| {
            let mut json = ResultJson {
                path: workspace.relative(ws, &r.relative_path),
                dir: ws.root.join(&r.relative_path),
                outcome: "",
                branch: None,
                commits: None,
                message: None,
            };
            match &r.outcome {
                Outcome::Updated { branch, commits } => {
                    json.outcome = "updated";
                    json.branch = Some(branch);
                    json.commits = Some(*commits);
                }
                Outcome::UpToDate => json.outcome = "up_to_date",
                Outcome::Skipped(m) => {
                    json.outcome = "skipped";
                    json.message = Some(m);
                }
                Outcome::Failed(m) => {
                    json.outcome = "failed";
                    json.message = Some(m);
                }
            }
            json
        })
        .collect();
    let count = |name| results.iter().filter(|r| r.outcome == name).count();
    let summary = SummaryJson {
        updated: count("updated"),
        up_to_date: count("up_to_date"),
        skipped: count("skipped"),
        failed: count("failed"),
        not_cloned,
    };
    PullJson {
        run: super::RunJson::new(report),
        workspace,
        results,
        summary,
    }
}

struct Job {
    relative_path: String,
    path: PathBuf,
}

/// Pull every cloned entry with the parallel engine. Results are in the order
/// of `entries`.
pub async fn pull_all(
    entries: &[Entry],
    options: engine::Options,
    mut on_result: impl FnMut(Progress, &RepoResult),
) -> Report<RepoResult> {
    let jobs: Vec<Job> = entries
        .iter()
        .filter(|entry| matches!(entry.state, EntryState::Cloned(_)))
        .map(|entry| Job {
            relative_path: entry.relative_path.clone(),
            path: entry.path.clone(),
        })
        .collect();

    engine::run(
        jobs,
        options,
        |job| {
            let path = job.path.clone();
            async move { pull_one(&path).await }
        },
        |outcome| matches!(outcome, Outcome::Failed(_)),
        |progress, job, finished| on_result(progress, &repo_result(job, finished)),
    )
    .await
    .map(|(job, finished)| repo_result(&job, &finished))
}

fn repo_result(job: &Job, finished: &Finished<Outcome>) -> RepoResult {
    RepoResult {
        relative_path: job.relative_path.clone(),
        outcome: match finished {
            Finished::Done(outcome) => outcome.clone(),
            Finished::TimedOut(limit) => Outcome::Failed(format!(
                "timed out after {}",
                engine::format_duration(*limit)
            )),
        },
    }
}

async fn pull_one(repo: &Path) -> Outcome {
    let before = match local::status(repo).await {
        Ok(status) => status,
        Err(err) => return Outcome::Failed(err.to_string()),
    };
    let Some(branch) = before.branch.clone() else {
        return Outcome::Skipped("detached HEAD".into());
    };
    if before.upstream.is_none() {
        return Outcome::Skipped(format!("{branch} has no upstream branch"));
    }

    if let Err(err) = git::fetch(repo).await {
        return Outcome::Failed(err.to_string());
    }
    let after = match local::status(repo).await {
        Ok(status) => status,
        Err(err) => return Outcome::Failed(err.to_string()),
    };
    match decide(&branch, &after) {
        Decision::Done(outcome) => outcome,
        Decision::FastForward { commits } => match git::merge_ff_only(repo).await {
            Ok(()) => Outcome::Updated { branch, commits },
            Err(err) => Outcome::Failed(err.to_string()),
        },
    }
}

/// `1 commit`, `2 commits`.
fn plural_commits(n: u32) -> String {
    format!("{n} commit{}", if n == 1 { "" } else { "s" })
}

enum Decision {
    Done(Outcome),
    FastForward { commits: u32 },
}

/// What to do after the fetch, from the repository state.
fn decide(branch: &str, status: &RepoStatus) -> Decision {
    let upstream = status.upstream.as_deref().unwrap_or("upstream");
    match status.ahead_behind {
        None => Decision::Done(Outcome::Skipped(format!(
            "upstream branch {upstream} is gone"
        ))),
        Some((_, 0)) => Decision::Done(Outcome::UpToDate),
        Some((ahead, behind)) if ahead > 0 => Decision::Done(Outcome::Skipped(format!(
            "{branch} diverged from {upstream} ({ahead} ahead, {behind} behind)"
        ))),
        Some((_, behind)) if status.is_dirty() => Decision::Done(Outcome::Skipped(format!(
            "local changes ({} behind {upstream})",
            plural_commits(behind)
        ))),
        Some((_, behind)) => Decision::FastForward { commits: behind },
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn json_output_schema() {
        let ws = crate::commands::test_support::workspace(vec![]);
        let report = engine::Report {
            results: vec![
                RepoResult {
                    relative_path: "platform/a".into(),
                    outcome: Outcome::Updated {
                        branch: "main".into(),
                        commits: 2,
                    },
                },
                RepoResult {
                    relative_path: "platform/b".into(),
                    outcome: Outcome::UpToDate,
                },
                RepoResult {
                    relative_path: "platform/c".into(),
                    outcome: Outcome::Skipped("detached HEAD".into()),
                },
            ],
            not_run: 0,
            interrupted: 0,
            stopped: None,
            elapsed: std::time::Duration::from_millis(250),
        };
        let json = serde_json::to_value(json_output(&ws, &report, 5)).unwrap();
        assert_eq!(
            json["results"],
            serde_json::json!([
                {"path": "a", "dir": "/ws/platform/a", "outcome": "updated", "branch": "main", "commits": 2, "message": null},
                {"path": "b", "dir": "/ws/platform/b", "outcome": "up_to_date", "branch": null, "commits": null, "message": null},
                {"path": "c", "dir": "/ws/platform/c", "outcome": "skipped", "branch": null, "commits": null, "message": "detached HEAD"}
            ])
        );
        assert_eq!(
            json["summary"],
            serde_json::json!({"updated": 1, "up_to_date": 1, "skipped": 1, "failed": 0, "not_cloned": 5})
        );
        assert_eq!(json["run"]["elapsed_seconds"], 0.25);
        assert_eq!(json["workspace"]["folder"], "/ws/platform");
    }
    use super::*;
    use crate::git::tests::{bare_repo, commit_file, push_commit, run_git};
    use std::fs;
    use tempfile::TempDir;

    const OPTIONS: engine::Options = engine::Options {
        jobs: 4,
        timeout: None,
        fail_fast: false,
    };

    /// A bare remote and a clone of it in `<tmp>/ws/g/<name>`.
    struct Fixture {
        tmp: TempDir,
        bare: PathBuf,
        repo: PathBuf,
    }

    impl Fixture {
        async fn new(name: &str) -> Self {
            Self::with_options(name, &git::CloneOptions::default()).await
        }

        async fn with_options(name: &str, options: &git::CloneOptions) -> Self {
            let tmp = TempDir::new().unwrap();
            let bare = bare_repo(&tmp.path().join("remote"), name);
            run_git(&bare, &["config", "uploadpack.allowFilter", "true"]);
            let repo = tmp.path().join("ws/g").join(name);
            fs::create_dir_all(repo.parent().unwrap()).unwrap();
            // file:// so that depth and filter apply.
            let url = format!("file://{}", bare.display());
            git::clone(&url, &repo, options).await.unwrap();
            Fixture { tmp, bare, repo }
        }

        fn push(&self, file: &str) -> String {
            push_commit(&self.bare, self.tmp.path(), file)
        }

        fn head(&self) -> String {
            run_git(&self.repo, &["rev-parse", "HEAD"])
        }

        async fn pull(&self) -> Outcome {
            pull_one(&self.repo).await
        }
    }

    #[tokio::test]
    async fn fast_forwards_when_behind() {
        let f = Fixture::new("r").await;
        f.push("a");
        let pushed = f.push("b");
        // Untracked files do not block a fast-forward.
        fs::write(f.repo.join("untracked.txt"), "x").unwrap();
        assert!(matches!(
            f.pull().await,
            Outcome::Updated { commits: 2, .. }
        ));
        assert_eq!(f.head(), pushed);
    }

    #[tokio::test]
    async fn pulls_shallow_and_partial_clones() {
        for options in [
            git::CloneOptions {
                depth: Some(1),
                filter: None,
            },
            git::CloneOptions {
                depth: None,
                filter: Some("blob:none".into()),
            },
        ] {
            let f = Fixture::with_options("r", &options).await;
            let pushed = f.push("a");
            assert!(
                matches!(f.pull().await, Outcome::Updated { commits: 1, .. }),
                "{options:?}"
            );
            assert_eq!(f.head(), pushed);
            assert!(f.repo.join("a").exists());
        }
    }

    #[tokio::test]
    async fn up_to_date() {
        let f = Fixture::new("r").await;
        assert_eq!(f.pull().await, Outcome::UpToDate);
        // Local commits only: nothing to pull.
        commit_file(&f.repo, "local", "x");
        assert_eq!(f.pull().await, Outcome::UpToDate);
    }

    #[tokio::test]
    async fn skips_dirty_but_fetches() {
        let f = Fixture::new("r").await;
        let before = f.head();
        f.push("a");
        fs::write(f.repo.join("README"), "changed").unwrap();
        let outcome = f.pull().await;
        assert!(
            matches!(&outcome, Outcome::Skipped(r) if r.starts_with("local changes (1 commit behind")),
            "{outcome:?}"
        );
        assert_eq!(f.head(), before);
        let status = git::status(&f.repo).await.unwrap();
        assert_eq!(status.ahead_behind, Some((0, 1)));
    }

    #[tokio::test]
    async fn skips_diverged() {
        let f = Fixture::new("r").await;
        f.push("remote");
        commit_file(&f.repo, "local", "x");
        let before = f.head();
        let outcome = f.pull().await;
        assert!(
            matches!(&outcome, Outcome::Skipped(r) if r.contains("diverged") && r.contains("1 ahead, 1 behind")),
            "{outcome:?}"
        );
        assert_eq!(f.head(), before);
    }

    #[tokio::test]
    async fn skips_detached_and_no_upstream() {
        let f = Fixture::new("r").await;
        let head = f.head();
        run_git(&f.repo, &["checkout", "--quiet", &head]);
        assert_eq!(f.pull().await, Outcome::Skipped("detached HEAD".into()));

        run_git(&f.repo, &["checkout", "--quiet", "-b", "local-only"]);
        assert_eq!(
            f.pull().await,
            Outcome::Skipped("local-only has no upstream branch".into())
        );
    }

    #[tokio::test]
    async fn fetch_failure_is_reported() {
        let f = Fixture::new("r").await;
        fs::remove_dir_all(&f.bare).unwrap();
        assert!(matches!(f.pull().await, Outcome::Failed(m) if m.starts_with("fatal:")));
    }

    #[tokio::test]
    async fn pulls_only_cloned_entries_in_order() {
        let a = Fixture::new("a").await;
        a.push("x");
        let b = Fixture::new("b").await;
        let project: crate::gitlab::Project = serde_json::from_value(serde_json::json!({
            "id": 1, "name": "p", "path": "p", "path_with_namespace": "a/p",
            "ssh_url_to_repo": "u", "http_url_to_repo": "u", "web_url": "w",
        }))
        .unwrap();
        let entry = |relative: &str, path: &Path, state: EntryState| Entry {
            relative_path: relative.into(),
            path: path.to_path_buf(),
            state,
        };
        let entries = vec![
            entry(
                "g/a",
                &a.repo,
                EntryState::Cloned(Box::new(project.clone())),
            ),
            entry(
                "g/missing",
                Path::new("/nowhere"),
                EntryState::NotCloned(Box::new(project.clone())),
            ),
            entry("g/b", &b.repo, EntryState::Cloned(Box::new(project))),
            entry("g/local", Path::new("/nowhere"), EntryState::LocalOnly),
        ];
        let mut calls = 0;
        let results = pull_all(&entries, OPTIONS, |_, _| calls += 1).await.results;
        assert_eq!(calls, 2);
        let summary: Vec<_> = results
            .iter()
            .map(|r| (r.relative_path.as_str(), &r.outcome))
            .collect();
        assert!(matches!(
            summary[0],
            ("g/a", Outcome::Updated { commits: 1, .. })
        ));
        assert_eq!(summary[1], ("g/b", &Outcome::UpToDate));
    }
}
