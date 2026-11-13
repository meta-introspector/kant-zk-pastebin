//! Rust libp2p for the Kant pastebin.
//!
//! The HTTP node in `../src/ipfs*.rs` serves blocks to browsers and gateways.
//! This crate gives the same blocks a peer-to-peer path, so a chroot server, a
//! browser tab and a Cloudflare Worker can trade them without a public
//! address, a kubo daemon or a gateway in the middle.
//!
//! Shape of the thing:
//!
//! * [`store`] — flatfs on a server, memory in a page; every write is checked
//!   against its CID.
//! * [`protocol`] — one request/response: "the block for this CID".
//! * [`put`] — the same block handed the other way, on its own stream, because
//!   a request/response cannot carry a large *request* through a circuit.
//! * [`room`] — the append-only room mailbox the browser client already
//!   speaks, so relay lines and blocks share one process and one transport.
//! * [`wire`] — the envelope and `kzchat` format, byte-compatible with
//!   `web/kantzk.mjs` and `RequestProject/Kant/Relay.lean`.
//! * [`node`] — the swarm driver, runtime-agnostic, shared by native and wasm.
//! * [`native`] — tokio sockets, the relay server, and the identity file.
//! * `wasm_node` — the same swarm over a dial-only websocket (wasm32 only).
//!
//! Only reachability differs between the targets: a server listens on TCP and
//! websocket, a browser can only dial, so a browser is reachable solely through
//! a circuit reservation on the relay. The protocol above that is identical,
//! which is the reason a Worker and a chroot server can talk at all.

pub mod behaviour;
pub mod node;
pub mod protocol;
pub mod put;
pub mod room;
pub mod store;
pub mod wire;

#[cfg(not(target_arch = "wasm32"))]
pub mod native;

#[cfg(target_arch = "wasm32")]
pub mod wasm_node;

// Re-exported so a dependent crate (the wasm wrapper) can name Multiaddr,
// PeerId and Keypair without repeating the feature set, and without risking a
// second libp2p version in the same wasm module.
pub use libp2p;

pub use node::{NodeHandle, Status};
pub use store::{BlockStore, Flatfs, MemoryStore};

/// The protocol string peers negotiate. Exposed so a relay operator can see
/// what the node speaks without reading the source.
pub const PROTOCOL_NAME: &str = protocol::PROTOCOL;

/// The room protocol, next to the block protocol. A node serves both; an
/// operator reading `id` should not have to guess that.
pub const ROOM_PROTOCOL_NAME: &str = room::PROTOCOL;

/// The streamed put protocol. Separate from [`PROTOCOL_NAME`] because it
/// carries the block in a raw stream rather than inside a request.
pub const PUT_PROTOCOL_NAME: &str = put::PROTOCOL_NAME;
