//! The node driver: one event loop that answers block requests, serves them
//! from a store, and turns a `fetch` command into a request to a peer.
//!
//! The loop is async and runtime-agnostic on purpose — tokio spawns it on a
//! server, `wasm_bindgen_futures::spawn_local` spawns it in a page or a Worker,
//! and the code in between is identical. That is the whole point of putting
//! the swarm here instead of in the binary.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use cid::Cid;
use futures::channel::{mpsc, oneshot};
use futures::stream::FuturesUnordered;
use futures::StreamExt;
use libp2p::multiaddr::Protocol;
use libp2p::request_response::OutboundRequestId;
use libp2p::swarm::dial_opts::DialOpts;
use libp2p::swarm::SwarmEvent;
use libp2p_stream::Control;
use libp2p::{Multiaddr, PeerId, Swarm};
use serde::Serialize;

use crate::behaviour::{NodeBehaviour, NodeBehaviourEvent};
use crate::protocol::{self, BlockRequest, BlockResponse};
use crate::put;
use crate::room::{self, RoomRequest, RoomResponse, Rooms};
use crate::store::{self, BlockStore};

#[derive(Debug, Default, Clone, Serialize)]
pub struct Status {
    pub peer_id: String,
    pub listen_addrs: Vec<String>,
    pub connections: u32,
    pub served: u64,
    pub received: u64,
    pub requests: u64,
    pub fetched_ok: u64,
    pub fetched_fail: u64,
    pub blocks: usize,
    /// Rooms held by this node and the lines they retain.
    pub rooms: usize,
    pub room_lines: usize,
    pub posted: u64,
    pub polled: u64,
    /// The last outbound failure, unformatted. A browser has no terminal, so
    /// without this a failed dial or reservation is indistinguishable from a
    /// slow one.
    pub last_error: Option<String>,
}

pub enum Command {
    Fetch {
        peer: PeerId,
        addr: Multiaddr,
        cid: Cid,
        reply: oneshot::Sender<Result<Vec<u8>, String>>,
    },
    Provide {
        cid: Cid,
        data: Vec<u8>,
        reply: oneshot::Sender<Result<(), String>>,
    },
    Post {
        peer: PeerId,
        addr: Multiaddr,
        room: String,
        lines: Vec<String>,
        reply: oneshot::Sender<Result<RoomResponse, String>>,
    },
    Lines {
        peer: PeerId,
        addr: Multiaddr,
        room: String,
        since: u64,
        reply: oneshot::Sender<Result<RoomResponse, String>>,
    },
    /// Give a block to `peer`: it verifies the hash before writing, so a wrong
    /// block is refused there and never reaches the disk.
    Push {
        peer: PeerId,
        addr: Multiaddr,
        cid: Cid,
        data: Vec<u8>,
        reply: PushReply,
    },
    /// Read or write this node's *own* mailbox. A node that hosts a room must
    /// be able to answer for it locally: there is no route from a peer to
    /// itself, and the alternative — posting to a peer just to read it back —
    /// would store the line somewhere else and call that the same room.
    LocalRoom {
        request: RoomRequest,
        reply: oneshot::Sender<Result<RoomResponse, String>>,
    },
    /// Establish a connection to `peer` at `addr` and reply once it is up.
    /// Used before a second-hop circuit dial, where the relay must already be
    /// connected (through the outer relay) before the inner hop can start.
    Connect {
        peer: PeerId,
        addr: Multiaddr,
        reply: oneshot::Sender<Result<(), String>>,
    },
    Status {
        reply: oneshot::Sender<Status>,
    },
}

/// A handle is all a caller gets: the swarm lives in the driver loop and is
/// never shared, so a slow disk read cannot stall the network and a network
/// error cannot panic the caller.
#[derive(Clone)]
pub struct NodeHandle {
    tx: mpsc::Sender<Command>,
    store: Arc<dyn BlockStore>,
    peer_id: PeerId,
}

impl NodeHandle {
    pub fn new(tx: mpsc::Sender<Command>, store: Arc<dyn BlockStore>, peer_id: PeerId) -> Self {
        Self { tx, store, peer_id }
    }

    pub fn peer_id(&self) -> PeerId {
        self.peer_id
    }

    pub fn store(&self) -> &Arc<dyn BlockStore> {
        &self.store
    }

