//! The queries: a set of rows, narrowed by typed filters, read as a page.
//!
//! `Select` is the "select" in the ORM sense — it names a table (through the
//! client method that built it), carries the filters, and knows how to read a
//! reply back into rows. It is lazy: nothing is sent until `all`, `page` or
//! `one` is awaited, which is what lets a caller build a query in pieces and
//! lets tests assert on the request that *would* be sent.

use std::marker::PhantomData;

use serde_json::Value;

use super::model::{AnyState, Entity, Issue, IssueKind, Pull, Repo};
use super::{Client, Request, Result, Transfer};

/// One page of rows, with the count Forgejo reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Page<E> {
    pub items: Vec<E>,
    /// `X-Total-Count`, when the endpoint sends it.
    pub total: Option<u64>,
    pub page: u32,
    pub limit: u32,
}

impl<E> Page<E> {
    /// The number of pages left, when the total is known.
    pub fn pages_left(&self) -> Option<u32> {
        let total = self.total?;
        let per_page = self.limit.max(1) as u64;
        let pages = ((total + per_page - 1) / per_page) as u32;
        Some(pages.saturating_sub(self.page))
    }

    pub fn next_page(&self) -> Option<u32> {
        match self.pages_left() {
            Some(0) => None,
            Some(_) => Some(self.page + 1),
            // Without a total, a full page means "there may be more".
            None if self.items.len() as u32 >= self.limit => Some(self.page + 1),
            None => None,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
}

/// A query over one table.
pub struct Select<'a, T: Transfer, E: Entity> {
    client: &'a Client<T>,
    path: String,
    params: Vec<(String, String)>,
    limit: u32,
    page: u32,
    /// Some endpoints wrap their rows: repo search answers
    /// `{"ok": true, "data": [...]}` rather than a bare list.
    envelope: Option<&'static str>,
    _entity: PhantomData<E>,
}

impl<'a, T: Transfer, E: Entity> Select<'a, T, E> {
    pub(super) fn new(client: &'a Client<T>, path: impl Into<String>) -> Self {
        Self {
            client,
            path: path.into(),
            params: Vec::new(),
            limit: super::DEFAULT_LIMIT,
            page: 1,
            envelope: None,
            _entity: PhantomData,
        }
    }

    /// Read rows out of one field of the reply rather than out of the reply.
    pub(super) fn within(mut self, field: &'static str) -> Self {
        self.envelope = Some(field);
        self
    }

    /// Add or replace one query parameter. The typed helpers below are the
    /// usual way in; this is the escape hatch for the parameters Forgejo grows
    /// that this layer has no opinion about.
    pub fn filter(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        let key = key.into();
        self.params.retain(|(k, _)| *k != key);
        self.params.push((key, value.into()));
        self
    }

    pub fn limit(mut self, limit: u32) -> Self {
        self.limit = limit.max(1);
        self
    }

    pub fn at_page(mut self, page: u32) -> Self {
        self.page = page.max(1);
        self
    }

    fn query(&self) -> Vec<(String, String)> {
        let mut params = self.params.clone();
        params.retain(|(k, _)| k != "limit" && k != "page");
        params.push(("limit".into(), self.limit.to_string()));
        params.push(("page".into(), self.page.to_string()));
        params
    }

    /// Every row of this page, without asking for the total.
    pub async fn all(mut self) -> Result<Vec<E>> {
        let envelope = self.envelope;
        let reply = self.send().await?;
        Self::rows(&reply.body, envelope)
    }

    /// This page, with the total the endpoint reported.
    pub async fn page(mut self) -> Result<Page<E>> {
        let page = self.page;
        let limit = self.limit;
        let envelope = self.envelope;
        let reply = self.send().await?;
        let total = reply
            .header("x-total-count")
            .and_then(|v| v.trim().parse::<u64>().ok());
        Ok(Page {
            items: Self::rows(&reply.body, envelope)?,
            total,
            page,
            limit,
        })
    }

