//! `paste-publish` — publish pastes as a sealed series on IPFS and Cloudflare.
//!
//! One pipeline, four stages per paste:
//!
//! 1. read      `GET {source}/raw/{id}` from the private pastebin
//! 2. redact    mask secret-shaped text (`redact::scrub`)
//! 3. encrypt   seal the redacted body with age to the recipient
//! 4. store     `POST {api}/api/ipfs/add` (ciphertext only, verified back),
//!              pin it, then copy ciphertext + manifest to Cloudflare R2
//!
//! The plaintext is never written to disk and never added to IPFS. The series
//! manifest names only ciphertext CIDs. `verify` fetches the ciphertext blocks
//! back from IPFS, decrypts them with the identity, and checks both hashes.
//!
//! Exit codes: 0 done, 1 a check failed, 2 bad usage, 3 blocked on a credential.
//!
//! ```text
//! paste-publish run --id <paste-id> --out build/paste-series --series <name>
//! paste-publish verify --series build/paste-series --identity ~/.config/sops/age/keys.txt
//! ```
//!
//! Run through `scripts/paste-publish.sh` to load the registry tokens.

use clap::{Args, Parser, Subcommand};
use kant_pastebin::paste_publish::{item, manifest, prepare, public_layer_bytes};
use kant_pastebin::series::{check_manifest, decrypt, encrypt, recipient_of, sha256_hex, Manifest};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The Rust IPFS node serves a single raw block per file; a sealed paste must
/// fit in one block, or `/api/ipfs/block/{cid}` would not return the content.
const MAX_SEALED_BYTES: usize = 256 * 1024;

#[derive(Parser)]
#[command(
    name = "paste-publish",
    about = "Publish pastes through redaction, age encryption, IPFS and Cloudflare R2"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Read, redact, seal, store on IPFS and copy to Cloudflare R2
    Run(RunArgs),
    /// Fetch ciphertext blocks from IPFS, decrypt, and check the manifest hashes
    Verify(VerifyArgs),
}

#[derive(Args)]
struct RunArgs {
    /// Private pastebin base URL
    #[arg(long, default_value = "http://127.0.0.1:8090")]
    source: String,
    /// IPFS block API base URL; defaults to --source
    #[arg(long)]
    api: Option<String>,
    /// Paste id to publish. Repeatable.
    #[arg(long = "id")]
    ids: Vec<String>,
    /// File with one paste id per line (blank lines and # comments ignored)
    #[arg(long)]
    ids_file: Option<PathBuf>,
    /// Directory for the series (items/NNNN.age, series.json, series.cid)
    #[arg(long)]
    out: PathBuf,
    /// Series name; defaults to the output directory name
    #[arg(long)]
    series: Option<String>,
    /// age recipient (age1...); defaults to the public key of --identity
    #[arg(long)]
    recipient: Option<String>,
    /// age identity whose public key is the default recipient
    #[arg(long, default_value = "~/.config/sops/age/keys.txt")]
    identity: String,
    /// Cloudflare R2 bucket for the ciphertext and manifest
    #[arg(long, default_value = "kant-paste-series")]
    bucket: String,
    /// R2 key prefix; defaults to pastes/<series>/
    #[arg(long)]
    prefix: Option<String>,
    /// Do not upload to Cloudflare R2 (IPFS only)
    #[arg(long)]
    no_cloudflare: bool,
    /// wrangler program
    #[arg(long, default_value = "wrangler")]
    wrangler: String,
    /// Print the plan and the redaction decisions, write nothing
    #[arg(long)]
    dry_run: bool,
}

#[derive(Args)]
struct VerifyArgs {
    /// Series directory holding series.json
    #[arg(long)]
    series: PathBuf,
    /// IPFS block API base URL
    #[arg(long, default_value = "http://127.0.0.1:8090")]
    api: String,
    /// age identity that can decrypt the series
    #[arg(long, default_value = "~/.config/sops/age/keys.txt")]
    identity: String,
}

fn expand_home(p: &str) -> String {
    if let Some(rest) = p.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            return format!("{home}/{rest}");
        }
    }
    p.to_string()
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.')
        && !id.starts_with('.')
}

fn collect_ids(args: &RunArgs) -> Result<Vec<String>, String> {
    let mut ids: Vec<String> = Vec::new();
    let mut add = |raw: &str| -> Result<(), String> {
        let id = raw.trim();
        if id.is_empty() || id.starts_with('#') {
            return Ok(());
        }
        if !valid_id(id) {
            return Err(format!("not a paste id: {id:?}"));
        }
        if !ids.iter().any(|x| x == id) {
            ids.push(id.to_string());
        }
        Ok(())
    };
    for chunk in &args.ids {
        for id in chunk.split(',') {
            add(id)?;
        }
    }
    if let Some(path) = &args.ids_file {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("reading {}: {e}", path.display()))?;
        for line in text.lines() {
            add(line)?;
        }
    }
    if ids.is_empty() {
        return Err("no paste ids (pass --id ID or --ids-file FILE)".to_string());
    }
    Ok(ids)
}

