//! OODA from the pastebin.
//!
//! A cycle starts with an observation that lives in the pastebin rather than
//! in a chat transcript. One read-only call returns the newest posts, the open
//! items (pastes tagged `ooda:open`), the latest decisions (`ooda:decision`)
//! and the counts the orient step needs. The other three steps are ordinary
//! pastes, so a cycle is auditable with `/browse` and readable in any mode.
//!
//! Tag vocabulary:
//!   `ooda:open`      something noticed that is not done yet
//!   `ooda:decision`  what was chosen, and why
//!   `ooda:act`       what was changed, with the check that proved it
//!
//! An open item closes when a later decision says `closes <id>` in its body.
//! Merely mentioning an id does not close it — decisions cite old ids all the
//! time, and a body that lists its own open items would close them by
//! accident. The paste record is append-only, so closing is a new paste, not
//! an edit.

use std::collections::BTreeMap;

use actix_web::{web, HttpResponse};
use serde::Deserialize;
use serde_json::{json, Value};

#[derive(Deserialize, Default)]
pub struct FrameParams {
    /// How many recent posts to return (default 25, max 200).
    pub limit: Option<usize>,
    /// Substring filter over title, description and keywords.
    pub q: Option<String>,
}

fn spool_dir() -> String {
    std::env::var("UUCP_SPOOL").unwrap_or_else(|_| "/mnt/data1/spool/uucp/pastebin".to_string())
}

fn base_path() -> String {
    std::env::var("BASE_PATH").unwrap_or_default()
}

fn has(entry: &crate::model::PasteIndex, tag: &str) -> bool {
    entry.keywords.iter().any(|k| k == tag)
}

/// The paste's own file, header included; used only to look for ids that a
/// decision says it closed.
fn body_of(spool: &str, id: &str) -> String {
    std::fs::read_to_string(format!("{spool}/{id}.txt")).unwrap_or_default()
}

fn stamp_seconds(stamp: &str) -> Option<i64> {
    chrono::NaiveDateTime::parse_from_str(stamp, "%Y%m%d_%H%M%S")
        .ok()
        .map(|dt| dt.and_utc().timestamp())
}

fn brief(entry: &crate::model::PasteIndex, base: &str) -> Value {
    json!({
        "id": entry.id,
        "title": entry.title,
        "author": entry.author,
        "stamp": entry.timestamp,
        "description": entry.description,
        "keywords": entry.keywords,
        "reply_to": entry.reply_to,
        "size": entry.size,
        "url": format!("{base}/paste/{}", entry.id),
    })
}

#[derive(Deserialize, Default)]
pub struct PastesParams {
    /// Newest first, default 50, max 500.
    pub limit: Option<usize>,
    /// Exclusive lower bound on the `YYYYMMDD_HHMMSS` timestamp.
    pub since: Option<String>,
    pub author: Option<String>,
    pub reply_to: Option<String>,
    pub keyword: Option<String>,
}

/// The arrival feed: index rows as JSON, with the filters a loop needs to ask
/// "what arrived since my last pass?". Read-only and cheap — it filters the
/// same rows `/browse` reads and writes nothing.
fn arrivals(params: &PastesParams) -> Vec<Value> {
    let spool = spool_dir();
    let base = base_path();
    let mut entries = crate::handlers::read_index_entries(&spool);
    if let Some(since) = params.since.as_deref().filter(|s| !s.is_empty()) {
        entries.retain(|e| e.timestamp.as_str() > since);
    }
    if let Some(author) = params.author.as_deref().filter(|a| !a.is_empty()) {
        entries.retain(|e| e.author == author);
    }
    if let Some(reply_to) = params.reply_to.as_deref().filter(|r| !r.is_empty()) {
        entries.retain(|e| e.reply_to.as_deref() == Some(reply_to));
    }
    if let Some(keyword) = params.keyword.as_deref().filter(|k| !k.is_empty()) {
        entries.retain(|e| e.keywords.iter().any(|k| k == keyword));
    }
    entries.sort_by(|a, b| b.timestamp.cmp(&a.timestamp));
    entries
        .iter()
        .take(params.limit.unwrap_or(50).clamp(1, 500))
        .map(|e| {
            json!({
                "id": e.id,
                "timestamp": e.timestamp,
                "title": e.title,
                "author": e.author,
                "client": e.client,
                "description": e.description,
                "keywords": e.keywords,
                "reply_to": e.reply_to,
                "cid": e.cid,
                "size": e.size,
                "url": format!("{base}/paste/{}", e.id),
            })
        })
        .collect()
}

