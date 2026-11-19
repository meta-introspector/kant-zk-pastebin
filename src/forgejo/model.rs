//! The rows: Forgejo objects as typed structs, with the keys that relate them.
//!
//! Forgejo's REST API is a schema with URLs instead of table names. These are
//! its tables. Every model decodes from the API's own JSON and keeps the
//! identifiers that join it to other models — an issue carries its repository,
//! a comment its author — so a caller never has to remember that
//! `/repos/{owner}/{name}/issues/{number}` is how you get from one to the other.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{Error, Result};

// ---------------------------------------------------------------------------
// Keys
// ---------------------------------------------------------------------------

/// A repository's identity: the two components of `owner/name`.
///
/// This is the one piece of a paste's text that becomes a URL, so it is
/// validated rather than trusted: a paste picks *which* repository, never
/// *where* the request goes. The host comes from `FORGEJO_URL` alone.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct RepoRef {
    pub owner: String,
    pub name: String,
}

impl RepoRef {
    /// Build a ref, refusing anything that is not a plain path component.
    pub fn new(owner: impl Into<String>, name: impl Into<String>) -> Result<Self> {
        let owner = owner.into();
        let name = name.into();
        for (label, part) in [("owner", &owner), ("name", &name)] {
            if !is_safe_component(part) {
                return Err(Error::Input(format!(
                    "{} {:?} is not a plain repository component",
                    label, part
                )));
            }
        }
        Ok(Self { owner, name })
    }

    /// Read a ref out of what a paste says: `owner/name`, or a forge URL.
    ///
    /// Trailing `.git`, a query string, a fragment and any `/issues/12` tail
    /// are dropped, so pasting the URL out of the address bar works.
    pub fn parse(text: &str) -> Result<Self> {
        let text = text.trim();
        if text.is_empty() {
            return Err(Error::Input("empty repository reference".into()));
        }

        // Cut the fragment and query, then the scheme and host.
        let without_frag = text.split('#').next().unwrap_or(text);
        let without_query = without_frag.split('?').next().unwrap_or(without_frag);
        let path = match without_query.split_once("://") {
            Some((_, rest)) => rest.split_once('/').map(|(_, p)| p).unwrap_or(""),
            // `git@host:owner/name` is the other way people write these: the
            // part before the colon is a user and a host, not a path.
            None => match without_query.split_once(':') {
                Some((before, after)) if !before.contains('/') => after,
                _ => without_query.trim_start_matches('/'),
            },
        };

        let mut parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
        // A reference that climbs is not a reference to a repository. This is
        // refused before the tail is taken, so `../etc/passwd` cannot become
        // the plausible-looking `etc/passwd`.
        if parts.iter().any(|part| *part == "." || *part == "..") {
            return Err(Error::Input(format!("{:?} climbs instead of naming", text)));
        }

        // A page after the repository (`/issues/12`, `/src/branch/main`) is not
        // part of its name, so the name ends where the first page starts.
        if let Some(page) = parts
            .iter()
            .position(|p| PAGE_SEGMENTS.contains(p))
            .filter(|i| *i >= 2)
        {
            parts.truncate(page);
        }
        if parts.len() < 2 {
            return Err(Error::Input(format!(
                "{:?} names no repository (want owner/name)",
                text
            )));
        }

        // The last two segments are the repository, not the first two: a forge
        // is often served under a path prefix (`/forgejo/mdupont/kant`), and
        // dropping the prefix is exactly what taking the tail does.
        let name = parts[parts.len() - 1].trim_end_matches(".git").to_string();
        let owner = parts[parts.len() - 2].to_string();
        Self::new(owner, name)
    }

    /// `owner/name`, the form Forgejo uses in `full_name`.
    pub fn full_name(&self) -> String {
        format!("{}/{}", self.owner, self.name)
    }

    /// Where this repository lives in the API.
    pub fn api_path(&self) -> String {
        format!("/repos/{}/{}", self.owner, self.name)
    }
}

impl std::fmt::Display for RepoRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.owner, self.name)
    }
}

/// Path segments that start a *page* of a repository rather than name it.
const PAGE_SEGMENTS: &[&str] = &[
    "issues",
    "pulls",
    "pull",
    "src",
    "tree",
    "commits",
    "commit",
    "releases",
    "wiki",
    "labels",
    "milestones",
    "branches",
    "activity",
    "settings",
    "projects",
    "actions",
    "compare",
];

