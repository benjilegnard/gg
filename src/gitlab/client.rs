//! Low level GitLab REST v4 client: authentication, errors, pagination.

use std::time::{Duration, Instant};

use reqwest::{Response, StatusCode, Url, header::HeaderMap};
use serde::de::DeserializeOwned;

use crate::auth::Token;

const USER_AGENT: &str = concat!("gg/", env!("CARGO_PKG_VERSION"));
const PER_PAGE: &str = "100";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, thiserror::Error)]
pub enum GitlabError {
    #[error("invalid GitLab host {host:?}: {message}")]
    InvalidHost { host: String, message: String },
    #[error("request to GitLab failed")]
    Request(#[from] reqwest::Error),
    #[error("GitLab authentication failed (401) on {url}: check your token")]
    Unauthorized { url: Url },
    #[error("not found on GitLab (404): {url} (check the path and your token permissions)")]
    NotFound { url: Url },
    #[error("GitLab returned {status} on {url}: {message}")]
    Status {
        status: StatusCode,
        url: Url,
        message: String,
    },
    #[error("GitLab returned an invalid pagination link: {link}")]
    InvalidNextLink { link: String },
}

pub type Result<T, E = GitlabError> = std::result::Result<T, E>;

/// Authenticated GitLab API client. Cheap to clone (shares the connection pool).
#[derive(Debug, Clone)]
pub struct Client {
    http: reqwest::Client,
    /// `<host>/api/v4`, without trailing slash.
    base: Url,
    token: Token,
}

impl Client {
    /// Create a client for `host` (e.g. `https://gitlab.example.com`, a sub path
    /// is allowed). Does not make any request.
    pub fn new(host: &str, token: Token) -> Result<Self> {
        let invalid = |message: &str| GitlabError::InvalidHost {
            host: host.to_string(),
            message: message.to_string(),
        };
        let mut base = Url::parse(host).map_err(|err| invalid(&err.to_string()))?;
        if !matches!(base.scheme(), "http" | "https") {
            return Err(invalid("scheme must be http or https"));
        }
        base.set_query(None);
        base.set_fragment(None);
        base.path_segments_mut()
            .map_err(|()| invalid("not a base URL"))?
            .pop_if_empty()
            .extend(["api", "v4"]);

        let http = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .build()?;
        Ok(Client { http, base, token })
    }

    /// API URL for the given path segments. Each segment is percent-encoded,
    /// so a group full path like `a/b` is one segment (`a%2Fb`).
    pub fn url(&self, segments: &[&str]) -> Url {
        let mut url = self.base.clone();
        url.path_segments_mut()
            .expect("base URL checked in Client::new")
            .extend(segments);
        url
    }

    /// GET a single JSON resource.
    pub async fn get<T: DeserializeOwned>(&self, url: Url) -> Result<T> {
        Ok(self.send(url).await?.json().await?)
    }

    /// GET every page of a JSON list.
    ///
    /// Follows `x-next-page` (offset pagination), or the `Link: rel="next"`
    /// header (keyset pagination) when `x-next-page` is absent.
    pub async fn get_paged<T: DeserializeOwned>(
        &self,
        mut url: Url,
        query: &[(&str, &str)],
    ) -> Result<Vec<T>> {
        url.query_pairs_mut()
            .extend_pairs(query)
            .append_pair("per_page", PER_PAGE)
            .append_pair("page", "1");

        let mut items = Vec::new();
        let mut pages = 0;
        loop {
            let response = self.send(url.clone()).await?;
            let next = next_page_url(response.headers(), &url, &self.base)?;
            items.extend(response.json::<Vec<T>>().await?);
            pages += 1;
            match next {
                Some(next) if next != url => url = next,
                Some(next) => {
                    return Err(GitlabError::InvalidNextLink {
                        link: next.to_string(),
                    });
                }
                None => {
                    tracing::debug!(
                        path = url.path(),
                        pages,
                        items = items.len(),
                        "list fetched"
                    );
                    return Ok(items);
                }
            }
        }
    }

    async fn send(&self, url: Url) -> Result<Response> {
        let start = Instant::now();
        // The token is in a header: never log headers.
        let result = self
            .http
            .get(url.clone())
            .header("PRIVATE-TOKEN", self.token.secret())
            .send()
            .await;
        let elapsed_ms = start.elapsed().as_millis();
        match &result {
            Ok(response) => {
                let status = response.status().as_u16();
                tracing::debug!(%url, status, elapsed_ms, "GET");
            }
            Err(err) => tracing::debug!(%url, elapsed_ms, error = %err, "GET failed"),
        }
        check_status(result?).await
    }
}

async fn check_status(response: Response) -> Result<Response> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let url = response.url().clone();
    match status {
        StatusCode::UNAUTHORIZED => Err(GitlabError::Unauthorized { url }),
        StatusCode::NOT_FOUND => Err(GitlabError::NotFound { url }),
        _ => {
            let body = response.text().await.unwrap_or_default();
            Err(GitlabError::Status {
                status,
                url,
                message: error_message(&body),
            })
        }
    }
}

