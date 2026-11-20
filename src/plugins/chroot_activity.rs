//! Chroot activity tile — what the sandbox root has actually been doing.
//!
//! The dev chroot lives in a directory the server can read and a tile inside
//! it cannot: a tile is executed in its own root and sees its layer, not the
//! host's. So this tile runs in the server process and reads the tree itself,
//! and says so — every number below is a file mtime taken when the paste was
//! viewed, not a log somebody remembered to write.
//!
//! Reading is bounded on purpose. The walk skips the read-only trees a chroot
//! is built from (a nix store is not activity) and stops after `MAX_ENTRIES`,
//! so a render cannot become a filesystem crawl. The walk goes wide before it
//! goes deep, and newest before oldest, so a stopped walk has still seen every
//! region and today. What was read and what was
//! skipped are both printed: a window that silently covers less than it claims
//! is worse than a narrow one that says so.

use crate::plugin::{Plugin, PluginInput, PluginResult};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Trees that are not activity: the read-only root the chroots are built from,
/// and build outputs that change whenever anything is compiled.
const SKIP: &[&str] = &[
    "nix", "proc", "sys", "dev", "usr", "bin", "sbin", "lib", "lib64", "etc", "opt", "run",
    "srv", "mnt", "result", "target", "node_modules", ".git",
];

/// How deep the walk goes below the root. The changes worth seeing are a few
/// directories down (`kant/spool`, `data/tmp/<job>`, `home/<user>/.state/db`);
/// deeper is filesystem, not history.
const MAX_DEPTH: usize = 4;

/// Entries visited before the walk stops and says it stopped. The dev chroot
/// holds about 60k directories and files within `MAX_DEPTH`, so this budget
/// covers it with room to grow, and still bounds a render at about a second.
const MAX_ENTRIES: usize = 100_000;

/// Newest changes listed one per line.
const NEWEST: usize = 10;

/// The windows the tile reports, widest last.
const WINDOWS: [(&str, u64); 2] = [("1 h", 3_600), ("24 h", 86_400)];

/// Where the walk starts, unless `CHROOT_ACTIVITY_ROOT` says otherwise.
const DEFAULT_ROOT: &str = "/mnt/data3/chroot";

pub struct ChrootActivityPlugin;

impl ChrootActivityPlugin {
    pub fn new() -> Self {
        Self
    }
}

/// One file that changed inside the window: its path relative to the root, its
/// size, and how long ago it was written.
struct Change {
    rel: String,
    bytes: u64,
    age: u64,
}

/// What one walk saw. `truncated` is not a footnote: it is the difference
/// between "nothing else changed" and "I stopped looking".
struct Scan {
    root: PathBuf,
    files: usize,
    entries: usize,
    truncated: bool,
    skipped: Vec<String>,
    changes: Vec<Change>,
    took_ms: u128,
}

/// How the walk names a group of changes: the first two components where the
/// second one means something (`kant/spool`, `data/tmp`, `home/mdupont`), the
/// first otherwise. A one-component answer would say "data" and hide whether
/// it was the paste spool or a job's logs.
fn region_of(rel: &str) -> String {
    let mut parts = rel.split('/');
    let first = parts.next().unwrap_or("");
    match parts.next() {
        Some(second) if !second.is_empty() => format!("{first}/{second}"),
        _ => first.to_string(),
    }
}

