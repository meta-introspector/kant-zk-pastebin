//! kant-ipfs — our own IPFS server in Rust.
//!
//! It keeps a persistent block repo, speaks bitswap and the IPFS Kademlia
//! DHT (provider records), and exposes a small HTTP gateway + RPC surface:
//!
//! - `GET  /ipfs/{cid}`                 raw block (local first, then bitswap)
//! - `PUT  /api/v0/block/put?arg={cid}` store raw block bytes, verify CID, pin, provide
//! - `GET  /api/v0/block/get?arg={cid}` raw block
//! - `POST /api/v0/pin/add?arg={cid}`   pin an existing local block and provide it
//! - `POST /api/v0/provide?arg={cid}`   publish a DHT provider record
//! - `GET  /api/v0/pins`                pinned CIDs
//! - `GET  /api/v0/id`                  peer id and listen/addrs
//! - `GET  /api/v0/providers?arg={cid}` DHT provider lookup
//!
//! It also speaks the pastebin node's `/api/ipfs/*` block API, so
//! `paste-publish --api http://127.0.0.1:8094` can store here directly:
//!
//! - `POST /api/ipfs/add`               store raw bytes as one CIDv1 raw block, pin, provide
//! - `GET  /api/ipfs/block/{cid}`       raw block
//! - `PUT  /api/ipfs/block/{cid}`       store a hash-verified block, provide
//! - `POST /api/ipfs/pin/{cid}`         pin an existing local block and provide it
//! - `GET  /api/ipfs/pins`              pinned CIDs

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use cid::Cid;
use futures::StreamExt;
use rust_ipfs::builder::DefaultIpfsBuilder as IpfsBuilder;
use rust_ipfs::p2p::MultiaddrExt;
use rust_ipfs::repo::{GCConfig, GCTrigger};
use rust_ipfs::{Block, Ipfs, Keypair, Multiaddr, PeerId};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const REPROVIDE_EVERY: Duration = Duration::from_secs(6 * 3600);

/// Peers that recently served a block over bitswap, newest first.
///
/// A file larger than one block is a merkle tree: ZOS-001.bin is 1000
/// one-MiB leaves, all held by the same peer. One DHT provider lookup takes
/// 15-25 s, so every leaf must ask the peer we already found, not the DHT
/// again.
static KNOWN_PROVIDERS: OnceLock<Mutex<Vec<PeerId>>> = OnceLock::new();

fn provider_slot() -> &'static Mutex<Vec<PeerId>> {
    KNOWN_PROVIDERS.get_or_init(|| Mutex::new(Vec::new()))
}

fn known_providers() -> Vec<PeerId> {
    provider_slot().lock().map(|v| v.clone()).unwrap_or_default()
}

fn remember_providers(peers: &[PeerId]) {
    if peers.is_empty() {
        return;
    }
    if let Ok(mut list) = provider_slot().lock() {
        for peer in peers.iter().rev() {
            list.retain(|p| p != peer);
            list.insert(0, *peer);
        }
        list.truncate(16);
    }
}

/// Addresses of provider peers we already found over the DHT, kept in memory
/// and in `<repo>/../known-peers.txt` (`<peer id> <multiaddr>` per line).
///
/// The vendored `find_peer` runs a Kademlia `get_closest_peers` query and
/// returns the addresses of every returned peer, so the provider's own
/// addresses are only in the result when the query happens to reach a peer
/// that knows it. Saving the addresses removes that DHT dependency for the
/// next block or restart.
static PEER_ADDRS: OnceLock<Mutex<HashMap<PeerId, Vec<Multiaddr>>>> = OnceLock::new();
static PEER_ADDRS_FILE: OnceLock<PathBuf> = OnceLock::new();

fn peer_addr_slot() -> &'static Mutex<HashMap<PeerId, Vec<Multiaddr>>> {
    PEER_ADDRS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn load_peer_addrs(path: &Path) {
    let _ = PEER_ADDRS_FILE.set(path.to_path_buf());
    let Ok(text) = std::fs::read_to_string(path) else {
        return;
    };
    if let Ok(mut map) = peer_addr_slot().lock() {
        for line in text.lines() {
            let mut parts = line.split_whitespace();
            let (Some(peer), Some(addr)) = (parts.next(), parts.next()) else {
                continue;
            };
            let (Ok(peer), Ok(addr)) = (peer.parse::<PeerId>(), addr.parse::<Multiaddr>()) else {
                continue;
            };
            let list = map.entry(peer).or_default();
            if !list.contains(&addr) {
                list.push(addr);
            }
        }
    }
}

fn cached_peer_addrs(peer: PeerId) -> Vec<Multiaddr> {
    peer_addr_slot()
        .lock()
        .ok()
        .and_then(|map| map.get(&peer).cloned())
        .unwrap_or_default()
}