    /// A single object reply, for the queries that name one row.
    pub async fn one(mut self) -> Result<E> {
        let reply = self.send().await?;
        E::from_value(reply.parse_json()?)
    }

    /// The first row of the query, if any.
    pub async fn first(self) -> Result<Option<E>> {
        let mut rows = self.limit(1).all().await?;
        Ok(if rows.is_empty() { None } else { Some(rows.remove(0)) })
    }

    async fn send(&mut self) -> Result<super::Reply> {
        let request = Request::get(&self.path).with_query(self.query());
        self.client.send(request).await
    }

    fn rows(body: &str, envelope: Option<&'static str>) -> Result<Vec<E>> {
        let value: Value = serde_json::from_str(body)
            .map_err(|e| super::Error::Decode(format!("{}: {}", E::TABLE, e)))?;
        let value = match envelope {
            Some(field) => value.get(field).cloned().unwrap_or(Value::Null),
            None => value,
        };
        let array = value.as_array().ok_or_else(|| {
            super::Error::Decode(format!("{}: expected a list, got {}", E::TABLE, kind(&value)))
        })?;
        array
            .iter()
            .cloned()
            .map(E::from_value)
            .collect::<Result<Vec<E>>>()
    }
}

fn kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "a list",
        Value::Object(_) => "an object",
    }
}

// ---------------------------------------------------------------------------
// Typed filters
// ---------------------------------------------------------------------------

impl<'a, T: Transfer> Select<'a, T, Issue> {
    /// Which issues: open, closed, or both.
    pub fn state(self, state: AnyState) -> Self {
        self.filter("state", state.as_str())
    }

    /// Issues or pull requests. Forgejo stores both in `issues` and tells them
    /// apart by this parameter.
    pub fn kind(self, kind: IssueKind) -> Self {
        self.filter("type", kind.as_str())
    }

    pub fn labels(self, labels: &[&str]) -> Self {
        self.filter("labels", labels.join(","))
    }

    pub fn opened_by(self, login: &str) -> Self {
        self.filter("created_by", login)
    }

    pub fn assigned_to(self, login: &str) -> Self {
        self.filter("assigned_by", login)
    }

    pub fn milestone(self, title: &str) -> Self {
        self.filter("milestones", title)
    }

    /// Full-text search over titles and bodies.
    pub fn search(self, q: &str) -> Self {
        self.filter("q", q)
    }

    /// `oldest`, `recentupdate`, `leastupdate`, `mostcomment`, `leastcomment`,
    /// `priority`, `nearduedate`, `farduedate`.
    pub fn sort(self, sort: &str) -> Self {
        self.filter("sort", sort)
    }

    /// Only rows updated since this RFC 3339 timestamp.
    pub fn since(self, timestamp: &str) -> Self {
        self.filter("since", timestamp)
    }
}

impl<'a, T: Transfer> Select<'a, T, Pull> {
    pub fn state(self, state: AnyState) -> Self {
        self.filter("state", state.as_str())
    }

    pub fn sort(self, sort: &str) -> Self {
        self.filter("sort", sort)
    }

    pub fn search(self, q: &str) -> Self {
        self.filter("q", q)
    }
}

impl<'a, T: Transfer> Select<'a, T, Repo> {
    /// Search by name; the repo search endpoint takes `q` alone.
    pub fn search(self, q: &str) -> Self {
        self.filter("q", q)
    }

    /// `updated`, `created`, `stars`, `forks`, `size`, `id`, `alpha`.
    pub fn sort(self, sort: &str) -> Self {
        self.filter("sort", sort)
    }

