//! Native side: tokio, real sockets, a flatfs store on disk, and the relay
//! host itself. Everything in this module is `cfg(not(wasm32))` — the browser
//! cannot listen and must not pretend to.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use futures::channel::mpsc;
use futures::StreamExt;
use libp2p::identity::Keypair;
use libp2p::swarm::SwarmEvent;
use libp2p::{noise, relay, tcp, yamux, Multiaddr, Swarm, SwarmBuilder};
use serde::Serialize;

use crate::behaviour::{self, NodeBehaviour, RelayBehaviour};
use crate::node::{self, NodeHandle};
use crate::protocol;
use crate::room;
use crate::store::BlockStore;

#[derive(Clone, Debug)]
pub struct NodeConfig {
    pub identity: PathBuf,
    pub listen: Vec<Multiaddr>,
    pub relay: Option<Multiaddr>,
    /// Network interface addresses to advertise; needed behind NAT, ignored on
    /// a LAN, where the listen addresses are already reachable.
    pub external: Vec<Multiaddr>,
}

/// A stable peer id is the whole point of the identity file: a browser that
/// bookmarked `<relay>/p2p-circuit/p2p/<id>` must find the same node tomorrow.
pub fn load_identity(path: &Path) -> Result<Keypair> {
    if let Ok(bytes) = std::fs::read(path) {
        if let Ok(key) = Keypair::from_protobuf_encoding(&bytes) {
            return Ok(key);
        }
        log::warn!("{} is not a libp2p keypair, generating a new one", path.display());
    }
    let key = Keypair::generate_ed25519();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create {}", parent.display()))?;
    }
    std::fs::write(path, key.to_protobuf_encoding()?)
        .with_context(|| format!("write {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(key)
}

pub async fn build_node(key: Keypair, relay: Option<Multiaddr>) -> Result<Swarm<NodeBehaviour>> {
    let mut swarm = SwarmBuilder::with_existing_identity(key)
        .with_tokio()
        .with_tcp(tcp::Config::default(), noise::Config::new, yamux::Config::default)?
        .with_websocket(noise::Config::new, yamux::Config::default)
        .await?
        .with_relay_client(noise::Config::new, yamux::Config::default)?
        .with_behaviour(|key, relay_client| NodeBehaviour {
            relay_client,
            identify: behaviour::identify_for(key),
            ping: behaviour::ping_behaviour(),
            blocks: protocol::behaviour(),
            rooms: room::behaviour(),
            put: libp2p_stream::Behaviour::new(),
        })?
        .with_swarm_config(|c| c.with_idle_connection_timeout(Duration::from_secs(300)))
        .build();
    if let Some(relay) = relay {
        // Reserving a slot is a listen: after this the node is reachable as
        // <relay>/p2p/<relay id>/p2p-circuit/p2p/<this node>.
        swarm
            .listen_on(node::circuit_listen_addr(&relay))
            .with_context(|| format!("reserve a slot on {relay}"))?;
    }
    Ok(swarm)
}

pub async fn build_relay(key: Keypair, relaxed_limits: bool) -> Result<Swarm<RelayBehaviour>> {
    let peer_id = key.public().to_peer_id();
    let mut relay_config = relay::Config::default();
    // libp2p's defaults cap a circuit at 128 KiB and two minutes, which is
    // sized for control traffic. A paste block is 256 KiB by contract (the
    // chunk size `ipfs add --cid-version=1 --raw-leaves` uses), so the default
    // silently cuts a browser's publish in half: the stream dies mid-request
    // with "IO error on outbound stream". These are DoS guards, not protocol
    // limits, so raise them to something a file transfer fits in and keep the
    // per-circuit accounting.
    relay_config.max_circuit_bytes = 64 * 1024 * 1024;
    relay_config.max_circuit_duration = Duration::from_secs(30 * 60);
    if relaxed_limits {
        // The production defaults allow one reservation per minute per IP and
        // one circuit per minute per IP. Every browser behind one NAT shares
        // an IP, so a test or a small private relay needs them cleared.
        relay_config.reservation_rate_limiters.clear();
        relay_config.circuit_src_rate_limiters.clear();
    }
    let swarm = SwarmBuilder::with_existing_identity(key)
        .with_tokio()
        .with_tcp(tcp::Config::default(), noise::Config::new, yamux::Config::default)?
        .with_websocket(noise::Config::new, yamux::Config::default)
        .await?
        .with_relay_client(noise::Config::new, yamux::Config::default)?
        .with_behaviour(|key, relay_client| RelayBehaviour {
            relay: relay::Behaviour::new(peer_id, relay_config),
            relay_client,
            identify: behaviour::identify_for(key),
            ping: behaviour::ping_behaviour(),
        })?
        .with_swarm_config(|c| c.with_idle_connection_timeout(Duration::from_secs(600)))
        .build();
    Ok(swarm)
}

/// Start a serving node and return the handle the caller uses to ask it for
/// blocks. The swarm task ends when the process does.
pub async fn start_node(cfg: NodeConfig, store: Arc<dyn BlockStore>) -> Result<NodeHandle> {
    let key = load_identity(&cfg.identity)?;
    let peer_id = key.public().to_peer_id();
    let mut swarm = build_node(key, cfg.relay.clone()).await?;
    for addr in &cfg.listen {
        swarm
            .listen_on(addr.clone())
            .with_context(|| format!("listen on {addr}"))?;
    }
    for addr in &cfg.external {
        swarm.add_external_address(addr.clone());
    }
    let (tx, rx) = mpsc::channel(64);
    tokio::spawn(node::run(swarm, rx, store.clone(), crate::room::Rooms::new()));
    Ok(NodeHandle::new(tx, store, peer_id))
}

#[derive(Debug, Serialize)]
pub struct RelayReport {
    pub peer_id: String,
    pub listen_addrs: Vec<String>,
}

/// Run the relay host until the process stops. It prints every listen address
/// as it is bound, which is what the nginx config and the clients need.
///
/// A relay with no external address is a **disabled** relay in rust-libp2p: it
/// answers identify and refuses every reservation, which looks like a client
/// bug and is not one. So when the operator gives no `--external`, the listen
/// addresses are used, which is correct on a LAN/VPN and wrong behind nginx —
/// there the public `wss://` address must be passed explicitly.
pub async fn run_relay(cfg: NodeConfig, relaxed_limits: bool) -> Result<()> {
    let key = load_identity(&cfg.identity)?;
    let report = RelayReport {
        peer_id: key.public().to_peer_id().to_string(),
        listen_addrs: Vec::new(),
    };
    log::info!("relay peer id: {}", report.peer_id);
    let mut swarm = build_relay(key, relaxed_limits).await?;
    for addr in &cfg.listen {
        swarm
            .listen_on(addr.clone())
            .with_context(|| format!("listen on {addr}"))?;
    }
    let external = if cfg.external.is_empty() { cfg.listen.clone() } else { cfg.external.clone() };
    for addr in &external {
        log::info!("relay external address {addr}");
        swarm.add_external_address(addr.clone());
    }
    // A relay can itself be a client of an outer relay. Reserving a slot
    // there puts this relay behind the outer one, so a peer can reach it as
    // <outer>/p2p/<outer>/p2p-circuit/p2p/<this relay>.
    if let Some(outer) = &cfg.relay {
        swarm
            .listen_on(node::circuit_listen_addr(outer))
            .with_context(|| format!("reserve a slot on outer relay {outer}"))?;
    }
    // The line a deploy script reads: the peer id and the addresses it may put
    // after it. Without this the id exists only in a log line, and every client
    // address has to be scraped out of stderr.
    println!(
        "{}",
        serde_json::json!({
            "peer_id": report.peer_id,
            "listen": cfg.listen.iter().map(|a| a.to_string()).collect::<Vec<_>>(),
            "external": external.iter().map(|a| a.to_string()).collect::<Vec<_>>(),
        })
    );
    loop {
        match swarm.select_next_some().await {
            SwarmEvent::NewListenAddr { address, .. } => {
                log::info!("relay listening on {address}");
                println!("{}", serde_json::json!({ "listening": address.to_string() }));
            }
            SwarmEvent::Behaviour(behaviour) => {
                log::debug!("relay event: {behaviour:?}");
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_file_is_reused_and_private() {
        let dir = std::env::temp_dir().join(format!("kant-p2p-id-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("identity.key");
        let first = load_identity(&path).unwrap();
        let second = load_identity(&path).unwrap();
        assert_eq!(first.public().to_peer_id(), second.public().to_peer_id());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "a keypair that can be read by others is a borrowed identity");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_garbage_identity_file_is_replaced_not_trusted() {
        let dir = std::env::temp_dir().join(format!("kant-p2p-id-bad-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("identity.key");
        std::fs::write(&path, b"not a keypair").unwrap();
        let key = load_identity(&path).unwrap();
        assert!(!key.public().to_peer_id().to_string().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn relay_swarm_builds() {
        let key = Keypair::generate_ed25519();
        assert!(build_relay(key, true).await.is_ok());
    }
}
