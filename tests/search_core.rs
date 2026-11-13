//! The search core and the spool backend: the query semantics every backend
//! shares, plus the no-Postgres path that `/api/search`, `/api/cid-search` and
//! `/api/search/ipfs` fall back to.

use kant_pastebin::search;
use kant_pastebin::search_core::{search, search_json, Doc, Mode, Query, Scope};
use std::fs;

fn doc(id: &str, title: &str, description: &str, timestamp: &str) -> Doc {
    Doc {
        id: id.to_string(),
        title: title.to_string(),
        description: Some(description.to_string()),
        // Shared, so a query for "sandbox" matches the whole corpus.
        keywords: vec!["sandbox".to_string()],
        timestamp: timestamp.to_string(),
        size: 10,
    }
}

/// Oldest first, the way `index.jsonl` is written; results are newest first.
fn corpus() -> Vec<Doc> {
    vec![
        doc("20260101_000000_old", "monster group", "sporadic simple groups", "1"),
        doc("20260102_000000_mid", "lean proof", "finset image lemma", "2"),
        doc("20260103_000000_new", "ipfs notes", "cidv1 raw leaves", "3"),
    ]
}

fn no_content(_: &str) -> Option<String> {
    None
}

#[test]
fn metadata_hits_are_newest_first() {
    let q = Query::new("group");
    let hits = search(&corpus(), no_content, &q);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id, "20260101_000000_old");
    assert_eq!(hits[0].match_type, "metadata");
    assert_eq!(hits[0].url, "/paste/20260101_000000_old");
}

#[test]
fn content_is_read_only_for_metadata_misses() {
    let mut reads = 0;
    let q = Query::new("cidv1");
    // `cidv1` is in the newest doc's description, so that doc is answered from
    // metadata; only the two older docs, which miss, get their body read.
    let hits = search(
        &corpus(),
        |_| {
            reads += 1;
            Some("unused".to_string())
        },
        &q,
    );
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].match_type, "metadata");
    assert_eq!(reads, 2, "one body read per metadata miss, none for the hit");
}

#[test]
fn content_hits_carry_an_excerpt_around_the_term() {
    let bodies = |id: &str| {
        (id == "20260102_000000_mid").then(|| {
            "line one\n".repeat(40) + "the finset image lemma is stated here\n" + &"tail\n".repeat(40)
        })
    };
    // "stated here" occurs in the body only, so this cannot answer from metadata.
    let q = Query::new("stated here");
    let hits = search(&corpus(), bodies, &q);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id, "20260102_000000_mid");
    assert_eq!(hits[0].match_type, "content");
    // The window is `context` characters either side, so the tail of the line
    // may be cut; the match itself must be inside it.
    assert!(
        hits[0].excerpt.contains("finset image lemma is stated"),
        "{}",
        hits[0].excerpt
    );
    assert!(hits[0].excerpt.starts_with('…'), "{}", hits[0].excerpt);
}

#[test]
fn scope_metadata_never_reads_and_scope_content_ignores_metadata() {
    let bodies = |id: &str| {
        (id == "20260103_000000_new").then(|| "a body mentioning group".to_string())
    };

    let mut metadata_q = Query::new("group");
    metadata_q.scope = Scope::Metadata;
    let hits = search(&corpus(), bodies, &metadata_q);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].match_type, "metadata");

    // `group` matches the oldest doc's metadata and the newest doc's body; with
    // content scope only the body hit survives.
    let mut content_q = Query::new("group");
    content_q.scope = Scope::Content;
    let hits = search(&corpus(), bodies, &content_q);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id, "20260103_000000_new");
    assert_eq!(hits[0].match_type, "content");
}

