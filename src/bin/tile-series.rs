//! `tile-series` — publish the tiles as an encrypted, numbered series that a
//! stranger can download from IPFS in any order and reassemble into data
//! layers.
//!
//! The four commands answer the four steps:
//!
//! ```text
//! tile-series pack     --tiles http://127.0.0.1:8090/api/tiles --out build/tile-series/tiles
//! tile-series publish  --series build/tile-series/tiles [--bucket kant-tile-series]
//! tile-series assemble --series build/tile-series/tiles --out build/assembled
//! tile-series verify   --series build/tile-series/tiles
//! ```
//!
//! `pack` seals each tile to an age recipient and asks the local kubo node to
//! store the ciphertext and each layer root, pinning them, so the series is
//! fetchable by CID the moment it is written. `publish` copies the ciphertext
//! and the manifest to Cloudflare R2 — the ciphertext, never the plaintext, so
//! the bucket is a durable sealed copy and not a second public front. `assemble`
//! is what a collector runs: it fetches the sealed items by CID from IPFS
//! (store, then node, then gateway), decrypts, checks every plaintext hash
//! against the manifest, and writes the layers out in series order.
//!
//! Why two addresses per item: the plaintext CID is what `/ipfs/{cid}` already
//! answers, so a reader with no key loses nothing; the ciphertext CID is what
//! R2 holds, and its hash is checkable by anyone even though its content is
//! not readable by them.
//!
//! Exit codes: 0 done, 1 a check failed, 2 bad usage, 3 blocked on a
//! credential (publish with no Cloudflare token).

use clap::{Parser, Subcommand};
use kant_pastebin::ipfs_get;
use kant_pastebin::series::{
    check_manifest, decrypt, encrypt, in_series_order, layer_bytes, recipient_of, sha256_hex,
    Item, Layer, Manifest,
};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Parser)]
#[command(
    name = "tile-series",
    about = "Publish tiles as an encrypted numbered series on IPFS + Cloudflare R2"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Seal every tile into the series and store it in IPFS
    Pack {
        /// `/api/tiles` URL or a saved tiles JSON
        #[arg(long, default_value = "http://127.0.0.1:8090/api/tiles")]
        tiles: String,
        /// Directory the series is written to
        #[arg(long)]
        out: PathBuf,
        /// Series name; defaults to the output directory's name
        #[arg(long)]
        series: Option<String>,
        /// age recipient; defaults to the public key of --identity
        #[arg(long)]
        recipient: Option<String>,
        /// Identity file whose public key is the default recipient
        #[arg(long, default_value = "~/.config/sops/age/keys.txt")]
        identity: String,
        /// Stop after this many items (0 = all)
        #[arg(long, default_value_t = 0)]
        limit: usize,
        /// Only these tile names, comma separated — a series of one version
        /// rather than of every tile the host mounts
        #[arg(long)]
        only: Option<String>,
        /// A file to seal as a member of the series, as `PATH` or
        /// `PATH:NAME`. Its bytes are addressed and sealed like any tile, and
        /// `assemble` writes it out under NAME. Repeatable.
        #[arg(long = "bundle", value_name = "PATH[:NAME]")]
        bundles: Vec<String>,
        /// kubo RPC endpoint
        #[arg(long, default_value = "http://127.0.0.1:5001")]
        node: String,
        /// Store the blocks but do not pin them
        #[arg(long)]
        no_pin: bool,
    },
    /// Upload the sealed items and manifest to Cloudflare R2
    Publish {
        #[arg(long)]
        series: PathBuf,
        #[arg(long, default_value = "kant-tile-series")]
        bucket: String,
        /// Key prefix; defaults to tiles/<series name>/
        #[arg(long)]
        prefix: Option<String>,
        /// Print the wrangler commands without running them
        #[arg(long)]
        dry_run: bool,
    },
    /// Download the series from IPFS, decrypt it, and write the data layers
    Assemble {
        #[arg(long)]
        series: PathBuf,
        #[arg(long)]
        out: PathBuf,
        #[arg(long, default_value = "~/.config/sops/age/keys.txt")]
        identity: String,
    },
    /// Publish the manifest itself as a block, so the series has a CID
    Index {
        #[arg(long)]
        series: PathBuf,
        #[arg(long, default_value = "http://127.0.0.1:5001")]
        node: String,
    },
    /// Re-check a series: manifest invariants, and every item against its CIDs
    Verify {
        #[arg(long)]
        series: PathBuf,
    },
}

