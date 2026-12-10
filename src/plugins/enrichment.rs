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

        result.insert("reply_to".into(), reply_to_str);
        result.insert("keywords".into(), keywords_json);
        result.insert("status".into(), "ok".into());

        Ok(result)
    }
}
