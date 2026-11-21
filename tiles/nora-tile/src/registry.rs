//! registry — what nora says about itself, read rather than assumed.
//!
//! Until this crate existed, nora was a built-in plugin whose four buttons all
//! answered "nora registry actions disabled: no shell-out allowed", and the only
//! real measurement of the registry lived inside gitmaster. A plugin that cannot
//! answer is not an onboarding; this one reads three endpoints and one config
//! file and says what it proves.
//!
//! The important distinction is purity. `/health` says the registry is fine, and
//! it is — but a `[cargo] proxy` in nora's own config means cargo still falls
//! through to upstream, so a build is *cached*, not offline-reproducible. The
//! served `/cargo/index/config.json` cannot show that, because it is what the
//! proxy hands the client; only the file on disk can.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use serde::Deserialize;

use crate::http;

/// Where nora answers: `KANT_NORA_BASE`, else this host's local registry.
pub const DEFAULT_BASE: &str = "http://127.0.0.1:4000";

/// Per request. nora answers a missing index document in 12–27 ms, so a second
/// is generous; the tile is on a request path and must not stall a page.
const TIMEOUT: Duration = Duration::from_millis(900);

/// `/health`, as much of it as the tile reads.
#[derive(Debug, Clone, Deserialize)]
pub struct Health {
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub uptime_seconds: u64,
    #[serde(default)]
    pub storage: Storage,
    #[serde(default)]
    pub registries: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Storage {
    #[serde(default)]
    pub backend: String,
    #[serde(default)]
    pub reachable: bool,
    #[serde(default)]
    pub total_size_bytes: u64,
}

/// What a config file says about reaching crates.io.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Purity {
    /// No proxy line: resolution stops at nora.
    OfflinePure,
    /// A proxy is configured; resolution falls through to upstream.
    Proxied(String),
    /// Nothing readable, so nothing proven.
    NoConfig,
}

/// Look for `proxy = "…"` in the `[cargo]` table of a nora config.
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

/// Config files to try, in order. `KANT_NORA_CONFIG` wins when set.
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
        let Some((labels, value)) = line.rsplit_once(' ') else {
            continue;
        };
        let Ok(count) = value.parse::<u64>() else {
            continue;
        };
        let label = |key: &str| {
            labels
                .split(&format!("{key}=\""))
                .nth(1)
                .and_then(|rest| rest.split('"').next())
                .unwrap_or("?")
                .to_string()
        };
        out.push((label("registry"), label("result"), count));
    }
    out
}

/// The sparse-index path cargo would request for a crate name.
///
/// The prefix rule is crates.io's, and nora follows it: 1 and 2 character names
/// live in fixed buckets, 3 character names in `3/<first letter>/`, and the rest
/// split `ab/cd/`.
pub fn index_path(name: &str) -> String {
    let chars: Vec<char> = name.chars().collect();
    match chars.len() {
        0 => name.to_string(),
        1 => format!("1/{name}"),
        2 => format!("2/{name}"),
        3 => format!("3/{}/{name}", chars[0]),
        _ => format!(
            "{}/{}/{name}",
            chars[..2].iter().collect::<String>(),
            chars[2..4].iter().collect::<String>()
        ),
    }
}

/// One measured pass over the registry.
#[derive(Debug, Clone)]
pub struct Report {
    pub base: String,
    pub health: Option<Health>,
    pub health_error: Option<String>,
    pub client_config: Option<String>,
    pub purity: Purity,
    pub config_path: Option<String>,
    pub counters: Vec<(String, String, u64)>,
    pub counters_error: Option<String>,
}

impl Report {
    pub fn version(&self) -> &str {
        self.health
            .as_ref()
            .map(|health| health.version.as_str())
            .filter(|version| !version.is_empty())
            .unwrap_or("?")
    }

    pub fn registries_ok(&self) -> (usize, usize) {
        match &self.health {
            None => (0, 0),
            Some(health) => (
                health
                    .registries
                    .values()
                    .filter(|state| state.as_str() == "ok")
                    .count(),
                health.registries.len(),
            ),
        }
    }

