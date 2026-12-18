//! `gg status`: compact table of the GitLab projects mapped to local
//! repositories, with the local git state of cloned ones.
//!
//! ```text
//!   PROJECT          BRANCH   SYNC   CHANGES  LAST COMMIT
//! ● api-gateway      develop  ↓2     ✚1       3d  Fix token refresh
//! ● auth-service     main     ✓               2h  Bump deps
//! ○ admin-portal                                  (not cloned)
//! ```

use std::{
    io::{self, IsTerminal, Write},
    path::Path,
    process::ExitCode,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use serde::Serialize;

use crate::{
    cli::OutputFormat,
    config::LoadedConfig,
    filter::Filter,
    git::RepoStatus,
    local::{LocalState, StateSlot},
    workspace::{self, EntryState, Workspace},
};

/// Long branch names are cut, so that they do not widen the whole column.
const MAX_BRANCH_WIDTH: usize = 30;
/// On narrow terminals, the branch column shrinks down to this width to leave
/// room for the last column.
const MIN_BRANCH_WIDTH: usize = 12;
/// Room wanted for the last column (age and summary).
const LAST_COLUMN_ROOM: usize = 20;

pub async fn run(
    loaded: &LoadedConfig,
    refresh: bool,
    filter: &Filter,
    output: OutputFormat,
) -> anyhow::Result<ExitCode> {
    let (ws, states) = super::open_workspace(loaded, refresh, filter).await?;
    let (states, stopped) = match states {
        Some(states) => (states, None),
        None => super::read_states(&ws.entries, loaded.config.run.timeout()).await,
    };

    if output == OutputFormat::Json {
        let json = StatusJson::new(&ws, &states);
        let code = super::exit_code(stopped, json.summary.failed > 0);
        super::print_json(&json)?;
        return Ok(code);
    }

    let group_folder = workspace::group_folder(&ws.group.full_path);
    let prefix = format!("{group_folder}/");
    let now = SystemTime::now();
    let mut counts = Counts::default();
    let rows: Vec<Row> = ws
        .entries
        .iter()
        .zip(&states)
        .map(|(entry, state)| {
            let path = entry
                .relative_path
                .strip_prefix(&prefix)
                .unwrap_or(&entry.relative_path);
            counts.add(&entry.state, state.as_ref());
            Row::new(path, &entry.state, state.as_ref(), now)
        })
        .collect();

    let width = io::stdout()
        .is_terminal()
        .then(|| ratatui::crossterm::terminal::size().ok())
        .flatten()
        .map(|(columns, _)| usize::from(columns));
    let mut footer = format!(
        "{} ({}): {}",
        ws.group.full_path,
        ws.root.join(group_folder).display(),
        counts.summary()
    );
    if ws.filtered_out > 0 {
        footer.push_str(&format!(" ({} filtered out)", ws.filtered_out));
    }
    let printed = (|| -> io::Result<()> {
        let mut out = io::BufWriter::new(io::stdout().lock());
        write_table(&mut out, &rows, width)?;
        writeln!(out, "\n{footer}")?;
        if counts.failed > 0 {
            writeln!(out, "{} repositories could not be read.", counts.failed)?;
        }
        out.flush()
    })();
    match printed {
        // `gg status | head`: stop quietly.
        Err(err) if err.kind() == io::ErrorKind::BrokenPipe => return Ok(ExitCode::SUCCESS),
        result => result?,
    }
    super::print_cache_note(&ws);

    Ok(super::exit_code(stopped, counts.failed > 0))
}

/// `gg status --output json`.
#[derive(Serialize)]
struct StatusJson<'a> {
    workspace: super::WorkspaceJson,
    repositories: Vec<RepositoryJson<'a>>,
    summary: SummaryJson,
}

#[derive(Serialize)]
struct RepositoryJson<'a> {
    /// Relative to the root group folder.
    path: &'a str,
    dir: &'a Path,
    /// `cloned`, `not_cloned` or `local_only`.
    state: &'static str,
    /// GitLab project, `null` for local-only folders.
    project: Option<super::ProjectJson<'a>>,
    /// Local git state, `null` when not on disk or not readable.
    local: Option<LocalJson<'a>>,
    /// Why the local state could not be read.
    error: Option<&'a str>,
}

