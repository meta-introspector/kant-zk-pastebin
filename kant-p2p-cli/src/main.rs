//! `kant-p2p` — the three things a chroot server or the relay host does.
//!
//! ```text
//! kant-p2p id    --identity ID            what peer id this box *is*
//! kant-p2p relay --identity ID --listen … the relay host
//! kant-p2p node  --identity ID --listen … --relay R --store REPO
//! kant-p2p fetch --identity ID --relay R --peer P --cid C --store REPO
//! ```
//!
//! `node` serves blocks out of the same flatfs directory the pastebin serves
//! over HTTP, so the two paths never disagree about what a CID contains.
//! `fetch` is the one-shot used by CI: dial the peer, ask for one block, verify
//! it, store it, exit non-zero if any of that failed.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use kant_p2p::native::{load_identity, run_relay, start_node, NodeConfig};
use kant_p2p::node::{circuit_dial_addr, peer_of};
use kant_p2p::store::{parse_cid, BlockStore, Flatfs};
use libp2p::{Multiaddr, PeerId};

#[derive(Parser, Debug)]
#[command(name = "kant-p2p", version, about = "Kant pastebin libp2p node and relay")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Print this box's peer id and the addresses it would be reachable on.
    Id {
        #[arg(long, env = "KANT_P2P_IDENTITY", default_value = "/var/lib/kant-p2p/identity.key")]
        identity: PathBuf,
        #[arg(long, env = "KANT_P2P_RELAY")]
        relay: Option<String>,
        #[arg(long, default_value = "info")]
        log: String,
    },
    /// Run the relay host: reservation + circuit forwarding, stores nothing.
    Relay {
        #[arg(long, env = "KANT_P2P_IDENTITY", default_value = "/var/lib/kant-p2p/relay.key")]
        identity: PathBuf,
        /// Listen multiaddr, repeatable. TCP is for chroot servers, websocket
        /// for browsers and Workers (put nginx in front to terminate TLS).
        #[arg(long = "listen", required = true)]
        listen: Vec<String>,
        /// Address to advertise when listen is not the public one. A relay
        /// with no external address refuses every reservation, so omit this
        /// only when the listen addresses are the public ones.
        #[arg(long = "external")]
        external: Vec<String>,
        /// Outer relay to chain behind; this relay reserves a slot there so
        /// it is reachable through the outer relay as well.
        #[arg(long, env = "KANT_P2P_RELAY")]
        relay: Option<String>,
        /// Clear the per-IP reservation/circuit rate limiters. For a LAN
        /// relay or a test where every client shares one address.
        #[arg(long)]
        relaxed_limits: bool,
        #[arg(long, default_value = "info")]
        log: String,
    },
    /// Serve blocks from the pastebin store and answer peers.
    Node {
        #[arg(long, env = "KANT_P2P_IDENTITY", default_value = "/var/lib/kant-p2p/identity.key")]
        identity: PathBuf,
        #[arg(long = "listen")]
        listen: Vec<String>,
        /// Relay to reserve a circuit slot on; omit for a directly dialable
        /// node (a chroot server on the LAN, or a test).
        #[arg(long, env = "KANT_P2P_RELAY")]
        relay: Option<String>,
        /// flatfs repo; defaults to IPFS_PATH, then /mnt/data3/kant/ipfs.
        #[arg(long, env = "IPFS_PATH")]
        store: Option<PathBuf>,
        #[arg(long, default_value = "info")]
        log: String,
    },
    /// Fetch one block from a peer, verify it, store it, exit.
    Fetch {
        #[arg(long, env = "KANT_P2P_IDENTITY", default_value = "/var/lib/kant-p2p/identity.key")]
        identity: PathBuf,
        #[arg(long, env = "KANT_P2P_RELAY")]
        relay: Option<String>,
        /// Relay to reach through the previous hop first, repeatable: each
        /// value ends in that relay's peer id and is dialled before the next
        /// hop, so a chain of relays nests one inside the other.
        #[arg(long = "via")]
        via: Vec<String>,
        /// Direct address to dial instead of going through the relay.
        #[arg(long, conflicts_with = "relay")]
        addr: Option<String>,
        /// The peer to ask. With --relay this is reached over a circuit.
        #[arg(long)]
        peer: Option<String>,
        #[arg(long = "cid", required = true)]
        cids: Vec<String>,
        #[arg(long, env = "IPFS_PATH")]
        store: Option<PathBuf>,
        #[arg(long, default_value_t = 60)]
        timeout: u64,
        #[arg(long, default_value = "info")]
        log: String,
    },
    /// Give one block to a peer: it verifies the hash before writing, so a
    /// successful push means the bytes are in *that* store under that CID.
    Push {
        #[arg(long, env = "KANT_P2P_IDENTITY", default_value = "/var/lib/kant-p2p/identity.key")]
        identity: PathBuf,
        #[arg(long, env = "KANT_P2P_RELAY")]
        relay: Option<String>,
        #[arg(long, conflicts_with = "relay")]
        addr: Option<String>,
        #[arg(long)]
        peer: Option<String>,
        /// The file whose bytes are the block.
        #[arg(long)]
        file: PathBuf,
        #[arg(long = "cid", required = true)]
        cid: String,
        #[arg(long, default_value_t = 60)]
        timeout: u64,
        #[arg(long, default_value = "info")]
        log: String,
    },
    /// Post lines into a room on a peer. The mailbox stores them unparsed.
    Post {
        #[arg(long, env = "KANT_P2P_IDENTITY", default_value = "/var/lib/kant-p2p/identity.key")]
        identity: PathBuf,
        #[arg(long, env = "KANT_P2P_RELAY")]
        relay: Option<String>,
        #[arg(long, conflicts_with = "relay")]
        addr: Option<String>,
        #[arg(long)]
        peer: Option<String>,
        #[arg(long)]
        room: String,
        #[arg(long = "line", required = true)]
        lines: Vec<String>,
        #[arg(long, default_value_t = 30)]
        timeout: u64,
        #[arg(long, default_value = "info")]
        log: String,
    },
    /// Poll a room from a cursor and print the lines as JSON.
    Lines {
        #[arg(long, env = "KANT_P2P_IDENTITY", default_value = "/var/lib/kant-p2p/identity.key")]
        identity: PathBuf,
        #[arg(long, env = "KANT_P2P_RELAY")]
        relay: Option<String>,
        #[arg(long, conflicts_with = "relay")]
        addr: Option<String>,
        #[arg(long)]
        peer: Option<String>,
        #[arg(long)]
        room: String,
        #[arg(long, default_value_t = 0)]
        since: u64,
        #[arg(long, default_value_t = 30)]
        timeout: u64,
        #[arg(long, default_value = "info")]
        log: String,
    },
    /// Merge a feed of CIDs into the local store. Idempotent: a block already
    /// present is not fetched again, which is what makes re-running it free.
    Sync {
        #[arg(long, env = "KANT_P2P_IDENTITY", default_value = "/var/lib/kant-p2p/identity.key")]
        identity: PathBuf,
        #[arg(long, env = "KANT_P2P_RELAY")]
        relay: Option<String>,
        #[arg(long, conflicts_with = "relay")]
        addr: Option<String>,
        #[arg(long)]
        peer: Option<String>,
        #[arg(long = "cid", required = true)]
        cids: Vec<String>,
        #[arg(long, env = "IPFS_PATH")]
        store: Option<PathBuf>,
        #[arg(long, default_value_t = 60)]
        timeout: u64,
        #[arg(long, default_value = "info")]
        log: String,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Id { identity, relay, log } => {
            init_log(&log);
            let key = load_identity(&identity)?;
            let peer = key.public().to_peer_id();
            let circuit = match relay {
                Some(relay) => {
                    let relay = parse_addr(&relay)?;
                    require_peer(&relay)?;
                    Some(circuit_dial_addr(&relay, peer).to_string())
                }
                None => None,
            };
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "peer_id": peer.to_string(),
                    "identity": identity,
                    "circuit": circuit,
                    "protocols": [
                        kant_p2p::PROTOCOL_NAME,
                        kant_p2p::ROOM_PROTOCOL_NAME,
                        kant_p2p::PUT_PROTOCOL_NAME,
                    ],
                }))?
            );
            Ok(())
        }
        Command::Relay { identity, listen, relay, external, relaxed_limits, log } => {
            init_log(&log);
            let relay = relay.map(|r| parse_addr(&r)).transpose()?;
            if let Some(relay) = &relay {
                require_peer(relay)?;
            }
            run_relay(
                NodeConfig {
                    identity,
                    listen: parse_addrs(&listen)?,
                    relay,
                    external: parse_addrs(&external)?,
                },
                relaxed_limits,
            )
            .await
        }
        Command::Node { identity, listen, relay, store, log } => {
            init_log(&log);
            let store = Flatfs::open(store.unwrap_or_else(kant_p2p::store::repo_root))?;
            let relay = relay.map(|r| parse_addr(&r)).transpose()?;
            if let Some(relay) = &relay {
                require_peer(relay)?;
            }
            let handle = start_node(
                NodeConfig {
                    identity,
                    listen: parse_addrs(&listen)?,
                    relay: relay.clone(),
                    external: Vec::new(),
                },
                Arc::new(store),
            )
            .await?;
            let peer = handle.peer_id();
            println!(
                "{}",
                serde_json::json!({
                    "peer_id": peer.to_string(),
                    "circuit": relay.as_ref().map(|r| circuit_dial_addr(r, peer).to_string()),
                    "protocols": [
                        kant_p2p::PROTOCOL_NAME,
                        kant_p2p::ROOM_PROTOCOL_NAME,
                        kant_p2p::PUT_PROTOCOL_NAME,
                    ],
                })
            );
            let mut tick = tokio::time::interval(Duration::from_secs(60));
            loop {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {
                        log::info!("signal, leaving the swarm");
                        return Ok(());
                    }
                    _ = tick.tick() => {
                        if let Ok(status) = handle.status().await {
                            println!("{}", serde_json::json!({ "status": status }));
                        }
                    }
                }
            }
        }
        Command::Push { identity, relay, addr, peer, file, cid, timeout, log } => {
            init_log(&log);
            let handle = start_node(
                NodeConfig {
                    identity,
                    listen: Vec::new(),
                    relay: relay.as_ref().and_then(|r| parse_addr(r).ok()),
                    external: Vec::new(),
                },
                Arc::new(kant_p2p::MemoryStore::new()),
            )
            .await?;
            if relay.is_some() {
                handle.wait_for_circuit(Duration::from_secs(20)).await.map_err(anyhow::Error::msg)?;
            }
            let (target, dial) = target_of(addr, relay, peer)?;
            let data = std::fs::read(&file)?;
            let bytes = data.len();
            let cid = parse_cid(&cid).map_err(anyhow::Error::msg)?;
            let name = cid.to_string();
            let _ = timeout;
            handle.push(target, dial, cid, data).await.map_err(anyhow::Error::msg)?;
            println!("{}", serde_json::json!({ "pushed": name, "bytes": bytes }));
            Ok(())
        }
        Command::Fetch { identity, relay, via, addr, peer, cids, store, timeout, log } => {
            init_log(&log);
            let store = Flatfs::open(store.unwrap_or_else(kant_p2p::store::repo_root))?;
            let handle = start_node(
                NodeConfig {
                    identity,
                    listen: Vec::new(),
                    relay: relay.as_ref().and_then(|r| parse_addr(r).ok()),
                    external: Vec::new(),
                },
                Arc::new(store),
            )
            .await?;
            if relay.is_some() {
                // The reservation is made in the background; a circuit dial
                // before it lands fails inside the relay transport.
                handle.wait_for_circuit(Duration::from_secs(20)).await.map_err(anyhow::Error::msg)?;
            }
            for via in via {
                let via_addr = parse_addr(&via)?;
                let via_peer = peer_of(&via_addr)
                    .context("--via multiaddr must end in /p2p/<inner relay peer id>")?;
                tokio::time::timeout(
                    Duration::from_secs(20),
                    handle.connect(via_peer, via_addr),
                )
                .await
                .map_err(|_| anyhow::anyhow!("dial --via timed out after 20s"))?
                .map_err(anyhow::Error::msg)?;
            }

            let (target, dial) = target_of(addr, relay, peer)?;

            let failures = fetch_many(&handle, target, dial, &cids, timeout).await?;
            if failures > 0 {
                bail!("{failures} of {} block(s) not fetched", cids.len());
            }
            Ok(())
        }
        Command::Post { identity, relay, addr, peer, room, lines, timeout, log } => {
            init_log(&log);
            let (handle, _) = node_without_store(identity, relay.clone()).await?;
            let (target, dial) = target_of(addr, relay, peer)?;
            let result = tokio::time::timeout(
                Duration::from_secs(timeout),
                handle.post(target, dial, room.clone(), lines.clone()),
            )
            .await;
            match result {
                Ok(Ok(response)) => {
                    println!("{}", serde_json::json!({
                        "room": room, "accepted": response.accepted, "cursor": response.cursor,
                    }));
                    Ok(())
                }
                Ok(Err(e)) => bail!("{e}"),
                Err(_) => bail!("posting timed out after {timeout}s"),
            }
        }
        Command::Lines { identity, relay, addr, peer, room, since, timeout, log } => {
            init_log(&log);
            let (handle, _) = node_without_store(identity, relay.clone()).await?;
            let (target, dial) = target_of(addr, relay, peer)?;
            let result = tokio::time::timeout(
                Duration::from_secs(timeout),
                handle.lines(target, dial, room.clone(), since),
            )
            .await;
            match result {
                Ok(Ok(response)) => {
                    println!("{}", serde_json::json!({
                        "room": room, "cursor": response.cursor,
                        "truncated": response.truncated, "lines": response.lines,
                    }));
                    Ok(())
                }
                Ok(Err(e)) => bail!("{e}"),
                Err(_) => bail!("polling timed out after {timeout}s"),
            }
        }
        Command::Sync { identity, relay, addr, peer, cids, store, timeout, log } => {
            init_log(&log);
            let repo = Arc::new(Flatfs::open(store.unwrap_or_else(kant_p2p::store::repo_root))?);
            // A block already in the repo is reported and never asked for: a
            // feed re-run costs no dials, needs no peer, and cannot fail because
            // the peer is away or has dropped the block.
            let mut missing = Vec::new();
            for text in &cids {
                let cid = parse_cid(text).map_err(anyhow::Error::msg)?;
                match repo.get(&cid) {
                    Some(data) => println!("{}", serde_json::json!({
                        "cid": text, "bytes": data.len(), "stored": true, "local": true,
                    })),
                    None => missing.push(text.clone()),
                }
            }
            if missing.is_empty() {
                return Ok(());
            }
            let handle = start_node(
                NodeConfig {
                    identity,
                    listen: Vec::new(),
                    relay: relay.as_ref().and_then(|r| parse_addr(r).ok()),
                    external: Vec::new(),
                },
                repo.clone(),
            )
            .await?;
            if relay.is_some() {
                handle.wait_for_circuit(Duration::from_secs(20)).await.map_err(anyhow::Error::msg)?;
            }
            let (target, dial) = target_of(addr, relay, peer)?;
            let failures = fetch_many(&handle, target, dial, &missing, timeout).await?;
            if failures > 0 {
                bail!("{failures} of {} block(s) not merged", missing.len());
            }
            Ok(())
        }
    }
}

