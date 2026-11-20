//! nora — getnora's registry, the thing every build is supposed to resolve from.
//!
//! gitplan.org's first principle is "everything is built from git, with nix,
//! against nora", and its measured caveat is that the crates.io proxy is still
//! enabled, so builds are cached but not offline-pure. The office reads the
//! registry's own health, its client index config, and — where a config file is
//! readable — whether `[cargo] proxy` still points at crates.io. It reports the
//! purity it can prove, and `unknown` where it cannot.

use std::path::PathBuf;
use std::time::Duration;

use serde_json::Value;

use crate::http;
use crate::plugin::{Ctx, Finding, Plugin, Status, Table};

pub const DEFAULT_BASE: &str = "http://127.0.0.1:4000";

pub struct Nora;

/// What a config file says about reaching crates.io.
#[derive(Debug, PartialEq, Eq)]
pub enum Purity {
    /// No proxy line: resolution stops at nora.
    OfflinePure,
    /// A proxy is configured; builds fall back to the upstream index.
    Proxied(String),
    /// Nothing to read.
    NoConfig,
}

/// Look for `proxy = "…"` in a nora config. Only the `[cargo]` table matters.
pub fn purity_from_config(text: &str) -> Purity {
    let mut in_cargo = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_cargo = line == "[cargo]";
            continue;
        }
        if !in_cargo {
            continue;
        }
        if let Some(rest) = line.strip_prefix("proxy") {
            let rest = rest.trim_start();
            if let Some(value) = rest.strip_prefix('=') {
                let value = value.trim().trim_matches('"');
                if !value.is_empty() {
                    return Purity::Proxied(value.to_string());
                }
            }
        }
    }
    Purity::OfflinePure
}

fn config_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(explicit) = std::env::var("KANT_NORA_CONFIG") {
        out.push(PathBuf::from(explicit));
    }
    out.extend(
        [
            "/mnt/data1/nora/config/nora.toml",
            "/mnt/data1/nora/config.toml",
            "/mnt/data1/nora/nora.toml",
            "/mnt/data3/projects_real/nora/config.toml",
            "/etc/nora/config.toml",
        ]
        .iter()
        .map(PathBuf::from),
    );
    out
}

/// `nora_cache_requests_total{registry="cargo",result="hit"} 4089`
pub fn cache_counters(metrics: &str) -> Vec<(String, String, u64)> {
    let mut out = Vec::new();
    for line in metrics.lines() {
        if !line.starts_with("nora_cache_requests_total{") {
            continue;
        }
        let (labels, value) = match line.rsplit_once(' ') {
            Some(parts) => parts,
            None => continue,
        };
        let Ok(count) = value.parse::<u64>() else {
            continue;
        };
        let registry = labels
            .split("registry=\"")
            .nth(1)
            .and_then(|r| r.split('"').next())
            .unwrap_or("?")
            .to_string();
        let result = labels
            .split("result=\"")
            .nth(1)
            .and_then(|r| r.split('"').next())
            .unwrap_or("?")
            .to_string();
        out.push((registry, result, count));
    }
    out
}

