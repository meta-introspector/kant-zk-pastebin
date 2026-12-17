//! Behaviour composition. A node is six things and nothing more: a relay client
//! (so it can be dialled through the relay), identify (so the far side sees a
//! name and protocol list instead of an anonymous socket), ping (so a dead peer
//! is noticed), the block protocol, the room mailbox, and the streamed put
//! protocol.
//!
//! A relay host is the same minus the block protocol plus the relay server.
//! It stores nothing and reads nothing: a relay that also served blocks would
//! be a chokepoint and a liability.

use libp2p::identity::Keypair;
use libp2p::swarm::NetworkBehaviour;
use libp2p::{identify, ping, relay};

use crate::{protocol, room};

pub const AGENT: &str = "kant-p2p/0.1.0";

#[derive(NetworkBehaviour)]
pub struct NodeBehaviour {
    pub relay_client: relay::client::Behaviour,
    pub identify: identify::Behaviour,
    pub ping: ping::Behaviour,
    pub blocks: protocol::Behaviour,
    /// The room mailbox. A node that serves blocks also carries the lines a
    /// browser client posts, so one process replaces the HTTP relay and the
    /// p2p node that used to sit beside it.
    pub rooms: room::Behaviour,
    /// Streamed puts. A block handed *to* a peer travels on its own stream: the
    /// request/response path half-closes before reading its answer, and a relay
    /// circuit closes the far side on that EOF, so a large request never gets
    /// its reply. See `put`.
    pub put: libp2p_stream::Behaviour,
}

#[derive(NetworkBehaviour)]
pub struct RelayBehaviour {
    pub relay: relay::Behaviour,
    pub relay_client: relay::client::Behaviour,
    pub identify: identify::Behaviour,
    pub ping: ping::Behaviour,
}

pub fn identify_for(key: &Keypair) -> identify::Behaviour {
    identify::Behaviour::new(identify::Config::new(AGENT.into(), key.public()))
}

pub fn ping_behaviour() -> ping::Behaviour {
    ping::Behaviour::new(ping::Config::new())
}
