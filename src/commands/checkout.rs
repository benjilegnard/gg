//! `gg checkout`: clone every GitLab project of the root group that is not
//! cloned yet, into `<root>/<group folder>/<project path>`.
//!
//! Clones run in parallel (`--jobs` / `[run] jobs`) with a per-repository
//! timeout (`[run] timeout`). A failed clone does not stop the others.
//!
//! Each clone goes into a hidden temporary folder next to its destination,
//! then is renamed into place: a killed or timed out clone never leaves a
//! partial repository that discovery would see as cloned.

use std::{
    fs, io,
    path::{Path, PathBuf},
    process::ExitCode,
};

use serde::Serialize;

use crate::{
    cli::OutputFormat,
    config::{CloneConfig, CloneProtocol, LoadedConfig},
    engine::{self, Finished, Progress, Report},
    git,
    gitlab::Project,
    workspace::{Entry, EntryState},
};

/// Result of one project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Cloned,
    Failed(String),
    Skipped(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoResult {
    pub relative_path: String,
    pub outcome: Outcome,
}

/// `gg checkout` flags overriding `[clone]`.
#[derive(Debug, Clone, Default)]
pub struct CheckoutArgs {
    pub depth: Option<u32>,
    pub filter: Option<String>,
    pub no_filter: bool,
}

/// Clone options: flags first, then `[clone]` config. Depth 0 is a full clone.
pub fn clone_options(config: &CloneConfig, args: &CheckoutArgs) -> git::CloneOptions {
    git::CloneOptions {
        depth: Some(args.depth.unwrap_or(config.depth)).filter(|&d| d > 0),
        filter: if args.no_filter {
            None
        } else {
            args.filter.clone().or_else(|| config.filter.clone())
        },
    }
}

pub async fn run(
    loaded: &LoadedConfig,
    args: super::RunArgs<'_>,
    checkout: CheckoutArgs,
) -> anyhow::Result<ExitCode> {
    git::version().await?;
    let (ws, _) = super::open_workspace(loaded, args.refresh, args.filter).await?;
    let options = args.engine_options(loaded);
    let clone_options = clone_options(&loaded.config.clone, &checkout);
    tracing::debug!(?options, ?clone_options, "checkout");

    let already = ws
        .entries
        .iter()
        .filter(|e| matches!(e.state, EntryState::Cloned(_)))
        .count();
    let width = ws.entries.len().to_string().len();
    let text = args.output == OutputFormat::Text;
    if let Some(description) = clone_options.describe()
        && text
        && ws
            .entries
            .iter()
            .any(|e| matches!(e.state, EntryState::NotCloned(_)))
    {
        println!("Cloning with {description}");
    }
    let report = clone_missing(
        &ws.entries,
        loaded.config.clone.protocol,
        &clone_options,
        options,
        |progress, result| {
            if !text {
                return;
            }
            let line = match &result.outcome {
                Outcome::Cloned => format!("✓ {}", result.relative_path),
                Outcome::Failed(reason) => format!("✗ {}: {reason}", result.relative_path),
                Outcome::Skipped(reason) => format!("- {}: {reason}", result.relative_path),
            };
            println!("[{:>width$}/{}] {line}", progress.done, progress.total);
        },
    )
    .await;

    if !text {
        return print_json(&ws, &report, already);
    }
    if report.results.is_empty() && report.stopped.is_none() {
        println!("Nothing to clone: all {already} projects are already cloned.");
        super::print_cache_note(&ws);
        return Ok(ExitCode::SUCCESS);
    }
    let results = &report.results;
    let count = |f: fn(&Outcome) -> bool| results.iter().filter(|r| f(&r.outcome)).count();
    let cloned = count(|o| matches!(o, Outcome::Cloned));
    let skipped = count(|o| matches!(o, Outcome::Skipped(_)));
    let failures: Vec<(&str, &str)> = results
        .iter()
        .filter_map(|r| match &r.outcome {
            Outcome::Failed(reason) => Some((r.relative_path.as_str(), reason.as_str())),
            _ => None,
        })
        .collect();
    let counts = format!(
        "{cloned} cloned, {} failed, {skipped} skipped ({already} already cloned)",
        failures.len()
    );
    let code = super::print_summary(&report, &counts, &failures);
    super::print_cache_note(&ws);
    Ok(code)
}

/// `gg checkout --output json`.
#[derive(Serialize)]
struct CheckoutJson<'a> {
    workspace: super::WorkspaceJson,
    results: Vec<ResultJson<'a>>,
    summary: SummaryJson,
    run: super::RunJson,
}

