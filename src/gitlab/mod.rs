//! GitLab REST v4 API: client and the endpoints `gg` uses.

mod client;
mod types;

pub use client::{Client, GitlabError, Result};
pub use types::{Group, GroupTree, Project, User};

/// Options for project listing.
#[derive(Debug, Clone, Copy, Default)]
pub struct ProjectListOptions {
    /// Include archived projects (skipped by default).
    pub include_archived: bool,
}

impl Client {
    /// The user owning the token.
    pub async fn current_user(&self) -> Result<User> {
        self.get(self.url(&["user"])).await
    }

    /// A group, by full path (e.g. `groupA/groupB`).
    pub async fn group(&self, full_path: &str) -> Result<Group> {
        self.get(self.url(&["groups", full_path])).await
    }

    /// All descendant groups of a group (all levels, not only direct children).
    pub async fn descendant_groups(&self, full_path: &str) -> Result<Vec<Group>> {
        self.get_paged(
            self.url(&["groups", full_path, "descendant_groups"]),
            &[("order_by", "path"), ("sort", "asc")],
        )
        .await
    }

    /// All projects of a group and its descendant groups. Projects shared with
    /// the group from elsewhere are excluded: they are not part of the tree.
    ///
    /// Archived projects are skipped by default, using the `simple`
    /// representation: much cheaper for GitLab to build and smaller, but it has
    /// no `archived` field. With `include_archived`, the full representation is
    /// used so that `Project::archived` stays accurate.
    pub async fn group_projects(
        &self,
        full_path: &str,
        options: ProjectListOptions,
    ) -> Result<Vec<Project>> {
        let mut query = vec![
            ("include_subgroups", "true"),
            ("with_shared", "false"),
            ("order_by", "path"),
            ("sort", "asc"),
        ];
        if !options.include_archived {
            query.extend([("archived", "false"), ("simple", "true")]);
        }
        self.get_paged(self.url(&["groups", full_path, "projects"]), &query)
            .await
    }

    /// A root group with all its descendant groups and projects. The three
    /// listings run concurrently.
    pub async fn group_tree(
        &self,
        full_path: &str,
        options: ProjectListOptions,
    ) -> Result<GroupTree> {
        let (root, subgroups, projects) = tokio::try_join!(
            self.group(full_path),
            self.descendant_groups(full_path),
            self.group_projects(full_path, options),
        )?;
        Ok(GroupTree {
            root,
            subgroups,
            projects,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::{Token, TokenSource};
    use serde_json::json;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{path, query_param, query_param_is_missing},
    };

    fn group(id: u64, full_path: &str, parent_id: Option<u64>) -> serde_json::Value {
        let path = full_path.rsplit('/').next().unwrap();
        json!({
            "id": id, "name": path, "path": path, "full_path": full_path,
            "parent_id": parent_id, "web_url": format!("https://x/groups/{full_path}"),
        })
    }

    fn project(id: u64, path_with_namespace: &str) -> serde_json::Value {
        let path = path_with_namespace.rsplit('/').next().unwrap();
        json!({
            "id": id, "name": path, "path": path, "path_with_namespace": path_with_namespace,
            "default_branch": "main", "ssh_url_to_repo": format!("git@x:{path_with_namespace}.git"),
            "http_url_to_repo": format!("https://x/{path_with_namespace}.git"),
            "web_url": format!("https://x/{path_with_namespace}"), "archived": false, "topics": ["deps"],
        })
    }

    async fn setup() -> (MockServer, Client) {
        let server = MockServer::start().await;
        let client = Client::new(&server.uri(), Token::new("t".into(), TokenSource::Env)).unwrap();
        (server, client)
    }

    #[tokio::test]
    async fn current_user() {
        let (server, client) = setup().await;
        Mock::given(path("/api/v4/user"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                json!({"id": 1, "username": "jdoe", "name": "J. Doe", "state": "active"}),
            ))
            .mount(&server)
            .await;
        assert_eq!(client.current_user().await.unwrap().username, "jdoe");
    }

    #[tokio::test]
    async fn group_projects_skips_archived_and_shared() {
        let (server, client) = setup().await;
        Mock::given(path("/api/v4/groups/a%2Fb/projects"))
            .and(query_param("include_subgroups", "true"))
            .and(query_param("with_shared", "false"))
            .and(query_param("archived", "false"))
            .and(query_param("simple", "true"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([project(1, "a/b/p")])))
            .expect(1)
            .mount(&server)
            .await;
        let projects = client
            .group_projects("a/b", ProjectListOptions::default())
            .await
            .unwrap();
        assert_eq!(projects[0].topics, ["deps"]);
    }

    #[tokio::test]
    async fn group_projects_can_include_archived() {
        let (server, client) = setup().await;
        Mock::given(path("/api/v4/groups/a/projects"))
            .and(query_param_is_missing("archived"))
            .and(query_param_is_missing("simple"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .expect(1)
            .mount(&server)
            .await;
        let options = ProjectListOptions {
            include_archived: true,
        };
        assert!(
            client
                .group_projects("a", options)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn group_tree() {
        let (server, client) = setup().await;
        Mock::given(path("/api/v4/groups/a%2Fb"))
            .respond_with(ResponseTemplate::new(200).set_body_json(group(1, "a/b", None)))
            .mount(&server)
            .await;
        Mock::given(path("/api/v4/groups/a%2Fb/descendant_groups"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                group(2, "a/b/backend", Some(1)),
                group(3, "a/b/backend/core", Some(2)),
            ])))
            .mount(&server)
            .await;
        Mock::given(path("/api/v4/groups/a%2Fb/projects"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                project(10, "a/b/backend/api"),
                project(11, "a/b/backend/core/lib"),
            ])))
            .mount(&server)
            .await;

        let tree = client
            .group_tree("a/b", ProjectListOptions::default())
            .await
            .unwrap();
        assert_eq!(tree.root.id, 1);
        assert_eq!(tree.subgroups.len(), 2);
        let relative: Vec<_> = tree
            .projects
            .iter()
            .filter_map(|p| p.workspace_path(&tree.root.full_path))
            .collect();
        assert_eq!(relative, ["b/backend/api", "b/backend/core/lib"]);
    }

    #[tokio::test]
    async fn group_tree_fails_on_missing_group() {
        let (server, client) = setup().await;
        Mock::given(path("/api/v4/groups/nope"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        let err = client
            .group_tree("nope", ProjectListOptions::default())
            .await
            .unwrap_err();
        assert!(matches!(err, GitlabError::NotFound { .. }), "{err}");
    }
}
