//! Local workspace: discover git repositories under the workspace root and map
//! them to GitLab projects.
//!
//! The root group has its own folder in the workspace root: for root group
//! `groupA/groupB`, project `groupA/groupB/backend/api` lives in
//! `<root>/groupB/backend/api`.

use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use crate::{
    cache::TreeCache,
    gitlab::{self, Group, GroupTree, Project, ProjectListOptions},
};

/// A git repository found on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalRepo {
    /// Path relative to the workspace root, `/` separated (e.g. `groupB/backend/api`).
    pub relative_path: String,
    pub path: PathBuf,
}

/// Name of the root group folder in the workspace: last segment of the root
/// group full path (`groupB` for `groupA/groupB`).
pub fn group_folder(root_group: &str) -> &str {
    let root_group = root_group.trim_matches('/');
    root_group.rsplit('/').next().unwrap_or(root_group)
}

/// Result of a folder tree walk.
#[derive(Debug, Default)]
pub struct Discovery {
    /// Repositories, sorted by relative path.
    pub repos: Vec<LocalRepo>,
    /// Folders that could not be read (skipped).
    pub skipped: Vec<(PathBuf, io::Error)>,
}

/// Walk the `<root>/<group_folder>` folder tree and return every git
/// repository, with paths relative to `root`.
///
/// A folder is a repository when it contains `.git` (folder, or file for
/// worktrees / submodules). The walk does not descend into repositories, hidden
/// folders, or symlinks. The group folder itself is never a repository.
///
/// `root` must exist. A missing group folder means nothing is cloned yet.
pub fn discover(root: &Path, group_folder: &str) -> io::Result<Discovery> {
    if !fs::metadata(root)?.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            "not a directory",
        ));
    }
    let mut discovery = Discovery::default();
    let start = root.join(group_folder);
    if fs::symlink_metadata(&start).is_err() {
        return Ok(discovery);
    }
    let mut stack = vec![start];
    let mut is_root = true;

    while let Some(dir) = stack.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(err) if is_root => return Err(err),
            Err(err) => {
                discovery.skipped.push((dir, err));
                continue;
            }
        };
        is_root = false;

        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(err) => {
                    discovery.skipped.push((dir.clone(), err));
                    continue;
                }
            };
            // `file_type` does not follow symlinks.
            let is_dir = entry.file_type().is_ok_and(|t| t.is_dir());
            if !is_dir || entry.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            let path = entry.path();
            if fs::symlink_metadata(path.join(".git")).is_ok() {
                tracing::trace!(path = %path.display(), "repository found");
                discovery.repos.push(LocalRepo {
                    relative_path: relative_path(root, &path),
                    path,
                });
            } else {
                stack.push(path);
            }
        }
    }

    discovery
        .repos
        .sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
    tracing::debug!(
        root = %root.display(),
        repos = discovery.repos.len(),
        skipped = discovery.skipped.len(),
        "local discovery done"
    );
    Ok(discovery)
}

