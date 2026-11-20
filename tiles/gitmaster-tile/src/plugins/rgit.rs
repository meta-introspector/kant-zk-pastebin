//! rgit — the Rust-side git tooling, looked for rather than assumed.
//!
//! Nothing on this host currently provides an `rgit` binary or repository, and
//! a plugin that invented one would be lying with a lamp. So this one lists
//! every place it looked, reports `missing`, and shows what the plain `git` on
//! `PATH` is — because that is what actually reads the mirrors today.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::plugin::{path_state, Ctx, Finding, Plugin, Status, Table};
use crate::plugins::pipelight::find_in_path;

pub struct Rgit;

pub fn known_places() -> Vec<PathBuf> {
    [
        "/home/mdupont/bin/rgit",
        "/usr/local/bin/rgit",
        "/usr/bin/rgit",
        "/home/mdupont/rgit",
        "/mnt/data3/projects_real/rgit",
        "/mnt/data3/kant/rgit",
    ]
    .iter()
    .map(PathBuf::from)
    .collect()
}

/// Bare mirrors named like rgit, one owner level down.
pub fn mirrors_named(mirrors: &Path, needle: &str, cap: usize) -> Vec<String> {
    let mut out = Vec::new();
    let Ok(owners) = std::fs::read_dir(mirrors) else {
        return out;
    };
    for owner in owners.flatten().take(cap) {
        let Ok(repos) = std::fs::read_dir(owner.path()) else {
            continue;
        };
        for repo in repos.flatten() {
            let name = repo.file_name().to_string_lossy().to_ascii_lowercase();
            if name.contains(needle) {
                out.push(repo.path().display().to_string());
            }
        }
    }
    out
}

fn version_of(program: &str) -> Option<String> {
    let output = Command::new(program).arg("--version").output().ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

impl Plugin for Rgit {
    fn id(&self) -> &'static str {
        "rgit"
    }

    fn title(&self) -> &'static str {
        "rgit"
    }

    fn what(&self) -> &'static str {
        "the Rust git tooling: present, or honestly absent with the places that were searched"
    }

    fn probe(&self, cx: &Ctx) -> Finding {
        let mut table = Table::new(&["searched", "state"]);
        let mut found: Option<PathBuf> = None;

        let mut places = known_places();
        if let Some(path) = find_in_path("rgit") {
            places.push(path);
        }
        for place in &places {
            let state = path_state(place);
            table.push(vec![place.display().to_string(), state.to_string()]);
            if state == "file" || state == "dir" {
                found = Some(place.clone());
            }
        }

        let mirrors = mirrors_named(&cx.mirrors, "rgit", 400);
        for mirror in mirrors.iter().take(10) {
            table.push(vec![mirror.clone(), "mirror".to_string()]);
            if found.is_none() {
                found = Some(PathBuf::from(mirror));
            }
        }

        let git = version_of("git").unwrap_or_else(|| "git --version failed".to_string());

        match found {
            Some(path) => Finding::new(
                Status::Up,
                format!("rgit is present at {}", path.display()),
            )
            .fact("found", path.display().to_string())
            .fact("git", git)
            .table(table)
            .note("presence is all this proves: no rgit command was run"),
            None => Finding::new(
                Status::Missing,
                "no rgit on this host — the mirrors are read by plain git",
            )
            .fact("searched", places.len().to_string())
            .fact("mirrors named rgit", mirrors.len().to_string())
            .fact("git", git)
            .table(table)
            .note("missing is the finding: nothing here should be reported as rgit-backed until it is installed"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mirrors_are_found_by_name_and_absent_root_is_empty() {
        let root = std::env::temp_dir().join(format!("gmt-rgit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("someone/rgit.git")).unwrap();
        std::fs::create_dir_all(root.join("someone/other.git")).unwrap();

        let found = mirrors_named(&root, "rgit", 100);
        assert_eq!(found.len(), 1);
        assert!(found[0].ends_with("rgit.git"));
        assert!(mirrors_named(Path::new("/nope"), "rgit", 10).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }
}