#[derive(Serialize)]
struct LocalJson<'a> {
    /// `null` when HEAD is detached.
    branch: Option<&'a str>,
    upstream: Option<&'a str>,
    /// `null` without upstream or when it is gone.
    ahead: Option<u32>,
    behind: Option<u32>,
    /// Changed tracked files.
    changes: u32,
    last_commit: Option<CommitJson<'a>>,
}

#[derive(Serialize)]
struct CommitJson<'a> {
    id: &'a str,
    summary: &'a str,
    author: &'a str,
    /// Seconds since the Unix epoch.
    time: i64,
}

#[derive(Serialize)]
struct SummaryJson {
    cloned: usize,
    not_cloned: usize,
    local_only: usize,
    behind: usize,
    ahead: usize,
    with_changes: usize,
    failed: usize,
}

impl<'a> StatusJson<'a> {
    fn new(ws: &'a Workspace, states: &'a [StateSlot]) -> StatusJson<'a> {
        let workspace = super::WorkspaceJson::new(ws);
        let mut counts = Counts::default();
        let repositories = ws
            .entries
            .iter()
            .zip(states)
            .map(|(entry, state)| {
                counts.add(&entry.state, state.as_ref());
                let (state_name, project) = match &entry.state {
                    EntryState::Cloned(p) => ("cloned", Some(super::ProjectJson::new(p))),
                    EntryState::NotCloned(p) => ("not_cloned", Some(super::ProjectJson::new(p))),
                    EntryState::LocalOnly => ("local_only", None),
                };
                let (local, error) = match state {
                    Some(Ok(state)) => (Some(LocalJson::new(state)), None),
                    Some(Err(err)) => (None, Some(err.as_str())),
                    None => (None, None),
                };
                RepositoryJson {
                    path: workspace.relative(ws, &entry.relative_path),
                    dir: &entry.path,
                    state: state_name,
                    project,
                    local,
                    error,
                }
            })
            .collect();
        StatusJson {
            workspace,
            repositories,
            summary: SummaryJson {
                cloned: counts.cloned,
                not_cloned: counts.not_cloned,
                local_only: counts.local_only,
                behind: counts.behind,
                ahead: counts.ahead,
                with_changes: counts.dirty,
                failed: counts.failed,
            },
        }
    }
}