#[derive(Serialize)]
struct ResultJson<'a> {
    path: &'a str,
    dir: PathBuf,
    /// `cloned`, `failed` or `skipped`.
    outcome: &'static str,
    message: Option<&'a str>,
}

#[derive(Serialize)]
struct SummaryJson {
    cloned: usize,
    failed: usize,
    skipped: usize,
    already_cloned: usize,
}

fn print_json(
    ws: &crate::workspace::Workspace,
    report: &Report<RepoResult>,
    already: usize,
) -> anyhow::Result<ExitCode> {
    let json = json_output(ws, report, already);
    let code = super::exit_code(report.stopped, json.summary.failed > 0);
    super::print_json(&json)?;
    Ok(code)
}

fn json_output<'a>(
    ws: &'a crate::workspace::Workspace,
    report: &'a Report<RepoResult>,
    already: usize,
) -> CheckoutJson<'a> {
    let workspace = super::WorkspaceJson::new(ws);
    let results: Vec<ResultJson> = report
        .results
        .iter()
        .map(|r| {
            let (outcome, message) = match &r.outcome {
                Outcome::Cloned => ("cloned", None),
                Outcome::Failed(m) => ("failed", Some(m.as_str())),
                Outcome::Skipped(m) => ("skipped", Some(m.as_str())),
            };
            ResultJson {
                path: workspace.relative(ws, &r.relative_path),
                dir: ws.root.join(&r.relative_path),
                outcome,
                message,
            }
        })
        .collect();
    let count = |name| results.iter().filter(|r| r.outcome == name).count();
    let summary = SummaryJson {
        cloned: count("cloned"),
        failed: count("failed"),
        skipped: count("skipped"),
        already_cloned: already,
    };
    CheckoutJson {
        run: super::RunJson::new(report),
        workspace,
        results,
        summary,
    }
}

/// A clone to do.
struct Job {
    relative_path: String,
    dest: PathBuf,
    url: String,
}

