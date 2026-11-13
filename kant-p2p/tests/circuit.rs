//! End-to-end: two nodes that cannot see each other exchange a block through a
//! relay host, over a circuit reservation.
//!
//! This is the property the whole crate exists for. A browser and a Worker can
//! only dial, so the only way either can *be* a peer is a reservation on the
//! relay; if this test does not pass, neither of those can work.

use std::sync::Arc;
use std::time::Duration;

use cid::Cid;
use futures::channel::mpsc;
use futures::StreamExt;
use kant_p2p::native::{build_node, build_relay};
use kant_p2p::node::{self, circuit_dial_addr, circuit_listen_addr};
use kant_p2p::store::{verify, MemoryStore};
use kant_p2p::BlockStore;
use libp2p::identity::Keypair;
use libp2p::swarm::SwarmEvent;
use libp2p::{Multiaddr, PeerId};
use sha2::Digest;

fn labyrinth_rooms() -> kant_p2p::room::Rooms { kant_p2p::room::Rooms::new() }

fn cid_of(data: &[u8]) -> Cid {
    let mh = cid::multihash::Multihash::wrap(0x12, &sha2::Sha256::digest(data)).unwrap();
    Cid::new_v1(0x55, mh)
}

/// Start a relay on an ephemeral TCP port and return its dialable address
/// (`/ip4/127.0.0.1/tcp/<port>/p2p/<id>`).
async fn start_relay() -> Multiaddr {
    let key = Keypair::generate_ed25519();
    let peer = key.public().to_peer_id();
    let mut swarm = build_relay(key, true).await.expect("relay builds");
    swarm.listen_on("/ip4/127.0.0.1/tcp/0".parse().unwrap()).unwrap();
    let (mut tx, mut rx) = mpsc::channel(1);
    tokio::spawn(async move {
        loop {
            match swarm.select_next_some().await {
                SwarmEvent::NewListenAddr { address, .. } => {
                    // rust-libp2p treats a relay with no external address as
                    // disabled: it answers identify and refuses reservations.
                    swarm.add_external_address(address.clone());
                    let mut addr = address.clone();
                    addr.push(libp2p::multiaddr::Protocol::P2p(peer));
                    let _ = tx.try_send(addr);
                }
                SwarmEvent::Behaviour(_) => {}
                _ => {}
            }
        }
    });
    tokio::time::timeout(Duration::from_secs(10), rx.next())
        .await
        .expect("relay should bind")
        .expect("relay should report its address")
}

