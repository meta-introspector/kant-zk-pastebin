// Plugin system - ZOS-compatible plugin trait and loader
use std::collections::HashMap;

/// Plugin result: name → value (JSON string, bytes, etc.)
pub type PluginResult = Result<HashMap<String, String>, String>;

/// ZOS-compatible plugin trait
pub trait Plugin: Send + Sync {
    fn name(&self) -> &str;
    fn version(&self) -> &str;
    fn description(&self) -> &str;
    /// Execute plugin on content, returns key-value results
    fn execute(&self, input: &PluginInput) -> PluginResult;
    /// Whether this is a tile: a plugin loaded from a `.so` that renders a
    /// whole view for a paste, rather than computing a result to embed.
    /// Tiles are the ones `/tiles` lists and `/tile/plugin/<name>` serves.
    fn is_tile(&self) -> bool {
        false
    }

    /// Which artifacts this tile exists as (`native`, `wasm`), when it is a
    /// compiled tile. A plugin built into the server has none: it is not a file
    /// and cannot be served as another target.
    fn targets(&self) -> Vec<crate::tiles::TileTarget> {
        Vec::new()
    }
}

/// What a paste says about itself, apart from what it says.
///
/// A paste file opens with a header block (`Title:`, `Keywords:`, and whatever
/// else its author wrote) before the blank line that starts the body. That
/// header addresses the paste; it is not content, so tiles are not fed it. They
/// are fed this instead, which is the same four things a reader sees in the
/// index: an id, a title, keywords, and the fields as written.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PasteMeta {
    pub id: String,
    pub url: String,
    pub title: String,
    pub keywords: Vec<String>,
    /// Every header line, in the order it was written, keyed as written —
    /// a tile that cares about a field this struct has no opinion about
    /// (`Author:`, `CID:`, something of the paste's own) still gets it.
    pub fields: Vec<(String, String)>,
}

impl PasteMeta {
    /// Read the header block of a paste. The header ends at the first blank
    /// line; a paste with no blank line has no body and no header to speak of,
    /// so everything it has is a field.
    pub fn from_paste(id: &str, url: &str, content: &str) -> Self {
        let mut fields: Vec<(String, String)> = Vec::new();
        for line in content.lines() {
            if line.is_empty() {
                break;
            }
            if let Some((key, value)) = line.split_once(':') {
                fields.push((key.trim().to_string(), value.trim().to_string()));
            }
        }

        let get = |name: &str| {
            fields
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.clone())
        };
        // A paste with no `Title:` is known by its id, the way the index
        // lists it, rather than by the empty string.
        let title = get("Title").filter(|t| !t.is_empty()).unwrap_or_else(|| id.to_string());
        let keywords = get("Keywords")
            .map(|k| keyword_list(&k))
            .unwrap_or_default();

        Self {
            id: id.to_string(),
            url: url.to_string(),
            title,
            keywords,
            fields,
        }
    }

    /// The metadata as a tile receives it: a JSON object, because it crosses a
    /// C ABI as text and a tile may be written in anything.
    pub fn to_json(&self) -> String {
        let fields: serde_json::Map<String, serde_json::Value> = self
            .fields
            .iter()
            .map(|(k, v)| (k.clone(), serde_json::Value::String(v.clone())))
            .collect();
        serde_json::json!({
            "id": self.id,
            "url": self.url,
            "title": self.title,
            "keywords": self.keywords,
            "fields": fields,
        })
        .to_string()
    }

    /// A header field as written, or `""` if the paste did not carry it.
    pub fn field(&self, name: &str) -> &str {
        self.fields
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
            .unwrap_or("")
    }
}

/// Split a `Keywords:` value the way the index does: commas and whitespace both
/// separate, and a keyword named twice is one keyword.
fn keyword_list(value: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for word in value.split(|c: char| c == ',' || c.is_whitespace()) {
        let word = word.trim();
        if !word.is_empty() && !out.iter().any(|k| k == word) {
            out.push(word.to_string());
        }
    }
    out
}

/// Input passed to plugins
pub struct PluginInput {
    pub id: String,
    pub content: Vec<u8>,
    pub mime: String,
    pub url: String,
    pub extra: HashMap<String, String>,
    /// The paste's header, structured — see `PasteMeta`.
    pub meta: PasteMeta,
}

impl PluginInput {
    /// The string handed to a tile's `tile_render`.
    ///
    /// A tile's C-ABI takes a single string and each tile gives it a meaning
    /// of its own (a CID, a SPARQL query, an org document). So the tile gets
    /// the paste's own content, not a JSON envelope wrapped around it.
    pub fn tile_input(&self) -> String {
        // A NUL byte cannot travel through a NUL-terminated C string, so
        // substitute U+FFFD rather than failing the whole render on content
        // that happens to contain one.
        String::from_utf8_lossy(&self.content).replace('\0', "\u{fffd}")
    }

    /// The string handed to a tile's `tile_render_meta`, if it exports one.
    /// A tile that does not is called through `tile_render` alone and keeps
    /// working: the metadata is additive, never a replacement for content.
    pub fn tile_meta_json(&self) -> String {
        self.meta.to_json()
    }
}

