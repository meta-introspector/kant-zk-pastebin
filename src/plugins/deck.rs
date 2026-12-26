//! Deck tile — the collectors' deck of distributed plugins, from a paste.
//!
//! The intent this surfaces (post
//! `20261210_155231_untitled_hy45jidxlnmp`, CID
//! `bafkreihy45jidxlnmpoquhfywtjkm2felfsomy5562wvuwhw5zwna6rwce`):
//!
//! 1. using only zos cli to manipulate posts as intent
//! 2. create a distribution of the code and binaries
//! 3. as a collectors deck of nfts
//! 4. each one giving you overt and covert values
//!
//! `zos export` already mints that distribution: every plugin export is
//! three posts (source with sha256s, binary pinned to IPFS, a record naming
//! both) and one ledger line in `~/zos-server/exports/exports.jsonl`. The
//! deck zos plugins (`deck-nft`, `deck-build`, …) pack those into NFT
//! collections and serve control pages at `/tile/deck-*`. This tile is the
//! paste-side card for the same deck: the ledger's latest card per plugin,
//! overt values up front (name, version, record/source/binary links) and
//! covert values under disclosure (sha256, CIDs, export time). Reading the
//! ledger is a file read in the web tier, like the gallery's spool reads;
//! nothing is spawned and no post is written from here.

use crate::plugin::{Plugin, PluginInput, PluginResult};
use std::collections::HashMap;

/// The intent post this tile surfaces (see module docs).
pub const INTENT_CID: &str = "bafkreihy45jidxlnmpoquhfywtjkm2felfsomy5562wvuwhw5zwna6rwce";
/// The intent post's paste id.
pub const INTENT_ID: &str = "20261210_155231_untitled_hy45jidxlnmp";

pub struct DeckPlugin;

impl DeckPlugin {
    pub fn new() -> Self {
        Self
    }
}

pub fn is_deck(content: &str) -> bool {
    content.contains("[[deck]]")
        || content.contains("[[collectors-deck]]")
        || content.contains(INTENT_CID)
        || content.contains(INTENT_ID)
        || content.to_lowercase().contains("collectors deck")
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#x27;")
}

/// The export ledger `zos export` appends to: `$ZOS_EXPORTS_LEDGER`, else
/// `$ZOS_EXPORT_DIR/exports.jsonl`, else the first existing of
/// `~/zos-server/exports/exports.jsonl` and `/home/mdupont/zos-server/exports/exports.jsonl`.
/// The pastebin service runs as `kant` with HOME=/var/empty, so the literal
/// home fallback would never find the ledger zos writes as mdupont.
pub fn ledger_path() -> String {
    if let Ok(p) = std::env::var("ZOS_EXPORTS_LEDGER") {
        if !p.is_empty() {
            return p;
        }
    }
    if let Ok(d) = std::env::var("ZOS_EXPORT_DIR") {
        if !d.is_empty() {
            return format!("{d}/exports.jsonl");
        }
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| "/home/mdupont".to_string());
    let home_path = format!("{home}/zos-server/exports/exports.jsonl");
    if std::path::Path::new(&home_path).exists() {
        return home_path;
    }
    let mdupont_path = "/home/mdupont/zos-server/exports/exports.jsonl".to_string();
    if std::path::Path::new(&mdupont_path).exists() {
        return mdupont_path;
    }
    home_path
}

#[derive(Clone, Default)]
struct Card {
    name: String,
    version: String,
    kind: String,
    at_unix: i64,
    record_url: String,
    record_cid: String,
    source_url: String,
    source_cid: String,
    binary_url: String,
    binary_ipfs: String,
    binary_sha256: String,
    binary_bytes: u64,
}

fn get<'a>(v: &'a serde_json::Value, path: &[&str]) -> Option<&'a serde_json::Value> {
    path.iter().try_fold(v, |acc, k| acc.get(*k))
}

fn text(v: &serde_json::Value, path: &[&str]) -> String {
    get(v, path)
        .and_then(|x| x.as_str())
        .unwrap_or_default()
        .to_string()
}

/// Latest card per (name, version, kind), newest first.
fn cards_from_ledger(raw: &str) -> Vec<Card> {
    let mut by_key: HashMap<(String, String, String), Card> = HashMap::new();
    for line in raw.lines() {
        let v: serde_json::Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let card = Card {
            name: text(&v, &["name"]),
            version: text(&v, &["version"]),
            kind: text(&v, &["kind"]),
            at_unix: get(&v, &["at_unix"]).and_then(|x| x.as_i64()).unwrap_or(0),
            record_url: text(&v, &["manifest", "url"]),
            record_cid: text(&v, &["manifest", "cid"]),
            source_url: text(&v, &["source", "url"]),
            source_cid: text(&v, &["source", "cid"]),
            binary_url: text(&v, &["binary", "url"]),
            binary_ipfs: text(&v, &["binary", "ipfs_cid"]),
            binary_sha256: text(&v, &["binary", "sha256"]),
            binary_bytes: get(&v, &["binary", "bytes"])
                .and_then(|x| x.as_u64())
                .unwrap_or(0),
        };
        if card.name.is_empty() {
            continue;
        }
        let key = (card.name.clone(), card.version.clone(), card.kind.clone());
        by_key
            .entry(key)
            .and_modify(|old| {
                if card.at_unix > old.at_unix {
                    *old = card.clone();
                }
            })
            .or_insert(card);
    }
    let mut cards: Vec<Card> = by_key.into_values().collect();
    cards.sort_by(|a, b| b.at_unix.cmp(&a.at_unix).then(a.name.cmp(&b.name)));
    cards
}