fn main() {
    let cli = Cli::parse();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime for the fetch");
    let code = match cli.cmd {
        Cmd::Pack {
            tiles,
            out,
            series,
            recipient,
            identity,
            limit,
            only,
            bundles,
            node,
            no_pin,
        } => rt.block_on(pack(
            tiles, out, series, recipient, identity, limit, only, bundles, node, no_pin,
        )),
        Cmd::Publish {
            series,
            bucket,
            prefix,
            dry_run,
        } => publish(series, bucket, prefix, dry_run),
        Cmd::Assemble {
            series,
            out,
            identity,
        } => rt.block_on(assemble(series, out, identity)),
        Cmd::Index { series, node } => rt.block_on(index(series, node)),
        Cmd::Verify { series } => rt.block_on(verify(series)),
    };
    std::process::exit(code);
}

fn expand_home(p: &str) -> String {
    if let Some(rest) = p.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            return format!("{}/{}", home.to_string_lossy(), rest);
        }
    }
    p.to_string()
}

/// One tile record as `/api/tiles` reports it, kept whole: the series carries
/// the record itself, because the CID the service computes for a tile is a
/// claim about bytes it does not necessarily keep — measured 2026-11-26: the
/// tile's own CID was in no store, so fetching it hung on kubo's network
/// lookup. What a series member should be is the record, and that is here.
#[derive(Clone)]
struct Mount {
    name: String,
    endpoint: String,
    /// The tile's advertised CID, recorded as a claim for readers to check.
    advertised_cid: String,
    /// Canonical JSON of the whole record: what is sealed and published.
    record: Vec<u8>,
}

impl Mount {
    fn from_value(v: &serde_json::Value) -> Option<Self> {
        let name = v.get("name")?.as_str()?.to_string();
        let endpoint = v
            .get("endpoint")
            .and_then(|e| e.as_str())
            .unwrap_or_default()
            .to_string();
        let advertised_cid = v
            .get("cid")
            .and_then(|c| c.as_str())
            .unwrap_or_default()
            .to_string();
        // serde_json's default map is ordered, so the same record gives the
        // same bytes (and so the same CID) on every run.
        let record = serde_json::to_vec(v).ok()?;
        Some(Mount {
            name,
            endpoint,
            advertised_cid,
            record,
        })
    }
}

/// Ask kubo to store a block and return its CID. `format` is `raw` for item
/// bytes and `dag-cbor` for a layer root — the codec is part of the address,
/// so a root cannot be mistaken for a blob of JSON that happens to match.
async fn kubo_put(node: &str, bytes: &[u8], format: &str) -> Result<String, String> {
    let part = reqwest::multipart::Part::bytes(bytes.to_vec()).file_name("block");
    let form = reqwest::multipart::Form::new().part("data", part);
    let res = reqwest::Client::new()
        .post(format!("{node}/api/v0/block/put?format={format}"))
        .multipart(form)
        .timeout(std::time::Duration::from_secs(60))
        .send()
        .await
        .map_err(|e| format!("kubo block/put: {e}"))?;
    let status = res.status();
    let body = res.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(format!("kubo block/put {status}: {}", body.trim()));
    }
    let v: serde_json::Value =
        serde_json::from_str(&body).map_err(|e| format!("kubo block/put reply: {e}"))?;
    // kubo 0.43 answers `{"Key":…,"Size":…}`; older releases said `Hash`.
    // Both are the CID, and accepting only one turns a working node into an
    // error message about a missing field.
    v.get("Key")
        .or_else(|| v.get("Hash"))
        .and_then(|h| h.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| format!("kubo block/put gave no Key: {}", body.trim()))
}

