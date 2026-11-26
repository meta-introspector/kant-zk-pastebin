// Modules
pub mod api;
pub mod archive;
// CID references between pastes: spool CID index, collection pastes, fetch.
pub mod cid_collection;
pub mod archive_store;
pub mod archive_utils;
pub mod dasl;
pub mod db;
pub mod paste_block;
pub mod git_mount;
pub mod github_ops;
pub mod github_refs;
pub mod gitpack;
pub mod handlers;
pub mod ipfs;
pub mod ipfs_api;
pub mod ipfs_daemon;
pub mod ipfs_get;
// Tiles as an encrypted numbered series: sealed items on Cloudflare, CIDs on
// IPFS, one DAG-CBOR root per data layer. src/bin/tile-series.rs is the CLI.
pub mod series;
pub mod ipfs_index;
pub mod ipfs_node;
pub mod ipfs_refs;
pub mod ipfs_tile;
pub mod task_attachments;
// libp2p gossipsub transport for file chunks. `libp2p_frames` is the pure
// wire format -- no libp2p dependency -- so it stays testable on its own and
// matches `web/kant-libp2p.mjs` byte for byte (scripts/frames-crosscheck.sh).
pub mod libp2p_frames;
pub mod libp2p_transport;
pub mod mcp_server;
pub mod model;
// handlers.rs renders paste sections as sheaf sections; the implementation is
// here rather than in the erdfa-publish crate because that crate is not on this
// machine's registry mirror (see Cargo.toml).
pub mod sheaf;
pub mod ports;
pub mod nix_skill;
pub mod plugin;
pub mod plugins;
pub mod priority;
pub mod pr_triage;
pub mod rename;
// Search core is dependency-light on purpose: `pastebin-wasm` includes the
// same file, so browser and server answers cannot drift apart.
pub mod search;
pub mod search_core;
pub mod share;
pub mod mesh;
pub mod splitter;
pub mod storage;
pub mod summary;
pub mod hydration;
pub mod surface;
pub mod xref;
pub mod tile_mount;
// The live mount table: the same documents, re-read when they change, so a new
// tile is surfaced without restarting the host.
pub mod tile_host;
// The routes that change this host: a middleware, so the policy is one list.
pub mod mutation_guard;
pub mod web_tiles;
pub mod tagging;
pub mod tantivy_search;


pub mod tile_executor;
pub mod tile_isolation;
pub mod tiles;
pub mod view;
