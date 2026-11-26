//! `ipfs` — the internal node's fetch, as a ZOS verb.
//!
//! `/ipfs/{cid}` answers in the service process, but a tile or an agent also
//! wants to *ask* for the same thing without an HTTP round trip through
//! nginx: "is this CID here", "fetch it", "what is in this directory". This
//! plugin is that question, answered by [`crate::ipfs_get`] — the same fetch
//! the handler uses, in the same order (store, internal kubo node, gateways),
//! with the same hash verification before anything is cached.
//!
//! It is a ZOS plugin in this server's sense: registered in `main.rs`, listed
//! by `GET /plugins`, invoked by `POST /plugin/ipfs/<paste-id>` with a JSON
//! body. The CID comes from `extra["cid"]`, else from the paste's own content
//! when that content is a single CID, else from the paste id.
//!
//! | action | answer |
//! |---|---|
//! | `detect` | is the content a CID, and what it names |
//! | `stat` | block bytes, source (store/node/gateway), and the UnixFS type |
//! | `fetch` | fetch and cache it, then stat |
//! | `links` | a directory's entries, by name and target CID |
//! | `cat` | the file's text, truncated — the bytes for anything binary |
//!
//! ## Why a thread
//!
//! ZOS plugin calls are synchronous (`fn execute(&self, input) -> PluginResult`)
//! and the fetch is `async` because it is the same code the handler awaits.
//! `reqwest` needs a reactor, and blocking on a runtime from inside an actix
//! worker would deadlock the worker, so each call runs its future on a
//! single-threaded runtime of its own. That costs one thread per call, which
//! is the right trade for a verb that is asked for by a person or a tile
//! render, not in a loop.

use std::collections::HashMap;
use std::future::Future;

use crate::ipfs_get::{self, Source};
use crate::plugin::{Plugin, PluginInput, PluginResult};

/// How much of a file `cat` returns before saying it stopped.
const PREVIEW_BYTES: usize = 4096;

pub struct IpfsPlugin;

impl IpfsPlugin {
    pub fn new() -> Self {
        Self
    }
}

/// Run an async fetch on its own runtime and wait for it.
fn on_runtime<F, T>(make: impl FnOnce() -> F + Send + 'static) -> Result<T, String>
where
    F: Future<Output = Result<T, String>>,
    T: Send + 'static,
{
    let handle = std::thread::Builder::new()
        .name("ipfs-zos".to_string())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| format!("no runtime: {}", e))?;
            runtime.block_on(make())
        })
        .map_err(|e| format!("no thread: {}", e))?;
    handle
        .join()
        .map_err(|_| "the fetch thread panicked".to_string())?
}

/// The CID this call is about: explicit, else the paste's content, else its id.
fn cid_of(input: &PluginInput) -> String {
    if let Some(cid) = input.extra.get("cid").filter(|c| !c.trim().is_empty()) {
        return cid.trim().to_string();
    }
    let content = String::from_utf8_lossy(&input.content);
    let first = content.split_whitespace().next().unwrap_or_default();
    if ipfs_get::valid_cid(first) {
        return first.to_string();
    }
    input.id.clone()
}