    pub fn owned_by(self, login: &str) -> Self {
        self.filter("owner", login)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::forgejo::testing::{MemoryTransport, Recorder};
    use crate::forgejo::{client_with, Reply};

    fn client(recorder: Recorder) -> Client<MemoryTransport> {
        client_with(MemoryTransport::new(recorder), "http://forgejo.test", None)
    }

    #[tokio::test]
    async fn issue_query_asks_for_the_issues_of_one_repository() {
        let recorder = Recorder::default();
        let forgejo = client(recorder.clone());
        let repo = super::super::RepoRef::parse("mdupont/kant").unwrap();

        recorder.respond(Reply::json(200, serde_json::json!([])));
        let rows = forgejo
            .issues(&repo)
            .state(AnyState::Closed)
            .labels(&["bug", "tiles"])
            .search("union")
            .limit(50)
            .at_page(2)
            .all()
            .await
            .unwrap();

        assert!(rows.is_empty());
        let sent = recorder.take();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].path, "/api/v1/repos/mdupont/kant/issues");
        let params = sent[0].param("state");
        assert_eq!(params, Some("closed"));
        assert_eq!(sent[0].param("labels"), Some("bug,tiles"));
        assert_eq!(sent[0].param("q"), Some("union"));
        assert_eq!(sent[0].param("limit"), Some("50"));
        assert_eq!(sent[0].param("page"), Some("2"));
    }

    #[tokio::test]
    async fn one_query_reads_a_single_object() {
        let recorder = Recorder::default();
        let forgejo = client(recorder.clone());
        let repo = super::super::RepoRef::parse("mdupont/kant").unwrap();

        recorder.respond(Reply::json(
            200,
            serde_json::json!({
                "number": 12, "title": "a tile", "state": "open",
                "repository": {"full_name": "mdupont/kant"}
            }),
        ));
        let issue = forgejo.issue(&repo, 12).one().await.unwrap();

        assert_eq!(issue.title, "a tile");
        assert_eq!(issue.key(), "mdupont/kant#12");
        assert_eq!(recorder.take()[0].path, "/api/v1/repos/mdupont/kant/issues/12");
    }

    #[tokio::test]
    async fn page_reads_the_total_and_says_what_is_left() {
        let recorder = Recorder::default();
        let forgejo = client(recorder.clone());
        let repo = super::super::RepoRef::parse("mdupont/kant").unwrap();

        let mut reply = Reply::json(200, serde_json::json!([{ "number": 1 }]));
        reply.headers.push(("X-Total-Count".into(), "120".into()));
        recorder.respond(reply);

        let page = forgejo
            .issues(&repo)
            .limit(50)
            .at_page(1)
            .page()
            .await
            .unwrap();
        assert_eq!(page.total, Some(120));
        assert_eq!(page.pages_left(), Some(2));
        assert_eq!(page.next_page(), Some(2));
        assert!(!page.is_empty());

        let last: Page<Issue> = Page {
            items: vec![],
            total: Some(120),
            page: 3,
            limit: 50,
        };
        assert_eq!(last.next_page(), None);
        assert_eq!(last.pages_left(), Some(0));
    }

    #[tokio::test]
    async fn a_list_reply_where_an_object_was_expected_is_a_decode_error() {
        let recorder = Recorder::default();
        let forgejo = client(recorder.clone());
        let repo = super::super::RepoRef::parse("mdupont/kant").unwrap();
        recorder.respond(Reply::json(200, serde_json::json!({"message": "nope"})));

        let err = forgejo
            .issues(&repo)
            .all()
            .await
            .expect_err("an object is not a list of issues");
        assert!(err.to_string().contains("expected a list"), "{}", err);
    }

    #[tokio::test]
    async fn filters_replace_rather_than_repeat() {
        let recorder = Recorder::default();
        let forgejo = client(recorder.clone());
        let repo = super::super::RepoRef::parse("mdupont/kant").unwrap();
        recorder.respond(Reply::json(200, serde_json::json!([])));

        forgejo
            .issues(&repo)
            .state(AnyState::Open)
            .state(AnyState::Closed)
            .all()
            .await
            .unwrap();
        let sent = recorder.take();
        let states: Vec<&str> = sent[0]
            .query
            .iter()
            .filter(|(k, _)| k == "state")
            .map(|(_, v)| v.as_str())
            .collect();
        assert_eq!(states, vec!["closed"]);
    }
}