/// Letters, digits and the punctuation forges allow — and not a leading dot,
/// so `.` and `..` are never components.
pub fn is_safe_component(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && !s.starts_with('.')
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

// ---------------------------------------------------------------------------
// The table contract
// ---------------------------------------------------------------------------

/// One Forgejo object type: which table it comes from, what identifies a row,
/// and how to decode it.
pub trait Entity: Sized {
    /// The API segment the rows live under, for error messages and caching.
    const TABLE: &'static str;
    /// A stable identity within the table: `owner/name` for a repository,
    /// `owner/name#3` for an issue.
    fn key(&self) -> String;
    /// Decode one row. Forgejo answers `{"message": ...}` for errors, which is
    /// reported as a decode failure rather than as an empty row.
    fn from_value(value: Value) -> Result<Self>;
}

fn decode<T: for<'de> Deserialize<'de>>(table: &str, value: Value) -> Result<T> {
    serde_json::from_value(value).map_err(|e| Error::Decode(format!("{}: {}", table, e)))
}

// ---------------------------------------------------------------------------
// Shared state
// ---------------------------------------------------------------------------

/// An object's state as the API writes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Open,
    Closed,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            State::Open => "open",
            State::Closed => "closed",
        }
    }

    pub fn is_open(self) -> bool {
        self == State::Open
    }
}

/// What a *query* may ask for, which includes both at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnyState {
    Open,
    Closed,
    All,
}

impl AnyState {
    pub fn as_str(self) -> &'static str {
        match self {
            AnyState::Open => "open",
            AnyState::Closed => "closed",
            AnyState::All => "all",
        }
    }
}

/// Which issue-shaped table a query reads. Pull requests are issues with a
/// `pull_request` field, so they share the endpoint and differ by `type`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IssueKind {
    Issues,
    Pulls,
}

impl IssueKind {
    pub fn as_str(self) -> &'static str {
        match self {
            IssueKind::Issues => "issues",
            IssueKind::Pulls => "pulls",
        }
    }
}

// ---------------------------------------------------------------------------
// Rows
// ---------------------------------------------------------------------------

/// A person or organisation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct User {
    pub id: i64,
    pub login: String,
    pub full_name: String,
    pub email: String,
    pub avatar_url: String,
    pub html_url: String,
    pub is_admin: bool,
    pub active: bool,
}

impl Entity for User {
    const TABLE: &'static str = "users";

    fn key(&self) -> String {
        self.login.clone()
    }

    fn from_value(value: Value) -> Result<Self> {
        decode(Self::TABLE, value)
    }
}

impl User {
    /// `@login`, or nothing when the payload omitted the author (deleted user).
    pub fn handle(&self) -> String {
        if self.login.is_empty() {
            String::new()
        } else {
            format!("@{}", self.login)
        }
    }
}

/// A label a repository defines and an issue wears.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Label {
    pub id: i64,
    pub name: String,
    /// Six hex digits, no `#`.
    pub color: String,
    pub description: String,
    pub exclusive: bool,
}

impl Entity for Label {
    const TABLE: &'static str = "labels";

    fn key(&self) -> String {
        if self.id != 0 {
            self.id.to_string()
        } else {
            self.name.clone()
        }
    }

    fn from_value(value: Value) -> Result<Self> {
        // A label may arrive as its name alone, in payloads that only carry
        // what an issue needs.
        if value.is_string() {
            let name = value.as_str().unwrap_or_default().to_string();
            return Ok(Label {
                name,
                ..Default::default()
            });
        }
        decode(Self::TABLE, value)
    }
}

impl Label {
    pub fn color_or_grey(&self) -> &str {
        if self.color.is_empty() {
            "888888"
        } else {
            &self.color
        }
    }
}

/// Labels arrive as objects in most replies and as bare names in some, so a
/// list of them decodes either way.
fn labels_from_value<'de, D>(deserializer: D) -> std::result::Result<Vec<Label>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    // `null` is what Forgejo sends for an issue with no labels, and `default`
    // only covers a *missing* field, not a present null.
    let values = Option::<Vec<Value>>::deserialize(deserializer)?.unwrap_or_default();
    values
        .into_iter()
        .map(|value| Label::from_value(value).map_err(serde::de::Error::custom))
        .collect()
}

