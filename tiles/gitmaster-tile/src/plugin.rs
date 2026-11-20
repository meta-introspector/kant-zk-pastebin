//! plugin — what every source the gitmaster reads has in common.
//!
//! gitplan.org names five properties a service should carry, and the office
//! keeps one plugin per place the evidence lives: the plan itself, the git
//! mirrors, nora (getnora), pipelight, rgit, plocate, systemd. A plugin answers
//! a `Finding`: a status, one sentence, the facts behind it, and optionally a
//! table. Nothing here is allowed to guess — a source that cannot be read is
//! `Missing` or `Unknown`, never `Up`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{json, Value};

/// The lamp a plugin or a unit gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// Answers, and answers with what it claims.
    Up,
    /// Answers, but something it should carry is absent.
    Degraded,
    /// Known to the host, not answering.
    Down,
    /// Not on this host at all.
    Missing,
    /// Cannot be established from here. The honest answer when a property has
    /// no per-service measurement yet.
    Unknown,
}

impl Status {
    pub fn lamp(self) -> &'static str {
        match self {
            Status::Up => "up",
            Status::Degraded => "warn",
            Status::Down => "down",
            Status::Missing => "gone",
            Status::Unknown => "unknown",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Status::Up => "up",
            Status::Degraded => "degraded",
            Status::Down => "down",
            Status::Missing => "missing",
            Status::Unknown => "unknown",
        }
    }

    pub fn rank(self) -> u8 {
        match self {
            Status::Up => 0,
            Status::Degraded => 1,
            Status::Down => 2,
            Status::Missing => 3,
            Status::Unknown => 4,
        }
    }

    /// A plugin whose evidence is a workspace binary: built is `Up`, source
    /// alone is `Degraded`. Used by the decomposed modules, which are only ever
    /// as built as the workspace around them.
    pub fn if_built(built: bool) -> Status {
        if built {
            Status::Up
        } else {
            Status::Degraded
        }
    }

    pub fn parse(text: &str) -> Status {
        match text.trim().to_ascii_lowercase().as_str() {
            "up" | "pass" => Status::Up,
            "degraded" | "warn" => Status::Degraded,
            "down" | "fail" => Status::Down,
            "missing" => Status::Missing,
            _ => Status::Unknown,
        }
    }
}

/// One line of evidence: what was asked, what came back.
#[derive(Debug, Clone)]
pub struct Fact {
    pub key: String,
    pub value: String,
}

impl Fact {
    pub fn new(key: impl Into<String>, value: impl Into<String>) -> Fact {
        Fact {
            key: key.into(),
            value: value.into(),
        }
    }
}

/// A table a plugin can show, already rendered to strings so the HTML and the
/// JSON are the same numbers.
#[derive(Debug, Clone, Default)]
pub struct Table {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<String>>,
}

impl Table {
    pub fn new(columns: &[&str]) -> Table {
        Table {
            columns: columns.iter().map(|c| c.to_string()).collect(),
            rows: Vec::new(),
        }
    }

    pub fn push(&mut self, row: Vec<String>) {
        self.rows.push(row);
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }
}

/// What a plugin found.
#[derive(Debug, Clone)]
pub struct Finding {
    pub status: Status,
    pub headline: String,
    pub facts: Vec<Fact>,
    pub table: Option<Table>,
    pub note: Option<String>,
}

impl Finding {
    pub fn new(status: Status, headline: impl Into<String>) -> Finding {
        Finding {
            status,
            headline: headline.into(),
            facts: Vec::new(),
            table: None,
            note: None,
        }
    }

    pub fn fact(mut self, key: impl Into<String>, value: impl Into<String>) -> Finding {
        self.facts.push(Fact::new(key, value));
        self
    }

    pub fn table(mut self, table: Table) -> Finding {
        self.table = Some(table);
        self
    }

    pub fn note(mut self, note: impl Into<String>) -> Finding {
        self.note = Some(note.into());
        self
    }

    pub fn json(&self) -> Value {
        json!({
            "status": self.status.label(),
            "headline": self.headline,
            "facts": self.facts.iter()
                .map(|f| json!({"key": f.key, "value": f.value}))
                .collect::<Vec<_>>(),
            "table": self.table.as_ref().map(|t| json!({
                "columns": t.columns,
                "rows": t.rows,
            })),
            "note": self.note,
        })
    }
}

