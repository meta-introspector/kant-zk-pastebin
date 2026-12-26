use actix_cors::Cors;
use actix_web::{web, App, HttpServer};
use clap::{Parser, Subcommand, ValueEnum};
use model::{Paste, SplitMode, SplitProfile, SplitUnit};
use std::{env, fs, io, io::Read};
use utoipa::OpenApi;
use utoipa_swagger_ui::SwaggerUi;

mod accounts;
mod api;
mod cid_collection;
mod dasl;
mod paste_block;
mod upload_handler;
mod svg_anim;
mod gallery;
// The gallery's cards and marker, shared with the `@gallery` tile and with
// `tiles/gallery-tile` (which compiles the same file as its cdylib).
mod gallery_cards;
mod erdfa_pad;
mod handlers;
// The vaicu desk: one page for search, tag, relate, enrich, fetch and build.
mod modes;
mod ooda;
mod vaicu;
mod ipfs;
mod ipfs_api;
mod ipfs_archive;
mod spool_integrity;
mod qr_forge;
mod qr_telemetry;
mod ipfs_daemon;
mod ipfs_download;
mod ipfs_get;
mod ipfs_index;
mod ipfs_node;
mod ipfs_refs;
mod task_attachments;
mod ipfs_tile;
mod mesh;
mod model;
mod mutation_guard;
mod omnisearch;
mod plugin;
mod plugin_fragment;
mod plugins;
mod priority;
mod pipeline_proxy;
mod redact;
mod privacy_scan;
mod rename;
mod room_control;
mod package_routes;
mod rooms;
mod search;
mod search_config;
mod search_core;
mod self_paste;
mod search_sources;
mod share;
mod sheaf;
mod storage;
mod summary;
mod hydration;
mod surface;
mod xref;
mod tile_mount;
mod tile_host;
mod web_tiles;
mod tagging;
mod tiles;
mod view;
mod db;
mod ports;
mod blackboards;

mod archive;
mod archive_store;
mod archive_utils;
mod tantivy_search;

mod git_mount;

mod github_refs;

mod mcp_server;
mod nix_skill;
mod splitter;
// The bin compiles its own copy of the crate modules (see `mod tiles` above),
// so the executor and its namespace plumbing have to be declared here too.
mod tile_executor;
mod tile_isolation;

#[derive(Parser)]
#[command(
    name = "kant-pastebin",
    about = "Kant Pastebin server and splitter testing CLI"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    Split(SplitArgs),
    SplitUrl(SplitUrlArgs),
    Profiles,
    TestShareMenu,
    RenameAllmPastes(RenameAllmPastesArgs),
    Archive(ArchiveArgs),
    /// Copy the IPFS references of another spool catalogue into this spool.
    ImportRefs(ImportRefsArgs),
    /// Index a spool's pastes by CID, fetch CIDs into pastes, and resolve the
    /// CIDs a paste references.
    Cids(CidsArgs),
    /// Store every web surface in the nginx tree as a paste, so a tile can be
    /// read, approved and launched like any other paste.
    SeedWebTiles(SeedWebTilesArgs),
    /// Paste this release into a Kant pastebin: source archive, running binary,
    /// and a release note with sha256 sums and links.
    SelfPaste(SelfPasteArgs),
}

#[derive(Parser)]
struct SelfPasteArgs {
    /// Pastebin base URL to post to.
    #[arg(long, default_value = "http://127.0.0.1:8124")]
    base_url: String,
    /// Public base URL for links in the release note (default: base_url).
    #[arg(long)]
    public_url: Option<String>,
    /// Repository root to snapshot (default: current directory).
    #[arg(long)]
    repo: Option<String>,
    /// Bearer token file (default: $KANT_AGENT_TOKEN or ~/.config/zos/user-token).
    #[arg(long)]
    token_file: Option<String>,
    /// Do not upload the running executable.
    #[arg(long)]
    no_binary: bool,
    /// Optional report paste URL to link from the release note.
    #[arg(long)]
    report_url: Option<String>,
    /// Print one JSON object.
    #[arg(long)]
    json: bool,
}

#[derive(Parser)]
struct SeedWebTilesArgs {
    /// Spool directory (defaults to $UUCP_SPOOL).
    #[arg(long)]
    spool: Option<String>,
    /// Read these nginx trees instead of the live ones.
    #[arg(long = "dirs", value_delimiter = ':')]
    dirs: Vec<String>,
    /// Report the documents without storing anything.
    #[arg(long)]
    dry_run: bool,
    #[arg(long)]
    json: bool,
}

#[derive(Parser)]
struct CidsArgs {
    #[command(subcommand)]
    command: CidCommand,
}

#[derive(Subcommand)]
enum CidCommand {
    /// Write index.jsonl rows for every paste in the spool (header CIDs).
    Index(CidIndexArgs),
    /// Fetch CIDs with the in-process rust IPFS node; store each as a paste.
    Fetch(CidFetchArgs),
    /// Resolve a paste id or CID to the pastes it references.
    Resolve(CidResolveArgs),
    /// Store one paste whose body lists many CIDs.
    Collect(CidCollectArgs),
    /// Scan every paste body for CIDs and resolve them all in one pass.
    Scan(CidScanArgs),
}

#[derive(Parser)]
struct CidIndexArgs {
    /// Spool directory (defaults to $UUCP_SPOOL).
    #[arg(long)]
    spool: Option<String>,
    #[arg(long)]
    dry_run: bool,
    #[arg(long)]
    json: bool,
}

#[derive(Parser)]
struct CidFetchArgs {
    #[arg(long)]
    spool: Option<String>,
    /// Maximum number of new pastes to create.
    #[arg(long, default_value_t = 100)]
    limit: usize,
    /// Fetch these CIDs instead of scanning paste bodies for references.
    #[arg(long = "cid")]
    cids: Vec<String>,
    /// Fetch the CIDs this paste (or collection) references.
    #[arg(long)]
    from: Option<String>,
    /// Use only blocks already in the local store; never contact a gateway.
    #[arg(long)]
    offline: bool,
    #[arg(long)]
    dry_run: bool,
    #[arg(long)]
    json: bool,
}

#[derive(Parser)]
struct CidScanArgs {
    #[arg(long)]
    spool: Option<String>,
    /// Only scan the newest N pastes.
    #[arg(long)]
    limit: Option<usize>,
    /// Write one JSON line per paste (paste id + resolved refs) here.
    /// Defaults to <spool>/cid-scan.jsonl, which the /cids page reads.
    #[arg(long)]
    out: Option<String>,
    #[arg(long)]
    json: bool,
}

#[derive(Parser)]
struct CidResolveArgs {
    /// Paste id or CID to resolve.
    target: String,
    #[arg(long)]
    spool: Option<String>,
    #[arg(long)]
    json: bool,
}

#[derive(Parser)]
struct CidCollectArgs {
    #[arg(long)]
    spool: Option<String>,
    /// CIDs to put in the collection (repeatable, comma-separated accepted).
    #[arg(long = "cid")]
    cids: Vec<String>,
    /// Take the CIDs this paste references instead.
    #[arg(long)]
    from: Option<String>,
    /// Otherwise take up to this many CIDs from the catalogue.
    #[arg(long, default_value_t = 50)]
    limit: usize,
    #[arg(long)]
    title: Option<String>,
    #[arg(long)]
    description: Option<String>,
    #[arg(long)]
    dry_run: bool,
    #[arg(long)]
    json: bool,
}

#[derive(Parser)]
struct SplitArgs {
    #[arg(short, long)]
    profile: Option<String>,
    #[arg(short = 'c', long)]
    chunk_size: Option<usize>,
    #[arg(short, long)]
    overlap: Option<usize>,
    #[arg(long)]
    unit: Option<CliUnit>,
    #[arg(long)]
    split_mode: Option<CliSplitMode>,
    #[arg(short, long)]
    input: Option<String>,
    #[arg(long)]
    json: bool,
}

#[derive(Parser)]
struct SplitUrlArgs {
    url: String,
    #[arg(short, long)]
    profile: Option<String>,
    #[arg(long)]
    json: bool,
}

#[derive(Parser)]
struct RenameAllmPastesArgs {
    #[arg(long)]
    uucp_dir: Option<String>,
    #[arg(long)]
    apply: bool,
    #[arg(long)]
    rename_files: bool,
    #[arg(long)]
    limit: Option<usize>,
    #[arg(long)]
    json: bool,
}

#[derive(Parser)]
struct ImportRefsArgs {
    /// Source `index.jsonl` to read references from.
    source: String,
    /// Spool directory to write into (defaults to $UUCP_SPOOL).
    #[arg(long)]
    spool: Option<String>,
    /// Maximum number of rows to add.
    #[arg(long, default_value_t = 50_000)]
    limit: usize,
    /// Report what would be added without writing anything.
    #[arg(long)]
    dry_run: bool,
    #[arg(long)]
    json: bool,
}

