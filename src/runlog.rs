//! Per-repository log files of `gg run`: one folder per run in
//! `$XDG_STATE_HOME/gg/logs/` (or `~/.local/state/gg/logs/`), named
//! `YYYYMMDD-HHMMSS` (local time), one `<repo path>.log` per repository, and a
//! `latest` link to the last run. Only the last `[run] keep_logs` runs are
//! kept. Folders are `0700` and files `0600` on Unix (output may contain
//! secrets).

use std::{
    fs::{self, File},
    io::{self, BufWriter, Write},
    path::{Path, PathBuf},
};

use crate::cache::create_private_dir;

/// `$XDG_STATE_HOME/gg/logs`, or `~/.local/state/gg/logs`.
pub fn default_root() -> Option<PathBuf> {
    let non_empty = |var| std::env::var_os(var).filter(|v| !v.is_empty());
    non_empty("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| non_empty("HOME").map(|home| PathBuf::from(home).join(".local/state")))
        .map(|dir| dir.join("gg").join("logs"))
}

/// The log folder of one run.
#[derive(Debug, Clone)]
pub struct RunLogs {
    dir: PathBuf,
}

impl RunLogs {
    /// Create the folder of a new run in `root`, point `latest` to it, and
    /// remove older runs beyond `keep` (this one included).
    pub fn create(root: &Path, keep: usize, now: &jiff::ZonedDateTime) -> io::Result<RunLogs> {
        create_private_dir(root)?;
        let base = now.strftime("%Y%m%d-%H%M%S").to_string();
        let mut dir = root.join(&base);
        let mut n = 1;
        // Two runs in the same second.
        loop {
            match create_new_private_dir(&dir) {
                Ok(()) => break,
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                    n += 1;
                    dir = root.join(format!("{base}-{n}"));
                }
                Err(err) => return Err(err),
            }
        }
        if let Err(err) = point_latest(root, &dir) {
            tracing::debug!(error = %err, "cannot update the latest logs link");
        }
        prune(root, keep);
        Ok(RunLogs { dir })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Log file of a repository (workspace relative path, e.g.
    /// `platform/backend/api`): `<run>/platform/backend/api.log`.
    pub fn path(&self, relative_path: &str) -> PathBuf {
        self.dir.join(format!("{relative_path}.log"))
    }
}

/// Run folder names: `YYYYMMDD-HHMMSS` with an optional `-N`.
fn is_run_dir(name: &str) -> bool {
    let (stamp, suffix) = match name.get(15..) {
        Some(rest) => (&name[..15], rest),
        None => return false,
    };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    stamp.as_bytes()[8] == b'-'
        && digits(&stamp[..8])
        && digits(&stamp[9..])
        && (suffix.is_empty() || suffix.strip_prefix('-').is_some_and(digits))
}

/// Keep the `keep` most recent run folders (other files and folders are not
/// touched).
fn prune(root: &Path, keep: usize) {
    let Ok(read) = fs::read_dir(root) else {
        return;
    };
    let mut runs: Vec<(String, PathBuf)> = read
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            is_run_dir(&name).then(|| (name, e.path()))
        })
        .collect();
    // Same second: `-2` after the plain name, `-10` after `-9`.
    runs.sort_by_key(|(name, _)| {
        let (stamp, n) = name.split_at(15);
        (
            stamp.to_string(),
            n.trim_start_matches('-').parse::<u32>().unwrap_or(1),
        )
    });
    let remove = runs.len().saturating_sub(keep);
    for (_, path) in runs.into_iter().take(remove) {
        if let Err(err) = fs::remove_dir_all(&path) {
            tracing::warn!("cannot remove old logs {}: {err}", path.display());
        }
    }
}

fn create_new_private_dir(dir: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
}

/// `latest` → the run folder (relative link), replaced atomically.
#[cfg(unix)]
fn point_latest(root: &Path, dir: &Path) -> io::Result<()> {
    let target = dir.file_name().map(PathBuf::from).unwrap_or_default();
    let tmp = root.join(format!(".latest.{}", std::process::id()));
    let _ = fs::remove_file(&tmp);
    std::os::unix::fs::symlink(&target, &tmp)?;
    fs::rename(&tmp, root.join("latest"))
}

