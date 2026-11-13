//! `KantP2p` — the same node, callable from JavaScript.
//!
//! One artifact serves two very different hosts:
//!
//! * a page, where `new WebSocket(url)` exists natively;
//! * a Cloudflare Worker, where it does not, so the Worker supplies a shim
//!   (`deploy/worker/websocket-shim.mjs`) that presents Cloudflare's outbound
//!   socket through the same `WebSocket` interface. The wasm core cannot tell
//!   the difference, which is why "compile it for Cloudflare too" is not a
//!   second implementation.
//!
//! Everything a caller needs is six methods. The block store is in memory on
//! purpose: the page owns persistence (IndexedDB, Cache API, a file drop), and
//! `provide_block` is how it feeds bytes back in.

use std::sync::Arc;

use js_sys::{Reflect, Uint8Array};
use kant_p2p::node::circuit_dial_addr;
use kant_p2p::room::RoomRequest;
use kant_p2p::store::parse_cid;
use kant_p2p::{wasm_node, BlockStore, MemoryStore, NodeHandle};
use wasm_bindgen::prelude::*;

fn js_err(e: impl std::fmt::Display) -> JsValue {
    JsValue::from_str(&e.to_string())
}

impl KantP2p {
    /// Resolve who to talk to: the explicit peer, else the configured one, on
    /// its circuit address through the relay.
    fn target(
        &self,
        peer: Option<String>,
    ) -> Result<(kant_p2p::libp2p::PeerId, kant_p2p::libp2p::Multiaddr), JsValue> {
        let relay = self.relay.as_ref().ok_or_else(|| js_err("no relay configured"))?;
        let target: kant_p2p::libp2p::PeerId = match peer {
            Some(text) => text
                .parse()
                .map_err(|e| js_err(format!("not a peer id: {e}")))?,
            None => self.target.ok_or_else(|| js_err("no peer configured"))?,
        };
        Ok((target, circuit_dial_addr(relay, target)))
    }
}

fn field(config: &JsValue, name: &str) -> Option<JsValue> {
    Reflect::get(config, &JsValue::from_str(name)).ok().filter(|v| !v.is_undefined() && !v.is_null())
}

#[wasm_bindgen]
pub struct KantP2p {
    store: Arc<MemoryStore>,
    handle: Option<NodeHandle>,
    relay: Option<kant_p2p::libp2p::Multiaddr>,
    target: Option<kant_p2p::libp2p::PeerId>,
    key: kant_p2p::libp2p::identity::Keypair,
    peer_id: String,
}

#[wasm_bindgen]
impl KantP2p {
    /// `config` is an object:
    /// `{ relay: "/dns4/relay.example/tcp/443/tls/ws/p2p/12D3…",
    ///     peer?: "12D3…",  // the node to ask by default
    ///     seed?: Uint8Array(32) }`  // keeps the peer id across reloads
    #[wasm_bindgen(constructor)]
    pub fn new(config: JsValue) -> Result<KantP2p, JsValue> {
        let relay = match field(&config, "relay") {
            Some(v) => {
                let text = v.as_string().ok_or_else(|| js_err("relay must be a string"))?;
                Some(wasm_node::parse_multiaddr(&text)?)
            }
            None => None,
        };
        if let Some(relay) = &relay {
            if wasm_node::relay_peer(relay).is_none() {
                return Err(js_err("relay address must end in /p2p/<relay peer id>"));
            }
        }
        let target = match field(&config, "peer") {
            Some(v) => Some(
                v.as_string()
                    .ok_or_else(|| js_err("peer must be a string"))?
                    .parse()
                    .map_err(|e| js_err(format!("not a peer id: {e}")))?,
            ),
            None => None,
        };
        let key = match field(&config, "seed") {
            Some(v) => {
                let array = Uint8Array::new(&v);
                wasm_node::key_from_seed(&array.to_vec())?
            }
            None => kant_p2p::libp2p::identity::Keypair::generate_ed25519(),
        };
        let peer_id = key.public().to_peer_id().to_string();
        Ok(Self {
            store: Arc::new(MemoryStore::new()),
            handle: None,
            relay,
            target,
            key,
            peer_id,
        })
    }

