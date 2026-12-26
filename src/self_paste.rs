//! `kant-pastebin self-paste` — paste this release into a Kant pastebin.
//!
//! The running executable snapshots the source tree, builds a deterministic
//! `.tar.gz`, uploads that archive and the executable itself to a pastebin,
//! and posts a release note that links both pastes with their sha256 sums.
//! Nothing is hidden: every upload is checked for a 2xx response and the
//! server's returned id/cid/sha256 are reported.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use flate2::{Compression, GzBuilder};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use walkdir::WalkDir;

pub struct Options {
    pub base_url: String,
    pub public_url: Option<String>,
    pub repo: Option<String>,
    pub token_file: Option<String>,
    pub no_binary: bool,
    pub report_url: Option<String>,
    pub json: bool,
}

const VERSION: &str = env!("CARGO_PKG_VERSION");

const ROOT_DIRS: &[&str] = &[
    "src", "web", "scripts", "docs", "microsites", "static", ".github",
];

const ROOT_FILES: &[&str] = &[
    "Cargo.toml",
    "Cargo.lock",
    "build.rs",
    "README.md",
    "flake.nix",
    "flake.lock",
    "pipelight.toml",
    "Makefile",
    "Dockerfile",
    "index.html",
    "package.json",
];

const SKIP_EXT: &[&str] = &[
    "wasm", "png", "jpg", "jpeg", "gif", "webp", "ico", "mp4", "webm", "pdf", "zip", "gz", "tgz",
    "xz", "bz2", "tar", "so", "a", "rlib", "dylib", "ttf", "woff", "woff2", "class", "jar", "exe",
    "o", "bin", "rlib", "d", "pyc", "pyo", "pdb",
];

const SKIP_DIRS: &[&str] = &[
    "node_modules", ".git", "target", "dist", "build", "spool", "tmp", "__pycache__",
];

const MAX_FILE_BYTES: u64 = 1024 * 1024;

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn short_sha(sha: &str) -> &str {
    &sha[..sha.len().min(12)]
}

fn git_commit(repo: &Path) -> String {
    for args in [
        vec!["-C", &repo.to_string_lossy(), "rev-parse", "--short", "HEAD"],
        vec!["-C", &repo.to_string_lossy(), "log", "-1", "--format=%h"],
    ] {
        if let Ok(out) = std::process::Command::new("git").args(&args).output() {
            if out.status.success() {
                let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if !s.is_empty() {
                    return s;
                }
            }
        }
    }
    "unknown".to_string()
}

struct SourceTree {
    files: Vec<(String, Vec<u8>)>,
    skipped: Vec<String>,
}

fn collect_source_files(repo: &Path) -> SourceTree {
    let mut paths: Vec<PathBuf> = Vec::new();
    for dir in ROOT_DIRS {
        let root = repo.join(dir);
        if !root.is_dir() {
            continue;
        }
        for entry in WalkDir::new(&root)
            .follow_links(false)
            .into_iter()
            .filter_entry(|e| {
                let name = e.file_name().to_string_lossy();
                !(e.file_type().is_dir() && SKIP_DIRS.contains(&name.as_ref()))
            })
            .flatten()
        {
            if entry.file_type().is_file() {
                paths.push(entry.path().to_path_buf());
            }
        }
    }
    for name in ROOT_FILES {
        let p = repo.join(name);
        if p.is_file() {
            paths.push(p);
        }
    }
    paths.sort();
    paths.dedup();

    let mut files = Vec::new();
    let mut skipped = Vec::new();
    for path in paths {
        let rel = match path.strip_prefix(repo) {
            Ok(r) => r.to_string_lossy().replace('\\', "/"),
            Err(_) => continue,
        };
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if SKIP_EXT.contains(&ext.as_str()) {
            skipped.push(format!("{rel} (binary .{ext})"));
            continue;
        }
        let meta = match fs::metadata(&path) {
            Ok(m) => m,
            Err(_) => continue,
        };
        if meta.len() > MAX_FILE_BYTES {
            skipped.push(format!("{rel} ({} bytes > {MAX_FILE_BYTES})", meta.len()));
            continue;
        }
        match fs::read(&path) {
            Ok(bytes) => files.push((rel, bytes)),
            Err(e) => skipped.push(format!("{rel} (read error: {e})")),
        }
    }
    SourceTree { files, skipped }
}

