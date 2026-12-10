use actix_cors::Cors;
use actix_web::{web, App, HttpServer};
use clap::{Parser, Subcommand, ValueEnum};
use model::{SplitMode, SplitProfile, SplitUnit};
use std::{env, fs, io, io::Read};
use utoipa::OpenApi;
use utoipa_swagger_ui::SwaggerUi;

mod api;
mod dasl;
mod door;
mod upload_handler;
mod svg_anim;
mod gallery;
mod forgejo;
mod forgejo_api;
mod handlers;
mod ipfs;
mod ipfs_api;
mod ipfs_daemon;
mod ipfs_index;
mod ipfs_node;
mod ipfs_refs;
mod task_attachments;
mod ipfs_tile;
mod mesh;
mod model;
mod plugin;
mod plugins;
mod rename;
// The ZOS plugins discovery found, hosted in this process (see `src/zos.rs`).
mod zos;
mod search;
mod search_core;
mod share;
mod sheaf;
mod storage;
mod summary;
mod tagging;
mod tiles;
mod berths;
mod portd;
mod view;
mod db;
mod ports;
mod blackboards;

mod archive;
mod archive_store;
mod archive_utils;
mod tantivy_search;

mod git_mount;

mod mcp_server;
mod nix_skill;
mod splitter;
// The bin compiles its own copy of the crate modules (see `mod tiles` above),
// so the executor and its namespace plumbing have to be declared here too.
mod circuit;
mod tile_executor;
mod tile_isolation;
mod wasm_tile;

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
    /// Run a ZOS plugin operation — the command `zos_server <operation>` was.
    ///
    /// With no operation, lists the plugins this server hosts and theirs.
    Zos(ZosArgs),
    SplitUrl(SplitUrlArgs),
    Profiles,
    TestShareMenu,
    RenameAllmPastes(RenameAllmPastesArgs),
    Archive(ArchiveArgs),
    /// Copy the IPFS references of another spool catalogue into this spool.
    ImportRefs(ImportRefsArgs),
}

#[derive(Parser)]
struct ZosArgs {
    /// The operation to call, e.g. `portd_health`.
    operation: Option<String>,
    /// The operation's JSON argument (default `{}`).
    args: Option<String>,
    /// Read the argument JSON from this file, or `-` for stdin.
    #[arg(long)]
    input: Option<String>,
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
    paths(handlers::create_paste, handlers::get_paste, handlers::browse),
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
        Some(Commands::Zos(args)) => {
            run_zos_cli(args)?;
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
        None => Ok(false),
    }
}