fn read_cards() -> Vec<Card> {
    match std::fs::read_to_string(ledger_path()) {
        Ok(raw) => cards_from_ledger(&raw),
        Err(_) => Vec::new(),
    }
}

fn cards_html(cards: &[Card], base_path: &str, limit: usize) -> String {
    let mut out = String::new();
    for (i, c) in cards.iter().take(limit).enumerate() {
        let name = html_escape(&c.name);
        let ver = html_escape(&c.version);
        let kind = html_escape(&c.kind);
        let link = |url: &str, label: &str| {
            if url.is_empty() {
                String::new()
            } else {
                format!(
                    r#" <a href="{base}{url}" style="color:#0ff">{label}</a>"#,
                    base = html_escape(base_path),
                    url = html_escape(url),
                    label = label
                )
            }
        };
        let covert = format!(
            "sha256 {} · record {} · source {} · binary-ipfs {} · {} B · exported {}",
            html_escape(&c.binary_sha256),
            html_escape(&c.record_cid),
            html_escape(&c.source_cid),
            html_escape(&c.binary_ipfs),
            c.binary_bytes,
            c.at_unix
        );
        out.push_str(&format!(
            r##"<div class="deck-card" style="border:1px solid #444;border-radius:6px;padding:8px 10px;margin:6px 0;background:#11141c">
<div style="color:#ffd700;font-size:13px">🂡 #{i} {name} <span style="color:#888">v{ver} · {kind}</span></div>
<div style="font-size:12px">{record}{source}{binary}</div>
<details style="color:#777;font-size:11px;margin-top:4px"><summary>covert values</summary>{covert}</details>
</div>"##,
            i = i + 1,
            name = name,
            ver = ver,
            kind = kind,
            record = link(&c.record_url, "record"),
            source = link(&c.source_url, "source"),
            binary = link(&c.binary_url, "binary"),
            covert = covert
        ));
    }
    out
}

const INTENT_LINES: &str = "1. using only zos cli to manipulate posts as intent<br>2. create a distribution of the code and binaries<br>3. as a collectors deck of nfts<br>4. each one giving you overt and covert values";

pub fn render_deck_tile_html(paste_id: &str, base_path: &str) -> String {
    let id = html_escape(paste_id);
    let base = html_escape(base_path);
    let cards = read_cards();
    let total = cards.len();
    let shown = cards_html(&cards, base_path, 12);
    let cards_block = if total == 0 {
        format!(
            "<div style=\"color:#888;font-size:12px\">no export ledger readable at {} yet — run <code>zos export plugin &lt;name&gt;</code> to mint the first card</div>",
            html_escape(&ledger_path())
        )
    } else {
        shown
    };
    let mount_link = |name: &str| {
        format!(
            r#"<a href="{base}/tile/{name}" style="color:#ffd700">{name}</a>"#,
            base = base,
            name = name
        )
    };
    format!(
        r##"<div class="deck-tile" style="background:#1a1a2e;border:1px solid #ffd700;border-radius:8px;padding:15px;margin:15px 0;font-family:monospace">
<h3 style="color:#ffd700;margin:0 0 6px 0">🃏 Collectors' Deck</h3>
<div style="color:#ccc;font-size:12px;margin-bottom:6px">{intent}</div>
<div style="color:#888;font-size:11px;margin-bottom:8px">intent post <a href="{base}/paste/{intent_id}" style="color:#0ff">{intent_id}</a> · {total} distinct distributions in the export ledger · control pages: {m_nft} {m_build} {m_fetch} {m_extend} {m_record}</div>
{cards_block}
<div style="display:flex;gap:10px;flex-wrap:wrap;margin-top:8px">
<button class="deck-btn" onclick="runDeck('{id}','list')" style="background:#ffd700;color:#000;border:none;padding:8px 16px;border-radius:4px;cursor:pointer">📋 List</button>
</div>
<pre id="deck-output-{id}" style="background:#0d0d1a;padding:10px;border-radius:4px;margin-top:10px;max-height:300px;overflow:auto;font-size:12px;display:none;white-space:pre-wrap"></pre>
</div>
<script>
function runDeck(id,action){{
  const pre=document.getElementById('deck-output-'+id);
  if(!pre)return;
  pre.style.display='block';
  pre.textContent='⏳ Running...';
  fetch('{base}/plugin/deck/'+id,{{method:'POST',headers:{{'Content-Type':'application/json'}},body:JSON.stringify({{action:action}})}})
  .then(r=>r.json())
  .then(data=>{{pre.textContent=data.status==='ok'?'✅ OK\n'+(data.output||' done'):'❌ Error\n'+(data.output||data.error||'');}})
  .catch(err=>{{pre.textContent='❌ '+err;}});
}}
</script>"##,
        intent = INTENT_LINES,
        intent_id = INTENT_ID,
        base = base,
        id = id,
        total = total,
        m_nft = mount_link("deck-nft"),
        m_build = mount_link("deck-build"),
        m_fetch = mount_link("deck-fetch"),
        m_extend = mount_link("deck-extend"),
        m_record = mount_link("deck-record"),
        cards_block = cards_block
    )
}