/// One registered plugin and the gate that lets it render.
///
/// The gate is per plugin, not one lock for the registry, and that distinction
/// is the whole reason this struct exists. A tile is a `.so` that is not
/// promised to be re-entrant, so two renders of the *same* tile should not
/// overlap — that is what the gate keeps. Two different tiles have no such
/// relation, and serializing them was not a safety property but a queue: a tile
/// that took a second made every other tile wait a second, and a tile that
/// fetched its own server waited for itself until it timed out.
struct PluginSlot {
    plugin: Box<dyn Plugin>,
    gate: std::sync::Mutex<()>,
}

/// Plugin registry — read-only once the server starts.
///
/// Nothing registers a plugin after startup, so a `&PluginRegistry` can be
/// shared across worker threads without a lock. `execute` takes only its own
/// plugin's gate, which means the registry is never held while a tile runs.
pub struct PluginRegistry {
    plugins: HashMap<String, PluginSlot>,
}

impl PluginRegistry {
    pub fn new() -> Self {
        Self {
            plugins: HashMap::new(),
        }
    }

    pub fn register(&mut self, plugin: Box<dyn Plugin>) {
        let name = plugin.name().to_string();
        log::info!("🔌 Registered plugin: {} v{}", name, plugin.version());
        self.plugins.insert(
            name,
            PluginSlot {
                plugin,
                gate: std::sync::Mutex::new(()),
            },
        );
    }

    pub fn get(&self, name: &str) -> Option<&dyn Plugin> {
        self.plugins.get(name).map(|slot| slot.plugin.as_ref())
    }

    pub fn list(&self) -> Vec<(&str, &str, &str)> {
        self.plugins
            .values()
            .map(|slot| {
                (
                    slot.plugin.name(),
                    slot.plugin.version(),
                    slot.plugin.description(),
                )
            })
            .collect()
    }

    pub fn execute(&self, name: &str, input: &PluginInput) -> PluginResult {
        let slot = self
            .plugins
            .get(name)
            .ok_or_else(|| format!("plugin '{}' not found", name))?;
        // A tile that panicked mid-render leaves its gate poisoned; the next
        // render still gets the gate rather than a panic of its own, because a
        // broken tile should answer "tile error" and not take the page with it.
        let _gate = slot.gate.lock().unwrap_or_else(|e| e.into_inner());
        slot.plugin.execute(input)
    }
}

#[cfg(test)]
mod paste_meta_tests {
    use super::*;

    const PASTE: &str = "Title: graph in the middle\nKeywords: rdfa, nested rdfa\nAuthor: someone\n\n* before the graph\n* after: still prose\n";

    #[test]
    fn the_header_becomes_metadata() {
        let meta = PasteMeta::from_paste("rdf_mid", "http://h/paste/rdf_mid", PASTE);
        assert_eq!(meta.title, "graph in the middle");
        // Commas and spaces both separate, and a keyword named twice is once.
        assert_eq!(meta.keywords, vec!["rdfa", "nested"]);
        assert_eq!(meta.field("Author"), "someone");
        assert_eq!(meta.field("Keywords"), "rdfa, nested rdfa");
    }

    #[test]
    fn the_body_is_not_part_of_the_metadata() {
        // `* after: still prose` is a line of the body that happens to hold a
        // colon; it is content, and only the header is parsed.
        let meta = PasteMeta::from_paste("id", "u", PASTE);
        assert!(meta.fields.iter().all(|(k, _)| !k.starts_with('*')));
        assert!(!meta.to_json().contains("still prose"));
        assert!(!meta.to_json().contains("before the graph"));
    }

    #[test]
    fn a_paste_without_a_title_is_known_by_its_id() {
        let meta = PasteMeta::from_paste("untitled", "u", "* just content\n");
        assert_eq!(meta.title, "untitled");
        assert!(meta.keywords.is_empty());
        let meta = PasteMeta::from_paste("id", "u", "Title:\n\nbody\n");
        assert_eq!(meta.title, "id");
    }

    #[test]
    fn the_metadata_crosses_the_abi_as_json() {
        let meta = PasteMeta::from_paste("rdf_mid", "http://h/paste/rdf_mid", PASTE);
        let json: serde_json::Value = serde_json::from_str(&meta.to_json()).unwrap();
        assert_eq!(json["id"], "rdf_mid");
        assert_eq!(json["url"], "http://h/paste/rdf_mid");
        assert_eq!(json["title"], "graph in the middle");
        assert_eq!(json["keywords"][0], "rdfa");
        assert_eq!(json["fields"]["Author"], "someone");
    }

    #[test]
    fn quoting_in_a_header_cannot_break_the_json() {
        // The header is the paste's, so a quote or a brace in a title must be
        // data, not the end of the object a tile parses.
        let meta = PasteMeta::from_paste("id", "u", "Title: \"}; alert(1) //\\\n\nbody\n");
        let json: serde_json::Value = serde_json::from_str(&meta.to_json()).unwrap();
        assert_eq!(json["title"], "\"}; alert(1) //\\");
    }
}