/// GET /api/pastes?limit=&since=&author=&reply_to=&keyword= - what arrived, newest first.
///
/// The arrival feed for a loop that runs off-host: the same index rows `/browse`
/// reads, filtered, with no writes and no re-index.
#[utoipa::path(
    get,
    path = concat!(env!("BASE_PATH"), "/api/pastes"),
    responses(
        (status = 200, description = "Index rows, newest first")
    )
)]
pub async fn pastes(params: web::Query<PastesParams>) -> HttpResponse {
    let params = params.into_inner();
    match web::block(move || arrivals(&params)).await {
        Ok(rows) => HttpResponse::Ok().json(rows),
        Err(error) => {
            HttpResponse::InternalServerError().json(json!({ "error": error.to_string() }))
        }
    }
}

fn frame(params: &FrameParams) -> Value {
    let spool = spool_dir();
    let base = base_path();
    let mut entries = crate::handlers::read_index_entries(&spool);
    let total = entries.len();

    if let Some(q) = params.q.as_deref().map(str::to_lowercase).filter(|q| !q.is_empty()) {
        entries.retain(|e| {
            e.title.to_lowercase().contains(&q)
                || e.description
                    .as_deref()
                    .unwrap_or_default()
                    .to_lowercase()
                    .contains(&q)
                || e.keywords.iter().any(|k| k.to_lowercase().contains(&q))
        });
    }

    // Timestamps are `YYYYMMDD_HHMMSS`, so string order is time order.
    entries.sort_by(|a, b| b.timestamp.cmp(&a.timestamp));
    let limit = params.limit.unwrap_or(25).clamp(1, 200);
    let recent: Vec<Value> = entries.iter().take(limit).map(|e| brief(e, &base)).collect();

    let open_all: Vec<&crate::model::PasteIndex> =
        entries.iter().filter(|e| has(e, "ooda:open")).collect();
    let decisions_all: Vec<&crate::model::PasteIndex> =
        entries.iter().filter(|e| has(e, "ooda:decision")).collect();

    // A decision closes an open item by saying `closes <id>`. Bodies are read
    // for these two small sets only; nothing else in the spool is opened.
    let closed_text: String = decisions_all
        .iter()
        .take(200)
        .map(|d| body_of(&spool, &d.id))
        .collect::<Vec<_>>()
        .join("\n")
        .to_lowercase();
    let open: Vec<Value> = open_all
        .iter()
        .filter(|o| {
            let id = o.id.to_lowercase();
            !closed_text.contains(&format!("closes: {id}"))
                && !closed_text.contains(&format!("closes {id}"))
        })
        .take(50)
        .map(|o| brief(o, &base))
        .collect();
    let decisions: Vec<Value> = decisions_all
        .iter()
        .take(20)
        .map(|d| brief(d, &base))
        .collect();

    let now = chrono::Utc::now().timestamp();
    let last_24h = entries
        .iter()
        .filter(|e| stamp_seconds(&e.timestamp).is_some_and(|t| now - t <= 86_400))
        .count();

    let mut by_author: BTreeMap<String, usize> = BTreeMap::new();
    let mut by_keyword: BTreeMap<String, usize> = BTreeMap::new();
    for e in &entries {
        let author = if e.author.is_empty() { "unattributed" } else { &e.author };
        *by_author.entry(author.to_string()).or_default() += 1;
        for k in &e.keywords {
            *by_keyword.entry(k.clone()).or_default() += 1;
        }
    }
    let top = |m: BTreeMap<String, usize>, n: usize| -> Value {
        let mut pairs: Vec<(String, usize)> = m.into_iter().collect();
        pairs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        Value::Object(
            pairs
                .into_iter()
                .take(n)
                .map(|(k, v)| (k, json!(v)))
                .collect(),
        )
    };

    json!({
        "as_of": chrono::Utc::now().format("%Y-%m-%d %H:%M:%SZ").to_string(),
        "steps": ["observe", "orient", "decide", "act"],
        "counts": {
            "pastes": total,
            "matched": entries.len(),
            "last_24h": last_24h,
            "open": open.len(),
            "decisions": decisions.len(),
        },
        "next": open.first().cloned(),
        "open": open,
        "decisions": decisions,
        "recent": recent,
        "by_author": top(by_author, 10),
        "by_keyword": top(by_keyword, 15),
    })
}