/// Store a file of any size and return its CID.
///
/// `block/put` refuses anything over 2 MiB — "big blocks can't be exchanged
/// with other peers" — and `--allow-big-block` would store a block no peer can
/// transfer, which is an address nobody else can fetch. `add` chunks the file
/// into UnixFS leaves instead, so a 78 MB chroot becomes a normal file CID that
/// a gateway and a stranger's node both understand.
async fn kubo_add_file(node: &str, bytes: &[u8]) -> Result<String, String> {
    let part = reqwest::multipart::Part::bytes(bytes.to_vec()).file_name("file");
    let form = reqwest::multipart::Form::new().part("file", part);
    let res = reqwest::Client::new()
        .post(format!(
            "{node}/api/v0/add?cid-version=1&raw-leaves=true&pin=false&quieter=true"
        ))
        .multipart(form)
        .timeout(std::time::Duration::from_secs(600))
        .send()
        .await
        .map_err(|e| format!("kubo add: {e}"))?;
    let status = res.status();
    let body = res.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(format!("kubo add {status}: {}", body.trim()));
    }
    let v: serde_json::Value =
        serde_json::from_str(body.trim()).map_err(|e| format!("kubo add reply: {e}"))?;
    v.get("Hash")
        .and_then(|h| h.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| format!("kubo add gave no Hash: {}", body.trim()))
}

/// The bytes behind a CID, read the way a verifier or collector reads them.
///
/// `ipfs_get::file_bytes` is the *service* path: it caps a response at 8 MiB so
/// a stranger's CID cannot make a paste render an unbounded body. A series
/// member can be a whole chroot, so when that cap (or a block cap on the leaves)
/// refuses, this falls back to the local node's `cat` with an explicit budget.
async fn series_bytes(cid: &str) -> Result<Vec<u8>, String> {
    match ipfs_get::file_bytes(cid).await {
        Ok((bytes, _)) => Ok(bytes),
        Err(service) => match kubo_cat(cid).await {
            Ok(bytes) => Ok(bytes),
            Err(node) => Err(format!("{service}; local node: {node}")),
        },
    }
}

/// A series member is sealed and hashed by this tool, so its size is known
/// before it is read. The budget is a guard against a wrong CID, not a policy.
const SERIES_FILE_BUDGET: u64 = 512 * 1024 * 1024;

async fn kubo_cat(cid: &str) -> Result<Vec<u8>, String> {
    let url = format!("{}/api/v0/cat?arg={cid}", ipfs_get::node_api());
    let res = reqwest::Client::new()
        .post(url)
        .timeout(std::time::Duration::from_secs(600))
        .send()
        .await
        .map_err(|e| format!("cat: {e}"))?;
    if !res.status().is_success() {
        let status = res.status();
        let body = res.text().await.unwrap_or_default();
        return Err(format!("cat {status}: {}", body.trim()));
    }
    if let Some(len) = res.content_length() {
        if len > SERIES_FILE_BUDGET {
            return Err(format!("{len} bytes exceeds the series file budget"));
        }
    }
    let bytes = res.bytes().await.map_err(|e| format!("cat body: {e}"))?;
    if bytes.len() as u64 > SERIES_FILE_BUDGET {
        return Err(format!(
            "{} bytes exceeds the series file budget",
            bytes.len()
        ));
    }
    Ok(bytes.to_vec())
}

async fn kubo_pin(node: &str, cid: &str) -> Result<(), String> {
    let res = reqwest::Client::new()
        .post(format!("{node}/api/v0/pin/add?arg={cid}"))
        .timeout(std::time::Duration::from_secs(60))
        .send()
        .await
        .map_err(|e| format!("kubo pin/add: {e}"))?;
    if !res.status().is_success() {
        let body = res.text().await.unwrap_or_default();
        return Err(format!("kubo pin/add: {}", body.trim()));
    }
    Ok(())
}

async fn read_tiles(source: &str) -> Result<Vec<Mount>, String> {
    let body = if source.starts_with("http://") || source.starts_with("https://") {
        let res = reqwest::get(source)
            .await
            .map_err(|e| format!("GET {source}: {e}"))?;
        if !res.status().is_success() {
            return Err(format!("GET {source}: HTTP {}", res.status()));
        }
        res.text().await.map_err(|e| format!("reading {source}: {e}"))?
    } else {
        std::fs::read_to_string(source).map_err(|e| format!("reading {source}: {e}"))?
    };
    let doc: serde_json::Value =
        serde_json::from_str(&body).map_err(|e| format!("parsing {source}: {e}"))?;
    let mounts = doc
        .get("mounts")
        .and_then(|m| m.as_array())
        .ok_or_else(|| format!("{source}: no mounts array"))?;
    Ok(mounts.iter().filter_map(Mount::from_value).collect())
}