async fn fetch_paste(source: &str, id: &str) -> Result<Vec<u8>, String> {
    let url = format!("{}/raw/{}", source.trim_end_matches('/'), id);
    let res = reqwest::Client::new()
        .get(&url)
        .timeout(Duration::from_secs(60))
        .send()
        .await
        .map_err(|e| format!("GET {url}: {e}"))?;
    if !res.status().is_success() {
        return Err(format!("GET {url}: HTTP {}", res.status()));
    }
    Ok(res.bytes().await.map_err(|e| format!("GET {url}: {e}"))?.to_vec())
}

fn token() -> Result<String, String> {
    std::env::var("IPFS_WRITE_TOKEN")
        .ok()
        .filter(|t| !t.trim().is_empty())
        .ok_or_else(|| {
            "IPFS_WRITE_TOKEN is unset; run through scripts/paste-publish.sh".to_string()
        })
}

async fn ipfs_add(api: &str, token: &str, bytes: &[u8]) -> Result<String, String> {
    let url = format!("{}/api/ipfs/add", api.trim_end_matches('/'));
    let res = reqwest::Client::new()
        .post(&url)
        .header("x-ipfs-token", token)
        .header("content-type", "application/octet-stream")
        .body(bytes.to_vec())
        .timeout(Duration::from_secs(120))
        .send()
        .await
        .map_err(|e| format!("POST {url}: {e}"))?;
    let status = res.status();
    let body = res.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(format!("POST {url}: HTTP {status}: {}", body.trim()));
    }
    let v: serde_json::Value =
        serde_json::from_str(body.trim()).map_err(|e| format!("add reply: {e}"))?;
    v.get("cid")
        .and_then(|c| c.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| format!("add gave no cid: {}", body.trim()))
}

async fn ipfs_pin(api: &str, token: &str, cid: &str) -> Result<(), String> {
    let url = format!("{}/api/ipfs/pin/{}", api.trim_end_matches('/'), cid);
    let res = reqwest::Client::new()
        .post(&url)
        .header("x-ipfs-token", token)
        .timeout(Duration::from_secs(120))
        .send()
        .await
        .map_err(|e| format!("POST {url}: {e}"))?;
    let status = res.status();
    if !status.is_success() {
        let body = res.text().await.unwrap_or_default();
        return Err(format!("pin {cid}: HTTP {status}: {}", body.trim()));
    }
    Ok(())
}

async fn ipfs_block(api: &str, cid: &str) -> Result<Vec<u8>, String> {
    let url = format!("{}/api/ipfs/block/{}", api.trim_end_matches('/'), cid);
    let res = reqwest::Client::new()
        .get(&url)
        .timeout(Duration::from_secs(120))
        .send()
        .await
        .map_err(|e| format!("GET {url}: {e}"))?;
    if !res.status().is_success() {
        return Err(format!("GET {url}: HTTP {}", res.status()));
    }
    Ok(res.bytes().await.map_err(|e| format!("GET {url}: {e}"))?.to_vec())
}

