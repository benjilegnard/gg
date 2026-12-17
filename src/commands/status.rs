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
    path::PathBuf,
    process::ExitCode,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::{
    config::LoadedConfig,
    engine::{self, Finished},
    filter::Filter,
    git::RepoStatus,
    local::{self, LocalState},
    workspace::{self, EntryState},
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
) -> anyhow::Result<ExitCode> {
    let ws = super::open_workspace(loaded, refresh, filter).await?;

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

    Ok(if report.stopped == Some(engine::Stop::Interrupted) {
        ExitCode::from(130)
    } else if counts.failed > 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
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
            (EntryState::Cloned(_), Some(Ok(state))) => {
                let status = &state.status;
                let (age, summary) = match &state.last_commit {
                    Some(commit) => {
                        let time = UNIX_EPOCH + Duration::from_secs(commit.time.max(0) as u64);
                        let age = now.duration_since(time).unwrap_or_default();
                        (short_age(age), commit.summary.clone())
                    }
                    None => (String::new(), "(no commits)".to_string()),
                };
                Row {
                    marker: "●",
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
            (EntryState::Cloned(_), Some(Err(err))) => Row {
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
    use crate::gitlab::Project;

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
        let mut empty = Counts::default();
        empty.add(&EntryState::LocalOnly, None);
        assert_eq!(empty.summary(), "0 cloned, 0 not cloned, 1 not on GitLab");
    }
}
