// Gallery plugin — the `/gallery` page as a tile.
//
// A paste that says `@gallery` on a line of its own shows the gallery in place:
// the same cards the page builds, and now literally the same functions — the
// cards, the marker and the filter parser live in `crate::gallery_cards`, which
// `tiles/gallery-tile` also compiles into the `gallery` cdylib. So the page, the
// inline tile and the `.so` cannot disagree.
//
//     @gallery
//     @gallery time=week
//     @gallery cat=svg time=month
//
// Rendering is read-only — it lists two directories and writes nothing — so
// there is no button here and no process: a tile that needs to "run" the
// gallery would be inventing work.
//
// This registration is the fallback. The production host loads the cdylib of
// the same name from `TILES_DIR`, and `PluginRegistry::register` inserts by
// name, so the `.so` replaces this one there while `/plugin/gallery/{id}`
// answers the same map from either.

use crate::gallery_cards;
pub use crate::gallery_cards::{filters, is_gallery, render_tile, render_tile_html};
use crate::plugin::{Plugin, PluginInput, PluginResult};
use std::collections::HashMap;

// ---------------------------------------------------------------------------
// Plugin implementation
// ---------------------------------------------------------------------------

pub struct GalleryPlugin;

impl GalleryPlugin {
    pub fn new() -> Self {
        Self
    }
}

impl Plugin for GalleryPlugin {
    fn name(&self) -> &str {
        "gallery"
    }
    fn version(&self) -> &str {
        "0.2.0"
    }
    fn description(&self) -> &str {
        "Gallery tile — NFT enrichments and media uploads from the spool, filtered by time and type"
    }

    fn execute(&self, input: &PluginInput) -> PluginResult {
        let content = String::from_utf8_lossy(&input.content);
        let action = input
            .extra
            .get("action")
            .map(|s| s.as_str())
            .unwrap_or("detect");
        let mut result = HashMap::new();

        match action {
            "detect" => {
                let hit = is_gallery(&content);
                let (time, cat) = filters(&content);
                result.insert("is_gallery".into(), hit.to_string());
                result.insert("time".into(), time);
                result.insert("cat".into(), cat);
            }
            "render" => {
                let base_path = input
                    .extra
                    .get("base_path")
                    .cloned()
                    .unwrap_or_default();
                // The id is in the URL, not the content: a tile must not be
                // able to point at another paste.
                let (html, entities, files) = render_tile(&input.id, &base_path, &content);
                let (time, cat) = filters(&content);
                result.insert("html".into(), html);
                result.insert("time".into(), time);
                result.insert("cat".into(), cat);
                result.insert("entities".into(), entities.to_string());
                result.insert("files".into(), files.to_string());
            }
            other => return Err(format!("gallery plugin: unknown action {other:?}")),
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marker_is_a_word_not_a_prefix() {
        assert!(is_gallery("@gallery"));
        assert!(is_gallery("notes\n\n  @gallery time=week  \n"));
        assert!(is_gallery("@gallery\tcat=svg"));
        assert!(!is_gallery("@gallery-of-dreams"));
        assert!(!is_gallery("see the @gallery page"));
        assert!(!is_gallery("no marker here"));
    }

    #[test]
    fn unknown_filters_fall_back_to_all() {
        assert_eq!(filters("@gallery"), ("all".into(), "all".into()));
        assert_eq!(filters("@gallery cat=svg"), ("all".into(), "svg".into()));
        assert_eq!(
            filters("@gallery time=week cat=nonsense"),
            ("week".into(), "all".into())
        );
        assert_eq!(
            filters("@gallery time=month cat=gif"),
            ("month".into(), "gif".into())
        );
    }

    #[test]
    fn tile_carries_the_paste_id_and_filters() {
        let html = render_tile_html("20261201_x", "/pastebin", "@gallery cat=svg");
        assert!(html.contains("data-paste=\"20261201_x\""));
        assert!(html.contains("/pastebin/gallery?time=all&amp;cat=svg"));
        assert!(html.contains("type: <code>svg</code>"));
    }

    #[test]
    fn tile_escapes_the_base_path() {
        let html = render_tile_html("p", "/a\"b<c", "@gallery");
        assert!(html.contains("/a&quot;b&lt;c/gallery"));
        assert!(!html.contains("/a\"b<c"));
    }

    /// The page and the tile are one renderer: the filters a paste asks for are
    /// the filters the page would apply.
    #[test]
    fn page_honours_the_same_filters() {
        let page = gallery_cards::render_page("/x", "all", "nonsense");
        assert!(page.contains("<!DOCTYPE html>"));
        assert!(page.contains("/x/gallery?time=all&cat=nonsense"));
    }

    #[test]
    fn page_offers_print_selection() {
        let page = gallery_cards::render_page("/x", "all", "all");
        assert!(page.contains("@media print"));
        assert!(page.contains("gallery-toolbar"));
        assert!(page.contains("printSelected"));
    }
}