#[test]
fn modes_phrase_all_and_any_differ() {
    let bodies = |id: &str| {
        (id == "20260102_000000_mid").then(|| "alpha in the middle beta".to_string())
    };
    let mut q = Query::new("alpha beta");

    // Phrase: the terms must be adjacent, and they are not.
    assert!(search(&corpus(), bodies, &q).is_empty());

    q.mode = Mode::All;
    assert_eq!(search(&corpus(), bodies, &q).len(), 1);

    q.mode = Mode::Any;
    q.text = "alpha nothing".to_string();
    assert_eq!(search(&corpus(), bodies, &q).len(), 1);

    assert_eq!(Mode::parse("all"), Mode::All);
    assert_eq!(Mode::parse("ANY"), Mode::Phrase, "parse is exact, like the URL");
    assert_eq!(Scope::parse("content"), Scope::Content);
}

#[test]
fn limit_caps_results_and_empty_query_matches_nothing() {
    // Every doc carries the "sandbox" keyword.
    let mut q = Query::new("sandbox");
    q.limit = 2;
    let hits = search(&corpus(), no_content, &q);
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0].id, "20260103_000000_new", "newest first");

    let hits = search(&corpus(), no_content, &Query::new("   "));
    assert!(hits.is_empty(), "whitespace-only queries match nothing");
}

#[test]
fn json_entry_point_matches_the_rust_api() {
    let request = serde_json::json!({
        "q": "group",
        "mode": "all",
        "scope": "all",
        "limit": 5,
        "docs": corpus(),
    })
    .to_string();

    let answer: serde_json::Value = serde_json::from_str(&search_json(&request)).unwrap();
    assert_eq!(answer["backend"], "core");
    assert_eq!(answer["total"], 1);
    assert_eq!(answer["results"][0]["id"], "20260101_000000_old");
    assert_eq!(answer["mode"], "all");

    // `text` is an alias for `q`, for callers that name the field differently.
    let alias = r#"{"text":"group","docs":[{"id":"a","title":"group theory"}]}"#;
    let answer: serde_json::Value = serde_json::from_str(&search_json(alias)).unwrap();
    assert_eq!(answer["total"], 1);

    let broken = search_json("{not json");
    let answer: serde_json::Value = serde_json::from_str(&broken).unwrap();
    assert_eq!(answer["total"], 0);
    assert!(answer["error"].as_str().unwrap().contains("invalid search request"));
}

// ── the spool backend the server actually uses ─────────────────────────────

fn spool_paste(dir: &std::path::Path, id: &str, title: &str, body: &str) -> String {
    let path = dir.join(format!("{id}.txt"));
    let text = format!(
        "--- {id} ---\nTitle: {title}\nDescription: sandbox\nKeywords: sandbox\nCID: bafk{id}\nWitness: w\nIPFS: \n\n{body}\n"
    );
    fs::write(&path, text).unwrap();
    path.to_string_lossy().to_string()
}

#[test]
fn spool_backend_searches_metadata_and_bodies_without_a_database() {
    let dir = tempfile::tempdir().unwrap();
    let old = spool_paste(dir.path(), "20260101_000000_a", "monster notes", "body about orbifolds");
    let new = spool_paste(dir.path(), "20260102_000000_b", "lean notes", "body about finsets");

    let index = format!(
        "{{\"id\":\"20260101_000000_a\",\"title\":\"monster notes\",\"description\":\"sandbox\",\"keywords\":[\"sandbox\"],\"cid\":\"bafka\",\"witness\":\"w\",\"timestamp\":\"20260101_000000\",\"size\":19,\"uucp_path\":\"{old}\"}}\n\
         {{\"id\":\"20260102_000000_b\",\"title\":\"lean notes\",\"description\":\"sandbox\",\"keywords\":[\"sandbox\"],\"cid\":\"bafkb\",\"witness\":\"w\",\"timestamp\":\"20260102_000000\",\"size\":17,\"uucp_path\":\"{new}\"}}\n"
    );
    fs::write(dir.path().join("index.jsonl"), index).unwrap();
    let spool = dir.path().to_str().unwrap();

    // Metadata hit.
    let hits = search::search_spool(spool, &Query::new("monster")).results;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id, "20260101_000000_a");
    assert_eq!(hits[0].match_type, "metadata");

    // Content hit, body read from the file the index row points at.
    let hits = search::search_spool(spool, &Query::new("finsets")).results;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id, "20260102_000000_b");
    assert_eq!(hits[0].match_type, "content");
    assert!(hits[0].excerpt.contains("finsets"));

    // Nothing matches.
    assert!(search::search_spool(spool, &Query::new("nonexistentterm")).results.is_empty());
}