    pub async fn status(&self) -> Result<Status, String> {
        let (tx, rx) = oneshot::channel();
        self.tx.clone().try_send(Command::Status { reply: tx }).map_err(|e| e.to_string())?;
        rx.await.map_err(|e| e.to_string())
    }

    pub async fn provide(&self, cid: Cid, data: Vec<u8>) -> Result<(), String> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .clone()
            .try_send(Command::Provide { cid, data, reply: tx })
            .map_err(|e| e.to_string())?;
        rx.await.map_err(|e| e.to_string())?
    }

    /// Wait until this node has a `/p2p-circuit` listen address, i.e. the
    /// relay accepted a reservation. Dialing a circuit before that point fails
    /// inside the relay transport with a canceled response, so a caller that
    /// starts its node and immediately fetches must wait here first.
    pub async fn wait_for_circuit(&self, timeout: Duration) -> Result<(), String> {
        let deadline = now_ms() + timeout.as_millis() as f64;
        loop {
            if let Ok(status) = self.status().await {
                if status.listen_addrs.iter().any(|a| a.contains("p2p-circuit")) {
                    return Ok(());
                }
            }
            if now_ms() >= deadline {
                return Err(format!(
                    "no circuit reservation after {}s — is the relay reachable and does its address end in /p2p/<relay id>?",
                    timeout.as_secs()
                ));
            }
            sleep_ms(100).await;
        }
    }

    /// Append lines to `room` on `peer`. The mailbox stores them unparsed;
    /// whether a line means anything is decided by whoever reads it.
    pub async fn post(
        &self,
        peer: PeerId,
        addr: Multiaddr,
        room: String,
        lines: Vec<String>,
    ) -> Result<RoomResponse, String> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .clone()
            .try_send(Command::Post { peer, addr, room, lines, reply: tx })
            .map_err(|e| e.to_string())?;
        rx.await.map_err(|e| e.to_string())?
    }

    /// Append to, or poll, a room this node hosts, without a network round
    /// trip. `room::apply` is the same handler a remote request reaches, so a
    /// local reader and a remote one cannot disagree about the mailbox.
    pub async fn local_room(&self, request: RoomRequest) -> Result<RoomResponse, String> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .clone()
            .try_send(Command::LocalRoom { request, reply: tx })
            .map_err(|e| e.to_string())?;
        rx.await.map_err(|e| e.to_string())?
    }

    /// Poll `room` on `peer` from a cursor.
    pub async fn lines(
        &self,
        peer: PeerId,
        addr: Multiaddr,
        room: String,
        since: u64,
    ) -> Result<RoomResponse, String> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .clone()
            .try_send(Command::Lines { peer, addr, room, since, reply: tx })
            .map_err(|e| e.to_string())?;
        rx.await.map_err(|e| e.to_string())?
    }

    /// Ask `peer` for a block over `addr` (a direct address, or a `/p2p-circuit`
    /// address through the relay). Returns the bytes only after they hash to
    /// `cid`, and stores them if they do.
    /// Hand `data` to `peer` as the block named by `cid`. The peer's store
    /// verifies the multihash, so this returns Ok only when the bytes are now
    /// on the far side under that name.
    pub async fn push(&self, peer: PeerId, addr: Multiaddr, cid: Cid, data: Vec<u8>) -> Result<(), String> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .clone()
            .try_send(Command::Push { peer, addr, cid, data, reply: tx })
            .map_err(|e| e.to_string())?;
        rx.await.map_err(|e| e.to_string())?
    }

    pub async fn fetch(&self, peer: PeerId, addr: Multiaddr, cid: Cid) -> Result<Vec<u8>, String> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .clone()
            .try_send(Command::Fetch { peer, addr, cid, reply: tx })
            .map_err(|e| e.to_string())?;
        rx.await.map_err(|e| e.to_string())?
    }

    /// Dial `addr` and wait until `peer` is connected.
    pub async fn connect(&self, peer: PeerId, addr: Multiaddr) -> Result<(), String> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .clone()
            .try_send(Command::Connect { peer, addr, reply: tx })
            .map_err(|e| e.to_string())?;
        rx.await.map_err(|e| e.to_string())?
    }
}

struct Pending {
    cid: Cid,
    reply: oneshot::Sender<Result<Vec<u8>, String>>,
}

