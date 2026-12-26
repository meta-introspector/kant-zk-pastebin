//! The spool-sourced IPFS index behind `/ipfs`.
//!
//! They live outside `src/` so they exercise the library exactly as a caller
//! does: no `cfg(test)` build of the handler module involved.

use kant_pastebin::ipfs_index::{load, load_page};
use std::fs;

struct Spool(tempfile::TempDir);

impl Spool {
    fn new() -> Self {
        Self(tempfile::tempdir().expect("temp dir"))
    }

    fn path(&self) -> &str {
        self.0.path().to_str().unwrap()
    }

    fn write(&self, name: &str, body: &str) {
        fs::write(self.0.path().join(name), body).expect("write spool file");
    }
}

#[test]
fn jsonl_rows_without_a_cid_are_skipped() {
    let spool = Spool::new();
    // A well-formed CIDv1/raw/sha2-256 over an all-zero digest: parseable, and
    // certainly absent from any real flatfs repo.
    let cid = "bafkreiaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    spool.write(
        "index.jsonl",
        &format!(
            "{{\"id\":\"a\",\"title\":\"with cid\",\"ipfs_cid\":\"{cid}\"}}\n\
             {{\"id\":\"b\",\"title\":\"no cid\"}}\n\
             {{\"id\":\"c\",\"title\":\"empty cid\",\"ipfs_cid\":\"\"}}\n\
             not json\n"
        ),
    );

    let index = load(spool.path(), "", 10);
    assert_eq!(index.source, "index.jsonl");
    assert_eq!(index.scanned, 3);
    assert_eq!(index.matched, 1);
    assert_eq!(index.posts[0].id, "a");
    assert!(!index.posts[0].available, "a zero-digest block must not resolve");
}

#[test]
fn meta_sidecars_are_the_fallback_source() {
    let spool = Spool::new();
    spool.write(
        "20260101_000000_thing.tar.gz.meta",
        "--- x ---\nTitle: a thing\nCID: bafk123\nIPFS: QmeJxwXmFJMS8kqDxuJrjKESoiSv7Gru2snX9xd5ted3TW\nSize: 283\n",
    );

    let index = load(spool.path(), "thing", 10);
    assert_eq!(index.source, "spool metadata");
    assert_eq!(index.posts.len(), 1);
    // `.meta` is stripped but the rest of the double extension is kept.
    assert_eq!(index.posts[0].id, "20260101_000000_thing.tar.gz");
    assert_eq!(index.posts[0].size, 283);
    assert_eq!(index.posts[0].title, "a thing");
}

#[test]
fn query_filters_id_title_and_cid() {
    let spool = Spool::new();
    spool.write(
        "index.jsonl",
        "{\"id\":\"alpha\",\"title\":\"Lean proof\",\"ipfs_cid\":\"QmA\"}\n\
         {\"id\":\"beta\",\"title\":\"monster group\",\"ipfs_cid\":\"QmB\"}\n",
    );

    assert_eq!(load(spool.path(), "lean", 10).matched, 1);
    assert_eq!(load(spool.path(), "BETA", 10).matched, 1);
    assert_eq!(load(spool.path(), "qmb", 10).matched, 1);
    assert_eq!(load(spool.path(), "", 10).matched, 2);
    assert_eq!(
        load(spool.path(), "", 1).posts.len(),
        1,
        "limit caps rendered rows, not the match count"
    );
}

#[test]
fn offset_pages_through_every_match() {
    let spool = Spool::new();
    let mut lines = String::new();
    for i in 0..7 {
        lines.push_str(&format!(
            "{{\"id\":\"p{i}\",\"title\":\"t{i}\",\"ipfs_cid\":\"Qm{i}\",\"timestamp\":\"2026010{i}_000000\"}}\n"
        ));
    }
    spool.write("index.jsonl", &lines);

    let first = load_page(spool.path(), "", 0, 3);
    assert_eq!(first.matched, 7, "offset must not change the match count");
    assert_eq!(first.posts.len(), 3);
    assert_eq!(first.offset, 0);

    let tail = load_page(spool.path(), "", 6, 3);
    assert_eq!(tail.posts.len(), 1);
    assert_eq!(tail.offset, 6);

    let past_the_end = load_page(spool.path(), "", 99, 3);
    assert!(past_the_end.posts.is_empty());
    assert_eq!(past_the_end.matched, 7);

    // Walking the pages reaches every reference exactly once.
    let mut seen = Vec::new();
    let mut offset = 0;
    while offset < 7 {
        let page = load_page(spool.path(), "", offset, 3);
        assert!(!page.posts.is_empty(), "a page inside the range cannot be empty");
        seen.extend(page.posts.into_iter().map(|post| post.id));
        offset += 3;
    }
    seen.sort();
    seen.dedup();
    assert_eq!(seen.len(), 7);
}

#[test]
fn duplicate_ids_keep_one_row_newest_first() {
    let spool = Spool::new();
    spool.write(
        "index.jsonl",
        "{\"id\":\"same\",\"title\":\"old\",\"ipfs_cid\":\"QmA\",\"timestamp\":\"20260101_000000\"}\n\
         {\"id\":\"same\",\"title\":\"new\",\"ipfs_cid\":\"QmA\",\"timestamp\":\"20260102_000000\"}\n",
    );

    let index = load(spool.path(), "", 10);
    assert_eq!(index.matched, 1);
    assert_eq!(index.posts[0].title, "new");
}