/// The one source every plugin shares: where to look, and how long to wait.
#[derive(Debug, Clone)]
pub struct Ctx {
    pub plan_path: PathBuf,
    pub mirrors: PathBuf,
    pub worktree_roots: Vec<PathBuf>,
    pub task_roots: Vec<PathBuf>,
    pub timeout: Duration,
}

impl Ctx {
    pub fn from_env() -> Ctx {
        let env_path = |key: &str, default: &str| -> PathBuf {
            PathBuf::from(std::env::var(key).unwrap_or_else(|_| default.to_string()))
        };
        let split = |key: &str, default: &str| -> Vec<PathBuf> {
            std::env::var(key)
                .unwrap_or_else(|_| default.to_string())
                .split(':')
                .filter(|p| !p.is_empty())
                .map(PathBuf::from)
                .collect()
        };
        Ctx {
            plan_path: env_path("KANT_GITPLAN_ORG", "/mnt/data3/dotagents/gitplan.org"),
            mirrors: env_path("KANT_GIT_MIRRORS", "/mnt/data1/git/github.com"),
            worktree_roots: split(
                "KANT_WORKTREE_ROOTS",
                "/mnt/data3/kant:/mnt/data1/kant:/mnt/data2/kant:/mnt/data3/projects_real",
            ),
            task_roots: split(
                "KANT_TASKS_DIR",
                "/mnt/data3/dotagents/tasks:/home/mdupont/projects/vaicu/tasks",
            ),
            timeout: Duration::from_millis(250),
        }
    }
}

/// Something the office can read and show.
pub trait Plugin: Send + Sync {
    /// Stable route: `/tile/gitmaster/plugins/<id>`. Not `&'static str`: the
    /// rbit modules are plugins whose id is the crate name read from disk.
    fn id(&self) -> &str;
    fn title(&self) -> &str;
    /// One line for the index: what this plugin is the evidence for.
    fn what(&self) -> &str;
    /// Read the source. Must not write, and must finish inside a few hundred
    /// milliseconds; callers cache the result.
    fn probe(&self, cx: &Ctx) -> Finding;
}

/// Does this path exist, following symlinks? A broken symlink is the nix-GC
/// class gitplan.org warns about, so it is reported separately.
pub fn path_state(path: &Path) -> &'static str {
    match std::fs::symlink_metadata(path) {
        Err(_) => "missing",
        Ok(meta) if meta.file_type().is_symlink() => match std::fs::metadata(path) {
            // A link whose target is in a directory this user cannot traverse
            // looks broken; that is a different fact from "not there".
            Err(_) => "broken link",
            Ok(target) if target.is_dir() => "dir (symlink)",
            Ok(_) => "file (symlink)",
        },
        Ok(meta) if meta.is_dir() => "dir",
        Ok(_) => "file",
    }
}

/// The nearest ancestor that is a repository, or holds a pipelight.toml.
pub fn owning_repo(path: &Path) -> Option<PathBuf> {
    let mut here = if path.is_dir() {
        Some(path)
    } else {
        path.parent()
    };
    while let Some(dir) = here {
        if dir.join(".git").exists() || dir.join("pipelight.toml").exists() {
            return Some(dir.to_path_buf());
        }
        here = dir.parent();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_parses_only_what_it_knows() {
        assert_eq!(Status::parse("pass"), Status::Up);
        assert_eq!(Status::parse("warn"), Status::Degraded);
        assert_eq!(Status::parse("FAIL"), Status::Down);
        // Anything else is unknown, never a quiet pass.
        assert_eq!(Status::parse("maybe"), Status::Unknown);
    }

    #[test]
    fn a_broken_symlink_is_its_own_state() {
        let dir = std::env::temp_dir().join(format!("gmt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let link = dir.join("gone");
        std::os::unix::fs::symlink("/nix/store/does-not-exist", &link).unwrap();
        assert_eq!(path_state(&link), "broken link");
        let linked = dir.join("linked");
        std::os::unix::fs::symlink(&dir, &linked).unwrap();
        assert_eq!(path_state(&linked), "dir (symlink)");
        assert_eq!(path_state(&dir), "dir");
        assert_eq!(path_state(&dir.join("nothing")), "missing");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