fn remember_peer_addrs(peer: PeerId, addrs: &[Multiaddr]) {
    if addrs.is_empty() {
        return;
    }
    let snapshot = {
        let Ok(mut map) = peer_addr_slot().lock() else {
            return;
        };
        let list = map.entry(peer).or_default();
        let mut added = false;
        for addr in addrs {
            if !list.contains(addr) {
                list.push(addr.clone());
                added = true;
            }
        }
        if !added {
            return;
        }
        let mut lines = String::new();
        for (peer, list) in map.iter() {
            for addr in list {
                lines.push_str(&format!("{peer} {addr}\n"));
            }
        }
        lines
    };
    if let Some(path) = PEER_ADDRS_FILE.get() {
        let _ = std::fs::write(path, snapshot);
    }
}

/// Serializes provider dials so two requests cannot race each other into
/// `PeerCondition::Disconnected` errors.
static DIAL_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();

fn dial_lock() -> &'static tokio::sync::Mutex<()> {
    DIAL_LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

async fn is_connected(ipfs: &Ipfs, peer: PeerId) -> bool {
    ipfs.connected()
        .await
        .map(|list| list.contains(&peer))
        .unwrap_or(false)
}

/// Make sure we are connected to `peer`, dialling the saved addresses (or the
/// DHT addresses when none are saved) by peer id.
async fn ensure_connected(ipfs: &Ipfs, peer: PeerId) -> bool {
    if is_connected(ipfs, peer).await {
        return true;
    }
    let _guard = dial_lock().lock().await;
    if is_connected(ipfs, peer).await {
        return true;
    }
    let mut addrs = cached_peer_addrs(peer);
    if addrs.is_empty() {
        // A DHT peer lookup fills the peer store with the addresses the
        // answering peers know for `peer`. The vendored find_peer flattens
        // every peer in the DHT answer: keep the addresses that end in this
        // peer id.
        for _ in 0..2 {
            match tokio::time::timeout(Duration::from_secs(20), ipfs.find_peer(peer)).await {
                Ok(Ok(list)) => {
                    addrs = list
                        .into_iter()
                        .filter(|addr| addr.peer_id() == Some(peer))
                        .collect();
                }
                Ok(Err(e)) => eprintln!("kant-ipfs: find_peer {peer} failed: {e}"),
                Err(_) => eprintln!("kant-ipfs: find_peer {peer} timed out"),
            }
            if !addrs.is_empty() {
                break;
            }
        }
    }
    if addrs.is_empty() {
        eprintln!("kant-ipfs: no address known for provider {peer}");
        return false;
    }
    eprintln!("kant-ipfs: {peer} has {} address(es)", addrs.len());
    remember_peer_addrs(peer, &addrs);
    // Dial by peer id with the addresses: a bare address from the DHT may
    // name a relay or another peer, and a connection to the wrong peer never
    // delivers the provider's blocks. Do not use add_peer here: the address
    // book starts its own dial and the second dial fails the condition.
    let opts = rust_ipfs::DialOpts::peer_id(peer)
        .addresses(addrs)
        .build();
    match tokio::time::timeout(Duration::from_secs(20), ipfs.connect(opts)).await {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => {
            if !is_connected(ipfs, peer).await {
                eprintln!("kant-ipfs: connect {peer} failed: {e}");
                return false;
            }
        }
        Err(_) => {
            if !is_connected(ipfs, peer).await {
                eprintln!("kant-ipfs: connect {peer} timed out");
                return false;
            }
        }
    }
    // The peer book records the connected addresses a moment after connect.
    for _ in 0..20 {
        if is_connected(ipfs, peer).await {
            eprintln!("kant-ipfs: connected to provider {peer}");
            if let Ok(peers) = ipfs.addrs().await {
                for (p, list) in peers {
                    if p == peer {
                        remember_peer_addrs(peer, &list);
                    }
                }
            }
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    eprintln!("kant-ipfs: dial {peer} returned but peer not connected");
    false
}

#[tokio::main]
async fn main() -> Result<()> {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("kant_ipfs=info,connexa=warn,libp2p_upnp=info")))
        .with_writer(std::io::stderr)
        .try_init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cmd = args.first().map(String::as_str).unwrap_or("run");
    if cmd == "-h" || cmd == "--help" || cmd == "help" {
        println!(
            "kant-ipfs run [--repo DIR] [--key FILE] [--api HOST:PORT] \
             [--tcp MULTIADDR] [--quic MULTIADDR] [--relay MULTIADDR]... \
             [--external MULTIADDR]... [--no-bootstrap]\n\n\
             Our own IPFS server: bitswap + Kademlia DHT + HTTP gateway. No kubo."
        );
        return Ok(());
    }
    if cmd != "run" {
        return Err(anyhow!("unknown command {cmd:?}; use: kant-ipfs run ..."));
    }

    let mut repo = PathBuf::from("/mnt/data3/kant/ipfs-server/repo");
    let mut key_path = PathBuf::from("/mnt/data3/kant/ipfs-server/identity.key");
    let mut api_addr = "127.0.0.1:8094".to_string();
    let mut tcp_addr = "/ip4/0.0.0.0/tcp/4002".to_string();
    let mut quic_addr = "/ip4/0.0.0.0/udp/4002/quic-v1".to_string();
    let mut bootstrap = true;
    let mut external_addrs: Vec<String> = Vec::new();
    let mut relay_addrs: Vec<String> = Vec::new();

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--repo" => {
                i += 1;
                repo = PathBuf::from(args.get(i).ok_or_else(|| anyhow!("--repo needs a value"))?);
            }
            "--key" => {
                i += 1;
                key_path = PathBuf::from(args.get(i).ok_or_else(|| anyhow!("--key needs a value"))?);
            }
            "--api" => {
                i += 1;
                api_addr = args.get(i).ok_or_else(|| anyhow!("--api needs a value"))?.clone();
            }
            "--tcp" => {
                i += 1;
                tcp_addr = args.get(i).ok_or_else(|| anyhow!("--tcp needs a value"))?.clone();
            }
            "--quic" => {
                i += 1;
                quic_addr = args.get(i).ok_or_else(|| anyhow!("--quic needs a value"))?.clone();
            }
            "--no-bootstrap" => bootstrap = false,
            "--relay" => {
                i += 1;
                relay_addrs.push(
                    args.get(i)
                        .ok_or_else(|| anyhow!("--relay needs a value"))?
                        .clone(),
                );
            }
            "--external" => {
                i += 1;
                external_addrs.push(
                    args.get(i)
                        .ok_or_else(|| anyhow!("--external needs a value"))?
                        .clone(),
                );
            }
            other => return Err(anyhow!("unknown argument {other:?}")),
        }
        i += 1;
    }

    let keypair = load_or_create_key(&key_path)?;
    let peer_id = keypair.public().to_peer_id();
    eprintln!("kant-ipfs: peer id {peer_id}");
    eprintln!("kant-ipfs: repo {}", repo.display());
    let peers_file = repo
        .parent()
        .map(|p| p.join("known-peers.txt"))
        .unwrap_or_else(|| PathBuf::from("known-peers.txt"));
    load_peer_addrs(&peers_file);

    let tcp_multi: Multiaddr = tcp_addr.parse().context("bad --tcp multiaddr")?;
    let quic_multi: Multiaddr = quic_addr.parse().context("bad --quic multiaddr")?;

    let builder = IpfsBuilder::with_keypair(&keypair)?
        .set_path(&repo)
        .with_default()
        .enable_tcp()
        .enable_quic()
        .enable_dns()
        .enable_websocket()
        .with_relay(true)
        .with_upnp()
        // Blocks fetched over bitswap are not pinned; without GC a 1 GiB file
        // leaves 1 GiB of cached leaves in the repo forever. Cleanup every
        // minute once unpinned blocks pass 512 MiB; pinned blocks stay.
        .with_gc(GCConfig {
            duration: Duration::from_secs(60),
            trigger: GCTrigger::At {
                size: 512 * 1024 * 1024,
            },
        })
        .add_listening_addr(tcp_multi.clone())
        .add_listening_addr(quic_multi.clone());

    let ipfs: Ipfs = builder.start().await.context("start IPFS node")?;
    eprintln!("kant-ipfs: started, api http://{api_addr}");

    // Circuit relay v2 client: reserve a slot on each relay so peers (public
    // gateways included) can dial us through <relay>/p2p-circuit.
    for a in &relay_addrs {
        let mut multi: Multiaddr = a.parse().with_context(|| format!("bad --relay multiaddr {a:?}"))?;
        // extract_peer_id pops /p2p/<relay>; the relay manager keys connections by
        // the address without that suffix, so store the stripped multiaddr.
        let relay_peer = multi
            .extract_peer_id()
            .ok_or_else(|| anyhow!("--relay multiaddr needs a /p2p/<peer id>: {a:?}"))?;
        ipfs.add_relay(relay_peer, multi)
            .await
            .with_context(|| format!("add relay {a:?}"))?;
        eprintln!("kant-ipfs: relay {relay_peer}");
        // enable_relay waits for a reply the vendored relay manager never sends,
        // so start the reservation in the background and watch for the circuit.
        let ipfs_r = ipfs.clone();
        tokio::spawn(async move {
            let _ = ipfs_r.enable_relay(relay_peer).await;
        });
    }
    if !relay_addrs.is_empty() {
        let ipfs_watch = ipfs.clone();
        tokio::spawn(async move {
            for _ in 0..30 {
                tokio::time::sleep(Duration::from_secs(2)).await;
                if let Ok(list) = ipfs_watch.list_relays(true).await {
                    if !list.is_empty() {
                        eprintln!("kant-ipfs: active relay(s): {list:?}");
                        return;
                    }
                }
            }
            eprintln!("kant-ipfs: relay reservation not confirmed yet");
        });
    }

    for a in &external_addrs {
        let multi: Multiaddr = a.parse().with_context(|| format!("bad --external multiaddr {a:?}"))?;
        ipfs.add_external_address(multi.clone()).await?;
        eprintln!("kant-ipfs: external address {multi}");
    }

    // Small HTTP gateway + RPC first, so it is up before slow DHT work.
    let listener = TcpListener::bind(&api_addr)
        .await
        .with_context(|| format!("bind HTTP API {api_addr}"))?;
    eprintln!("kant-ipfs: HTTP API on {api_addr}");

    match ipfs.identity(None).await {
        Ok(info) => {
            for a in &info.listen_addrs {
                eprintln!("kant-ipfs: listen {a}");
            }
        }
        Err(e) => eprintln!("kant-ipfs: identity error: {e}"),
    }

    // Join the public DHT in the background. Publish provider records as soon
    // as the bootstrap peers are dialled, and again after the full bootstrap.
    {
        let ipfs = ipfs.clone();
        let bootstrap = bootstrap;
        tokio::spawn(async move {
            if bootstrap {
                match ipfs.default_bootstrap().await {
                    Ok(addrs) => eprintln!("kant-ipfs: added {} bootstrap peer(s)", addrs.len()),
                    Err(e) => eprintln!("kant-ipfs: default_bootstrap error: {e}"),
                }
                provide_all_once(&ipfs).await;
                match tokio::time::timeout(Duration::from_secs(60), ipfs.bootstrap()).await {
                    Ok(Ok(())) => eprintln!("kant-ipfs: DHT bootstrap complete"),
                    Ok(Err(e)) => eprintln!("kant-ipfs: DHT bootstrap error: {e}"),
                    Err(_) => eprintln!("kant-ipfs: DHT bootstrap timeout (continuing)"),
                }
                provide_all_once(&ipfs).await;
            } else {
                provide_all_once(&ipfs).await;
            }
        });
    }

    // Also a re-provide timer (DHT provider records expire after 24h).
    {
        let ipfs_timer = ipfs.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(REPROVIDE_EVERY);
            tick.tick().await;
            loop {
                tick.tick().await;
                provide_all_once(&ipfs_timer).await;
            }
        });
    }

    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                eprintln!("kant-ipfs: shutting down");
                let _ = ipfs.exit_daemon().await;
                break;
            }
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _peer)) => {
                        let ipfs = ipfs.clone();
                        tokio::spawn(async move {
                            if let Err(e) = handle_conn(stream, ipfs).await {
                                eprintln!("kant-ipfs: http error: {e}");
                            }
                        });
                    }
                    Err(e) => eprintln!("kant-ipfs: accept error: {e}"),
                }
            }
        }
    }
    Ok(())
}