    /// Build the swarm and start the driver on the wasm executor. Returns once
    /// the loop is spawned; the reservation lands asynchronously, so call
    /// `wait_for_reservation` before telling anyone this node is reachable.
    pub fn start(&mut self) -> Result<(), JsValue> {
        if self.handle.is_some() {
            return Ok(());
        }
        let handle = wasm_node::start_wasm_node(
            self.key.clone(),
            self.relay.clone(),
            self.store.clone() as Arc<dyn BlockStore>,
        )?;
        self.handle = Some(handle);
        Ok(())
    }

    /// Peer id of this node, stable when a seed was supplied.
    pub fn peer_id(&self) -> String {
        self.peer_id.clone()
    }

    /// The address a peer dials to reach this node through the relay.
    pub fn circuit_address(&self) -> Option<String> {
        let relay = self.relay.as_ref()?;
        let peer: kant_p2p::libp2p::PeerId = self.peer_id.parse().ok()?;
        Some(circuit_dial_addr(relay, peer).to_string())
    }

    /// Fetch a block, verifying it against the CID before returning it. With no
    /// `peer` argument the one from the constructor is used.
    pub async fn fetch_block(&self, cid: String, peer: Option<String>) -> Result<Vec<u8>, JsValue> {
        let handle = self.handle.as_ref().ok_or_else(|| js_err("call start() first"))?;
        let relay = self.relay.as_ref().ok_or_else(|| js_err("no relay configured"))?;
        let target: kant_p2p::libp2p::PeerId = match peer {
            Some(text) => text.parse().map_err(|e| js_err(format!("not a peer id: {e}")))?,
            None => self.target.ok_or_else(|| js_err("no peer configured"))?,
        };
        let cid = parse_cid(&cid)?;
        handle
            .wait_for_circuit(std::time::Duration::from_secs(20))
            .await?;
        handle
            .fetch(target, circuit_dial_addr(relay, target), cid)
            .await
            .map_err(js_err)
    }

    /// Append `lines` to `room` on `peer` (default: the constructor's peer),
    /// reached through the relay circuit. The room lives on that peer, not on
    /// the relay: the relay only carries the connection, so there is nothing
    /// to trust in the middle and nothing stored there to leak.
    ///
    /// Returns the responder's `RoomResponse` as JSON:
    /// `{cursor, lines: [], accepted, truncated, error}`.
    pub async fn room_post(
        &self,
        room: String,
        lines: Vec<String>,
        peer: Option<String>,
    ) -> Result<String, JsValue> {
        let handle = self.handle.as_ref().ok_or_else(|| js_err("call start() first"))?;
        let (target, addr) = self.target(peer)?;
        handle
            .wait_for_circuit(std::time::Duration::from_secs(20))
            .await
            .map_err(js_err)?;
        let response = handle.post(target, addr, room, lines).await.map_err(js_err)?;
        serde_json::to_string(&response).map_err(js_err)
    }

    /// Everything posted to `room` on `peer` after `since` (a line count, the
    /// same cursor `room_post` returns). Polling this is the whole read path.
    pub async fn room_lines(
        &self,
        room: String,
        since: u32,
        peer: Option<String>,
    ) -> Result<String, JsValue> {
        let handle = self.handle.as_ref().ok_or_else(|| js_err("call start() first"))?;
        let (target, addr) = self.target(peer)?;
        handle
            .wait_for_circuit(std::time::Duration::from_secs(20))
            .await
            .map_err(js_err)?;
        let response = handle
            .lines(target, addr, room, since as u64)
            .await
            .map_err(js_err)?;
        serde_json::to_string(&response).map_err(js_err)
    }

    /// Append lines to a room *this* node hosts. A tab that hosts a room has
    /// no route to itself, so this is how its own lines enter the same mailbox
    /// a peer's `room_post` reaches.
    pub async fn room_local_post(&self, room: String, lines: Vec<String>) -> Result<String, JsValue> {
        let handle = self.handle.as_ref().ok_or_else(|| js_err("call start() first"))?;
        let response = handle
            .local_room(RoomRequest::Post { room, lines })
            .await
            .map_err(js_err)?;
        serde_json::to_string(&response).map_err(js_err)
    }

    /// Read a room this node hosts, from a cursor. No network hop: the mailbox
    /// is already in this process.
    pub async fn room_local_lines(&self, room: String, since: u32) -> Result<String, JsValue> {
        let handle = self.handle.as_ref().ok_or_else(|| js_err("call start() first"))?;
        let response = handle
            .local_room(RoomRequest::Fetch { room, since: since as u64 })
            .await
            .map_err(js_err)?;
        serde_json::to_string(&response).map_err(js_err)
    }