/// The path inside a directory, from `extra["path"]` (`a/b/c`).
fn path_of(input: &PluginInput) -> Vec<String> {
    input
        .extra
        .get("path")
        .map(|p| {
            p.split('/')
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// A stat line for one CID: type, size, and where it was found.
fn stat(cid: &str) -> Result<HashMap<String, String>, String> {
    let fetched = cid.to_string();
    let (bytes, source) = on_runtime(move || async move {
        let block = ipfs_get::block(&fetched).await?;
        Ok((block.bytes, block.source))
    })?;
    let mut out = HashMap::new();
    out.insert("cid".into(), cid.to_string());
    out.insert("bytes".into(), bytes.len().to_string());
    out.insert("source".into(), source.as_str().to_string());
    let kind = match ipfs_get::describe_block(&bytes) {
        rust_unixfs::dir::NodeDescription::File { size } => {
            out.insert("file_bytes".into(), size.to_string());
            "file"
        }
        rust_unixfs::dir::NodeDescription::Directory { links } => {
            out.insert("entries".into(), links.len().to_string());
            "directory"
        }
        rust_unixfs::dir::NodeDescription::HamtShard { links } => {
            out.insert("shards".into(), links.len().to_string());
            "hamt-shard"
        }
        rust_unixfs::dir::NodeDescription::Symlink => "symlink",
        rust_unixfs::dir::NodeDescription::Other => "block",
    };
    out.insert("kind".into(), kind.to_string());
    Ok(out)
}

impl Plugin for IpfsPlugin {
    fn name(&self) -> &str {
        "ipfs"
    }
    fn version(&self) -> &str {
        "0.1.0"
    }
    fn description(&self) -> &str {
        "IPFS — fetch a CID into the internal node (store, then kubo, then gateways), or list what it holds"
    }

    fn execute(&self, input: &PluginInput) -> PluginResult {
        let action = input
            .extra
            .get("action")
            .map(|s| s.as_str())
            .unwrap_or("stat");
        let cid = cid_of(input);
        let path = path_of(input);

        match action {
            "detect" => {
                let mut out = HashMap::new();
                out.insert("cid".into(), cid.clone());
                out.insert("valid".into(), ipfs_get::valid_cid(&cid).to_string());
                if ipfs_get::valid_cid(&cid) {
                    out.insert(
                        "in_store".into(),
                        crate::ipfs::has_block(&cid).to_string(),
                    );
                }
                Ok(out)
            }
            "stat" => stat(&cid),
            "fetch" => {
                let fetched = cid.clone();
                on_runtime(move || async move {
                    let block = ipfs_get::block(&fetched).await?;
                    let entries = ipfs_get::entries(&block.bytes);
                    Ok((block.bytes.len(), block.source, entries.len()))
                })
                .and_then(|(bytes, source, entries)| {
                    let mut out = stat(&cid)?;
                    out.insert("fetched".into(), "true".into());
                    out.insert("cached_from".into(), source.as_str().to_string());
                    out.insert("block_bytes".into(), bytes.to_string());
                    out.insert("entries".into(), entries.to_string());
                    Ok(out)
                })
            }
            "links" => {
                let listed = cid.clone();
                let entries = on_runtime(move || async move {
                    let (_, bytes) = ipfs_get::resolve_path(&listed, &[]).await?;
                    Ok(ipfs_get::entries(&bytes))
                })?;
                let mut out = HashMap::new();
                out.insert("cid".into(), cid);
                out.insert("count".into(), entries.len().to_string());
                for (i, entry) in entries.iter().enumerate() {
                    out.insert(format!("entry{}", i), format!("{}\t{}", entry.name, entry.target));
                }
                Ok(out)
            }
            "cat" => {
                let target = cid.clone();
                let segments = path.clone();
                let (bytes, source) = on_runtime(move || async move {
                    if segments.is_empty() {
                        ipfs_get::file_bytes(&target).await
                    } else {
                        let (resolved, _) = ipfs_get::resolve_path(&target, &segments).await?;
                        ipfs_get::file_bytes(&resolved).await
                    }
                })?;
                let mut out = HashMap::new();
                out.insert("cid".into(), cid);
                out.insert("source".into(), source.as_str().to_string());
                out.insert("bytes".into(), bytes.len().to_string());
                let text = String::from_utf8_lossy(&bytes[..bytes.len().min(PREVIEW_BYTES)]);
                out.insert("text".into(), text.to_string());
                if bytes.len() > PREVIEW_BYTES {
                    out.insert("truncated_at".into(), PREVIEW_BYTES.to_string());
                }
                Ok(out)
            }
            other => Err(format!(
                "unknown action '{}'; ipfs answers detect, stat, fetch, links, cat",
                other
            )),
        }
    }
}

/// The source enum is used in the answer text; keep the reference so a change
/// to it cannot silently drop a variant from this plugin's vocabulary.
#[allow(dead_code)]
fn source_names() -> [&'static str; 3] {
    [
        Source::Store.as_str(),
        Source::Node.as_str(),
        Source::Gateway.as_str(),
    ]
}