fn load_or_create_key(path: &Path) -> Result<Keypair> {
    if path.exists() {
        let bytes = std::fs::read(path)?;
        let kp = Keypair::from_protobuf_encoding(&bytes)
            .map_err(|e| anyhow!("read key {}: {e}", path.display()))?;
        return Ok(kp);
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let kp = Keypair::generate_ed25519();
    let bytes = kp
        .to_protobuf_encoding()
        .map_err(|e| anyhow!("encode key: {e}"))?;
    std::fs::write(path, &bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(kp)
}

async fn provide_all_once(ipfs: &Ipfs) {
    let mut stream = ipfs.list_pins(None).await;
    let mut cids = Vec::new();
    while let Some(item) = stream.next().await {
        if let Ok((cid, _mode)) = item {
            cids.push(cid);
        }
    }
    for cid in cids {
        match ipfs.provide(cid).await {
            Ok(()) => eprintln!("kant-ipfs: provided {cid}"),
            Err(e) => eprintln!("kant-ipfs: provide {cid} error: {e}"),
        }
    }
}

fn spawn_provide_all(ipfs: Ipfs, why: &'static str) {
    tokio::spawn(async move {
        eprintln!("kant-ipfs: providing pinned blocks ({why})");
        provide_all_once(&ipfs).await;
    });
}

fn spawn_provide_one(ipfs: Ipfs, cid: Cid) {
    tokio::spawn(async move {
        match ipfs.provide(cid).await {
            Ok(()) => eprintln!("kant-ipfs: provided {cid}"),
            Err(e) => eprintln!("kant-ipfs: provide {cid} error: {e}"),
        }
    });
}

struct Request {
    method: String,
    path: String,
    query: HashMap<String, String>,
    body: Vec<u8>,
}

async fn handle_conn(mut stream: TcpStream, ipfs: Ipfs) -> Result<()> {
    let mut buf = Vec::with_capacity(8192);
    let mut tmp = [0u8; 8192];
    let header_end;
    loop {
        let n = tokio::time::timeout(Duration::from_secs(30), stream.read(&mut tmp)).await??;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = find_header_end(&buf) {
            header_end = pos;
            break;
        }
        if buf.len() > 64 * 1024 {
            return Ok(());
        }
    }
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head.split("\r\n");
    let first = lines.next().unwrap_or_default();
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let target = parts.next().unwrap_or_default().to_string();
    let mut content_length = 0usize;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                content_length = v.trim().parse().unwrap_or(0);
            }
        }
    }
    if content_length > 64 * 1024 * 1024 {
        write_json(&mut stream, 413, "{\"error\":\"body too large\"}").await?;
        return Ok(());
    }
    let body_start = header_end + 4;
    let mut body = buf[body_start..].to_vec();
    while body.len() < content_length {
        let n = tokio::time::timeout(Duration::from_secs(60), stream.read(&mut tmp)).await??;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&tmp[..n]);
    }
    body.truncate(content_length);

    let (raw_path, query_str) = match target.split_once('?') {
        Some((p, q)) => (p, q),
        None => (target.as_str(), ""),
    };
    let mut query = HashMap::new();
    for pair in query_str.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            query.insert(percent_decode(k), percent_decode(v));
        }
    }
    let req = Request {
        method,
        path: raw_path.to_string(),
        query,
        body,
    };
    let _ = url_decode_path(&req.path);
    dispatch(&mut stream, &ipfs, req).await
}

