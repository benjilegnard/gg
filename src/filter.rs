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
//!
//! Values of one flag are alternatives (any matches); different flags must all
//! match.

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use regex::Regex;

use crate::{
    cli::Filters,
    gitlab::Project,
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
    #[error("invalid --name regex")]
    Regex(#[from] regex::Error),
    #[error("`--{0}` is not implemented yet")]
    NotImplemented(&'static str),
}

#[derive(Debug, Default)]
pub struct Filter {
    globs: Option<GlobSet>,
    name: Option<Regex>,
    /// Lowercase.
    topics: Vec<String>,
}

impl Filter {
    pub fn new(filters: &Filters) -> Result<Filter, FilterError> {
        let not_implemented = [
            ("dirty", filters.dirty),
            ("behind", filters.behind),
            ("not-cloned", filters.not_cloned),
            ("on-branch", filters.on_branch.is_some()),
            ("has-file", filters.has_file.is_some()),
            ("contains", filters.contains.is_some()),
            ("set", filters.set.is_some()),
        ];
        if let Some((flag, _)) = not_implemented.into_iter().find(|(_, used)| *used) {
            return Err(FilterError::NotImplemented(flag));
        }

        let globs = if filters.path_globs.is_empty() {
            None
        } else {
            let mut set = GlobSetBuilder::new();
            for pattern in &filters.path_globs {
                set.add(glob(pattern)?);
            }
            Some(set.build().map_err(|source| FilterError::Glob {
                pattern: filters.path_globs.join(" "),
                source,
            })?)
        };
        Ok(Filter {
            globs,
            name: filters.name.as_deref().map(Regex::new).transpose()?,
            topics: filters.topics.iter().map(|t| t.to_lowercase()).collect(),
        })
    }

    /// No filter flag given.
    pub fn is_empty(&self) -> bool {
        self.globs.is_none() && self.name.is_none() && self.topics.is_empty()
    }

    /// `path`: relative to the root group folder (`backend/api-gateway`).
    /// `project`: `None` for local-only folders.
    pub fn matches(&self, path: &str, project: Option<&Project>) -> bool {
        if let Some(globs) = &self.globs {
            // The path itself or one of its groups.
            let mut prefixes = path
                .match_indices('/')
                .map(|(i, _)| &path[..i])
                .chain([path]);
            if !prefixes.any(|prefix| globs.is_match(prefix)) {
                return false;
            }
        }
        if let Some(name) = &self.name {
            let folder = path.rsplit('/').next().unwrap_or(path);
            let found = match project {
                Some(p) => name.is_match(&p.name) || name.is_match(&p.path),
                None => name.is_match(folder),
            };
            if !found {
                return false;
            }
        }
        if !self.topics.is_empty() {
            let Some(project) = project else {
                return false;
            };
            let found = project
                .topics
                .iter()
                .any(|topic| self.topics.contains(&topic.to_lowercase()));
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
            dirty: true,
            ..filters()
        })
        .unwrap_err();
        assert_eq!(err.to_string(), "`--dirty` is not implemented yet");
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