async fn pack(
    tiles: String,
    out: PathBuf,
    series: Option<String>,
    recipient: Option<String>,
    identity: String,
    limit: usize,
    only: Option<String>,
    bundles: Vec<String>,
    node: String,
    no_pin: bool,
) -> i32 {
    let name = series.unwrap_or_else(|| {
        out.file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "tiles".to_string())
    });
    let recipient = match recipient {
        Some(r) => r,
        None => match recipient_of(&expand_home(&identity)) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("tile-series: no recipient: {e}");
                eprintln!("  pass --recipient age1… or an --identity that age can read");
                return 2;
            }
        },
    };
    let doc = match read_tiles(&tiles).await {
        Ok(d) => d,
        Err(e) => {
            eprintln!("tile-series: {e}");
            return 1;
        }
    };

    // One entry per tile name: /api/tiles reports duplicate mounts, and a
    // series that lists the same tile twice is not a series.
    let wanted: Option<std::collections::BTreeSet<String>> = only.as_ref().map(|list| {
        list.split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect()
    });
    let mut seen = std::collections::BTreeSet::new();
    let mut mounts: Vec<Mount> = Vec::new();
    for m in doc {
        if let Some(want) = &wanted {
            if !want.contains(&m.name) {
                continue;
            }
        }
        if !seen.insert(m.name.clone()) {
            continue;
        }
        mounts.push(m);
        if limit > 0 && mounts.len() >= limit {
            break;
        }
    }
    println!(
        "tile-series: packing {} tiles into {:?} as {name}",
        mounts.len(),
        out
    );

    let items_dir = out.join("items");
    if let Err(e) = std::fs::create_dir_all(&items_dir) {
        eprintln!("tile-series: {e}");
        return 1;
    }
    let mut items: Vec<Item> = Vec::new();
    let mut notes: Vec<String> = Vec::new();
    for m in &mounts {
        let plain = m.record.clone();
        // The record's own address, computed here rather than taken from the
        // record: `advertised_cid` is a claim until these bytes hash to it.
        let plain_cid = kant_pastebin::ipfs::local_cid(&plain);
        if !m.advertised_cid.is_empty() && m.advertised_cid != plain_cid {
            notes.push(format!(
                "{}: advertised {} but this record hashes to {}",
                m.name, m.advertised_cid, plain_cid
            ));
        }
        // Publish the record itself, so a reader can fetch any member of the
        // payload layer from /ipfs without holding the series file.
        if let Err(e) = kubo_put(&node, &plain, "raw").await {
            eprintln!("tile-series: publishing {}: {e}", m.name);
            return 1;
        }
        let sealed = match encrypt(&recipient, &plain) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("tile-series: sealing {}: {e}", m.name);
                return 1;
            }
        };
        let cipher_cid = match kubo_put(&node, &sealed, "raw").await {
            Ok(c) => c,
            Err(e) => {
                eprintln!("tile-series: storing {}: {e}", m.name);
                return 1;
            }
        };
        let n = items.len() as u32 + 1;
        let path = items_dir.join(format!("{n:04}.age"));
        if let Err(e) = std::fs::write(&path, &sealed) {
            eprintln!("tile-series: writing {}: {e}", path.display());
            return 1;
        }
        items.push(Item {
            n,
            tile: m.name.clone(),
            endpoint: m.endpoint.clone(),
            plain_cid,
            cipher_cid: Some(cipher_cid),
            plain_bytes: plain.len() as u64,
            cipher_bytes: sealed.len() as u64,
            sha256_plain: sha256_hex(&plain),
            sha256_cipher: sha256_hex(&sealed),
            media: None,
            file: None,
        });
    }

    // Members that are not tile records. The bytes are sealed and addressed
    // exactly like a tile's, so a collector decrypts them with the same key;
    // they differ only in that `assemble` writes them back as a file.
    for spec in &bundles {
        let (path, name) = match spec.rsplit_once(':') {
            Some((p, n)) if !n.contains('/') && !n.is_empty() && Path::new(p).exists() => {
                (p.to_string(), n.to_string())
            }
            _ => (
                spec.clone(),
                Path::new(spec)
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| "bundle".to_string()),
            ),
        };
        let plain = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("tile-series: reading bundle {path}: {e}");
                return 1;
            }
        };
        let plain_cid = match kubo_add_file(&node, &plain).await {
            Ok(c) => c,
            Err(e) => {
                eprintln!("tile-series: publishing bundle {name}: {e}");
                return 1;
            }
        };
        let sealed = match encrypt(&recipient, &plain) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("tile-series: sealing bundle {name}: {e}");
                return 1;
            }
        };
        let cipher_cid = match kubo_add_file(&node, &sealed).await {
            Ok(c) => c,
            Err(e) => {
                eprintln!("tile-series: storing bundle {name}: {e}");
                return 1;
            }
        };
        let n = items.len() as u32 + 1;
        let item_path = items_dir.join(format!("{n:04}.age"));
        if let Err(e) = std::fs::write(&item_path, &sealed) {
            eprintln!("tile-series: writing {}: {e}", item_path.display());
            return 1;
        }
        println!(
            "  bundle {name}: {} bytes plain, {} sealed → {cipher_cid}",
            plain.len(),
            sealed.len()
        );
        items.push(Item {
            n,
            tile: format!("bundle/{name}"),
            endpoint: String::new(),
            plain_cid,
            cipher_cid: Some(cipher_cid),
            plain_bytes: plain.len() as u64,
            cipher_bytes: sealed.len() as u64,
            sha256_plain: sha256_hex(&plain),
            sha256_cipher: sha256_hex(&sealed),
            media: Some(media_type(&name).to_string()),
            file: Some(name),
        });
    }
    if items.is_empty() {
        eprintln!("tile-series: nothing was sealed; the series would be empty");
        return 1;
    }

    // One root per layer. The public layer names the ciphertext — what storage
    // holds — and the payload layer names the plaintext. Neither root names
    // the other's CIDs.
    let mut layers: Vec<Layer> = Vec::new();
    for (layer_name, description, pick) in [
        (
            "public",
            "sealed items as storage holds them, addressed by ciphertext CID",
            0u8,
        ),
        (
            "payload",
            "the readable tiles, addressed by the CID /ipfs serves",
            1u8,
        ),
    ] {
        let members: Vec<(u32, String)> = items
            .iter()
            .map(|i| {
                let cid = if pick == 0 {
                    i.cipher_cid.clone().unwrap_or_default()
                } else {
                    i.plain_cid.clone()
                };
                (i.n, cid)
            })
            .collect();
        let bytes = layer_bytes(&name, layer_name, &members);
        let root = match kubo_put(&node, &bytes, "dag-cbor").await {
            Ok(c) => c,
            Err(e) => {
                eprintln!("tile-series: storing layer {layer_name}: {e}");
                return 1;
            }
        };
        if !no_pin {
            if let Err(e) = kubo_pin(&node, &root).await {
                eprintln!("tile-series: pinning layer {layer_name}: {e}");
                return 1;
            }
        }
        println!("  layer {layer_name}: {root}");
        layers.push(Layer {
            name: layer_name.to_string(),
            description: description.to_string(),
            items: items.iter().map(|i| i.n).collect(),
            root: Some(root),
        });
    }

    if !no_pin {
        for it in &items {
            for cid in [Some(&it.plain_cid), it.cipher_cid.as_ref()]
                .into_iter()
                .flatten()
            {
                if let Err(e) = kubo_pin(&node, cid).await {
                    eprintln!("tile-series: pinning {}: {e}", it.tile);
                    return 1;
                }
            }
        }
    }

    let manifest = Manifest {
        series: name.clone(),
        created: chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string(),
        recipient: recipient.clone(),
        cipher: "age-x25519-chacha20poly1305".to_string(),
        items,
        layers,
        notes,
    };
    let bad = check_manifest(&manifest);
    if !bad.is_empty() {
        for b in &bad {
            eprintln!("tile-series: manifest: {b}");
        }
        return 1;
    }
    let path = out.join("series.json");
    match serde_json::to_vec_pretty(&manifest) {
        Ok(body) => {
            if let Err(e) = std::fs::write(&path, body) {
                eprintln!("tile-series: writing {}: {e}", path.display());
                return 1;
            }
        }
        Err(e) => {
            eprintln!("tile-series: serialising manifest: {e}");
            return 1;
        }
    }
    println!(
        "tile-series: {series:?} sealed {count} tiles to {recipient}",
        series = name,
        count = manifest.items.len()
    );
    if !manifest.notes.is_empty() {
        // Notes are not failures and not skips: each one is a tile whose
        // advertised `cid` is not the address of the record's own bytes. The
        // series keeps the address it computed, and says why in the notes.
        println!(
            "  {} tiles advertise a CID that is not their own record (see notes)",
            manifest.notes.len()
        );
    }
    println!("  manifest: {}", path.display());

    // The manifest is the series sheet, and a reader needs it before they hold
    // anything else — so it gets an address like every other member.
    match publish_index(&out, &node).await {
        Ok(cid) => println!("  series sheet: /ipfs/{cid}"),
        Err(e) => {
            eprintln!("tile-series: the series is written but not addressable: {e}");
            return 1;
        }
    }
    0
}

