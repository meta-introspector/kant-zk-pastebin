//! What a pipeline is, and what its last run did.
//!
//! Two sources, neither of them guessed:
//!
//!   - `pipelight.toml` says which pipelines exist and which steps they have.
//!     It is parsed with a scanner rather than a TOML crate: the file is a
//!     config, not an interface, and the only things read are `[[pipelines]]`,
//!     `[[pipelines.steps]]`, `name` and `commands`. A parse this narrow either
//!     finds the name or says nothing, which is what the tile needs.
//!   - `.pipelight/logs/*.json` says what each run did. pipelight appends runs
//!     to those files, so one file can hold several JSON documents; the reader
//!     takes every document it can decode and keeps the newest per pipeline.
//!
//! The distinction the status exists for: pipelight leaves a run marked
//! `running` when the process it belonged to is gone (a killed terminal, a
//! reboot). On this host 95 of 110 recorded documents say `running`, and only
//! one of them can be. So a run whose pid is not alive is `stale`, not
//! `running`, and the tile never counts it as work in progress.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// A step as declared in the config.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Step {
    pub name: String,
    pub commands: Vec<String>,
}

/// A pipeline as declared in the config.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Pipeline {
    pub name: String,
    pub steps: Vec<Step>,
}

impl Pipeline {
    /// Whether this pipeline is a nora publisher, read from the file rather
    /// than from a list kept in code: its name, or any command it runs, says
    /// nora. `git2nora` counts, `publish-dasl-crates` counts (it publishes
    /// `--registry nora`), `deploy` does not.
    pub fn touches_nora(&self) -> bool {
        self.name.contains("nora")
            || self
                .steps
                .iter()
                .any(|step| step.commands.iter().any(|command| command.contains("nora")))
    }
}

/// Pipelines declared in `text`, in file order.
pub fn declared(text: &str) -> Vec<Pipeline> {
    let mut out: Vec<Pipeline> = Vec::new();
    let mut current: Option<Pipeline> = None;
    let mut commands: Option<String> = None;

    for raw in text.lines() {
        let line = raw.trim();

        // A `commands = [` array can span lines and may contain `]` inside a
        // quoted string, so while it is open every line belongs to it.
        if let Some(buffer) = commands.as_mut() {
            buffer.push('\n');
            buffer.push_str(line);
            if closes(buffer) {
                let list = quoted_strings(buffer);
                if let Some(pipeline) = current.as_mut() {
                    if let Some(step) = pipeline.steps.last_mut() {
                        step.commands.extend(list);
                    }
                }
                commands = None;
            }
            continue;
        }

        if line.starts_with("[[pipelines]]") {
            if let Some(done) = current.take() {
                out.push(done);
            }
            current = Some(Pipeline::default());
            continue;
        }
        if line.starts_with("[[pipelines.steps]]") {
            if let Some(pipeline) = current.as_mut() {
                pipeline.steps.push(Step::default());
            }
            continue;
        }
        let Some(pipeline) = current.as_mut() else {
            continue;
        };

        if let Some(rest) = key_value(line, "name") {
            match pipeline.steps.last_mut() {
                // Inside a step the first `name` names the step.
                Some(step) if step.name.is_empty() => step.name = rest,
                _ => pipeline.name = rest,
            }
            continue;
        }
        if let Some(rest) = key_value(line, "commands") {
            if rest.starts_with('[') {
                // A single-line array closes on its own line; a multi-line one
                // is handed to the accumulator.
                if closes(&rest) && rest.trim_end().ends_with(']') {
                    if let Some(step) = pipeline.steps.last_mut() {
                        step.commands.extend(quoted_strings(&rest));
                    }
                } else {
                    commands = Some(rest);
                }
            }
        }
    }
    if let Some(done) = current {
        out.push(done);
    }
    out.retain(|pipeline| !pipeline.name.is_empty());
    out
}

fn key_value(line: &str, key: &str) -> Option<String> {
    let rest = line.strip_prefix(key)?;
    let rest = rest.trim_start();
    let rest = rest.strip_prefix('=')?;
    let value = rest.trim();
    let value = value.trim_end_matches(',').trim();
    let value = value.trim_matches(|c| c == '"' || c == '\'');
    if value.is_empty() {
        None
    } else {
        Some(value.to_string())
    }
}

