//! conformance — gitplan.org's five properties, measured per unit.
//!
//! The plan is explicit that this is "only a policy once they are measured per
//! unit — every piece exists except the join". So the join is here, and where a
//! join is not possible the cell says `unknown` with the reason. A unit cannot
//! pass a property it was not measured on.
//!
//!   1. pipelight  — the owning repo carries a pipelight.toml
//!   2. forgejo    — a mdupont/* repository of that name answers on :3000
//!   3. shmem      — pool health is endpoint-level; no per-service registration
//!                   exists, so this is `unknown` by construction
//!   4. tasks      — a dotagents task directory naming the service
//!   5. sparql     — the documented endpoint is asked once; per-unit depends on
//!                   it holding the unit's records, which it does not yet

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::http;
use crate::plugin::{owning_repo, Ctx, Status};
use crate::plugins::systemd;

#[derive(Debug, Clone)]
pub struct Cell {
    pub status: Status,
    pub detail: String,
}

impl Cell {
    fn new(status: Status, detail: impl Into<String>) -> Cell {
        Cell {
            status,
            detail: detail.into(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct UnitScore {
    pub unit: String,
    pub exec: String,
    /// How the owning repo was established: `exec path`, `by name`, or `none`.
    pub mapping: String,
    pub repo: Option<PathBuf>,
    pub cells: Vec<Cell>,
}

impl UnitScore {
    /// Passed out of the properties that were measurable at all. `unknown` never
    /// counts as a pass, and is never counted as a failure either.
    pub fn score(&self) -> (usize, usize) {
        let measurable: Vec<&Cell> = self
            .cells
            .iter()
            .filter(|c| c.status != Status::Unknown)
            .collect();
        let passed = measurable
            .iter()
            .filter(|c| c.status == Status::Up)
            .count();
        (passed, measurable.len())
    }
}

#[derive(Debug, Clone)]
pub struct Report {
    pub units: Vec<UnitScore>,
    pub properties: Vec<String>,
    pub pools: Vec<(u16, bool)>,
    pub sparql: Cell,
    pub truncated: bool,
    pub took_ms: u128,
}

fn pool_ports() -> Vec<u16> {
    vec![8150, 8151, 8152, 8154]
}

fn probe_pools(timeout: Duration) -> Vec<(u16, bool)> {
    pool_ports()
        .into_iter()
        .map(|port| {
            let url = format!("http://127.0.0.1:{port}/health");
            (port, matches!(http::get(&url, timeout), Ok((200, _))))
        })
        .collect()
}

/// A repo for the unit: from the ExecStart path when possible, else by name
/// under the repo roots. The second is a heuristic and is labelled as one.
fn resolve_repo(cx: &Ctx, unit: &str, exec: &str) -> (String, Option<PathBuf>) {
    if let Some(repo) = owning_repo(Path::new(exec)) {
        return ("exec path".to_string(), Some(repo));
    }
    let stem = unit.trim_end_matches(".service");
    let tokens: Vec<&str> = stem.split('-').filter(|t| t.len() >= 4).collect();
    let mut partial: Option<PathBuf> = None;
    for root in &cx.worktree_roots {
        let Ok(entries) = std::fs::read_dir(root) else {
            continue;
        };
        for entry in entries.flatten().take(2_000) {
            let name = entry.file_name().to_string_lossy().to_string();
            let is_repo =
                entry.path().join(".git").exists() || entry.path().join("pipelight.toml").exists();
            if !is_repo {
                continue;
            }
            // An exact name beats a substring: `pastebin` is the repo, while
            // `pastebin-cidrefs` and `pastebin-tiles-bin` only resemble it.
            if tokens.iter().any(|token| *token == name) {
                return ("by name".to_string(), Some(entry.path()));
            }
            if partial.is_none() && tokens.iter().any(|token| name.contains(token)) {
                partial = Some(entry.path());
            }
        }
    }
    match partial {
        Some(path) => ("by name (partial)".to_string(), Some(path)),
        None => ("none".to_string(), None),
    }
}

/// This forge's mirrors are flattened: `mdupont/github.com__<owner>__<repo>`.
/// A plain `mdupont/<name>` lookup answers 404 for a repository that exists, so
/// both conventions are tried, and the cell says which one matched.
pub fn forgejo_candidates(name: &str) -> Vec<String> {
    vec![
        format!("mdupont/{name}"),
        format!("mdupont/github.com__mdupont__{name}"),
    ]
}

/// The last`__`-separated segment of a flattened mirror name.
pub fn flat_tail(full_name: &str) -> &str {
    full_name.rsplit("__").next().unwrap_or(full_name)
}

fn forgejo_repo(name: &str, timeout: Duration) -> Cell {
    let base = std::env::var("KANT_FORGEJO_BASE").unwrap_or_else(|_| "http://127.0.0.1:3000".into());
    let wanted = name.to_ascii_lowercase();
    for candidate in forgejo_candidates(name) {
        match http::get(&format!("{base}/api/v1/repos/{candidate}"), timeout) {
            Ok((200, _)) => return Cell::new(Status::Up, format!("{candidate} answers")),
            Ok((404, _)) | Ok((403, _)) => continue,
            Ok((status, _)) => {
                return Cell::new(Status::Unknown, format!("{candidate} answered {status}"))
            }
            Err(e) => return Cell::new(Status::Unknown, format!("forgejo unreachable: {e}")),
        }
    }
    // Mirrors are flattened by upstream owner, which the unit cannot know, so
    // ask the search API and accept only an exact name at the tail.
    let url = format!("{base}/api/v1/repos/search?q={name}&limit=50");
    match http::get(&url, timeout) {
        Ok((200, body)) => match serde_json::from_str::<serde_json::Value>(&body) {
            Ok(value) => {
                let hits: Vec<String> = value
                    .get("data")
                    .and_then(|d| d.as_array())
                    .map(|rows| {
                        rows.iter()
                            .filter_map(|row| row.get("full_name").and_then(|n| n.as_str()))
                            .filter(|full| flat_tail(full).eq_ignore_ascii_case(&wanted))
                            .map(|full| full.to_string())
                            .collect()
                    })
                    .unwrap_or_default();
                match hits.first() {
                    Some(full) => Cell::new(Status::Up, format!("{full} answers (search)")),
                    None => Cell::new(Status::Down, format!("no repository ending in {name}")),
                }
            }
            Err(e) => Cell::new(Status::Unknown, format!("search body unparseable: {e}")),
        },
        Ok((status, _)) => Cell::new(Status::Unknown, format!("search answered {status}")),
        Err(e) => Cell::new(Status::Unknown, format!("forgejo unreachable: {e}")),
    }
}

fn task_named(cx: &Ctx, needle: &str) -> Cell {
    if needle.len() < 4 {
        return Cell::new(Status::Unknown, "unit name too short to join on");
    }
    let mut looked = 0usize;
    for root in &cx.task_roots {
        let Ok(entries) = std::fs::read_dir(root) else {
            continue;
        };
        for entry in entries.flatten() {
            looked += 1;
            if looked > 4_000 {
                return Cell::new(Status::Unknown, format!("stopped after {looked} task dirs"));
            }
            let name = entry.file_name().to_string_lossy().to_string();
            if name.contains(needle) {
                return Cell::new(Status::Up, name);
            }
        }
    }
    Cell::new(Status::Down, format!("no task dir naming {needle} ({looked} looked at)"))
}

/// Ask the documented SPARQL endpoint once. It cannot answer per unit yet, so
/// the result is an endpoint fact and every unit's cell stays `unknown`.
fn probe_sparql(timeout: Duration) -> Cell {
    let url = std::env::var("KANT_SPARQL_URL")
        .unwrap_or_else(|_| "http://127.0.0.1:8091/api/sparql".to_string());
    let query = "SELECT ?s WHERE { ?s ?p ?o } LIMIT 1";
    match http::post_json(&url, query, timeout) {
        Ok((200, body)) => Cell::new(
            Status::Up,
            format!(
                "{url} answers ({} bytes); per-unit records are not registered",
                body.len()
            ),
        ),
        Ok((status, _)) => Cell::new(
            Status::Down,
            format!("{url} answered {status}: not the SPARQL endpoint"),
        ),
        Err(e) => Cell::new(Status::Unknown, format!("{url}: {e}")),
    }
}

pub fn build(cx: &Ctx, limit: usize) -> Report {
    let start = Instant::now();
    let timeout = Duration::from_millis(200);
    let mut truncated = false;

    let units = systemd::running_units().unwrap_or_default();
    let mut scores = Vec::new();

    for unit in units.iter() {
        if scores.len() >= limit {
            truncated = true;
            break;
        }
        let Some(exec) = systemd::exec_start_of(unit) else {
            continue;
        };
        if !systemd::is_ours(&exec) {
            continue;
        }

        let (mapping, repo) = resolve_repo(cx, unit, &exec);
        let repo_name = repo
            .as_ref()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_string()))
            .unwrap_or_else(|| unit.trim_end_matches(".service").to_string());

        let pipelight = match &repo {
            Some(repo) => {
                let file = repo.join("pipelight.toml");
                if file.exists() {
                    Cell::new(Status::Up, file.display().to_string())
                } else {
                    Cell::new(Status::Down, format!("{} has no pipelight.toml", repo.display()))
                }
            }
            None => Cell::new(Status::Unknown, "no owning repo could be established"),
        };
        let forgejo = forgejo_repo(&repo_name, timeout);
        let shmem = Cell::new(
            Status::Unknown,
            "endpoint-level only: no per-service registration step exists",
        );
        let task = task_named(cx, &repo_name);
        let sparql = Cell::new(Status::Unknown, "endpoint asked, per-unit records absent");

        scores.push(UnitScore {
            unit: unit.clone(),
            exec,
            mapping,
            repo,
            cells: vec![pipelight, forgejo, shmem, task, sparql],
        });
    }

    Report {
        units: scores,
        properties: vec![
            "built via pipelight".to_string(),
            "has a forgejo project".to_string(),
            "prefetched into IPLD shmem".to_string(),
            "has tasks in ~/dotagents".to_string(),
            "queryable via SPARQL".to_string(),
        ],
        pools: probe_pools(timeout),
        sparql: probe_sparql(Duration::from_millis(400)),
        truncated,
        took_ms: start.elapsed().as_millis(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unit(cells: Vec<Cell>) -> UnitScore {
        UnitScore {
            unit: "x.service".into(),
            exec: "/mnt/x".into(),
            mapping: "none".into(),
            repo: None,
            cells,
        }
    }

    #[test]
    fn forgejo_tries_the_flattened_mirror_name_too() {
        let candidates = forgejo_candidates("pastebin");
        assert_eq!(candidates[0], "mdupont/pastebin");
        assert_eq!(candidates[1], "mdupont/github.com__mdupont__pastebin");
    }

    #[test]
    fn a_flattened_name_is_matched_by_its_tail() {
        assert_eq!(flat_tail("mdupont/github.com__Soptq__ipfs-pastebin"), "ipfs-pastebin");
        assert_eq!(flat_tail("mdupont/pastebin"), "mdupont/pastebin");
    }

    #[test]
    fn unknown_is_neither_a_pass_nor_a_failure() {
        let score = unit(vec![
            Cell::new(Status::Up, "a"),
            Cell::new(Status::Down, "b"),
            Cell::new(Status::Unknown, "c"),
        ]);
        assert_eq!(score.score(), (1, 2));
    }

    #[test]
    fn a_unit_with_nothing_measurable_scores_zero_of_zero() {
        let score = unit(vec![Cell::new(Status::Unknown, "no repo")]);
        assert_eq!(score.score(), (0, 0));
    }
}