/// A node that only needs the swarm, not a block store: room traffic never
/// touches flatfs.
async fn node_without_store(
    identity: PathBuf,
    relay: Option<String>,
) -> Result<(kant_p2p::NodeHandle, ())> {
    let handle = start_node(
        NodeConfig {
            identity,
            listen: Vec::new(),
            relay: relay.as_ref().and_then(|r| parse_addr(r).ok()),
            external: Vec::new(),
        },
        Arc::new(kant_p2p::MemoryStore::new()),
    )
    .await?;
    if relay.is_some() {
        handle.wait_for_circuit(Duration::from_secs(20)).await.map_err(anyhow::Error::msg)?;
    }
    Ok((handle, ()))
}

/// The peer to talk to and the address to reach it on: a direct `--addr`, or a
/// circuit through `--relay`.
fn target_of(
    addr: Option<String>,
    relay: Option<String>,
    peer: Option<String>,
) -> Result<(PeerId, Multiaddr)> {
    match (addr, relay, peer) {
        (Some(addr), None, peer) => {
            let addr = parse_addr(&addr)?;
            let peer = match peer {
                Some(p) => parse_peer(&p)?,
                None => peer_of(&addr).context("--addr without /p2p/<peer id> needs --peer")?,
            };
            Ok((peer, addr))
        }
        (None, Some(relay), Some(peer)) => {
            let relay = parse_addr(&relay)?;
            require_peer(&relay)?;
            Ok((parse_peer(&peer)?, circuit_dial_addr(&relay, parse_peer(&peer)?)))
        }
        (None, None, _) => bail!("pass --relay <addr/p2p/id> or --addr <direct address>"),
        (None, Some(_), None) => bail!("--relay needs --peer <peer id>"),
        (Some(_), Some(_), _) => bail!("--addr and --relay are mutually exclusive"),
    }
}

