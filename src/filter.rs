//! Shared filter layer: every command works on the workspace entries kept by
//! the same [`Filter`], built from the global filter flags.
//!
//! - `--filter GLOB` (repeatable): path relative to the root group,
//!   case-insensitive. `*` stays within one path segment, `**` crosses them.
//!   A glob matching a group selects everything in it (`backend`,
//!   `backend/team-*`). A glob without `/` matches a name at any depth
//!   (`api-*` finds `backend/api-gateway`).
//! - `--name REGEX`: project name or path slug (folder name for local-only
//!   folders).
//! - `--topic TOPIC` (repeatable): GitLab topic, case-insensitive.
//! - `--not-cloned`: GitLab projects without a local folder.
//! - Git state (needs reading each repository, see [`Filter::needs_local_state`]):
//!   `--dirty` (changed tracked files), `--behind` (behind the upstream as of
//!   the last fetch), `--on-branch BRANCH` (checked out branch). Projects not
//!   cloned never match these.
//! - Content (checked last, on the remaining repositories, see
//!   [`Filter::needs_content`]): `--has-file PATH` (tracked file: a path from
//!   the repository root, a folder, or a glob where `*` stays in one folder and
//!   `**` crosses them) and `--contains PATTERN` (extended regex searched in
//!   the tracked files of the working tree, `git grep -E`).
//!
//! Values of one flag are alternatives (any matches); different flags must all
//! match.

use std::{collections::BTreeMap, path::Path};

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use regex::Regex;

use crate::{
    cli::Filters,
    config::FilterSet,
    git::{self, RepoStatus},
    gitlab::Project,
    local::{self, StateSlot},
    workspace::{Entry, EntryState},
};

#[derive(Debug, thiserror::Error)]
pub enum FilterError {
    #[error("invalid --filter glob {pattern:?}")]
    Glob {
        pattern: String,
        #[source]
        source: globset::Error,
    },
    #[error("invalid --has-file glob {pattern:?}")]
    FileGlob {
        pattern: String,
        #[source]
        source: globset::Error,
    },
    #[error("invalid --name regex")]
    Regex(#[from] regex::Error),
    #[error("unknown filter set {name:?} (defined: {known})")]
    UnknownSet { name: String, known: String },
    #[error("filter set {name:?}")]
    InSet {
        name: String,
        #[source]
        source: Box<FilterError>,
    },
}

/// Filters from the command line and from the named sets (`--set`). Each
/// source adds a group per kind; every group must match (sets narrow the
/// selection, like any other flag).
#[derive(Debug, Default)]
pub struct Filter {
    globs: Vec<GlobSet>,
    names: Vec<Regex>,
    /// Lowercase.
    topics: Vec<Vec<String>>,
    not_cloned: bool,
    dirty: bool,
    behind: bool,
    on_branches: Vec<String>,
    has_files: Vec<FileMatcher>,
    contains: Vec<Vec<String>>,
}

/// `--has-file` values: plain paths (a file, or a folder: anything below it)
/// and globs, all relative to the repository root.
#[derive(Debug, Clone)]
pub struct FileMatcher {
    paths: Vec<String>,
    globs: Option<GlobSet>,
}

impl FileMatcher {
    pub fn new(patterns: &[String]) -> Result<FileMatcher, FilterError> {
        let mut paths = Vec::new();
        let mut globs = GlobSetBuilder::new();
        let mut has_globs = false;
        for pattern in patterns {
            let trimmed = pattern.trim_start_matches("./").trim_matches('/');
            let error = |source| FilterError::FileGlob {
                pattern: pattern.clone(),
                source,
            };
            if trimmed.contains(['*', '?', '[', '{']) {
                let glob = GlobBuilder::new(trimmed)
                    .literal_separator(true)
                    .build()
                    .map_err(error)?;
                globs.add(glob);
                has_globs = true;
            } else {
                paths.push(trimmed.to_string());
            }
        }
        let globs = if has_globs {
            Some(globs.build().map_err(|source| FilterError::FileGlob {
                pattern: patterns.join(" "),
                source,
            })?)
        } else {
            None
        };
        Ok(FileMatcher { paths, globs })
    }