impl Plugin for Nora {
    fn id(&self) -> &'static str {
        "nora"
    }

    fn title(&self) -> &'static str {
        "nora (getnora)"
    }

    fn what(&self) -> &'static str {
        "the registry: is it answering, what does it hold, and is the crates.io proxy still on"
    }

    fn probe(&self, cx: &Ctx) -> Finding {
        let base = std::env::var("KANT_NORA_BASE").unwrap_or_else(|_| DEFAULT_BASE.to_string());
        let timeout = cx.timeout.max(Duration::from_millis(400));

        let health = match http::get(&format!("{base}/health"), timeout) {
            Ok((200, body)) => body,
            Ok((status, _)) => {
                return Finding::new(Status::Down, format!("nora answered {status} on /health"))
                    .fact("base", base)
            }
            Err(e) => {
                return Finding::new(Status::Down, "nora is not answering on loopback")
                    .fact("base", base)
                    .fact("error", e)
            }
        };
        let parsed: Value = serde_json::from_str(&health).unwrap_or(Value::Null);
        let version = parsed
            .get("version")
            .and_then(Value::as_str)
            .unwrap_or("?")
            .to_string();
        let storage_bytes = parsed
            .pointer("/storage/total_size_bytes")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let registries = parsed
            .get("registries")
            .and_then(Value::as_object)
            .map(|map| {
                map.iter()
                    .map(|(k, v)| format!("{k}={}", v.as_str().unwrap_or("?")))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();

        // The index config is what a cargo client is told to use.
        let client_index = match http::get(&format!("{base}/cargo/index/config.json"), timeout) {
            Ok((200, body)) => body,
            Ok((status, _)) => format!("{status}"),
            Err(e) => format!("unreachable: {e}"),
        };

        let mut purity = Purity::NoConfig;
        let mut config_seen = String::new();
        for candidate in config_candidates() {
            if let Ok(text) = std::fs::read_to_string(&candidate) {
                purity = purity_from_config(&text);
                config_seen = candidate.display().to_string();
                break;
            }
        }

        let mut table = Table::new(&["registry", "result", "count"]);
        if let Ok((200, metrics)) = http::get(&format!("{base}/metrics"), timeout) {
            for (registry, result, count) in cache_counters(&metrics).into_iter().take(12) {
                table.push(vec![registry, result, count.to_string()]);
            }
        }

        let status = match purity {
            Purity::OfflinePure => Status::Up,
            Purity::Proxied(_) => Status::Degraded,
            // Health is fine but purity unproven: degraded, not "up".
            Purity::NoConfig => Status::Degraded,
        };

        let purity_line = match &purity {
            Purity::OfflinePure => format!("no proxy in {config_seen}: offline-pure"),
            Purity::Proxied(url) => format!("proxy = {url}: cached, not offline-pure"),
            Purity::NoConfig => "no readable config: purity unknown".to_string(),
        };

        Finding::new(
            status,
            format!("nora {version} answering, {} registries ok", registries.len()),
        )
        .fact("base", base)
        .fact("uptime_seconds", parsed.get("uptime_seconds").and_then(Value::as_u64).unwrap_or(0).to_string())
        .fact("storage_bytes", storage_bytes.to_string())
        .fact("registries", registries.join(" "))
        .fact("client index config", client_index)
        .fact("purity", purity_line)
        .fact("config file", if config_seen.is_empty() { "none readable".to_string() } else { config_seen })
        .table(table)
        .note("purity is read from a config file on disk; the served index config cannot show it")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cargo_proxy_is_purity_debt() {
        let text = "[cargo]\nproxy = \"https://index.crates.io\"\n";
        assert_eq!(
            purity_from_config(text),
            Purity::Proxied("https://index.crates.io".into())
        );
    }

    #[test]
    fn no_proxy_line_is_offline_pure() {
        assert_eq!(
            purity_from_config("[cargo]\nstorage = \"local\"\n"),
            Purity::OfflinePure
        );
        // A proxy under another table is not the cargo proxy.
        assert_eq!(
            purity_from_config("[docker]\nproxy = \"http://x\"\n"),
            Purity::OfflinePure
        );
    }

    #[test]
    fn cache_counters_are_read_from_prometheus_text() {
        let metrics = "# HELP nora_cache_requests_total Total cache requests\n\
                       nora_cache_requests_total{registry=\"cargo\",result=\"hit\"} 4089\n\
                       nora_cache_requests_total{registry=\"cargo\",result=\"miss\"} 1137\n\
                       nora_downloads_total 12\n";
        let counters = cache_counters(metrics);
        assert_eq!(counters.len(), 2);
        assert_eq!(
            counters[0],
            ("cargo".to_string(), "hit".to_string(), 4089)
        );
    }
}