/// Store `series.json` and pin it, so the series has a CID a stranger can
/// fetch. The manifest cannot carry its own address, so the address is written
/// beside it in `series.cid`.
async fn publish_index(series_dir: &Path, node: &str) -> Result<String, String> {
    let path = series_dir.join("series.json");
    let body = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let cid = kubo_put(node, &body, "raw").await?;
    kubo_pin(node, &cid).await?;
    let sheet = format!("{cid}\n/ipfs/{cid}\n");
    std::fs::write(series_dir.join("series.cid"), sheet)
        .map_err(|e| format!("series.cid: {e}"))?;
    Ok(cid)
}

async fn index(series_dir: PathBuf, node: String) -> i32 {
    match publish_index(&series_dir, &node).await {
        Ok(cid) => {
            println!("tile-series: series sheet at /ipfs/{cid}");
            0
        }
        Err(e) => {
            eprintln!("tile-series: {e}");
            1
        }
    }
}

fn wrangler(args: &[String], dry_run: bool) -> i32 {
    if dry_run {
        println!("  would run: wrangler {}", args.join(" "));
        return 0;
    }
    let mut child = match std::process::Command::new("wrangler").args(args).spawn() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("tile-series: could not run wrangler: {e}");
            return 3;
        }
    };
    match child.wait() {
        Ok(s) if s.success() => 0,
        Ok(s) => {
            eprintln!("tile-series: wrangler exited {s}");
            1
        }
        Err(e) => {
            eprintln!("tile-series: waiting for wrangler: {e}");
            1
        }
    }
}