/// Fetch one block: local repo first, then the CID's DHT providers.
///
/// The vendored rust-ipfs does not turn a bitswap want into a Kademlia
/// provider lookup, so `get_block` alone only asks connected peers and times
/// out for a CID held by a peer we are not connected to. Ask the DHT for the
/// providers, learn and dial their addresses (circuit addresses included),
/// then ask bitswap with those providers.
async fn fetch_block(ipfs: &Ipfs, cid: Cid) -> Result<Block, String> {
    fetch_block_with_providers(ipfs, cid).await.map(|(block, _)| block)
}

/// Like [`fetch_block`], and also return the peers that hold the block so a
/// caller walking a merkle tree (`cat`) can ask those peers for the leaves.
async fn fetch_block_with_providers(
    ipfs: &Ipfs,
    cid: Cid,
) -> Result<(Block, Vec<PeerId>), String> {
    if let Ok(Some(block)) = ipfs.repo().get_block_now(cid).await {
        return Ok((block, known_providers()));
    }

    // Providers learned from an earlier block are tried first, with a short
    // budget: a leaf of a file on the same peer must not cost another DHT
    // lookup.
    let known = known_providers();
    if !known.is_empty() {
        // Bitswap only sends wants to connected providers; a remembered peer
        // that is no longer connected would just wait out the timeout, so
        // reconnect to the first saved peers before giving up on them.
        let mut connected = ipfs.connected().await.unwrap_or_default();
        let mut live: Vec<PeerId> = known
            .iter()
            .copied()
            .filter(|peer| connected.contains(peer))
            .collect();
        if live.is_empty() {
            for peer in known.iter().take(2) {
                if ensure_connected(ipfs, *peer).await {
                    connected = ipfs.connected().await.unwrap_or_default();
                    live = known
                        .iter()
                        .copied()
                        .filter(|p| connected.contains(p))
                        .collect();
                    if !live.is_empty() {
                        break;
                    }
                }
            }
        }
        if !live.is_empty() {
            match tokio::time::timeout(
                Duration::from_secs(30),
                ipfs.get_block(cid).providers(&live),
            )
            .await
            {
                Ok(Ok(block)) => return Ok((block, live)),
                Ok(Err(e)) => eprintln!("kant-ipfs: known providers failed for {cid}: {e}"),
                Err(_) => eprintln!("kant-ipfs: known providers timed out for {cid}"),
            }
        }
    }

    let mut providers = find_providers(ipfs, cid).await;
    if providers.is_empty() {
        // A provider record can be missing for a block a known provider holds
        // (bitswap serves the whole DAG from one peer); fall back to the peers
        // already learned and still connected.
        let connected = ipfs.connected().await.unwrap_or_default();
        providers = known_providers()
            .into_iter()
            .filter(|peer| connected.contains(peer))
            .collect();
    }
    let block = if providers.is_empty() {
        ipfs.get_block(cid)
    } else {
        ipfs.get_block(cid).providers(&providers)
    };
    match tokio::time::timeout(Duration::from_secs(60), block).await {
        Ok(Ok(b)) => Ok((b, providers)),
        Ok(Err(e)) => Err(format!("fetch {cid}: {e}")),
        Err(_) => Err(format!("timeout fetching {cid}")),
    }
}