/// A list field Forgejo may send as `null` rather than omitting.
fn null_vec<'de, D, T>(deserializer: D) -> std::result::Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Ok(Option::<Vec<T>>::deserialize(deserializer)?.unwrap_or_default())
}

/// A due-date bucket issues are filed into.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Milestone {
    pub id: i64,
    pub title: String,
    pub state: String,
    pub description: String,
    pub due_on: Option<String>,
    pub open_issues: i64,
    pub closed_issues: i64,
}

impl Entity for Milestone {
    const TABLE: &'static str = "milestones";

    fn key(&self) -> String {
        self.id.to_string()
    }

    fn from_value(value: Value) -> Result<Self> {
        decode(Self::TABLE, value)
    }
}

/// The repository a nested payload points back at, as issues and branches
/// carry it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RepoStub {
    pub id: i64,
    pub name: String,
    pub full_name: String,
    pub html_url: String,
    /// Some payloads flatten the owner to a login, others to an object.
    pub owner: Option<Value>,
}

impl RepoStub {
    pub fn repo_ref(&self) -> Option<RepoRef> {
        RepoRef::parse(&self.full_name).ok()
    }
}

/// A repository: the table the rest hang off.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Repo {
    pub id: i64,
    pub name: String,
    pub full_name: String,
    pub owner: Option<User>,
    pub description: Option<String>,
    pub private: bool,
    pub fork: bool,
    pub empty: bool,
    pub archived: bool,
    pub mirror: bool,
    pub template: bool,
    pub open_issues_count: i64,
    pub open_pr_counter: i64,
    pub stars_count: i64,
    pub forks_count: i64,
    pub watchers_count: i64,
    pub default_branch: Option<String>,
    pub html_url: Option<String>,
    pub language: Option<String>,
    pub size: i64,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
    /// The default branch's tip, when the API was asked to include it.
    pub commit: Option<Commit>,
}

impl Entity for Repo {
    const TABLE: &'static str = "repos";

    fn key(&self) -> String {
        if !self.full_name.is_empty() {
            return self.full_name.clone();
        }
        match &self.owner {
            Some(owner) if !owner.login.is_empty() => {
                format!("{}/{}", owner.login, self.name)
            }
            _ => self.name.clone(),
        }
    }

    fn from_value(value: Value) -> Result<Self> {
        decode(Self::TABLE, value)
    }
}

impl Repo {
    pub fn repo_ref(&self) -> Option<RepoRef> {
        RepoRef::parse(&self.key()).ok()
    }

    pub fn description_or_empty(&self) -> &str {
        self.description.as_deref().unwrap_or("")
    }

    pub fn html(&self) -> &str {
        self.html_url.as_deref().unwrap_or("")
    }
}

/// A branch's tip, as a pull request names its two sides.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Branch {
    pub label: String,
    #[serde(rename = "ref")]
    pub ref_name: String,
    pub sha: String,
    pub repo: Option<RepoStub>,
    /// `owner:branch`, the form pull request filters want.
    pub repo_id: i64,
}

impl Entity for Branch {
    const TABLE: &'static str = "branches";

    fn key(&self) -> String {
        if self.sha.is_empty() {
            self.ref_name.clone()
        } else {
            self.sha.clone()
        }
    }

    fn from_value(value: Value) -> Result<Self> {
        decode(Self::TABLE, value)
    }
}

/// One commit, as a repository's head or a table of their own.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Commit {
    pub sha: String,
    pub message: String,
    pub url: String,
    pub author: Option<Value>,
    pub committer: Option<Value>,
    pub timestamp: Option<String>,
}

impl Entity for Commit {
    const TABLE: &'static str = "commits";

    fn key(&self) -> String {
        self.sha.clone()
    }

    fn from_value(value: Value) -> Result<Self> {
        decode(Self::TABLE, value)
    }
}

impl Commit {
    /// The commit's subject: its message up to the first blank line.
    pub fn subject(&self) -> &str {
        self.message.split("\n\n").next().unwrap_or("").trim()
    }
}

