//! pipelight — the orchestrator that is supposed to build, publish and deploy.
//!
//! "A service with no pipeline is not deployed, it is hoped-for." The plugin
//! looks at the three things that sentence depends on: a `pipelight` binary
//! that actually resolves (gitplan.org records a unit FAILED 203/EXEC because
//! ExecStart pinned a GC'd nix path), the pipeline files the owning repos
//! carry, and the HTTP front that answers at :8091.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::http;
use crate::plugin::{path_state, Ctx, Finding, Plugin, Status, Table};

pub struct Pipelight;

/// Where a `pipelight` binary has been known to be pinned.
pub fn known_binaries() -> Vec<PathBuf> {
    [
        "/home/mdupont/bin/pipelight",
        "/run/system-manager/sw/bin/pipelight",
        "/nix/var/nix/profiles/default/bin/pipelight",
        "/usr/local/bin/pipelight",
    ]
    .iter()
    .map(PathBuf::from)
    .collect()
}

/// Resolve `name` through `PATH`, the way a unit without an absolute path does.
pub fn find_in_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var("PATH").unwrap_or_default();
    for dir in path.split(':').filter(|d| !d.is_empty()) {
        let candidate = Path::new(dir).join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Pipelines {
    pub files: Vec<String>,
    pub truncated: bool,
}

/// Ask `find` for the pipeline files, bounded by `timeout`.
///
/// The internal walker below is the fallback; `find` sees the whole tree, so a
/// repo with a large `target/` cannot starve the repos behind it.
pub fn find_pipelines(roots: &[PathBuf], seconds: u32) -> Option<Pipelines> {
    let mut command = std::process::Command::new("timeout");
    command.arg(seconds.to_string()).arg("find");
    for root in roots.iter().filter(|r| r.is_dir()) {
        command.arg(root);
    }
    let output = command
        .args(["-maxdepth", "4", "-name", "pipelight.toml", "-not", "-path", "*/target/*"])
        .output()
        .ok()?;
    // `find` exits non-zero when any one subtree is unreadable, but the paths it
    // did print are still true. Only an empty result falls back to the walker,
    // and a timeout (124) is reported as a truncated count.
    let files: Vec<String> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|l| !l.is_empty() && !l.contains("Permission denied"))
        .map(|l| l.to_string())
        .take(200)
        .collect();
    if files.is_empty() {
        return None;
    }
    Some(Pipelines {
        files,
        truncated: output.status.code() == Some(124),
    })
}

/// Depth-limited walk for `pipelight.toml`, inside an entry and time budget.
pub fn scan_pipelines(roots: &[PathBuf], budget: usize, deadline: Instant) -> Pipelines {
    let mut out = Pipelines::default();
    let mut seen = 0usize;
    let mut stack: Vec<(PathBuf, usize)> = roots
        .iter()
        .filter(|r| r.is_dir())
        .map(|r| (r.clone(), 0usize))
        .collect();

    while let Some((dir, depth)) = stack.pop() {
        if depth >= 4 {
            continue;
        }
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            seen += 1;
            if seen >= budget || Instant::now() > deadline || out.files.len() >= 40 {
                out.truncated = true;
                return out;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            let path = entry.path();
            if name == "pipelight.toml" {
                out.files.push(path.display().to_string());
            } else if name == "target" || name == ".git" || name == "node_modules" {
                continue;
            } else if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                stack.push((path, depth + 1));
            }
        }
    }
    out
}

/// The `<title>` a page declares, for a front that answers in HTML.
pub fn page_title(html: &str) -> Option<String> {
    let start = html.find("<title>")? + "<title>".len();
    let rest = &html[start..];
    let end = rest.find("</title>")?;
    Some(rest[..end].trim().to_string())
}