#[derive(Parser)]
struct ArchiveArgs {
    /// Path to the archive file (zip, tar.gz, etc.)
    input: String,
    /// Path to arist project for interpretation
    #[arg(short, long)]
    arist: Option<String>,
    /// Filter by category (lean, web, docs, graphics, source, config, data, binary, other)
    #[arg(short, long)]
    category: Option<String>,
    /// Only include markdown/lean files
    #[arg(short, long)]
    markdown_only: bool,
    /// Maximum file size in bytes (default: 10MB)
    #[arg(short, long)]
    max_file_size: Option<u64>,
    /// Output format: json, text, or summary
    #[arg(short, long, default_value = "text")]
    format: String,
    /// Show pattern analysis (ngrams, prefixes, suffixes)
    #[arg(short, long)]
    patterns: bool,
    /// List entries without extracting content
    #[arg(short, long)]
    list_only: bool,
}

#[derive(Clone, Copy, ValueEnum)]
enum CliUnit {
    Byte,
    Word,
    Token,
}

#[derive(Clone, Copy, ValueEnum)]
enum CliSplitMode {
    Line,
    Word,
    Exact,
}

#[derive(OpenApi)]
#[openapi(
    paths(
        handlers::create_paste,
        handlers::get_paste,
        handlers::browse,
        ooda::api,
        ooda::pastes
    ),
    components(schemas(model::Paste, model::Response))
)]
struct ApiDoc;

async fn run_cli(cli: Cli) -> Result<bool, String> {
    match cli.command {
        Some(Commands::Split(args)) => {
            run_split_cli(args)?;
            Ok(true)
        }
        Some(Commands::SplitUrl(args)) => {
            run_split_url_cli(args).await?;
            Ok(true)
        }
        Some(Commands::Profiles) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&SplitProfile::presets()).map_err(|e| e.to_string())?
            );
            Ok(true)
        }
        Some(Commands::TestShareMenu) => {
            share::run_share_menu_test()?;
            println!("share menu test passed");
            Ok(true)
        }
        Some(Commands::RenameAllmPastes(args)) => {
            run_rename_allm_pastes_cli(args)?;
            Ok(true)
        }
        Some(Commands::Archive(args)) => {
            run_archive_cli(args)?;
            Ok(true)
        }
        Some(Commands::ImportRefs(args)) => {
            run_import_refs_cli(args)?;
            Ok(true)
        }
        Some(Commands::Cids(args)) => {
            run_cids_cli(args).await?;
            Ok(true)
        }
        Some(Commands::SeedWebTiles(args)) => {
            run_seed_web_tiles_cli(args).await?;
            Ok(true)
        }
        Some(Commands::SelfPaste(args)) => {
            self_paste::run(self_paste::Options {
                base_url: args.base_url,
                public_url: args.public_url,
                repo: args.repo,
                token_file: args.token_file,
                no_binary: args.no_binary,
                report_url: args.report_url,
                json: args.json,
            })
            .await?;
            Ok(true)
        }
        None => Ok(false),
    }
}

/// Tiles as pastes: one paste per generated mount document.
///
/// Storing through the normal paste path means the title, the CID, the index
/// row and the dedupe are the pastebin's own; the only thing special about the
/// record is that its body is a `kant-tile/1` document, which the priority scan
/// reads as a tile and the worker launches in the chroot.
async fn run_seed_web_tiles_cli(args: SeedWebTilesArgs) -> Result<(), String> {
    let spool = args
        .spool
        .clone()
        .or_else(|| env::var("UUCP_SPOOL").ok())
        .ok_or_else(|| "no destination spool: pass --spool or set UUCP_SPOOL".to_string())?;
    let generated = if args.dirs.is_empty() {
        web_tiles::generated()
    } else {
        web_tiles::generated_in(&args.dirs, None, true)
    };
    let mut rows = Vec::new();
    for doc in &generated.docs {
        let title = format!("tile: {}", doc.name);
        let content = serde_json::to_string_pretty(doc).map_err(|e| e.to_string())?;
        if args.dry_run {
            rows.push(serde_json::json!({
                "name": doc.name,
                "provider": doc.provider.kind(),
                "title": title,
                "bytes": content.len(),
                "id": null,
            }));
            continue;
        }
        let mut keywords = vec!["tile".to_string()];
        for tag in &doc.tags {
            if !keywords.contains(tag) {
                keywords.push(tag.clone());
            }
        }
        let response = handlers::create_paste_in(
            Paste {
                content: Some(content),
                cid: None,
                title: Some(title.clone()),
                description: Some(doc.description.clone()),
                keywords: Some(keywords),
                reply_to: None,
            },
            &spool,
        )
        .await
        .map_err(|e| format!("create paste for {}: {e}", doc.name))?;
        let body = actix_web::body::to_bytes(response.into_body())
            .await
            .map_err(|e| format!("read response for {}: {e}", doc.name))?;
        let json: serde_json::Value = serde_json::from_slice(&body)
            .map_err(|e| format!("parse response for {}: {e}", doc.name))?;
        let id = json
            .get("id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                format!(
                    "{} was not stored: {}",
                    doc.name,
                    String::from_utf8_lossy(&body)
                )
            })?;
        rows.push(serde_json::json!({
            "name": doc.name,
            "provider": doc.provider.kind(),
            "title": title,
            "id": id,
        }));
    }

    if args.json {
        println!(
            "{}",
            serde_json::json!({
                "spool": spool,
                "dry_run": args.dry_run,
                "surfaces": generated.tiles.len(),
                "stored": rows,
                "notes": generated.notes,
            })
        );
    } else {
        for row in &rows {
            println!(
                "{}  {}  {}",
                row.get("id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("(dry run)"),
                row.get("name").and_then(|v| v.as_str()).unwrap_or(""),
                row.get("title").and_then(|v| v.as_str()).unwrap_or("")
            );
        }
        println!(
            "{}: {} document(s) from {} surface(s){}",
            spool,
            rows.len(),
            generated.tiles.len(),
            if args.dry_run { " (dry run)" } else { "" }
        );
        for note in &generated.notes {
            println!("note: {note}");
        }
    }
    Ok(())
}

fn run_import_refs_cli(args: ImportRefsArgs) -> Result<(), String> {
    let spool = args
        .spool
        .clone()
        .or_else(|| env::var("UUCP_SPOOL").ok())
        .ok_or_else(|| "no destination spool: pass --spool or set UUCP_SPOOL".to_string())?;
    let report = ipfs_refs::import_refs(&args.source, &spool, args.limit, args.dry_run)
        .map_err(|error| format!("import {} into {}: {error}", args.source, spool))?;

    if args.json {
        println!(
            "{}",
            serde_json::json!({
                "source": args.source,
                "spool": spool,
                "dry_run": report.dry_run,
                "scanned": report.scanned,
                "added": report.added,
                "already_present": report.already_present,
                "without_cid": report.without_cid,
                "invalid": report.invalid,
            })
        );
    } else {
        println!(
            "{}: scanned {} | added {} | already present {} | no cid {} | invalid {}{}",
            spool,
            report.scanned,
            report.added,
            report.already_present,
            report.without_cid,
            report.invalid,
            if report.dry_run { " (dry run)" } else { "" },
        );
    }
    Ok(())
}

async fn run_cids_cli(args: CidsArgs) -> Result<(), String> {
    match args.command {
        CidCommand::Index(args) => run_cid_index_cli(args),
        CidCommand::Fetch(args) => run_cid_fetch_cli(args).await,
        CidCommand::Resolve(args) => run_cid_resolve_cli(args),
        CidCommand::Collect(args) => run_cid_collect_cli(args).await,
        CidCommand::Scan(args) => run_cid_scan_cli(args),
    }
}

