//! Git operations, by running the `git` binary.
//!
//! Network operations shell out to `git` so users' SSH keys, credential
//! helpers, proxies and `~/.gitconfig` keep working.

use std::{io, path::Path, process::Stdio};

use tokio::process::Command;

#[derive(Debug, thiserror::Error)]
pub enum GitError {
    #[error("git not found in PATH: install git to use this command")]
    NotInstalled,
    #[error("cannot run git")]
    Spawn(#[source] io::Error),
    #[error("{message}")]
    Failed { message: String },
}

/// A `git` command: no prompts (credentials, terminal), killed if dropped.
fn git() -> Command {
    let mut command = Command::new("git");
    command
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .kill_on_drop(true);
    command
}

/// Check that `git` can run, returns its version line.
pub async fn version() -> Result<String, GitError> {
    let output = git().arg("--version").output().await.map_err(spawn_error)?;
    if !output.status.success() {
        return Err(failed(&output.stderr));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// `git clone <url> <dest>`. Git removes `dest` again if it created it and the
/// clone fails.
pub async fn clone(url: &str, dest: &Path) -> Result<(), GitError> {
    tracing::debug!(url, dest = %dest.display(), "git clone");
    let output = git()
        .args(["clone", "--quiet", "--", url])
        .arg(dest)
        .stdout(Stdio::null())
        .output()
        .await
        .map_err(spawn_error)?;
    if output.status.success() {
        Ok(())
    } else {
        Err(failed(&output.stderr))
    }
}

fn spawn_error(err: io::Error) -> GitError {
    if err.kind() == io::ErrorKind::NotFound {
        GitError::NotInstalled
    } else {
        GitError::Spawn(err)
    }
}

/// Short message from git's stderr: `fatal:` / `error:` lines when there are
/// some, otherwise all lines, joined and truncated.
fn failed(stderr: &[u8]) -> GitError {
    let stderr = String::from_utf8_lossy(stderr);
    let lines: Vec<&str> = stderr
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let important: Vec<&str> = lines
        .iter()
        .copied()
        .filter(|l| l.starts_with("fatal:") || l.starts_with("error:"))
        .collect();
    let mut message = if important.is_empty() {
        lines
    } else {
        important
    }
    .join(" / ");
    if let Some((cut, _)) = message.char_indices().nth(300) {
        message.truncate(cut);
        message.push_str("...");
    }
    if message.is_empty() {
        message = "git failed without error message".to_string();
    }
    GitError::Failed { message }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::process::Command as StdCommand;
    use tempfile::TempDir;

    /// Create a bare repository with one commit, returns its path.
    pub fn bare_repo(dir: &Path, name: &str) -> std::path::PathBuf {
        let work = dir.join(format!("{name}-work"));
        let bare = dir.join(format!("{name}.git"));
        let run = |args: &[&str], cwd: &Path| {
            let status = StdCommand::new("git")
                .args(args)
                .current_dir(cwd)
                // Ignore the developer's config (commit signing, hooks...).
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .output()
                .unwrap();
            assert!(status.status.success(), "git {args:?}: {status:?}");
        };
        std::fs::create_dir_all(&work).unwrap();
        run(&["init", "--quiet"], &work);
        std::fs::write(work.join("README"), "hello").unwrap();
        run(&["add", "README"], &work);
        run(&["commit", "--quiet", "-m", "init"], &work);
        run(
            &[
                "clone",
                "--quiet",
                "--bare",
                work.to_str().unwrap(),
                bare.to_str().unwrap(),
            ],
            dir,
        );
        bare
    }

    #[tokio::test]
    async fn reports_version() {
        assert!(version().await.unwrap().starts_with("git version"));
    }

    #[tokio::test]
    async fn clones_a_repository() {
        let tmp = TempDir::new().unwrap();
        let bare = bare_repo(tmp.path(), "repo");
        let dest = tmp.path().join("out/repo");
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        clone(bare.to_str().unwrap(), &dest).await.unwrap();
        assert!(dest.join(".git").is_dir());
        assert!(dest.join("README").is_file());
    }

    #[tokio::test]
    async fn clone_failure_has_a_short_message() {
        let tmp = TempDir::new().unwrap();
        let dest = tmp.path().join("repo");
        let err = clone(tmp.path().join("missing.git").to_str().unwrap(), &dest)
            .await
            .unwrap_err();
        let GitError::Failed { message } = err else {
            panic!("unexpected error: {err:?}");
        };
        assert!(message.starts_with("fatal:"), "{message}");
        assert!(!dest.exists());
    }

    #[test]
    fn summarizes_stderr() {
        let msg = |s: &str| match failed(s.as_bytes()) {
            GitError::Failed { message } => message,
            other => panic!("{other:?}"),
        };
        assert_eq!(
            msg("Cloning into 'x'...\nfatal: repository not found\n"),
            "fatal: repository not found"
        );
        assert_eq!(msg("warning: a\nsomething\n"), "warning: a / something");
        assert_eq!(msg(""), "git failed without error message");
        assert_eq!(msg(&"x".repeat(400)).len(), 303);
    }
}
