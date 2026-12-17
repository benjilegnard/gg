//! Git operations, by running the `git` binary.
//!
//! Network operations (clone, fetch) shell out to `git` so users' setup keeps
//! working: SSH config and agent, credential helpers, `url.<base>.insteadOf`,
//! proxies, `~/.gitconfig`.
//!
//! Commands never prompt, so parallel runs cannot hang or interleave prompts:
//! - `GIT_TERMINAL_PROMPT=0` and stdin closed: no credential prompt.
//! - SSH runs with `BatchMode=yes` (fails instead of asking for an unknown host
//!   key or a key passphrase), unless the user set their own SSH command
//!   (`GIT_SSH_COMMAND`, `GIT_SSH` or `core.sshCommand`), which is kept as is.
//! - `LC_ALL=C`: messages in English, so failures can be matched for hints.

use std::{io, path::Path, process::Stdio};

use tokio::process::Command;

/// SSH command used when the user has none: never prompt.
const BATCH_SSH_COMMAND: &str = "ssh -o BatchMode=yes";

#[derive(Debug, thiserror::Error)]
pub enum GitError {
    #[error("git not found in PATH: install git to use this command")]
    NotInstalled,
    #[error("cannot run git")]
    Spawn(#[source] io::Error),
    #[error("{message}{}", hint.map(|h| format!(" (hint: {h})")).unwrap_or_default())]
    Failed {
        message: String,
        hint: Option<&'static str>,
    },
}

/// A `git` command: no prompts, English messages, killed if dropped.
fn git() -> Command {
    let mut command = Command::new("git");
    command
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .kill_on_drop(true);
    command
}

/// A `git` command for network operations in `dir` (or the current directory):
/// also makes SSH non-interactive when the user has no SSH command of their own.
async fn network_git(dir: Option<&Path>) -> Command {
    let configured = configured_ssh_command(dir).await;
    let mut command = git();
    if let Some(dir) = dir {
        command.arg("-C").arg(dir);
    }
    let env = |name| std::env::var_os(name).filter(|v| !v.is_empty()).is_some();
    if let Some(ssh) =
        ssh_command_override(env("GIT_SSH_COMMAND"), env("GIT_SSH"), configured.is_some())
    {
        command.env("GIT_SSH_COMMAND", ssh);
    }
    command
}

/// `core.sshCommand` as seen from `dir` (repo, global and system config).
async fn configured_ssh_command(dir: Option<&Path>) -> Option<String> {
    let mut command = git();
    if let Some(dir) = dir {
        command.arg("-C").arg(dir);
    }
    let output = command
        .args(["config", "--get", "core.sshCommand"])
        .output()
        .await
        .ok()?;
    let value = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (output.status.success() && !value.is_empty()).then_some(value)
}

/// SSH command to set, `None` when the user already chose one.
fn ssh_command_override(
    has_git_ssh_command: bool,
    has_git_ssh: bool,
    has_core_ssh_command: bool,
) -> Option<&'static str> {
    (!has_git_ssh_command && !has_git_ssh && !has_core_ssh_command).then_some(BATCH_SSH_COMMAND)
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
    let output = network_git(None)
        .await
        .args(["clone", "--quiet", "--", url])
        .arg(dest)
        .stdout(Stdio::null())
        .output()
        .await
        .map_err(spawn_error)?;
    check(&output)
}

/// `git fetch` of the default remote, in the repository at `repo`.
// Used by `gg pull` (next roadmap item).
#[allow(dead_code)]
pub async fn fetch(repo: &Path) -> Result<(), GitError> {
    tracing::debug!(repo = %repo.display(), "git fetch");
    let output = network_git(Some(repo))
        .await
        .args(["fetch", "--quiet"])
        .stdout(Stdio::null())
        .output()
        .await
        .map_err(spawn_error)?;
    check(&output)
}

fn check(output: &std::process::Output) -> Result<(), GitError> {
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
/// some, otherwise all lines, joined and truncated. The hint is matched on the
/// whole stderr (SSH errors are not `fatal:` lines).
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
    GitError::Failed {
        message,
        hint: hint(&stderr),
    }
}