fn run_cid_scan_cli(args: CidScanArgs) -> Result<(), String> {
    let spool = cid_spool(args.spool.as_deref())?;
    let mut entries = cid_collection::load_entries(&spool);
    if let Some(limit) = args.limit {
        let keep = entries.len().saturating_sub(limit);
        entries.drain(..keep);
    }
    let (rows, report) = cid_collection::scan(&spool, &entries);

    // The rows and their summary are what /cids serves, so every scan records
    // them (a --out elsewhere just moves the rows file). A read-only spool must
    // not lose the report that took a minute to compute, hence the warning.
    let out = args.out.as_deref().map(std::path::Path::new);
    let written = match cid_collection::write_scan(&spool, out, &rows, &report) {
        Ok(record) => Some(record),
        Err(error) => {
            eprintln!("warning: scan not saved for /cids: {error}");
            None
        }
    };

    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?
        );
        return Ok(());
    }

    println!(
        "{}: pastes {} | with refs {} | refs {} | unique CIDs {} | linked {} | local {} | unlinked {}{}",
        spool,
        report.pastes,
        report.pastes_with_refs,
        report.refs,
        report.unique_cids,
        report.linked,
        report.available,
        report.unlinked.len(),
        if report.unreadable > 0 {
            format!(" | unreadable {}", report.unreadable)
        } else {
            String::new()
        },
    );
    for cid in report.unlinked.iter().take(10) {
        println!("  ? {cid}");
    }
    if report.unlinked.len() > 10 {
        println!("  ? ... and {} more", report.unlinked.len() - 10);
    }
    if let Some(record) = written {
        println!(
            "wrote {} rows to {} (served at /cids)",
            rows.len(),
            record.rows_path
        );
    }
    Ok(())
}

fn cid_spool(option: Option<&str>) -> Result<String, String> {
    cid_collection::spool_from(option).map(|path| path.to_string_lossy().into_owned())
}

/// Split repeated, comma-separated `--cid` values into one list.
fn split_cid_lists(values: &[String]) -> Vec<String> {
    values
        .iter()
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .filter(|cid| !cid.is_empty())
        .map(str::to_string)
        .collect()
}

fn run_cid_index_cli(args: CidIndexArgs) -> Result<(), String> {
    let spool = cid_spool(args.spool.as_deref())?;
    let report = cid_collection::index_spool(&spool, args.dry_run)
        .map_err(|error| format!("index {spool}: {error}"))?;
    if args.json {
        println!(
            "{}",
            serde_json::json!({
                "spool": spool,
                "dry_run": report.dry_run,
                "scanned": report.scanned,
                "added": report.added,
                "already_indexed": report.already_indexed,
                "without_ipfs": report.without_ipfs,
            })
        );
    } else {
        println!(
            "{}: scanned {} | indexed {} | already indexed {} | no IPFS CID {}{}",
            spool,
            report.scanned,
            report.added,
            report.already_indexed,
            report.without_ipfs,
            if report.dry_run { " (dry run)" } else { "" },
        );
    }
    Ok(())
}

async fn run_cid_fetch_cli(args: CidFetchArgs) -> Result<(), String> {
    let spool = cid_spool(args.spool.as_deref())?;
    let requested = if !args.cids.is_empty() {
        Some(split_cid_lists(&args.cids))
    } else if let Some(from) = &args.from {
        let resolution = cid_collection::resolve(&spool, from)
            .ok_or_else(|| format!("no paste or CID '{}' in {}", from, spool))?;
        Some(
            resolution
                .refs
                .into_iter()
                .map(|reference| reference.cid)
                .collect(),
        )
    } else {
        None
    };
    let report =
        cid_collection::fetch_to_pastes(&spool, requested, args.limit, args.dry_run, args.offline)
            .await;
    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?
        );
        return Ok(());
    }
    println!(
        "{}: candidates {} | already linked {} | already local {} | fetched {} | created {} | existing {} | not local {} | failed {}{}",
        spool,
        report.requested,
        report.already_linked,
        report.already_local,
        report.fetched,
        report.created,
        report.reused,
        report.not_local,
        report.failed.len(),
        if report.dry_run { " (dry run)" } else { "" },
    );
    for paste in &report.pastes {
        println!(
            "  {} -> {}{}",
            paste.cid,
            paste.paste_id,
            if paste.reused { " (existing paste)" } else { "" }
        );
    }
    for failure in report.failed.iter().take(20) {
        println!("  ! {}: {}", failure.cid, failure.error);
    }
    Ok(())
}

fn run_cid_resolve_cli(args: CidResolveArgs) -> Result<(), String> {
    let spool = cid_spool(args.spool.as_deref())?;
    let resolution = cid_collection::resolve(&spool, &args.target)
        .ok_or_else(|| format!("no paste or CID '{}' in {}", args.target, spool))?;
    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&resolution).map_err(|e| e.to_string())?
        );
        return Ok(());
    }
    println!(
        "paste: {}{}",
        resolution.paste_id,
        resolution
            .ipfs_cid
            .as_deref()
            .map(|cid| format!(" | IPFS: {cid}"))
            .unwrap_or_default()
    );
    println!(
        "refs: {} | linked to a paste: {} | block local: {}",
        resolution.refs.len(),
        resolution.linked,
        resolution.available
    );
    for reference in &resolution.refs {
        println!(
            "  {}  {}  {}",
            reference.cid,
            reference.paste_id.as_deref().unwrap_or("(no paste yet)"),
            if reference.available { "local" } else { "missing" }
        );
    }
    Ok(())
}

async fn run_cid_collect_cli(args: CidCollectArgs) -> Result<(), String> {
    let spool = cid_spool(args.spool.as_deref())?;
    let mut cids = split_cid_lists(&args.cids);
    if let Some(from) = &args.from {
        let resolution = cid_collection::resolve(&spool, from)
            .ok_or_else(|| format!("no paste or CID '{}' in {}", from, spool))?;
        cids.extend(resolution.refs.into_iter().map(|reference| reference.cid));
    }
    if cids.is_empty() {
        // Newest pastes first, and only blocks this node can actually serve,
        // so a catalogue-wide collection resolves to local pastes.
        cids = cid_collection::load_entries(&spool)
            .iter()
            .rev()
            .filter_map(|row| row.ipfs_cid.as_deref())
            .filter(|cid| cid_collection::is_cid(cid) && ipfs::has_block(cid))
            .take(args.limit)
            .map(str::to_string)
            .collect();
    }
    let (valid, invalid) = cid_collection::unique_cids(cids);
    if !invalid.is_empty() {
        return Err(format!("not valid CIDs: {}", invalid.join(", ")));
    }
    if valid.is_empty() {
        return Err("no CIDs to collect".to_string());
    }
    if args.dry_run {
        if args.json {
            println!(
                "{}",
                serde_json::json!({"dry_run": true, "count": valid.len(), "cids": valid})
            );
        } else {
            println!("would create a collection of {} CIDs", valid.len());
            for cid in &valid {
                println!("  {}", cid);
            }
        }
        return Ok(());
    }
    let created =
        cid_collection::create_collection(&spool, valid, args.title, args.description).await?;
    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&created).map_err(|e| e.to_string())?
        );
    } else {
        println!(
            "collection paste: {} ({} CIDs){}",
            created.id,
            created.cids,
            created
                .ipfs_cid
                .as_deref()
                .map(|cid| format!(" | IPFS: {cid}"))
                .unwrap_or_default()
        );
        println!("  resolve: kant-pastebin cids resolve {}", created.id);
    }
    Ok(())
}

fn run_split_cli(args: SplitArgs) -> Result<(), String> {
    let content = read_input(args.input.as_deref())?;
    print_mem("after read_input");
    if content.trim().is_empty() {
        return Err("empty input".to_string());
    }

    let (chunk_size, overlap, unit, split_mode, profile_name) = resolve_split_config(&args)?;
    print_mem("after resolve_split_config");
    let chunks = splitter::split_text(&content, chunk_size, unit, split_mode);
    let overlapped = splitter::apply_overlap(chunks, overlap, unit, split_mode);

    if args.json {
        let payload = serde_json::json!({
            "chunks": overlapped.len(),
            "chunk_size": chunk_size,
            "overlap": overlap,
            "unit": serde_json::to_value(unit).map_err(|e| e.to_string())?,
            "split_mode": serde_json::to_value(split_mode).map_err(|e| e.to_string())?,
            "profile": profile_name,
            "total_size": content.len(),
            "word_count": crate::splitter::count_words(&content),
            "estimated_tokens": crate::splitter::estimate_tokens(&content),
            "contents": overlapped,
        });
        print_mem("after build json payload");
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())?
        );
    } else {
        println!(
            "unit: {} | chunk_size: {} | overlap: {} | split_mode: {} | profile: {} | chunks: {} | words: {} | est_tokens: {}",
            unit_label(unit),
            chunk_size,
            overlap,
            split_mode_label(split_mode),
            profile_name.as_deref().unwrap_or("custom"),
            overlapped.len(),
            crate::splitter::count_words(&content),
            crate::splitter::estimate_tokens(&content)
        );
        for (idx, chunk) in overlapped.iter().enumerate() {
            println!("\n===== chunk {} / {} =====", idx + 1, overlapped.len());
            print!("{}", chunk);
            if !chunk.ends_with('\n') {
                println!();
            }
        }
    }

    print_mem("before return");
    Ok(())
}