/// Ask the DHT for the CID's providers, dial them, and remember them.
async fn find_providers(ipfs: &Ipfs, cid: Cid) -> Vec<PeerId> {
    let mut providers: Vec<PeerId> = Vec::new();
    match tokio::time::timeout(Duration::from_secs(20), async {
        let mut stream = ipfs.get_providers(cid).await?;
        while let Some(item) = stream.next().await {
            if let Ok(set) = item {
                for peer in set {
                    if !providers.contains(&peer) {
                        providers.push(peer);
                    }
                }
            }
        }
        Ok::<(), anyhow::Error>(())
    })
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(e)) => eprintln!("kant-ipfs: provider lookup for {cid} failed: {e}"),
        Err(_) => eprintln!("kant-ipfs: provider lookup for {cid} timed out"),
    }
    eprintln!("kant-ipfs: {cid} has {} provider(s)", providers.len());

    let connected = ipfs.connected().await.unwrap_or_default();
    for peer in providers.iter().take(8) {
        if connected.contains(peer) {
            continue;
        }
        ensure_connected(ipfs, *peer).await;
    }
    remember_providers(&providers);
    providers
}

async fn dispatch(stream: &mut TcpStream, ipfs: &Ipfs, req: Request) -> Result<()> {
    let path = req.path.as_str();
    let arg = req.query.get("arg").cloned().unwrap_or_default();

    if req.method == "GET" && path.starts_with("/ipfs/") {
        let rest = &path["/ipfs/".len()..];
        let cid_str = rest.split('/').next().unwrap_or_default();
        let cid = match cid_str.parse::<Cid>() {
            Ok(c) => c,
            Err(e) => return write_json(stream, 400, &format!("{{\"error\":\"bad cid: {e}\"}}")).await,
        };
        let block = match fetch_block(ipfs, cid).await {
            Ok(b) => b,
            Err(e) => return write_json(stream, 404, &format!("{{\"error\":\"{e}\"}}")).await,
        };
        return write_bytes(stream, 200, "application/octet-stream", block.data()).await;
    }

    // Pastebin-compatible block API: one file is one CIDv1 raw block.
    if req.method == "POST" && path == "/api/ipfs/add" {
        if req.body.is_empty() {
            return write_json(stream, 400, "{\"error\":\"body is empty\"}").await;
        }
        let cid = cid_from_bytes(&req.body)?;
        let block = match Block::new(cid, req.body.clone()) {
            Ok(b) => b,
            Err(e) => return write_json(stream, 400, &format!("{{\"error\":\"block hash mismatch: {e}\"}}")).await,
        };
        ipfs.put_block(&block).await?;
        ipfs.insert_pin(cid).await?;
        spawn_provide_one(ipfs.clone(), cid);
        let body = serde_json::json!({"cid": cid.to_string(), "bytes": req.body.len()});
        return write_json(stream, 200, &body.to_string()).await;
    }
    if path.starts_with("/api/ipfs/block/") {
        let cid_str = &path["/api/ipfs/block/".len()..];
        if req.method == "GET" {
            let cid = parse_cid(cid_str)?;
            let block = match fetch_block(ipfs, cid).await {
                Ok(b) => b,
                Err(e) => return write_json(stream, 404, &format!("{{\"error\":\"{e}\"}}")).await,
            };
            return write_bytes(stream, 200, "application/vnd.ipld.raw", block.data()).await;
        }
        if req.method == "PUT" || req.method == "POST" {
            let cid = parse_cid(cid_str)?;
            let block = match Block::new(cid, req.body.clone()) {
                Ok(b) => b,
                Err(e) => return write_json(stream, 400, &format!("{{\"error\":\"block hash mismatch: {e}\"}}")).await,
            };
            ipfs.put_block(&block).await?;
            spawn_provide_one(ipfs.clone(), cid);
            let body = serde_json::json!({"stored": true, "cid": cid.to_string(), "bytes": req.body.len()});
            return write_json(stream, 200, &body.to_string()).await;
        }
    }
    if req.method == "POST" && path.starts_with("/api/ipfs/pin/") {
        let cid = parse_cid(&path["/api/ipfs/pin/".len()..])?;
        match ipfs.get_block(cid).await {
            Ok(_) => {}
            Err(e) => return write_json(stream, 404, &format!("{{\"error\":\"{e}\"}}")).await,
        }
        ipfs.insert_pin(cid).await?;
        spawn_provide_one(ipfs.clone(), cid);
        return write_json(stream, 200, &format!("{{\"pinned\":true,\"cid\":\"{cid}\"}}")).await;
    }
    if req.method == "GET" && path == "/api/ipfs/pins" {
        let mut stream_pins = ipfs.list_pins(None).await;
        let mut cids = Vec::new();
        while let Some(item) = stream_pins.next().await {
            if let Ok((cid, _)) = item {
                cids.push(cid.to_string());
            }
        }
        let body = serde_json::json!({"count": cids.len(), "pins": cids});
        return write_json(stream, 200, &body.to_string()).await;
    }

    match (req.method.as_str(), path) {
        ("GET", "/api/v0/id") => {
            let info = ipfs.identity(None).await?;
            let addrs: Vec<String> = info.listen_addrs.iter().map(|a| a.to_string()).collect();
            let mut learned = Vec::new();
            if let Ok(peers) = ipfs.addrs().await {
                for (_p, list) in peers {
                    for a in list {
                        learned.push(a.to_string());
                    }
                }
            }
            let body = serde_json::json!({
                "ID": info.peer_id.to_string(),
                "AgentVersion": info.agent_version,
                "ProtocolVersion": info.protocol_version,
                "ListenAddrs": addrs,
                "Addresses": learned,
            });
            write_json(stream, 200, &body.to_string()).await
        }
        ("GET", "/api/v0/block/get") => {
            let cid = parse_cid(&arg)?;
            let block = match fetch_block(ipfs, cid).await {
                Ok(b) => b,
                Err(e) => return write_json(stream, 404, &format!("{{\"error\":\"{e}\"}}")).await,
            };
            write_bytes(stream, 200, "application/octet-stream", block.data()).await
        }
        ("PUT", "/api/v0/block/put") | ("POST", "/api/v0/block/put") => {
            let cid = parse_cid(&arg)?;
            let block = match Block::new(cid, req.body.clone()) {
                Ok(b) => b,
                Err(e) => {
                    return write_json(stream, 400, &format!("{{\"error\":\"block hash mismatch: {e}\"}}")).await
                }
            };
            ipfs.put_block(&block).await?;
            ipfs.insert_pin(cid).await?;
            spawn_provide_one(ipfs.clone(), cid);
            let body = serde_json::json!({"cid": cid.to_string(), "bytes": req.body.len(), "pinned": true});
            write_json(stream, 200, &body.to_string()).await
        }
        ("POST", "/api/v0/pin/add") => {
            let cid = parse_cid(&arg)?;
            match ipfs.get_block(cid).await {
                Ok(_) => {}
                Err(e) => return write_json(stream, 404, &format!("{{\"error\":\"{e}\"}}")).await,
            }
            ipfs.insert_pin(cid).await?;
            spawn_provide_one(ipfs.clone(), cid);
            write_json(stream, 200, &format!("{{\"cid\":\"{cid}\",\"pinned\":true}}")).await
        }
        ("POST", "/api/v0/provide") => {
            let cid = parse_cid(&arg)?;
            match ipfs.provide(cid).await {
                Ok(()) => write_json(stream, 200, &format!("{{\"cid\":\"{cid}\",\"provided\":true}}")).await,
                Err(e) => write_json(stream, 500, &format!("{{\"error\":\"{e}\"}}")).await,
            }
        }
        ("GET", "/api/v0/pins") => {
            let mut stream_pins = ipfs.list_pins(None).await;
            let mut cids = Vec::new();
            while let Some(item) = stream_pins.next().await {
                if let Ok((cid, _)) = item {
                    cids.push(cid.to_string());
                }
            }
            let body = serde_json::json!({"pins": cids});
            write_json(stream, 200, &body.to_string()).await
        }
        ("GET", "/api/v0/cat") | ("POST", "/api/v0/cat") => {
            let cid = parse_cid(&arg)?;
            // The root block is fetched before the header is sent, so an
            // unknown CID still answers 404 JSON.
            match fetch_block_with_providers(ipfs, cid).await {
                Ok(_) => {}
                Err(e) => return write_json(stream, 404, &format!("{{\"error\":\"{e}\"}}")).await,
            };
            // Stream the file as it is assembled: a 1000 MiB file cannot be
            // buffered in memory, and the reader wants progress as it arrives.
            // Without Content-Length the body ends when this connection closes.
            let head = "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nConnection: close\r\nAccess-Control-Allow-Origin: *\r\n\r\n";
            stream.write_all(head.as_bytes()).await?;
            stream.flush().await?;
            let mut total: u64 = 0;
            let result = stream_unixfs(ipfs, cid, stream, &mut total).await;
            stream.flush().await?;
            match result {
                Ok(()) => eprintln!("kant-ipfs: cat {cid} sent {total} bytes"),
                Err(e) => eprintln!("kant-ipfs: cat {cid} stopped after {total} bytes: {e}"),
            }
            Ok(())
        }
        ("GET", "/api/v0/providers") => {
            let cid = parse_cid(&arg)?;
            match ipfs.get_providers(cid).await {
                Ok(mut providers) => {
                    let mut peers = Vec::new();
                    while let Some(item) = providers.next().await {
                        if let Ok(set) = item {
                            for p in set {
                                peers.push(p.to_string());
                            }
                        }
                    }
                    let body = serde_json::json!({"cid": cid.to_string(), "providers": peers});
                    write_json(stream, 200, &body.to_string()).await
                }
                Err(e) => write_json(stream, 500, &format!("{{\"error\":\"{e}\"}}")).await,
            }
        }
        ("GET", "/health") => write_json(stream, 200, "{\"ok\":true}").await,
        _ => write_json(stream, 404, "{\"error\":\"not found\"}").await,
    }
}