/// GET /api/ooda?limit=&q= - the first call of a cycle.
///
/// One read returns the newest posts, the open items (`ooda:open`), the latest
/// decisions (`ooda:decision`) and the counts the orient step needs.
#[utoipa::path(
    get,
    path = concat!(env!("BASE_PATH"), "/api/ooda"),
    responses(
        (status = 200, description = "OODA frame: recent posts, open items, decisions, counts")
    )
)]
pub async fn api(params: web::Query<FrameParams>) -> HttpResponse {
    let params = params.into_inner();
    match web::block(move || frame(&params)).await {
        Ok(value) => HttpResponse::Ok().json(value),
        Err(error) => {
            HttpResponse::InternalServerError().json(json!({ "error": error.to_string() }))
        }
    }
}

fn esc(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

/// GET /ooda - every open item on one page, each with the buttons that answer it.
///
/// One page instead of one page per round: an open item that lives in its own
/// paste needs its own URL to be answered, and a loop that posts a new round
/// every pass leaves a reader holding several half-live decision surfaces. The
/// item's own `@actions` block is used when it has one; otherwise the single
/// sensible move is to take the item.
pub async fn page(params: web::Query<FrameParams>) -> HttpResponse {
    let params = params.into_inner();
    let spool = spool_dir();
    let base = base_path();
    let frame = match web::block(move || frame(&params)).await {
        Ok(value) => value,
        Err(error) => {
            return HttpResponse::InternalServerError()
                .body(format!("could not read the spool: {error}"))
        }
    };

    let open = frame["open"].as_array().cloned().unwrap_or_default();
    let counts = &frame["counts"];
    let mut body = String::new();
    body.push_str(&format!(
        "<h1>Open items</h1>\n<p style=\"color:#080\">{} pastes · {} open · {} decisions · as of {}</p>\n",
        counts["pastes"], counts["open"], counts["decisions"], frame["as_of"].as_str().unwrap_or("")
    ));

    if open.is_empty() {
        body.push_str("<p>Nothing is open. The next pass starts from `/api/pastes?since=`.</p>\n");
    }

    for item in &open {
        let id = item["id"].as_str().unwrap_or_default();
        let title = item["title"].as_str().unwrap_or("untitled");
        let author = item["author"].as_str().unwrap_or("unattributed");
        let text = std::fs::read_to_string(format!("{spool}/{id}.txt")).unwrap_or_default();
        let paste_body = crate::handlers::paste_body(&text);
        let mut actions = crate::modes::action_items(&paste_body);
        if actions.is_empty() {
            actions.push(format!("take this item: {title}"));
        }
        body.push_str(&format!(
            "<section style=\"margin:22px 0;padding:14px;border:1px solid #0f0;border-radius:6px\">\n  <h2 style=\"margin:0 0 4px;font-size:1.05em\"><a href=\"{base}/paste/{id}\" style=\"color:#0f0\">{title}</a></h2>\n  <div style=\"font-size:0.8em;color:#080\">{author} · {stamp}</div>\n",
            base = base,
            id = id,
            title = esc(title),
            author = esc(author),
            stamp = item["stamp"].as_str().unwrap_or(""),
        ));
        body.push_str(&crate::handlers::render_actions_tile(id, &base, &actions));
        body.push_str("</section>\n");
    }

    let html = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>Open items</title>\n<style>body{{background:#001400;color:#0f0;font-family:ui-monospace,monospace;max-width:900px;margin:24px auto;padding:0 16px}}a{{color:#0f0}}</style>\n</head><body>\n<p><a href=\"{base}/browse\">browse</a> · <a href=\"{base}/ooda\">this page</a> · <a href=\"{base}/api/ooda\">frame</a></p>{body}{footer}</body></html>",
        base = base,
        body = body,
        footer = format!("<p style=\"margin-top:28px;color:#080\">frame: <a href=\"{base}/api/ooda\">{base}/api/ooda</a></p>", base = base)
    );
    HttpResponse::Ok().content_type("text/html; charset=utf-8").body(html)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stamp_order_is_time_order() {
        assert!(stamp_seconds("20261204_010000") > stamp_seconds("20261203_235959"));
        assert!(stamp_seconds("not-a-stamp").is_none());
    }
}
