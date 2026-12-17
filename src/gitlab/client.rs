//! Low level GitLab REST v4 client: authentication, errors, pagination.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use futures_util::{StreamExt, TryStreamExt, future::try_join_all, stream};
use reqwest::{Response, StatusCode, Url, header::HeaderMap};
use serde::de::DeserializeOwned;
use tokio::sync::Semaphore;

use crate::auth::Token;

const USER_AGENT: &str = concat!("gg/", env!("CARGO_PKG_VERSION"));
const PER_PAGE: &str = "100";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
/// Maximum number of requests in flight per client (all listings together).
const MAX_IN_FLIGHT: usize = 8;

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
    /// Limits requests in flight, shared by clones.
    in_flight: Arc<Semaphore>,
}

/// One page of a list, with its pagination headers.
struct Page<T> {
    items: Vec<T>,
    /// `x-next-page` (offset pagination).
    next_page: Option<u32>,
    /// `x-total-pages`, omitted by GitLab above 10,000 results.
    total_pages: Option<u32>,
    /// `Link: rel="next"` target (keyset pagination).
    next_link: Option<String>,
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
        Ok(Client {
            http,
            base,
            token,
            in_flight: Arc::new(Semaphore::new(MAX_IN_FLIGHT)),
        })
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
        let _permit = self.permit().await;
        Ok(self.send(url).await?.json().await?)
    }

    /// GET every page of a JSON list, in order.
    ///
    /// Offset pagination: when GitLab gives `x-total-pages`, pages 2..N are
    /// fetched concurrently. Without it (above 10,000 results), pages are
    /// fetched in concurrent batches until one has no `x-next-page`.
    /// Keyset pagination (`Link: rel="next"` only) is sequential.
    pub async fn get_paged<T: DeserializeOwned>(
        &self,
        mut url: Url,
        query: &[(&str, &str)],
    ) -> Result<Vec<T>> {
        url.query_pairs_mut()
            .extend_pairs(query)
            .append_pair("per_page", PER_PAGE);

        let first = self.get_page::<T>(with_page(&url, 1)).await?;
        let mut items = first.items;
        let mut pages = 1;
        let mode;

        match (first.next_page, first.total_pages, first.next_link) {
            (Some(_), Some(total), _) => {
                mode = "offset, concurrent";
                let rest: Vec<Page<T>> = stream::iter(2..=total)
                    .map(|n| self.get_page(with_page(&url, n)))
                    .buffered(MAX_IN_FLIGHT)
                    .try_collect()
                    .await?;
                pages += rest.len();
                items.extend(rest.into_iter().flat_map(|page| page.items));
            }
            (Some(mut next), None, _) => {
                mode = "offset, batches";
                loop {
                    let batch = try_join_all(
                        (next..next.saturating_add(MAX_IN_FLIGHT as u32))
                            .map(|n| self.get_page::<T>(with_page(&url, n))),
                    )
                    .await?;
                    pages += batch.len();
                    let mut last = false;
                    for page in batch {
                        // Pages after the last one are empty: ignore them.
                        if !last {
                            last = page.next_page.is_none();
                            items.extend(page.items);
                        }
                    }
                    if last {
                        break;
                    }
                    next = next.saturating_add(MAX_IN_FLIGHT as u32);
                }
            }
            (None, _, Some(mut link)) => {
                mode = "keyset, sequential";
                let mut current = with_page(&url, 1);
                loop {
                    let next = self.checked_link(&link)?;
                    if next == current {
                        return Err(GitlabError::InvalidNextLink { link });
                    }
                    let page = self.get_page::<T>(next.clone()).await?;
                    pages += 1;
                    items.extend(page.items);
                    current = next;
                    match page.next_link {
                        Some(next_link) => link = next_link,
                        None => break,
                    }
                }
            }
            (None, _, None) => mode = "single page",
        }

        tracing::debug!(
            path = url.path(),
            mode,
            pages,
            items = items.len(),
            "list fetched"
        );
        Ok(items)
    }

    async fn get_page<T: DeserializeOwned>(&self, url: Url) -> Result<Page<T>> {
        let _permit = self.permit().await;
        let response = self.send(url).await?;
        let headers = response.headers();
        let number = |name| header_value(headers, name).and_then(|v| v.parse().ok());
        let next_page = number("x-next-page");
        let total_pages = number("x-total-pages");
        let next_link = header_value(headers, "link")
            .and_then(next_link)
            .map(str::to_string);
        Ok(Page {
            items: response.json().await?,
            next_page,
            total_pages,
            next_link,
        })
    }

    /// Parse a `Link` target, refusing other origins: the token must never be
    /// sent elsewhere.
    fn checked_link(&self, link: &str) -> Result<Url> {
        let invalid = || GitlabError::InvalidNextLink {
            link: link.to_string(),
        };
        let url = Url::parse(link).map_err(|_| invalid())?;
        if url.origin() != self.base.origin() {
            return Err(invalid());
        }
        Ok(url)
    }

    /// Wait for a request slot. Held until the response body is read.
    async fn permit(&self) -> tokio::sync::SemaphorePermit<'_> {
        self.in_flight
            .acquire()
            .await
            .expect("semaphore is never closed")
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