/// Stream the UnixFS file rooted at `root` to `stream`, one block at a time.
///
/// The vendored `cat_unixfs` hangs forever when a bitswap want times out (its
/// cancel event is never delivered to the waiting block request), and its
/// leaves bypass the provider lookup in [`fetch_block_with_providers`]. This
/// walk fetches every block through that function instead: each fetch has a
/// hard timeout, tries the known providers first, and falls back to a DHT
/// lookup. A raw leaf (0x55) is its own content; a dag-pb link node (0x70)
/// yields any inline UnixFS content and then its children in link order.
async fn stream_unixfs(
    ipfs: &Ipfs,
    root: Cid,
    stream: &mut TcpStream,
    total: &mut u64,
) -> Result<(), String> {
    if known_providers().is_empty() {
        // Provider records are missing for many blocks (leaves and some child
        // roots), but the root's record is there: seed the known providers
        // from the root before walking.
        let _ = find_providers(ipfs, root).await;
    }
    let mut stack: Vec<Cid> = vec![root];
    let mut budget: usize = 100_000;
    while let Some(cid) = stack.pop() {
        if budget == 0 {
            return Err("walk budget exhausted (cycled tree?)".to_string());
        }
        budget -= 1;
        let (block, _found) = fetch_block_with_providers(ipfs, cid).await?;
        let data = block.data();
        match cid.codec() {
            0x55 => {
                stream
                    .write_all(data)
                    .await
                    .map_err(|e| format!("write: {e}"))?;
                *total += data.len() as u64;
            }
            0x70 => {
                let (inline, links) = dag_pb_split(data)?;
                if !inline.is_empty() {
                    stream
                        .write_all(inline)
                        .await
                        .map_err(|e| format!("write: {e}"))?;
                    *total += inline.len() as u64;
                }
                // Reversed so the first link is popped first and the stream
                // follows the file order; children are fetched lazily.
                for link in links.into_iter().rev() {
                    stack.push(link);
                }
            }
            _ => {
                stream
                    .write_all(data)
                    .await
                    .map_err(|e| format!("write: {e}"))?;
                *total += data.len() as u64;
            }
        }
    }
    Ok(())
}