/// Walk `root` at most `MAX_ENTRIES` entries deep, collecting changed files.
/// Symlinks are not followed and directories named in `SKIP` are not entered,
/// so the walk stays inside the tree it was pointed at.
fn scan(root: &Path, now: SystemTime) -> Scan {
    let started = std::time::Instant::now();
    let mut scan = Scan {
        root: root.to_path_buf(),
        files: 0,
        entries: 0,
        truncated: false,
        skipped: Vec::new(),
        changes: Vec::new(),
        took_ms: 0,
    };

    if !root.is_dir() {
        scan.took_ms = started.elapsed().as_millis();
        return scan;
    }

    let mut queue: VecDeque<(PathBuf, String, usize)> =
        VecDeque::from(vec![(root.to_path_buf(), String::new(), 0)]);
    let mut visited = 0usize;
    // Breadth first and newest first. Breadth, because the budget should run out
    // on depth rather than on width: every region gets counted before any one
    // region is read to the bottom. Newest first, because when it does run out,
    // the part not read is the cold part — a truncation that dropped today's
    // writes and kept last month's would be a worse lie than no truncation.
    while let Some((dir, rel_dir, depth)) = queue.pop_front() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(_) => continue,
        };
        let mut children: Vec<(SystemTime, PathBuf, String)> = Vec::new();
        for entry in entries.flatten() {
            if visited >= MAX_ENTRIES {
                scan.truncated = true;
                break;
            }
            visited += 1;
            let name = entry.file_name().to_string_lossy().to_string();
            if SKIP.contains(&name.as_str()) {
                if depth == 0 && !scan.skipped.iter().any(|s| s == &name) {
                    scan.skipped.push(name);
                }
                continue;
            }
            let rel = if rel_dir.is_empty() {
                name.clone()
            } else {
                format!("{rel_dir}/{name}")
            };
            // `symlink_metadata` is the point: a link is a link, not the file
            // it points at, and following one would leave the chroot.
            let meta = match std::fs::symlink_metadata(entry.path()) {
                Ok(m) => m,
                Err(_) => continue,
            };
            if meta.is_dir() {
                if depth + 1 <= MAX_DEPTH {
                    let written = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                    children.push((written, entry.path(), rel));
                }
                continue;
            }
            if !meta.is_file() {
                continue;
            }
            scan.files += 1;
            let age = meta
                .modified()
                .ok()
                .and_then(|m| now.duration_since(m).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            if age <= WINDOWS[WINDOWS.len() - 1].1 {
                scan.changes.push(Change {
                    rel,
                    bytes: meta.len(),
                    age,
                });
            }
        }
        children.sort_by(|a, b| b.0.cmp(&a.0));
        for (_, path, rel) in children {
            queue.push_back((path, rel, depth + 1));
        }
        if scan.truncated {
            break;
        }
    }

    scan.entries = visited;
    scan.changes.sort_by_key(|c| c.age);
    scan.took_ms = started.elapsed().as_millis();
    scan
}