fn print_mem(label: &str) {
    let rss_kb = std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            status
                .lines()
                .find(|line| line.starts_with("VmRSS:"))
                .and_then(|line| line.split_whitespace().nth(1))
                .and_then(|value| value.parse::<usize>().ok())
        });

    if let Some(rss_kb) = rss_kb {
        eprintln!("mem {}: {} KB", label, rss_kb);
    }
}

fn run_rename_allm_pastes_cli(args: RenameAllmPastesArgs) -> Result<(), String> {
    let options = rename::RenameOptions {
        uucp_dir: args.uucp_dir.unwrap_or_else(rename::default_uucp_dir),
        apply: args.apply,
        rename_files: args.rename_files,
        limit: args.limit,
    };
    let report = rename::rename_allm_pastes(&options)?;

    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?
        );
        return Ok(());
    }

    println!(
        "allm rename: total={} renamed={} skipped={} errors={}",
        report.total,
        report.renamed,
        report.skipped,
        report.errors.len()
    );
    if !report.errors.is_empty() {
        for error in report.errors.iter().take(20) {
            eprintln!("error {} {}: {}", error.id, error.filename, error.error);
        }
    }
    for item in report.items.iter().take(20) {
        println!(
            "{}: {} -> {} | {} | {} files | {}",
            if item.applied { "applied" } else { "planned" },
            item.old_title,
            item.title,
            item.old_filename,
            item.selected_files,
            item.description
        );
    }
    if report.items.len() > 20 {
        println!("... {} more", report.items.len() - 20);
    }

    Ok(())
}

async fn run_split_url_cli(args: SplitUrlArgs) -> Result<(), String> {
    let raw_url = raw_url_from_split_url(&args.url)
        .ok_or_else(|| "could not derive /raw/ URL from split URL".to_string())?;
    let base_url = base_url_from_split_url(&args.url)
        .ok_or_else(|| "could not derive API base URL from split URL".to_string())?;
    let content = reqwest::get(&raw_url)
        .await
        .map_err(|e| e.to_string())?
        .error_for_status()
        .map_err(|e| e.to_string())?
        .text()
        .await
        .map_err(|e| e.to_string())?;

    if content.trim().is_empty() {
        return Err("empty paste content".to_string());
    }

    let profile = args.profile.unwrap_or_else(|| "notebooklm".to_string());
    let api_url = format!("{}/api/split", base_url.trim_end_matches('/'));
    let payload: serde_json::Value = reqwest::Client::new()
        .post(&api_url)
        .json(&serde_json::json!({
            "profile": profile,
            "content": content,
        }))
        .send()
        .await
        .map_err(|e| e.to_string())?
        .error_for_status()
        .map_err(|e| e.to_string())?
        .json()
        .await
        .map_err(|e| e.to_string())?;

    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())?
        );
    } else {
        let chunks = payload
            .get("chunks")
            .and_then(|v| v.as_u64())
            .unwrap_or_default();
        let words = payload
            .get("word_count")
            .and_then(|v| v.as_u64())
            .unwrap_or_default();
        let tokens = payload
            .get("estimated_tokens")
            .and_then(|v| v.as_u64())
            .unwrap_or_default();
        println!(
            "split-url: {} | raw: {} | api: {} | chunks: {} | words: {} | est_tokens: {}",
            args.url, raw_url, api_url, chunks, words, tokens
        );
        if let Some(contents) = payload.get("contents").and_then(|v| v.as_array()) {
            for (idx, chunk) in contents.iter().take(3).enumerate() {
                let text = chunk.as_str().unwrap_or_default();
                println!("\n===== chunk {} / {} =====", idx + 1, chunks);
                println!("{}", text.chars().take(1000).collect::<String>());
                if text.chars().count() > 1000 {
                    println!("… truncated");
                }
            }
        }
    }

    Ok(())
}

fn raw_url_from_split_url(url: &str) -> Option<String> {
    let id = paste_id_from_split_url(url)?;
    let path_start = url.find("/pastebin/")?;
    let origin = &url[..path_start];
    Some(format!("{}/pastebin/raw/{}", origin, id))
}

fn base_url_from_split_url(url: &str) -> Option<String> {
    let path_start = url.find("/pastebin/")?;
    Some(format!("{}/pastebin", &url[..path_start]))
}

fn paste_id_from_split_url(url: &str) -> Option<String> {
    let path = url.split('?').next()?;
    let parts: Vec<&str> = path.trim_end_matches('/').split('/').collect();
    if parts.len() >= 4 && parts[parts.len() - 1] == "split" {
        Some(parts[parts.len() - 2].to_string())
    } else if parts.len() >= 3 && parts[parts.len() - 2] == "paste" {
        Some(parts[parts.len() - 1].to_string())
    } else {
        None
    }
}

fn resolve_split_config(
    args: &SplitArgs,
) -> Result<(usize, usize, SplitUnit, SplitMode, Option<String>), String> {
    let (mut chunk_size, mut overlap, mut unit, mut split_mode, profile_name) =
        if let Some(name) = args.profile.as_deref() {
            let profile = SplitProfile::find_preset(name)
                .ok_or_else(|| format!("unknown profile: {}", name))?;
            (
                profile.chunk_size,
                profile.overlap,
                profile.unit,
                profile.split_mode,
                Some(name.to_string()),
            )
        } else {
            (
                args.chunk_size.unwrap_or(102_400),
                args.overlap.unwrap_or(0),
                args.unit.map(to_split_unit).unwrap_or(SplitUnit::Byte),
                args.split_mode
                    .map(to_split_mode)
                    .unwrap_or(SplitMode::Word),
                None,
            )
        };

    if let Some(value) = args.chunk_size {
        chunk_size = value;
    }
    if let Some(value) = args.overlap {
        overlap = value;
    }
    if let Some(value) = args.unit {
        unit = to_split_unit(value);
    }
    if let Some(value) = args.split_mode {
        split_mode = to_split_mode(value);
    }

    Ok((chunk_size, overlap, unit, split_mode, profile_name))
}

fn run_archive_cli(args: ArchiveArgs) -> Result<(), String> {
    let data = std::fs::read(&args.input).map_err(|e| format!("Failed to read file: {}", e))?;
    let filename = std::path::Path::new(&args.input).file_name().unwrap_or_default().to_string_lossy().to_string();
    
    // Use the archive tool to extract the archive
    let result = archive::extract(&data, &filename).map_err(|e| format!("Archive error: {}", e))?;
    
    // If arist path is provided, integrate with it
    if let Some(arist_path) = &args.arist {
        // TODO: integrate with ~/projects/arist for interpretation
        // For now, just log the path
        log::info!("Arist project path: {}", arist_path);
    }
    
    // Apply category filter if specified
    if let Some(ref category) = args.category {
        // Filter entries by category
        println!("Category filter: {}", category);
    }
    
    // Apply markdown-only filter
    if args.markdown_only {
        let markdown_entries: Vec<_> = result.entries.iter()
            .filter(|e| e.is_text() && e.path.to_lowercase().ends_with(".md") || e.path.to_lowercase().ends_with(".lean"))
            .cloned()
            .collect();
        println!("Markdown-only mode: {} entries", markdown_entries.len());
    }
    
    // Apply max file size filter
    let max_size = args.max_file_size.unwrap_or(crate::archive::MAX_FILE_SIZE);
    let filtered_entries: Vec<_> = result.entries.iter()
        .filter(|e| e.size <= max_size)
        .cloned()
        .collect();
    
    // Output results based on format
    match args.format.as_str() {
        "json" => {
            let payload = serde_json::json!({
                "filename": result.filename,
                "total_size": result.total_size,
                "entry_count": result.entry_count,
                "entries": filtered_entries,
            });
            println!("{}", serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())?);
        }
        "summary" => {
            println!("Archive Summary:");
            println!("  Filename: {}", result.filename);
            println!("  Total entries: {}", result.entry_count);
            println!("  Total size: {} bytes", result.total_size);
            println!("  Filtered entries (size <= {} bytes): {}", max_size, filtered_entries.len());
            if args.patterns {
                println!("  Pattern analysis: enabled");
            }
        }
        "text" | _ => {
            println!("Archive: {}", result.filename);
            println!("Entries: {}", result.entry_count);
            println!("Total size: {} bytes", result.total_size);
            for (idx, entry) in filtered_entries.iter().enumerate() {
                println!("  {}", idx + 1);
                println!("    Path: {}", entry.path);
                println!("    Size: {} bytes", entry.size);
                if entry.is_text() {
                    println!("    Type: text");
                }
                println!();
            }
            if args.patterns {
                println!("Pattern analysis (ngrams/prefixes/suffixes): would be computed here");
            }
        }
    }
    Ok(())
}

fn to_split_unit(value: CliUnit) -> SplitUnit {
    match value {
        CliUnit::Byte => SplitUnit::Byte,
        CliUnit::Word => SplitUnit::Word,
        CliUnit::Token => SplitUnit::Token,
    }
}