fn publish(series_dir: PathBuf, bucket: String, prefix: Option<String>, dry_run: bool) -> i32 {
    let manifest_path = series_dir.join("series.json");
    let body = match std::fs::read(&manifest_path) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("tile-series: no manifest at {}: {e}", manifest_path.display());
            return 2;
        }
    };
    let manifest: Manifest = match serde_json::from_slice(&body) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("tile-series: {}: {e}", manifest_path.display());
            return 1;
        }
    };
    let bad = check_manifest(&manifest);
    if !bad.is_empty() {
        for b in &bad {
            eprintln!("tile-series: refusing to publish: {b}");
        }
        return 1;
    }
    let prefix = prefix.unwrap_or_else(|| format!("tiles/{}/", manifest.series));
    let has_creds = std::env::var("CLOUDFLARE_API_TOKEN").is_ok()
        || std::env::var("CF_API_TOKEN").is_ok();
    if !has_creds && !dry_run {
        eprintln!("tile-series: not published: CLOUDFLARE_API_TOKEN (or CF_API_TOKEN) is unset");
        eprintln!("  store it once with: scripts/sops-set.sh CLOUDFLARE_API_TOKEN");
        eprintln!("  or ask for the plan:  tile-series publish --series {} --dry-run", series_dir.display());
        return 3;
    }
    println!(
        "tile-series: publishing {} items to r2://{bucket}/{prefix}",
        manifest.items.len()
    );

    for it in &manifest.items {
        let local = series_dir.join(format!("items/{:04}.age", it.n));
        let key = format!("{prefix}items/{:04}.age", it.n);
        let mut args: Vec<String> = vec![
            "r2".into(),
            "object".into(),
            "put".into(),
            format!("{bucket}/{key}"),
            "--file".into(),
            local.display().to_string(),
            "--content-type".into(),
            "application/age-encrypted".into(),
            "--remote".into(),
        ];
        if dry_run {
            args.pop();
        }
        if wrangler(&args, dry_run) != 0 {
            return 1;
        }
    }
    let key = format!("{prefix}series.json");
    let mut args: Vec<String> = vec![
        "r2".into(),
        "object".into(),
        "put".into(),
        format!("{bucket}/{key}"),
        "--file".into(),
        manifest_path.display().to_string(),
        "--content-type".into(),
        "application/json".into(),
        "--remote".into(),
    ];
    if dry_run {
        args.pop();
    }
    if wrangler(&args, dry_run) != 0 {
        return 1;
    }
    if dry_run {
        println!("tile-series: dry run; nothing was uploaded");
    } else {
        println!("tile-series: published r2://{bucket}/{prefix}");
    }
    0
}

