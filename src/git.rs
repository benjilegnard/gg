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

/// Shallow / partial clone settings.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CloneOptions {
    /// `--depth`: only the last N commits (and only the default branch, as
    /// git does for shallow clones). `None` for full history.
    pub depth: Option<u32>,
    /// `--filter=<spec>` (partial clone), e.g. `blob:none`: missing objects are
    /// downloaded on demand. Validate with [`validate_filter`].
    pub filter: Option<String>,
}

impl CloneOptions {
    /// Short description for output, e.g. `depth 1, filter blob:none`.
    pub fn describe(&self) -> Option<String> {
        let parts: Vec<String> = self
            .depth
            .map(|d| format!("depth {d}"))
            .into_iter()
            .chain(self.filter.as_ref().map(|f| format!("filter {f}")))
            .collect();
        (!parts.is_empty()).then(|| parts.join(", "))
    }
}

/// Check a `--filter` spec, using the forms git accepts: `blob:none`,
/// `blob:limit=<n>[kmg]`, `tree:<depth>`, `object:type=<type>`,
/// `sparse:oid=<oid>`, `combine:<filter>+<filter>...`.
pub fn validate_filter(spec: &str) -> Result<(), String> {
    fn digits(s: &str) -> bool {
        !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
    }
    fn single(spec: &str) -> bool {
        if spec == "blob:none" {
            return true;
        }
        if let Some(limit) = spec.strip_prefix("blob:limit=") {
            let number = limit.strip_suffix(['k', 'm', 'g']).unwrap_or(limit);
            return digits(number);
        }
        if let Some(depth) = spec.strip_prefix("tree:") {
            return digits(depth);
        }
        if let Some(kind) = spec.strip_prefix("object:type=") {
            return matches!(kind, "blob" | "tree" | "commit" | "tag");
        }
        if let Some(oid) = spec.strip_prefix("sparse:oid=") {
            return !oid.is_empty() && !oid.contains(char::is_whitespace);
        }
        false
    }
    let valid = match spec.strip_prefix("combine:") {
        Some(parts) => !parts.is_empty() && parts.split('+').all(single),
        None => single(spec),
    };
    if valid {
        Ok(())
    } else {
        Err(format!(
            "invalid clone filter {spec:?}: expected blob:none, blob:limit=<size>, \
             tree:<depth>, object:type=<type>, sparse:oid=<oid> or combine:<filter>+<filter>"
        ))
    }
}

/// `git clone <url> <dest>`. Git removes `dest` again if it created it and the
/// clone fails.
pub async fn clone(url: &str, dest: &Path, options: &CloneOptions) -> Result<(), GitError> {
    tracing::debug!(url, dest = %dest.display(), ?options, "git clone");
    let mut command = network_git(None).await;
    command.args(["clone", "--quiet"]);
    if let Some(depth) = options.depth {
        command.arg(format!("--depth={depth}"));
    }
    if let Some(filter) = &options.filter {
        command.arg(format!("--filter={filter}"));
    }
    let output = command
        .arg("--")
        .arg(url)
        .arg(dest)
        .stdout(Stdio::null())
        .output()
        .await
        .map_err(spawn_error)?;
    check(&output)
}

/// Last commit of HEAD: (abbreviated id, unix time, author, summary), `None`
/// on an unborn branch.
pub async fn last_commit(repo: &Path) -> Result<Option<(String, i64, String, String)>, GitError> {
    let head = git()
        .current_dir(repo)
        .args(["rev-parse", "--quiet", "--verify", "HEAD"])
        .output()
        .await
        .map_err(spawn_error)?;
    if !head.status.success() {
        return Ok(None);
    }
    let output = git()
        .current_dir(repo)
        .args(["log", "-1", "--abbrev=8", "--format=%h%x00%ct%x00%an%x00%s"])
        .output()
        .await
        .map_err(spawn_error)?;
    check(&output)?;
    let text = String::from_utf8_lossy(&output.stdout);
    let mut fields = text.trim_end_matches('\n').splitn(4, '\0');
    let mut next = || fields.next().unwrap_or_default().to_string();
    let (id, time, author, summary) = (next(), next(), next(), next());
    Ok(Some((
        id,
        time.parse().unwrap_or_default(),
        author,
        summary,
    )))
}