type RoomReply = oneshot::Sender<Result<RoomResponse, String>>;
type PushReply = oneshot::Sender<Result<(), String>>;

/// Run the swarm until the command channel closes. Never returns early: a
/// node whose loop exits is a node whose listen addresses are dead while the
/// process still looks alive.
pub async fn run(
    swarm: Swarm<NodeBehaviour>,
    commands: mpsc::Receiver<Command>,
    store: Arc<dyn BlockStore>,
    rooms: Rooms,
) {
    let mut swarm = swarm;
    let mut commands = commands;
    let mut rooms = rooms;
    let mut status = Status {
        peer_id: swarm.local_peer_id().to_string(),
        ..Default::default()
    };
    let mut pending: HashMap<OutboundRequestId, Pending> = HashMap::new();
    // Dial-then-request: request-response will not queue a request for a peer
    // it has no connection to, so the interesting state is "dialling, with a
    // question waiting".
    let mut dialing: HashMap<PeerId, (Cid, oneshot::Sender<Result<Vec<u8>, String>>)> = HashMap::new();
    // The same dial-then-ask state for room traffic: a room request queued
    // behind a dial, so a caller never has to know whether the connection
    // already existed.
    let mut pending_rooms: HashMap<OutboundRequestId, RoomReply> = HashMap::new();
    let mut dialing_rooms: HashMap<PeerId, Vec<(RoomRequest, RoomReply)>> = HashMap::new();
    // And for a block we are *giving* rather than asking for. A push dials if
    // needed, then opens a `/kant/put/1` stream: the request/response path
    // cannot carry a large request through a circuit, so a push never uses it.
    let mut queued_puts: Vec<(PeerId, Cid, Vec<u8>, PushReply)> = Vec::new();
    let mut dialing_puts: HashMap<PeerId, Vec<(Cid, Vec<u8>, PushReply)>> = HashMap::new();
    let mut pending_connects: HashMap<PeerId, Vec<oneshot::Sender<Result<(), String>>>> =
        HashMap::new();

    let mut put_control = swarm.behaviour_mut().put.new_control();
    // `fuse()` because `select!` needs a `FusedFuture`, and `Next` is only one
    // when the stream it reads from is fused.
    let mut incoming_puts = put_control
        .accept(put::protocol())
        .expect("no other acceptor is registered for /kant/put/1")
        .fuse();
    // Pushes we started and puts we are serving finish here, in the same loop
    // that drives the swarm: a page has no spawner to rely on, and this keeps
    // the status counters in one place.
    let mut put_tasks: FuturesUnordered<PutTask> = FuturesUnordered::new();
    // An empty `FuturesUnordered` yields `None` immediately, which would make
    // its `select!` arm spin the loop. One future that never completes keeps
    // the arm pending when there is nothing to do.
    put_tasks.push(Box::pin(futures::future::pending()));

    loop {
        // Start the pushes the last iteration finished dialling for. Done here,
        // rather than inside a `select!` arm, so the task set is not borrowed
        // by an arm and by a branch body at the same time.
        for (peer, cid, data, reply) in queued_puts.drain(..) {
            start_put(&mut put_control, &mut put_tasks, peer, cid, data, reply);
        }
        futures::select! {
            event = swarm.select_next_some() => match event {
                SwarmEvent::Behaviour(NodeBehaviourEvent::Blocks(
                    libp2p::request_response::Event::Message { message, .. },
                )) => match message {
                    libp2p::request_response::Message::Request { request, channel, .. } => {
                        status.requests += 1;
                        let response = answer(&*store, &request);
                        if response.data.is_some() {
                            status.served += 1;
                        }
                        if swarm.behaviour_mut().blocks.send_response(channel, response).is_err() {
                            log::warn!("peer went away before the block could be sent");
                        }
                    }
                    libp2p::request_response::Message::Response { request_id, response } => {
                        if let Some(Pending { cid, reply }) = pending.remove(&request_id) {
                            match accept(&*store, &cid, response) {
                                Ok(bytes) => {
                                    status.received += 1;
                                    status.fetched_ok += 1;
                                    let _ = reply.send(Ok(bytes));
                                }
                                Err(e) => {
                                    status.fetched_fail += 1;
                                    let _ = reply.send(Err(e));
                                }
                            }
                        }
                    }
                },
                SwarmEvent::Behaviour(NodeBehaviourEvent::Blocks(
                    libp2p::request_response::Event::OutboundFailure { request_id, error, .. },
                )) => {
                    if let Some(Pending { reply, .. }) = pending.remove(&request_id) {
                        status.fetched_fail += 1;
                        let _ = reply.send(Err(format!("request failed: {error}")));
                    }
                }
                SwarmEvent::Behaviour(NodeBehaviourEvent::Rooms(
                    libp2p::request_response::Event::Message { message, .. },
                )) => match message {
                    libp2p::request_response::Message::Request { request, channel, .. } => {
                        let response = room::apply(&mut rooms, request);
                        status.posted += response.accepted as u64;
                        if swarm.behaviour_mut().rooms.send_response(channel, response).is_err() {
                            log::warn!("peer went away before the line could be sent");
                        }
                    }
                    libp2p::request_response::Message::Response { request_id, response } => {
                        if let Some(reply) = pending_rooms.remove(&request_id) {
                            let _ = reply.send(match response.error.clone() {
                                Some(e) => Err(format!("relay refused: {e}")),
                                None => Ok(response),
                            });
                        }
                    }
                },
                SwarmEvent::Behaviour(NodeBehaviourEvent::Rooms(
                    libp2p::request_response::Event::OutboundFailure { request_id, error, .. },
                )) => {
                    if let Some(reply) = pending_rooms.remove(&request_id) {
                        let _ = reply.send(Err(format!("room request failed: {error}")));
                    }
                }
                SwarmEvent::ConnectionEstablished { peer_id, num_established, .. } => {
                    status.connections = num_established.get();
                    for reply in pending_connects.remove(&peer_id).unwrap_or_default() {
                        let _ = reply.send(Ok(()));
                    }
                    if let Some((cid, reply)) = dialing.remove(&peer_id) {
                        let request = BlockRequest::get(&cid);
                        let id = swarm.behaviour_mut().blocks.send_request(&peer_id, request);
                        pending.insert(id, Pending { cid, reply });
                    }
                    for (request, reply) in dialing_rooms.remove(&peer_id).unwrap_or_default() {
                        let id = swarm.behaviour_mut().rooms.send_request(&peer_id, request);
                        pending_rooms.insert(id, reply);
                    }
                    queued_puts.extend(
                        dialing_puts
                            .remove(&peer_id)
                            .unwrap_or_default()
                            .into_iter()
                            .map(|(cid, data, reply)| (peer_id, cid, data, reply)),
                    );
                }
                SwarmEvent::ConnectionClosed { num_established, .. } => {
                    status.connections = num_established;
                }
                // Without this arm a failed circuit dial leaves the caller
                // waiting for its own timeout and hides the real reason
                // (a refused circuit, a dead relay, a typo'd peer id).
                SwarmEvent::OutgoingConnectionError { peer_id, error, .. } => {
                    status.last_error = Some(error.to_string());
                    if let Some(peer) = peer_id {
                        for reply in pending_connects.remove(&peer).unwrap_or_default() {
                            let _ = reply.send(Err(format!("dial {peer}: {error}")));
                        }
                        if let Some((_, reply)) = dialing.remove(&peer) {
                            status.fetched_fail += 1;
                            let _ = reply.send(Err(format!("dial {peer}: {error}")));
                        }
                        for (_, reply) in dialing_rooms.remove(&peer).unwrap_or_default() {
                            let _ = reply.send(Err(format!("dial {peer}: {error}")));
                        }
                        for (_, _, reply) in dialing_puts.remove(&peer).unwrap_or_default() {
                            let _ = reply.send(Err(format!("dial {peer}: {error}")));
                        }
                    }
                }
                SwarmEvent::NewListenAddr { address, .. } => {
                    status.listen_addrs.push(address.to_string());
                }
                SwarmEvent::ExpiredListenAddr { address, .. } => {
                    status.listen_addrs.retain(|a| a != &address.to_string());
                }
                _ => {}
            },
            incoming = incoming_puts.next() => {
                if let Some((peer, stream)) = incoming {
                    let store = store.clone();
                    put_tasks.push(Box::pin(async move {
                        let result = put::serve(stream, &*store).await;
                        if let Err(e) = &result {
                            log::warn!("/kant/put/1 from {peer}: {e}");
                        }
                        PutDone::Served(result)
                    }));
                }
            }
            done = put_tasks.select_next_some() => match done {
                // A put that was served counts as a request that was answered;
                // the block itself only counts when the store took it.
                PutDone::Served(Ok(stored)) => {
                    status.requests += 1;
                    status.received += stored as u64;
                }
                PutDone::Served(Err(e)) => {
                    status.requests += 1;
                    status.last_error = Some(e);
                }
                PutDone::Pushed => {}
            },
            command = commands.select_next_some() => match command {
                Command::Fetch { peer, addr, cid, reply } => {
                    if !swarm.is_connected(&peer) {
                        dialing.insert(peer, (cid, reply));
                        if let Err(e) = swarm.dial(DialOpts::from(addr)) {
                            if let Some((_, reply)) = dialing.remove(&peer) {
                                status.fetched_fail += 1;
                                let _ = reply.send(Err(format!("dial {peer}: {e}")));
                            }
                        }
                    } else {
                        let id = swarm
                            .behaviour_mut()
                            .blocks
                            .send_request(&peer, BlockRequest::get(&cid));
                        pending.insert(id, Pending { cid, reply });
                    }
                }
                Command::Push { peer, addr, cid, data, reply } => {
                    if swarm.is_connected(&peer) {
                        queued_puts.push((peer, cid, data, reply));
                    } else {
                        dialing_puts.entry(peer).or_default().push((cid, data, reply));
                        if let Err(e) = swarm.dial(DialOpts::from(addr)) {
                            for (_, _, reply) in dialing_puts.remove(&peer).unwrap_or_default() {
                                let _ = reply.send(Err(format!("dial {peer}: {e}")));
                            }
                        }
                    }
                }
                Command::Connect { peer, addr, reply } => {
                    if swarm.is_connected(&peer) {
                        let _ = reply.send(Ok(()));
                    } else {
                        pending_connects.entry(peer).or_default().push(reply);
                        if let Err(e) = swarm.dial(DialOpts::from(addr)) {
                            for reply in pending_connects.remove(&peer).unwrap_or_default() {
                                let _ = reply.send(Err(format!("dial {peer}: {e}")));
                            }
                        }
                    }
                }
                Command::Provide { cid, data, reply } => {
                    let result = store.put(&cid, &data);
                    if result.is_ok() {
                        status.received += 1;
                    }
                    let _ = reply.send(result);
                }
                Command::Post { peer, addr, room, lines, reply } => {
                    let request = RoomRequest::Post { room, lines };
                    send_room(&mut swarm, &peer, addr, request, reply, &mut pending_rooms, &mut dialing_rooms);
                }
                Command::Lines { peer, addr, room, since, reply } => {
                    status.polled += 1;
                    let request = RoomRequest::Fetch { room, since };
                    send_room(&mut swarm, &peer, addr, request, reply, &mut pending_rooms, &mut dialing_rooms);
                }
                Command::LocalRoom { request, reply } => {
                    // The same handler a remote peer's request reaches, so a
                    // local read and a remote read see one mailbox.
                    if let RoomRequest::Fetch { .. } = request {
                        status.polled += 1;
                    }
                    let _ = reply.send(Ok(room::apply(&mut rooms, request)));
                }
                Command::Status { reply } => {
                    status.blocks = store.len();
                    status.rooms = rooms.rooms();
                    status.room_lines = rooms.total_lines();
                    let _ = reply.send(status.clone());
                }
            },
        }
    }
}