    /// `up` needs every claim: answering, healthy, every registry ok, and no
    /// upstream proxy. Anything less is `warn`, because "cached" is not "pure".
    pub fn status(&self) -> &'static str {
        let Some(health) = &self.health else {
            return "down";
        };
        if health.status != "healthy" {
            return "warn";
        }
        if !health.storage.reachable && !health.storage.backend.is_empty() {
            return "warn";
        }
        let (ok, total) = self.registries_ok();
        if ok != total {
            return "warn";
        }
        if !matches!(self.purity, Purity::OfflinePure) {
            return "warn";
        }
        "up"
    }

    pub fn purity_note(&self) -> String {
        match (&self.purity, &self.config_path) {
            (Purity::OfflinePure, Some(path)) => format!("offline-pure, no proxy in {path}"),
            (Purity::OfflinePure, None) => "offline-pure, no proxy found".to_string(),
            (Purity::Proxied(url), path) => match path {
                Some(path) => format!("cached, not offline-pure: proxy = {url} in {path}"),
                None => format!("cached, not offline-pure: proxy = {url}"),
            },
            (Purity::NoConfig, _) => "purity unknown: no readable nora config".to_string(),
        }
    }

    /// The one sentence the tile exists to say.
    pub fn headline(&self) -> String {
        let Some(health) = &self.health else {
            return format!(
                "nora is not answering on {}: {}",
                self.base,
                self.health_error.as_deref().unwrap_or("no error recorded")
            );
        };
        let (ok, total) = self.registries_ok();
        format!(
            "nora {} answering: {}/{} registries ok, {}, {:.1} MB stored",
            self.version(),
            ok,
            total,
            self.purity_note(),
            health.storage.total_size_bytes as f64 / 1_048_576.0
        )
    }
}

/// Read every surface once. No retries: a failed probe stays a failed probe.
pub fn measure() -> Report {
    let base = std::env::var("KANT_NORA_BASE").unwrap_or_else(|_| DEFAULT_BASE.to_string());

    let (health, health_error) = match http::get(&format!("{base}/health"), TIMEOUT) {
        Ok((200, body)) => match serde_json::from_str::<Health>(&body) {
            Ok(health) => (Some(health), None),
            Err(error) => (None, Some(format!("health is not JSON: {error}"))),
        },
        Ok((status, _)) => (None, Some(format!("/health answered {status}"))),
        Err(error) => (None, Some(error)),
    };

    let client_config = match http::get(&format!("{base}/cargo/index/config.json"), TIMEOUT) {
        Ok((200, body)) => Some(body.trim().to_string()),
        Ok((status, _)) => Some(format!("/cargo/index/config.json answered {status}")),
        Err(error) => Some(format!("unreachable: {error}")),
    };

    let mut purity = Purity::NoConfig;
    let mut config_path = None;
    for candidate in config_candidates() {
        if let Ok(text) = std::fs::read_to_string(&candidate) {
            purity = purity_from_config(&text);
            config_path = Some(candidate.display().to_string());
            break;
        }
    }

    let (counters, counters_error) = match http::get(&format!("{base}/metrics"), TIMEOUT) {
        Ok((200, body)) => (cache_counters(&body).into_iter().take(12).collect(), None),
        Ok((status, _)) => (Vec::new(), Some(format!("/metrics answered {status}"))),
        Err(error) => (Vec::new(), Some(error)),
    };

    Report {
        base,
        health,
        health_error,
        client_config,
        purity,
        config_path,
        counters,
        counters_error,
    }
}

/// One version entry from a sparse-index document (newline-delimited JSON).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    pub vers: String,
    pub yanked: bool,
}

/// What the index holds for one crate: a document, or a 404.
#[derive(Debug, Clone)]
pub struct CrateDoc {
    pub name: String,
    pub status: Option<u16>,
    pub versions: Vec<Version>,
    pub error: Option<String>,
}

impl CrateDoc {
    pub fn present(&self) -> bool {
        self.status == Some(200) && !self.versions.is_empty()
    }

    pub fn latest(&self) -> Option<&Version> {
        self.versions.iter().rev().find(|version| !version.yanked)
    }
}

/// Crate names reach a URL path, so anything that is not a crate name is
/// refused rather than escaped: `serde/../../etc` is not a crate.
pub fn valid_crate_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Parse a sparse-index document. Malformed lines are skipped, not counted.
pub fn parse_versions(document: &str) -> Vec<Version> {
    document
        .lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter_map(|entry| {
            let vers = entry.get("vers")?.as_str()?.to_string();
            Some(Version {
                vers,
                yanked: entry
                    .get("yanked")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false),
            })
        })
        .collect()
}