/// Some tracked file of the working tree matches one of the extended regexes
/// (`git grep -q -I -E`, binary files skipped, stops at the first match).
pub async fn grep_quiet(repo: &Path, patterns: &[String]) -> Result<bool, GitError> {
    let mut command = git();
    command
        .arg("--no-optional-locks")
        .arg("-C")
        .arg(repo)
        .args(["grep", "--quiet", "-I", "--extended-regexp"]);
    for pattern in patterns {
        command.arg("-e").arg(pattern);
    }
    let output = command.arg("--").output().await.map_err(spawn_error)?;
    // Exit code 1: no match.
    if output.status.code() == Some(1) && output.stderr.is_empty() {
        return Ok(false);
    }
    check(&output)?;
    Ok(true)
}

/// Tracked files (`git ls-files`), paths from the repository root.
pub async fn ls_files(repo: &Path) -> Result<Vec<String>, GitError> {
    let output = git()
        .arg("--no-optional-locks")
        .arg("-C")
        .arg(repo)
        .args(["ls-files", "-z"])
        .output()
        .await
        .map_err(spawn_error)?;
    check(&output)?;
    Ok(String::from_utf8_lossy(&output.stdout)
        .split('\0')
        .filter(|path| !path.is_empty())
        .map(String::from)
        .collect())
}

/// `git fetch` of the default remote, in the repository at `repo`.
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

/// Local state of a repository's working copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoStatus {
    /// Checked out branch, `None` when HEAD is detached.
    pub branch: Option<String>,
    /// Upstream branch (e.g. `origin/main`), `None` when not configured.
    pub upstream: Option<String>,
    /// Commits (ahead, behind) the upstream, `None` without upstream or when
    /// the upstream branch is gone.
    pub ahead_behind: Option<(u32, u32)>,
    /// Number of tracked files modified, staged, or in conflict (untracked
    /// files are not counted). A staged rename counts once.
    pub changes: u32,
}

impl RepoStatus {
    /// Some tracked files have local changes.
    pub fn is_dirty(&self) -> bool {
        self.changes > 0
    }
}

/// Read the local state (no network): branch, upstream, ahead / behind, dirty.
pub async fn status(repo: &Path) -> Result<RepoStatus, GitError> {
    let output = git()
        .arg("--no-optional-locks")
        .arg("-C")
        .arg(repo)
        .args([
            "status",
            "--porcelain=v2",
            "--branch",
            "--untracked-files=no",
        ])
        .output()
        .await
        .map_err(spawn_error)?;
    check(&output)?;
    Ok(parse_status(&String::from_utf8_lossy(&output.stdout)))
}

fn parse_status(porcelain: &str) -> RepoStatus {
    let mut status = RepoStatus {
        branch: None,
        upstream: None,
        ahead_behind: None,
        changes: 0,
    };
    for line in porcelain.lines() {
        if let Some(head) = line.strip_prefix("# branch.head ") {
            status.branch = (head != "(detached)").then(|| head.to_string());
        } else if let Some(upstream) = line.strip_prefix("# branch.upstream ") {
            status.upstream = Some(upstream.to_string());
        } else if let Some(ab) = line.strip_prefix("# branch.ab ") {
            let mut parts = ab.split_whitespace();
            let ahead = parts.next().and_then(|a| a.strip_prefix('+')?.parse().ok());
            let behind = parts.next().and_then(|b| b.strip_prefix('-')?.parse().ok());
            if let (Some(ahead), Some(behind)) = (ahead, behind) {
                status.ahead_behind = Some((ahead, behind));
            }
        } else if line.starts_with("1 ") || line.starts_with("2 ") || line.starts_with("u ") {
            status.changes += 1;
        }
    }
    status
}