/// An issue — or, when it has a `pull_request`, a pull request.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Issue {
    pub id: i64,
    pub number: i64,
    pub title: String,
    pub body: Option<String>,
    pub state: String,
    pub user: Option<User>,
    #[serde(default, deserialize_with = "labels_from_value")]
    pub labels: Vec<Label>,
    pub milestone: Option<Milestone>,
    pub assignee: Option<User>,
    #[serde(default, deserialize_with = "null_vec")]
    pub assignees: Vec<User>,
    pub comments: i64,
    pub is_locked: bool,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
    pub closed_at: Option<String>,
    pub due_date: Option<String>,
    pub html_url: Option<String>,
    /// Present exactly when this row is a pull request.
    pub pull_request: Option<Value>,
    /// Which repository it belongs to, when the answer spanned repositories.
    pub repository: Option<RepoStub>,
}

impl Entity for Issue {
    const TABLE: &'static str = "issues";

    fn key(&self) -> String {
        let repo = self
            .repository
            .as_ref()
            .map(|r| r.full_name.clone())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| "?".into());
        format!("{}#{}", repo, self.number)
    }

    fn from_value(value: Value) -> Result<Self> {
        // The single-issue endpoint nests the repository under `repository`;
        // the list endpoint may omit it. Both decode the same way.
        decode(Self::TABLE, value)
    }
}

impl Issue {
    pub fn is_pull(&self) -> bool {
        self.pull_request.is_some()
    }

    pub fn label_names(&self) -> Vec<&str> {
        self.labels.iter().map(|l| l.name.as_str()).collect()
    }

    /// The issue's identity as `owner/name#number`, when it knows its repo.
    pub fn repo_ref(&self) -> Option<RepoRef> {
        self.repository.as_ref().and_then(|r| r.repo_ref())
    }

    pub fn state_enum(&self) -> Option<State> {
        match self.state.as_str() {
            "open" => Some(State::Open),
            "closed" => Some(State::Closed),
            _ => None,
        }
    }

    pub fn body_or_empty(&self) -> &str {
        self.body.as_deref().unwrap_or("")
    }
}

/// A pull request, with the two branches it joins.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Pull {
    pub id: i64,
    pub number: i64,
    pub title: String,
    pub body: Option<String>,
    pub state: String,
    pub user: Option<User>,
    #[serde(default, deserialize_with = "labels_from_value")]
    pub labels: Vec<Label>,
    pub milestone: Option<Milestone>,
    pub assignee: Option<User>,
    #[serde(default, deserialize_with = "null_vec")]
    pub assignees: Vec<User>,
    pub merged: bool,
    pub merged_at: Option<String>,
    pub mergeable: bool,
    pub merged_by: Option<User>,
    pub comments: i64,
    pub is_locked: bool,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
    pub closed_at: Option<String>,
    pub html_url: Option<String>,
    pub head: Option<Branch>,
    pub base: Option<Branch>,
    pub additions: i64,
    pub deletions: i64,
    pub changed_files: i64,
    pub repository: Option<RepoStub>,
}

impl Entity for Pull {
    const TABLE: &'static str = "pulls";

    fn key(&self) -> String {
        let repo = self
            .repository
            .as_ref()
            .map(|r| r.full_name.clone())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| "?".into());
        format!("{}#{}", repo, self.number)
    }

    fn from_value(value: Value) -> Result<Self> {
        decode(Self::TABLE, value)
    }
}

impl Pull {
    pub fn is_merged(&self) -> bool {
        self.merged
    }

    pub fn repo_ref(&self) -> Option<RepoRef> {
        self.repository.as_ref().and_then(|r| r.repo_ref())
    }

    /// `owner:branch` for each side, the way a pull request filter writes them.
    pub fn head_ref(&self) -> String {
        self.head
            .as_ref()
            .map(|b| b.label.clone())
            .unwrap_or_default()
    }

    pub fn base_ref(&self) -> String {
        self.base
            .as_ref()
            .map(|b| b.label.clone())
            .unwrap_or_default()
    }
}

/// One comment on an issue or pull request.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Comment {
    pub id: i64,
    pub body: String,
    pub user: Option<User>,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
    pub html_url: Option<String>,
}

impl Entity for Comment {
    const TABLE: &'static str = "comments";

    fn key(&self) -> String {
        self.id.to_string()
    }