/// A hint for common authentication / network failures.
fn hint(stderr: &str) -> Option<&'static str> {
    const HINTS: &[(&str, &str)] = &[
        (
            "Host key verification failed",
            "unknown SSH host key: connect once with `ssh -T git@<host>` to accept it",
        ),
        (
            "Permission denied (publickey",
            "SSH key refused: load it in your agent (`ssh-add`) and check it is added to your GitLab account",
        ),
        (
            "passphrase",
            "SSH key passphrase needed: load the key in your agent (`ssh-add`)",
        ),
        (
            "terminal prompts disabled",
            "HTTPS credentials needed: configure a credential helper, or use `[clone] protocol = \"ssh\"`",
        ),
        (
            "Authentication failed",
            "HTTPS credentials refused: check your credential helper / token",
        ),
        (
            "Could not resolve host",
            "host not found: check the network, VPN or proxy settings",
        ),
        (
            "Connection timed out",
            "connection timed out: check the network, VPN or proxy settings",
        ),
    ];
    HINTS
        .iter()
        .find(|(pattern, _)| stderr.contains(pattern))
        .map(|(_, hint)| *hint)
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
        let GitError::Failed { message, .. } = err else {
            panic!("unexpected error: {err:?}");
        };
        assert!(message.starts_with("fatal:"), "{message}");
        assert!(!dest.exists());
    }

    #[test]
    fn summarizes_stderr() {
        let msg = |s: &str| match failed(s.as_bytes()) {
            GitError::Failed { message, .. } => message,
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

    #[test]
    fn hints_for_common_failures() {
        let hint_of = |s: &str| match failed(s.as_bytes()) {
            GitError::Failed { hint, .. } => hint,
            other => panic!("{other:?}"),
        };
        let host_key =
            "Host key verification failed.\nfatal: Could not read from remote repository.\n";
        assert!(hint_of(host_key).unwrap().contains("ssh -T"));
        let denied = "git@gitlab.com: Permission denied (publickey).\nfatal: Could not read from remote repository.\n";
        assert!(hint_of(denied).unwrap().contains("ssh-add"));
        let https = "fatal: could not read Username for 'https://x': terminal prompts disabled\n";
        assert!(hint_of(https).unwrap().contains("credential helper"));
        assert_eq!(hint_of("fatal: repository 'x' does not exist\n"), None);

        let err = failed(host_key.as_bytes()).to_string();
        assert_eq!(
            err,
            "fatal: Could not read from remote repository. (hint: unknown SSH host key: \
             connect once with `ssh -T git@<host>` to accept it)"
        );
    }

    #[test]
    fn keeps_user_ssh_command() {
        assert_eq!(
            ssh_command_override(false, false, false),
            Some(BATCH_SSH_COMMAND)
        );
        assert_eq!(ssh_command_override(true, false, false), None);
        assert_eq!(ssh_command_override(false, true, false), None);
        assert_eq!(ssh_command_override(false, false, true), None);
    }

    #[tokio::test]
    async fn reads_core_ssh_command_from_repo_config() {
        let tmp = TempDir::new().unwrap();
        let bare = bare_repo(tmp.path(), "r");
        assert_eq!(
            configured_ssh_command(Some(&bare))
                .await
                .filter(|c| c == "my-ssh"),
            None
        );
        let status = StdCommand::new("git")
            .args(["config", "core.sshCommand", "my-ssh"])
            .current_dir(&bare)
            .status()
            .unwrap();
        assert!(status.success());
        assert_eq!(
            configured_ssh_command(Some(&bare)).await.as_deref(),
            Some("my-ssh")
        );
    }

    #[tokio::test]
    async fn fetches_new_commits() {
        let tmp = TempDir::new().unwrap();
        let bare = bare_repo(tmp.path(), "r");
        let clone_dir = tmp.path().join("clone");
        clone(bare.to_str().unwrap(), &clone_dir).await.unwrap();

        // Push a new commit to the bare repo from another clone.
        let other = tmp.path().join("other");
        clone(bare.to_str().unwrap(), &other).await.unwrap();
        let git_in = |dir: &Path, args: &[&str]| {
            let out = StdCommand::new("git")
                .args(args)
                .current_dir(dir)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {out:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        std::fs::write(other.join("NEW"), "x").unwrap();
        git_in(&other, &["add", "NEW"]);
        git_in(&other, &["commit", "--quiet", "-m", "new"]);
        git_in(&other, &["push", "--quiet"]);
        let pushed = git_in(&other, &["rev-parse", "HEAD"]);

        fetch(&clone_dir).await.unwrap();
        assert_eq!(git_in(&clone_dir, &["rev-parse", "@{upstream}"]), pushed);
    }

    #[tokio::test]
    async fn fetch_outside_a_repository_fails() {
        let tmp = TempDir::new().unwrap();
        let err = fetch(tmp.path()).await.unwrap_err();
        assert!(err.to_string().contains("not a git repository"), "{err}");
    }
}