/// Split a dag-pb node into its inline UnixFS content and its child CIDs.
///
/// dag-pb field 1 is the UnixFS `Data` message; its field 2 is inline content.
/// dag-pb field 2 is a link; its field 1 is the child CID bytes.
fn dag_pb_split(data: &[u8]) -> Result<(&[u8], Vec<Cid>), String> {
    let mut inline: &[u8] = &[];
    let mut links: Vec<Cid> = Vec::new();
    let mut at = 0usize;
    while at < data.len() {
        let (key, next) = pb_varint(data, at).ok_or("bad dag-pb key")?;
        at = next;
        match key & 7 {
            0 => {
                at = pb_varint(data, at).ok_or("bad dag-pb varint")?.1;
            }
            1 => {
                at = at.checked_add(8).ok_or("dag-pb field past the block")?;
            }
            5 => {
                at = at.checked_add(4).ok_or("dag-pb field past the block")?;
            }
            2 => {
                let (len, next) = pb_varint(data, at).ok_or("bad dag-pb length")?;
                let start = next;
                let end = start
                    .checked_add(len as usize)
                    .ok_or("dag-pb length overflow")?;
                if end > data.len() {
                    return Err("dag-pb field runs past the block".to_string());
                }
                let value = &data[start..end];
                match key >> 3 {
                    1 => {
                        if let Some(content) = pb_bytes(value, 2) {
                            if !content.is_empty() {
                                inline = content;
                            }
                        }
                    }
                    2 => {
                        if let Some(hash) = pb_bytes(value, 1) {
                            if let Ok(link) = Cid::try_from(hash) {
                                links.push(link);
                            }
                        }
                    }
                    _ => {}
                }
                at = end;
            }
            _ => return Err("bad dag-pb wire type".to_string()),
        }
    }
    Ok((inline, links))
}