#[derive(Serialize)]
struct AssembleReport {
    series: String,
    assembled: Vec<u32>,
    failed: Vec<FailedItem>,
    layers: Vec<LayerReport>,
    sha256_ok: bool,
}

#[derive(Serialize)]
struct FailedItem {
    n: u32,
    tile: String,
    reason: String,
}

#[derive(Serialize)]
struct LayerReport {
    name: String,
    root: Option<String>,
    written: usize,
    dir: String,
}

async fn assemble(series_dir: PathBuf, out: PathBuf, identity: String) -> i32 {
    let manifest_path = series_dir.join("series.json");
    let body = match std::fs::read(&manifest_path) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("tile-series: no manifest at {}: {e}", manifest_path.display());
            return 2;
        }
    };
    let mut manifest: Manifest = match serde_json::from_slice(&body) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("tile-series: {}: {e}", manifest_path.display());
            return 1;
        }
    };
    let bad = check_manifest(&manifest);
    if !bad.is_empty() {
        for b in &bad {
            eprintln!("tile-series: refusing to assemble: {b}");
        }
        return 1;
    }
    let identity = expand_home(&identity);
    if !Path::new(&identity).exists() {
        eprintln!("tile-series: no identity at {identity}; nothing can be decrypted");
        return 2;
    }
    println!(
        "tile-series: assembling {:?} from {} sealed items",
        manifest.series,
        manifest.items.len()
    );

    let payload_dir = out.join("layer-payload");
    let public_dir = out.join("layer-public");
    for d in [&payload_dir, &public_dir] {
        if let Err(e) = std::fs::create_dir_all(d) {
            eprintln!("tile-series: {e}");
            return 1;
        }
    }

    // Arrival order is not information: assemble by number, whatever order the
    // items were fetched or stored in.
    let mut items = manifest.items.clone();
    in_series_order(&mut items);
    let mut assembled = Vec::new();
    let mut failed = Vec::new();
    let mut sha256_ok = true;
    for it in &items {
        let Some(cipher_cid) = it.cipher_cid.clone() else {
            failed.push(FailedItem {
                n: it.n,
                tile: it.tile.clone(),
                reason: "not sealed".into(),
            });
            continue;
        };
        let sealed = match series_bytes(&cipher_cid).await {
            Ok(bytes) => bytes,
            Err(e) => {
                failed.push(FailedItem {
                    n: it.n,
                    tile: it.tile.clone(),
                    reason: format!("fetch {cipher_cid}: {e}"),
                });
                continue;
            }
        };
        if sha256_hex(&sealed) != it.sha256_cipher {
            failed.push(FailedItem {
                n: it.n,
                tile: it.tile.clone(),
                reason: "ciphertext hash does not match the manifest".into(),
            });
            sha256_ok = false;
            continue;
        }
        let plain = match decrypt(&identity, &sealed) {
            Ok(p) => p,
            Err(e) => {
                failed.push(FailedItem {
                    n: it.n,
                    tile: it.tile.clone(),
                    reason: e,
                });
                continue;
            }
        };
        if sha256_hex(&plain) != it.sha256_plain {
            failed.push(FailedItem {
                n: it.n,
                tile: it.tile.clone(),
                reason: "plaintext hash does not match the manifest".into(),
            });
            sha256_ok = false;
            continue;
        }
        let target = match &it.file {
            Some(name) => payload_dir.join(format!("{:04}-{}", it.n, safe_name(name))),
            None => payload_dir.join(format!("{:04}-{}.json", it.n, safe_name(&it.tile))),
        };
        if let Err(e) = std::fs::write(&target, &plain) {
            eprintln!("tile-series: writing {}: {e}", target.display());
            return 1;
        }
        assembled.push(it.n);
    }

    // The public layer is the manifest itself — everything in it is safe to
    // publish, and it is what a collector needs before they hold any key.
    if let Ok(body) = serde_json::to_vec_pretty(&manifest) {
        let _ = std::fs::write(public_dir.join("series.json"), body);
    }
    let layers = vec![
        LayerReport {
            name: "payload".into(),
            root: manifest
                .layers
                .iter()
                .find(|l| l.name == "payload")
                .and_then(|l| l.root.clone()),
            written: assembled.len(),
            dir: payload_dir.display().to_string(),
        },
        LayerReport {
            name: "public".into(),
            root: manifest
                .layers
                .iter()
                .find(|l| l.name == "public")
                .and_then(|l| l.root.clone()),
            written: 1,
            dir: public_dir.display().to_string(),
        },
    ];
    let report = AssembleReport {
        series: std::mem::take(&mut manifest.series),
        assembled: assembled.clone(),
        failed,
        layers,
        sha256_ok,
    };
    let path = out.join("layer-report.json");
    match serde_json::to_vec_pretty(&report) {
        Ok(body) => {
            if let Err(e) = std::fs::write(&path, body) {
                eprintln!("tile-series: writing {}: {e}", path.display());
                return 1;
            }
        }
        Err(e) => {
            eprintln!("tile-series: {e}");
            return 1;
        }
    }
    println!(
        "tile-series: assembled {} items ({} failed), report {}",
        report.assembled.len(),
        report.failed.len(),
        path.display()
    );
    if !report.failed.is_empty() {
        for f in &report.failed {
            eprintln!("  item {} ({}): {}", f.n, f.tile, f.reason);
        }
        return 1;
    }
    0
}

