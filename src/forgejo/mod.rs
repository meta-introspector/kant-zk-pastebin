//! Forgejo as a database: a typed object layer over its REST API.
//!
//! The pastebin's forge tile needs the same objects the Forgejo web UI shows —
//! repositories, issues, pull requests, comments, labels, users, commits — as
//! *data*. Forgejo already models them; its REST API is a schema whose table
//! names are URLs. This module is the typed layer over that schema, so a tile
//! asks `forgejo.issues(&repo).state(Open).all().await` and gets `Vec<Issue>`
//! back instead of walking a `serde_json::Value` by hand.
//!
//! Three rules shape it:
//!
//!   * **A paste picks the row, never the host.** [`RepoRef`] validates the
//!     one part of a paste's text that becomes a URL, and the forge's address
//!     comes from `FORGEJO_URL` alone. No paste can point the server at another
//!     host.
//!   * **Transport is a seam.** [`Transfer`] is the only thing that touches the
//!     network, so every query and model is tested against recorded replies —
//!     the tests in this module never open a socket.
//!   * **Rows decode lazily and tolerantly.** Forgejo's payloads differ by
//!     endpoint and by version (a label is an object in one reply and a name in
//!     another; a repository is nested in one and implied by the request in the
//!     next), so models default every field they can and report a *decode*
//!     error, not an empty row, when a reply is not what was asked for.
//!
//! ## Using it
//!
//! ```ignore
//! let forgejo = forgejo::client_from_env();
//! let repo = forgejo::RepoRef::parse("mdupont/kant")?;
//!
//! let open = forgejo.issues(&repo).state(AnyState::Open).limit(10).all().await?;
//! for issue in open {
//!     println!("{} {}", issue.key(), issue.title);       // mdupont/kant#12 a tile
//! }
//!
//! let pulls = forgejo.pulls(&repo).state(AnyState::All).page().await?;
//! println!("{} of {}", pulls.items.len(), pulls.total.unwrap_or(0));
//! ```
//!
//! ## What this is not
//!
//! There is no schema to migrate and no connection pool: Forgejo is the
//! database and it stays the only copy. `Client` keeps no cache, so a query is
//! always a request — a tile that wants to be fast reads one page and renders
//! it rather than mirroring the forge.

pub mod model;
pub mod query;

pub use model::*;
pub use query::{Page, Select};

use futures_util::future::BoxFuture;
use serde_json::Value;

/// Rows per request when the caller does not say. Forgejo's own default is 30;
/// matching it keeps an unqualified query cheap.
pub const DEFAULT_LIMIT: u32 = 30;

/// The API prefix every path hangs off.
pub const API: &str = "/api/v1";

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// What can go wrong reading the forge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The request never produced a reply (DNS, TLS, refused, timeout).
    Transport(String),
    /// Forgejo answered, and said no.
    Http { status: u16, message: String },
    /// Forgejo answered with something that is not the row asked for.
    Decode(String),
    /// The caller (usually a paste) named something that is not a repository.
    Input(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Transport(e) => write!(f, "forgejo transport: {}", e),
            Error::Http { status, message } => {
                write!(f, "forgejo answered {}: {}", status, message)
            }
            Error::Decode(e) => write!(f, "forgejo reply: {}", e),
            Error::Input(e) => write!(f, "{}", e),
        }
    }
}

impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;

// ---------------------------------------------------------------------------
// Requests and replies
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
    Patch,
    Put,
    Delete,
}

impl Method {
    pub fn as_str(self) -> &'static str {
        match self {
            Method::Get => "GET",
            Method::Post => "POST",
            Method::Patch => "PATCH",
            Method::Put => "PUT",
            Method::Delete => "DELETE",
        }
    }
}

/// One API call, as the transport will make it. Paths are relative to the API
/// prefix (`/api/v1`) and carry no host.
#[derive(Debug, Clone, PartialEq)]
pub struct Request {
    pub method: Method,
    /// `/repos/{owner}/{name}/issues`, say.
    pub path: String,
    pub query: Vec<(String, String)>,
    pub body: Option<Value>,
}

impl Request {
    pub fn get(path: impl Into<String>) -> Self {
        Self {
            method: Method::Get,
            path: path.into(),
            query: Vec::new(),
            body: None,
        }
    }

    pub fn post(path: impl Into<String>, body: Value) -> Self {
        Self {
            method: Method::Post,
            path: path.into(),
            query: Vec::new(),
            body: Some(body),
        }
    }

    pub fn with_query(mut self, query: Vec<(String, String)>) -> Self {
        self.query = query;
        self
    }