#[test]
fn cid_and_ipfs_fallbacks_answer_from_the_spool() {
    let dir = tempfile::tempdir().unwrap();
    let path = spool_paste(dir.path(), "20260101_000000_a", "monster notes", "body");
    let index = format!(
        "{{\"id\":\"20260101_000000_a\",\"title\":\"monster notes\",\"description\":\"sandbox\",\"keywords\":[],\"cid\":\"bafkdeadbeef\",\"witness\":\"w\",\"ipfs_cid\":\"QmExampleCid\",\"timestamp\":\"20260101_000000\",\"size\":19,\"uucp_path\":\"{path}\"}}\n\
         {{\"id\":\"20260102_000000_b\",\"title\":\"no cid here\",\"description\":\"\",\"keywords\":[],\"cid\":\"bafk0\",\"witness\":\"\",\"ipfs_cid\":\"\",\"timestamp\":\"20260102_000000\",\"size\":1,\"uucp_path\":\"\"}}\n"
    );
    fs::write(dir.path().join("index.jsonl"), index).unwrap();
    let spool = dir.path().to_str().unwrap();

    // /api/cid-search style: substring over cid, ipfs_cid, id, title, description.
    assert_eq!(search::cid_search_spool(spool, "deadbeef", 10).len(), 1);
    assert_eq!(search::cid_search_spool(spool, "qmexample", 10).len(), 1);
    assert_eq!(search::cid_search_spool(spool, "no cid", 10).len(), 1);
    assert_eq!(search::cid_search_spool(spool, "", 10).len(), 0);
    assert_eq!(search::cid_search_spool(spool, "a", 1).len(), 1, "limit applies");

    // /api/search/ipfs style: only rows with an IPFS CID, narrowed by name/cid.
    assert_eq!(search::ipfs_name_search_spool(spool, "monster", "", 10).len(), 1);
    assert_eq!(search::ipfs_name_search_spool(spool, "", "QmExampleCid", 10).len(), 1);
    assert_eq!(search::ipfs_name_search_spool(spool, "", "", 10).len(), 1);
    assert_eq!(search::ipfs_name_search_spool(spool, "no cid", "", 10).len(), 0);
}

#[test]
fn the_body_scan_budget_bounds_a_no_match_query() {
    let dir = tempfile::tempdir().unwrap();
    let mut rows = Vec::new();
    for (i, id) in ["20260101_000000_a", "20260102_000000_b", "20260103_000000_c"]
        .iter()
        .enumerate()
    {
        let path = spool_paste(dir.path(), id, &format!("paste {i}"), "nothing relevant here");
        rows.push(format!(
            "{{\"id\":\"{id}\",\"title\":\"paste {i}\",\"description\":\"\",\"keywords\":[],\"cid\":\"bafk{i}\",\"witness\":\"w\",\"timestamp\":\"{id}\",\"size\":22,\"uucp_path\":\"{path}\"}}"
        ));
    }
    fs::write(dir.path().join("index.jsonl"), rows.join("\n") + "\n").unwrap();
    let spool = dir.path().to_str().unwrap();

    // A term in no body: without a budget this reads all three.
    let full = search::search_spool_with_limits(spool, &Query::new("absent"), 10, 64 * 1024);
    assert_eq!(full.bodies_scanned, 3);
    assert!(!full.truncated);

    // With a budget of one, the scan stops and says so.
    let bounded = search::search_spool_with_limits(spool, &Query::new("absent"), 1, 64 * 1024);
    assert_eq!(bounded.bodies_scanned, 1);
    assert!(bounded.truncated);
    assert!(bounded.results.is_empty());
}
