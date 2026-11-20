//! git — the first thing everything else is built from.
//!
//! gitplan.org's mirror rule is `~/git/github.com/<owner>/<repo>.git` first,
//! worktree only if the mirror is absent. This plugin counts what the rule has
//! actually produced: bare mirrors by owner, and worktrees that carry a `.git`
//! file rather than a directory (the shape a linked worktree has). Both scans
//! are deadline-bounded and say how many entries they did not read.

use std::path::Path;
use std::time::Instant;

use crate::plugin::{path_state, Ctx, Finding, Plugin, Status, Table};

/// How many directory entries a probe will look at before it stops.
const ENTRY_BUDGET: usize = 20_000;

pub struct Git;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Mirrors {
    pub owners: usize,
    pub repos: usize,
    pub truncated: bool,
}

/// Walk `<root>/<owner>/<repo>.git`, one level down, inside a budget.
pub fn scan_mirrors(root: &Path, budget: usize, deadline: Instant) -> Mirrors {
    let mut out = Mirrors::default();
    let owners = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(_) => return out,
    };
    let mut seen = 0usize;
    for owner in owners.flatten() {
        if seen >= budget || Instant::now() > deadline {
            out.truncated = true;
            break;
        }
        seen += 1;
        let owner_path = owner.path();
        if !owner_path.is_dir() {
            continue;
        }
        let mut owner_repos = 0usize;
        if let Ok(entries) = std::fs::read_dir(&owner_path) {
            for repo in entries.flatten() {
                seen += 1;
                if seen >= budget || Instant::now() > deadline {
                    out.truncated = true;
                    break;
                }
                if repo.file_name().to_string_lossy().ends_with(".git") {
                    owner_repos += 1;
                }
            }
        }
        if owner_repos > 0 {
            out.owners += 1;
            out.repos += owner_repos;
        }
        if out.truncated {
            break;
        }
    }
    out
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Worktrees {
    pub names: Vec<String>,
    pub truncated: bool,
}

/// A linked worktree has `.git` as a *file* pointing into the main repo.
pub fn scan_worktrees(roots: &[std::path::PathBuf], budget: usize, deadline: Instant) -> Worktrees {
    let mut out = Worktrees::default();
    let mut seen = 0usize;
    for root in roots {
        let entries = match std::fs::read_dir(root) {
            Ok(e) => e,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            seen += 1;
            if seen >= budget || Instant::now() > deadline {
                out.truncated = true;
                return out;
            }
            let dot_git = entry.path().join(".git");
            if dot_git.is_file() {
                out.names.push(format!(
                    "{}/{}",
                    root.display(),
                    entry.file_name().to_string_lossy()
                ));
            }
        }
    }
    out
}

impl Plugin for Git {
    fn id(&self) -> &'static str {
        "git"
    }

    fn title(&self) -> &'static str {
        "git mirrors"
    }

    fn what(&self) -> &'static str {
        "the mirror rule: bare mirrors first, a worktree only when the mirror is missing"
    }

    fn probe(&self, cx: &Ctx) -> Finding {
        let start = Instant::now();
        let deadline = start + std::time::Duration::from_millis(400);
        let mirrors = scan_mirrors(&cx.mirrors, ENTRY_BUDGET, deadline);
        let worktrees = scan_worktrees(&cx.worktree_roots, 4_000, deadline);

        let mut table = Table::new(&["worktree", "state"]);
        for name in worktrees.names.iter().take(20) {
            table.push(vec![name.clone(), path_state(Path::new(name)).to_string()]);
        }

        let status = if mirrors.repos == 0 {
            Status::Missing
        } else if worktrees.truncated || mirrors.truncated {
            Status::Degraded
        } else {
            Status::Up
        };

        let mut finding = Finding::new(
            status,
            format!(
                "{} bare mirrors in {} owners, {} linked worktrees",
                mirrors.repos,
                mirrors.owners,
                worktrees.names.len()
            ),
        )
        .fact("mirror root", cx.mirrors.display().to_string())
        .fact("mirror root state", path_state(&cx.mirrors))
        .fact("owners", mirrors.owners.to_string())
        .fact("repos", mirrors.repos.to_string())
        .fact("worktrees", worktrees.names.len().to_string())
        .fact("scan", format!("{} µs", start.elapsed().as_micros()));

        if mirrors.truncated || worktrees.truncated {
            finding = finding.fact("truncated", "yes — the count is a floor, not the total");
        }
        finding
            .table(table)
            .note("a count of directories, not an integrity check: neither scan opens a repository")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn scratch(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("gmt-git-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn mirrors_are_counted_per_owner_and_skip_plain_dirs() {
        let root = scratch("mirrors");
        std::fs::create_dir_all(root.join("owner-a/repo-one.git")).unwrap();
        std::fs::create_dir_all(root.join("owner-a/repo-two.git")).unwrap();
        std::fs::create_dir_all(root.join("owner-a/not-a-repo")).unwrap();
        std::fs::create_dir_all(root.join("owner-b/only.git")).unwrap();

        let found = scan_mirrors(&root, 100, Instant::now() + Duration::from_secs(1));
        assert_eq!(found.owners, 2);
        assert_eq!(found.repos, 3);
        assert!(!found.truncated);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_worktree_is_a_dot_git_file_not_a_directory() {
        let root = scratch("worktrees");
        std::fs::create_dir_all(root.join("linked")).unwrap();
        std::fs::write(root.join("linked/.git"), "gitdir: /x/.git/worktrees/linked\n").unwrap();
        std::fs::create_dir_all(root.join("plain/.git")).unwrap();

        let found = scan_worktrees(&[root.clone()], 100, Instant::now() + Duration::from_secs(1));
        assert_eq!(found.names.len(), 1);
        assert!(found.names[0].ends_with("/linked"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_missing_root_is_zero_not_an_error() {
        let found = scan_mirrors(
            Path::new("/nope/nowhere"),
            10,
            Instant::now() + Duration::from_millis(50),
        );
        assert_eq!(found.repos, 0);
        assert!(!found.truncated);
    }
}