/// Deterministic gzip tar: sorted paths, mtime 0, uid/gid 0, mode 0644.
fn source_tar_gz(files: &[(String, Vec<u8>)]) -> Result<Vec<u8>, String> {
    let encoder = GzBuilder::new()
        .mtime(0)
        .write(Vec::new(), Compression::default());
    let mut builder = tar::Builder::new(encoder);
    for (rel, data) in files {
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_uid(0);
        header.set_gid(0);
        header.set_mtime(0);
        header.set_cksum();
        builder
            .append_data(&mut header, format!("kant-pastebin/{rel}"), data.as_slice())
            .map_err(|e| format!("tar append {rel}: {e}"))?;
    }
    let encoder = builder
        .into_inner()
        .map_err(|e| format!("tar finish: {e}"))?;
    encoder
        .finish()
        .map_err(|e| format!("gzip finish: {e}"))
}

fn read_token(opts: &Options) -> Result<String, String> {
    if let Some(path) = &opts.token_file {
        let token = fs::read_to_string(path)
            .map_err(|e| format!("read token file {path}: {e}"))?
            .trim()
            .to_string();
        if token.is_empty() {
            return Err(format!("token file {path} is empty"));
        }
        return Ok(token);
    }
    if let Ok(token) = env::var("KANT_AGENT_TOKEN") {
        let token = token.trim().to_string();
        if !token.is_empty() {
            return Ok(token);
        }
    }
    let home = env::var("HOME").map_err(|_| "no HOME and no --token-file".to_string())?;
    for rel in [".config/zos/user-token", ".config/zos/pastebin-token"] {
        let path = PathBuf::from(&home).join(rel);
        if let Ok(raw) = fs::read_to_string(&path) {
            let token = raw.trim().to_string();
            if !token.is_empty() {
                return Ok(token);
            }
        }
    }
    Err("no bearer token: pass --token-file, set KANT_AGENT_TOKEN, or create ~/.config/zos/user-token".to_string())
}