    fn from_value(value: Value) -> Result<Self> {
        decode(Self::TABLE, value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repo_ref_from_plain_name() {
        let r = RepoRef::parse("mdupont/kant").unwrap();
        assert_eq!(r.owner, "mdupont");
        assert_eq!(r.name, "kant");
        assert_eq!(r.full_name(), "mdupont/kant");
        assert_eq!(r.api_path(), "/repos/mdupont/kant");
    }

    #[test]
    fn repo_ref_from_forge_url() {
        for text in [
            "https://solana.solfunmeme.com/forgejo/mdupont/kant",
            "https://solana.solfunmeme.com/forgejo/mdupont/kant/",
            "https://solana.solfunmeme.com/forgejo/mdupont/kant.git",
            "https://solana.solfunmeme.com/forgejo/mdupont/kant/issues/12",
            "https://solana.solfunmeme.com/forgejo/mdupont/kant/src/branch/main",
            "https://solana.solfunmeme.com/forgejo/mdupont/kant?tab=issues",
            "https://solana.solfunmeme.com/forgejo/mdupont/kant#readme",
            "git@solana.solfunmeme.com:mdupont/kant.git",
        ] {
            let r = RepoRef::parse(text).unwrap();
            assert_eq!(r.full_name(), "mdupont/kant", "from {:?}", text);
        }
    }

    #[test]
    fn repo_ref_refuses_a_path_that_is_not_an_owner_and_a_name() {
        assert!(RepoRef::parse("").is_err());
        assert!(RepoRef::parse("mdupont").is_err());
        assert!(RepoRef::parse("mdupont/../../etc").is_err());
        assert!(RepoRef::parse("mdupont/ka nt").is_err());
        assert!(RepoRef::parse("mdupont/.hidden").is_err());
        assert!(RepoRef::parse("mdupont/kant/%2e%2e").is_err());
    }

    #[test]
    fn issue_key_carries_its_repository() {
        let issue: Issue = serde_json::from_value(serde_json::json!({
            "number": 7,
            "title": "labels vanish",
            "repository": {"full_name": "mdupont/kant"}
        }))
        .unwrap();
        assert_eq!(issue.key(), "mdupont/kant#7");
        assert_eq!(issue.repo_ref().unwrap().full_name(), "mdupont/kant");
        assert!(!issue.is_pull());
    }

    #[test]
    fn issue_without_a_repository_still_has_a_key() {
        let issue: Issue = serde_json::from_value(serde_json::json!({"number": 3})).unwrap();
        assert_eq!(issue.key(), "?#3");
        assert!(issue.repo_ref().is_none());
    }

    #[test]
    fn pull_is_an_issue_with_a_pull_request_field() {
        let issue: Issue = serde_json::from_value(serde_json::json!({
            "number": 1,
            "title": "tile pages",
            "pull_request": {"merged": false}
        }))
        .unwrap();
        assert!(issue.is_pull());
    }

    #[test]
    fn a_null_label_list_is_an_empty_list() {
        // This is what Forgejo 15 sends for an issue with no labels; rejecting
        // it made every unlabelled issue undecodable.
        let issue: Issue = serde_json::from_value(serde_json::json!({
            "number": 508, "labels": null, "assignees": null,
            "title": "CRQ: onboard something"
        }))
        .unwrap();
        assert!(issue.labels.is_empty());
        assert!(issue.assignees.is_empty());
        assert_eq!(issue.title, "CRQ: onboard something");
    }

    #[test]
    fn labels_decode_as_objects_and_as_names() {
        let issue: Issue = serde_json::from_value(serde_json::json!({
            "number": 1,
            "labels": [{"id": 4, "name": "bug", "color": "d73a4a"}, "wontfix"]
        }))
        .unwrap();
        assert_eq!(issue.label_names(), vec!["bug", "wontfix"]);
        assert_eq!(issue.labels[0].color_or_grey(), "d73a4a");
        assert_eq!(issue.labels[1].color_or_grey(), "888888");
    }

    #[test]
    fn commit_subject_is_the_first_paragraph() {
        let c: Commit = serde_json::from_value(serde_json::json!({
            "sha": "abc", "message": "fix the union\n\nlong body here"
        }))
        .unwrap();
        assert_eq!(c.subject(), "fix the union");
        assert_eq!(c.key(), "abc");
    }

    #[test]
    fn tables_are_named_after_the_thing_they_hold() {
        assert_eq!(Repo::TABLE, "repos");
        assert_eq!(Issue::TABLE, "issues");
        assert_eq!(Pull::TABLE, "pulls");
        assert_eq!(Comment::TABLE, "comments");
        assert_eq!(State::Open.as_str(), "open");
        assert_eq!(AnyState::All.as_str(), "all");
        assert_eq!(IssueKind::Pulls.as_str(), "pulls");
    }
}
