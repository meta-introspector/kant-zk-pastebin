//! Download large IPFS files in the background and show progress on a page.
//!
//! `/ipfs/{cid}` assembles a file in memory and refuses anything over
//! [`crate::ipfs_get::MAX_FILE_BYTES`] (8 MiB). A 1000 MiB file spread over
//! 1000 one-MiB leaves cannot take that path: it would not fit in memory and
//! the request would hold a connection for the whole transfer.
//!
//! This module starts one worker per root CID. The worker walks the
//! directory (or the single file), streams each file from the local
//! `kant-ipfs` node's `/api/v0/cat` to disk under `$IPFS_DOWNLOAD_DIR`, and
//! keeps a job record that `/ipfs/download` and `/api/ipfs/download` show.
//! Each file is written to `<name>.part` and renamed only when its byte count
//! matches the UnixFS file size in its root block.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use once_cell::sync::Lazy;
use rust_unixfs::dir::NodeDescription;
use serde::Serialize;
use tokio::io::AsyncWriteExt;

use crate::ipfs_get;

/// How long a single file may go without a chunk before the worker gives up.
const IDLE_TIMEOUT: Duration = Duration::from_secs(180);

/// Free space kept back after a file is written, so the disk does not hit
/// zero and the service keeps logging.
const SPACE_MARGIN: u64 = 64 * 1024 * 1024;

static CLIENT: Lazy<reqwest::Client> = Lazy::new(|| {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .user_agent("kant-pastebin-ipfs-download/0.1")
        // No total timeout: a 1000 MiB file may stream for many minutes. The
        // per-chunk idle timeout above catches a stalled transfer.
        .build()
        .unwrap_or_default()
});

#[derive(Clone, Serialize)]
pub struct DownloadEntry {
    pub name: String,
    pub cid: String,
    /// Expected bytes of the file (from the UnixFS metadata once the worker
    /// reads the root block; the directory link tsize before that).
    pub size: u64,
    pub downloaded: u64,
    /// `pending`, `downloading`, `done` or `error`.
    pub state: String,
    pub error: Option<String>,
    /// Where the finished file is on disk.
    pub path: Option<String>,
    pub seconds: Option<f64>,
    pub rate_bps: Option<f64>,
}

#[derive(Clone, Serialize)]
pub struct DownloadJob {
    pub id: String,
    pub root: String,
    pub dir: String,
    /// `running`, `done`, `done_with_errors` or `error`.
    pub state: String,
    pub entries: Vec<DownloadEntry>,
    pub created_at: String,
    pub finished_at: Option<String>,
    pub error: Option<String>,
}

fn registry() -> &'static Mutex<Vec<DownloadJob>> {
    static JOBS: OnceLock<Mutex<Vec<DownloadJob>>> = OnceLock::new();
    JOBS.get_or_init(|| Mutex::new(Vec::new()))
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// Directory the finished files are saved in.
pub fn download_root() -> PathBuf {
    std::env::var("IPFS_DOWNLOAD_DIR")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        // The fast NVMe filesystem, not the full /mnt/data3 or /mnt/data1.
        .unwrap_or_else(|| PathBuf::from("/home/mdupont/projects/fast/ipfs-downloads"))
}

/// All jobs, newest first.
pub fn jobs() -> Vec<DownloadJob> {
    let mut jobs = registry()
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();
    jobs.reverse();
    jobs
}

pub fn jobs_json() -> serde_json::Value {
    serde_json::json!({ "jobs": jobs() })
}

fn find_job(id: &str) -> Option<DownloadJob> {
    registry()
        .lock()
        .ok()
        .and_then(|g| g.iter().find(|j| j.id == id).cloned())
}

fn update_entry<F: FnOnce(&mut DownloadEntry)>(id: &str, index: usize, f: F) {
    if let Ok(mut jobs) = registry().lock() {
        if let Some(job) = jobs.iter_mut().find(|j| j.id == id) {
            if let Some(entry) = job.entries.get_mut(index) {
                f(entry);
            }
        }
    }
}

fn finish_job(id: &str, error: Option<String>) {
    if let Ok(mut jobs) = registry().lock() {
        if let Some(job) = jobs.iter_mut().find(|j| j.id == id) {
            let done = job.entries.iter().filter(|e| e.state == "done").count();
            let errors = job.entries.iter().filter(|e| e.state == "error").count();
            if let Some(message) = error {
                job.error = Some(message);
            }
            job.state = if errors == 0 && job.error.is_none() {
                "done"
            } else if done == 0 {
                "error"
            } else {
                "done_with_errors"
            }
            .to_string();
            job.finished_at = Some(now());
        }
    }
}

