//! Local repository state (no network), read in-process with `gix`: branch,
//! upstream, ahead / behind, dirty, last commit.
//!
//! `gix` is synchronous: [`read`] runs it on the blocking thread pool. If `gix`
//! cannot read a repository (unsupported extension, missing objects in a
//! partial clone...), [`read`] falls back to the `git` binary.

use std::path::Path;

use gix::bstr::ByteSlice;

use crate::git::{self, GitError, RepoStatus};

/// Last commit of the checked out branch (or detached HEAD).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Commit {
    /// Abbreviated id.
    pub short_id: String,
    /// First line of the message.
    pub summary: String,
    pub author: String,
    /// Commit time, seconds since the Unix epoch.
    pub time: i64,
}

/// Branch state and last commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalState {
    pub status: RepoStatus,
    /// `None` on an unborn branch (empty repository).
    pub last_commit: Option<Commit>,
}

/// State of one workspace entry: `None` when not read (not on disk, or run
/// interrupted), the error message when reading failed.
pub type StateSlot = Option<Result<LocalState, String>>;

#[derive(Debug, thiserror::Error)]
pub enum LocalError {
    #[error("cannot read repository with gix")]
    Gix(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error(transparent)]
    Git(#[from] GitError),
    #[error("reading the repository state did not finish")]
    Join(#[from] tokio::task::JoinError),
}

fn gix_error(err: impl std::error::Error + Send + Sync + 'static) -> LocalError {
    LocalError::Gix(Box::new(err))
}

/// Read the state of the repository at `repo`: `gix` first, then the `git`
/// binary if `gix` fails.
pub async fn read(repo: &Path) -> Result<LocalState, LocalError> {
    let path = repo.to_path_buf();
    match tokio::task::spawn_blocking(move || read_with_gix(&path)).await? {
        Ok(state) => Ok(state),
        Err(err) => {
            tracing::debug!(repo = %repo.display(), error = %error_chain(&err), "gix failed, using git");
            read_with_git(repo).await
        }
    }
}

/// Some tracked file (from the index, paths from the repository root)
/// satisfies `matches`: `gix` first, then `git ls-files`.
pub async fn has_file<F>(repo: &Path, matches: F) -> Result<bool, LocalError>
where
    F: Fn(&str) -> bool + Clone + Send + 'static,
{
    let path = repo.to_path_buf();
    let check = matches.clone();
    match tokio::task::spawn_blocking(move || has_file_with_gix(&path, &check)).await? {
        Ok(found) => Ok(found),
        Err(err) => {
            tracing::debug!(repo = %repo.display(), error = %error_chain(&err), "gix failed, using git");
            Ok(git::ls_files(repo).await?.iter().any(|p| matches(p)))
        }
    }
}

/// Synchronous index lookup.
pub fn has_file_with_gix(repo: &Path, matches: &dyn Fn(&str) -> bool) -> Result<bool, LocalError> {
    let repo = gix::open(repo).map_err(gix_error)?;
    let index = repo.index_or_empty().map_err(gix_error)?;
    Ok(index
        .entries()
        .iter()
        .any(|entry| entry.path(&index).to_str().is_ok_and(matches)))
}

/// Only the branch state (for `gg pull`).
pub async fn status(repo: &Path) -> Result<RepoStatus, LocalError> {
    read(repo).await.map(|state| state.status)
}

fn error_chain(err: &dyn std::error::Error) -> String {
    let mut out = err.to_string();
    let mut source = err.source();
    while let Some(cause) = source {
        out.push_str(": ");
        out.push_str(&cause.to_string());
        source = cause.source();
    }
    out
}

/// Read the state in-process. Synchronous.
pub fn read_with_gix(repo: &Path) -> Result<LocalState, LocalError> {
    let repo = gix::open(repo).map_err(gix_error)?;

    let head_ref = repo.head_name().map_err(gix_error)?;
    let branch = head_ref.as_ref().map(|name| name.shorten().to_string());

    let tracking = match &head_ref {
        Some(name) => repo
            .branch_remote_tracking_ref_name(name.as_ref(), gix::remote::Direction::Fetch)
            .transpose()
            .map_err(gix_error)?,
        None => None,
    };
    let upstream = tracking.as_ref().map(|name| name.shorten().to_string());

    let head_id = repo.head_id().ok().map(|id| id.detach());
    let upstream_id = match &tracking {
        Some(name) => repo
            .try_find_reference(name.as_ref())
            .map_err(gix_error)?
            .map(|mut reference| reference.peel_to_id().map(|id| id.detach()))
            .transpose()
            .map_err(gix_error)?,
        None => None,
    };
    let ahead_behind = match (head_id, upstream_id) {
        (Some(head), Some(upstream)) => Some((
            count_commits(&repo, head, upstream)?,
            count_commits(&repo, upstream, head)?,
        )),
        // Unborn branch with an existing upstream: everything is "behind".
        (None, Some(upstream)) => Some((0, count_all(&repo, upstream)?)),
        _ => None,
    };

    let changes = count_changes(&repo)?;

    let last_commit = match head_id {
        Some(id) => Some(commit_info(&repo, id)?),
        None => None,
    };

    Ok(LocalState {
        status: RepoStatus {
            branch,
            upstream,
            ahead_behind,
            changes,
        },
        last_commit,
    })
}

/// Tracked paths with changes (HEAD vs index, index vs worktree), like the
/// entries of `git status --untracked-files=no`. A path changed in both the
/// index and the worktree counts once; staged renames are detected as
/// configured (`status.renames` / `diff.renames`) and count once.
fn count_changes(repo: &gix::Repository) -> Result<u32, LocalError> {
    let items = repo
        .status(gix::progress::Discard)
        .map_err(gix_error)?
        .untracked_files(gix::status::UntrackedFiles::None)
        .index_worktree_rewrites(None)
        .index_worktree_submodules(gix::status::Submodule::AsConfigured { check_dirty: true })
        .into_iter(Vec::new())
        .map_err(gix_error)?;
    let mut paths = std::collections::BTreeSet::new();
    for item in items {
        paths.insert(item.map_err(gix_error)?.location().to_owned());
    }
    Ok(u32::try_from(paths.len()).unwrap_or(u32::MAX))
}

/// Commits reachable from `from` but not from `hidden`.
fn count_commits(
    repo: &gix::Repository,
    from: gix::ObjectId,
    hidden: gix::ObjectId,
) -> Result<u32, LocalError> {
    if from == hidden {
        return Ok(0);
    }
    count(repo.rev_walk([from]).with_hidden([hidden]))
}

fn count_all(repo: &gix::Repository, from: gix::ObjectId) -> Result<u32, LocalError> {
    count(repo.rev_walk([from]))
}

fn count(walk: gix::revision::walk::Platform<'_>) -> Result<u32, LocalError> {
    let mut n = 0;
    for info in walk.all().map_err(gix_error)? {
        info.map_err(gix_error)?;
        n += 1;
    }
    Ok(n)
}

fn commit_info(repo: &gix::Repository, id: gix::ObjectId) -> Result<Commit, LocalError> {
    let commit = repo.find_commit(id).map_err(gix_error)?;
    let message = commit.message().map_err(gix_error)?;
    let author = commit.author().map_err(gix_error)?;
    Ok(Commit {
        short_id: id.to_hex_with_len(8).to_string(),
        summary: message.summary().to_str_lossy().into_owned(),
        author: author.name.to_str_lossy().into_owned(),
        time: commit.time().map_err(gix_error)?.seconds,
    })
}

/// Fallback with the `git` binary.
pub async fn read_with_git(repo: &Path) -> Result<LocalState, LocalError> {
    let status = git::status(repo).await?;
    let last_commit = git::last_commit(repo)
        .await?
        .map(|(short_id, time, author, summary)| Commit {
            short_id,
            summary,
            author,
            time,
        });
    Ok(LocalState {
        status,
        last_commit,
    })
}

#[cfg(test)]
mod tests {
    use std::{fs, path::PathBuf};

    use tempfile::TempDir;

    use super::*;
    use crate::git::tests::{bare_repo, commit_file, push_commit, run_git};

    struct Fixture {
        tmp: TempDir,
        bare: PathBuf,
        repo: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let tmp = TempDir::new().unwrap();
            let bare = bare_repo(&tmp.path().join("remote"), "r");
            let repo = tmp.path().join("r");
            run_git(
                tmp.path(),
                &["clone", "--quiet", bare.to_str().unwrap(), "r"],
            );
            Fixture { tmp, bare, repo }
        }

        /// gix and git must agree.
        async fn state(&self) -> LocalState {
            let gix = read_with_gix(&self.repo).unwrap();
            let git = read_with_git(&self.repo).await.unwrap();
            assert_eq!(gix, git, "gix and git disagree");
            gix
        }
    }

    #[tokio::test]
    async fn clean_and_up_to_date() {
        let f = Fixture::new();
        let state = f.state().await;
        let branch = state.status.branch.clone().unwrap();
        assert_eq!(state.status.upstream, Some(format!("origin/{branch}")));
        assert_eq!(state.status.ahead_behind, Some((0, 0)));
        assert_eq!(state.status.changes, 0);
        let commit = state.last_commit.unwrap();
        assert_eq!(commit.summary, "init");
        assert_eq!(commit.short_id.len(), 8);
        assert!(commit.time > 1_600_000_000);
    }

    #[tokio::test]
    async fn ahead_behind_and_dirty() {
        let f = Fixture::new();
        push_commit(&f.bare, f.tmp.path(), "a");
        push_commit(&f.bare, f.tmp.path(), "b");
        run_git(&f.repo, &["fetch", "--quiet"]);
        commit_file(&f.repo, "local", "x");
        assert_eq!(f.state().await.status.ahead_behind, Some((1, 2)));

        let changes = async || f.state().await.status.changes;
        // Untracked files do not count.
        fs::write(f.repo.join("untracked"), "x").unwrap();
        assert_eq!(changes().await, 0);
        // Same content, new mtime: not a change.
        fs::write(f.repo.join("README"), "hello").unwrap();
        assert_eq!(changes().await, 0);
        // Modified tracked file.
        fs::write(f.repo.join("README"), "changed").unwrap();
        assert_eq!(changes().await, 1);
        // Staged, then modified again: still one path.
        run_git(&f.repo, &["add", "README"]);
        assert_eq!(changes().await, 1);
        fs::write(f.repo.join("README"), "changed again").unwrap();
        assert_eq!(changes().await, 1);
        // Deleted file, staged rename (counts once).
        fs::remove_file(f.repo.join("local")).unwrap();
        assert_eq!(changes().await, 2);
        run_git(&f.repo, &["checkout", "--quiet", "--", "local"]);
        run_git(&f.repo, &["mv", "local", "renamed"]);
        assert_eq!(changes().await, 2);
    }

    #[tokio::test]
    async fn detached_no_upstream_and_gone_upstream() {
        let f = Fixture::new();
        run_git(&f.repo, &["checkout", "--quiet", "--detach"]);
        let state = f.state().await;
        assert_eq!(state.status.branch, None);
        assert_eq!(state.status.upstream, None);

        run_git(&f.repo, &["checkout", "--quiet", "-b", "feature"]);
        let state = f.state().await;
        assert_eq!(state.status.branch.as_deref(), Some("feature"));
        assert_eq!(
            (state.status.upstream, state.status.ahead_behind),
            (None, None)
        );

        // Upstream configured but its remote branch deleted.
        run_git(&f.repo, &["push", "--quiet", "-u", "origin", "feature"]);
        run_git(
            &f.repo,
            &["push", "--quiet", "origin", "--delete", "feature"],
        );
        let state = f.state().await;
        assert_eq!(state.status.upstream.as_deref(), Some("origin/feature"));
        assert_eq!(state.status.ahead_behind, None);
    }

    /// Whichever path `read` takes (gix or the git fallback), the result
    /// must match git.
    #[tokio::test]
    async fn unusual_index_formats_match_git() {
        for args in [
            &["update-index", "--split-index"][..],
            &["update-index", "--index-version", "4"][..],
        ] {
            let f = Fixture::new();
            run_git(&f.repo, args);
            fs::write(f.repo.join("README"), "changed").unwrap();
            let state = read(&f.repo).await.unwrap();
            assert_eq!(state, read_with_git(&f.repo).await.unwrap(), "{args:?}");
            assert!(state.status.is_dirty(), "{args:?}");
        }
    }

    #[tokio::test]
    async fn has_file_uses_tracked_files() {
        let f = Fixture::new();
        fs::create_dir_all(f.repo.join("src/app")).unwrap();
        fs::write(f.repo.join("src/app/main.rs"), "x").unwrap();
        run_git(&f.repo, &["add", "src"]);
        fs::write(f.repo.join("untracked.txt"), "x").unwrap();
        let has = async |name: &'static str| {
            let gix = has_file_with_gix(&f.repo, &|p| p == name).unwrap();
            let fallback = git::ls_files(&f.repo)
                .await
                .unwrap()
                .iter()
                .any(|p| p == name);
            assert_eq!(gix, fallback, "{name}");
            has_file(&f.repo, move |p| p == name).await.unwrap()
        };
        assert!(has("README").await);
        assert!(has("src/app/main.rs").await, "staged files are tracked");
        assert!(!has("untracked.txt").await);
        assert!(!has("main.rs").await);
    }

    #[tokio::test]
    async fn empty_repository() {
        let tmp = TempDir::new().unwrap();
        run_git(tmp.path(), &["init", "--quiet", "empty"]);
        let repo = tmp.path().join("empty");
        let gix = read_with_gix(&repo).unwrap();
        assert_eq!(gix, read_with_git(&repo).await.unwrap());
        assert!(gix.status.branch.is_some());
        assert_eq!(gix.last_commit, None);
        assert_eq!(gix.status.changes, 0);
    }

    #[tokio::test]
    async fn falls_back_to_git() {
        // Not a repository: both fail, the git error is returned.
        let tmp = TempDir::new().unwrap();
        assert!(read_with_gix(tmp.path()).is_err());
        assert!(matches!(read(tmp.path()).await, Err(LocalError::Git(_))));
    }
}
