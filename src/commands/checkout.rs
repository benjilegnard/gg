//! `gg checkout`: clone every GitLab project of the root group that is not
//! cloned yet, into `<root>/<group folder>/<project path>`.
//!
//! Clones run one after another for now (parallel engine: next roadmap item).
//! A failed clone does not stop the others.

use std::{fs, io, path::Path, process::ExitCode};

use crate::{
    config::{CloneProtocol, LoadedConfig},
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

pub async fn run(loaded: &LoadedConfig, refresh: bool) -> anyhow::Result<ExitCode> {
    git::version().await?;
    let ws = super::open_workspace(loaded, refresh).await?;
    let protocol = loaded.config.clone.protocol;

    let already = ws
        .entries
        .iter()
        .filter(|e| matches!(e.state, EntryState::Cloned(_)))
        .count();
    let width = ws.entries.len().to_string().len();
    let results = clone_missing(&ws.entries, protocol, |done, total, result| {
        let line = match &result.outcome {
            Outcome::Cloned => format!("✓ {}", result.relative_path),
            Outcome::Failed(reason) => format!("✗ {}: {reason}", result.relative_path),
            Outcome::Skipped(reason) => format!("- {}: {reason}", result.relative_path),
        };
        println!("[{done:>width$}/{total}] {line}");
    })
    .await;

    let count = |f: fn(&Outcome) -> bool| results.iter().filter(|r| f(&r.outcome)).count();
    let cloned = count(|o| matches!(o, Outcome::Cloned));
    let failed = count(|o| matches!(o, Outcome::Failed(_)));
    let skipped = count(|o| matches!(o, Outcome::Skipped(_)));

    if results.is_empty() {
        println!("Nothing to clone: all {already} projects are already cloned.");
    } else {
        println!(
            "\n{cloned} cloned, {failed} failed, {skipped} skipped ({already} already cloned)"
        );
    }
    super::print_cache_note(&ws);
    Ok(if failed > 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

/// Clone every `NotCloned` entry, one after another. `on_result` is called
/// after each project with (done, total, result).
pub async fn clone_missing(
    entries: &[Entry],
    protocol: CloneProtocol,
    mut on_result: impl FnMut(usize, usize, &RepoResult),
) -> Vec<RepoResult> {
    let todo: Vec<(&Entry, &Project)> = entries
        .iter()
        .filter_map(|entry| match &entry.state {
            EntryState::NotCloned(project) => Some((entry, project.as_ref())),
            _ => None,
        })
        .collect();

    let mut results = Vec::with_capacity(todo.len());
    for (index, (entry, project)) in todo.iter().enumerate() {
        let outcome = clone_one(&entry.path, clone_url(project, protocol)).await;
        let result = RepoResult {
            relative_path: entry.relative_path.clone(),
            outcome,
        };
        on_result(index + 1, todo.len(), &result);
        results.push(result);
    }
    results
}

fn clone_url(project: &Project, protocol: CloneProtocol) -> &str {
    match protocol {
        CloneProtocol::Ssh => &project.ssh_url_to_repo,
        CloneProtocol::Https => &project.http_url_to_repo,
    }
}

async fn clone_one(dest: &Path, url: &str) -> Outcome {
    match fs::symlink_metadata(dest) {
        Ok(meta) if meta.is_dir() => match is_empty_dir(dest) {
            Ok(true) => {}
            Ok(false) => {
                return Outcome::Skipped("folder exists and is not a git repository".into());
            }
            Err(err) => return Outcome::Failed(format!("cannot read folder: {err}")),
        },
        Ok(_) => return Outcome::Skipped("a file is in the way".into()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Outcome::Failed(format!("cannot read folder: {err}")),
    }
    if let Some(parent) = dest.parent()
        && let Err(err) = fs::create_dir_all(parent)
    {
        return Outcome::Failed(format!("cannot create {}: {err}", parent.display()));
    }
    match git::clone(url, dest).await {
        Ok(()) => Outcome::Cloned,
        Err(err) => Outcome::Failed(err.to_string()),
    }
}

fn is_empty_dir(dir: &Path) -> io::Result<bool> {
    Ok(fs::read_dir(dir)?.next().is_none())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::tests::bare_repo;
    use std::path::PathBuf;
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
        let results = clone_missing(&entries, CloneProtocol::Ssh, |done, total, _| {
            progress.push((done, total));
        })
        .await;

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
    }

    #[tokio::test]
    async fn file_in_the_way_is_skipped() {
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("p"), "x").unwrap();
        let results = clone_missing(
            &[not_cloned(tmp.path(), "p", "unused")],
            CloneProtocol::Ssh,
            |_, _, _| {},
        )
        .await;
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
        let results = clone_missing(&entries, CloneProtocol::Ssh, |_, _, _| {
            panic!("no callback expected")
        })
        .await;
        assert!(results.is_empty());
    }
}