/// Dial if needed, then ask: the same shape as the block path, kept separate
/// because the two protocols have different request and reply types.
fn send_room(
    swarm: &mut Swarm<NodeBehaviour>,
    peer: &PeerId,
    addr: Multiaddr,
    request: RoomRequest,
    reply: RoomReply,
    pending: &mut HashMap<OutboundRequestId, RoomReply>,
    dialing: &mut HashMap<PeerId, Vec<(RoomRequest, RoomReply)>>,
) {
    if swarm.is_connected(peer) {
        let id = swarm.behaviour_mut().rooms.send_request(peer, request);
        pending.insert(id, reply);
        return;
    }
    dialing.entry(*peer).or_default().push((request, reply));
    if let Err(e) = swarm.dial(DialOpts::from(addr)) {
        for (_, reply) in dialing.remove(peer).unwrap_or_default() {
            let _ = reply.send(Err(format!("dial {peer}: {e}")));
        }
    }
}

/// A put task. Native runs the driver on a spawned tokio task, so its futures
/// must be `Send`; a wasm future may borrow single-threaded JS objects and must
/// not be required to be.
#[cfg(not(target_arch = "wasm32"))]
type PutTask = Pin<Box<dyn Future<Output = PutDone> + Send>>;
#[cfg(target_arch = "wasm32")]
type PutTask = Pin<Box<dyn Future<Output = PutDone>>>;