    /// Give a block to `peer` (default: the constructor's peer) over the
    /// circuit. Their store verifies the multihash, so this resolves only when
    /// the bytes are on the far side under that CID — which is what makes a
    /// browser publish land in the pastebin's own store.
    pub async fn push_block(
        &self,
        cid: String,
        data: Vec<u8>,
        peer: Option<String>,
    ) -> Result<(), JsValue> {
        let handle = self.handle.as_ref().ok_or_else(|| js_err("call start() first"))?;
        let (target, addr) = self.target(peer)?;
        handle
            .wait_for_circuit(std::time::Duration::from_secs(20))
            .await
            .map_err(js_err)?;
        handle
            .push(target, addr, parse_cid(&cid)?, data)
            .await
            .map_err(js_err)
    }

    /// Hand a block to the node so it can serve it. Verified like any other
    /// write: bytes that do not hash to the CID are refused.
    pub fn provide_block(&self, cid: String, data: Vec<u8>) -> Result<(), JsValue> {
        let cid = parse_cid(&cid)?;
        self.store.put(&cid, &data).map_err(js_err)
    }

    /// A block already in this node's memory.
    pub fn get_block(&self, cid: String) -> Result<Option<Vec<u8>>, JsValue> {
        let cid = parse_cid(&cid)?;
        Ok(self.store.get(&cid))
    }

    pub fn block_count(&self) -> usize {
        self.store.len()
    }

    /// JSON: peer id, circuit address, counters. Cheap enough to poll.
    pub async fn status(&self) -> Result<String, JsValue> {
        let handle = self.handle.as_ref().ok_or_else(|| js_err("call start() first"))?;
        let status = handle.status().await.map_err(js_err)?;
        serde_json::to_string(&status).map_err(js_err)
    }

    /// Dial one address with a throwaway swarm and report what happened.
    /// Exists because a wasm page has no stderr: without this, "the socket
    /// never opened" and "the reservation was refused" look identical.
    pub async fn probe_dial(&self, addr: String) -> Result<String, JsValue> {
        use futures::StreamExt;
        let addr = wasm_node::parse_multiaddr(&addr)?;
        let mut swarm = wasm_node::build_wasm_node(self.key.clone(), None)?;
        swarm.dial(addr.clone()).map_err(js_err)?;
        loop {
            match swarm.select_next_some().await {
                kant_p2p::libp2p::swarm::SwarmEvent::ConnectionEstablished { .. } => {
                    return Ok("connected".to_string());
                }
                kant_p2p::libp2p::swarm::SwarmEvent::OutgoingConnectionError { error, .. } => {
                    return Err(js_err(error.to_string()));
                }
                _ => {}
            }
        }
    }

    /// Reserve a slot on `relay` with a throwaway swarm and return the first
    /// listen address it reports. Isolates "the reservation never started"
    /// from "the node is configured wrong".
    pub async fn probe_reserve(&self, relay: String) -> Result<String, JsValue> {
        use futures::StreamExt;
        let relay = wasm_node::parse_multiaddr(&relay)?;
        let mut swarm = wasm_node::build_wasm_node(self.key.clone(), Some(relay))?;
        loop {
            match swarm.select_next_some().await {
                kant_p2p::libp2p::swarm::SwarmEvent::NewListenAddr { address, .. } => {
                    return Ok(address.to_string());
                }
                kant_p2p::libp2p::swarm::SwarmEvent::OutgoingConnectionError { error, .. } => {
                    return Err(js_err(error.to_string()));
                }
                _ => {}
            }
        }
    }

    /// The last outbound error the swarm reported, if any.
    pub async fn last_error(&self) -> Result<Option<String>, JsValue> {
        let handle = self.handle.as_ref().ok_or_else(|| js_err("call start() first"))?;
        let status = handle.status().await.map_err(js_err)?;
        Ok(status.last_error)
    }

    /// Resolve once the relay accepted a reservation.
    pub async fn wait_for_reservation(&self, timeout_ms: u32) -> Result<(), JsValue> {
        let handle = self.handle.as_ref().ok_or_else(|| js_err("call start() first"))?;
        handle
            .wait_for_circuit(std::time::Duration::from_millis(timeout_ms as u64))
            .await
            .map_err(js_err)
    }
}