#[cfg(not(unix))]
fn point_latest(_root: &Path, _dir: &Path) -> io::Result<()> {
    Ok(())
}

/// One repository's log file, written as the output arrives.
pub struct RepoLog {
    file: BufWriter<File>,
    error: Option<io::Error>,
    /// The output written so far ends with a newline.
    at_line_start: bool,
}

impl RepoLog {
    /// Create the file (and its folders) with a header (`# ` lines).
    pub fn create(path: &Path, header: &[(&str, &str)]) -> io::Result<RepoLog> {
        if let Some(parent) = path.parent() {
            create_private_dir(parent)?;
        }
        let mut options = fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = BufWriter::new(options.open(path)?);
        for (key, value) in header {
            writeln!(file, "# {key}: {value}")?;
        }
        Ok(RepoLog {
            file,
            error: None,
            at_line_start: true,
        })
    }

    /// Append output. The first error is kept (see [`RepoLog::finish`]), later
    /// writes are skipped.
    pub fn write(&mut self, chunk: &[u8]) {
        if chunk.is_empty() || self.error.is_some() {
            return;
        }
        match self.file.write_all(chunk) {
            Ok(()) => self.at_line_start = chunk.ends_with(b"\n"),
            Err(err) => self.error = Some(err),
        }
    }

    /// Write the last line (`exit 1 after 1.2s`) and flush.
    pub fn finish(mut self, line: &str) -> io::Result<()> {
        if let Some(err) = self.error.take() {
            return Err(err);
        }
        let newline = if self.at_line_start { "" } else { "\n" };
        writeln!(self.file, "{newline}# {line}")?;
        self.file.flush()
    }
}

/// Add a last line to an existing log (e.g. after a timeout dropped the task).
pub fn append_line(path: &Path, line: &str) -> io::Result<()> {
    let mut file = fs::OpenOptions::new().append(true).open(path)?;
    writeln!(file, "\n# {line}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn at(stamp: &str) -> jiff::ZonedDateTime {
        format!("{stamp}[UTC]").parse().unwrap()
    }

    fn names(root: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(root)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn run_dir_names() {
        assert!(is_run_dir("20261218-104203"));
        assert!(is_run_dir("20261218-104203-12"));
        assert!(!is_run_dir("latest"));
        assert!(!is_run_dir("20261218-1042"));
        assert!(!is_run_dir("20261218-104203-"));
        assert!(!is_run_dir("2026121a-104203"));
        assert!(!is_run_dir("20261218_104203"));
    }

    #[test]
    fn creates_run_dirs_prunes_and_links_latest() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("logs");
        fs::create_dir_all(root.join("notes")).unwrap();
        let first = RunLogs::create(&root, 2, &at("2026-12-18T10:42:03")).unwrap();
        assert!(first.dir().ends_with("20261218-104203"));
        let same_second = RunLogs::create(&root, 2, &at("2026-12-18T10:42:03")).unwrap();
        assert!(same_second.dir().ends_with("20261218-104203-2"));
        let third = RunLogs::create(&root, 2, &at("2026-12-18T11:00:00")).unwrap();
        // Oldest run removed, other folders kept.
        assert_eq!(
            names(&root),
            ["20261218-104203-2", "20261218-110000", "latest", "notes"]
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::read_link(root.join("latest")).unwrap(),
                PathBuf::from("20261218-110000")
            );
            let mode = fs::metadata(third.dir()).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700);
        }
        assert_eq!(
            third.path("platform/backend/api"),
            third.dir().join("platform/backend/api.log")
        );
    }

    #[test]
    fn repo_log_header_output_and_footer() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("run/platform/api.log");
        let mut log =
            RepoLog::create(&path, &[("command", "make"), ("folder", "/ws/api")]).unwrap();
        log.write(b"line 1\n");
        log.write(b"line 2");
        log.finish("exit 2 after 0.1s").unwrap();
        append_line(&path, "note").unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "# command: make\n# folder: /ws/api\nline 1\nline 2\n# exit 2 after 0.1s\n\n# note\n"
        );
        let mut log = RepoLog::create(&path, &[]).unwrap();
        log.write(b"done\n");
        log.finish("ok").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "done\n# ok\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }
}