    /// `path`: a tracked file, relative to the repository root.
    pub fn matches(&self, path: &str) -> bool {
        let under = |dir: &str| {
            path == dir || (path.starts_with(dir) && path.as_bytes().get(dir.len()) == Some(&b'/'))
        };
        self.paths.iter().any(|p| under(p))
            || self
                .globs
                .as_ref()
                .is_some_and(|globs| globs.is_match(path))
    }
}

impl Filter {
    /// Filter from the command line flags only (`--set` needs the config, see
    /// [`Filter::with_sets`]).
    #[cfg(test)]
    pub fn new(filters: &Filters) -> Result<Filter, FilterError> {
        Filter::with_sets(filters, &BTreeMap::new())
    }

    /// Filter from the command line flags and the named sets they select.
    pub fn with_sets(
        filters: &Filters,
        sets: &BTreeMap<String, FilterSet>,
    ) -> Result<Filter, FilterError> {
        let mut filter = Filter::default();
        filter.add(filters)?;
        for name in &filters.sets {
            let set = sets.get(name).ok_or_else(|| FilterError::UnknownSet {
                name: name.clone(),
                known: if sets.is_empty() {
                    "none, add [sets.<name>] to the config".to_string()
                } else {
                    sets.keys().cloned().collect::<Vec<_>>().join(", ")
                },
            })?;
            filter
                .add(&set.to_filters())
                .map_err(|source| FilterError::InSet {
                    name: name.clone(),
                    source: Box::new(source),
                })?;
        }
        Ok(filter)
    }

    /// Add the groups of one source.
    fn add(&mut self, filters: &Filters) -> Result<(), FilterError> {
        if !filters.path_globs.is_empty() {
            let mut set = GlobSetBuilder::new();
            for pattern in &filters.path_globs {
                set.add(glob(pattern)?);
            }
            self.globs
                .push(set.build().map_err(|source| FilterError::Glob {
                    pattern: filters.path_globs.join(" "),
                    source,
                })?);
        }
        if let Some(name) = &filters.name {
            self.names.push(Regex::new(name)?);
        }
        if !filters.topics.is_empty() {
            self.topics
                .push(filters.topics.iter().map(|t| t.to_lowercase()).collect());
        }
        self.not_cloned |= filters.not_cloned;
        self.dirty |= filters.dirty;
        self.behind |= filters.behind;
        self.on_branches.extend(filters.on_branch.clone());
        if !filters.has_files.is_empty() {
            self.has_files.push(FileMatcher::new(&filters.has_files)?);
        }
        if !filters.contains.is_empty() {
            self.contains.push(filters.contains.clone());
        }
        Ok(())
    }

    /// No filter flag given.
    pub fn is_empty(&self) -> bool {
        self.globs.is_empty()
            && self.names.is_empty()
            && self.topics.is_empty()
            && !self.not_cloned
            && !self.needs_local_state()
            && !self.needs_content()
    }

    /// Content filters: check them with [`Filter::matches_content`] on the
    /// entries left after the other filters.
    pub fn needs_content(&self) -> bool {
        !self.has_files.is_empty() || !self.contains.is_empty()
    }

    /// Filters needing the repository on disk.
    fn needs_disk(&self) -> bool {
        self.needs_local_state() || self.needs_content()
    }