    /// The value of one query parameter, for tests and logs.
    pub fn param(&self, key: &str) -> Option<&str> {
        self.query
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }
}

/// What came back: status, headers, and the body as text (every endpoint here
/// is JSON).
#[derive(Debug, Clone, PartialEq)]
pub struct Reply {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl Reply {
    pub fn json(status: u16, value: Value) -> Self {
        Self {
            status,
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: value.to_string(),
        }
    }

    pub fn text(status: u16, body: impl Into<String>) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: body.into(),
        }
    }

    /// A header, matched case-insensitively the way HTTP does.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }

    pub fn parse_json(&self) -> Result<Value> {
        serde_json::from_str(&self.body)
            .map_err(|e| Error::Decode(format!("{} ({} bytes)", e, self.body.len())))
    }

    /// Forgejo's error text: `{"message": "..."}`, or the body when it is not
    /// JSON. Never the whole body: an error page can be megabytes.
    fn error_message(&self) -> String {
        if let Ok(value) = serde_json::from_str::<Value>(&self.body) {
            if let Some(message) = value.get("message").and_then(|m| m.as_str()) {
                return message.to_string();
            }
        }
        self.body.chars().take(200).collect()
    }
}

// ---------------------------------------------------------------------------
// The transport seam
// ---------------------------------------------------------------------------

/// The part that actually talks HTTP. Everything above it is testable without
/// a socket.
pub trait Transfer: Send + Sync {
    fn send<'a>(&'a self, request: Request) -> BoxFuture<'a, Result<Reply>>;
}

/// The real one: reqwest over rustls, with the forge's base address and token.
pub struct Http {
    http: reqwest::Client,
    base: String,
    token: Option<String>,
}

impl Http {
    /// `base` is the forge's address *without* `/api/v1`; a trailing slash is
    /// folded away so joining is unambiguous.
    pub fn new(base: impl Into<String>, token: Option<String>) -> Self {
        let http = reqwest::Client::builder()
            .user_agent("kant-pastebin/forgejo")
            .timeout(std::time::Duration::from_secs(15))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            http,
            base: base.into().trim_end_matches('/').to_string(),
            token: token.filter(|t| !t.trim().is_empty()),
        }
    }

    /// Address and token from the environment: `FORGEJO_URL` (default
    /// `http://127.0.0.1:3000`) and `FORGEJO_TOKEN` (optional — public
    /// repositories read without one).
    pub fn from_env() -> Self {
        let base = std::env::var("FORGEJO_URL")
            .ok()
            .filter(|u| !u.trim().is_empty())
            .unwrap_or_else(|| "http://127.0.0.1:3000".to_string());
        Self::new(base, std::env::var("FORGEJO_TOKEN").ok())
    }
}

impl Transfer for Http {
    fn send<'a>(&'a self, request: Request) -> BoxFuture<'a, Result<Reply>> {
        Box::pin(async move {
            let url = format!("{}{}", self.base, request.path);
            let method = match request.method {
                Method::Get => reqwest::Method::GET,
                Method::Post => reqwest::Method::POST,
                Method::Patch => reqwest::Method::PATCH,
                Method::Put => reqwest::Method::PUT,
                Method::Delete => reqwest::Method::DELETE,
            };
            let mut builder = self.http.request(method, &url).query(&request.query);
            if let Some(token) = &self.token {
                builder = builder.header("Authorization", format!("token {}", token));
            }
            if let Some(body) = &request.body {
                builder = builder.json(body);
            }

            let response = builder
                .send()
                .await
                .map_err(|e| Error::Transport(format!("{} {}: {}", request.method.as_str(), url, e)))?;
            let status = response.status().as_u16();
            log::debug!(
                "forgejo {} {} {} -> {}",
                request.method.as_str(),
                url,
                request
                    .query
                    .iter()
                    .map(|(k, v)| format!("{}={}", k, v))
                    .collect::<Vec<_>>()
                    .join("&"),
                status
            );
            let headers = response
                .headers()
                .iter()
                .map(|(k, v)| {
                    (
                        k.as_str().to_string(),
                        v.to_str().unwrap_or_default().to_string(),
                    )
                })
                .collect();
            let body = response.text().await.map_err(|e| {
                Error::Transport(format!("reading {} {}: {}", request.method.as_str(), url, e))
            })?;
            Ok(Reply {
                status,
                headers,
                body,
            })
        })
    }
}

// ---------------------------------------------------------------------------
// The client
// ---------------------------------------------------------------------------

/// A handle on the forge: one transport, one base address, no state.
pub struct Client<T: Transfer> {
    transport: T,
}