fn wrangler_put(wrangler: &str, bucket: &str, key: &str, file: &Path, content_type: &str) -> Result<(), String> {
    let target = format!("{bucket}/{key}");
    let out = std::process::Command::new(wrangler)
        .args([
            "r2",
            "object",
            "put",
            &target,
            "--file",
            &file.display().to_string(),
            "--content-type",
            content_type,
            "--remote",
        ])
        .output()
        .map_err(|e| format!("could not run {wrangler}: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let tail: Vec<&str> = stderr.lines().rev().take(4).collect();
        let tail: Vec<&str> = tail.into_iter().rev().collect();
        return Err(format!(
            "wrangler r2 put {target}: exit {:?}: {}",
            out.status.code(),
            tail.join(" | ")
        ));
    }
    Ok(())
}

async fn run(args: RunArgs) -> i32 {
    let ids = match collect_ids(&args) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("paste-publish: {e}");
            return 2;
        }
    };
    let api = args
        .api
        .clone()
        .unwrap_or_else(|| args.source.clone());
    let recipient = match &args.recipient {
        Some(r) => r.clone(),
        None => match recipient_of(&expand_home(&args.identity)) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("paste-publish: no recipient: {e}");
                return 2;
            }
        },
    };
    let name = args.series.clone().unwrap_or_else(|| {
        args.out
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "pastes".to_string())
    });
    let prefix = args
        .prefix
        .clone()
        .unwrap_or_else(|| format!("pastes/{name}/"));

    // Credentials are checked before anything is written, so a missing token
    // does not leave a half-published series.
    let ipfs_token = if args.dry_run {
        String::new()
    } else {
        match token() {
            Ok(t) => t,
            Err(e) => {
                eprintln!("paste-publish: not published: {e}");
                return 3;
            }
        }
    };
    if !args.dry_run && !args.no_cloudflare && std::env::var("CLOUDFLARE_API_TOKEN").map(|v| v.trim().is_empty()).unwrap_or(true) {
        eprintln!("paste-publish: not published: CLOUDFLARE_API_TOKEN is unset (or pass --no-cloudflare)");
        eprintln!("  run through scripts/paste-publish.sh to load the R2 token");
        return 3;
    }

    let items_dir = args.out.join("items");
    if !args.dry_run {
        if let Err(e) = std::fs::create_dir_all(&items_dir) {
            eprintln!("paste-publish: {}: {e}", items_dir.display());
            return 1;
        }
    }

    println!(
        "paste-publish: {name}: {} paste(s), recipient {recipient}{}",
        ids.len(),
        if args.dry_run { " (dry run)" } else { "" }
    );
    let mut items = Vec::new();
    let mut notes = Vec::new();
    for (idx, id) in ids.iter().enumerate() {
        let body = match fetch_paste(&args.source, id).await {
            Ok(b) => b,
            Err(e) => {
                eprintln!("paste-publish: {id}: {e}");
                return 1;
            }
        };
        let prep = prepare(id, &body);
        notes.extend(prep.notes.clone());
        let sealed = match encrypt(&recipient, &prep.plain) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("paste-publish: {id}: sealing failed: {e}");
                return 1;
            }
        };
        if sealed.len() > MAX_SEALED_BYTES {
            eprintln!(
                "paste-publish: {id}: sealed size {} exceeds one IPFS block ({MAX_SEALED_BYTES} bytes); split the paste",
                sealed.len()
            );
            return 1;
        }
        let n = idx as u32 + 1;
        let path = items_dir.join(format!("{n:04}.age"));
        let cipher_cid = if args.dry_run {
            format!("dryrun-cipher-{n}")
        } else {
            let cid = match ipfs_add(&api, &ipfs_token, &sealed).await {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("paste-publish: {id}: storing ciphertext: {e}");
                    return 1;
                }
            };
            match ipfs_block(&api, &cid).await {
                Ok(back) if back == sealed => {}
                Ok(_) => {
                    eprintln!("paste-publish: {id}: stored block {cid} does not read back as the ciphertext");
                    return 1;
                }
                Err(e) => {
                    eprintln!("paste-publish: {id}: reading stored ciphertext back: {e}");
                    return 1;
                }
            }
            if let Err(e) = ipfs_pin(&api, &ipfs_token, &cid).await {
                eprintln!("paste-publish: {id}: pinning ciphertext: {e}");
                return 1;
            }
            if let Err(e) = std::fs::write(&path, &sealed) {
                eprintln!("paste-publish: {}: {e}", path.display());
                return 1;
            }
            cid
        };
        println!(
            "  {id}: {} bytes plain, {} sealed -> {cipher_cid} (redacted: {})",
            prep.plain.len(),
            sealed.len(),
            if prep.redacted { "yes" } else { "no" }
        );
        items.push(item(n, &prep, &sealed, &cipher_cid));
    }

    let created = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
    let mut series_manifest = manifest(&name, &created, &recipient, items, notes);

    if args.dry_run {
        println!("paste-publish: dry run; nothing was stored or uploaded");
        return 0;
    }

    // One root for the public layer, naming only ciphertext CIDs.
    let layer = public_layer_bytes(&name, &series_manifest.items);
    let layer_cid = match ipfs_add(&api, &ipfs_token, &layer).await {
        Ok(c) => c,
        Err(e) => {
            eprintln!("paste-publish: storing public layer: {e}");
            return 1;
        }
    };
    if let Err(e) = ipfs_pin(&api, &ipfs_token, &layer_cid).await {
        eprintln!("paste-publish: pinning public layer: {e}");
        return 1;
    }
    series_manifest.layers[0].root = Some(layer_cid.clone());

    let bad = check_manifest(&series_manifest);
    if !bad.is_empty() {
        for b in &bad {
            eprintln!("paste-publish: manifest: {b}");
        }
        return 1;
    }
    let manifest_path = args.out.join("series.json");
    let body = match serde_json::to_vec_pretty(&series_manifest) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("paste-publish: serialising manifest: {e}");
            return 1;
        }
    };
    if let Err(e) = std::fs::write(&manifest_path, &body) {
        eprintln!("paste-publish: {}: {e}", manifest_path.display());
        return 1;
    }
    let sheet_cid = match ipfs_add(&api, &ipfs_token, &body).await {
        Ok(c) => c,
        Err(e) => {
            eprintln!("paste-publish: storing series sheet: {e}");
            return 1;
        }
    };
    if let Err(e) = ipfs_pin(&api, &ipfs_token, &sheet_cid).await {
        eprintln!("paste-publish: pinning series sheet: {e}");
        return 1;
    }
    let sheet = format!("{sheet_cid}\n/ipfs/{sheet_cid}\n");
    if let Err(e) = std::fs::write(args.out.join("series.cid"), sheet) {
        eprintln!("paste-publish: series.cid: {e}");
        return 1;
    }
    println!("paste-publish: public layer {layer_cid}");
    println!("paste-publish: series sheet /ipfs/{sheet_cid}");

    if !args.no_cloudflare {
        let mut uploaded = 0usize;
        for it in &series_manifest.items {
            let file = items_dir.join(format!("{:04}.age", it.n));
            let key = format!("{prefix}items/{:04}.age", it.n);
            if let Err(e) = wrangler_put(&args.wrangler, &args.bucket, &key, &file, "application/age-encrypted") {
                eprintln!("paste-publish: {e}");
                return 1;
            }
            uploaded += 1;
        }
        for (key, file, kind) in [
            (format!("{prefix}series.json"), manifest_path.clone(), "application/json"),
            (format!("{prefix}series.cid"), args.out.join("series.cid"), "text/plain"),
        ] {
            if let Err(e) = wrangler_put(&args.wrangler, &args.bucket, &key, &file, kind) {
                eprintln!("paste-publish: {e}");
                return 1;
            }
        }
        println!(
            "paste-publish: Cloudflare r2://{}/{}: {uploaded} item(s) + manifest",
            args.bucket, prefix
        );
    }
    println!(
        "{}",
        json!({
            "ok": true,
            "series": name,
            "items": series_manifest.items.len(),
            "layer_cid": layer_cid,
            "sheet_cid": sheet_cid,
            "bucket": if args.no_cloudflare { serde_json::Value::Null } else { json!(args.bucket) },
            "prefix": if args.no_cloudflare { serde_json::Value::Null } else { json!(prefix) },
        })
    );
    0
}