/// Extract a readable message from a GitLab error body
/// (`{"message": ...}` or `{"error": ...}`), or a truncated raw body.
fn error_message(body: &str) -> String {
    if let Ok(serde_json::Value::Object(map)) = serde_json::from_str(body)
        && let Some(value) = map.get("message").or_else(|| map.get("error"))
    {
        return match value {
            serde_json::Value::String(s) => s.clone(),
            other => other.to_string(),
        };
    }
    let body = body.trim();
    match body.char_indices().nth(200) {
        Some((cut, _)) => format!("{}...", &body[..cut]),
        None if body.is_empty() => "(empty response)".to_string(),
        None => body.to_string(),
    }
}

/// URL of the next page, if any.
fn next_page_url(headers: &HeaderMap, current: &Url, base: &Url) -> Result<Option<Url>> {
    let header = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|v| !v.is_empty())
    };

    if let Some(page) = header("x-next-page") {
        let mut next = current.clone();
        let pairs: Vec<(String, String)> = current
            .query_pairs()
            .filter(|(k, _)| k != "page")
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        next.query_pairs_mut()
            .clear()
            .extend_pairs(pairs)
            .append_pair("page", page);
        return Ok(Some(next));
    }

    let Some(link) = header("link").and_then(next_link) else {
        return Ok(None);
    };
    let invalid = || GitlabError::InvalidNextLink {
        link: link.to_string(),
    };
    let next = Url::parse(link).map_err(|_| invalid())?;
    // Never send the token to another origin.
    if next.origin() != base.origin() {
        return Err(invalid());
    }
    Ok(Some(next))
}

