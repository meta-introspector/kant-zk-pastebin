// Modules
pub mod accounts;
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
// The enrichment/media gallery. The `/gallery` page and the `@gallery` inline
// tile share `nft_cards`/`media_cards` from here, so the lib crate needs it as
// well as the binary that serves the route.
pub mod gallery;
// The cards, the `@gallery` marker and the tile, free of actix so
// `tiles/gallery-tile` can compile this same file into the `gallery` cdylib.
pub mod gallery_cards;
pub mod ipfs;
pub mod ipfs_api;
pub mod ipfs_archive;
// The lossy-upload signature (U+FFFD) measured over the spool; read by
// GET /api/spool-integrity and drawn by the ops board tile.
pub mod spool_integrity;
// Multi-symbol QR transfer: framing, CRC and matrices, shared by the tile,
// the API and the CLI.
pub mod qr_forge;
// The QR tile's telemetry log, its aggregation and the fit it draws.
pub mod qr_telemetry;
pub mod ipfs_daemon;
// Background download of large IPFS files to disk, with a status page.
pub mod ipfs_download;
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
pub mod modes;
pub mod ooda;
// OmniSearch: tile/website search API + HTML fallback under a committed cost
// plan, with a SPARQL leg. The UI is /omnisearch and /tile/omnisearch.
pub mod omnisearch;
// handlers.rs renders paste sections as sheaf sections; the implementation is
// here rather than in the erdfa-publish crate because that crate is not on this
// machine's registry mirror (see Cargo.toml).
pub mod sheaf;
pub mod ports;
pub mod nix_skill;
pub mod plugin;
pub mod plugin_fragment;
pub mod plugins;
pub mod priority;
pub mod pr_triage;
pub mod rename;
pub mod pipeline_proxy;
pub mod redact;
// Pre-publish PII/secret scan for posts shared into rooms.
pub mod privacy_scan;
// Room control plane: room verbs, channel key derivation, and encrypted IPFS
// pastes for room posts. src/bin/room-control.rs is the HTTP server.
pub mod room_control;
// Nora packages tagged and routed to publishing workflows, connected to rooms
// by shared tags. Surfaced on /packages and /channel/<room>.
pub mod package_routes;
// Publishing pipeline: read a paste, mask secrets, seal with age, store on
// IPFS and copy ciphertext to Cloudflare R2. src/bin/paste-publish.rs is the CLI.
pub mod paste_publish;
// Search core is dependency-light on purpose: `pastebin-wasm` includes the
// same file, so browser and server answers cannot drift apart.
pub mod search;
pub mod search_config;
pub mod search_core;
pub mod search_sources;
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