/// Fetch and store each CID, one JSON line each. Returns how many failed.
async fn fetch_many(
    handle: &kant_p2p::NodeHandle,
    target: PeerId,
    dial: Multiaddr,
    cids: &[String],
    timeout: u64,
) -> Result<usize> {
    let mut failures = 0;
    for text in cids {
        let cid = parse_cid(text).map_err(anyhow::Error::msg)?;
        let result = tokio::time::timeout(
            Duration::from_secs(timeout),
            handle.fetch(target, dial.clone(), cid),
        )
        .await;
        let line = match result {
            Ok(Ok(data)) => serde_json::json!({
                "cid": text, "bytes": data.len(), "stored": true, "peer": target.to_string(),
            }),
            Ok(Err(e)) => {
                failures += 1;
                serde_json::json!({ "cid": text, "stored": false, "error": e })
            }
            Err(_) => {
                failures += 1;
                serde_json::json!({ "cid": text, "stored": false, "error": format!("timed out after {timeout}s") })
            }
        };
        println!("{line}");
    }
    Ok(failures)
}

fn parse_addr(text: &str) -> Result<Multiaddr> {
    text.parse().with_context(|| format!("not a multiaddr: {text}"))
}

fn parse_addrs(text: &[String]) -> Result<Vec<Multiaddr>> {
    text.iter().map(|t| parse_addr(t)).collect()
}

fn parse_peer(text: &str) -> Result<PeerId> {
    text.parse().with_context(|| format!("not a peer id: {text}"))
}

/// A relay address must name the relay: reservations and circuits are
/// addressed `<relay>/p2p/<relay id>`, and a bare `/ip4/…` leaves the client
/// guessing an identity that identify would only tell it after the fact.
fn require_peer(addr: &Multiaddr) -> Result<()> {
    if peer_of(addr).is_none() {
        bail!("relay address must end in /p2p/<relay peer id>: {addr}");
    }
    Ok(())
}

fn init_log(level: &str) {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or(level)).init();
    // libp2p logs through `tracing`; without a subscriber the handler warnings
    // that explain a failed circuit ("at capacity", "circuit denied") are
    // silently dropped, and a Canceled error is all the caller ever sees.
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(level));
    let _ = tracing_log::LogTracer::init();
    let _ = tracing_subscriber::fmt().with_env_filter(filter).with_target(true).try_init();
}