/// Fast-forward the checked out branch to its upstream (no network). Fails
/// when a fast-forward is not possible.
pub async fn merge_ff_only(repo: &Path) -> Result<(), GitError> {
    tracing::debug!(repo = %repo.display(), "git merge --ff-only");
    let output = git()
        .arg("-C")
        .arg(repo)
        .args(["merge", "--ff-only", "--quiet", "@{upstream}"])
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

    /// Run git in `dir`, ignoring the developer's config (commit signing,
    /// hooks...). Panics on failure, returns trimmed stdout.
    pub fn run_git(dir: &Path, args: &[&str]) -> String {
        let output = StdCommand::new("git")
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
        assert!(output.status.success(), "git {args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    }

    /// Commit `file` in a working copy (`run_git` env).
    pub fn commit_file(repo: &Path, file: &str, content: &str) {
        std::fs::write(repo.join(file), content).unwrap();
        run_git(repo, &["add", file]);
        run_git(repo, &["commit", "--quiet", "-m", file]);
    }

    /// Push a new commit adding `file` to the bare repository `bare`, from a
    /// scratch clone in `scratch`. Returns the new commit id.
    pub fn push_commit(bare: &Path, scratch: &Path, file: &str) -> String {
        let work = scratch.join(format!("push-{file}"));
        run_git(
            scratch,
            &[
                "clone",
                "--quiet",
                bare.to_str().unwrap(),
                work.to_str().unwrap(),
            ],
        );
        commit_file(&work, file, file);
        run_git(&work, &["push", "--quiet"]);
        run_git(&work, &["rev-parse", "HEAD"])
    }

    /// Create a bare repository with one commit, returns its path.
    pub fn bare_repo(dir: &Path, name: &str) -> std::path::PathBuf {
        let work = dir.join(format!("{name}-work"));
        let bare = dir.join(format!("{name}.git"));
        let run = |args: &[&str], cwd: &Path| {
            run_git(cwd, args);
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
    async fn grep_quiet_searches_tracked_text_files() {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo = tmp.path().join("r");
        run_git(tmp.path(), &["init", "--quiet", "r"]);
        std::fs::write(repo.join("package.json"), r#"{"lodash": "^4.17.0"}"#).unwrap();
        std::fs::write(repo.join("data.bin"), b"\0\0needle-in-binary\0").unwrap();
        run_git(&repo, &["add", "."]);
        std::fs::write(repo.join("untracked.txt"), "needle-untracked").unwrap();
        let grep = async |patterns: &[&str]| {
            let patterns: Vec<String> = patterns.iter().map(|p| p.to_string()).collect();
            grep_quiet(&repo, &patterns).await
        };
        assert!(grep(&["lodash.*\\^4"]).await.unwrap());
        assert!(!grep(&["react"]).await.unwrap());
        assert!(grep(&["react", "lodash"]).await.unwrap(), "any pattern");
        assert!(
            !grep(&["needle-in-binary"]).await.unwrap(),
            "binary skipped"
        );
        assert!(
            !grep(&["needle-untracked"]).await.unwrap(),
            "untracked ignored"
        );
        assert!(grep(&["(unclosed"]).await.is_err());
    }

    #[test]
    fn validates_filters() {
        for ok in [
            "blob:none",
            "blob:limit=1m",
            "blob:limit=500",
            "tree:0",
            "object:type=commit",
            "sparse:oid=main:.sparse",
            "combine:blob:none+tree:3",
        ] {
            assert_eq!(validate_filter(ok), Ok(()), "{ok}");
        }
        for bad in [
            "",
            "blobs:none",
            "blob:limit=",
            "blob:limit=1x",
            "tree:",
            "object:type=file",
            "combine:",
            "combine:blob:none+nope",
        ] {
            assert!(validate_filter(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn describes_clone_options() {
        assert_eq!(CloneOptions::default().describe(), None);
        let options = CloneOptions {
            depth: Some(1),
            filter: Some("blob:none".into()),
        };
        assert_eq!(
            options.describe().as_deref(),
            Some("depth 1, filter blob:none")
        );
    }

    /// `file://` so that git uses the real transport (depth and filter are
    /// ignored for plain local paths).
    fn file_url(path: &Path) -> String {
        format!("file://{}", path.display())
    }

    fn commit_count(repo: &Path) -> String {
        run_git(repo, &["rev-list", "--count", "HEAD"])
    }

    #[tokio::test]
    async fn shallow_and_partial_clones() {
        let tmp = tempfile::TempDir::new().unwrap();
        let bare = bare_repo(tmp.path(), "remote");
        push_commit(&bare, tmp.path(), "second");
        push_commit(&bare, tmp.path(), "third");
        run_git(&bare, &["config", "uploadpack.allowFilter", "true"]);
        let url = file_url(&bare);

        let full = tmp.path().join("full");
        clone(&url, &full, &CloneOptions::default()).await.unwrap();
        assert_eq!(commit_count(&full), "3");
        assert_eq!(
            run_git(&full, &["rev-parse", "--is-shallow-repository"]),
            "false"
        );

        let shallow = tmp.path().join("shallow");
        let options = CloneOptions {
            depth: Some(1),
            filter: None,
        };
        clone(&url, &shallow, &options).await.unwrap();
        assert_eq!(commit_count(&shallow), "1");
        assert_eq!(
            run_git(&shallow, &["rev-parse", "--is-shallow-repository"]),
            "true"
        );

        let partial = tmp.path().join("partial");
        let options = CloneOptions {
            depth: None,
            filter: Some("blob:none".into()),
        };
        clone(&url, &partial, &options).await.unwrap();
        assert_eq!(commit_count(&partial), "3");
        assert_eq!(
            run_git(&partial, &["config", "remote.origin.partialclonefilter"]),
            "blob:none"
        );
        // Checked out files are there (blobs fetched on demand).
        assert!(partial.join("third").exists());
    }

    #[test]
    fn parses_status() {
        let clean = "# branch.oid abc\n# branch.head main\n# branch.upstream origin/main\n# branch.ab +1 -2\n";
        assert_eq!(
            parse_status(clean),
            RepoStatus {
                branch: Some("main".into()),
                upstream: Some("origin/main".into()),
                ahead_behind: Some((1, 2)),
                changes: 0,
            }
        );
        let detached = "# branch.oid abc\n# branch.head (detached)\n1 .M N... 100644 100644 100644 a b f.txt\n";
        let status = parse_status(detached);
        assert_eq!(status.branch, None);
        assert_eq!(status.changes, 1);
        // Upstream configured but gone: no `branch.ab` line.
        let gone = "# branch.head feat\n# branch.upstream origin/feat\n";
        assert_eq!(parse_status(gone).ahead_behind, None);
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
        clone(bare.to_str().unwrap(), &dest, &CloneOptions::default())
            .await
            .unwrap();
        assert!(dest.join(".git").is_dir());
        assert!(dest.join("README").is_file());
    }

    #[tokio::test]
    async fn clone_failure_has_a_short_message() {
        let tmp = TempDir::new().unwrap();
        let dest = tmp.path().join("repo");
        let err = clone(
            tmp.path().join("missing.git").to_str().unwrap(),
            &dest,
            &CloneOptions::default(),
        )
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
        clone(bare.to_str().unwrap(), &clone_dir, &CloneOptions::default())
            .await
            .unwrap();

        // Push a new commit to the bare repo from another clone.
        let other = tmp.path().join("other");
        clone(bare.to_str().unwrap(), &other, &CloneOptions::default())
            .await
            .unwrap();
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