impl<'a> LocalJson<'a> {
    fn new(state: &'a LocalState) -> LocalJson<'a> {
        let status = &state.status;
        LocalJson {
            branch: status.branch.as_deref(),
            upstream: status.upstream.as_deref(),
            ahead: status.ahead_behind.map(|(ahead, _)| ahead),
            behind: status.ahead_behind.map(|(_, behind)| behind),
            changes: status.changes,
            last_commit: state.last_commit.as_ref().map(|c| CommitJson {
                id: &c.short_id,
                summary: &c.summary,
                author: &c.author,
                time: c.time,
            }),
        }
    }
}

/// One table line. Notes (not cloned, errors) go in the last column, which is
/// the only one cut to the terminal width.
#[derive(Debug, Default, PartialEq, Eq)]
struct Row {
    marker: &'static str,
    path: String,
    branch: String,
    sync: String,
    changes: String,
    age: String,
    summary: String,
}

impl Row {
    fn new(
        path: &str,
        entry: &EntryState,
        state: Option<&Result<LocalState, String>>,
        now: SystemTime,
    ) -> Row {
        let path = path.to_string();
        match (entry, state) {
            (EntryState::Cloned(_) | EntryState::LocalOnly, Some(Ok(state))) => {
                let local_only = matches!(entry, EntryState::LocalOnly);
                let status = &state.status;
                let (age, summary) = match &state.last_commit {
                    Some(commit) => {
                        let time = UNIX_EPOCH + Duration::from_secs(commit.time.max(0) as u64);
                        let age = now.duration_since(time).unwrap_or_default();
                        (short_age(age), commit.summary.clone())
                    }
                    None => (String::new(), "(no commits)".to_string()),
                };
                let summary = if local_only {
                    format!("(not on GitLab) {summary}")
                } else {
                    summary
                };
                Row {
                    marker: if local_only { "?" } else { "●" },
                    path,
                    branch: status.branch.as_deref().unwrap_or("(detached)").into(),
                    sync: sync(status),
                    changes: if status.is_dirty() {
                        format!("✚{}", status.changes)
                    } else {
                        String::new()
                    },
                    age,
                    summary,
                }
            }
            (EntryState::Cloned(_) | EntryState::LocalOnly, Some(Err(err))) => Row {
                marker: "✗",
                path,
                summary: err.clone(),
                ..Row::default()
            },
            // Not read: run interrupted.
            (EntryState::Cloned(_), None) => Row {
                marker: "●",
                path,
                summary: "(not read)".into(),
                ..Row::default()
            },
            (EntryState::NotCloned(_), _) => Row {
                marker: "○",
                path,
                summary: "(not cloned)".into(),
                ..Row::default()
            },
            (EntryState::LocalOnly, _) => Row {
                marker: "?",
                path,
                summary: "(not on GitLab)".into(),
                ..Row::default()
            },
        }
    }
}

/// Behind / ahead of the upstream. `✓` when up to date and clean.
fn sync(status: &RepoStatus) -> String {
    match (&status.branch, &status.upstream, status.ahead_behind) {
        (None, _, _) => String::new(),
        (Some(_), None, _) => "no upstream".into(),
        (Some(_), Some(_), None) => "gone".into(),
        (Some(_), Some(_), Some((0, 0))) if !status.is_dirty() => "✓".into(),
        (Some(_), Some(_), Some((ahead, behind))) => {
            let mut parts = Vec::new();
            if behind > 0 {
                parts.push(format!("↓{behind}"));
            }
            if ahead > 0 {
                parts.push(format!("↑{ahead}"));
            }
            parts.join(" ")
        }
    }
}

/// `now`, `12m`, `3h`, `5d`, `4mo`, `2y`.
fn short_age(age: Duration) -> String {
    let minutes = age.as_secs() / 60;
    let days = minutes / 1440;
    match minutes {
        0 => "now".into(),
        1..60 => format!("{minutes}m"),
        60..1440 => format!("{}h", minutes / 60),
        _ if days < 60 => format!("{days}d"),
        _ if days < 365 => format!("{}mo", days / 30),
        _ => format!("{}y", days / 365),
    }
}

/// Cut `text` to `width` display columns, with `…` when cut.
fn truncate(text: &str, width: usize) -> String {
    if text.width() <= width {
        return text.to_string();
    }
    let mut out = String::new();
    let mut used = 0;
    for c in text.chars() {
        let w = c.width().unwrap_or(0);
        if used + w + 1 > width {
            break;
        }
        used += w;
        out.push(c);
    }
    out.push('…');
    out
}

fn pad(text: &str, width: usize) -> String {
    format!("{text}{}", " ".repeat(width.saturating_sub(text.width())))
}

/// Aligned columns, empty columns dropped, last column cut to `width`
/// (terminal columns, `None` when not a terminal).
fn write_table(out: &mut impl Write, rows: &[Row], width: Option<usize>) -> io::Result<()> {
    if rows.is_empty() {
        return Ok(());
    }
    type Field = fn(&Row) -> &str;
    let columns: [(&str, Field); 5] = [
        ("PROJECT", |r| &r.path),
        ("BRANCH", |r| &r.branch),
        ("SYNC", |r| &r.sync),
        ("CHANGES", |r| &r.changes),
        ("LAST COMMIT", |r| &r.age),
    ];
    // Keep a column if any row has a value; the last one also holds notes.
    let mut columns: Vec<(&str, Field, usize)> = columns
        .into_iter()
        .enumerate()
        .filter(|(i, (_, field))| *i == 0 || *i == 4 || rows.iter().any(|r| !field(r).is_empty()))
        .map(|(_, (title, field))| {
            let content = rows.iter().map(|r| field(r).width()).max().unwrap_or(0);
            (title, field, content.max(title.width()))
        })
        .collect();
    // Branch column: capped, and shrunk further on narrow terminals.
    if let Some(branch) = columns.iter().position(|(title, _, _)| *title == "BRANCH") {
        let mut limit = MAX_BRANCH_WIDTH;
        if let Some(width) = width {
            let fixed: usize = 2 + columns[..columns.len() - 1]
                .iter()
                .map(|(_, _, w)| w + 2)
                .sum::<usize>();
            let over = (fixed + LAST_COLUMN_ROOM).saturating_sub(width);
            limit = limit.min(columns[branch].2.saturating_sub(over));
        }
        let column = &mut columns[branch];
        column.2 = column
            .2
            .min(limit.max(MIN_BRANCH_WIDTH).max(column.0.width()));
    }
    let (last, aligned) = columns.split_last().expect("at least two columns");
    let age_width = rows.iter().map(|r| r.age.width()).max().unwrap_or(0);

    let mut header = String::from("  ");
    for (title, _, w) in aligned {
        header.push_str(&pad(title, *w + 2));
    }
    header.push_str(last.0);
    writeln!(out, "{}", header.trim_end())?;

    for row in rows {
        let mut line = format!("{} ", row.marker);
        for (_, field, w) in aligned {
            line.push_str(&pad(&truncate(field(row), *w), *w + 2));
        }
        let commit = match (row.age.is_empty(), row.summary.is_empty()) {
            (true, _) => row.summary.clone(),
            (_, true) => row.age.clone(),
            _ => format!("{}  {}", pad(&row.age, age_width), row.summary),
        };
        let line = match width {
            Some(width) => {
                let room = width.saturating_sub(line.width()).max(10);
                format!("{line}{}", truncate(&commit, room))
            }
            None => format!("{line}{commit}"),
        };
        writeln!(out, "{}", line.trim_end())?;
    }
    Ok(())
}

#[derive(Debug, Default)]
struct Counts {
    cloned: usize,
    not_cloned: usize,
    local_only: usize,
    failed: usize,
    behind: usize,
    ahead: usize,
    dirty: usize,
}

impl Counts {
    fn add(&mut self, entry: &EntryState, state: Option<&Result<LocalState, String>>) {
        match entry {
            EntryState::Cloned(_) => self.cloned += 1,
            EntryState::NotCloned(_) => self.not_cloned += 1,
            EntryState::LocalOnly => self.local_only += 1,
        }
        match state {
            // The details are a subset of "cloned".
            Some(Ok(_)) if !matches!(entry, EntryState::Cloned(_)) => {}
            Some(Ok(state)) => {
                let (ahead, behind) = state.status.ahead_behind.unwrap_or_default();
                self.behind += usize::from(behind > 0);
                self.ahead += usize::from(ahead > 0);
                self.dirty += usize::from(state.status.is_dirty());
            }
            Some(Err(_)) => self.failed += 1,
            None => {}
        }
    }