/// Target of the `rel="next"` entry of a `Link` header.
fn next_link(header: &str) -> Option<&str> {
    let mut rest = header;
    while let Some(start) = rest.find('<') {
        let end = start + rest[start..].find('>')?;
        let target = &rest[start + 1..end];
        rest = &rest[end + 1..];
        let params = &rest[..rest.find('<').unwrap_or(rest.len())];
        let is_next = params
            .split([';', ','])
            .filter_map(|p| p.trim().strip_prefix("rel="))
            .any(|rel| {
                rel.trim_matches('"')
                    .split_whitespace()
                    .any(|r| r == "next")
            });
        if is_next {
            return Some(target);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::{Token, TokenSource};
    use serde::Deserialize;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{header, header_regex, method, path, query_param},
    };

    #[derive(Debug, Deserialize, PartialEq)]
    struct Item {
        id: u64,
    }

    fn token() -> Token {
        Token::new("test-token".into(), TokenSource::Env)
    }

    fn client(server: &MockServer) -> Client {
        Client::new(&server.uri(), token()).unwrap()
    }

    #[test]
    fn builds_urls() {
        let client = Client::new("https://gitlab.example.com/", token()).unwrap();
        let url = client.url(&["groups", "a/b c", "projects"]);
        assert_eq!(
            url.as_str(),
            "https://gitlab.example.com/api/v4/groups/a%2Fb%20c/projects"
        );

        let client = Client::new("https://example.com/gitlab", token()).unwrap();
        assert_eq!(
            client.url(&["user"]).as_str(),
            "https://example.com/gitlab/api/v4/user"
        );
    }

    #[test]
    fn rejects_invalid_hosts() {
        for host in ["gitlab.example.com", "ftp://gitlab.example.com", ""] {
            assert!(
                matches!(
                    Client::new(host, token()),
                    Err(GitlabError::InvalidHost { .. })
                ),
                "{host}"
            );
        }
    }

    #[test]
    fn parses_link_header() {
        let header = r#"<https://x/api?page=2>; rel="next", <https://x/api?page=1>; rel="first""#;
        assert_eq!(next_link(header), Some("https://x/api?page=2"));
        let header = r#"<https://x/a?page=1>; rel="first", <https://x/a?b=1,2>; rel="next""#;
        assert_eq!(next_link(header), Some("https://x/a?b=1,2"));
        assert_eq!(next_link(r#"<https://x/a>; rel="prev""#), None);
        assert_eq!(next_link(""), None);
    }

    #[test]
    fn extracts_error_messages() {
        assert_eq!(
            error_message(r#"{"message":"403 Forbidden"}"#),
            "403 Forbidden"
        );
        assert_eq!(
            error_message(r#"{"message":{"name":["taken"]}}"#),
            r#"{"name":["taken"]}"#
        );
        assert_eq!(
            error_message(r#"{"error":"insufficient_scope"}"#),
            "insufficient_scope"
        );
        assert_eq!(error_message(""), "(empty response)");
        assert_eq!(error_message(&"x".repeat(300)).len(), 203);
    }

    #[tokio::test]
    async fn accepts_and_decodes_gzip() {
        use flate2::{Compression, write::GzEncoder};
        use std::io::Write;

        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(br#"{"id": 42}"#).unwrap();
        let body = encoder.finish().unwrap();

        let server = MockServer::start().await;
        Mock::given(path("/api/v4/thing"))
            .and(header_regex("accept-encoding", "gzip"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-encoding", "gzip")
                    .insert_header("content-type", "application/json")
                    .set_body_bytes(body),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = client(&server);
        let item: Item = client.get(client.url(&["thing"])).await.unwrap();
        assert_eq!(item, Item { id: 42 });
    }

    #[tokio::test]
    async fn sends_token_and_decodes() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v4/thing"))
            .and(header("PRIVATE-TOKEN", "test-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": 7})))
            .expect(1)
            .mount(&server)
            .await;
        let client = client(&server);
        let item: Item = client.get(client.url(&["thing"])).await.unwrap();
        assert_eq!(item, Item { id: 7 });
    }

    #[tokio::test]
    async fn follows_offset_pagination() {
        let server = MockServer::start().await;
        Mock::given(path("/api/v4/items"))
            .and(query_param("page", "1"))
            .and(query_param("per_page", "100"))
            .and(query_param("foo", "bar"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("x-next-page", "2")
                    .set_body_json(serde_json::json!([{"id": 1}, {"id": 2}])),
            )
            .mount(&server)
            .await;
        Mock::given(path("/api/v4/items"))
            .and(query_param("page", "2"))
            .and(query_param("foo", "bar"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("x-next-page", "")
                    .set_body_json(serde_json::json!([{"id": 3}])),
            )
            .mount(&server)
            .await;
        let client = client(&server);
        let items: Vec<Item> = client
            .get_paged(client.url(&["items"]), &[("foo", "bar")])
            .await
            .unwrap();
        assert_eq!(items.iter().map(|i| i.id).collect::<Vec<_>>(), [1, 2, 3]);
    }

    #[tokio::test]
    async fn follows_keyset_pagination() {
        let server = MockServer::start().await;
        let next = format!("{}/api/v4/items?cursor=abc", server.uri());
        Mock::given(path("/api/v4/items"))
            .and(query_param("page", "1"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("link", format!(r#"<{next}>; rel="next""#).as_str())
                    .set_body_json(serde_json::json!([{"id": 1}])),
            )
            .mount(&server)
            .await;
        Mock::given(path("/api/v4/items"))
            .and(query_param("cursor", "abc"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([{"id": 2}])))
            .mount(&server)
            .await;
        let client = client(&server);
        let items: Vec<Item> = client.get_paged(client.url(&["items"]), &[]).await.unwrap();
        assert_eq!(items.iter().map(|i| i.id).collect::<Vec<_>>(), [1, 2]);
    }

    #[tokio::test]
    async fn refuses_next_link_to_other_origin() {
        let server = MockServer::start().await;
        Mock::given(path("/api/v4/items"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("link", r#"<https://evil.example.com/steal>; rel="next""#)
                    .set_body_json(serde_json::json!([])),
            )
            .mount(&server)
            .await;
        let client = client(&server);
        let err = client
            .get_paged::<Item>(client.url(&["items"]), &[])
            .await
            .unwrap_err();
        assert!(matches!(err, GitlabError::InvalidNextLink { .. }), "{err}");
    }

    #[tokio::test]
    async fn maps_error_statuses() {
        let server = MockServer::start().await;
        Mock::given(path("/api/v4/unauthorized"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;
        Mock::given(path("/api/v4/missing"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        Mock::given(path("/api/v4/forbidden"))
            .respond_with(
                ResponseTemplate::new(403)
                    .set_body_json(serde_json::json!({"message": "403 Forbidden"})),
            )
            .mount(&server)
            .await;
        let client = client(&server);
        let get = |p: &'static str| {
            let client = client.clone();
            async move { client.get::<Item>(client.url(&[p])).await.unwrap_err() }
        };
        assert!(matches!(
            get("unauthorized").await,
            GitlabError::Unauthorized { .. }
        ));
        assert!(matches!(get("missing").await, GitlabError::NotFound { .. }));
        let err = get("forbidden").await;
        assert!(
            matches!(&err, GitlabError::Status { status, message, .. }
                if *status == StatusCode::FORBIDDEN && message == "403 Forbidden"),
            "{err}"
        );
    }
}