    /// Content filters on the repository at `repo`. The error is a message.
    pub async fn matches_content(&self, repo: &Path) -> Result<bool, String> {
        for files in &self.has_files {
            let files = files.clone();
            let found = local::has_file(repo, move |path| files.matches(path))
                .await
                .map_err(|err| format!("{err:#}"))?;
            if !found {
                return Ok(false);
            }
        }
        for patterns in &self.contains {
            let found = git::grep_quiet(repo, patterns)
                .await
                .map_err(|err| format!("{err:#}"))?;
            if !found {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Some filters need the local git state: read it for the entries kept by
    /// [`Filter::apply`], then call [`Filter::apply_states`].
    pub fn needs_local_state(&self) -> bool {
        self.dirty || self.behind || !self.on_branches.is_empty()
    }

    /// Git state filters.
    pub fn matches_state(&self, status: &RepoStatus) -> bool {
        if self.dirty && !status.is_dirty() {
            return false;
        }
        if self.behind && !status.ahead_behind.is_some_and(|(_, behind)| behind > 0) {
            return false;
        }
        if self
            .on_branches
            .iter()
            .any(|branch| status.branch.as_ref() != Some(branch))
        {
            return false;
        }
        true
    }

    /// Keep the entries whose state matches; `states` is aligned with
    /// `entries` and filtered with them. Entries that could not be read are
    /// dropped with a warning. Returns how many were removed.
    pub fn apply_states(&self, entries: &mut Vec<Entry>, states: &mut Vec<StateSlot>) -> usize {
        debug_assert_eq!(entries.len(), states.len());
        if !self.needs_local_state() {
            return 0;
        }
        let keep: Vec<bool> = entries
            .iter()
            .zip(states.iter())
            .map(|(entry, state)| match state {
                Some(Ok(state)) => self.matches_state(&state.status),
                Some(Err(err)) => {
                    tracing::warn!("cannot read {}: {err}", entry.relative_path);
                    false
                }
                None => false,
            })
            .collect();
        retain_aligned(entries, Some(states), &keep)
    }

    /// `path`: relative to the root group folder (`backend/api-gateway`).
    /// `project`: `None` for local-only folders.
    pub fn matches(&self, path: &str, project: Option<&Project>) -> bool {
        for globs in &self.globs {
            // The path itself or one of its groups.
            let mut prefixes = path
                .match_indices('/')
                .map(|(i, _)| &path[..i])
                .chain([path]);
            if !prefixes.any(|prefix| globs.is_match(prefix)) {
                return false;
            }
        }
        for name in &self.names {
            let folder = path.rsplit('/').next().unwrap_or(path);
            let found = match project {
                Some(p) => name.is_match(&p.name) || name.is_match(&p.path),
                None => name.is_match(folder),
            };
            if !found {
                return false;
            }
        }
        for topics in &self.topics {
            let Some(project) = project else {
                return false;
            };
            let found = project
                .topics
                .iter()
                .any(|topic| topics.contains(&topic.to_lowercase()));
            if !found {
                return false;
            }
        }
        true
    }

    /// Keep the matching entries. Returns how many were removed.
    pub fn apply(&self, entries: &mut Vec<Entry>, group_folder: &str) -> usize {
        if self.is_empty() {
            return 0;
        }
        let before = entries.len();
        let prefix = format!("{group_folder}/");
        entries.retain(|entry| {
            let not_cloned = matches!(entry.state, EntryState::NotCloned(_));
            if self.not_cloned && !not_cloned {
                return false;
            }
            // Nothing on disk: no git state or content to match.
            if self.needs_disk() && not_cloned {
                return false;
            }
            let path = entry
                .relative_path
                .strip_prefix(&prefix)
                .unwrap_or(&entry.relative_path);
            let project = match &entry.state {
                EntryState::Cloned(p) | EntryState::NotCloned(p) => Some(&**p),
                EntryState::LocalOnly => None,
            };
            self.matches(path, project)
        });
        before - entries.len()
    }
}

/// Keep the entries (and their states, aligned) where `keep` is true. Returns
/// how many were removed.
pub fn retain_aligned(
    entries: &mut Vec<Entry>,
    states: Option<&mut Vec<StateSlot>>,
    keep: &[bool],
) -> usize {
    let before = entries.len();
    let mut flags = keep.iter();
    entries.retain(|_| *flags.next().unwrap_or(&false));
    if let Some(states) = states {
        let mut flags = keep.iter();
        states.retain(|_| *flags.next().unwrap_or(&false));
    }
    before - entries.len()
}

fn glob(pattern: &str) -> Result<globset::Glob, FilterError> {
    let trimmed = pattern.trim_matches('/');
    let full = if trimmed.contains('/') {
        trimmed.to_string()
    } else {
        format!("**/{trimmed}")
    };
    GlobBuilder::new(&full)
        .literal_separator(true)
        .case_insensitive(true)
        .build()
        .map_err(|source| FilterError::Glob {
            pattern: pattern.to_string(),
            source,
        })
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn filters() -> Filters {
        Filters::default()
    }

    fn project(path_with_namespace: &str, name: &str, topics: &[&str]) -> Project {
        let path = path_with_namespace.rsplit('/').next().unwrap();
        serde_json::from_value(serde_json::json!({
            "id": 1, "name": name, "path": path, "path_with_namespace": path_with_namespace,
            "ssh_url_to_repo": "s", "http_url_to_repo": "h", "web_url": "w", "topics": topics
        }))
        .unwrap()
    }

    fn globs(patterns: &[&str]) -> Filter {
        Filter::new(&Filters {
            path_globs: patterns.iter().map(|p| p.to_string()).collect(),
            ..filters()
        })
        .unwrap()
    }

    #[test]
    fn empty_filter_matches_everything() {
        let filter = Filter::new(&filters()).unwrap();
        assert!(filter.is_empty());
        assert!(filter.matches("anything/here", None));
    }

    #[test]
    fn path_globs() {
        let paths = [
            "backend/api-gateway",
            "backend/team-a/billing",
            "frontend/web",
            "api-docs",
        ];
        let select = |patterns: &[&str]| -> Vec<&str> {
            let filter = globs(patterns);
            paths
                .into_iter()
                .filter(|p| filter.matches(p, None))
                .collect()
        };
        // A group selects its whole subtree.
        assert_eq!(
            select(&["backend"]),
            ["backend/api-gateway", "backend/team-a/billing"]
        );
        assert_eq!(
            select(&["backend/**"]),
            ["backend/api-gateway", "backend/team-a/billing"]
        );
        // `*` stays in one segment, but matching group `backend/team-a` selects billing.
        assert_eq!(
            select(&["backend/*"]),
            ["backend/api-gateway", "backend/team-a/billing"]
        );
        assert_eq!(select(&["backend/api-*"]), ["backend/api-gateway"]);
        // No `/`: a name at any depth.
        assert_eq!(select(&["api-*"]), ["backend/api-gateway", "api-docs"]);
        assert_eq!(select(&["billing"]), ["backend/team-a/billing"]);
        // Several globs: any.
        assert_eq!(
            select(&["web", "billing"]),
            ["backend/team-a/billing", "frontend/web"]
        );
        // Case-insensitive, slashes trimmed, braces.
        assert_eq!(select(&["/Frontend/"]), ["frontend/web"]);
        assert_eq!(
            select(&["{frontend,api-docs}"]),
            ["frontend/web", "api-docs"]
        );
        assert!(select(&["nope"]).is_empty());
    }

    #[test]
    fn name_regex() {
        let filter = Filter::new(&Filters {
            name: Some("^api-".into()),
            ..filters()
        })
        .unwrap();
        // GitLab name or path slug.
        let slug = project("g/api-gateway", "API Gateway", &[]);
        let display = project("g/gw", "api-gw", &[]);
        let other = project("g/web", "Web", &[]);
        assert!(filter.matches("api-gateway", Some(&slug)));
        assert!(filter.matches("gw", Some(&display)));
        assert!(!filter.matches("web", Some(&other)));
        // Local-only folder: its name.
        assert!(filter.matches("old/api-tool", None));
        assert!(!filter.matches("api-old/tool", None));
    }

    #[test]
    fn topics() {
        let filter = Filter::new(&Filters {
            topics: vec!["Java".into(), "go".into()],
            ..filters()
        })
        .unwrap();
        assert!(filter.matches("a", Some(&project("g/a", "a", &["java", "backend"]))));
        assert!(filter.matches("b", Some(&project("g/b", "b", &["Go"]))));
        assert!(!filter.matches("c", Some(&project("g/c", "c", &["rust"]))));
        assert!(!filter.matches("c", Some(&project("g/c", "c", &[]))));
        assert!(!filter.matches("local", None));
    }

    #[test]
    fn different_flags_must_all_match() {
        let filter = Filter::new(&Filters {
            path_globs: vec!["backend".into()],
            topics: vec!["java".into()],
            ..filters()
        })
        .unwrap();
        assert!(filter.matches("backend/a", Some(&project("g/backend/a", "a", &["java"]))));
        assert!(!filter.matches("backend/b", Some(&project("g/backend/b", "b", &["go"]))));
        assert!(!filter.matches("web/a", Some(&project("g/web/a", "a", &["java"]))));
    }

    #[test]
    fn invalid_values_and_unimplemented_flags() {
        let err = Filter::new(&Filters {
            path_globs: vec!["a/[b".into()],
            ..filters()
        })
        .unwrap_err();
        assert!(err.to_string().contains("a/[b"), "{err}");
        let err = Filter::new(&Filters {
            name: Some("(".into()),
            ..filters()
        })
        .unwrap_err();
        assert!(matches!(err, FilterError::Regex(_)));
        let err = Filter::new(&Filters {
            has_files: vec!["src/[x".into()],
            ..filters()
        })
        .unwrap_err();
        assert!(err.to_string().contains("--has-file"), "{err}");
    }

    fn entry(relative: &str, state: EntryState) -> Entry {
        Entry {
            relative_path: relative.to_string(),
            path: PathBuf::from("/ws").join(relative),
            state,
        }
    }

    fn cloned(path: &str) -> EntryState {
        EntryState::Cloned(Box::new(project(&format!("g/{path}"), path, &[])))
    }

    fn not_cloned(path: &str) -> EntryState {
        EntryState::NotCloned(Box::new(project(&format!("g/{path}"), path, &[])))
    }

    fn repo_status(branch: Option<&str>, ab: Option<(u32, u32)>, changes: u32) -> RepoStatus {
        RepoStatus {
            branch: branch.map(String::from),
            upstream: ab.map(|_| "origin/main".to_string()),
            ahead_behind: ab,
            changes,
        }
    }

    fn sets(entries: &[(&str, FilterSet)]) -> BTreeMap<String, FilterSet> {
        entries
            .iter()
            .map(|(name, set)| (name.to_string(), set.clone()))
            .collect()
    }

    fn with_sets(cli: Filters, names: &[&str], defined: &BTreeMap<String, FilterSet>) -> Filter {
        let cli = Filters {
            sets: names.iter().map(|n| n.to_string()).collect(),
            ..cli
        };
        Filter::with_sets(&cli, defined).unwrap()
    }

    #[test]
    fn named_sets_combine_with_flags() {
        use crate::config::OneOrMany;
        let defined = sets(&[
            (
                "backend",
                FilterSet {
                    filter: OneOrMany(vec!["backend".into()]),
                    ..FilterSet::default()
                },
            ),
            (
                "jvm",
                FilterSet {
                    topic: OneOrMany(vec!["java".into(), "kotlin".into()]),
                    ..FilterSet::default()
                },
            ),
        ]);
        let java = project("g/backend/a", "a", &["java"]);
        let go = project("g/backend/b", "b", &["go"]);
        let web_java = project("g/web/c", "c", &["java"]);

        let backend = with_sets(filters(), &["backend"], &defined);
        assert!(!backend.is_empty());
        assert!(backend.matches("backend/a", Some(&java)));
        assert!(!backend.matches("web/c", Some(&web_java)));

        // Set and flag: both must match (the flag does not widen the set).
        let backend_go = with_sets(
            Filters {
                topics: vec!["go".into()],
                ..filters()
            },
            &["backend"],
            &defined,
        );
        assert!(backend_go.matches("backend/b", Some(&go)));
        assert!(!backend_go.matches("backend/a", Some(&java)));

        // Two sets: all must match. Same kind in a set and a flag: both too.
        let both = with_sets(filters(), &["backend", "jvm"], &defined);
        assert!(both.matches("backend/a", Some(&java)));
        assert!(!both.matches("backend/b", Some(&go)));
        assert!(!both.matches("web/c", Some(&web_java)));
        let jvm_and_go = with_sets(
            Filters {
                topics: vec!["go".into()],
                ..filters()
            },
            &["jvm"],
            &defined,
        );
        assert!(!jvm_and_go.matches("backend/a", Some(&java)));
        assert!(!jvm_and_go.matches("backend/b", Some(&go)));
    }

    #[test]
    fn set_errors() {
        let cli = Filters {
            sets: vec!["nope".into()],
            ..filters()
        };
        let err = Filter::with_sets(&cli, &BTreeMap::new()).unwrap_err();
        assert!(err.to_string().contains("none, add [sets.<name>]"), "{err}");
        let defined = sets(&[
            ("a", FilterSet::default()),
            (
                "bad",
                FilterSet {
                    name: Some("(".into()),
                    ..FilterSet::default()
                },
            ),
        ]);
        let err = Filter::with_sets(&cli, &defined).unwrap_err();
        assert_eq!(
            err.to_string(),
            "unknown filter set \"nope\" (defined: a, bad)"
        );
        let cli = Filters {
            sets: vec!["bad".into()],
            ..filters()
        };
        let err = Filter::with_sets(&cli, &defined).unwrap_err();
        assert_eq!(err.to_string(), "filter set \"bad\"");
        let source = std::error::Error::source(&err).unwrap().to_string();
        assert_eq!(source, "invalid --name regex");
    }

    #[test]
    fn file_matcher() {
        let m = |patterns: &[&str]| {
            FileMatcher::new(&patterns.iter().map(|p| p.to_string()).collect::<Vec<_>>()).unwrap()
        };
        let root = m(&["package.json"]);
        assert!(root.matches("package.json"));
        assert!(
            !root.matches("web/package.json"),
            "plain path: from the root"
        );
        let folder = m(&["./.github/workflows/"]);
        assert!(folder.matches(".github/workflows/ci.yml"));
        assert!(!folder.matches(".github/workflows-old/ci.yml"));
        let glob = m(&["*.csproj"]);
        assert!(glob.matches("App.csproj"));
        assert!(!glob.matches("src/App.csproj"), "`*` stays in one folder");
        let deep = m(&["**/*.csproj", "Dockerfile"]);
        assert!(deep.matches("src/App/App.csproj"));
        assert!(deep.matches("App.csproj"));
        assert!(deep.matches("Dockerfile"));
        assert!(!deep.matches("docs/readme.md"));
    }

    #[tokio::test]
    async fn content_filters_on_a_repository() {
        use crate::git::tests::run_git;
        let tmp = tempfile::TempDir::new().unwrap();
        let repo = tmp.path().join("r");
        run_git(tmp.path(), &["init", "--quiet", "r"]);
        std::fs::write(repo.join("package.json"), r#"{"lodash": "4"}"#).unwrap();
        run_git(&repo, &["add", "."]);
        let with = |has_files: &[&str], contains: &[&str]| {
            Filter::new(&Filters {
                has_files: has_files.iter().map(|p| p.to_string()).collect(),
                contains: contains.iter().map(|p| p.to_string()).collect(),
                ..filters()
            })
            .unwrap()
        };
        let check = async |filter: Filter| {
            assert!(filter.needs_content() && !filter.is_empty());
            filter.matches_content(&repo).await.unwrap()
        };
        assert!(check(with(&["package.json"], &[])).await);
        assert!(!check(with(&["pom.xml"], &[])).await);
        assert!(check(with(&["pom.xml", "package.json"], &[])).await);
        assert!(check(with(&[], &["lodash"])).await);
        assert!(!check(with(&[], &["react"])).await);
        // Both flags: all must match.
        assert!(check(with(&["package.json"], &["lodash"])).await);
        assert!(!check(with(&["package.json"], &["react"])).await);
        assert!(!check(with(&["pom.xml"], &["lodash"])).await);
    }

    #[test]
    fn not_cloned_needs_no_git_state() {
        let filter = Filter::new(&Filters {
            not_cloned: true,
            ..filters()
        })
        .unwrap();
        assert!(!filter.is_empty());
        assert!(!filter.needs_local_state());
        let mut entries = vec![
            entry("g/a", cloned("a")),
            entry("g/b", not_cloned("b")),
            entry("g/c", EntryState::LocalOnly),
        ];
        assert_eq!(filter.apply(&mut entries, "g"), 2);
        assert_eq!(entries[0].relative_path, "g/b");
    }

    #[test]
    fn git_state_filters() {
        let with = |f: Filters| Filter::new(&f).unwrap();
        let dirty = with(Filters {
            dirty: true,
            ..filters()
        });
        let behind = with(Filters {
            behind: true,
            ..filters()
        });
        let on_main = with(Filters {
            on_branch: Some("main".into()),
            ..filters()
        });
        for filter in [&dirty, &behind, &on_main] {
            assert!(filter.needs_local_state());
            assert!(!filter.is_empty());
        }
        assert!(dirty.matches_state(&repo_status(Some("main"), Some((0, 0)), 2)));
        assert!(!dirty.matches_state(&repo_status(Some("main"), Some((0, 0)), 0)));
        assert!(behind.matches_state(&repo_status(Some("main"), Some((1, 3)), 0)));
        // Ahead only, no upstream, gone upstream: not behind.
        assert!(!behind.matches_state(&repo_status(Some("main"), Some((2, 0)), 0)));
        assert!(!behind.matches_state(&repo_status(Some("main"), None, 0)));
        assert!(on_main.matches_state(&repo_status(Some("main"), None, 0)));
        assert!(!on_main.matches_state(&repo_status(Some("main-2"), None, 0)));
        assert!(!on_main.matches_state(&repo_status(None, None, 0)));
        // Combined: all must match.
        let both = with(Filters {
            dirty: true,
            behind: true,
            ..filters()
        });
        assert!(both.matches_state(&repo_status(Some("main"), Some((0, 1)), 1)));
        assert!(!both.matches_state(&repo_status(Some("main"), Some((0, 1)), 0)));
    }

    #[test]
    fn apply_states_keeps_matching_and_drops_unreadable() {
        let filter = Filter::new(&Filters {
            dirty: true,
            ..filters()
        })
        .unwrap();
        let mut entries = vec![
            entry("g/a", cloned("a")),
            entry("g/b", not_cloned("b")),
            entry("g/c", EntryState::LocalOnly),
            entry("g/d", cloned("d")),
            entry("g/e", cloned("e")),
        ];
        // Not cloned projects are dropped before reading.
        assert_eq!(filter.apply(&mut entries, "g"), 1);
        let state = |changes| {
            Some(Ok(crate::local::LocalState {
                status: repo_status(Some("main"), Some((0, 0)), changes),
                last_commit: None,
            }))
        };
        let mut states = vec![state(1), state(3), state(0), Some(Err("broken".into()))];
        assert_eq!(filter.apply_states(&mut entries, &mut states), 2);
        let kept: Vec<_> = entries.iter().map(|e| e.relative_path.as_str()).collect();
        assert_eq!(kept, ["g/a", "g/c"]);
        assert_eq!(states.len(), 2);
    }

    #[test]
    fn applies_to_entries_relative_to_group_folder() {
        let entry = |relative: &str, state: EntryState| Entry {
            relative_path: relative.to_string(),
            path: PathBuf::from("/ws").join(relative),
            state,
        };
        let mut entries = vec![
            entry(
                "platform/backend/api",
                EntryState::Cloned(Box::new(project("acme/platform/backend/api", "api", &[]))),
            ),
            entry(
                "platform/web",
                EntryState::NotCloned(Box::new(project("acme/platform/web", "web", &[]))),
            ),
            entry("platform/backend/old", EntryState::LocalOnly),
        ];
        let removed = globs(&["backend"]).apply(&mut entries, "platform");
        assert_eq!(removed, 1);
        let kept: Vec<_> = entries.iter().map(|e| e.relative_path.as_str()).collect();
        assert_eq!(kept, ["platform/backend/api", "platform/backend/old"]);
        // The group folder itself is not part of the matched path.
        assert_eq!(globs(&["platform"]).apply(&mut entries, "platform"), 2);
    }
}