    /// `12 cloned (2 behind, 1 with changes), 3 not cloned, 0 not on GitLab`
    fn summary(&self) -> String {
        let details: Vec<String> = [
            (self.behind, "behind"),
            (self.ahead, "ahead"),
            (self.dirty, "with changes"),
        ]
        .into_iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, label)| format!("{n} {label}"))
        .collect();
        let details = if details.is_empty() {
            String::new()
        } else {
            format!(" ({})", details.join(", "))
        };
        format!(
            "{} cloned{details}, {} not cloned, {} not on GitLab",
            self.cloned, self.not_cloned, self.local_only
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{gitlab::Project, local};

    fn status(upstream: Option<&str>, ab: Option<(u32, u32)>, changes: u32) -> RepoStatus {
        RepoStatus {
            branch: Some("main".into()),
            upstream: upstream.map(String::from),
            ahead_behind: ab,
            changes,
        }
    }

    fn state(status: RepoStatus, summary: &str, time: i64) -> LocalState {
        LocalState {
            status,
            last_commit: Some(local::Commit {
                short_id: "abcd1234".into(),
                summary: summary.into(),
                author: "me".into(),
                time,
            }),
        }
    }

    fn project() -> Box<Project> {
        serde_json::from_value(serde_json::json!({
            "id": 1, "name": "p", "path": "p", "path_with_namespace": "g/p",
            "ssh_url_to_repo": "s", "http_url_to_repo": "h", "web_url": "w"
        }))
        .unwrap()
    }

    #[test]
    fn json_output() {
        use crate::commands::test_support::{project as gitlab_project, workspace};
        let ws = workspace(vec![
            (
                "platform/api",
                EntryState::Cloned(gitlab_project("acme/platform/api", &["java"])),
            ),
            (
                "platform/web",
                EntryState::NotCloned(gitlab_project("acme/platform/web", &[])),
            ),
            ("platform/tool", EntryState::LocalOnly),
        ]);
        let states = vec![
            Some(Ok(state(
                status(Some("origin/main"), Some((1, 2)), 3),
                "Fix",
                1_700_000_000,
            ))),
            None,
            Some(Err("cannot read".to_string())),
        ];
        let json = serde_json::to_value(StatusJson::new(&ws, &states)).unwrap();
        assert_eq!(json["workspace"]["group"], "acme/platform");
        assert_eq!(
            json["repositories"][0],
            serde_json::json!({
                "path": "api", "dir": "/ws/platform/api", "state": "cloned",
                "project": {
                    "id": 7, "name": "api", "path_with_namespace": "acme/platform/api",
                    "default_branch": "main", "web_url": "https://h/x",
                    "ssh_url": "git@h:x.git", "http_url": "https://h/x.git", "topics": ["java"]
                },
                "local": {
                    "branch": "main", "upstream": "origin/main", "ahead": 1, "behind": 2,
                    "changes": 3,
                    "last_commit": {
                        "id": "abcd1234", "summary": "Fix", "author": "me", "time": 1_700_000_000
                    }
                },
                "error": null
            })
        );
        assert_eq!(json["repositories"][1]["state"], "not_cloned");
        assert!(json["repositories"][1]["local"].is_null());
        assert_eq!(json["repositories"][2]["state"], "local_only");
        assert!(json["repositories"][2]["project"].is_null());
        assert_eq!(json["repositories"][2]["error"], "cannot read");
        assert_eq!(
            json["summary"],
            serde_json::json!({
                "cloned": 1, "not_cloned": 1, "local_only": 1, "behind": 1, "ahead": 1,
                "with_changes": 1, "failed": 1
            })
        );
    }

    #[test]
    fn sync_column() {
        let up = Some("origin/main");
        assert_eq!(sync(&status(up, Some((0, 0)), 0)), "✓");
        assert_eq!(sync(&status(up, Some((0, 0)), 2)), "");
        assert_eq!(sync(&status(up, Some((1, 2)), 0)), "↓2 ↑1");
        assert_eq!(sync(&status(None, None, 0)), "no upstream");
        assert_eq!(sync(&status(up, None, 0)), "gone");
        let mut detached = status(None, None, 0);
        detached.branch = None;
        assert_eq!(sync(&detached), "");
    }

    #[test]
    fn short_ages() {
        let min = |m: u64| Duration::from_secs(m * 60);
        assert_eq!(short_age(Duration::from_secs(30)), "now");
        assert_eq!(short_age(min(12)), "12m");
        assert_eq!(short_age(min(3 * 60)), "3h");
        assert_eq!(short_age(min(5 * 1440)), "5d");
        assert_eq!(short_age(min(120 * 1440)), "4mo");
        assert_eq!(short_age(min(800 * 1440)), "2y");
    }

    #[test]
    fn truncates_by_display_width() {
        assert_eq!(truncate("short", 10), "short");
        assert_eq!(truncate("feature/very-long", 10), "feature/v…");
        assert_eq!(truncate("日本語のブランチ", 7), "日本語…");
    }

    fn render(rows: &[Row], width: Option<usize>) -> String {
        let mut out = Vec::new();
        write_table(&mut out, rows, width).unwrap();
        String::from_utf8(out).unwrap()
    }

    fn sample_rows() -> Vec<Row> {
        let now = UNIX_EPOCH + Duration::from_secs(10 * 86_400);
        let up = Some("origin/main");
        let behind = Ok(state(
            status(up, Some((0, 2)), 1),
            "Fix token refresh",
            7 * 86_400,
        ));
        let clean = Ok(state(
            status(up, Some((0, 0)), 0),
            "Bump deps",
            10 * 86_400 - 7200,
        ));
        let failed = Err("cannot read".to_string());
        let local_only = Ok(state(status(up, Some((0, 0)), 1), "Script", 7 * 86_400));
        vec![
            Row::new(
                "api-gateway",
                &EntryState::Cloned(project()),
                Some(&behind),
                now,
            ),
            Row::new("auth", &EntryState::Cloned(project()), Some(&clean), now),
            Row::new("broken", &EntryState::Cloned(project()), Some(&failed), now),
            Row::new("admin-portal", &EntryState::NotCloned(project()), None, now),
            Row::new("old", &EntryState::LocalOnly, None, now),
            Row::new("tool", &EntryState::LocalOnly, Some(&local_only), now),
        ]
    }

    #[test]
    fn renders_aligned_table() {
        let expected = [
            "  PROJECT       BRANCH  SYNC  CHANGES  LAST COMMIT",
            "● api-gateway   main    ↓2    ✚1       3d  Fix token refresh",
            "● auth          main    ✓              2h  Bump deps",
            "✗ broken                               cannot read",
            "○ admin-portal                         (not cloned)",
            "? old                                  (not on GitLab)",
            "? tool          main          ✚1       3d  (not on GitLab) Script",
            "",
        ]
        .join("\n");
        assert_eq!(render(&sample_rows(), None), expected);
    }

    #[test]
    fn cuts_last_column_to_terminal_width() {
        let table = render(&sample_rows(), Some(50));
        for line in table.lines() {
            assert!(line.width() <= 50, "{line:?}");
        }
        assert!(table.contains("3d  Fix to…"), "{table}");
    }

    #[test]
    fn long_branches_are_cut_and_shrink_on_narrow_terminals() {
        let now = UNIX_EPOCH;
        let mut long = status(Some("origin/x"), Some((0, 0)), 0);
        long.branch = Some("feature/JIRA-4242-rework-the-whole-login-page".into());
        let long = Ok(state(long, "Rework login", 0));
        let rows = [Row::new(
            "web",
            &EntryState::Cloned(project()),
            Some(&long),
            now,
        )];

        let wide = render(&rows, None);
        assert!(wide.contains("feature/JIRA-4242-rework-the-…  ✓"), "{wide}");
        let narrow = render(&rows, Some(50));
        assert!(narrow.contains("feature/JIR…  ✓"), "{narrow}");
        for line in narrow.lines() {
            assert!(line.width() <= 50, "{line:?}");
        }
    }

    #[test]
    fn drops_empty_columns() {
        let now = UNIX_EPOCH;
        let rows = [
            Row::new("a", &EntryState::NotCloned(project()), None, now),
            Row::new("b", &EntryState::NotCloned(project()), None, now),
        ];
        assert_eq!(
            render(&rows, None),
            "  PROJECT  LAST COMMIT\n○ a        (not cloned)\n○ b        (not cloned)\n"
        );
    }

    #[test]
    fn summary_counts() {
        let mut counts = Counts::default();
        let up = Some("origin/main");
        let behind = Ok(state(status(up, Some((0, 2)), 1), "x", 0));
        let ahead = Ok(state(status(up, Some((1, 0)), 0), "x", 0));
        counts.add(&EntryState::Cloned(project()), Some(&behind));
        counts.add(&EntryState::Cloned(project()), Some(&ahead));
        counts.add(&EntryState::NotCloned(project()), None);
        assert_eq!(
            counts.summary(),
            "2 cloned (1 behind, 1 ahead, 1 with changes), 1 not cloned, 0 not on GitLab"
        );
        // Local-only repositories are not part of the "cloned" details.
        counts.add(&EntryState::LocalOnly, Some(&behind));
        assert!(
            counts
                .summary()
                .starts_with("2 cloned (1 behind, 1 ahead, 1 with changes)")
        );
        let mut empty = Counts::default();
        empty.add(&EntryState::LocalOnly, None);
        assert_eq!(empty.summary(), "0 cloned, 0 not cloned, 1 not on GitLab");
    }
}