/// Whether a `commands = [ ... ]` array has reached its closing bracket, with
/// quotes respected so a `]` inside a command string does not end it.
fn closes(buffer: &str) -> bool {
    let mut quoted: Option<char> = None;
    let mut escaped = false;
    let mut depth = 0i32;
    for c in buffer.chars() {
        if let Some(q) = quoted {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == q {
                quoted = None;
            }
            continue;
        }
        match c {
            '"' | '\'' => quoted = Some(c),
            '[' => depth += 1,
            ']' => {
                depth -= 1;
                if depth == 0 {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

/// Every quoted string in a TOML array, unescaped.
fn quoted_strings(buffer: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut quoted: Option<char> = None;
    let mut escaped = false;
    let mut current = String::new();
    for c in buffer.chars() {
        match quoted {
            Some(q) => {
                if escaped {
                    match c {
                        'n' => current.push('\n'),
                        't' => current.push('\t'),
                        other => current.push(other),
                    }
                    escaped = false;
                } else if c == '\\' {
                    escaped = true;
                } else if c == q {
                    out.push(std::mem::take(&mut current));
                    quoted = None;
                } else {
                    current.push(c);
                }
            }
            None => {
                if c == '"' || c == '\'' {
                    quoted = Some(c);
                    current.clear();
                }
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Runs
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct LoggedRun {
    #[serde(default)]
    pub uuid: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub event: serde_json::Value,
    // pipelight writes `null` where it has nothing yet, so these are Options:
    // a required struct here would make every in-progress run unreadable.
    #[serde(default)]
    pub duration: Option<LoggedDuration>,
    #[serde(default)]
    pub steps: Option<Vec<LoggedStep>>,
}

#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct LoggedDuration {
    #[serde(default)]
    pub started_at: Option<String>,
    #[serde(default)]
    pub ended_at: Option<String>,
}

#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct LoggedStep {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub duration: Option<LoggedDuration>,
    #[serde(default)]
    pub commands: Option<Vec<LoggedCommand>>,
}

#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct LoggedCommand {
    #[serde(default)]
    pub process: LoggedProcess,
}

#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct LoggedProcess {
    #[serde(default)]
    pub uuid: Option<String>,
}

/// A step of a run, with what its commands printed.
#[derive(Debug, Clone, Default)]
pub struct StepRun {
    pub name: String,
    /// pipelight's own word: running, succeeded, failed, or nothing yet.
    pub raw: Option<String>,
    pub state: &'static str,
    pub output: String,
}

/// The last run of one pipeline.
#[derive(Debug, Clone, Default)]
pub struct Run {
    pub uuid: String,
    pub name: String,
    pub raw: String,
    /// running | succeeded | failed | stale | unknown
    pub state: &'static str,
    pub started: String,
    pub ended: Option<String>,
    pub pid: Option<u32>,
    pub steps: Vec<StepRun>,
}

impl Run {
    pub fn finished(&self) -> bool {
        matches!(self.state, "succeeded" | "failed" | "stale" | "unknown")
    }

    pub fn label(&self) -> &'static str {
        self.state
    }

    pub fn progress(&self) -> String {
        let done = self
            .steps
            .iter()
            .filter(|step| matches!(step.state, "succeeded" | "failed"))
            .count();
        format!("{}/{}", done, self.steps.len())
    }
}

/// pipelight's state directory under a repository root.
pub fn state_dir(root: &Path) -> PathBuf {
    root.join(".pipelight")
}

/// Is the process that started this run still there?
///
/// `/proc/<pid>` is enough: pid reuse would have to land on this exact second,
/// and the alternative — believing a `running` left behind by a killed shell —
/// is the failure this check exists for.
pub fn alive(pid: u32) -> bool {
    Path::new("/proc").join(pid.to_string()).exists()
}

/// Every JSON document in `text`, stopping at the first one that cannot be
/// decoded (pipelight may be mid-append when this reads).
fn documents(text: &str) -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    let mut stream = serde_json::Deserializer::from_str(text).into_iter::<serde_json::Value>();
    while let Some(Ok(value)) = stream.next() {
        out.push(value);
    }
    out
}

/// The newest run per pipeline name in `dir`, hydrated with output tails.
///
/// A directory that does not exist is an empty history, not an error: a
/// repository where pipelight has never run has no runs, and that is measured
/// rather than assumed.
pub fn load_runs(root: &Path) -> Vec<Run> {
    let dir = state_dir(root).join("logs");
    let mut newest: BTreeMap<String, Run> = BTreeMap::new();

    let Ok(entries) = std::fs::read_dir(&dir) else {
        if std::env::var("PIPELINE_DEBUG").is_ok() {
            eprintln!("debug: no dir {}", dir.display());
        }
        return Vec::new();
    };
    // Oldest first, so a later document in a later file wins the tie below.
    let mut paths: Vec<(std::time::SystemTime, std::path::PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let modified = entry.metadata().ok()?.modified().ok()?;
            Some((modified, entry.path()))
        })
        .collect();
    paths.sort();

    for (_, path) in paths {
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let docs = documents(&text);
        if std::env::var("PIPELINE_DEBUG").is_ok() {
            eprintln!("debug: {} docs in {}", docs.len(), path.display());
        }
        for value in docs {
            let logged = match serde_json::from_value::<LoggedRun>(value) {
                Ok(logged) => logged,
                Err(error) => {
                    if std::env::var("PIPELINE_DEBUG").is_ok() {
                        eprintln!("debug: doc refused: {error}");
                    }
                    continue;
                }
            };
            if logged.name.is_empty() {
                continue;
            }
            let run = hydrate(root, logged);
            // Within one run pipelight appends a document per state change and
            // they share a start time, so the *last* one is the current one:
            // replace on equal, not only on newer.
            match newest.get(&run.name) {
                Some(seen) if seen.started > run.started => {}
                _ => {
                    newest.insert(run.name.clone(), run);
                }
            }
        }
    }
    newest.into_values().collect()
}

/// The newest run of one pipeline.
pub fn load_run(root: &Path, name: &str) -> Option<Run> {
    load_runs(root).into_iter().find(|run| run.name == name)
}

fn hydrate(root: &Path, logged: LoggedRun) -> Run {
    let pid = logged
        .event
        .get("pid")
        .and_then(|pid| pid.as_u64())
        .map(|pid| pid as u32);
    let raw = logged.status.clone();
    let state = match raw.as_str() {
        "running" | "started" => match pid {
            Some(pid) if alive(pid) => "running",
            // The run says it is going; the process says otherwise.
            Some(_) => "stale",
            None => "stale",
        },
        "success" | "succeeded" | "finished" | "ok" => "succeeded",
        "failed" | "error" => "failed",
        _ => "unknown",
    };

    let steps = logged
        .steps
        .unwrap_or_default()
        .iter()
        .map(|step| {
            let state = match step.status.as_deref() {
                Some("running") if state == "running" => "running",
                Some("running") => "stale",
                Some("succeeded") | Some("success") => "succeeded",
                Some("failed") | Some("error") => "failed",
                Some("aborted") => "failed",
                _ => "pending",
            };
            let output = step
                .commands
                .clone()
                .unwrap_or_default()
                .iter()
                .filter_map(|command| command.process.uuid.as_deref())
                .filter_map(|uuid| output_of(root, uuid))
                .collect::<Vec<_>>()
                .join("\n");
            StepRun {
                name: step.name.clone(),
                raw: step.status.clone(),
                state,
                output,
            }
        })
        .collect();

    Run {
        uuid: logged.uuid,
        name: logged.name,
        raw,
        state,
        started: logged
            .duration
            .as_ref()
            .and_then(|duration| duration.started_at.clone())
            .unwrap_or_default(),
        ended: logged.duration.and_then(|duration| duration.ended_at),
        pid,
        steps,
    }
}

/// What one command printed: pipelight writes `proc/<uuid>/1` and `/2` for a
/// command's two streams. Read tail-first, because a build log is megabytes and
/// the interesting bytes are the last ones.
pub fn output_of(root: &Path, uuid: &str) -> Option<String> {
    const TAIL: u64 = 6000;
    let dir = state_dir(root).join("proc").join(uuid);
    let mut out = String::new();
    for stream in ["1", "2"] {
        let path = dir.join(stream);
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        let Ok(file) = std::fs::File::open(&path) else {
            continue;
        };
        use std::io::{Read, Seek, SeekFrom};
        let mut file = file;
        let len = meta.len();
        if len > TAIL && file.seek(SeekFrom::Start(len - TAIL)).is_err() {
            continue;
        }
        let mut buffer = Vec::new();
        if file.read_to_end(&mut buffer).is_ok() {
            let text = String::from_utf8_lossy(&buffer);
            // A file cut mid-line starts mid-line; drop the partial first line.
            let text = match len > TAIL {
                true => text.split_once('\n').map(|(_, rest)| rest).unwrap_or(&text),
                false => &text,
            };
            if !text.is_empty() {
                out.push_str(text.trim_end());
                out.push('\n');
            }
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out.trim_end().to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONFIG: &str = r#"
[[pipelines]]
name = "publish-nora-tiles"
triggers = [{ actions = ["manual"] }]

[[pipelines.steps]]
name = "build-nora-tile"
commands = [
  "echo '=== building ==='",
  "cd tiles/nora-tile && cargo build --release",
]

[[pipelines.steps]]
name = "publish"
commands = [
  "cargo publish --registry nora --allow-dirty",
]

[[pipelines]]
name = "deploy"
[[pipelines.steps]]
name = "build-pastebin"
commands = ["nix build .#kant-pastebin"]
"#;

    #[test]
    fn steps_and_commands_are_read_from_the_config() {
        let pipelines = declared(CONFIG);
        assert_eq!(pipelines.len(), 2);
        let publish = &pipelines[0];
        assert_eq!(publish.name, "publish-nora-tiles");
        assert_eq!(publish.steps.len(), 2);
        assert_eq!(publish.steps[0].name, "build-nora-tile");
        assert_eq!(publish.steps[0].commands.len(), 2);
        assert!(publish.steps[0].commands[1].contains("cargo build"));
        assert_eq!(publish.steps[1].name, "publish");
    }

    #[test]
    fn a_bracket_inside_a_command_does_not_end_the_array() {
        let config = "[[pipelines]]\nname = \"x\"\n[[pipelines.steps]]\nname = \"s\"\ncommands = [\n  \"echo '[not the end]'\",\n  \"echo done\",\n]\n";
        let pipelines = declared(config);
        assert_eq!(pipelines[0].steps[0].commands.len(), 2);
        assert!(pipelines[0].steps[0].commands[0].contains("[not the end]"));
    }

    #[test]
    fn nora_is_read_from_the_commands_not_a_hardcoded_list() {
        let pipelines = declared(CONFIG);
        assert!(pipelines[0].touches_nora());
        assert!(!pipelines[1].touches_nora());
        let by_name = declared("[[pipelines]]\nname = \"git2nora\"\n[[pipelines.steps]]\nname = \"s\"\ncommands = [\"ls\"]\n");
        assert!(by_name[0].touches_nora());
    }

    #[test]
    fn several_runs_in_one_file_are_all_read() {
        let text = "{\"name\":\"a\",\"status\":\"failed\"}\n{\"name\":\"a\",\"status\":\"succeeded\"}\n";
        assert_eq!(documents(text).len(), 2);
        // A partial last document (pipelight mid-append) keeps the earlier one.
        let half = "{\"name\":\"a\",\"status\":\"failed\"}\n{\"name\":";
        assert_eq!(documents(half).len(), 1);
    }

    #[test]
    fn a_running_run_whose_pid_is_gone_is_stale_not_running() {
        let run: LoggedRun = serde_json::from_str(
            r#"{"name":"a","status":"running","event":{"pid":999999999},"duration":{"started_at":"2026-11-19 09:10:29.9 -05:00"},"steps":[{"name":"s","status":"running"}]}"#,
        )
        .expect("parse");
        let hydrated = hydrate(Path::new("/nonexistent"), run);
        assert_eq!(hydrated.state, "stale");
        assert_eq!(hydrated.steps[0].state, "stale");
        assert!(hydrated.finished());
    }

    #[test]
    fn a_live_pid_stays_running() {
        let run: LoggedRun = serde_json::from_str(&format!(
            r#"{{"name":"a","status":"running","event":{{"pid":{}}},"steps":[]}}"#,
            std::process::id()
        ))
        .expect("parse");
        let hydrated = hydrate(Path::new("/nonexistent"), run);
        assert_eq!(hydrated.state, "running");
        assert!(!hydrated.finished());
    }

    #[test]
    fn no_state_directory_is_an_empty_history() {
        assert!(load_runs(Path::new("/nonexistent-root")).is_empty());
    }
}