/// The media type recorded for a bundle, from its name alone. It is a label a
/// reader sees before decrypting, not a promise about the bytes — the sha256 in
/// the manifest is the promise.
fn media_type(name: &str) -> &'static str {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".tar.zst") {
        "application/zstd"
    } else if lower.ends_with(".tar.gz") || lower.ends_with(".tgz") {
        "application/gzip"
    } else if lower.ends_with(".tar") {
        "application/x-tar"
    } else if lower.ends_with(".json") {
        "application/json"
    } else {
        "application/octet-stream"
    }
}

fn safe_name(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

async fn verify(series_dir: PathBuf) -> i32 {
    let manifest_path = series_dir.join("series.json");
    let body = match std::fs::read(&manifest_path) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("tile-series: no manifest at {}: {e}", manifest_path.display());
            return 2;
        }
    };
    let manifest: Manifest = match serde_json::from_slice(&body) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("tile-series: {}: {e}", manifest_path.display());
            return 1;
        }
    };
    let bad = check_manifest(&manifest);
    for b in &bad {
        eprintln!("tile-series: {b}");
    }
    let mut mismatched = 0usize;
    let mut unreachable = 0usize;
    for it in &manifest.items {
        match series_bytes(&it.plain_cid).await {
            Ok(bytes) => {
                if sha256_hex(&bytes) != it.sha256_plain {
                    mismatched += 1;
                    eprintln!("  item {} plaintext does not hash to the manifest", it.n);
                }
            }
            Err(e) => {
                unreachable += 1;
                eprintln!("  item {} plaintext {e}", it.n);
            }
        }
        if let Some(cid) = &it.cipher_cid {
            match series_bytes(cid).await {
                Ok(bytes) => {
                    if sha256_hex(&bytes) != it.sha256_cipher {
                        mismatched += 1;
                        eprintln!("  item {} ciphertext does not hash to the manifest", it.n);
                    }
                }
                Err(e) => {
                    unreachable += 1;
                    eprintln!("  item {} ciphertext {e}", it.n);
                }
            }
        }
    }
    println!(
        "tile-series: {} items, {} layers, {mismatched} hash mismatches, {unreachable} unreachable",
        manifest.items.len(),
        manifest.layers.len()
    );
    if !bad.is_empty() || mismatched > 0 || unreachable > 0 {
        return 1;
    }
    0
}