/// The bytes of the first protobuf field numbered `wanted`, or `None`.
fn pb_bytes(buf: &[u8], wanted: u64) -> Option<&[u8]> {
    let mut at = 0usize;
    while at < buf.len() {
        let (key, next) = pb_varint(buf, at)?;
        at = next;
        match key & 7 {
            0 => at = pb_varint(buf, at)?.1,
            1 => at = at.checked_add(8)?,
            5 => at = at.checked_add(4)?,
            2 => {
                let (len, next) = pb_varint(buf, at)?;
                let start = next;
                let end = start.checked_add(len as usize)?;
                if end > buf.len() {
                    return None;
                }
                if key >> 3 == wanted {
                    return Some(&buf[start..end]);
                }
                at = end;
            }
            _ => return None,
        }
    }
    None
}

fn pb_varint(buf: &[u8], mut at: usize) -> Option<(u64, usize)> {
    let mut value = 0u64;
    let mut shift = 0u32;
    loop {
        let byte = *buf.get(at)?;
        at += 1;
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some((value, at));
        }
        shift += 7;
        if shift > 63 {
            return None;
        }
    }
}

fn parse_cid(s: &str) -> Result<Cid> {
    s.parse::<Cid>().map_err(|e| anyhow!("bad cid {s:?}: {e}"))
}

/// CIDv1 raw sha2-256 of `data`, the same address the pastebin node gives.
fn cid_from_bytes(data: &[u8]) -> Result<Cid> {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(data);
    let mut bytes = Vec::with_capacity(4 + digest.len());
    bytes.extend_from_slice(&[0x01, 0x55, 0x12, 0x20]);
    bytes.extend_from_slice(&digest);
    let s = format!(
        "b{}",
        data_encoding::BASE32_NOPAD.encode(&bytes).to_lowercase()
    );
    s.parse::<Cid>().map_err(|e| anyhow!("bad cid: {e}"))
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn url_decode_path(s: &str) -> String {
    percent_decode(s)
}

async fn write_json(stream: &mut TcpStream, code: u16, body: &str) -> Result<()> {
    write_bytes(stream, code, "application/json", body.as_bytes()).await
}

async fn write_bytes(stream: &mut TcpStream, code: u16, ctype: &str, body: &[u8]) -> Result<()> {
    let reason = match code {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        500 => "Internal Server Error",
        504 => "Gateway Timeout",
        _ => "Status",
    };
    let head = format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\nAccess-Control-Allow-Origin: *\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.flush().await?;
    Ok(())
}