/// Ask the index about one crate.
pub fn crate_doc(base: &str, name: &str) -> CrateDoc {
    if !valid_crate_name(name) {
        return CrateDoc {
            name: name.to_string(),
            status: None,
            versions: Vec::new(),
            error: Some(format!("not a crate name: {name}")),
        };
    }
    let url = format!("{base}/cargo/index/{}", index_path(name));
    match http::get(&url, TIMEOUT) {
        Ok((200, body)) => CrateDoc {
            name: name.to_string(),
            status: Some(200),
            versions: parse_versions(&body),
            error: None,
        },
        Ok((status, _)) => CrateDoc {
            name: name.to_string(),
            status: Some(status),
            versions: Vec::new(),
            error: None,
        },
        Err(error) => CrateDoc {
            name: name.to_string(),
            status: None,
            versions: Vec::new(),
            error: Some(error),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(health: Option<Health>, purity: Purity) -> Report {
        Report {
            base: "http://127.0.0.1:4000".into(),
            health,
            health_error: None,
            client_config: None,
            purity,
            config_path: Some("/mnt/data1/nora/config/nora.toml".into()),
            counters: Vec::new(),
            counters_error: None,
        }
    }

    fn healthy() -> Health {
        Health {
            status: "healthy".into(),
            version: "0.9.2".into(),
            uptime_seconds: 539_540,
            storage: Storage {
                backend: "local".into(),
                reachable: true,
                total_size_bytes: 267_408_812,
            },
            registries: [
                ("cargo".to_string(), "ok".to_string()),
                ("npm".to_string(), "ok".to_string()),
            ]
            .into_iter()
            .collect(),
        }
    }

    #[test]
    fn a_cargo_proxy_is_purity_debt() {
        let text = "[cargo]\nproxy = \"https://crates.io\"\nproxy_timeout = 30\n";
        assert_eq!(
            purity_from_config(text),
            Purity::Proxied("https://crates.io".into())
        );
    }

    #[test]
    fn no_proxy_line_is_offline_pure() {
        assert_eq!(
            purity_from_config("[cargo]\nenabled = true\n"),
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
        assert_eq!(counters[0], ("cargo".to_string(), "hit".to_string(), 4089));
    }

    #[test]
    fn index_paths_follow_the_sparse_prefix_rule() {
        assert_eq!(index_path("a"), "1/a");
        assert_eq!(index_path("ab"), "2/ab");
        assert_eq!(index_path("abc"), "3/a/abc");
        assert_eq!(index_path("serde"), "se/rd/serde");
        assert_eq!(index_path("serde_json"), "se/rd/serde_json");
    }

    #[test]
    fn versions_come_from_newline_delimited_documents() {
        let document = "{\"name\":\"x\",\"vers\":\"0.1.0\",\"yanked\":false}\n\
                        {\"name\":\"x\",\"vers\":\"0.2.0\",\"yanked\":true}\n\
                        {\"name\":\"x\",\"vers\":\"0.2.1\",\"yanked\":false}\n";
        let versions = parse_versions(document);
        assert_eq!(versions.len(), 3);
        assert!(versions[1].yanked);
        let doc = CrateDoc {
            name: "x".into(),
            status: Some(200),
            versions,
            error: None,
        };
        // Latest must skip the yanked one, not just take the last line.
        assert_eq!(doc.latest().unwrap().vers, "0.2.1");
        assert!(doc.present());
    }

    #[test]
    fn status_needs_every_claim_not_just_health() {
        // A healthy registry that proxies to crates.io is cached, not pure.
        let proxied = report(
            Some(healthy()),
            Purity::Proxied("https://crates.io".into()),
        );
        assert_eq!(proxied.status(), "warn");
        assert!(proxied.headline().contains("not offline-pure"));

        let pure = report(Some(healthy()), Purity::OfflinePure);
        assert_eq!(pure.status(), "up");

        // No readable config proves nothing, so it cannot be `up`.
        let unknown = report(Some(healthy()), Purity::NoConfig);
        assert_eq!(unknown.status(), "warn");

        // Unreachable is `down`, and the headline says which failure it was.
        let mut down = report(None, Purity::OfflinePure);
        down.health_error = Some("connect 127.0.0.1:4000: refused".into());
        assert_eq!(down.status(), "down");
        assert!(down.headline().contains("refused"));
    }

    #[test]
    fn a_registry_that_is_not_ok_degrades_the_status() {
        let mut health = healthy();
        health.registries.insert("pypi".into(), "degraded".into());
        assert_eq!(report(Some(health), Purity::OfflinePure).status(), "warn");
    }

    #[test]
    fn a_path_is_not_a_crate_name() {
        for name in ["serde", "serde_json", "gix-utils", "x"] {
            assert!(valid_crate_name(name), "{name} should be valid");
        }
        for name in ["", "../etc", "a/b", "serde.json", "se rd"] {
            assert!(!valid_crate_name(name), "{name} should be refused");
        }
        assert!(!valid_crate_name(&"x".repeat(65)));
        let doc = crate_doc("http://127.0.0.1:4000", "../etc");
        assert!(!doc.present());
        assert!(doc.error.unwrap().contains("not a crate name"));
    }
}