/// What a finished put task means. Both kinds end in the same set, so one
/// `select!` arm can reap them.
enum PutDone {
    Pushed,
    Served(Result<bool, String>),
}

/// Open a `/kant/put/1` stream and hand the block over. Called only once the
/// connection exists: `open_stream` dials a peer it has no address for, and the
/// address we have is the circuit's.
fn start_put(
    control: &mut Control,
    tasks: &mut FuturesUnordered<PutTask>,
    peer: PeerId,
    cid: Cid,
    data: Vec<u8>,
    reply: PushReply,
) {
    let mut control = control.clone();
    tasks.push(Box::pin(async move {
        let name = cid.to_string();
        let result = match control.open_stream(peer, put::protocol()).await {
            Ok(stream) => put::push(stream, &name, &data).await,
            Err(e) => Err(format!("open /kant/put/1 to {peer}: {e}")),
        };
        let _ = reply.send(result);
        PutDone::Pushed
    }));
}

/// A clock and a sleep that exist on both targets. `std::time::Instant` panics
/// on wasm32-unknown-unknown, so a page uses `Date.now()` and yields to the
/// executor instead of sleeping on a timer it does not have.
#[cfg(not(target_arch = "wasm32"))]
fn now_ms() -> f64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as f64)
        .unwrap_or(0.0)
}

