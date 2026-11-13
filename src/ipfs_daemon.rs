//! IPFS status for the IPFS tile — now backed by the node in this process.
//!
//! This module used to drive a separate go-ipfs/kubo daemon: `ipfs daemon
//! --enable-gc`, `ipfs pin add`, `ipfs swarm peers`, all through `Command`.
//! The pastebin hosts its own blocks now ([`crate::ipfs_node`]), so there is
//! no process to start, stop or peer with. The tile's routes are kept because
//! they report real state — store size, pin count, where blocks are served —
//! and because bookmarking them should not 500.
//!
//! `start`/`stop`/`restart` report `false`: nothing was started, stopped or
//! restarted. The node runs for exactly as long as the service does.

use serde_json::json;

use crate::ipfs;
use crate::ipfs_node;

/// Where this service serves blocks, for links in the tile.
fn base_path() -> String {
    std::env::var("BASE_PATH").unwrap_or_default()
}

/// The node is up when the service is up and a repo is configured.
pub fn is_running() -> bool {
    ipfs::repo_root().is_some()
}

/// There is no child process; starting one is a no-op.
pub fn start_daemon() -> Result<bool, String> {
    if is_running() {
        log::info!("📦 IPFS: hosted in-process, nothing to start");
        Ok(false)
    } else {
        Err(format!(
            "no IPFS repo at $IPFS_PATH or {}",
            ipfs::DEFAULT_REPO
        ))
    }
}

/// Stopping would mean dropping the store out from under the service.
pub fn stop_daemon() -> Result<bool, String> {
    if is_running() {
        Err("the IPFS node is in-process; stop the pastebin service to stop it".to_string())
    } else {
        Ok(false)
    }
}

pub fn restart_daemon() -> Result<bool, String> {
    stop_daemon()
}

/// Store, pins and the URLs the tile links to.
pub fn daemon_status() -> serde_json::Value {
    let stats = ipfs_node::stats();
    let base = base_path();
    json!({
        // Kept for the tile's dot: "running" means the store is readable.
        "running": is_running(),
        "mode": "in-process",
        "repo_path": stats.repo,
        "blocks": stats.blocks,
        "bytes": stats.bytes,
        "pins": stats.pins,
        "pinned_bytes": stats.pinned_bytes,
        "gateway_url": format!("{}/ipfs/", base),
        "api_url": format!("{}/api/ipfs", base),
        "writes_require_token": std::env::var("IPFS_WRITE_TOKEN").map(|t| !t.is_empty()).unwrap_or(false),
        "gateways": ipfs_node::gateways(),
    })
}

/// Pin a CID that is already complete locally.
pub fn pin_cid(cid: &str) -> Result<bool, String> {
    ipfs_node::pin(cid, "tile").map(|_| true)
}

/// Forget a pin. Blocks are not deleted.
pub fn unpin_cid(cid: &str) -> Result<bool, String> {
    ipfs_node::unpin(cid)
}

/// Every pinned root CID.
pub fn list_pins() -> Result<Vec<String>, String> {
    Ok(ipfs_node::pins().into_iter().map(|p| p.cid).collect())
}

/// Gateway URL for a CID, on this service.
pub fn gateway_url(cid: &str) -> String {
    format!("{}/ipfs/{}", base_path(), cid)
}

/// A gateway that will fetch a CID we do not hold.
pub fn public_gateway_url(cid: &str) -> String {
    let gateway = ipfs_node::gateways()
        .into_iter()
        .next()
        .unwrap_or_else(|| "https://ipfs.io".to_string());
    format!("{}/ipfs/{}", gateway, cid)
}

/// Peers we exchange blocks with.
///
/// None: this node serves HTTP, not bitswap, so it has no swarm. Reporting an
/// empty list is the truth rather than a missing feature.
pub fn list_peers() -> Result<Vec<PeerInfo>, String> {
    Ok(Vec::new())
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PeerInfo {
    pub id: String,
    pub addresses: Vec<String>,
    pub reputation: f64,
}

pub fn update_peer_reputation(peer_id: &str, delta: f64) {
    log::info!("Peer {} reputation delta: {}", peer_id, delta);
}

pub fn get_peer_reputation(_peer_id: &str) -> f64 {
    1.0
}