async fn wait_for_circuit(handle: &kant_p2p::NodeHandle) -> Vec<String> {
    for _ in 0..100 {
        let status = handle.status().await.unwrap();
        let circuit: Vec<String> = status
            .listen_addrs
            .into_iter()
            .filter(|a| a.contains("p2p-circuit"))
            .collect();
        if !circuit.is_empty() {
            return circuit;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("node never reserved a circuit slot on the relay");
}

#[tokio::test]
async fn block_crosses_the_relay_between_two_nodes() {
    let relay = start_relay().await;

    // The serving node holds one block and reserves a slot on the relay.
    let payload = b"a block that has to cross the relay\n";
    let cid = cid_of(payload);
    let server_store = Arc::new(MemoryStore::new());
    server_store.put(&cid, payload).unwrap();
    let server_key = Keypair::generate_ed25519();
    let server_peer = server_key.public().to_peer_id();
    let mut server_swarm = build_node(server_key, Some(relay.clone())).await.unwrap();
    server_swarm.listen_on("/ip4/127.0.0.1/tcp/0".parse().unwrap()).unwrap();
    let (server_tx, server_rx) = mpsc::channel(16);
    tokio::spawn(node::run(server_swarm, server_rx, server_store.clone(), labyrinth_rooms()));
    let server = kant_p2p::NodeHandle::new(server_tx, server_store, server_peer);
    wait_for_circuit(&server).await;

    // The client holds nothing, cannot dial the server directly (it has no
    // route to the server's TCP port in the browser sense), and goes through
    // the relay.
    let client_store = Arc::new(MemoryStore::new());
    let client_key = Keypair::generate_ed25519();
    let client_peer = client_key.public().to_peer_id();
    let client_swarm = build_node(client_key, Some(relay.clone())).await.unwrap();
    let (client_tx, client_rx) = mpsc::channel(16);
    tokio::spawn(node::run(client_swarm, client_rx, client_store.clone(), labyrinth_rooms()));
    let client = kant_p2p::NodeHandle::new(client_tx, client_store.clone(), client_peer);
    client
        .wait_for_circuit(Duration::from_secs(10))
        .await
        .expect("client should reserve a slot before dialing a circuit");

    let addr = circuit_dial_addr(&relay, server_peer);
    let bytes = tokio::time::timeout(Duration::from_secs(30), client.fetch(server_peer, addr, cid))
        .await
        .expect("fetch should not hang")
        .expect("server should answer with the block");
    assert_eq!(bytes, payload);
    verify(&cid, &bytes).expect("the fetched block must hash to the CID");
    assert_eq!(client_store.get(&cid).unwrap(), payload, "and be stored");

    // A block nobody has is a refusal, not a hang.
    let absent = cid_of(b"nobody has this");
    let miss = tokio::time::timeout(
        Duration::from_secs(30),
        client.fetch(server_peer, circuit_dial_addr(&relay, server_peer), absent),
    )
    .await
    .expect("a miss must not hang either")
    .unwrap_err();
    assert!(miss.contains("does not have"), "unexpected error: {miss}");
}

#[tokio::test]
async fn circuit_addresses_are_what_we_think() {
    let relay: Multiaddr = "/ip4/127.0.0.1/tcp/4001/p2p/12D3KooWCbbKrKzsKsdLYRKQh1doZCUiJMzXZYnZkJn3kUnsHthn"
        .parse()
        .unwrap();
    let peer = PeerId::random();
    let listen = circuit_listen_addr(&relay);
    let dial = circuit_dial_addr(&relay, peer);
    assert!(listen.to_string().contains("/p2p-circuit"));
    assert!(!listen.to_string().contains(&peer.to_string()));
    assert!(dial.to_string().ends_with(&format!("/p2p/{peer}")));
}

/// The same circuit, carrying a room instead of a block. This is the merged
/// path: the process that serves CIDs also runs the mailbox the browser client
/// posts to, so a page and a chroot server need one peer, not two.
#[tokio::test]
async fn room_lines_cross_the_relay_and_poll_losslessly() {
    use kant_p2p::wire::Msg;

    let relay = start_relay().await;

    let server_key = Keypair::generate_ed25519();
    let server_peer = server_key.public().to_peer_id();
    let mut server_swarm = build_node(server_key, Some(relay.clone())).await.unwrap();
    server_swarm.listen_on("/ip4/127.0.0.1/tcp/0".parse().unwrap()).unwrap();
    let server_store = Arc::new(MemoryStore::new());
    let (server_tx, server_rx) = mpsc::channel(16);
    tokio::spawn(node::run(
        server_swarm,
        server_rx,
        server_store.clone(),
        kant_p2p::room::Rooms::new(),
    ));
    let server = kant_p2p::NodeHandle::new(server_tx, server_store, server_peer);
    wait_for_circuit(&server).await;

    let client_key = Keypair::generate_ed25519();
    let client_peer = client_key.public().to_peer_id();
    let client_swarm = build_node(client_key, Some(relay.clone())).await.unwrap();
    let client_store = Arc::new(MemoryStore::new());
    let (client_tx, client_rx) = mpsc::channel(16);
    tokio::spawn(node::run(
        client_swarm,
        client_rx,
        client_store.clone(),
        kant_p2p::room::Rooms::new(),
    ));
    let client = kant_p2p::NodeHandle::new(client_tx, client_store, client_peer);
    client.wait_for_circuit(Duration::from_secs(10)).await.unwrap();

    let addr = circuit_dial_addr(&relay, server_peer);
    let one = Msg::new("room", "sender", 1, b"one".to_vec()).print();
    let two = Msg::new("room", "sender", 2, b"two".to_vec()).print();

    let posted = tokio::time::timeout(
        Duration::from_secs(30),
        client.post(server_peer, addr.clone(), "room".into(), vec![one.clone(), two.clone()]),
    )
    .await
    .expect("post should not hang")
    .expect("the mailbox should take the lines");
    assert_eq!(posted.accepted, 2);
    assert_eq!(posted.cursor, 2);

    let first = client
        .lines(server_peer, addr.clone(), "room".into(), 0)
        .await
        .expect("poll should answer");
    assert_eq!(first.lines, vec![one.clone(), two.clone()]);
    assert!(!first.truncated, "an unbounded mailbox loses nothing");

    let second = client
        .lines(server_peer, addr.clone(), "room".into(), first.cursor)
        .await
        .expect("poll should answer");
    assert!(second.lines.is_empty(), "a poll from the cursor has nothing to repeat");

    // The mailbox stores what it is handed. Only a reader can refuse: here the
    // same line with one byte of the body changed, witness untouched.
    let forged = one.replace("6f6e65", "74776f");
    client
        .post(server_peer, addr.clone(), "room".into(), vec![forged.clone()])
        .await
        .expect("the mailbox is not the judge");
    let third = client
        .lines(server_peer, addr.clone(), "room".into(), second.cursor)
        .await
        .expect("poll should answer");
    assert_eq!(third.lines, vec![forged.clone()]);
    assert!(Msg::parse(&third.lines[0]).is_err(), "the reader refuses it");
    assert!(Msg::parse(&one).is_ok(), "while the original still parses");
}
