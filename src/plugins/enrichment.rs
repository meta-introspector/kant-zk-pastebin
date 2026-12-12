//! Enrichment tile — shows which chat produced this post via logs and reply-to chain.
//! Uses the task-enricher's log analysis to trace chat provenance.

use crate::plugin::{Plugin, PluginInput, PluginResult};
use std::collections::HashMap;

pub struct EnrichmentPlugin;

impl EnrichmentPlugin {
    pub fn new() -> Self {
        Self
    }
}

impl Plugin for EnrichmentPlugin {
    fn name(&self) -> &str {
        "enrichment"
    }
    fn version(&self) -> &str {
        "0.1.0"
    }
    fn description(&self) -> &str {
        "Enrichment — show which chat produced this post via logs and reply-to chain"
    }
    fn is_tile(&self) -> bool {
        true
    }

    fn execute(&self, input: &PluginInput) -> PluginResult {
        let mut result = HashMap::new();

        // Extract Reply-To from the paste header
        let reply_to = input
            .meta
            .field("Reply-To")
            .trim()
            .to_string();

        if reply_to.is_empty() {
            result.insert("error".into(), "No Reply-To field found".into());
            result.insert("status".into(), "error".into());
            result.insert(
                "tile_html".into(),
                concat!(
                    "<p><strong>Chat provenance:</strong> this post has no ",
                    "Reply-To yet \u{2014} it is the head of its chain. Reply to it (or ",
                    "post the next round <code>reply_to</code> it) and this tile ",
                    "traces which chat produced the chain.</p>"
                )
                .into(),
            );
            return Ok(result);
        }

        // Extract keywords from the paste title/description for log search
        let keywords: Vec<&str> = input
            .meta
            .keywords
            .iter()
            .map(|k| k.as_str())
            .collect();

        // Extract metadata for the tile
        let reply_to_str = reply_to;
        let keywords_json = serde_json::to_string(&keywords).unwrap_or_default();

        let esc = |s: &str| {
            s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
        };
        let kw_display = if keywords.is_empty() {
            "(none declared)".to_string()
        } else {
            keywords.iter().map(|k| esc(k)).collect::<Vec<_>>().join(", ")
        };
        result.insert(
            "tile_html".into(),
            format!(
                concat!(
                    "<p><strong>Chat provenance</strong></p><ul>",
                    "<li>Reply-To (parent post): <code>{}</code></li>",
                    "<li>Keywords searched in agent logs: {}</li>",
                    "<li>Status: {}</li></ul>",
                    "<p>Open the parent post to walk the chain toward the ",
                    "chat that produced this post; the task-enricher log ",
                    "analyser scores matching agent logs by these keywords.</p>"
                ),
                esc(&reply_to_str),
                kw_display,
                "ok"
            ),
        );
        result.insert("reply_to".into(), reply_to_str);
        result.insert("keywords".into(), keywords_json);
        result.insert("status".into(), "ok".into());

        Ok(result)
    }
}
