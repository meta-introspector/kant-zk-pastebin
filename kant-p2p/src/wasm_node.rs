//! The wasm side of the same node.
//!
//! A page (and a Cloudflare Worker) cannot listen: the only transport available
//! is a dial-only websocket, and `libp2p-websocket-websys` refuses `listen_on`
//! outright. Reachability therefore comes from the relay — the node listens on
//! `<relay>/p2p/<relay id>/p2p-circuit`, which the relay client transport turns
//! into a reservation, and that address is the one a peer dials.
//!
//! Everything above the transport is shared with the native node: the same
//! behaviour, the same block protocol, the same driver loop, the same CID
//! verification. Only the executor differs — `spawn_local` instead of tokio.

use std::sync::Arc;
use std::time::Duration;

use cid::Cid;
use futures::channel::mpsc;
use libp2p::core::transport::Transport;
use libp2p::core::upgrade::Version;
use libp2p::identity::Keypair;
use libp2p::multiaddr::Protocol;
use libp2p::{noise, yamux, Multiaddr, PeerId, Swarm, SwarmBuilder};

use crate::behaviour::{self, NodeBehaviour};
use crate::node::{self, NodeHandle};
use crate::protocol;
use crate::room;
use crate::store::BlockStore;

/// Build a dial-only swarm. `relay` is required for the node to be reachable:
/// without a reservation nobody can dial it back.
pub fn build_wasm_node(
    key: Keypair,
    relay: Option<Multiaddr>,
) -> Result<Swarm<NodeBehaviour>, String> {
    let swarm = SwarmBuilder::with_existing_identity(key)
        .with_wasm_bindgen()
        .with_other_transport(|key| {
            let transport = libp2p::websocket_websys::Transport::default()
                .upgrade(Version::V1)
                .authenticate(noise::Config::new(key)?)
                .multiplex(yamux::Config::default())
                .boxed();
            Ok(transport)
        })
        .map_err(|e| format!("websocket transport: {e}"))?
        .with_relay_client(noise::Config::new, yamux::Config::default)
        .map_err(|e| format!("relay client: {e}"))?
        .with_behaviour(|key, relay_client| NodeBehaviour {
            relay_client,
            identify: behaviour::identify_for(key),
            ping: behaviour::ping_behaviour(),
            blocks: protocol::behaviour(),
            rooms: room::behaviour(),
            put: libp2p_stream::Behaviour::new(),
        })
        .map_err(|e| format!("behaviour: {e}"))?
        .with_swarm_config(|c| c.with_idle_connection_timeout(Duration::from_secs(3600)))
        .build();

    let mut swarm = swarm;
    if let Some(relay) = relay {
        swarm
            .listen_on(node::circuit_listen_addr(&relay))
            .map_err(|e| format!("reserve a slot on {relay}: {e}"))?;
    }
    Ok(swarm)
}

/// Start the driver on the wasm executor and hand back the same handle the
/// native side uses, so a page and a chroot server call `fetch` identically.
pub fn start_wasm_node(
    key: Keypair,
    relay: Option<Multiaddr>,
    store: Arc<dyn BlockStore>,
) -> Result<NodeHandle, String> {
    let peer_id: PeerId = key.public().to_peer_id();
    let swarm = build_wasm_node(key, relay)?;
    let (tx, rx) = mpsc::channel(32);
    wasm_bindgen_futures::spawn_local(node::run(swarm, rx, store.clone(), crate::room::Rooms::new()));
    Ok(NodeHandle::new(tx, store, peer_id))
}

/// A deterministic identity from 32 bytes the page can persist (e.g. derived
/// from a room secret or kept in IndexedDB), so a peer id survives a reload.
pub fn key_from_seed(seed: &[u8]) -> Result<Keypair, String> {
    let bytes: [u8; 32] = seed
        .try_into()
        .map_err(|_| format!("seed must be 32 bytes, got {}", seed.len()))?;
    Keypair::ed25519_from_bytes(bytes).map_err(|e| format!("seed: {e}"))
}

/// `<relay>/p2p/<relay id>/p2p-circuit/p2p/<this node>` — the address a peer
/// (browser, Worker or server) dials to reach this node.
pub fn circuit_address(relay: &Multiaddr, peer: PeerId) -> Multiaddr {
    node::circuit_dial_addr(relay, peer)
}

pub fn resolve_cid(text: &str) -> Result<Cid, String> {
    crate::store::parse_cid(text)
}

/// Parse `/dns4/host/tcp/443/tls/ws/p2p/<id>` and friends, the form a page gets
/// from config rather than from a browser API.
pub fn parse_multiaddr(text: &str) -> Result<Multiaddr, String> {
    text.parse().map_err(|e| format!("not a multiaddr: {text} ({e})"))
}

pub fn relay_peer(relay: &Multiaddr) -> Option<PeerId> {
    relay.iter().find_map(|p| match p {
        Protocol::P2p(id) => Some(id),
        _ => None,
    })
}