/// `Client<Http>`, configured from the environment.
pub fn client_from_env() -> Client<Http> {
    Client::new(Http::from_env())
}

/// A client over any transport — the seam the tests use.
pub fn client_with<T: Transfer>(
    transport: T,
    _base: &str,
    _token: Option<String>,
) -> Client<T> {
    Client::new(transport)
}

impl<T: Transfer> Client<T> {
    pub fn new(transport: T) -> Self {
        Self { transport }
    }

    /// Send one request and turn a refusal into an error. This is the only
    /// place a status code is interpreted.
    pub async fn send(&self, mut request: Request) -> Result<Reply> {
        if !request.path.starts_with(API) {
            request.path = format!("{}{}", API, request.path);
        }
        let reply = self.transport.send(request.clone()).await?;
        if reply.is_success() {
            return Ok(reply);
        }
        Err(Error::Http {
            status: reply.status,
            message: reply.error_message(),
        })
    }

    /// One GET, decoded. For the endpoints this layer has no model for.
    pub async fn get_json(&self, path: &str, query: Vec<(String, String)>) -> Result<Value> {
        let reply = self.send(Request::get(path).with_query(query)).await?;
        reply.parse_json()
    }

    // -- repositories -------------------------------------------------------

    /// One repository, by the ref a paste gave.
    pub fn repo(&self, repo: &RepoRef) -> Select<'_, T, Repo> {
        Select::new(self, repo.api_path())
    }

    /// Repositories, searched. Forgejo's search endpoint wraps its rows in
    /// `{"ok": true, "data": [...]}`, unlike every table below it.
    pub fn repos(&self) -> Select<'_, T, Repo> {
        Select::new(self, "/repos/search").within("data")
    }

    // -- issues and pull requests ------------------------------------------

    pub fn issues(&self, repo: &RepoRef) -> Select<'_, T, Issue> {
        Select::new(self, format!("{}/issues", repo.api_path()))
    }

    /// One issue, by number. Two issues in different repositories share a
    /// number, which is why the repository is part of the path.
    pub fn issue(&self, repo: &RepoRef, number: i64) -> Select<'_, T, Issue> {
        Select::new(self, format!("{}/issues/{}", repo.api_path(), number))
    }

    pub fn issue_comments(&self, repo: &RepoRef, number: i64) -> Select<'_, T, Comment> {
        Select::new(
            self,
            format!("{}/issues/{}/comments", repo.api_path(), number),
        )
    }

    pub fn pulls(&self, repo: &RepoRef) -> Select<'_, T, Pull> {
        Select::new(self, format!("{}/pulls", repo.api_path()))
    }

    pub fn pull(&self, repo: &RepoRef, number: i64) -> Select<'_, T, Pull> {
        Select::new(self, format!("{}/pulls/{}", repo.api_path(), number))
    }

    // -- the rest of a repository ------------------------------------------

    pub fn labels(&self, repo: &RepoRef) -> Select<'_, T, Label> {
        Select::new(self, format!("{}/labels", repo.api_path()))
    }

    pub fn milestones(&self, repo: &RepoRef) -> Select<'_, T, Milestone> {
        Select::new(self, format!("{}/milestones", repo.api_path()))
    }

    pub fn branches(&self, repo: &RepoRef) -> Select<'_, T, Branch> {
        Select::new(self, format!("{}/branches", repo.api_path()))
    }

    pub fn commits(&self, repo: &RepoRef) -> Select<'_, T, Commit> {
        Select::new(self, format!("{}/commits", repo.api_path()))
    }

    pub fn user(&self, login: &str) -> Select<'_, T, User> {
        Select::new(self, format!("/users/{}", login))
    }
}

/// A transport that records what it was asked and answers from a queue, so a
/// query can be asserted without a forge being up.
#[cfg(test)]
pub mod testing {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct State {
        requests: Vec<Request>,
        replies: VecDeque<Reply>,
    }

    /// The shared log of a [`MemoryTransport`]: queue a reply, then read back
    /// the requests that were made.
    #[derive(Clone, Default)]
    pub struct Recorder(Arc<Mutex<State>>);

    impl Recorder {
        pub fn respond(&self, reply: Reply) {
            self.0.lock().unwrap().replies.push_back(reply);
        }

        /// Take the requests made since the last call.
        pub fn take(&self) -> Vec<Request> {
            std::mem::take(&mut self.0.lock().unwrap().requests)
        }
    }

    pub struct MemoryTransport {
        recorder: Recorder,
    }

    impl MemoryTransport {
        pub fn new(recorder: Recorder) -> Self {
            Self { recorder }
        }
    }