fn to_split_mode(value: CliSplitMode) -> SplitMode {
    match value {
        CliSplitMode::Line => SplitMode::Line,
        CliSplitMode::Word => SplitMode::Word,
        CliSplitMode::Exact => SplitMode::Exact,
    }
}

fn unit_label(unit: SplitUnit) -> &'static str {
    match unit {
        SplitUnit::Byte => "byte",
        SplitUnit::Word => "word",
        SplitUnit::Token => "token",
    }
}

fn split_mode_label(split_mode: SplitMode) -> &'static str {
    match split_mode {
        SplitMode::Line => "line",
        SplitMode::Word => "word",
        SplitMode::Exact => "exact",
    }
}

fn read_input(path: Option<&str>) -> Result<String, String> {
    match path {
        Some("-") | None => {
            let mut content = String::new();
            io::stdin()
                .read_to_string(&mut content)
                .map_err(|e| e.to_string())?;
            Ok(content)
        }
        Some(path) => fs::read_to_string(path).map_err(|e| e.to_string()),
    }
}

#[actix_web::main]
async fn main() -> std::io::Result<()> {
    let cli = Cli::parse();
    if run_cli(cli)
        .await
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidInput, error))?
    {
        return Ok(());
    }

    env_logger::init_from_env(env_logger::Env::new().default_filter_or("info"));

    let bind = env::var("BIND_ADDR").unwrap_or_else(|_| "127.0.0.1:8090".to_string());
    let uucp_dir =
        env::var("UUCP_SPOOL").unwrap_or_else(|_| "/mnt/data1/spool/uucp/pastebin".to_string());

    // Room control uses the pastebin's own IPFS block store by default, so
    // publishing a post to a room needs no separate daemon or write token.
    let room_state = env::var("ROOM_CONTROL_STATE")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from(&uucp_dir).join(".rooms/state.json"));
    let room_ipfs_api = env::var("ROOM_CONTROL_IPFS_API")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "local".to_string());
    let room_control = web::Data::new(std::sync::Arc::new(
        room_control::Control::open(
            room_state,
            Some(room_ipfs_api),
            env::var("IPFS_WRITE_TOKEN").ok(),
        )
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?,
    ));
    // Nora package tags and workflow routes; state beside the room state.
    let package_state = env::var("PACKAGE_ROUTES_STATE")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from(&uucp_dir).join(".package-routes/state.json"));
    let package_routes = web::Data::new(std::sync::Arc::new(
        package_routes::PackageRoutes::open(
            package_state,
            env::var("NORA_URL").ok(),
            env::var("PACKAGE_WORKFLOWS_TOML").ok().map(std::path::PathBuf::from),
        )
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?,
    ));

    let git_commit = option_env!("GIT_COMMIT").unwrap_or("unknown");
    let build_time = option_env!("BUILD_TIME").unwrap_or("unknown");
    log::info!("🚀 Starting kant-pastebin microservice on {}", bind);
    // Initialize persistent archive sessions
    handlers::load_archive_sessions();
    // Initialize the Tantivy index. The default (spool) search backend needs no
    // index at all; when SEARCH_BACKEND=tantivy the index is rebuilt once in the
    // background so a cold start does not block on the whole spool.
    if tantivy_search::initialize_search_index().is_ok()
        && search::Backend::from_env() == search::Backend::Tantivy
    {
        let spool = uucp_dir.clone();
        std::thread::spawn(move || match tantivy_search::reindex_spool(&spool) {
            Ok(()) => log::info!("🔎 tantivy index rebuilt from {}", spool),
            Err(error) => log::warn!("🔎 tantivy reindex failed: {}", error),
        });
    }
    // Initialize plugin registry
    let mut registry = plugin::PluginRegistry::new();
    registry.register(Box::new(plugins::screenshot::ScreenshotPlugin::new()));
    registry.register(Box::new(plugins::pipelight::PipelightPlugin::new()));
    registry.register(Box::new(plugins::goap::GoapPlugin::new()));
    registry.register(Box::new(plugins::composition::CompositionPlugin::new()));
    registry.register(Box::new(plugins::gui2proof::Gui2ProofPlugin::new()));
    registry.register(Box::new(plugins::git2nora::Git2NoraPlugin::new()));
    registry.register(Box::new(plugins::nora::NoraPlugin::new()));
    registry.register(Box::new(plugins::repocache::RepocachePlugin::new()));
    registry.register(Box::new(plugins::stegno::StegnoPlugin::new()));
    registry.register(Box::new(plugins::git::GitPlugin::new()));
    registry.register(Box::new(plugins::forgejo::ForgejoPlugin::new()));
    registry.register(Box::new(plugins::pipelite::PipelitePlugin::new()));
    registry.register(Box::new(plugins::task::TaskPlugin::new()));
    registry.register(Box::new(plugins::task_enricher::TaskEnricherPlugin::new()));
    // Plugin names are registry keys (a HashMap), so each is registered once.
    registry.register(Box::new(plugins::lean_ctx::LeanCtxPlugin::new()));
    registry.register(Box::new(plugins::lean_worker::LeanWorkerPlugin::new()));
    registry.register(Box::new(plugins::planner::PlannerPlugin::new()));
    registry.register(Box::new(plugins::shmem::ShmemPlugin::new()));
    registry.register(Box::new(plugins::sops::SopsPlugin::new()));
    registry.register(Box::new(plugins::tantivy::TantivyPlugin::new()));
    registry.register(Box::new(plugins::links::LinksPlugin::new()));
    registry.register(Box::new(plugins::ipfs::IpfsPlugin::new()));
    // The gallery is a view of this host's spool, not a tool: its tile renders
    // in place and needs no button. Registered so `/plugin/gallery` and the
    // registry list agree with what a paste can summon.
    registry.register(Box::new(plugins::gallery::GalleryPlugin::new()));
    registry.register(Box::new(github_refs::GitHubPlugin::new()));
    registry.register(Box::new(plugins::ghzone::GhZonePlugin::new()));
    registry.register(Box::new(plugins::selinux::SelinuxPlugin::new()));
    registry.register(Box::new(plugins::restore::RestorePlugin::new()));
    registry.register(Box::new(plugins::zkperf::ZkperfPlugin::new()));
    registry.register(Box::new(plugins::repo_onboard::RepoOnboardPlugin::new()));
    registry.register(Box::new(plugins::pr_queue::PrQueuePlugin::new()));
    registry.register(Box::new(plugins::ops::OpsPlugin::new()));
    registry.register(Box::new(plugins::qr::QrPlugin::new()));
    registry.register(Box::new(plugins::p2p::P2pPlugin::new()));
    registry.register(Box::new(plugins::fs_dedup::FsDedupPlugin::new()));
    registry.register(Box::new(plugins::fast::FastPlugin::new()));
    registry.register(Box::new(plugins::pipeline::PipelinePlugin::new()));
    registry.register(Box::new(plugins::vendormod::VendormodPlugin::new()));
    registry.register(Box::new(plugins::deck::DeckPlugin::new()));

    // Discover and register tile plugins from TILES_DIR
    let tiles_dir = env::var("TILES_DIR").unwrap_or_default();
    if !tiles_dir.is_empty() {
        // TILE_CHROOTS = "tile:chroot_path:lib_path,...". A tile with an entry
        // runs in its own user/pid/mount namespace; every other tile keeps
        // running natively in this process.
        let tile_chroots = env::var("TILE_CHROOTS").ok();
        let loaded_tiles = tiles::discover_tiles(&tiles_dir);
        for loaded in loaded_tiles {
            let name = loaded.name().to_string();
            match tile_executor::resolve_tile_config(&name, &tile_chroots) {
                Some(config) => {
                    log::info!(
                        "Registering isolated tile: {} in {}",
                        name,
                        config.chroot_path.display()
                    );
                    registry.register(Box::new(tile_executor::TileExecutor::new(
                        loaded,
                        Some(config),
                    )));
                }
                None => {
                    log::info!("Registering tile plugin: {}", name);
                    registry.register(Box::new(tiles::TilePlugin::new(loaded)));
                }
            }
        }
        log::info!("Tile plugin discovery complete");
    } else {
        log::warn!("TILES_DIR not set — no tile plugins loaded");
    }

    let registry = web::Data::new(std::sync::Mutex::new(registry));

    // Relay-to-relay mesh. Peer relays come from MESH_PEER_RELAYS
    // (comma-separated); this node's own advertised URL from MESH_RELAY_URL.
    let mesh_config = mesh::MeshConfig {
        local_relay_id: env::var("MESH_RELAY_ID")
            .unwrap_or_else(|_| "relay-local".to_string()),
        local_relay_url: env::var("MESH_RELAY_URL")
            .unwrap_or_else(|_| "http://127.0.0.1:8090".to_string()),
        peer_relays: env::var("MESH_PEER_RELAYS")
            .unwrap_or_default()
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        ..Default::default()
    };
    let mesh_storage = std::sync::Arc::new(storage::Storage::new(env::var("MESH_DATA_DIR").ok()));
    let mesh_state = std::sync::Arc::new(mesh::MeshState::new(mesh_config, mesh_storage));
    mesh_state.clone().start();
    let mesh_state = web::Data::new(mesh_state);
    log::info!(
        "Mesh networking started (relay {})",
        env::var("MESH_RELAY_ID").unwrap_or_else(|_| "relay-local".to_string())
    );

    // Initialize Postgres connection pool
    // These are fields on `deadpool_postgres::Config`, not builder methods —
    // there is no `.host(..)`/`.port(..)` chain, so the fluent form below is
    // what makes this compile. Port is a u16: a bad PG_PORT falls back rather
    // than panicking, since the pool already reports a real error on connect.
    let mut pg_config = deadpool_postgres::Config::new();
    pg_config.host = Some(env::var("PG_HOST").unwrap_or_else(|_| "localhost".to_string()));
    pg_config.port = Some(
        env::var("PG_PORT")
            .ok()
            .and_then(|p| p.parse().ok())
            .unwrap_or(5432),
    );
    pg_config.user = Some(env::var("PG_USER").unwrap_or_else(|_| "mdupont".to_string()));
    pg_config.dbname = Some(env::var("PG_DB").unwrap_or_else(|_| "postgres".to_string()));
    // `manager` is an Option<ManagerConfig>, not a plain struct field.
    pg_config.manager = Some(deadpool_postgres::ManagerConfig {
        recycling_method: deadpool_postgres::RecyclingMethod::Fast,
        ..Default::default()
    });
    let pg_pool = pg_config.create_pool(Some(deadpool_postgres::Runtime::Tokio1), tokio_postgres::NoTls)
        .expect("Failed to create postgres pool");
    let pg_pool = web::Data::new(pg_pool);
    log::info!("Postgres pool initialized");

    // Tile mounts: the table is read at startup and kept current. A document
    // dropped in a mount directory, or published by a local server over
    // `PUT /api/tiles/{name}`, is mounted on the next request, so a new tile
    // does not need this process restarted. A cdylib that fails to load is
    // reported in the table rather than retried per request.
    let tile_host = web::Data::new(tile_host::TileHost::discover());
    {
        let table = tile_host.get();
        for mount in &table.mounts {
            log::info!(
                "TILE MOUNT {} ({}) from {}",
                mount.doc.name,
                mount.doc.provider.kind(),
                mount.origin.display()
            );
        }
        for error in &table.errors {
            log::warn!("TILE MOUNT: {}", error);
        }
        log::info!(
            "TILE MOUNTS: {} dirs, publish dir {}",
            table.dirs.len(),
            tile_mount::publish_dir().display()
        );
    }

    let openapi = ApiDoc::openapi();
    // Created outside the factory: one session table for every worker.
    // The git index is walked once, off the request path: `/api/search` and
    // `/git-search` then read rows instead of building them on the first
    // query after a restart.
    {
        let budget = search_config::load().budgets.git_max_files;
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(2));
            let started = std::time::Instant::now();
            let (files, dirs) = git_mount::warm_index(budget);
            log::info!(
                "git index: {files} file(s) in {dirs} dir(s) in {:?}",
                started.elapsed()
            );
        });
    }

    let sessions = accounts::Sessions::new();
    // The tile guard needs the same table: a browser cookie minted by `/login`
    // is an agent identity, and only the map that issued it can verify it.
    tile_host::install_agents(sessions.clone());

    HttpServer::new(move || {
        let sessions = sessions.clone();
        let cors = Cors::default()
            .allow_any_origin()
            .allow_any_method()
            .allow_any_header()
            .max_age(3600);

        App::new()
            // Two login gates, deliberately separate: `POST /api/tiles/login`
            // unlocks the routes that run a program or rewrite host state, and
            // an agent account (`/login`, `/api/login`) is what a paste needs so
            // it can record an author. See mutation_guard and accounts.
            .wrap(mutation_guard::Guard)
            .wrap(cors)
            .app_data(registry.clone())
            .app_data(tile_host.clone())
            .app_data(mesh_state.clone())
            .app_data(room_control.clone())
            .app_data(package_routes.clone())
            .app_data(pg_pool.clone())
            .app_data(web::PayloadConfig::new(256 * 1024 * 1024)) // 256MB max upload
            // Login state. Browsers carry a cookie; agents a bearer token.
            .app_data(web::Data::new(sessions))
            .service(SwaggerUi::new("/swagger-ui/{_:.*}").url("/openapi.json", openapi.clone()))
            .route("/", web::get().to(handlers::index))
            .route("/browse", web::get().to(handlers::browse))
            .route("/rooms", web::get().to(rooms::page))
            .route("/packages", web::get().to(rooms::packages_page))
            .route("/api/packages", web::get().to(rooms::api_list_packages))
            .route("/api/packages/tag", web::post().to(rooms::api_tag_package))
            .route("/api/packages/route", web::post().to(rooms::api_route_package))
            .route("/api/workflows", web::get().to(rooms::api_workflows))
            .route("/channel/{room}", web::get().to(rooms::channel_page))
            .route("/api/channel/{room}", web::get().to(rooms::api_channel))
            .route("/api/rooms", web::get().to(rooms::api_list_rooms))
            .route("/api/rooms", web::post().to(rooms::api_create_room))
            .route("/api/rooms/join", web::post().to(rooms::api_join_room))
            .route("/api/rooms/{room}/link", web::post().to(rooms::api_room_link))
            .route("/api/rooms/{room}/tags", web::post().to(rooms::api_room_tags))
            .route("/api/rooms/{room}/channel", web::post().to(rooms::api_share_channel))
            .route("/api/rooms/scan", web::post().to(rooms::api_scan))
            .route("/api/rooms/posts", web::get().to(rooms::api_list_posts))
            .route("/api/rooms/{room}/publish", web::post().to(rooms::api_publish))
            .route("/api/microsite/publish", web::post().to(rooms::api_publish_microsite))
            .route("/api/microsite/cf-publish", web::post().to(rooms::api_microsite_cf_publish))
            .route("/api/microsite/cf-status", web::get().to(rooms::api_microsite_cf_status))
            .route("/api/microsite/sync-chats", web::post().to(rooms::api_microsite_sync_chats))
            .route("/api/rooms/{room}/pastes", web::get().to(rooms::api_list_pastes))
            .route("/api/rooms/{room}/packages", web::post().to(rooms::api_publish_package))
            .route("/api/rooms/{room}/pastes/{id}", web::get().to(rooms::api_open_paste))
            .route("/api/notebook/run", web::post().to(modes::notebook_run))
            .route("/api/chat", web::post().to(modes::chat_send))
            .route("/vaicu", web::get().to(vaicu::page))
            .route("/api/vaicu", web::get().to(vaicu::api))
            .route("/api/ooda", web::get().to(ooda::api))
            .route("/ooda", web::get().to(ooda::page))
            .route("/api/pastes", web::get().to(ooda::pastes))
            .route("/api/vaicu/tag", web::post().to(vaicu::tag))
            .route("/api/vaicu/relate", web::post().to(vaicu::relate_handler))
            .route("/api/vaicu/enrich", web::post().to(vaicu::enrich))
            .route("/api/vaicu/fetch", web::post().to(vaicu::fetch_handler))
            .route("/api/vaicu/build", web::post().to(vaicu::build))
            .route("/tiles/goap", web::get().to(handlers::goap_tiles_page))
            .route("/tiles/gui2proof", web::get().to(handlers::gui2proof_tiles_page))
            .route("/runner", web::get().to(handlers::runner_page))
            .route("/threads", web::get().to(handlers::threads))
            .route("/account", web::get().to(handlers::account_page))
            .route("/account", web::post().to(handlers::account_create))
            .route("/login", web::get().to(handlers::login_page))
            .route("/login", web::post().to(handlers::login_submit))
            .route("/logout", web::post().to(handlers::logout))
            .route("/agents", web::get().to(handlers::agents_page))
            .route("/api/account", web::post().to(handlers::api_account))
            .route("/api/login", web::post().to(handlers::api_login))
            .route("/api/whoami", web::get().to(handlers::whoami))
            .route("/paste", web::post().to(handlers::create_paste))
            .route("/paste-form", web::post().to(handlers::create_paste_form))
            .route("/paste-multipart", web::post().to(handlers::create_paste_multipart))
            .route("/paste/{id}", web::get().to(handlers::get_paste))
            .route(
                "/paste/{id}/split",
                web::get().to(handlers::get_paste_split),
            )
            .route("/preview/{id}", web::get().to(handlers::preview_paste))
            .route("/raw/{id}", web::get().to(handlers::get_raw))
            .route("/upgrade", web::post().to(handlers::upgrade_pastes))
            .route(
                "/thread/{id}/export",
                web::get().to(handlers::export_thread),
            )
            .route("/thread/{id}", web::get().to(handlers::get_thread))
            .route("/api/thread/{id}", web::get().to(handlers::api_thread))
            .route("/api/blackboards/health", web::get().to(blackboards::blackboards_health))
            .route("/api/blackboards/tasks", web::post().to(blackboards::create_task_handler))
            .route("/upload", web::post().to(upload_handler::upload_file))
            .route("/file/{id}", web::get().to(handlers::get_file))
            // Pastes that carry an IPFS CID, answered from the spool rather
            // than the (unconfigured) Postgres-backed /api/search/ipfs.
            .route("/ipfs", web::get().to(handlers::ipfs_index_page))
            .route("/api/ipfs-index", web::get().to(handlers::api_ipfs_index))
            .route("/api/cid/refs/{id}", web::get().to(handlers::api_cid_refs))
            .route(
                "/api/cid/collection",
                web::post().to(handlers::api_cid_collection),
            )
            // The last batch scan of paste bodies for CID references.
            .route("/priority", web::get().to(handlers::priority_page))
            .route("/api/priority", web::get().to(handlers::api_priority))
            .route("/api/priority/scan", web::post().to(handlers::api_priority_scan))
            .route("/api/priority/{id}", web::get().to(handlers::api_priority_item))
            .route(
                "/api/priority/{id}/decide",
                web::post().to(handlers::api_priority_decide),
            )
            .route("/api/priority/{id}/log", web::get().to(handlers::api_priority_log))
            .route("/cids", web::get().to(handlers::cid_scan_page))
            .route("/api/cid/scan", web::get().to(handlers::api_cid_scan))
            // The chain view: task doc → capture logs → worktree branch → PR →
            // priority approval, joined from files the host already keeps.
            .route("/tasks", web::get().to(handlers::tasks_page))
            .route("/api/tasks", web::get().to(handlers::api_tasks))
            // Every join at once: paste ↔ task ↔ repo ↔ PR ↔ commit ↔ CID ↔
            // chat, and the plan the graph adds up to.
            .route("/xref", web::get().to(handlers::xref_page))
            .route("/api/xref", web::get().to(handlers::api_xref))
            .route("/xref/plan", web::get().to(handlers::xref_plan))
            .route("/surface/file", web::get().to(handlers::surface_file))
            // Background download of large files: the status page, the start
            // endpoint, and the saved file. Registered before `/ipfs/{cid}` so
            // the literal `download` segment is not taken for a CID.
            .route("/ipfs/download", web::get().to(handlers::ipfs_download_page))
            .route("/ipfs/download", web::post().to(handlers::ipfs_download_start_form))
            .route(
                "/ipfs-downloaded/{root}/{name}",
                web::get().to(handlers::ipfs_downloaded_file),
            )
            .route("/api/ipfs/download", web::get().to(handlers::api_ipfs_download_status))
            .route("/api/ipfs/download", web::post().to(handlers::api_ipfs_download_start))
            .route("/ipfs/{cid}", web::get().to(handlers::ipfs_proxy))
            // A path inside the DAG `cid` names, so a directory listing's links
            // are followed rather than resolved by hand.
            .route("/ipfs/{cid}/{tail:.*}", web::get().to(handlers::ipfs_proxy_path))
            // The node's block API: this node is the store, so CI and peers
            // push blocks here instead of to a kubo daemon.
            // The whole IPFS tree `cid` names, as one tar: a directory link a
            // build can actually use, instead of a listing read one file at a
            // time. `?manifest=1` describes the root without walking it.
            .route(
                "/api/ipfs/archive/{cid}",
                web::get().to(handlers::api_ipfs_archive),
            )
            .route("/api/ipfs/add", web::post().to(ipfs_api::add))
            .route("/api/ipfs/stats", web::get().to(ipfs_api::stats))
            .route("/api/ipfs/pins", web::get().to(ipfs_api::pins))
            .route("/api/ipfs/pin/{cid}", web::post().to(ipfs_api::pin))
            .route("/api/ipfs/unpin/{cid}", web::post().to(ipfs_api::unpin))
            .route("/api/ipfs/mirror", web::post().to(ipfs_api::mirror))
            .service(
                web::resource("/api/ipfs/block/{cid}")
                    .route(web::get().to(ipfs_api::block_get))
                    .route(web::put().to(ipfs_api::block_put)),
            )
            .route("/api/mesh/peers", web::get().to(mesh::handlers::list_peers))
            .route("/api/mesh/ping", web::post().to(mesh::handlers::receive_ping))
            .route(
                "/api/mesh/message",
                web::post().to(mesh::handlers::receive_message),
            )
            .route(
                "/api/mesh/announce",
                web::post().to(mesh::handlers::announce),
            )
            .route("/svg2anim/{id}", web::get().to(svg_anim::svg2anim))
            .route("/blackboard/{wing}/{room}/{board}", web::get().to(blackboards::blackboard_tile))
            .route("/blackboard/status", web::get().to(blackboards::blackboard_tile_status))
            .route("/blackboard/health", web::get().to(blackboards::blackboard_health))
            .route("/blackboard/start", web::post().to(blackboards::blackboard_tile_start))
            .route("/blackboard/stop", web::post().to(blackboards::blackboard_tile_stop))
            .route("/gallery", web::get().to(gallery::gallery))
            .route("/gallery/img/{qid}", web::get().to(handlers::gallery_image))
            .route("/gallery/mint", web::post().to(handlers::gallery_mint))
            .route("/pad", web::get().to(erdfa_pad::pad_page))
            .route("/pad/", web::get().to(erdfa_pad::pad_page))
            .route("/pad/pkg/{file}", web::get().to(erdfa_pad::pad_asset))
            .route("/render/{filename}", web::get().to(gallery::render_file))
            .route("/upload-archive", web::post().to(handlers::upload_archive))
            .route(
                "/browse-archive/{session_id}",
                web::get().to(handlers::archive_viewer),
            )
            .route(
                "/allm/{session_id}",
                web::post().to(handlers::archive_generate),
            )
            .route(
                "/archive-generate/{session_id}",
                web::post().to(handlers::archive_generate),
            )
            .route(
                "/archive-split/{session_id}",
                web::post().to(handlers::archive_split),
            )
            .route(
                "/archive-pattern/{session_id}",
                web::post().to(handlers::archive_pattern),
            )
            .route(
                "/archive-preview/{session_id}/{idx}",
                web::get().to(handlers::archive_preview),
            )
            .route(
                "/archive-post-file/{session_id}/{idx}",
                web::post().to(handlers::archive_post_file),
            )
            .route("/splitter", web::get().to(handlers::splitter_page))
            .route("/splitter/", web::get().to(handlers::splitter_page))
            .route("/api/split", web::post().to(handlers::api_split))
            .route(
                "/api/split-paste",
                web::post().to(handlers::api_split_paste),
            )
            .route(
                "/api/split-download",
                web::post().to(handlers::api_split_download),
            )
            .route(
                "/api/split-upload",
                web::post().to(handlers::api_split_upload),
            )
            .route(
                "/api/split-profiles",
                web::get().to(handlers::list_split_profiles),
            )
            .route(
                "/api/split-profiles/{name}",
                web::get().to(handlers::get_split_profile),
            )
            .route(
                "/api/split-profiles",
                web::post().to(handlers::create_split_profile),
            )
            .route("/api/search", web::get().to(handlers::api_search))
            .route("/search", web::get().to(handlers::search_page))
            // OmniSearch: every tile/website via /api/search when implemented,
            // otherwise HTML-page fallback, under a committed cost plan with a
            // SPARQL leg.
            .route("/api/omnisearch", web::get().to(omnisearch::api))
            .route("/api/omnisearch/plan/{plan_id}", web::get().to(omnisearch::plan))
            .route("/omnisearch", web::get().to(omnisearch::page))
            .route("/tile/omnisearch", web::get().to(omnisearch::page))
            .route(
                "/api/search-results-bundle",
                web::post().to(handlers::api_search_results_bundle),
            )
            .route(
                "/api/search-results-chunks",
                web::post().to(handlers::api_search_results_chunks),
            )
            .route("/api/search-doc", web::get().to(handlers::search_doc))
            .route(
                "/api/search-config",
                web::get().to(search_config::api_get),
            )
            .route(
                "/api/search-config",
                web::post().to(search_config::api_post),
            )
            .route("/search-config", web::get().to(search_config::page))
            .route("/api/similar/{id}", web::get().to(handlers::api_similar))
            .route("/api/bundle", web::post().to(handlers::api_bundle))
            .route("/plugin/{name}/{id}", web::post().to(handlers::run_plugin))
            .route("/plugin", web::get().to(handlers::plugin_catalog))
            .route("/plugin/{name}/{id}", web::get().to(handlers::plugin_fragment))
            .route("/plugins", web::get().to(handlers::list_plugins))
            .route(
                "/api/nix-skill/analyze",
                web::post().to(handlers::nix_skill_analyze),
            )
            .route(
                "/api/nix-skill/find",
                web::post().to(handlers::nix_skill_find),
            )
            .route("/mcp", web::post().to(mcp_server::mcp_handler))
            .route("/health", web::get().to(handlers::health_check))
            .route("/approvals", web::get().to(|| async { actix_web::HttpResponse::Found().append_header(("Location", "/static/approvals.html")).finish() }))
            .route("/api/version", web::get().to(handlers::api_version))
            .route("/api/diagnostics", web::get().to(handlers::api_diagnostics))
            // Multi-symbol QR transfer: the config the tile starts from, the
            // split, the reassembly check, and the log the model reads.
            .route("/api/qr/config", web::get().to(handlers::qr_config_get))
            .route("/api/qr/config", web::post().to(handlers::qr_config_post))
            .route("/api/qr/split", web::post().to(handlers::qr_split))
            .route("/api/qr/join", web::post().to(handlers::qr_join))
            .route("/api/qr/telemetry", web::get().to(handlers::qr_telemetry_get))
            .route("/api/qr/telemetry", web::post().to(handlers::qr_telemetry_post))
            .route(
                "/api/spool-integrity",
                web::get().to(handlers::api_spool_integrity),
            )
            .route("/report-bug", web::get().to(handlers::report_bug_page))
            .route("/api/report-bug", web::post().to(handlers::report_bug))
            .route("/api/batch-import-ipfs", web::post().to(handlers::batch_import_ipfs))
            .route("/git-browse", web::get().to(handlers::git_browse))
            .route(
                "/git-browse/{mount_id}",
                web::get().to(handlers::git_browse_mount),
            )
            .route(
                "/git-view/{mount_id}/{path:.*}",
                web::get().to(handlers::git_view_file),
            )
            .route("/api/git-search", web::get().to(handlers::api_git_search))
            .route("/api/git-index", web::get().to(handlers::api_git_index))
            .route(
                "/api/git-reindex",
                web::post().to(handlers::api_git_reindex),
            )
            // IPFS tile routes
            .route("/tile/ipfs", web::get().to(handlers::ipfs_tile))
            .route("/tile/ipfs/status", web::get().to(handlers::ipfs_tile_status))
            .route("/tile/ipfs/start", web::get().to(handlers::ipfs_tile_start))
            .route("/tile/ipfs/stop", web::get().to(handlers::ipfs_tile_stop))
            .route("/tile/ipfs/restart", web::get().to(handlers::ipfs_tile_restart))
            .route("/tile/ipfs/pin/{cid}", web::get().to(handlers::ipfs_tile_pin))
            .route("/tile/ipfs/unpin/{cid}", web::get().to(handlers::ipfs_tile_unpin))
            .route("/tile/ipfs/peers", web::get().to(handlers::ipfs_tile_peers))
            .route("/tile/ipfs/peer/{peer_id}", web::get().to(handlers::ipfs_tile_peer_reputation))
            // Task attachments tile routes
            .route("/tile/task-attachments", web::get().to(handlers::task_attachments_tile))
            .route("/tile/task-attachments/status", web::get().to(handlers::task_attachments_tile_status))
            .route("/tile/task-attachments/add", web::post().to(handlers::task_attachments_add))
            // Ports: portd's registry as a tile, as IPFS posts, and as relay
            // routes. `/api/ports/assignments` is declared before
            // `/api/ports/{name}` so the literal path wins the match.
            .route("/tile/ports", web::get().to(ports::handlers::tile))
            .route(
                "/tile/ports/{name}",
                web::get().to(ports::handlers::address_page),
            )
            .route("/api/ports", web::get().to(ports::handlers::list))
            .route("/api/ports/assignments", web::get().to(ports::handlers::assignments))
            .route("/api/ports/{name}", web::get().to(ports::handlers::get))
            .route("/api/ports/{name}/tile", web::get().to(ports::handlers::tile_json))
            .route(
                "/api/ports/{name}/assignments",
                web::get().to(ports::handlers::assignments_for_port),
            )
            .route("/api/ports/{name}/share", web::post().to(ports::handlers::share))
            .route("/api/ports/{name}/assign", web::post().to(ports::handlers::assign))
            .route("/api/cid-search", web::get().to(handlers::cid_search))
            .route("/api/search/ipfs", web::get().to(handlers::search_ipfs_by_name))
            .route("/api/ipld/cid/{cid}", web::get().to(handlers::ipld_cid))
            .route("/api/ipld/resolve/{cid}", web::get().to(handlers::ipld_resolve))
            .route("/tile/sparql-query", web::get().to(handlers::sparql_query_tile))
            .route("/tile/ipld-query", web::get().to(handlers::ipld_query_tile))
            // nginx-fronts tile: every live front from nginx-fronts.service
            .route("/tile/nginx-fronts", web::get().to(handlers::nginx_fronts_tile))
            // Tile mounts (kant-tile/1). Registered after the built-in tiles so
            // their own routes keep winning; everything else below /tile/<name>
            // goes through the mount table, whose documents name the renderer.
            // The hydrated form of this deployment, measured against the
            // thirteen-component definition of done. Read-only: files, /proc
            // and environment, never a spawned command.
            .route("/hydration", web::get().to(hydration::page))
            .route("/api/hydration", web::get().to(hydration::api))
            .route("/tiles", web::get().to(tile_mount::page))
            // Every web surface in the nginx tree, and the mounts generated
            // from it, with an on-demand upstream probe.
            .route("/web-tiles", web::get().to(web_tiles::page))
            .route("/api/web-tiles", web::get().to(web_tiles::api))
            .route("/api/tiles", web::get().to(tile_mount::api_list))
            // Rebuild now, for a change the directory fingerprint cannot see.
            .route("/api/tiles/reload", web::post().to(tile_mount::api_reload))
            // One login per browser: the token becomes a cookie, and that
            // cookie is what lets a tile's buttons run a mount that executes
            // code. `POST /api/tiles/logout` takes it back.
            .route("/api/tiles/login", web::post().to(tile_mount::api_login))
            // The pipeline runner, behind that same session: nginx sends
            // `/pastebin/pipeline-api/` here instead of to :8091, so a Run
            // button starts nothing without a login and the bearer token never
            // reaches a page. See `pipeline_proxy`.
            .service(
                web::resource("/pipeline-api/{tail:.*}")
                    .route(web::get().to(pipeline_proxy::proxy))
                    .route(web::post().to(pipeline_proxy::proxy)),
            )
            // nginx's `/pastebin/run/` front: the static tiles' action forms
            // (fast-build / fast-deploy / fast-chain / ipfs publish) post here,
            // and the same session check stands in front of them.
            .service(
                web::resource("/run")
                    .route(web::get().to(pipeline_proxy::run))
                    .route(web::post().to(pipeline_proxy::run)),
            )
            .route("/api/tiles/logout", web::post().to(tile_mount::api_logout))
            // The same answer as a status code, for nginx's `auth_request`:
            // the onboard proxy in front of :8872 asks this about the page
            // request's own cookie, so that service is behind the login too.
            .route("/api/tiles/session", web::get().to(tile_mount::api_session))
            .service(
                web::resource("/api/tiles/{name}")
                    .route(web::get().to(tile_mount::api_one))
                    // A local server announces its tile here and it is mounted
                    // before the response is written. Loopback only, with
                    // `x-tile-token` = KANT_TILE_PUBLISH_TOKEN.
                    .route(web::put().to(tile_mount::api_publish))
                    .route(web::delete().to(tile_mount::api_unpublish)),
            )
            .route("/tile/{mount}", web::get().to(tile_mount::render))
            .service(
                web::resource("/tile/{mount}/{tail:.*}")
                    .route(web::get().to(tile_mount::render_tail))
                    .route(web::post().to(tile_mount::render_tail)),
            )
            // Pages reference {BASE_PATH}/static/*.js; without this service those
            // requests fall through to the paste route and 404.
            .service(actix_files::Files::new("/static", "static"))
    })
    .bind(&bind)?
    .run()
    .await
}