fn multipart_body(
    filename: &str,
    file_bytes: &[u8],
    fields: &[(&str, &str)],
) -> (String, Vec<u8>) {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let boundary = format!("----kant-self-paste-{nanos:x}");
    let mut body = Vec::with_capacity(file_bytes.len() + 1024);
    for (name, value) in fields {
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n").as_bytes(),
        );
        body.extend_from_slice(value.as_bytes());
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(
        format!(
            "Content-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(file_bytes);
    body.extend_from_slice(b"\r\n");
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    (boundary, body)
}

async fn parse_response(resp: reqwest::Response, what: &str) -> Result<Value, String> {
    let status = resp.status();
    let text = resp
        .text()
        .await
        .map_err(|e| format!("{what}: read response: {e}"))?;
    if !status.is_success() {
        let tail: String = text.chars().rev().take(400).collect::<String>().chars().rev().collect();
        return Err(format!("{what}: HTTP {status}: {tail}"));
    }
    serde_json::from_str(&text).map_err(|e| format!("{what}: non-JSON response: {e}: {text}"))
}

async fn upload(
    client: &reqwest::Client,
    base_url: &str,
    token: &str,
    filename: &str,
    bytes: &[u8],
    title: &str,
    description: &str,
) -> Result<Value, String> {
    let (boundary, body) = multipart_body(
        filename,
        bytes,
        &[("title", title), ("description", description)],
    );
    let resp = client
        .post(format!("{base_url}/upload"))
        .header("Authorization", format!("Bearer {token}"))
        .header(
            "Content-Type",
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(body)
        .send()
        .await
        .map_err(|e| format!("upload {filename}: {e}"))?;
    parse_response(resp, &format!("upload {filename}")).await
}

async fn post_paste(
    client: &reqwest::Client,
    base_url: &str,
    token: &str,
    title: &str,
    description: &str,
    keywords: &[&str],
    content: &str,
) -> Result<Value, String> {
    let payload = json!({
        "content": content,
        "title": title,
        "description": description,
        "keywords": keywords,
    });
    let resp = client
        .post(format!("{base_url}/paste"))
        .header("Authorization", format!("Bearer {token}"))
        .json(&payload)
        .send()
        .await
        .map_err(|e| format!("post paste: {e}"))?;
    parse_response(resp, "post release note").await
}

fn upload_summary(uploaded: &Value, public_base: &str) -> Value {
    let id = uploaded["id"].as_str().unwrap_or("");
    let filename = uploaded["filename"].as_str().unwrap_or("");
    json!({
        "id": id,
        "paste_url": format!("{public_base}/paste/{id}"),
        "file_url": format!("{public_base}/file/{filename}"),
        "filename": filename,
        "cid": uploaded["cid"],
        "ipfs_cid": uploaded["ipfs_cid"],
        "sha256": uploaded["witness"],
        "bytes": uploaded["size"],
    })
}

pub async fn run(opts: Options) -> Result<(), String> {
    let repo = match &opts.repo {
        Some(p) => PathBuf::from(p),
        None => env::current_dir().map_err(|e| format!("current dir: {e}"))?,
    };
    if !repo.join("Cargo.toml").is_file() {
        return Err(format!(
            "{} has no Cargo.toml; run from the pastebin repo or pass --repo",
            repo.display()
        ));
    }
    let base_url = opts.base_url.trim_end_matches('/').to_string();
    let public_base = opts
        .public_url
        .clone()
        .unwrap_or_else(|| base_url.clone())
        .trim_end_matches('/')
        .to_string();
    let token = read_token(&opts)?;
    let commit = git_commit(&repo);
    let tree = collect_source_files(&repo);
    if tree.files.is_empty() {
        return Err(format!("no source files found under {}", repo.display()));
    }
    let archive = source_tar_gz(&tree.files)?;
    let archive_sha = sha256_hex(&archive);
    let archive_name = format!("kant-pastebin-{VERSION}-src.tar.gz");
    let source_bytes: usize = tree.files.iter().map(|(_, b)| b.len()).sum();

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(600))
        .build()
        .map_err(|e| format!("http client: {e}"))?;

    let source_upload = upload(
        &client,
        &base_url,
        &token,
        &archive_name,
        &archive,
        &format!("kant-pastebin {VERSION} source archive ({commit})"),
        &format!(
            "Self-paste source archive: {} files, {source_bytes} bytes, sha256 {archive_sha}",
            tree.files.len()
        ),
    )
    .await?;
    let source = upload_summary(&source_upload, &public_base);

    let binary = if opts.no_binary {
        None
    } else {
        let exe = env::current_exe().map_err(|e| format!("current exe: {e}"))?;
        let bin = fs::read(&exe).map_err(|e| format!("read {}: {e}", exe.display()))?;
        let bin_sha = sha256_hex(&bin);
        let bin_name = format!("kant-pastebin-{VERSION}-x86_64-linux.bin");
        let uploaded = upload(
            &client,
            &base_url,
            &token,
            &bin_name,
            &bin,
            &format!("kant-pastebin {VERSION} release binary ({commit})"),
            &format!(
                "Self-paste release binary from {}: {} bytes, sha256 {bin_sha}",
                exe.display(),
                bin.len()
            ),
        )
        .await?;
        Some(upload_summary(&uploaded, &public_base))
    };

    let mut note = String::new();
    note.push_str(&format!("# kant-pastebin {VERSION} release (self-paste)\n\n"));
    note.push_str("This release pasted its own source archive and running executable into the Kant pastebin.\n\n");
    note.push_str(&format!("- version: `{VERSION}`\n"));
    note.push_str(&format!("- commit: `{commit}`\n"));
    note.push_str(&format!("- source files: {}\n", tree.files.len()));
    note.push_str(&format!("- source bytes: {source_bytes}\n"));
    note.push_str(&format!("- source archive sha256: `{archive_sha}`\n"));
    note.push_str(&format!("- source archive paste: {}\n", source["paste_url"].as_str().unwrap_or("")));
    note.push_str(&format!("- source archive download: {}\n", source["file_url"].as_str().unwrap_or("")));
    note.push_str(&format!("- source archive CID: `{}`\n", source_upload["cid"].as_str().unwrap_or("")));
    if let Some(bin) = &binary {
        let bin_sha = bin["sha256"].as_str().unwrap_or("").to_string();
        note.push_str(&format!("- binary sha256: `{bin_sha}`\n"));
        note.push_str(&format!("- binary paste: {}\n", bin["paste_url"].as_str().unwrap_or("")));
        note.push_str(&format!("- binary download: {}\n", bin["file_url"].as_str().unwrap_or("")));
        note.push_str(&format!("- binary CID: `{}`\n", bin["cid"].as_str().unwrap_or("")));
    } else {
        note.push_str("- binary: not uploaded (--no-binary)\n");
    }
    if let Some(report) = &opts.report_url {
        note.push_str(&format!("- report: {report}\n"));
    }
    note.push_str("\n## Verify\n\n");
    note.push_str(&format!(
        "curl -sS '{}' -o {archive_name}\nsha256sum {archive_name}  # {archive_sha}\n",
        source["file_url"].as_str().unwrap_or("")
    ));
    if let Some(bin) = &binary {
        let bin_sha = bin["sha256"].as_str().unwrap_or("");
        let bin_file = format!("kant-pastebin-{VERSION}-x86_64-linux.bin");
        note.push_str(&format!(
            "curl -sS '{}' -o {bin_file}\nsha256sum {bin_file}  # {bin_sha}\n",
            bin["file_url"].as_str().unwrap_or("")
        ));
    }
    note.push_str("\n## Run the self-paste again\n\n");
    let report_flag = opts
        .report_url
        .as_ref()
        .map(|r| format!(" --report-url {r}"))
        .unwrap_or_default();
    note.push_str(&format!(
        "kant-pastebin self-paste --base-url {} --public-url {}{}\n",
        base_url, public_base, report_flag
    ));

    let posted = post_paste(
        &client,
        &base_url,
        &token,
        &format!("kant-pastebin {VERSION} release — self-paste ({commit})"),
        &format!(
            "Self-paste release {VERSION} ({commit}): {} source files, archive sha256 {}, binary {}",
            tree.files.len(),
            short_sha(&archive_sha),
            if binary.is_some() { "uploaded" } else { "skipped" }
        ),
        &["release", "kant-pastebin", "self-paste", "source"],
        &note,
    )
    .await?;
    let note_id = posted["id"].as_str().unwrap_or("");
    let note_summary = json!({
        "id": note_id,
        "paste_url": format!("{public_base}/paste/{note_id}"),
        "raw_url": format!("{public_base}/raw/{note_id}"),
        "cid": posted["cid"],
    });

    let summary = json!({
        "ok": true,
        "version": VERSION,
        "commit": commit,
        "base_url": base_url,
        "public_url": public_base,
        "source_files": tree.files.len(),
        "source_bytes": source_bytes,
        "skipped": tree.skipped,
        "source": source,
        "binary": binary,
        "note": note_summary,
    });
    if opts.json {
        println!("{}", serde_json::to_string_pretty(&summary).map_err(|e| e.to_string())?);
    } else {
        println!("self-paste ok: kant-pastebin {VERSION} ({commit})");
        println!("  source: {} files, {} bytes -> {}", tree.files.len(), source_bytes, source["paste_url"].as_str().unwrap_or(""));
        println!("  source download: {}", source["file_url"].as_str().unwrap_or(""));
        if let Some(bin) = &binary {
            println!("  binary: {} bytes, sha256 {}", bin["bytes"], bin["sha256"].as_str().unwrap_or(""));
            println!("  binary download: {}", bin["file_url"].as_str().unwrap_or(""));
        }
        println!("  release note: {}", note_summary["paste_url"].as_str().unwrap_or(""));
        if !tree.skipped.is_empty() {
            println!("  skipped {} non-source/large file(s)", tree.skipped.len());
        }
    }
    Ok(())
}