/// `kant-pastebin zos …` — the operation a `zos_server` command used to be.
///
/// The plugin is not named: operations are flat (`portd_health`), so the host
/// finds the plugin that publishes one, the way the server's command list did.
fn run_zos_cli(args: ZosArgs) -> Result<(), String> {
    let host = zos::Zos::from_env();
    let Some(operation) = args.operation else {
        if let Some(note) = host.note() {
            eprintln!("no ZOS plugins: {note}");
        }
        for (name, version, description, path, operations) in host.list() {
            println!("{name} v{version} — {description}");
            println!("  {}", operations.join("  "));
            println!("  {}", path.display());
        }
        for refusal in host.refusals() {
            eprintln!("refused: {}: {}", refusal.entry, refusal.reason);
        }
        return Ok(());
    };
    let input = match (args.input.as_deref(), args.args) {
        (Some(path), _) => read_input(Some(path))?,
        (None, Some(json)) => json,
        (None, None) => String::new(),
    };
    println!("{}", host.invoke_operation(&operation, &input)?);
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
    registry.register(Box::new(plugins::git2nora::Git2NoraPlugin::new()));
    registry.register(Box::new(plugins::nora::NoraPlugin::new()));
    registry.register(Box::new(plugins::git::GitPlugin::new()));
    registry.register(Box::new(plugins::forgejo::ForgejoPlugin::new()));
    registry.register(Box::new(plugins::pipelite::PipelitePlugin::new()));
    registry.register(Box::new(plugins::task::TaskPlugin::new()));
    // Plugin names are registry keys (a HashMap), so each is registered once.
    registry.register(Box::new(plugins::github::GitHubPlugin::new()));
    registry.register(Box::new(plugins::lean_ctx::LeanCtxPlugin::new()));
    registry.register(Box::new(plugins::lean_worker::LeanWorkerPlugin::new()));
    registry.register(Box::new(plugins::planner::PlannerPlugin::new()));
    registry.register(Box::new(plugins::portd::PortdPlugin::new()));
    registry.register(Box::new(plugins::chroot_activity::ChrootActivityPlugin::new()));
    registry.register(Box::new(plugins::resolve::ResolvePlugin::new()));
    registry.register(Box::new(plugins::shmem::ShmemPlugin::new()));
    registry.register(Box::new(plugins::sops::SopsPlugin::new()));
    registry.register(Box::new(plugins::enrichment::EnrichmentPlugin::new()));
    registry.register(Box::new(plugins::tantivy::TantivyPlugin::new()));

    // Discover and register tile plugins from TILES_DIR
    let tiles_dir = env::var("TILES_DIR").unwrap_or_default();
    if !tiles_dir.is_empty() {
        // TILE_CHROOTS = "tile:layer:lib_path,...", or just "tile" for its own
        // namespaces without a rootfs. A tile's layer is overlaid on the shared
        // read-only layers from TILE_CHROOT_BASE. A tile with an entry runs in
        // its own user/pid/mount namespace; every other tile keeps running
        // natively in this process.
        let tile_chroots = env::var("TILE_CHROOTS").ok();
        let shared_layers = tile_executor::parse_shared_layers(&env::var("TILE_CHROOT_BASE").ok());
        let loaded_tiles = tiles::discover_tiles(&tiles_dir);
        for loaded in loaded_tiles {
            let name = loaded.name().to_string();
            match tile_executor::resolve_tile_config(&name, &tile_chroots, &shared_layers) {
                Some(config) => {
                    log::info!(
                        "Registering isolated tile: {} over {} layer(s)",
                        name,
                        config.rootfs.len()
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

    // The ZOS plugins a `.so` registry names, hosted here rather than in a
    // daemon next to this one: this server is the ZOS server, so what discovery
    // found is callable from its own routes and its own command line.
    let zos_host = std::sync::Arc::new(zos::Zos::from_env());
    match zos_host.note() {
        Some(note) => log::info!("🧩 no ZOS plugins: {note}"),
        None => log::info!(
            "🧩 ZOS host: {} plugin(s) from {}",
            zos_host.list().len(),
            zos_host.registry().display()
        ),
    }
    for (name, version, _, path, operations) in zos_host.list() {
        log::info!(
            "🧩 ZOS plugin: {name} v{version} — {} operation(s) ({})",
            operations.len(),
            path.display()
        );
    }
    for refusal in zos_host.refusals() {
        log::warn!("🧩 ZOS plugin refused: {}: {}", refusal.entry, refusal.reason);
    }
    let zos_host = web::Data::new(zos_host);

    // Immutable after startup, so it is shared rather than locked.
    let registry = web::Data::new(registry);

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

    let openapi = ApiDoc::openapi();

    HttpServer::new(move || {
        let cors = Cors::default()
            .allow_any_origin()
            .allow_any_method()
            .allow_any_header()
            .max_age(3600);

        App::new()
            .wrap(cors)
            .app_data(registry.clone())
            .app_data(zos_host.clone())
            .app_data(mesh_state.clone())
            .app_data(pg_pool.clone())
            .app_data(web::PayloadConfig::new(256 * 1024 * 1024)) // 256MB max upload
            .service(SwaggerUi::new("/swagger-ui/{_:.*}").url("/openapi.json", openapi.clone()))
            .route("/", web::get().to(handlers::index))
            .route("/browse", web::get().to(handlers::browse))
            .route("/runner", web::get().to(handlers::runner_page))
            .route("/threads", web::get().to(handlers::threads))
            .route("/paste", web::post().to(handlers::create_paste))
            .route("/paste-form", web::post().to(handlers::create_paste_form))
            .route("/paste-multipart", web::post().to(handlers::create_paste_multipart))
            .route("/paste/{id}", web::get().to(handlers::get_paste))
            // The bytes the circuit's CID is a hash of, for `ipfs dag put`.
            .route(
                "/paste/{id}/circuit.cbor",
                web::get().to(handlers::paste_circuit_cbor),
            )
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
            // The forge as rows, for the forgejo tile. The typed layer is
            // src/forgejo; these are its tables served where a tile's script
            // can read them, so the tile never needs the forge's token.
            .route("/forgejo-api/health", web::get().to(forgejo_api::health))
            .route("/forgejo-api/repos", web::get().to(forgejo_api::repos))
            .route(
                "/forgejo-api/repo/{owner}/{repo}",
                web::get().to(forgejo_api::repo),
            )
            .route(
                "/forgejo-api/repo/{owner}/{repo}/issues",
                web::get().to(forgejo_api::issues),
            )
            .route(
                "/forgejo-api/repo/{owner}/{repo}/issues/{number}",
                web::get().to(forgejo_api::issue),
            )
            .route(
                "/forgejo-api/repo/{owner}/{repo}/pulls",
                web::get().to(forgejo_api::pulls),
            )
            .route("/ipfs/{cid}", web::get().to(handlers::ipfs_proxy))
            // The node's block API: this node is the store, so CI and peers
            // push blocks here instead of to a kubo daemon.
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
            .route(
                "/api/search-results-bundle",
                web::post().to(handlers::api_search_results_bundle),
            )
            .route(
                "/api/search-results-chunks",
                web::post().to(handlers::api_search_results_chunks),
            )
            .route("/api/search-doc", web::get().to(handlers::search_doc))
            .route("/api/similar/{id}", web::get().to(handlers::api_similar))
            .route("/api/bundle", web::post().to(handlers::api_bundle))
            .route("/plugin/{name}/{id}", web::post().to(handlers::run_plugin))
            .route("/plugins", web::get().to(handlers::list_plugins))
            // The ZOS plugins: what loaded, and one operation with its JSON.
            .route("/zos", web::get().to(handlers::zos_host))
            .route("/zos/{plugin}/{operation}", web::post().to(handlers::zos_invoke))
            // The .so tiles as pages: the list, one tile's default view, and
            // one tile fed a paste's content.
            .route("/tiles", web::get().to(handlers::tiles_index))
            // Any page of this server, rendered into a fixed ASCII frame.
            .route("/door", web::get().to(door::door_page))
            // The same door for clients that draw their own frame: the page's
            // text as JSON, the module that lays it out, and a page that does
            // the drawing in the browser.
            .route("/door/api", web::get().to(door::door_api))
            .route("/door/client", web::get().to(door::door_client))
            .route("/door/client.js", web::get().to(door::door_client_js))
            .route("/door/door.wasm", web::get().to(door::door_wasm))
            .route("/tile/plugin/{name}", web::get().to(handlers::tile_plugin_page))
            .route(
                "/tile/plugin/{name}/{id}",
                web::get().to(handlers::tile_plugin_page_with_paste),
            )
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
            .route("/api/version", web::get().to(handlers::api_version))
            .route("/api/diagnostics", web::get().to(handlers::api_diagnostics))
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
            // Pages reference {BASE_PATH}/static/*.js; without this service those
            // requests fall through to the paste route and 404.
            .service(actix_files::Files::new("/static", "static"))
    })
    .bind(&bind)?
    .run()
    .await
}