impl Plugin for DeckPlugin {
    fn name(&self) -> &str {
        "deck"
    }
    fn version(&self) -> &str {
        "0.1.0"
    }
    fn description(&self) -> &str {
        "Collectors' deck — the zos export distribution (source+binary posts) as NFT-style cards: overt links, covert hashes"
    }

    fn execute(&self, input: &PluginInput) -> PluginResult {
        let content = String::from_utf8_lossy(&input.content);
        let action = input.extra.get("action").map(|s| s.as_str()).unwrap_or("detect");
        let base = input
            .extra
            .get("base_path")
            .map(|s| s.as_str())
            .unwrap_or("")
            .to_string();
        let mut result = HashMap::new();
        match action {
            "detect" => {
                let hit = is_deck(&content);
                result.insert("is_deck".into(), hit.to_string());
                if hit {
                    result.insert(
                        "tile_html".into(),
                        render_deck_tile_html(&input.id, &base),
                    );
                }
            }
            "list" => {
                let cards = read_cards();
                let mut output = format!("{} distinct distributions in {}\n", cards.len(), ledger_path());
                for c in cards.iter().take(40) {
                    output.push_str(&format!(
                        "{} v{} ({}) record {}\n",
                        c.name, c.version, c.kind, c.record_cid
                    ));
                }
                result.insert("status".into(), "ok".into());
                result.insert("output".into(), output);
            }
            other => {
                result.insert("error".into(), format!("unknown action: {}", other));
                result.insert("status".into(), "error".into());
            }
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin::PluginInput;
    use std::collections::HashMap as Map;

    fn input(content: &str, action: &str) -> PluginInput {
        let mut extra = Map::new();
        extra.insert("action".to_string(), action.to_string());
        PluginInput {
            id: "p1".into(),
            content: content.as_bytes().to_vec(),
            mime: "text/plain".into(),
            url: "http://x/p1".into(),
            extra,
        }
    }

    #[test]
    fn detect_on_intent_markers_only() {
        assert!(is_deck("[[collectors-deck]]"));
        assert!(is_deck("[[deck]]"));
        assert!(is_deck(&format!("see {INTENT_CID}")));
        assert!(is_deck("in a Collectors Deck of nfts"));
        assert!(!is_deck("a plain paste about card games"));
        let hit = DeckPlugin::new()
            .execute(&input("[[deck]]", "detect"))
            .unwrap();
        let html = hit.get("tile_html").unwrap();
        assert!(html.contains("deck-tile"));
        assert!(html.contains("overt and covert"));
        let miss = DeckPlugin::new().execute(&input("plain", "detect")).unwrap();
        assert!(!miss.contains_key("tile_html"));
    }

    #[test]
    fn ledger_dedupes_to_latest_per_plugin() {
        let raw = concat!(
            "{\"name\":\"a\",\"version\":\"0.1.0\",\"kind\":\"plugin\",\"at_unix\":1,\"manifest\":{\"url\":\"/paste/r1\",\"cid\":\"c1\"},\"binary\":{\"sha256\":\"s1\",\"bytes\":10}}\n",
            "{\"name\":\"a\",\"version\":\"0.1.0\",\"kind\":\"plugin\",\"at_unix\":2,\"manifest\":{\"url\":\"/paste/r2\",\"cid\":\"c2\"},\"binary\":{\"sha256\":\"s2\",\"bytes\":20}}\n",
            "{\"name\":\"b\",\"version\":\"0.2.0\",\"kind\":\"plugin\",\"at_unix\":3,\"manifest\":{\"url\":\"/paste/r3\",\"cid\":\"c3\"}}\n",
            "not json\n"
        );
        let cards = cards_from_ledger(raw);
        assert_eq!(cards.len(), 2);
        assert_eq!(cards[0].name, "b"); // newest first
        assert_eq!(cards[1].record_url, "/paste/r2"); // latest a wins
        let html = cards_html(&cards, "/pb", 12);
        assert!(html.contains("covert values"));
        assert!(html.contains("/pb/paste/r2"));
    }
}