fn thousands(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// `3.3 KB` — decimal units, rounded the way a person reads a directory listing,
/// because the question is "how much moved", not "how many bytes exactly".
fn human_size(bytes: u64) -> String {
    match bytes {
        0..=999 => format!("{bytes} B"),
        1_000..=999_999 => format!("{:.1} KB", bytes as f64 / 1_000.0),
        1_000_000..=999_999_999 => format!("{:.1} MB", bytes as f64 / 1_000_000.0),
        _ => format!("{:.1} GB", bytes as f64 / 1_000_000_000.0),
    }
}

fn human_age(secs: u64) -> String {
    match secs {
        0..=59 => format!("{secs}s"),
        60..=3_599 => format!("{}m", secs / 60),
        3_600..=86_399 => format!("{}h", secs / 3_600),
        _ => format!("{}d", secs / 86_400),
    }
}

/// The card. Rendered from the scan above and nothing else — the numbers are
/// the page's, and the page says when it stopped looking.
fn render_scan_html(scan: &Scan) -> String {
    let mut out = String::new();

    if !scan.root.is_dir() {
        return format!(
            r#"<div class="chroot-activity"><p class="ca-note">No chroot at <code>{}</code>. Set <code>CHROOT_ACTIVITY_ROOT</code> to the tree to report.</p></div>"#,
            crate::view::html_escape(&scan.root.display().to_string())
        );
    }

    // Regions: how many files each changed in either window, and how many bytes
    // that was. Busiest region first, so the card reads top-down.
    let mut regions: HashMap<String, (usize, usize, u64)> = HashMap::new();
    for change in &scan.changes {
        let slot = regions.entry(region_of(&change.rel)).or_insert((0, 0, 0));
        if change.age <= WINDOWS[0].1 {
            slot.0 += 1;
        }
        slot.1 += 1;
        slot.2 += change.bytes;
    }
    let mut region_rows: Vec<(String, (usize, usize, u64))> = regions.into_iter().collect();
    region_rows.sort_by(|a, b| b.1 .1.cmp(&a.1 .1).then(a.0.cmp(&b.0)));

    out.push_str(&format!(
        r#"<div class="chroot-activity">
<style>
.chroot-activity {{ font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', sans-serif; background: #16213e; color: #e0e0e0; border-radius: 8px; padding: 14px 16px; margin: 12px 0; }}
.chroot-activity h3 {{ margin: 0 0 4px 0; color: #4cc9f0; font-size: 1.05rem; }}
.chroot-activity .ca-root {{ font-family: monospace; color: #9aa4b2; font-size: 0.82rem; margin-bottom: 10px; }}
.chroot-activity table {{ border-collapse: collapse; width: 100%; font-size: 0.88rem; }}
.chroot-activity th {{ text-align: left; color: #9aa4b2; font-weight: 600; padding: 4px 8px; border-bottom: 1px solid #2a3a5a; }}
.chroot-activity td {{ padding: 4px 8px; border-bottom: 1px solid #1f2b45; vertical-align: top; }}
.chroot-activity td.num {{ text-align: right; font-variant-numeric: tabular-nums; }}
.chroot-activity td.region {{ font-family: monospace; white-space: nowrap; }}
.chroot-activity .ca-newest {{ font-family: monospace; font-size: 0.8rem; color: #c9d4e4; }}
.chroot-activity .ca-newest li {{ margin: 2px 0; list-style: none; }}
.chroot-activity .ca-newest ul {{ padding-left: 0; margin: 8px 0 0 0; }}
.chroot-activity .ca-age {{ color: #4cc9f0; }}
.chroot-activity .ca-size {{ color: #9aa4b2; }}
.chroot-activity .ca-note {{ color: #9aa4b2; font-size: 0.8rem; margin: 10px 0 0 0; }}
.chroot-activity .ca-empty {{ color: #e84b3d; }}
</style>
<h3>🧬 Chroot activity</h3>
<div class="ca-root">{root}</div>
"#,
        root = crate::view::html_escape(&scan.root.display().to_string())
    ));

    out.push_str(&format!(
        "<table><thead><tr><th>region</th><th>{} </th><th>{} </th><th>bytes ({})</th></tr></thead><tbody>",
        WINDOWS[0].0,
        WINDOWS[1].0,
        WINDOWS[1].0
    ));
    if region_rows.is_empty() {
        out.push_str(&format!(
            "<tr><td colspan=\"4\" class=\"ca-empty\">nothing written in the last {}</td></tr>",
            WINDOWS[1].0
        ));
    }
    for (region, (one, day, bytes)) in &region_rows {
        out.push_str(&format!(
            "<tr><td class=\"region\">{}</td><td class=\"num\">{}</td><td class=\"num\">{}</td><td class=\"num\">{}</td></tr>",
            crate::view::html_escape(region),
            one,
            day,
            human_size(*bytes)
        ));
    }
    out.push_str("</tbody></table>");

    out.push_str("<div class=\"ca-newest\"><ul>");
    let mut newest = 0;
    for change in &scan.changes {
        if newest >= NEWEST {
            break;
        }
        newest += 1;
        out.push_str(&format!(
            "<li><span class=\"ca-age\">{}</span> <span class=\"ca-size\">{}</span> {}</li>",
            human_age(change.age),
            human_size(change.bytes),
            crate::view::html_escape(&change.rel)
        ));
    }
    if newest == 0 {
        out.push_str("<li class=\"ca-empty\">no changes to list</li>");
    }
    out.push_str("</ul></div>");

    out.push_str(&format!(
        "<p class=\"ca-note\">{} files, {} entries visited, under {} · {}-entry budget {} · walked wide-first, newest-first in {} ms · skipped {} · read from the filesystem at render time, nothing fetched</p>",
        thousands(scan.files),
        thousands(scan.entries),
        region_rows.len(),
        thousands(MAX_ENTRIES),
        if scan.truncated { "reached" } else { "not reached" },
        scan.took_ms,
        if scan.skipped.is_empty() {
            "nothing".to_string()
        } else {
            scan.skipped.join(", ")
        }
    ));
    out.push_str("</div>");
    out
}

impl Plugin for ChrootActivityPlugin {
    fn name(&self) -> &str {
        "chroot_activity"
    }
    fn version(&self) -> &str {
        "0.1.0"
    }
    fn description(&self) -> &str {
        "Chroot activity — what the sandbox root wrote recently, read at render time"
    }

    /// The tile is a view of the whole tree, so it is a tile: served at
    /// `/tile/plugin/chroot_activity` as well as inside a paste.
    fn is_tile(&self) -> bool {
        true
    }

    fn execute(&self, input: &PluginInput) -> PluginResult {
        let action = input
            .extra
            .get("action")
            .map(|s| s.as_str())
            .unwrap_or("detect");
        let mut result = HashMap::new();

        match action {
            "detect" | "activity" => {
                let root = std::env::var("CHROOT_ACTIVITY_ROOT")
                    .unwrap_or_else(|_| DEFAULT_ROOT.to_string());
                let scan = scan(Path::new(&root), SystemTime::now());
                result.insert("html".into(), render_scan_html(&scan));
                result.insert("root".into(), scan.root.display().to_string());
                result.insert("files".into(), scan.files.to_string());
                result.insert(
                    "changed".into(),
                    scan.changes.len().to_string(),
                );
                result.insert("took_ms".into(), scan.took_ms.to_string());
                if scan.truncated {
                    result.insert("truncated".into(), "true".into());
                }
            }
            other => {
                result.insert("error".into(), format!("unknown action: {other}"));
                result.insert("status".into(), "error".into());
            }
        }

        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn temp_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kant-chroot-activity-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_region_is_two_components_where_the_second_means_something() {
        assert_eq!(region_of("kant/spool/index.jsonl"), "kant/spool");
        assert_eq!(region_of("data/tmp/cmp/a.html"), "data/tmp");
        assert_eq!(region_of("home/mdupont/.hermes/state.db"), "home/mdupont");
        assert_eq!(region_of("top-level-file"), "top-level-file");
    }

    #[test]
    fn the_walk_reports_what_it_changed_and_skips_the_build_tree() {
        let root = temp_root("walk");
        std::fs::create_dir_all(root.join("kant/spool")).unwrap();
        std::fs::create_dir_all(root.join("nix/store/hash")).unwrap();
        std::fs::write(root.join("kant/spool/paste.txt"), "hello").unwrap();
        std::fs::write(root.join("nix/store/hash/thing"), "built").unwrap();

        let scan = scan(&root, SystemTime::now());
        assert_eq!(scan.files, 1, "the skip list is a skip list");
        assert_eq!(scan.changes.len(), 1);
        assert_eq!(scan.changes[0].rel, "kant/spool/paste.txt");
        assert!(scan.skipped.contains(&"nix".to_string()));
        assert!(!scan.truncated);

        let html = render_scan_html(&scan);
        assert!(html.contains("kant/spool"), "{html}");
        assert!(html.contains("ca-note"));
        assert!(html.contains("not reached"));
        assert!(html.contains("entries visited"), "{html}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_file_older_than_the_window_is_counted_but_not_listed() {
        let root = temp_root("window");
        let old = root.join("old.txt");
        std::fs::write(&old, "old").unwrap();
        // Nine days back: outside both windows, so it is not a change.
        let when = SystemTime::now() - Duration::from_secs(9 * 86_400);
        set_mtime(&old, when);

        let scan = scan(&root, SystemTime::now());
        assert_eq!(scan.files, 1);
        assert!(scan.changes.is_empty(), "an old file is state, not activity");

        let html = render_scan_html(&scan);
        assert!(html.contains("nothing written in the last 24 h"), "{html}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_missing_root_says_so_instead_of_showing_an_empty_page() {
        let scan = scan(Path::new("/nonexistent/chroot/for/kant-tests"), SystemTime::now());
        let html = render_scan_html(&scan);
        assert!(html.contains("No chroot at"), "{html}");
        assert!(html.contains("CHROOT_ACTIVITY_ROOT"));
    }

    #[test]
    fn a_filename_cannot_carry_markup_into_the_page() {
        let root = temp_root("escape");
        // No `/` in the name: a slash would be a directory, and the point is a
        // filename the tile has to escape, not one it cannot create.
        std::fs::write(root.join("<img src=x onerror=alert(1)>"), "x").unwrap();
        let scan = scan(&root, SystemTime::now());
        let html = render_scan_html(&scan);
        assert!(!html.contains("<img src=x"), "{html}");
        assert!(html.contains("&lt;img src=x onerror=alert(1)&gt;"), "{html}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn sizes_and_ages_read_the_way_a_listing_reads() {
        assert_eq!(human_size(0), "0 B");
        assert_eq!(human_size(999), "999 B");
        assert_eq!(human_size(1_731), "1.7 KB");
        assert_eq!(human_size(204_810), "204.8 KB");
        assert_eq!(human_size(607_688_32), "60.8 MB");
        assert_eq!(human_age(5), "5s");
        assert_eq!(human_age(600), "10m");
        assert_eq!(human_age(7_200), "2h");
        assert_eq!(thousands(1_731), "1,731");
    }

    /// Age a file without a `touch`: `File::set_modified` is the setter std
    /// grew, and a test that cannot age a file cannot test a window.
    fn set_mtime(path: &Path, when: SystemTime) {
        let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        file.set_modified(when).unwrap();
    }
}