#[cfg(target_arch = "wasm32")]
fn now_ms() -> f64 {
    js_sys::Date::now()
}

#[cfg(not(target_arch = "wasm32"))]
async fn sleep_ms(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await;
}

/// A page has `setTimeout`; a microtask spin does not give the websocket
/// callbacks or the swarm task a turn, and the reservation then never lands
/// even though the socket is fine. So wait on a real timer when one exists,
/// and fall back to yielding when it does not (a Worker without timers).
#[cfg(target_arch = "wasm32")]
async fn sleep_ms(ms: u64) {
    use wasm_bindgen::JsCast;

    let global = js_sys::global();
    let set_timeout = js_sys::Reflect::get(&global, &wasm_bindgen::JsValue::from_str("setTimeout"))
        .ok()
        .filter(|f| f.is_function());
    let Some(_set_timeout) = set_timeout else {
        yield_once().await;
        return;
    };
    let promise = js_sys::Promise::new(&mut |resolve, _reject| {
        // Look the function up inside the closure: a `js_sys::Function` is not
        // `Clone`, and capturing it by move would consume it on the first call.
        let f: js_sys::Function = js_sys::Reflect::get(
            &global,
            &wasm_bindgen::JsValue::from_str("setTimeout"),
        )
        .expect("setTimeout exists: checked above")
        .unchecked_into();
        let _ = f.call2(&global, &resolve, &wasm_bindgen::JsValue::from_f64(ms as f64));
    });
    let _ = wasm_bindgen_futures::JsFuture::from(promise).await;
}

/// One real yield to the executor: completes only on the second poll, so the
/// swarm and the websocket callbacks get a turn. `futures::future::ready`
/// would spin and starve them.
async fn yield_once() {
    let mut yielded = false;
    futures::future::poll_fn(move |cx| {
        if yielded {
            std::task::Poll::Ready(())
        } else {
            yielded = true;
            cx.waker().wake_by_ref();
            std::task::Poll::Pending
        }
    })
    .await;
}

