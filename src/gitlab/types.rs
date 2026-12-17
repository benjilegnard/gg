//! GitLab API response types. Only the fields `gg` uses are declared, unknown
//! fields are ignored.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct User {
    pub id: u64,
    pub username: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Group {
    pub id: u64,
    pub name: String,
    pub path: String,
    /// Full path from the instance root, e.g. `groupA/groupB/backend`.
    pub full_path: String,
    pub parent_id: Option<u64>,
    pub web_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
    /// Path of the project in the workspace: from the root group folder
    /// (included), e.g. `groupB/backend/api` for root group `groupA/groupB`.
    /// `None` if the project is not inside `root_group`.
    pub fn workspace_path(&self, root_group: &str) -> Option<&str> {
        let root_group = root_group.trim_matches('/');
        self.path_with_namespace
            .strip_prefix(root_group)?
            .strip_prefix('/')?;
        let parent_len = root_group.rfind('/').map_or(0, |i| i + 1);
        Some(&self.path_with_namespace[parent_len..])
    }
}

/// A root group with all its descendant groups and projects.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
    fn deserializes_simple_representation_without_default_branch() {
        // `simple=true` omits `default_branch` for some projects, and never has `archived`.
        let p: Project = serde_json::from_value(serde_json::json!({
            "id": 1, "name": "p", "path": "p", "path_with_namespace": "a/p",
            "ssh_url_to_repo": "git@x:a/p.git", "http_url_to_repo": "https://x/a/p.git",
            "web_url": "https://x/a/p", "topics": [],
        }))
        .unwrap();
        assert_eq!(p.default_branch, None);
        assert!(!p.archived);
    }

    #[test]
    fn workspace_path() {
        let p = project("groupA/groupB/backend/api");
        assert_eq!(
            p.workspace_path("groupA/groupB"),
            Some("groupB/backend/api")
        );
        assert_eq!(
            p.workspace_path("/groupA/groupB/"),
            Some("groupB/backend/api")
        );
        assert_eq!(
            p.workspace_path("groupA"),
            Some("groupA/groupB/backend/api")
        );
        assert_eq!(p.workspace_path("groupA/group"), None);
        assert_eq!(p.workspace_path("groupA/groupB/backend/api"), None);
        assert_eq!(p.workspace_path("other"), None);
    }
}