impl Plugin for Pipelight {
    fn id(&self) -> &'static str {
        "pipelight"
    }

    fn title(&self) -> &'static str {
        "pipelight"
    }

    fn what(&self) -> &'static str {
        "the orchestrator: does the binary resolve, which repos carry a pipeline, does the front answer"
    }

    fn probe(&self, cx: &Ctx) -> Finding {
        let timeout = cx.timeout.max(Duration::from_millis(400));

        // A pinned nix path that was garbage-collected is a broken symlink, and
        // that is exactly the 203/EXEC failure gitplan.org documents.
        let mut binary_table = Table::new(&["candidate", "state"]);
        let mut resolved: Option<PathBuf> = None;
        for candidate in known_binaries() {
            let state = path_state(&candidate);
            binary_table.push(vec![candidate.display().to_string(), state.to_string()]);
            if state == "file" && resolved.is_none() {
                resolved = Some(candidate);
            }
        }
        let from_path = find_in_path("pipelight");
        binary_table.push(vec![
            format!("PATH lookup: {}", from_path.as_ref().map(|p| p.display().to_string()).unwrap_or_else(|| "not found".into())),
            if from_path.is_some() { "file".into() } else { "missing".to_string() },
        ]);

        let api_base = std::env::var("KANT_PIPELIGHT_API")
            .unwrap_or_else(|_| "http://127.0.0.1:8091".to_string());
        let api = match http::get(&format!("{api_base}/"), timeout) {
            Ok((200, body)) => (
                Status::Up,
                page_title(&body).unwrap_or_else(|| "answers, no title".to_string()),
            ),
            Ok((status, _)) => (Status::Down, format!("answered {status}")),
            Err(e) => (Status::Down, format!("unreachable: {e}")),
        };

        let roots: Vec<PathBuf> = std::env::var("KANT_PIPELIGHT_ROOTS")
            .unwrap_or_else(|_| {
                "/mnt/data3/projects_real:/mnt/data3/kant:/home/mdupont/projects".to_string()
            })
            .split(':')
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
            .collect();
        let pipelines = find_pipelines(&roots, 3).unwrap_or_else(|| {
            scan_pipelines(&roots, 8_000, Instant::now() + Duration::from_millis(500))
        });

        let mut owners: Vec<String> = pipelines
            .files
            .iter()
            .filter_map(|f| Path::new(f).parent().map(|p| p.display().to_string()))
            .collect();
        owners.sort();
        owners.dedup();

        let mut table = Table::new(&["pipeline", "owner"]);
        for file in pipelines.files.iter().take(20) {
            let owner = Path::new(file)
                .parent()
                .map(|p| p.display().to_string())
                .unwrap_or_default();
            table.push(vec![file.clone(), owner]);
        }

        let status = match (&resolved, api.0) {
            (None, _) => Status::Missing,
            (Some(_), Status::Up) => Status::Up,
            _ => Status::Degraded,
        };

        let mut finding = Finding::new(
            status,
            format!(
                "{} pipeline files in {} repos; binary {}; front {}",
                pipelines.files.len(),
                owners.len(),
                match &resolved {
                    Some(p) => p.display().to_string(),
                    None => "does not resolve".to_string(),
                },
                api.1
            ),
        )
        .fact(
            "binary",
            resolved
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "none of the known paths resolve".to_string()),
        )
        .fact("front", format!("{api_base} -> {status}", status = api.1))
        .fact("pipeline files", pipelines.files.len().to_string())
        .fact("owning repos", owners.len().to_string())
        .fact("searched", roots.iter().map(|r| r.display().to_string()).collect::<Vec<_>>().join(":"));

        if pipelines.truncated {
            finding = finding.fact("truncated", "yes — the count is a floor");
        }
        if resolved.is_none() {
            finding = finding.note(
                "no pipelight binary resolves: a unit whose ExecStart pins one is the 203/EXEC class",
            );
        }
        finding
            .fact("binary candidates", binary_table.rows.len().to_string())
            .table(table)
            .note("pipeline files are counted, not parsed: a file can exist and name nothing")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("gmt-pl-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn pipelines_are_found_and_target_dirs_skipped() {
        let root = scratch("scan");
        std::fs::create_dir_all(root.join("repo-a")).unwrap();
        std::fs::write(root.join("repo-a/pipelight.toml"), "[[pipelines]]\n").unwrap();
        std::fs::create_dir_all(root.join("repo-b/target/deep")).unwrap();
        std::fs::write(root.join("repo-b/target/deep/pipelight.toml"), "nope").unwrap();

        let found = scan_pipelines(
            &[root.clone()],
            1000,
            Instant::now() + Duration::from_secs(1),
        );
        assert_eq!(found.files.len(), 1, "target/ must be skipped: {:?}", found.files);
        assert!(found.files[0].ends_with("repo-a/pipelight.toml"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_page_title_is_extracted_or_absent() {
        assert_eq!(
            page_title("<html><head><title>pipelight api — /home</title></head>").unwrap(),
            "pipelight api — /home"
        );
        assert_eq!(page_title("<html>no title"), None);
    }
}