/// Answer from the local store, honestly: a peer that does not have the block
/// says so, and a CID that will not parse is an error, not a miss.
fn answer(store: &dyn BlockStore, request: &BlockRequest) -> BlockResponse {
    let cid = match store::parse_cid(&request.cid) {
        Ok(cid) => cid,
        Err(e) => return BlockResponse::failed(&request.cid, e),
    };
    // A push is a write, and the store is what decides: `put` verifies the
    // multihash, so bytes that do not hash to `cid` are refused here and never
    // reach the disk.
    if let Some(data) = &request.data {
        return match store.put(&cid, data) {
            Ok(()) => BlockResponse::stored(&request.cid),
            Err(e) => BlockResponse::failed(&request.cid, e),
        };
    }
    match store.get(&cid) {
        Some(data) => BlockResponse::have(&request.cid, data),
        None => BlockResponse::missing(&request.cid),
    }
}

/// Accept a response only if it is the block we asked for *and* it hashes to
/// the CID we asked for. A peer answering with the wrong bytes is exactly the
/// case the hash exists for.
fn accept(store: &dyn BlockStore, cid: &Cid, response: BlockResponse) -> Result<Vec<u8>, String> {
    if let Some(error) = response.error {
        return Err(error);
    }
    let data = response.data.ok_or_else(|| format!("peer does not have {cid}"))?;
    store::verify(cid, &data)?;
    store.put(cid, &data)?;
    Ok(data)
}

/// `<relay>/p2p/<relay id>` → `<relay>/p2p/<relay id>/p2p-circuit`, the address
/// a node listens on to be reachable through the relay.
pub fn circuit_listen_addr(relay: &Multiaddr) -> Multiaddr {
    let mut addr = relay.clone();
    addr.push(Protocol::P2pCircuit);
    addr
}

/// The address to dial a peer through the relay.
pub fn circuit_dial_addr(relay: &Multiaddr, target: PeerId) -> Multiaddr {
    let mut addr = circuit_listen_addr(relay);
    addr.push(Protocol::P2p(target));
    addr
}

/// A `/p2p/<id>` address is also the address of that peer, so this turns a
/// configured multiaddr into the id we must dial.
pub fn peer_of(addr: &Multiaddr) -> Option<PeerId> {
    addr.iter().find_map(|p| match p {
        Protocol::P2p(id) => Some(id),
        _ => None,
    })
}

pub fn protocol_name() -> &'static str {
    protocol::PROTOCOL
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::MemoryStore;

    fn cid_of(data: &[u8]) -> Cid {
        use sha2::Digest;
        let mh = cid::multihash::Multihash::wrap(0x12, &sha2::Sha256::digest(data)).unwrap();
        Cid::new_v1(0x55, mh)
    }

    #[test]
    fn answer_is_honest_about_a_miss_and_an_error() {
        let store = MemoryStore::new();
        let cid = cid_of(b"present");
        store.put(&cid, b"present").unwrap();

        let hit = answer(&store, &BlockRequest::get(&cid));
        assert_eq!(hit.data.unwrap(), b"present");

        let miss = answer(&store, &BlockRequest::get(&cid_of(b"absent")));
        assert!(miss.data.is_none());
        assert!(miss.error.is_none(), "a miss is not an error");

        let bad = answer(&store, &BlockRequest::get("not-a-cid"));
        assert!(bad.error.is_some());
    }

    #[test]
    fn accept_refuses_bytes_that_do_not_hash_to_the_cid() {
        let store = MemoryStore::new();
        let cid = cid_of(b"wanted");
        let lie = BlockResponse::have(&cid.to_string(), b"impostor".to_vec());
        let err = accept(&store, &cid, lie).unwrap_err();
        assert!(err.contains("does not hash"), "{err}");
        assert!(store.get(&cid).is_none(), "a refused block is not stored");
    }

    #[test]
    fn accept_stores_a_verified_block() {
        let store = MemoryStore::new();
        let cid = cid_of(b"real");
        let ok = BlockResponse::have(&cid.to_string(), b"real".to_vec());
        assert_eq!(accept(&store, &cid, ok).unwrap(), b"real");
        assert_eq!(store.get(&cid).unwrap(), b"real");
    }

    #[test]
    fn circuit_addresses_compose() {
        let relay: Multiaddr = "/ip4/127.0.0.1/tcp/4001".parse().unwrap();
        let peer = PeerId::random();
        let listen = circuit_listen_addr(&relay);
        assert!(listen.to_string().ends_with("/p2p-circuit"));
        let dial = circuit_dial_addr(&relay, peer);
        assert!(dial.to_string().ends_with(&format!("/p2p/{peer}")));
        assert_eq!(peer_of(&dial), Some(peer));
    }
}