/// Clone every `NotCloned` entry with the parallel engine. `on_result` is
/// called as each clone finishes. Results are in the order of `entries`.
pub async fn clone_missing(
    entries: &[Entry],
    protocol: CloneProtocol,
    clone_options: &git::CloneOptions,
    options: engine::Options,
    mut on_result: impl FnMut(Progress, &RepoResult),
) -> Report<RepoResult> {
    let jobs: Vec<Job> = entries
        .iter()
        .filter_map(|entry| match &entry.state {
            EntryState::NotCloned(project) => Some(Job {
                relative_path: entry.relative_path.clone(),
                dest: entry.path.clone(),
                url: clone_url(project, protocol).to_string(),
            }),
            _ => None,
        })
        .collect();

    engine::run(
        jobs,
        options,
        |job| {
            let (dest, url) = (job.dest.clone(), job.url.clone());
            let clone_options = clone_options.clone();
            async move { clone_one(&dest, &url, &clone_options).await }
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

fn clone_url(project: &Project, protocol: CloneProtocol) -> &str {
    match protocol {
        CloneProtocol::Ssh => &project.ssh_url_to_repo,
        CloneProtocol::Https => &project.http_url_to_repo,
    }
}

async fn clone_one(dest: &Path, url: &str, options: &git::CloneOptions) -> Outcome {
    let replace_empty_dir = match fs::symlink_metadata(dest) {
        Ok(meta) if meta.is_dir() => match is_empty_dir(dest) {
            Ok(true) => true,
            Ok(false) => {
                return Outcome::Skipped("folder exists and is not a git repository".into());
            }
            Err(err) => return Outcome::Failed(format!("cannot read folder: {err}")),
        },
        Ok(_) => return Outcome::Skipped("a file is in the way".into()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => false,
        Err(err) => return Outcome::Failed(format!("cannot read folder: {err}")),
    };
    let (Some(parent), Some(name)) = (dest.parent(), dest.file_name()) else {
        return Outcome::Failed(format!("invalid destination {}", dest.display()));
    };
    if let Err(err) = fs::create_dir_all(parent) {
        return Outcome::Failed(format!("cannot create {}: {err}", parent.display()));
    }

    let tmp = temp_clone_dir(parent, &name.to_string_lossy());
    if let Err(err) = remove_dir_if_exists(&tmp) {
        return Outcome::Failed(format!("cannot remove leftover {}: {err}", tmp.display()));
    }
    // Removes the temporary folder on failure, timeout or Ctrl-C (best effort:
    // a leftover is hidden from discovery and removed by the next attempt).
    let mut guard = RemoveOnDrop(Some(tmp.clone()));

    if let Err(err) = git::clone(url, &tmp, options).await {
        return Outcome::Failed(err.to_string());
    }
    if replace_empty_dir && let Err(err) = fs::remove_dir(dest) {
        return Outcome::Failed(format!("cannot replace empty folder: {err}"));
    }
    if let Err(err) = fs::rename(&tmp, dest) {
        return Outcome::Failed(format!("cannot move the clone into place: {err}"));
    }
    guard.0 = None;
    Outcome::Cloned
}

/// Hidden sibling folder used while cloning `name`.
fn temp_clone_dir(parent: &Path, name: &str) -> PathBuf {
    parent.join(format!(".{name}.gg-clone"))
}

fn remove_dir_if_exists(dir: &Path) -> io::Result<()> {
    match fs::remove_dir_all(dir) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => Err(err),
        _ => Ok(()),
    }
}

struct RemoveOnDrop(Option<PathBuf>);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        if let Some(dir) = &self.0 {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

fn is_empty_dir(dir: &Path) -> io::Result<bool> {
    Ok(fs::read_dir(dir)?.next().is_none())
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
                    outcome: Outcome::Cloned,
                },
                RepoResult {
                    relative_path: "platform/b".into(),
                    outcome: Outcome::Failed("boom".into()),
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
                {"path": "a", "dir": "/ws/platform/a", "outcome": "cloned", "message": null},
                {"path": "b", "dir": "/ws/platform/b", "outcome": "failed", "message": "boom"}
            ])
        );
        assert_eq!(
            json["summary"],
            serde_json::json!({"cloned": 1, "failed": 1, "skipped": 0, "already_cloned": 5})
        );
        assert_eq!(json["run"]["elapsed_seconds"], 0.25);
        assert_eq!(json["workspace"]["folder"], "/ws/platform");
    }
    use super::*;
    use crate::git::tests::bare_repo;
    use std::path::PathBuf;
    use std::time::Duration;
    use tempfile::TempDir;

    fn project(ssh: &str, http: &str) -> Project {
        serde_json::from_value(serde_json::json!({
            "id": 1, "name": "p", "path": "p", "path_with_namespace": "a/p",
            "default_branch": "main", "ssh_url_to_repo": ssh,
            "http_url_to_repo": http, "web_url": "https://x/a/p",
        }))
        .unwrap()
    }

    fn not_cloned(root: &Path, relative: &str, url: &str) -> Entry {
        Entry {
            relative_path: relative.into(),
            path: root.join(relative),
            state: EntryState::NotCloned(Box::new(project(url, url))),
        }
    }

    const PARALLEL: engine::Options = engine::Options {
        jobs: 4,
        timeout: None,
        fail_fast: false,
    };

    fn outcomes(results: &[RepoResult]) -> Vec<(&str, &Outcome)> {
        results
            .iter()
            .map(|r| (r.relative_path.as_str(), &r.outcome))
            .collect()
    }

    #[tokio::test]
    async fn clones_missing_projects_and_continues_after_failures() {
        let tmp = TempDir::new().unwrap();
        let repos = tmp.path().join("remote");
        let ws = tmp.path().join("ws");
        let good = bare_repo(&repos, "good");
        let good = good.to_str().unwrap();
        let missing = repos.join("missing.git");

        fs::create_dir_all(ws.join("g/occupied")).unwrap();
        fs::write(ws.join("g/occupied/file"), "x").unwrap();
        fs::create_dir_all(ws.join("g/empty")).unwrap();

        let entries = vec![
            not_cloned(&ws, "g/deep/nested/a", good),
            not_cloned(&ws, "g/broken", missing.to_str().unwrap()),
            not_cloned(&ws, "g/occupied", good),
            not_cloned(&ws, "g/empty", good),
            Entry {
                relative_path: "g/local".into(),
                path: ws.join("g/local"),
                state: EntryState::LocalOnly,
            },
        ];

        let mut progress = Vec::new();
        let results = clone_missing(
            &entries,
            CloneProtocol::Ssh,
            &git::CloneOptions::default(),
            PARALLEL,
            |p, _| {
                progress.push((p.done, p.total));
            },
        )
        .await
        .results;

        assert_eq!(progress, [(1, 4), (2, 4), (3, 4), (4, 4)]);
        let outcomes = outcomes(&results);
        assert_eq!(outcomes[0], ("g/deep/nested/a", &Outcome::Cloned));
        assert!(matches!(outcomes[1], ("g/broken", Outcome::Failed(m)) if m.starts_with("fatal:")));
        assert!(matches!(outcomes[2], ("g/occupied", Outcome::Skipped(_))));
        assert_eq!(outcomes[3], ("g/empty", &Outcome::Cloned));

        assert!(ws.join("g/deep/nested/a/README").is_file());
        assert!(ws.join("g/empty/.git").is_dir());
        assert!(!ws.join("g/broken").exists());
        assert!(!ws.join("g/occupied/.git").exists());
        // No temporary clone folder left behind.
        assert!(!ws.join("g/.broken.gg-clone").exists());
        assert!(!ws.join("g/.empty.gg-clone").exists());
        assert!(!ws.join("g/deep/nested/.a.gg-clone").exists());
    }

    #[test]
    fn clone_options_flags_override_config() {
        let config = CloneConfig {
            depth: 1,
            filter: Some("blob:none".into()),
            ..CloneConfig::default()
        };
        let from_config = clone_options(&config, &CheckoutArgs::default());
        assert_eq!(from_config.depth, Some(1));
        assert_eq!(from_config.filter.as_deref(), Some("blob:none"));

        let args = CheckoutArgs {
            depth: Some(0),
            filter: Some("tree:0".into()),
            no_filter: false,
        };
        let overridden = clone_options(&config, &args);
        assert_eq!(overridden.depth, None, "--depth 0 means full history");
        assert_eq!(overridden.filter.as_deref(), Some("tree:0"));

        let args = CheckoutArgs {
            no_filter: true,
            ..CheckoutArgs::default()
        };
        assert_eq!(clone_options(&config, &args).filter, None);
        assert_eq!(
            clone_options(&CloneConfig::default(), &CheckoutArgs::default()),
            git::CloneOptions::default()
        );
    }

    #[tokio::test]
    async fn fail_fast_stops_after_first_failure() {
        let tmp = TempDir::new().unwrap();
        let good = bare_repo(&tmp.path().join("remote"), "good");
        let good = good.to_str().unwrap();
        let ws = tmp.path().join("ws");
        let entries = [
            not_cloned(&ws, "g/broken", "/nowhere/missing.git"),
            not_cloned(&ws, "g/a", good),
            not_cloned(&ws, "g/b", good),
        ];
        let options = engine::Options {
            jobs: 1,
            timeout: None,
            fail_fast: true,
        };
        let report = clone_missing(
            &entries,
            CloneProtocol::Ssh,
            &git::CloneOptions::default(),
            options,
            |_, _| {},
        )
        .await;
        assert_eq!(report.stopped, Some(engine::Stop::FailFast));
        assert_eq!(report.not_run, 2);
        assert_eq!(report.results.len(), 1);
        assert!(!ws.join("g/a").exists());
    }

    #[tokio::test]
    async fn removes_leftover_temporary_folder() {
        let tmp = TempDir::new().unwrap();
        let good = bare_repo(&tmp.path().join("remote"), "good");
        let ws = tmp.path().join("ws");
        let leftover = temp_clone_dir(&ws.join("g"), "a");
        fs::create_dir_all(leftover.join(".git")).unwrap();

        let entries = [not_cloned(&ws, "g/a", good.to_str().unwrap())];
        let results = clone_missing(
            &entries,
            CloneProtocol::Ssh,
            &git::CloneOptions::default(),
            PARALLEL,
            |_, _| {},
        )
        .await
        .results;
        assert_eq!(results[0].outcome, Outcome::Cloned);
        assert!(ws.join("g/a/README").is_file());
        assert!(!leftover.exists());
    }

    #[tokio::test]
    async fn timed_out_clone_leaves_nothing_visible() {
        let tmp = TempDir::new().unwrap();
        let good = bare_repo(&tmp.path().join("remote"), "good");
        let ws = tmp.path().join("ws");
        let options = engine::Options {
            jobs: 1,
            timeout: Some(Duration::from_millis(1)),
            fail_fast: false,
        };
        let entries = [not_cloned(&ws, "g/a", good.to_str().unwrap())];
        let results = clone_missing(
            &entries,
            CloneProtocol::Ssh,
            &git::CloneOptions::default(),
            options,
            |_, _| {},
        )
        .await
        .results;
        assert_eq!(
            results[0].outcome,
            Outcome::Failed("timed out after 1ms".into())
        );
        assert!(!ws.join("g/a").exists());
        let discovered = crate::workspace::discover(&ws, "g").unwrap();
        assert!(discovered.repos.is_empty());
    }

    #[tokio::test]
    async fn file_in_the_way_is_skipped() {
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("p"), "x").unwrap();
        let results = clone_missing(
            &[not_cloned(tmp.path(), "p", "unused")],
            CloneProtocol::Ssh,
            &git::CloneOptions::default(),
            PARALLEL,
            |_, _| {},
        )
        .await
        .results;
        assert!(matches!(&results[0].outcome, Outcome::Skipped(m) if m.contains("file")));
    }

    #[test]
    fn picks_url_by_protocol() {
        let p = project("git@x:a/p.git", "https://x/a/p.git");
        assert_eq!(clone_url(&p, CloneProtocol::Ssh), "git@x:a/p.git");
        assert_eq!(clone_url(&p, CloneProtocol::Https), "https://x/a/p.git");
    }

    #[tokio::test]
    async fn nothing_to_do() {
        let entries = vec![Entry {
            relative_path: "g/a".into(),
            path: PathBuf::from("/nowhere/g/a"),
            state: EntryState::Cloned(Box::new(project("u", "u"))),
        }];
        let results = clone_missing(
            &entries,
            CloneProtocol::Ssh,
            &git::CloneOptions::default(),
            PARALLEL,
            |_, _| panic!("no callback expected"),
        )
        .await
        .results;
        assert!(results.is_empty());
    }
}