    impl Transfer for MemoryTransport {
        fn send<'a>(&'a self, request: Request) -> BoxFuture<'a, Result<Reply>> {
            let mut state = self.recorder.0.lock().unwrap();
            state.requests.push(request);
            let reply = state.replies.pop_front().unwrap_or_else(|| {
                Reply::json(
                    500,
                    serde_json::json!({"message": "no reply was queued for this request"}),
                )
            });
            Box::pin(async move { Ok(reply) })
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::forgejo::testing::{MemoryTransport, Recorder};

    fn client(recorder: Recorder) -> Client<MemoryTransport> {
        client_with(MemoryTransport::new(recorder), "http://forgejo.test", None)
    }

    #[tokio::test]
    async fn every_query_hangs_off_the_api_prefix() {
        let recorder = Recorder::default();
        let forgejo = client(recorder.clone());
        let repo = RepoRef::parse("mdupont/kant").unwrap();
        recorder.respond(Reply::json(200, serde_json::json!([])));

        let _ = forgejo.labels(&repo).all().await.unwrap();
        let sent = recorder.take();
        assert_eq!(sent[0].path, "/api/v1/repos/mdupont/kant/labels");
        assert_eq!(sent[0].method, Method::Get);
    }

    #[tokio::test]
    async fn repo_search_unwraps_the_envelope() {
        let recorder = Recorder::default();
        let forgejo = client(recorder.clone());
        recorder.respond(Reply::json(
            200,
            serde_json::json!({
                "ok": true,
                "data": [{"id": 1, "name": "kant", "full_name": "mdupont/kant"}]
            }),
        ));

        let repos = forgejo.repos().search("kant").all().await.unwrap();
        assert_eq!(repos.len(), 1);
        assert_eq!(repos[0].key(), "mdupont/kant");
        assert_eq!(recorder.take()[0].path, "/api/v1/repos/search");
    }

    #[tokio::test]
    async fn a_refusal_is_an_http_error_with_the_forges_own_message() {
        let recorder = Recorder::default();
        let forgejo = client(recorder.clone());
        let repo = RepoRef::parse("mdupont/private").unwrap();
        recorder.respond(Reply::json(
            404,
            serde_json::json!({"message": "repo does not exist", "url": "/api/v1/..."}),
        ));

        match forgejo.repo(&repo).one().await {
            Err(Error::Http { status, message }) => {
                assert_eq!(status, 404);
                assert_eq!(message, "repo does not exist");
            }
            other => panic!("want an http error, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn a_non_json_failure_keeps_a_short_excerpt() {
        let reply = Reply::text(502, "x".repeat(900));
        let recorder = Recorder::default();
        recorder.respond(reply);
        let forgejo = client(recorder);
        let repo = RepoRef::parse("mdupont/kant").unwrap();

        match forgejo.repo(&repo).one().await {
            Err(Error::Http { status, message }) => {
                assert_eq!(status, 502);
                assert_eq!(message.len(), 200);
            }
            other => panic!("want an http error, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn an_unreachable_forge_is_a_transport_error() {
        struct Refused;
        impl Transfer for Refused {
            fn send<'a>(&'a self, _request: Request) -> BoxFuture<'a, Result<Reply>> {
                Box::pin(async { Err(Error::Transport("connection refused".into())) })
            }
        }
        let forgejo = Client::new(Refused);
        let repo = RepoRef::parse("mdupont/kant").unwrap();
        match forgejo.repo(&repo).one().await {
            Err(Error::Transport(e)) => assert!(e.contains("refused")),
            other => panic!("want a transport error, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn a_row_that_is_not_a_row_is_a_decode_error() {
        let recorder = Recorder::default();
        let forgejo = client(recorder.clone());
        let repo = RepoRef::parse("mdupont/kant").unwrap();
        recorder.respond(Reply::json(200, serde_json::json!("just a string")));

        match forgejo.repo(&repo).one().await {
            Err(Error::Decode(e)) => assert!(e.contains("repos"), "{}", e),
            other => panic!("want a decode error, got {:?}", other),
        }
    }

    #[test]
    fn the_defaults_are_the_local_forge() {
        // Purely descriptive: the default base is the same one the deployment
        // uses, so an unconfigured server still finds a forge.
        let http = Http::new("http://127.0.0.1:3000/", None);
        assert_eq!(http.base, "http://127.0.0.1:3000");
        let http = Http::new("http://127.0.0.1:3000", Some("  ".into()));
        assert!(http.token.is_none(), "a blank token is no token");
    }
}
