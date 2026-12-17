//! GitLab API response types. Only the fields `gg` uses are declared, unknown
//! fields are ignored.

use serde::Deserialize;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct User {
    pub id: u64,
    pub username: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Group {
    pub id: u64,
    pub name: String,
    pub path: String,
    /// Full path from the instance root, e.g. `groupA/groupB/backend`.
    pub full_path: String,
    pub parent_id: Option<u64>,
    pub web_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Project {
    pub id: u64,
    pub name: String,
    pub path: String,
    /// Full path from the instance root, e.g. `groupA/groupB/backend/api-gateway`.
    pub path_with_namespace: String,
    /// `None` for empty repositories.
    pub default_branch: Option<String>,
    pub ssh_url_to_repo: String,
    pub http_url_to_repo: String,
    pub web_url: String,
    #[serde(default)]
    pub archived: bool,
    #[serde(default)]
    pub topics: Vec<String>,
}

impl Project {
    /// Path of the project relative to the `root` group full path, e.g.
    /// `backend/api-gateway` for root `groupA/groupB`. `None` if the project is
    /// not inside `root`.
    pub fn relative_path(&self, root: &str) -> Option<&str> {
        self.path_with_namespace
            .strip_prefix(root.trim_matches('/'))?
            .strip_prefix('/')
    }
}

/// A root group with all its descendant groups and projects.
#[derive(Debug, Clone)]
pub struct GroupTree {
    pub root: Group,
    /// All descendant groups (not only direct children), unordered.
    pub subgroups: Vec<Group>,
    /// All projects of the root group and its descendants, unordered.
    pub projects: Vec<Project>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(path_with_namespace: &str) -> Project {
        serde_json::from_value(serde_json::json!({
            "id": 1,
            "name": "p",
            "path": "p",
            "path_with_namespace": path_with_namespace,
            "default_branch": null,
            "ssh_url_to_repo": "git@x:p.git",
            "http_url_to_repo": "https://x/p.git",
            "web_url": "https://x/p",
            "extra_field": {"ignored": true},
        }))
        .unwrap()
    }

    #[test]
    fn deserializes_with_defaults() {
        let p = project("a/b");
        assert!(!p.archived);
        assert!(p.topics.is_empty());
        assert_eq!(p.default_branch, None);
    }

    #[test]
    fn relative_path() {
        let p = project("groupA/groupB/backend/api");
        assert_eq!(p.relative_path("groupA/groupB"), Some("backend/api"));
        assert_eq!(p.relative_path("/groupA/groupB/"), Some("backend/api"));
        assert_eq!(p.relative_path("groupA/group"), None);
        assert_eq!(p.relative_path("other"), None);
    }
}