async fn verify(args: VerifyArgs) -> i32 {
    let path = args.series.join("series.json");
    let body = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("paste-publish: {}: {e}", path.display());
            return 2;
        }
    };
    let manifest: Manifest = match serde_json::from_slice(&body) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("paste-publish: {}: {e}", path.display());
            return 1;
        }
    };
    let bad = check_manifest(&manifest);
    if !bad.is_empty() {
        for b in &bad {
            eprintln!("paste-publish: manifest: {b}");
        }
        return 1;
    }
    let identity = expand_home(&args.identity);
    let mut failed = 0usize;
    for it in &manifest.items {
        let cid = it.cipher_cid.clone().unwrap_or_default();
        let sealed = match ipfs_block(&args.api, &cid).await {
            Ok(b) => b,
            Err(e) => {
                eprintln!("  {}: fetch {cid}: {e}", it.tile);
                failed += 1;
                continue;
            }
        };
        if sha256_hex(&sealed) != it.sha256_cipher {
            eprintln!("  {}: ciphertext hash does not match manifest", it.tile);
            failed += 1;
            continue;
        }
        let plain = match decrypt(&identity, &sealed) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("  {}: decrypt: {e}", it.tile);
                failed += 1;
                continue;
            }
        };
        if sha256_hex(&plain) != it.sha256_plain {
            eprintln!("  {}: plaintext hash does not match manifest", it.tile);
            failed += 1;
            continue;
        }
        println!("  {}: ok, {} bytes plain, {cid}", it.tile, plain.len());
    }
    if failed > 0 {
        eprintln!("paste-publish: {failed} of {} item(s) failed", manifest.items.len());
        return 1;
    }
    println!(
        "paste-publish: verified {} item(s) of series {} against IPFS and the age identity",
        manifest.items.len(),
        manifest.series
    );
    0
}

fn main() {
    let cli = Cli::parse();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime for the HTTP calls");
    let code = match cli.cmd {
        Cmd::Run(args) => rt.block_on(run(args)),
        Cmd::Verify(args) => rt.block_on(verify(args)),
    };
    std::process::exit(code);
}