/// `/` separated path of `path` relative to `root`.
fn relative_path(root: &Path, path: &Path) -> String {
    let relative = path.strip_prefix(root).unwrap_or(path);
    relative
        .components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// A GitLab project and / or a local repository at the same relative path.
#[derive(Debug, Clone)]
pub struct Entry {
    /// Path relative to the workspace root, `/` separated.
    pub relative_path: String,
    /// Absolute path on disk (may not exist for not cloned projects).
    pub path: PathBuf,
    pub state: EntryState,
}

#[derive(Debug, Clone)]
pub enum EntryState {
    /// GitLab project with a local repository.
    // The project is read by `gg pull` / `gg status` git columns (next items).
    Cloned(#[allow(dead_code)] Box<Project>),
    /// GitLab project without a local repository.
    NotCloned(Box<Project>),
    /// Local repository matching no listed GitLab project (deleted, moved,
    /// archived and skipped, or not from this group).
    LocalOnly,
}

impl Entry {
    #[allow(dead_code)] // Used by `gg pull` (next items).
    pub fn project(&self) -> Option<&Project> {
        match &self.state {
            EntryState::Cloned(project) | EntryState::NotCloned(project) => Some(project),
            EntryState::LocalOnly => None,
        }
    }
}

/// Map GitLab projects of `root_group` to local repositories by relative path.
/// Returns entries sorted by relative path.
pub fn map_projects(
    root: &Path,
    root_group: &str,
    projects: Vec<Project>,
    repos: Vec<LocalRepo>,
) -> Vec<Entry> {
    let mut local: BTreeMap<String, LocalRepo> = repos
        .into_iter()
        .map(|repo| (repo.relative_path.clone(), repo))
        .collect();

    let mut entries: Vec<Entry> = projects
        .into_iter()
        .filter_map(|project| {
            let relative_path = project.workspace_path(root_group)?.to_string();
            let project = Box::new(project);
            Some(match local.remove(&relative_path) {
                Some(repo) => Entry {
                    relative_path,
                    path: repo.path,
                    state: EntryState::Cloned(project),
                },
                None => Entry {
                    path: root.join(&relative_path),
                    relative_path,
                    state: EntryState::NotCloned(project),
                },
            })
        })
        .collect();

    entries.extend(local.into_values().map(|repo| Entry {
        relative_path: repo.relative_path,
        path: repo.path,
        state: EntryState::LocalOnly,
    }));
    entries.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
    entries
}

#[derive(Debug, thiserror::Error)]
pub enum WorkspaceError {
    #[error(transparent)]
    Gitlab(#[from] gitlab::GitlabError),
    #[error("cannot read workspace root {}", path.display())]
    Root { path: PathBuf, source: io::Error },
}

/// How the GitLab group tree cache is used.
#[derive(Debug, Clone)]
pub struct CacheOptions {
    /// `None`: no cache (always fetch, never write).
    pub cache: Option<TreeCache>,
    /// A cached tree older than this is fetched again.
    pub max_age: Duration,
    /// Ignore the cached tree (but write the fetched one).
    pub refresh: bool,
}

/// Where the GitLab group tree came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreeOrigin {
    Fetched,
    Cached { age: Duration },
}

/// The cached tree when fresh, otherwise fetch it from GitLab and update the cache.
async fn group_tree(
    client: &gitlab::Client,
    root_group: &str,
    options: ProjectListOptions,
    cache_options: &CacheOptions,
) -> Result<(GroupTree, TreeOrigin), gitlab::GitlabError> {
    let cache = cache_options.cache.as_ref();
    if !cache_options.refresh
        && let Some(cached) = cache.and_then(|c| c.load(SystemTime::now()))
    {
        if cached.age <= cache_options.max_age {
            tracing::debug!(age_secs = cached.age.as_secs(), "using cached group tree");
            return Ok((cached.tree, TreeOrigin::Cached { age: cached.age }));
        }
        tracing::debug!(
            age_secs = cached.age.as_secs(),
            "cached group tree is stale"
        );
    }

    let tree = client.group_tree(root_group, options).await?;
    if let Some(cache) = cache
        && let Err(err) = cache.store(&tree, SystemTime::now())
    {
        tracing::warn!("cannot write cache {}: {err}", cache.path().display());
    }
    Ok((tree, TreeOrigin::Fetched))
}

/// The workspace: GitLab tree mapped to the local folder tree.
#[derive(Debug)]
pub struct Workspace {
    /// Whether the GitLab tree was fetched or read from the cache.
    pub origin: TreeOrigin,
    pub root: PathBuf,
    /// The root group.
    pub group: Group,
    /// All descendant groups, including those without projects.
    #[allow(dead_code)] // Used by the TUI groups tree (milestone 4).
    pub subgroups: Vec<Group>,
    /// Sorted by relative path.
    pub entries: Vec<Entry>,
    /// Folders that could not be read during discovery.
    pub skipped: Vec<(PathBuf, io::Error)>,
    /// Entries removed by the filters (see `filter.rs`).
    pub filtered_out: usize,
}

impl Workspace {
    /// Get the GitLab tree (cache or API) and walk the local folder tree
    /// concurrently, then map them.
    pub async fn load(
        client: &gitlab::Client,
        root_group: &str,
        root: &Path,
        options: ProjectListOptions,
        cache_options: &CacheOptions,
    ) -> Result<Workspace, WorkspaceError> {
        let walk_root = root.to_path_buf();
        let walk = async {
            let folder = group_folder(root_group).to_string();
            tokio::task::spawn_blocking(move || discover(&walk_root, &folder))
                .await
                .expect("discovery task panicked")
                .map_err(|source| WorkspaceError::Root {
                    path: root.to_path_buf(),
                    source,
                })
        };
        let list = async { Ok(group_tree(client, root_group, options, cache_options).await?) };
        let ((tree, origin), discovery) = tokio::try_join!(list, walk)?;
        tracing::info!(
            group = %tree.root.full_path,
            projects = tree.projects.len(),
            subgroups = tree.subgroups.len(),
            local_repos = discovery.repos.len(),
            ?origin,
            "workspace loaded"
        );

        let entries = map_projects(root, &tree.root.full_path, tree.projects, discovery.repos);
        Ok(Workspace {
            origin,
            root: root.to_path_buf(),
            group: tree.root,
            subgroups: tree.subgroups,
            entries,
            skipped: discovery.skipped,
            filtered_out: 0,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn mkrepo(root: &Path, relative: &str) {
        fs::create_dir_all(root.join(relative).join(".git")).unwrap();
    }

    fn relative_paths(discovery: &Discovery) -> Vec<&str> {
        discovery
            .repos
            .iter()
            .map(|r| r.relative_path.as_str())
            .collect()
    }

    fn project_json(path_with_namespace: &str) -> serde_json::Value {
        serde_json::json!({
            "id": 1, "name": "p", "path": "p", "path_with_namespace": path_with_namespace,
            "default_branch": "main", "ssh_url_to_repo": "git@x:p.git",
            "http_url_to_repo": "https://x/p.git", "web_url": "https://x/p",
        })
    }

    fn project(path_with_namespace: &str) -> Project {
        serde_json::from_value(project_json(path_with_namespace)).unwrap()
    }

    #[test]
    fn group_folder_is_last_segment() {
        assert_eq!(group_folder("groupA/groupB"), "groupB");
        assert_eq!(group_folder("/groupA/"), "groupA");
    }

    #[test]
    fn discovers_nested_repos_in_group_folder() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        mkrepo(root, "g/backend/api");
        mkrepo(root, "g/backend/core/lib");
        mkrepo(root, "g/web");
        mkrepo(root, "other-group/repo");
        fs::create_dir_all(root.join("g/empty/group")).unwrap();
        let discovery = discover(root, "g").unwrap();
        assert_eq!(
            relative_paths(&discovery),
            ["g/backend/api", "g/backend/core/lib", "g/web"]
        );
        assert_eq!(discovery.repos[0].path, root.join("g/backend/api"));
    }

    #[test]
    fn git_file_counts_as_repo() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join("g/wt")).unwrap();
        fs::write(tmp.path().join("g/wt/.git"), "gitdir: /elsewhere").unwrap();
        assert_eq!(
            relative_paths(&discover(tmp.path(), "g").unwrap()),
            ["g/wt"]
        );
    }

    #[test]
    fn does_not_descend_into_repos_or_hidden_folders() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        mkrepo(root, "g/app");
        mkrepo(root, "g/app/vendor/dep");
        mkrepo(root, "g/.cache/thing");
        assert_eq!(relative_paths(&discover(root, "g").unwrap()), ["g/app"]);
    }

    #[test]
    fn group_folder_is_never_a_repo() {
        let tmp = TempDir::new().unwrap();
        mkrepo(tmp.path(), "g");
        mkrepo(tmp.path(), "g/inner");
        assert_eq!(
            relative_paths(&discover(tmp.path(), "g").unwrap()),
            ["g/inner"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn does_not_follow_symlinks() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("root");
        mkrepo(tmp.path(), "outside/repo");
        fs::create_dir_all(root.join("g")).unwrap();
        std::os::unix::fs::symlink(tmp.path().join("outside"), root.join("g/link")).unwrap();
        assert!(discover(&root, "g").unwrap().repos.is_empty());
    }

    #[test]
    fn missing_group_folder_means_nothing_cloned() {
        let tmp = TempDir::new().unwrap();
        mkrepo(tmp.path(), "other/repo");
        assert!(discover(tmp.path(), "g").unwrap().repos.is_empty());
    }

    #[test]
    fn missing_root_is_an_error() {
        let tmp = TempDir::new().unwrap();
        assert!(discover(&tmp.path().join("nope"), "g").is_err());
    }

    #[tokio::test]
    async fn loads_workspace() {
        use crate::auth::{Token, TokenSource};
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};

        let server = MockServer::start().await;
        let group = |id: u64, full_path: &str| {
            serde_json::json!({
                "id": id, "name": "g", "path": "g", "full_path": full_path,
                "parent_id": null, "web_url": "https://x/g",
            })
        };
        Mock::given(path("/api/v4/groups/a%2Fb"))
            .respond_with(ResponseTemplate::new(200).set_body_json(group(1, "a/b")))
            .mount(&server)
            .await;
        Mock::given(path("/api/v4/groups/a%2Fb/descendant_groups"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!([group(2, "a/b/web")])),
            )
            .mount(&server)
            .await;
        Mock::given(path("/api/v4/groups/a%2Fb/projects"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                project_json("a/b/web/app"),
                project_json("a/b/api"),
            ])))
            .mount(&server)
            .await;

        let tmp = TempDir::new().unwrap();
        mkrepo(tmp.path(), "b/web/app");
        mkrepo(tmp.path(), "b/stray");
        mkrepo(tmp.path(), "not-in-group");
        let client =
            gitlab::Client::new(&server.uri(), Token::new("t".into(), TokenSource::Env)).unwrap();

        let no_cache = CacheOptions {
            cache: None,
            max_age: Duration::ZERO,
            refresh: false,
        };
        let ws = Workspace::load(
            &client,
            "a/b",
            tmp.path(),
            ProjectListOptions::default(),
            &no_cache,
        )
        .await
        .unwrap();
        assert_eq!(ws.origin, TreeOrigin::Fetched);
        assert_eq!(ws.group.id, 1);
        assert_eq!(ws.subgroups.len(), 1);
        let states: Vec<_> = ws
            .entries
            .iter()
            .map(|e| {
                (
                    e.relative_path.as_str(),
                    matches!(e.state, EntryState::Cloned(_)),
                )
            })
            .collect();
        assert_eq!(
            states,
            [("b/api", false), ("b/stray", false), ("b/web/app", true)]
        );
        assert!(matches!(ws.entries[1].state, EntryState::LocalOnly));
    }

    /// Mock a GitLab with an empty root group `a/b`; each listing must be called `calls` times.
    async fn mock_tree(server: &wiremock::MockServer, calls: u64) {
        use wiremock::{Mock, ResponseTemplate, matchers::path};
        let group = serde_json::json!({
            "id": 1, "name": "b", "path": "b", "full_path": "a/b",
            "parent_id": null, "web_url": "https://x/a/b",
        });
        Mock::given(path("/api/v4/groups/a%2Fb"))
            .respond_with(ResponseTemplate::new(200).set_body_json(group))
            .expect(calls)
            .mount(server)
            .await;
        for list in ["descendant_groups", "projects"] {
            Mock::given(path(format!("/api/v4/groups/a%2Fb/{list}")))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
                .expect(calls)
                .mount(server)
                .await;
        }
    }

    async fn cached_tree_case(
        cache_age: Duration,
        refresh: bool,
        expected_calls: u64,
    ) -> (TreeOrigin, Option<Duration>) {
        use crate::auth::{Token, TokenSource};
        let server = wiremock::MockServer::start().await;
        mock_tree(&server, expected_calls).await;
        let client =
            gitlab::Client::new(&server.uri(), Token::new("t".into(), TokenSource::Env)).unwrap();

        let tmp = TempDir::new().unwrap();
        let cache = TreeCache::in_dir(tmp.path(), &server.uri(), "a/b", false);
        let tree = GroupTree {
            root: serde_json::from_value(serde_json::json!({
                "id": 1, "name": "b", "path": "b", "full_path": "a/b",
                "parent_id": null, "web_url": "https://x/a/b",
            }))
            .unwrap(),
            subgroups: vec![],
            projects: vec![],
        };
        cache.store(&tree, SystemTime::now() - cache_age).unwrap();

        let options = CacheOptions {
            cache: Some(cache.clone()),
            max_age: Duration::from_secs(3600),
            refresh,
        };
        let (_, origin) = group_tree(&client, "a/b", ProjectListOptions::default(), &options)
            .await
            .unwrap();
        let age_after = cache.load(SystemTime::now()).map(|c| c.age);
        (origin, age_after)
    }

    #[tokio::test]
    async fn fresh_cache_is_used_without_api_calls() {
        let (origin, _) = cached_tree_case(Duration::from_secs(600), false, 0).await;
        assert!(matches!(origin, TreeOrigin::Cached { age } if age >= Duration::from_secs(600)));
    }

    #[tokio::test]
    async fn stale_cache_is_fetched_and_rewritten() {
        let (origin, age_after) = cached_tree_case(Duration::from_secs(7200), false, 1).await;
        assert_eq!(origin, TreeOrigin::Fetched);
        assert!(age_after.unwrap() < Duration::from_secs(60));
    }

    #[tokio::test]
    async fn refresh_ignores_fresh_cache() {
        let (origin, age_after) = cached_tree_case(Duration::from_secs(600), true, 1).await;
        assert_eq!(origin, TreeOrigin::Fetched);
        assert!(age_after.unwrap() < Duration::from_secs(60));
    }

    #[test]
    fn maps_projects_to_repos() {
        let root = Path::new("/ws");
        let repos = vec![
            LocalRepo {
                relative_path: "b/backend/api".into(),
                path: root.join("b/backend/api"),
            },
            LocalRepo {
                relative_path: "b/old/removed".into(),
                path: root.join("b/old/removed"),
            },
        ];
        let projects = vec![
            project("a/b/backend/api"),
            project("a/b/web"),
            project("other/group/x"),
        ];
        let entries = map_projects(root, "a/b", projects, repos);

        let summary: Vec<_> = entries
            .iter()
            .map(|e| {
                let state = match e.state {
                    EntryState::Cloned(_) => "cloned",
                    EntryState::NotCloned(_) => "not cloned",
                    EntryState::LocalOnly => "local only",
                };
                (e.relative_path.as_str(), state)
            })
            .collect();
        assert_eq!(
            summary,
            [
                ("b/backend/api", "cloned"),
                ("b/old/removed", "local only"),
                ("b/web", "not cloned"),
            ]
        );
        assert_eq!(entries[2].path, root.join("b/web"));
        assert!(entries[1].project().is_none());
    }
}