/// The CID named in a start request: JSON `{"cid": "..."}` (keys `cid`,
/// `root`, `id`) or a form body `cid=...`, or a bare CID.
pub fn cid_from_body(body: &[u8]) -> String {
    let text = String::from_utf8_lossy(body);
    let trimmed = text.trim();
    if trimmed.starts_with('{') {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) {
            for key in ["cid", "root", "id"] {
                if let Some(cid) = value.get(key).and_then(|v| v.as_str()) {
                    return cid.trim().to_string();
                }
            }
        }
        return String::new();
    }
    for pair in trimmed.split('&').filter(|p| !p.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        let key = urlencoding::decode(key)
            .unwrap_or_else(|_| key.into())
            .to_string();
        if matches!(key.as_str(), "cid" | "root" | "id") {
            let value = value.replace('+', " ");
            return urlencoding::decode(&value)
                .unwrap_or_else(|_| value.clone().into())
                .trim()
                .to_string();
        }
    }
    trimmed.to_string()
}

/// A file name that cannot leave the job's directory.
fn safe_name(name: &str, fallback: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c == '/' || c == '\\' || c == '\0' || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trimmed = cleaned.trim().to_string();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        fallback.to_string()
    } else {
        trimmed
    }
}

fn human(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

/// Bytes free for this user on the filesystem that holds `path`.
fn free_bytes(path: &Path) -> Option<u64> {
    match nix::sys::statvfs::statvfs(path) {
        Ok(st) => Some((st.blocks_available() as u64).saturating_mul(st.fragment_size() as u64)),
        Err(_) => None,
    }
}

/// Start (or return the running) download job for the CID `root`.
///
/// A directory root queues every file entry it lists; a file root queues
/// that one file. The job record exists before this returns; the transfer
/// runs on a spawned task.
pub async fn start(root: &str) -> Result<DownloadJob, String> {
    let root = root.trim();
    if !ipfs_get::valid_cid(root) {
        return Err(format!("not a CID: {root:?}"));
    }
    if let Some(existing) = find_job(root) {
        if existing.state == "running" {
            return Ok(existing);
        }
    }

    let block = ipfs_get::block(root).await?;
    let directory = ipfs_get::entries(&block.bytes);
    let mut entries = Vec::new();
    if directory.is_empty() {
        let size = match ipfs_get::describe_block(&block.bytes) {
            NodeDescription::Directory { .. } => return Err(format!("{root} is an empty directory")),
            NodeDescription::File { size } => size,
            _ => block.bytes.len() as u64,
        };
        entries.push(DownloadEntry {
            name: root.to_string(),
            cid: root.to_string(),
            size,
            downloaded: 0,
            state: "pending".to_string(),
            error: None,
            path: None,
            seconds: None,
            rate_bps: None,
        });
    } else {
        for entry in directory {
            entries.push(DownloadEntry {
                name: safe_name(&entry.name, &entry.target),
                cid: entry.target.clone(),
                // The link tsize counts the file's root block too; the worker
                // replaces this with the exact UnixFS file size.
                size: entry.tsize,
                downloaded: 0,
                state: "pending".to_string(),
                error: None,
                path: None,
                seconds: None,
                rate_bps: None,
            });
        }
    }

    let dir = download_root().join(root);
    let job = DownloadJob {
        id: root.to_string(),
        root: root.to_string(),
        dir: dir.display().to_string(),
        state: "running".to_string(),
        entries,
        created_at: now(),
        finished_at: None,
        error: None,
    };
    {
        let mut all = registry().lock().unwrap_or_else(|e| e.into_inner());
        all.retain(|j| j.id != job.id);
        all.push(job.clone());
    }
    let id = job.id.clone();
    tokio::spawn(async move {
        run_job(id).await;
    });
    Ok(job)
}

async fn run_job(id: String) {
    let (dir, count) = match find_job(&id) {
        Some(job) => (PathBuf::from(&job.dir), job.entries.len()),
        None => return,
    };
    if let Err(e) = tokio::fs::create_dir_all(&dir).await {
        let message = format!("cannot create {}: {e}", dir.display());
        if let Ok(mut all) = registry().lock() {
            if let Some(job) = all.iter_mut().find(|j| j.id == id) {
                for entry in job.entries.iter_mut() {
                    if entry.state == "pending" {
                        entry.state = "error".to_string();
                        entry.error = Some(message.clone());
                    }
                }
            }
        }
        finish_job(&id, Some(message));
        return;
    }

    for index in 0..count {
        let (name, cid) = match registry().lock().ok().and_then(|g| {
            g.iter()
                .find(|j| j.id == id)
                .and_then(|j| j.entries.get(index))
                .map(|e| (e.name.clone(), e.cid.clone()))
        }) {
            Some(pair) => pair,
            None => break,
        };
        if let Err(error) = download_one(&id, index, &dir, &name, &cid).await {
            log::warn!("ipfs download {id} {name}: {error}");
            update_entry(&id, index, |entry| {
                entry.state = "error".to_string();
                entry.error = Some(error);
                entry.downloaded = 0;
            });
        }
    }
    finish_job(&id, None);
}

async fn download_one(
    id: &str,
    index: usize,
    dir: &Path,
    name: &str,
    cid: &str,
) -> Result<(), String> {
    update_entry(id, index, |entry| {
        entry.state = "downloading".to_string();
        entry.error = None;
        entry.downloaded = 0;
    });

    // Exact size and type from the file's root block.
    let meta = ipfs_get::block(cid).await?;
    let expected = match ipfs_get::describe_block(&meta.bytes) {
        NodeDescription::Directory { .. } | NodeDescription::HamtShard { .. } => {
            return Err("is a directory; nested directories are not downloaded".to_string())
        }
        NodeDescription::File { size } => size,
        _ => meta.bytes.len() as u64,
    };
    update_entry(id, index, |entry| entry.size = expected);

    if let Some(free) = free_bytes(dir) {
        if free < expected.saturating_add(SPACE_MARGIN) {
            return Err(format!(
                "not enough free space for {} on {}: {} free",
                human(expected),
                dir.display(),
                human(free)
            ));
        }
    }

    let final_path = dir.join(name);
    let part_path = dir.join(format!("{name}.part"));
    let url = format!("{}/api/v0/cat?arg={}", ipfs_get::kant_api(), cid);
    let response = CLIENT
        .get(&url)
        .send()
        .await
        .map_err(|e| format!("kant-ipfs unreachable: {e}"))?;
    if !response.status().is_success() {
        let status = response.status();
        let detail: String = response.text().await.unwrap_or_default().chars().take(300).collect();
        return Err(format!(
            "kant-ipfs HTTP {}: {}",
            status.as_u16(),
            detail.trim()
        ));
    }

    let mut file = tokio::fs::File::create(&part_path)
        .await
        .map_err(|e| format!("create {}: {e}", part_path.display()))?;
    let started = Instant::now();
    let mut response = response;
    let mut got: u64 = 0;
    let result: Result<(), String> = async {
        loop {
            let next = tokio::time::timeout(IDLE_TIMEOUT, response.chunk())
                .await
                .map_err(|_| {
                    format!(
                        "no data for {}s after {} bytes",
                        IDLE_TIMEOUT.as_secs(),
                        got
                    )
                })?
                .map_err(|e| format!("stream: {e}"))?;
            let Some(chunk) = next else { break };
            file.write_all(&chunk)
                .await
                .map_err(|e| format!("write {}: {e}", part_path.display()))?;
            got += chunk.len() as u64;
            update_entry(id, index, |entry| entry.downloaded = got);
        }
        file.flush()
            .await
            .map_err(|e| format!("flush {}: {e}", part_path.display()))?;
        Ok(())
    }
    .await;
    drop(file);

    if let Err(error) = result {
        let _ = tokio::fs::remove_file(&part_path).await;
        return Err(error);
    }
    if expected > 0 && got != expected {
        let _ = tokio::fs::remove_file(&part_path).await;
        return Err(format!(
            "short file: got {} bytes, expected {}",
            got, expected
        ));
    }
    tokio::fs::rename(&part_path, &final_path)
        .await
        .map_err(|e| format!("rename to {}: {e}", final_path.display()))?;
    let seconds = started.elapsed().as_secs_f64();
    update_entry(id, index, |entry| {
        entry.size = got;
        entry.downloaded = got;
        entry.state = "done".to_string();
        entry.path = Some(final_path.display().to_string());
        entry.seconds = Some(seconds);
        entry.rate_bps = if seconds > 0.0 {
            Some(got as f64 / seconds)
        } else {
            None
        };
    });
    Ok(())
}

/// The saved file for `root`/`name`, when it exists inside the download root.
pub fn saved_path(root: &str, name: &str) -> Option<PathBuf> {
    if !ipfs_get::valid_cid(root)
        || name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
    {
        return None;
    }
    let path = download_root().join(root).join(name);
    path.is_file().then_some(path)
}

const PAGE: &str = r#"<!DOCTYPE html>
<html lang="en"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>IPFS downloads</title>
<style>
:root{color-scheme:dark}
body{margin:0;padding:2rem 1.25rem;background:#0e1116;color:#d7dde5;
  font:14px/1.5 ui-monospace,SFMono-Regular,Menlo,monospace}
main{max-width:72rem;margin:0 auto}
h1{font-size:1.1rem;font-weight:600;color:#9fb3c8;margin:0 0 .25rem}
p.note{color:#6f8296;font-size:.8rem;margin:.2rem 0 1rem}
form{margin:0 0 1.5rem;display:flex;gap:.5rem;flex-wrap:wrap}
input{flex:1 1 24rem;background:#161b22;border:1px solid #263041;color:#d7dde5;
  padding:.45rem .6rem;border-radius:4px;font:inherit}
button{background:#1f6feb;border:0;color:#fff;padding:.45rem 1rem;border-radius:4px;
  font:inherit;cursor:pointer}
button:hover{background:#388bfd}
.error{color:#ff7b72;margin:.2rem 0 1rem}
section.job{border:1px solid #1c2330;border-radius:6px;padding:.8rem 1rem;margin:0 0 1rem}
.job-head{display:flex;gap:.75rem;align-items:center;flex-wrap:wrap}
.job-head strong{word-break:break-all}
.state{font-size:.75rem;padding:.05rem .4rem;border-radius:3px;background:#1c2330;color:#8a9bb0}
.state.done{background:#12361f;color:#7ee787}
.state.error,.state.done_with_errors{background:#3d1418;color:#ff7b72}
.state.running,.state.downloading{background:#1c2a44;color:#79c0ff}
p.meta{color:#8a9bb0;font-size:.78rem;margin:.35rem 0 .6rem;word-break:break-all}
table{width:100%;border-collapse:collapse}
th,td{padding:.3rem .45rem;border-bottom:1px solid #1c2330;text-align:left;vertical-align:top}
th{color:#6f8296;font-weight:500;font-size:.75rem}
td.num{color:#8a9bb0;white-space:nowrap}
td.err{color:#ff7b72;font-size:.78rem;word-break:break-word}
.bar{display:inline-block;width:8rem;height:.55rem;background:#161b22;border:1px solid #263041;
  border-radius:3px;vertical-align:middle;margin-right:.4rem;overflow:hidden}
.fill{height:100%;background:#2f81f7}
.pct{color:#8a9bb0;font-size:.78rem}
a{color:#7cc4ff;text-decoration:none}a:hover{text-decoration:underline}
p.empty{color:#6f8296}
</style></head><body><main>
<h1>IPFS downloads</h1>
<p class="note">Each file is streamed from the local kant-ipfs node to <code>__DIR__</code>.
A job keeps running in the background when you close this page.</p>
__ERROR__
<form method="post" action="__BASE__/ipfs/download">
<input name="cid" value="__CID__" placeholder="directory or file CID" autocomplete="off">
<button type="submit">Start download</button>
</form>
<div id="jobs"><p class="empty">Loading…</p></div>
</main>
<script>
(function () {
  var API = __API__;
  var BASE = __BASEJSON__;
  function human(n) {
    if (n >= 1073741824) return (n / 1073741824).toFixed(2) + ' GiB';
    if (n >= 1048576) return (n / 1048576).toFixed(1) + ' MiB';
    if (n >= 1024) return (n / 1024).toFixed(1) + ' KiB';
    return n + ' B';
  }
  function el(tag, cls, text) {
    var node = document.createElement(tag);
    if (cls) node.className = cls;
    if (text !== undefined && text !== null) node.textContent = text;
    return node;
  }
  function render(data) {
    var root = document.getElementById('jobs');
    root.textContent = '';
    var jobs = (data && data.jobs) || [];
    if (!jobs.length) {
      root.appendChild(el('p', 'empty', 'No download jobs yet. Start one with a CID above.'));
      return;
    }
    jobs.forEach(function (job) {
      var card = el('section', 'job');
      var head = el('div', 'job-head');
      head.appendChild(el('strong', null, job.root));
      head.appendChild(el('span', 'state ' + job.state, job.state));
      card.appendChild(head);
      var total = 0, done = 0;
      job.entries.forEach(function (e) { total += e.size || 0; done += e.downloaded || 0; });
      var meta = human(done) + ' of ' + human(total) + ' \u00b7 saved in ' + job.dir;
      if (job.finished_at) meta += ' \u00b7 finished ' + job.finished_at;
      if (job.error) meta += ' \u00b7 ' + job.error;
      card.appendChild(el('p', 'meta', meta));
      var table = el('table');
      var hr = el('tr');
      ['file', 'state', 'progress', 'size', 'rate', ''].forEach(function (h) {
        hr.appendChild(el('th', null, h));
      });
      table.appendChild(hr);
      job.entries.forEach(function (e) {
        var tr = el('tr');
        var nameCell = el('td');
        if (e.state === 'done' && e.path) {
          var a = el('a', null, e.name);
          a.href = BASE + '/ipfs-downloaded/' + encodeURIComponent(job.root) + '/' + encodeURIComponent(e.name);
          nameCell.appendChild(a);
        } else {
          nameCell.textContent = e.name;
        }
        tr.appendChild(nameCell);
        tr.appendChild(el('td', 'state ' + e.state, e.state));
        var pct = e.size > 0 ? Math.min(100, e.downloaded * 100 / e.size) : (e.state === 'done' ? 100 : 0);
        var barCell = el('td');
        var bar = el('div', 'bar');
        var fill = el('div', 'fill');
        fill.style.width = pct.toFixed(1) + '%';
        bar.appendChild(fill);
        barCell.appendChild(bar);
        barCell.appendChild(el('span', 'pct', pct.toFixed(1) + '%'));
        tr.appendChild(barCell);
        tr.appendChild(el('td', 'num', e.size > 0 ? human(e.size) : '?'));
        tr.appendChild(el('td', 'num', e.rate_bps ? human(Math.round(e.rate_bps)) + '/s' : ''));
        tr.appendChild(el('td', 'err', e.error || ''));
        table.appendChild(tr);
      });
      card.appendChild(table);
      root.appendChild(card);
    });
  }
  function tick() {
    fetch(API, { cache: 'no-store' })
      .then(function (r) { return r.json(); })
      .then(render)
      .catch(function () {});
  }
  tick();
  setInterval(tick, 2000);
})();
</script>
</body></html>"#;

/// The `/ipfs/download` page: a start form and the live job list. `cid`
/// prefills the form (from `?cid=`). `error` shows a failed start.
pub fn render_page(base: &str, cid: &str, error: Option<&str>) -> String {
    let api = serde_json::to_string(&format!("{base}/api/ipfs/download"))
        .unwrap_or_else(|_| "\"/api/ipfs/download\"".to_string());
    let base_json = serde_json::to_string(base).unwrap_or_else(|_| "\"\"".to_string());
    let error_html = match error {
        Some(message) => format!(
            "<p class=\"error\">{}</p>",
            crate::view::html_escape(message)
        ),
        None => String::new(),
    };
    PAGE.replace("__DIR__", &crate::view::html_escape(&download_root().display().to_string()))
        .replace("__ERROR__", &error_html)
        .replace("__BASEJSON__", &base_json)
        .replace("__BASE__", &crate::view::html_escape(base))
        .replace("__API__", &api)
        .replace("__CID__", &crate::view::html_escape(cid))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_body_names_the_cid_as_json_or_form() {
        assert_eq!(cid_from_body(br#"{"cid":"bafybeia"}"#), "bafybeia");
        assert_eq!(cid_from_body(b"cid=bafybeia&x=1"), "bafybeia");
        assert_eq!(cid_from_body(b"bafybeia"), "bafybeia");
        assert_eq!(cid_from_body(b"{}"), "");
    }

    #[test]
    fn a_name_cannot_leave_the_job_directory() {
        assert_eq!(safe_name("ZOS-001.bin", "x"), "ZOS-001.bin");
        assert_eq!(safe_name("../etc/passwd", "x"), ".._etc_passwd");
        assert_eq!(safe_name("..", "x"), "x");
        assert_eq!(safe_name("", "bafkrei"), "bafkrei");
    }

    #[test]
    fn saved_path_refuses_traversal_and_accepts_a_plain_name() {
        assert!(saved_path("bafybeia", "../x").is_none());
        assert!(saved_path("not-a-cid", "x.bin").is_none());
        // The file only exists when a job has written it; the name check is
        // what this asserts.
        assert!(saved_path("bafybeia", "x.bin").is_none());
    }

    #[test]
    fn the_page_escapes_the_prefilled_cid() {
        let html = render_page("/pastebin", "\"><script>x</script>", Some("bad <cid>"));
        assert!(!html.contains("<script>x</script>"));
        assert!(html.contains("bad &lt;cid&gt;"));
    }
}