/// Non-empty, trimmed header value.
fn header_value<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty())
}

/// `url` with its `page` query parameter set to `page`.
fn with_page(url: &Url, page: u32) -> Url {
    let pairs: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(k, _)| k != "page")
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    let mut url = url.clone();
    url.query_pairs_mut()
        .clear()
        .extend_pairs(pairs)
        .append_pair("page", &page.to_string());
    url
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

    /// A list page response with pagination headers.
    fn page(ids: &[u64], next: Option<u32>, total: Option<u32>) -> ResponseTemplate {
        let items: Vec<_> = ids.iter().map(|id| serde_json::json!({"id": id})).collect();
        let mut response = ResponseTemplate::new(200)
            .insert_header(
                "x-next-page",
                next.map(|n| n.to_string()).unwrap_or_default().as_str(),
            )
            .set_body_json(items);
        if let Some(total) = total {
            response = response.insert_header("x-total-pages", total.to_string().as_str());
        }
        response
    }

    async fn mount_page(server: &MockServer, n: u32, response: ResponseTemplate) {
        Mock::given(path("/api/v4/items"))
            .and(query_param("page", n.to_string().as_str()))
            .and(query_param("per_page", "100"))
            .and(query_param("foo", "bar"))
            .respond_with(response)
            .expect(1)
            .mount(server)
            .await;
    }

    async fn fetch_ids(client: &Client) -> Vec<u64> {
        let items: Vec<Item> = client
            .get_paged(client.url(&["items"]), &[("foo", "bar")])
            .await
            .unwrap();
        items.iter().map(|i| i.id).collect()
    }

    #[tokio::test]
    async fn single_page() {
        let server = MockServer::start().await;
        mount_page(&server, 1, page(&[1, 2], None, Some(1))).await;
        assert_eq!(fetch_ids(&client(&server)).await, [1, 2]);
    }

    #[tokio::test]
    async fn offset_pages_are_fetched_concurrently_in_order() {
        let server = MockServer::start().await;
        let delay = Duration::from_millis(600);
        mount_page(&server, 1, page(&[1, 2], Some(2), Some(4))).await;
        // Slowest first: the result order must still follow the page order.
        mount_page(&server, 2, page(&[3], Some(3), Some(4)).set_delay(delay)).await;
        mount_page(
            &server,
            3,
            page(&[4], Some(4), Some(4)).set_delay(delay / 2),
        )
        .await;
        mount_page(&server, 4, page(&[5], None, Some(4))).await;

        let start = Instant::now();
        assert_eq!(fetch_ids(&client(&server)).await, [1, 2, 3, 4, 5]);
        // Concurrent: about 600 ms. Sequential: 900 ms.
        assert!(
            start.elapsed() < Duration::from_millis(850),
            "{:?}",
            start.elapsed()
        );
    }

    #[tokio::test]
    async fn offset_pages_without_totals_are_fetched_in_batches() {
        let server = MockServer::start().await;
        mount_page(&server, 1, page(&[1], Some(2), None)).await;
        mount_page(&server, 2, page(&[2], Some(3), None)).await;
        mount_page(&server, 3, page(&[3], None, None)).await;
        // Pages after the last one: empty, like GitLab.
        Mock::given(path("/api/v4/items"))
            .respond_with(page(&[], None, None))
            .with_priority(10)
            .mount(&server)
            .await;
        assert_eq!(fetch_ids(&client(&server)).await, [1, 2, 3]);
    }

    #[tokio::test]
    async fn requests_in_flight_are_limited() {
        let server = MockServer::start().await;
        let delay = Duration::from_millis(200);
        let total = 1 + 2 * MAX_IN_FLIGHT as u32;
        for n in 1..=total {
            let next = (n < total).then_some(n + 1);
            mount_page(
                &server,
                n,
                page(&[n.into()], next, Some(total)).set_delay(delay),
            )
            .await;
        }
        let start = Instant::now();
        let ids = fetch_ids(&client(&server)).await;
        assert_eq!(ids, (1..=u64::from(total)).collect::<Vec<_>>());
        // First page, then 2 full rounds of MAX_IN_FLIGHT pages.
        let elapsed = start.elapsed();
        assert!(elapsed >= delay * 3, "{elapsed:?}");
        assert!(elapsed < delay * 6, "{elapsed:?}");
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
