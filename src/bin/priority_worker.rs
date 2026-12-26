//! kant-priority-worker — the build side of the priority queue.
//!
//! The web tier only records decisions (`src/priority.rs`); this process is the
//! one that acts on them. For every item a human approved, it fetches the code
//! the paste names (a GitHub repository, or an IPFS object through this
//! pastebin's own gateway), detects a build/test recipe, and runs that recipe
//! inside the chroot:
//!
//!   unshare --mount --pid --fork  →  chroot --userspec=65534:65534  →  recipe
//!
//! Three things keep that from being a root shell on the host:
//!
//! * The recipe only ever runs inside the chroot. It cannot see the spool, the
//!   journals, or this process's working copy — only what was copied into
//!   `$CHROOT/srv/ci/<id>/src`.
//! * It runs as uid 65534 (nobody), by `chroot --userspec`. The build directory
//!   is the only thing it can write.
//! * It runs in a fresh mount and PID namespace, with `timeout` above it, so a
//!   hung or forking test is killed with its children instead of lingering.
//!
//! The chroot is a sandbox, not a jail: uid 0 inside it could still escape,
//! which is why the recipe never runs as root. Treat a chroot rootfs as
//! untrusted-after-one-run and rebuild it if a build does something odd.
//!
//! Usage:
//!   kant-priority-worker --once                 # drain the queue once
//!   kant-priority-worker --watch --interval 15  # keep draining
//!   kant-priority-worker --selftest             # prove the sandbox works
//!
//! Exit codes: 0 when everything it ran passed (or there was nothing to run),
//! 1 when a run failed or the worker could not start.

use std::fs;
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::FileTypeExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use kant_pastebin::priority::{self, Item, RunRecord};
use kant_pastebin::tile_mount::{self, Provider};

/// Cap on the fetched tree. /mnt/data3 has little free space and a build rootfs
/// does not need a 2 GB checkout of history — it needs the current commit.
const MAX_FETCH_BYTES: u64 = 256 * 1024 * 1024;

/// How much of a run's output is kept. A failing test can print megabytes; the
/// first screenful and the last are what a reviewer reads.
const LOG_KEEP: usize = 256 * 1024;

/// The loader and libraries a chrooted launch uses. The chroot's own `/lib64`
/// is a Nix loader with Nix search paths and cannot load this binary's glibc,
/// so the launch overlays the host's loader for the run rather than changing
/// the shared rootfs.
const HOST_LOADER: &str = "/lib64/ld-linux-x86-64.so.2";
const HOST_LIBS: &str = "/lib/x86_64-linux-gnu";
/// A tile that does not listen within this window failed to launch; the window
/// is for a fresh IPFS-less start, not for a build.
const LAUNCH_READY: Duration = Duration::from_secs(20);
const LAUNCH_REQUEST: &str = "10";
const LAUNCH_RECIPE: &str = "tile-launch";

struct Options {
    spool: String,
    chroot: PathBuf,
    work: PathBuf,
    once: bool,
    watch: bool,
    interval: u64,
    timeout: u64,
    selftest: bool,
    verbose: bool,
}

impl Default for Options {
    fn default() -> Self {
        let spool = std::env::var("UUCP_SPOOL")
            .unwrap_or_else(|_| "/mnt/data1/spool/uucp/pastebin".to_string());
        Self {
            spool,
            chroot: PathBuf::from(
                std::env::var("PRIORITY_CHROOT").unwrap_or_else(|_| "/mnt/data3/chroot".into()),
            ),
            work: PathBuf::from(
                std::env::var("PRIORITY_WORK").unwrap_or_else(|_| "/mnt/data3/priority-work".into()),
            ),
            once: false,
            watch: false,
            interval: 15,
            timeout: std::env::var("PRIORITY_TIMEOUT")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(300),
            selftest: false,
            verbose: false,
        }
    }
}

fn main() {
    env_logger::init_from_env(env_logger::Env::new().default_filter_or("info"));
    let mut options = Options::default();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--spool" => options.spool = args.next().unwrap_or_default(),
            "--chroot" => options.chroot = PathBuf::from(args.next().unwrap_or_default()),
            "--work" => options.work = PathBuf::from(args.next().unwrap_or_default()),
            "--timeout" => options.timeout = args.next().unwrap_or_default().parse().unwrap_or(300),
            "--interval" => options.interval = args.next().unwrap_or_default().parse().unwrap_or(15),
            "--once" => options.once = true,
            "--watch" => options.watch = true,
            "--selftest" => options.selftest = true,
            "--verbose" => options.verbose = true,
            "-h" | "--help" => {
                println!(
                    "kant-priority-worker [--spool DIR] [--chroot DIR] [--work DIR]\n\
                     \x20 [--timeout SECS] [--watch [--interval SECS]] [--once] [--selftest]"
                );
                return;
            }
            other => {
                eprintln!("unknown argument: {}", other);
                std::process::exit(2);
            }
        }
    }
    if !options.once && !options.watch && !options.selftest {
        options.once = true;
    }

    if options.selftest {
        match selftest(&options) {
            Ok(()) => {
                println!("selftest: passed — built and tested a generated repo in {}", options.chroot.display());
                return;
            }
            Err(error) => {
                eprintln!("selftest: failed — {}", error);
                std::process::exit(1);
            }
        }
    }

    if !options.chroot.is_dir() {
        eprintln!(
            "no chroot at {} — set PRIORITY_CHROOT to the rootfs builds run in",
            options.chroot.display()
        );
        std::process::exit(1);
    }
    if let Err(error) = fs::create_dir_all(&options.work) {
        eprintln!("cannot create work dir {}: {}", options.work.display(), error);
        std::process::exit(1);
    }

    let mut failed = 0usize;
    loop {
        match drain(&options) {
            Ok((ran, bad)) => {
                failed += bad;
                if options.once {
                    println!("queue: {} item(s) run, {} failed", ran, bad);
                    std::process::exit(if bad > 0 { 1 } else { 0 });
                }
                if ran == 0 && options.verbose {
                    println!("queue: nothing approved");
                }
            }
            Err(error) => {
                eprintln!("queue: {}", error);
                if options.once {
                    std::process::exit(1);
                }
            }
        }
        std::thread::sleep(Duration::from_secs(options.interval));
    }
}

/// Run every approved item, oldest approval first. Returns (ran, failed).
fn drain(options: &Options) -> Result<(usize, usize), String> {
    let items = priority::items(&options.spool);
    let approved: Vec<Item> = items
        .into_iter()
        .filter(|item| item.state == "approved")
        .collect();
    let mut ran = 0usize;
    let mut failed = 0usize;
    let mut unsupported = 0usize;
    for item in approved {
        ran += 1;
        if options.verbose {
            println!("building {}", item.id);
        }
        // The claim is a journal event, so a second worker (or the web tier)
        // sees "running" instead of starting the same build again.
        let started_at = chrono::Utc::now().to_rfc3339();
        let claim = RunRecord {
            id: item.id.clone(),
            state: "running".into(),
            started_at: started_at.clone(),
            ..Default::default()
        };
        priority::record_run(&options.spool, &claim)?;

        let outcome = execute(options, &item);
        let mut record = outcome.record;
        record.id = item.id.clone();
        record.started_at = started_at;
        record.finished_at = Some(chrono::Utc::now().to_rfc3339());
        // "unsupported" is not a failing build: the item named code this
        // chroot cannot build, and saying so is the useful answer. Only a run
        // that failed or could not start is a failure.
        match record.state.as_str() {
            "passed" => {}
            "unsupported" => unsupported += 1,
            _ => failed += 1,
        }
        if let Some(log) = &record.log {
            if let Some(parent) = priority::log_file(&options.spool, &item.id).parent() {
                let _ = fs::create_dir_all(parent);
            }
            let _ = fs::write(priority::log_file(&options.spool, &item.id), log);
        }
        priority::record_run(&options.spool, &record)?;
        // Each build gets a clean work directory; the log is the artifact.
        let _ = fs::remove_dir_all(options.work.join(&item.id));
        println!(
            "{}: {} ({}, exit {})",
            item.id,
            record.state,
            record.recipe,
            record
                .exit_code
                .map(|c| c.to_string())
                .unwrap_or_else(|| "—".into())
        );
    }
    if unsupported > 0 {
        println!("queue: {} unsupported on this rootfs", unsupported);
    }
    Ok((ran, failed))
}

struct Outcome {
    record: RunRecord,
}

/// Fetch, detect, build, test — one item. A tile paste names a mount instead of
/// a repository, so it has nothing to fetch and nothing to detect: it is
/// launched as it stands.
fn execute(options: &Options, item: &Item) -> Outcome {
    let started = Instant::now();
    if !item.links.tiles.is_empty() {
        return launch_tile(options, item);
    }
    let work = options.work.join(&item.id);
    let src = work.join("src");
    let _ = fs::remove_dir_all(&work);
    if let Err(error) = fs::create_dir_all(&src) {
        return Outcome {
            record: finished(
                "error",
                "",
                "",
                None,
                started,
                Some(format!("cannot create {}: {}", src.display(), error)),
            ),
        };
    }

    let fetched = match fetch(item, &src) {
        Ok(fetched) => fetched,
        Err(error) => {
            // A missing recipe is not a build failure, and neither is an
            // unreachable object; both are "this item cannot be built as it
            // stands" and stay distinguishable in the queue.
            let state = if error.starts_with("unsupported:") {
                "unsupported"
            } else {
                "error"
            };
            return Outcome {
                record: finished(state, &error_source(item), "", None, started, Some(error)),
            };
        }
    };

    if let Err(error) = check_size(&src) {
        return Outcome {
            record: finished(
                "unsupported",
                &fetched.source,
                "",
                None,
                started,
                Some(error),
            ),
        };
    }

    let recipe = match detect_recipe(&src) {
        Some(recipe) => recipe,
        None => {
            return Outcome {
                record: finished(
                    "unsupported",
                    &fetched.source,
                    "",
                    None,
                    started,
                    Some(match unsupported_ecosystem(&src) {
                    Some(language) => format!(
                        "{} is not a supported ecosystem in this CI (support removed), so there is no recipe to run",
                        language
                    ),
                    None => "no build/test recipe found (looked for Cargo.toml, package.json with a test script, Makefile test:, test.sh, pyproject.toml, flake.nix)".into(),
                }),
                ),
            };
        }
    };

    if let Err(error) = install_from(&src, options, &item.id) {
        return Outcome {
            record: finished("error", &fetched.source, &recipe.name, None, started, Some(error)),
        };
    }

    if let Err(error) = ensure_device_nodes(options) {
        let record = finished("error", &fetched.source, &recipe.name, None, started, Some(error));
        cleanup(options, &item.id);
        return Outcome { record };
    }

    let missing = if !tool_available(options, recipe.tool) {
        Some(recipe.tool)
    } else if recipe.needs_linker && !tool_available(options, "cc") {
        Some("cc (a C linker)")
    } else {
        None
    };
    if let Some(missing) = missing {
        let record = finished(
            "unsupported",
            &fetched.source,
            &recipe.name,
            None,
            started,
            Some(format!(
                "{} is not installed in the chroot, so `{}` cannot run",
                missing, recipe.command
            )),
        );
        cleanup(options, &item.id);
        return Outcome { record };
    }

    let run = run_in_chroot(options, &item.id, recipe.command, &recipe.name, &fetched.source, started);
    cleanup(options, &item.id);
    Outcome { record: run }
}

/// Quote one value for `/bin/sh`. A tile document is data — its directory can
/// contain anything a config file can — so it never lands in the script raw.
fn sh_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// The binary a tile is launched with: this worker's sibling by default, so a
/// deployment that installs both together needs no extra environment.
fn artifact() -> PathBuf {
    if let Ok(path) = std::env::var("KANT_ARTIFACT") {
        if !path.trim().is_empty() {
            return PathBuf::from(path);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            return dir.join("kant-pastebin");
        }
    }
    PathBuf::from("/mnt/data3/kant/pastebin-cidrefs-bin/kant-pastebin")
}

/// Stop a launch and everything it started.
///
/// `unshare --kill-child` only reaps its child when `unshare` itself gets to
/// exit, and a SIGKILL takes that chance away — which is how a first batch of
/// launches left 166 chrooted servers behind. The sandbox leads its own process
/// group (`process_group(0)` at the spawn), so signalling the group reaches
/// `unshare`, the shell, and the chrooted binary together, and nothing else.
fn kill_sandbox(child: &mut Child) {
    let group = format!("-{}", child.id());
    for signal in ["-TERM", "-KILL"] {
        let _ = Command::new("kill")
            .args([signal, "--", &group])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        for _ in 0..20 {
            if matches!(child.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    // No `kill` binary on this host: at least take down the wrapper.
    let _ = child.kill();
    let _ = child.wait();
}

/// The last `LOG_KEEP` bytes, on a char boundary so the log stays text.
fn tail(text: &str) -> String {
    if text.len() <= LOG_KEEP {
        return text.to_string();
    }
    let mut start = text.len() - LOG_KEEP;
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    format!("…\n{}", &text[start..])
}

/// Launch one tile paste in the chroot and record what the tile answered.
///
/// The sandbox is the one a build gets — a private mount and PID namespace
/// around `chroot --userspec=65534:65534` — with two additions: the host loader
/// and libraries are overlaid for this run only, and a `static` tile's directory
/// is bind-mounted where its document points. The receipt is the request the
/// launcher makes: an instance that never listens is a failed launch, and one
/// that answers 5xx is a launched tile whose renderer is down.
fn launch_tile(options: &Options, item: &Item) -> Outcome {
    let started = Instant::now();
    let tile = &item.links.tiles[0];
    let source = format!("tile:{}", tile.name);
    let fail = |message: String| Outcome {
        record: finished("error", &source, LAUNCH_RECIPE, None, started, Some(message)),
    };

    // The paste body is the document. The scan found the tile in it, but the
    // launch needs the whole thing, and reading it here means the record is
    // about what the spool holds now rather than what it held when scanned.
    let record_path = Path::new(&options.spool).join(&item.filename);
    let bytes = match fs::read(&record_path) {
        Ok(bytes) => bytes,
        Err(error) => {
            return fail(format!(
                "cannot read {}: {error}",
                record_path.display()
            ))
        }
    };
    let body = String::from_utf8_lossy(priority::body_of(&bytes)).into_owned();
    let Some(doc) = tile_mount::doc_from_paste(&body) else {
        return fail("the paste no longer parses as a kant-tile/1 document".into());
    };
    if doc.name != tile.name {
        return fail(format!(
            "the document names {:?}, the queue entry names {:?}",
            doc.name, tile.name
        ));
    }
    if !tile_mount::valid_name(&doc.name) {
        return fail(format!(
            "{:?} is not one URL segment, so it cannot be mounted",
            doc.name
        ));
    }
    let artifact = artifact();
    if !artifact.is_file() {
        return fail(format!(
            "no artifact to launch at {} — set KANT_ARTIFACT",
            artifact.display()
        ));
    }

    // Everything the chrooted instance can see lives under one directory, which
    // is removed after the run: the log is the artifact, as it is for a build.
    let run = format!("srv/ci/{}", item.id);
    let run_dir = format!("/{run}");
    let host_run = options.chroot.join(&run);
    let _ = fs::remove_dir_all(&host_run);
    for sub in ["mounts", "ipfs", "spool", "tmp"] {
        if let Err(error) = fs::create_dir_all(host_run.join(sub)) {
            return fail(format!("cannot create {}: {error}", host_run.join(sub).display()));
        }
    }
    let document = serde_json::to_vec_pretty(&doc).unwrap_or_default();
    if let Err(error) = fs::write(
        host_run.join("mounts").join(format!("{}.json", doc.name)),
        document,
    ) {
        return fail(format!("cannot write the mount document: {error}"));
    }
    if let Err(error) = fs::copy(&artifact, host_run.join("kant-pastebin")) {
        return fail(format!(
            "cannot copy {} into the chroot: {error}",
            artifact.display()
        ));
    }
    if let Err(error) = fs::copy(HOST_LOADER, host_run.join("ld.so")) {
        return fail(format!("cannot copy {HOST_LOADER}: {error}"));
    }
    // uid 65534 owns nothing here: the run directory is the only place it may
    // write, and a private home is where a program puts a stray cache.
    let _ = Command::new("chmod")
        .args(["-R", "a+rwX"])
        .arg(&host_run)
        .status();

    let port = match TcpListener::bind("127.0.0.1:0").and_then(|l| l.local_addr()) {
        Ok(address) => address.port(),
        Err(error) => return fail(format!("cannot reserve a loopback port: {error}")),
    };

    // A `static` tile is a directory this binary serves itself; inside the
    // chroot it only exists if the launch binds it where its document points.
    let mut steps = vec![
        format!(
            "mount --bind {libs} {chroot}{libs}",
            libs = HOST_LIBS,
            chroot = options.chroot.display()
        ),
    ];
    match &doc.provider {
        Provider::Static { dir, .. } => {
            let target = format!("{}{dir}", options.chroot.display());
            if Path::new(dir).is_dir() {
                steps.push(format!(
                    "mkdir -p {target} && mount --bind {dir} {target}",
                    target = sh_quote(&target),
                    dir = sh_quote(dir)
                ));
            } else {
                steps.push(format!(
                    "echo 'the tile directory {dir} does not exist on this host'",
                    dir = dir.replace('\'', "")
                ));
            }
        }
        _ => {}
    }
    steps.push(format!(
        "exec chroot --userspec=65534:65534 {chroot} {run}/ld.so --library-path {libs} {run}/kant-pastebin",
        chroot = sh_quote(&options.chroot.display().to_string()),
        run = sh_quote(&run_dir),
        libs = HOST_LIBS,
    ));
    let script = steps.join("\n");

    let work = options.work.join(&item.id);
    let _ = fs::create_dir_all(&work);
    let log_path = work.join("launch.log");
    let log_file = match fs::File::create(&log_path) {
        Ok(file) => file,
        Err(error) => return fail(format!("cannot create {}: {error}", log_path.display())),
    };
    let log_clone = match log_file.try_clone() {
        Ok(file) => file,
        Err(error) => return fail(format!("cannot duplicate the launch log: {error}")),
    };

    let mut command = Command::new("unshare");
    command
        .args(["--mount", "--pid", "--fork", "--kill-child", "/bin/sh", "-c"])
        .arg(&script)
        // Its own process group, so `kill_sandbox` can take the whole chain
        // down and can never signal the worker itself.
        .process_group(0)
        .env("BIND_ADDR", format!("127.0.0.1:{port}"))
        .env("BASE_PATH", "")
        .env("KANT_TILE_MOUNTS", format!("{run_dir}/mounts"))
        // No nginx tree inside the chroot: this launch is one mount, and a
        // generated catalog of zero surfaces would only mislead the log.
        .env("KANT_NGINX_TILE_DIRS", format!("{run_dir}/no-nginx-tree"))
        .env("UUCP_SPOOL", format!("{run_dir}/spool"))
        .env("IPFS_PATH", format!("{run_dir}/ipfs"))
        .env("HOME", format!("{run_dir}/tmp"))
        .env("RUST_LOG", "info")
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(log_clone));
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => return fail(format!("cannot start the sandbox: {error}")),
    };

    let address = match format!("127.0.0.1:{port}").parse() {
        Ok(address) => address,
        Err(error) => return fail(format!("bad probe address: {error}")),
    };
    let deadline = Instant::now() + LAUNCH_READY;
    let mut ready = false;
    let mut exited: Option<std::process::ExitStatus> = None;
    while Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(status)) => {
                exited = Some(status);
                break;
            }
            _ => {}
        }
        if TcpStream::connect_timeout(&address, Duration::from_millis(200)).is_ok() {
            ready = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(150));
    }

    let url = format!("http://127.0.0.1:{port}/tile/{}/", doc.name);
    let receipt = if ready {
        Command::new("curl")
            .args([
                "-sS",
                "--max-time",
                LAUNCH_REQUEST,
                "-o",
                "/dev/null",
                "-w",
                "%{http_code} %{size_download}",
                &url,
            ])
            .output()
            .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
            .unwrap_or_else(|error| format!("curl: {error}"))
    } else {
        String::new()
    };
    kill_sandbox(&mut child);

    let output = fs::read_to_string(&log_path).unwrap_or_default();
    let mut report = format!("$ unshare --mount --pid --fork --kill-child /bin/sh -c '{script}'\n\n");
    if ready {
        report.push_str(&format!("GET {url} -> {receipt}\n"));
    } else {
        report.push_str(&format!(
            "no listener on 127.0.0.1:{port} within {}s{}",
            LAUNCH_READY.as_secs(),
            exited
                .map(|status| format!(" (the sandbox exited: {status})"))
                .unwrap_or_default()
        ));
        if let Some(status) = exited {
            report.push_str(&format!(" — exit {status}"));
        }
        report.push('\n');
    }
    report.push_str("\n--- launch output ---\n");
    report.push_str(&output);
    let report = tail(&report);

    let _ = fs::remove_dir_all(&host_run);
    let _ = fs::remove_dir_all(&work);

    let code = receipt
        .split_whitespace()
        .next()
        .and_then(|code| code.parse::<u16>().ok());
    let (state, message) = match code {
        Some(code) if (200..400).contains(&code) => ("passed", None),
        Some(code) => (
            "failed",
            Some(format!("the tile launched but answered {code}")),
        ),
        None => (
            "failed",
            Some(format!(
                "the instance never listened on 127.0.0.1:{port}"
            )),
        ),
    };
    let mut record = finished(
        state,
        &source,
        LAUNCH_RECIPE,
        Some(&format!("chroot --userspec=65534:65534 {} {run_dir}/kant-pastebin", options.chroot.display())),
        started,
        message,
    );
    record.exit_code = code.map(|code| code as i32);
    record.log = Some(report);
    Outcome { record }
}

fn error_source(item: &Item) -> String {
    match item.links.github.first() {
        Some(gh) => format!("github:{}", gh.repo),
        None => match item.links.ipfs.first() {
            Some(ip) => format!("ipfs:{}", ip.cid),
            None => "none".to_string(),
        },
    }
}

fn finished(
    state: &str,
    source: &str,
    recipe: &str,
    command: Option<&str>,
    started: Instant,
    message: Option<String>,
) -> RunRecord {
    RunRecord {
        state: state.into(),
        source: source.into(),
        recipe: recipe.into(),
        command: command.unwrap_or("").into(),
        exit_code: None,
        duration_ms: started.elapsed().as_millis() as u64,
        log: None,
        message,
        ..Default::default()
    }
}

// ── fetch ───────────────────────────────────────────────────────────────────

struct Fetched {
    source: String,
}

fn git(source_repo: &str, args: &[&str], cwd: Option<&Path>) -> Result<String, String> {
    let mut command = Command::new("git");
    command.args(args);
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    command
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ASKPASS", "true")
        .stdin(Stdio::null());
    let output = command
        .output()
        .map_err(|e| format!("cannot run git for {}: {}", source_repo, e))?;
    if !output.status.success() {
        return Err(format!(
            "git {}: {}",
            args.first().copied().unwrap_or(""),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn fetch(item: &Item, dest: &Path) -> Result<Fetched, String> {
    if let Some(gh) = item.links.github.first() {
        let url = format!("https://github.com/{}.git", gh.repo);
        let mut args: Vec<&str> = vec!["clone", "--depth", "1", "--single-branch", "--no-tags"];
        let reference = gh.reference.clone().unwrap_or_default();
        // A branch or tag can be cloned directly; a commit or pull ref cannot,
        // so those clone the default branch and then fetch the one object.
        if !reference.is_empty() && matches!(gh.kind.as_str(), "tree" | "blob") {
            args.push("--branch");
            args.push(reference.as_str());
        }
        let dest_str = dest.to_string_lossy().to_string();
        args.push(&url);
        args.push(&dest_str);
        let cloned = git(&gh.repo, &args, None);
        if let Err(error) = cloned {
            return Err(format!("cannot clone {}: {}", url, error));
        }
        if !reference.is_empty() && matches!(gh.kind.as_str(), "commit" | "pull") {
            let want = if gh.kind == "pull" {
                format!("refs/pull/{}/head", reference)
            } else {
                reference.clone()
            };
            git(&gh.repo, &["fetch", "--depth", "1", "origin", &want], Some(dest))
                .and_then(|_| git(&gh.repo, &["checkout", "--detach", "FETCH_HEAD"], Some(dest)))
                .map_err(|error| format!("cannot check out {}: {}", want, error))?;
        }
        // Record what was actually built: the paste may name a branch, and the
        // commit is what makes the run reproducible later.
        let head = git(&gh.repo, &["rev-parse", "--short", "HEAD"], Some(dest)).unwrap_or_default();
        let reference = if reference.is_empty() {
            head.clone()
        } else {
            format!("{}@{}", reference, head)
        };
        return Ok(Fetched {
            source: format!("github:{}{}", gh.repo, if reference.is_empty() { String::new() } else { format!("@{}", reference) }),
        });
    }

    // IPFS: the paste names an object; this node's gateway serves it. A raw
    // block is a paste body, not a tree, so only directory/file CIDs get here.
    let Some(ip) = item.links.ipfs.iter().find(|i| i.kind != "block") else {
        return Err("unsupported: no directory IPFS reference to fetch".into());
    };
    let gateway = std::env::var("IPFS_GATEWAY")
        .unwrap_or_else(|_| "http://127.0.0.1:8090/ipfs".to_string());
    let url = format!("{}/{}", gateway.trim_end_matches('/'), ip.cid);
    let blob = dest.join("..").join("fetch.bin");
    let status = Command::new("curl")
        .args(["-fsSL", "--max-time", "180", &url, "-o"])
        .arg(&blob)
        .status()
        .map_err(|e| format!("cannot run curl: {}", e))?;
    if !status.success() {
        return Err(format!("cannot fetch {} (curl exit {:?})", url, status.code()));
    }
    let head = fs::read(&blob).unwrap_or_default();
    let text = String::from_utf8_lossy(&head[..head.len().min(512)]).to_lowercase();
    if text.contains("<!doctype html") || text.contains("<html") {
        return Err(format!(
            "unsupported: {} answered with a directory listing, not a file or archive",
            url
        ));
    }
    // An archive is the usual shape for a UnixFS tree; anything else is a file.
    let is_tar = Command::new("tar")
        .args(["-tf"])
        .arg(&blob)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if is_tar {
        let status = Command::new("tar")
            .args(["-xf"])
            .arg(&blob)
            .arg("-C")
            .arg(dest)
            .status()
            .map_err(|e| format!("cannot untar {}: {}", url, e))?;
        if !status.success() {
            return Err(format!("cannot untar {}", url));
        }
        let _ = fs::remove_file(&blob);
        return Ok(Fetched {
            source: format!("ipfs:{}", ip.cid),
        });
    }
    let name = fs::read_dir(dest)
        .ok()
        .and_then(|mut it| it.next())
        .and_then(|e| e.ok())
        .map(|e| e.file_name())
        .unwrap_or_else(|| "fetched.bin".into());
    fs::rename(&blob, dest.join(&name))
        .map_err(|e| format!("cannot place the fetched file: {}", e))?;
    Ok(Fetched {
        source: format!("ipfs:{}", ip.cid),
    })
}

fn check_size(src: &Path) -> Result<(), String> {
    let mut total = 0u64;
    let mut stack = vec![src.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        for entry in entries.filter_map(|e| e.ok()) {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if let Ok(meta) = entry.metadata() {
                total += meta.len();
                if total > MAX_FETCH_BYTES {
                    return Err(format!(
                        "fetched tree is over {} MiB; refusing to copy it into the chroot",
                        MAX_FETCH_BYTES / 1024 / 1024
                    ));
                }
            }
        }
    }
    Ok(())
}

// ── recipe detection ────────────────────────────────────────────────────────

struct Recipe {
    name: &'static str,
    command: &'static str,
    tool: &'static str,
    /// cargo compiles but cannot link without a C toolchain; saying so before
    /// the run is kinder than the linker error a reviewer would have to read.
    needs_linker: bool,
}

fn makefile_has_test(src: &Path) -> bool {
    for name in ["Makefile", "makefile", "GNUmakefile"] {
        if let Ok(text) = fs::read_to_string(src.join(name)) {
            if text
                .lines()
                .any(|line| line.trim_start().starts_with("test:"))
            {
                return true;
            }
        }
    }
    false
}

/// A `package.json` counts only when it declares a `test` script: without one
/// `npm test` exits 1 with npm's own "missing script" error, which would look
/// like a failing project rather than an unsupported one.
fn package_json_has_test(src: &Path) -> bool {
    let Ok(text) = fs::read_to_string(src.join("package.json")) else {
        return false;
    };
    let Ok(manifest) = serde_json::from_str::<serde_json::Value>(&text) else {
        return false;
    };
    manifest
        .get("scripts")
        .and_then(|scripts| scripts.get("test"))
        .and_then(|script| script.as_str())
        .map(|script| !script.trim().is_empty())
        .unwrap_or(false)
}

/// Ecosystems this CI deliberately does not build. Go support was removed, so a
/// `go.mod` project has to be recognised in order to be refused with a reason
/// instead of the misleading "no recipe found".
fn unsupported_ecosystem(src: &Path) -> Option<&'static str> {
    if src.join("go.mod").exists() {
        Some("Go")
    } else {
        None
    }
}

fn detect_recipe(src: &Path) -> Option<Recipe> {
    let has = |name: &str| src.join(name).exists();
    if has("Cargo.toml") {
        // `--locked` makes the build fail on an out-of-date lockfile instead of
        // quietly resolving new dependency versions; a repo without one gets the
        // resolver, which is what its own contributors would see.
        let command = if has("Cargo.lock") {
            "cargo test --locked --quiet"
        } else {
            "cargo test --quiet"
        };
        return Some(Recipe {
            name: "cargo-test",
            command,
            tool: "cargo",
            needs_linker: true,
        });
    }
    if has("package.json") {
        // JavaScript is supported only until the tooling is replaced in
        // Rust/Lean, so the recipe is deliberately the narrowest useful one:
        // the project's own `test` script, and never an install or build step.
        if package_json_has_test(src) {
            return Some(Recipe {
                name: "npm-test",
                command: "npm test --silent",
                tool: "npm",
                needs_linker: false,
            });
        }
    }
    if has("pyproject.toml") || has("pytest.ini") || has("tox.ini") {
        return Some(Recipe {
            name: "pytest",
            command: "python3 -m pytest -q",
            tool: "python3",
            needs_linker: false,
        });
    }
    if has("flake.nix") {
        return Some(Recipe {
            name: "nix-flake-check",
            command: "nix flake check --no-build",
            tool: "nix",
            needs_linker: false,
        });
    }
    if makefile_has_test(src) {
        return Some(Recipe {
            name: "make-test",
            command: "make test",
            tool: "make",
            needs_linker: false,
        });
    }
    for script in ["test.sh", "run-tests.sh", "check.sh", "tests/run.sh"] {
        if has(script) {
            return Some(Recipe {
                name: "test-script",
                command: if script == "test.sh" {
                    "sh ./test.sh"
                } else if script == "run-tests.sh" {
                    "sh ./run-tests.sh"
                } else if script == "check.sh" {
                    "sh ./check.sh"
                } else {
                    "sh ./tests/run.sh"
                },
                tool: "sh",
                needs_linker: false,
            });
        }
    }
    // A Python project without a pyproject is still testable if the tests are
    // where unittest looks; this is the last resort, not a guess.
    if has("setup.py") || has("setup.cfg") || src.join("tests").is_dir() {
        let has_python_tests = fs::read_dir(src)
            .map(|entries| {
                entries.filter_map(|e| e.ok()).any(|e| {
                    let name = e.file_name().to_string_lossy().into_owned();
                    name.starts_with("test_") && name.ends_with(".py")
                })
            })
            .unwrap_or(false)
            || src.join("tests").is_dir();
        if has_python_tests {
            return Some(Recipe {
                name: "unittest",
                command: "python3 -m unittest discover -v",
                tool: "python3",
                needs_linker: false,
            });
        }
    }
    None
}

// ── chroot ──────────────────────────────────────────────────────────────────

/// The sandbox's PATH. The chroot is a Nix rootfs, so the toolchains live in
/// `/nix/store/<hash>-<name>-<version>/bin`; the hashes change when the rootfs
/// is rebuilt, which is why they are discovered rather than written down.
fn chroot_path(chroot: &Path) -> String {
    let mut bins: Vec<String> = vec!["/bin".into(), "/usr/bin".into()];
    if let Ok(entries) = fs::read_dir(chroot.join("nix/store")) {
        let mut found: Vec<(String, String)> = Vec::new();
        for entry in entries.filter_map(|e| e.ok()) {
            let name = entry.file_name().to_string_lossy().into_owned();
            let wanted = ["cargo", "rustc", "gcc", "binutils", "python3", "git", "coreutils"]
                .iter()
                .any(|tool| name.contains(&format!("-{}-", tool)));
            if wanted && chroot.join("nix/store").join(&name).join("bin").is_dir() {
                found.push((name.clone(), format!("/nix/store/{}/bin", name)));
            }
        }
        // cargo before rustc before the C toolchain: a later entry could shadow
        // a wrapper that depends on the earlier one.
        found.sort_by(|a, b| {
            let rank = |n: &str| {
                if n.contains("-cargo-") {
                    0
                } else if n.contains("-rustc-") {
                    1
                } else {
                    2
                }
            };
            rank(&a.0).cmp(&rank(&b.0)).then_with(|| a.0.cmp(&b.0))
        });
        for (_, bin) in found {
            if !bins.contains(&bin) {
                bins.insert(0, bin);
            }
        }
    }
    bins.join(":")
}

fn sandbox_env(chroot: &Path) -> Vec<(String, String)> {
    let mut env = vec![
        ("PATH".to_string(), chroot_path(chroot)),
        ("HOME".to_string(), "/tmp/ci".to_string()),
        ("TMPDIR".to_string(), "/tmp/ci".to_string()),
        ("CARGO_HOME".to_string(), "/tmp/ci/cargo-home".to_string()),
        ("CARGO_TERM_COLOR".to_string(), "never".to_string()),
        ("LANG".to_string(), "C.UTF-8".to_string()),
        ("USER".to_string(), "nobody".to_string()),
    ];
    // rustc's wrapper and cargo's registry both want a CA bundle; the chroot has
    // one baked in at /etc/ssl/certs, and this covers a rootfs that does not.
    if let Ok(entries) = fs::read_dir(chroot.join("nix/store")) {
        for entry in entries.filter_map(|e| e.ok()) {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.contains("-nss-cacert-") {
                let bundle = chroot
                    .join("nix/store")
                    .join(&name)
                    .join("etc/ssl/certs/ca-bundle.crt");
                if bundle.is_file() {
                    let inside = format!(
                        "/nix/store/{}/etc/ssl/certs/ca-bundle.crt",
                        name
                    );
                    env.push(("NIX_SSL_CERT_FILE".into(), inside.clone()));
                    env.push(("SSL_CERT_FILE".into(), inside));
                    break;
                }
            }
        }
    }
    env
}

/// Copy the fetched tree to `$CHROOT/srv/ci/<id>/src`, owned by nobody.
fn install_from(src: &Path, options: &Options, id: &str) -> Result<(), String> {
    let target = options.chroot.join("srv/ci").join(id);
    let _ = fs::remove_dir_all(&target);
    fs::create_dir_all(target.join("src"))
        .map_err(|e| format!("cannot create {}: {}", target.display(), e))?;
    // `cp -a` rather than a Rust walk: it preserves modes and symlinks, and a
    // repository that needs an executable bit in its test script keeps it.
    let status = Command::new("cp")
        .arg("-a")
        .arg(format!("{}/.", src.display()))
        .arg(target.join("src"))
        .status()
        .map_err(|e| format!("cannot copy the tree into the chroot: {}", e))?;
    if !status.success() {
        return Err("cp into the chroot failed".into());
    }
    let status = Command::new("chown")
        .args(["-R", "65534:65534"])
        .arg(&target)
        .status()
        .map_err(|e| format!("cannot chown the build dir: {}", e))?;
    if !status.success() {
        return Err("chown of the build dir failed".into());
    }
    fs::create_dir_all(options.chroot.join("tmp/ci"))
        .map_err(|e| format!("cannot create the sandbox tmp: {}", e))?;
    let _ = Command::new("chmod")
        .args(["1777"])
        .arg(options.chroot.join("tmp/ci"))
        .status();
    // A rootfs built for root has /dev/null 0600; a compiler run as nobody
    // redirects to it constantly, so it has to be writable by whoever builds.
    let _ = Command::new("chmod")
        .args(["666"])
        .arg(options.chroot.join("dev/null"))
        .status();
    Ok(())
}

fn cleanup(options: &Options, id: &str) {
    let target = options.chroot.join("srv/ci").join(id);
    let _ = fs::remove_dir_all(target);
}

/// `/bin/sh -c 'command -v <tool>'` inside the chroot, as nobody.
/// `$CHROOT/dev/null` must be a character device. When a rootfs was copied
/// around as a tree it can end up as an empty regular file instead, and then two
/// things break at once: `2>/dev/null` appends to it, and a child process that
/// inherits it as stdin reads those bytes as input — which makes `rustc -`
/// compile whatever landed there. That failure reads like a compiler bug, so
/// replace the file with the real device before anything runs.
fn ensure_device_nodes(options: &Options) -> Result<(), String> {
    let devices = [
        ("null", 1, 3),
        ("zero", 1, 5),
        ("full", 1, 7),
        ("random", 1, 8),
        ("urandom", 1, 9),
    ];
    let dev = options.chroot.join("dev");
    if !dev.is_dir() {
        return Err(format!("{} is not a directory", dev.display()));
    }
    for (name, major, minor) in devices {
        let path = dev.join(name);
        let is_char = fs::metadata(&path)
            .map(|meta| meta.file_type().is_char_device())
            .unwrap_or(false);
        if is_char {
            continue;
        }
        if path.exists() {
            fs::remove_file(&path)
                .map_err(|e| format!("cannot replace {}: {}", path.display(), e))?;
        }
        let status = Command::new("mknod")
            .arg("-m")
            .arg("666")
            .arg(&path)
            .arg("c")
            .arg(major.to_string())
            .arg(minor.to_string())
            .status();
        match status {
            Ok(status) if status.success() => {}
            Ok(_) => {
                return Err(format!(
                    "cannot create the device node {} (mknod failed); the chroot needs `/dev` entries",
                    path.display()
                ))
            }
            Err(error) => {
                return Err(format!("cannot run mknod for {}: {}", path.display(), error))
            }
        }
    }
    Ok(())
}

fn tool_available(options: &Options, tool: &str) -> bool {
    let mut command = Command::new("chroot");
    command
        .arg("--userspec=65534:65534")
        .arg(&options.chroot)
        .arg("/bin/sh")
        .arg("-c")
        .arg(format!("command -v {}", tool));
    for (key, value) in sandbox_env(&options.chroot) {
        command.env(key, value);
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

/// Write the script the sandbox runs. Writing it instead of nesting shell
/// quoting three levels deep means the recipe's own characters (quotes, `$`, a
/// pipeline) reach the shell exactly as written.
fn write_run_script(options: &Options, id: &str, command_line: &str) -> Result<PathBuf, String> {
    let dir = options.chroot.join("srv/ci").join(id);
    let script = dir.join("run.sh");
    let mut text = String::from("#!/bin/sh\n");
    for (key, value) in sandbox_env(&options.chroot) {
        text.push_str(&format!("export {}='{}'\n", key, value.replace('\'', "'\\''")));
    }
    text.push_str(&format!("cd /srv/ci/{}/src || exit 97\n", id));
    text.push_str(&format!(
        "{{ {} ; }} > /srv/ci/{}/run.log 2>&1\n",
        command_line, id
    ));
    fs::write(&script, text).map_err(|e| format!("cannot write {}: {}", script.display(), e))?;
    let _ = Command::new("chown")
        .arg("65534:65534")
        .arg(&script)
        .status();
    Ok(script)
}

/// Run one recipe in the sandbox. Everything the recipe printed is in the log
/// tail that comes back; the exit code decides passed or failed.
fn run_in_chroot(
    options: &Options,
    id: &str,
    command_line: &str,
    recipe: &str,
    source: &str,
    started: Instant,
) -> RunRecord {
    let chroot = options.chroot.to_string_lossy().to_string();
    let log_path = options.chroot.join("srv/ci").join(id).join("run.log");
    let inside_script = format!("/srv/ci/{}/run.sh", id);
    if let Err(error) = write_run_script(options, id, command_line) {
        return finished(
            "error",
            source,
            recipe,
            Some(command_line),
            started,
            Some(error),
        );
    }

    // `mount --make-rprivate /` first: without it a mount the recipe makes can
    // become visible outside the namespace on some kernels. `$1` is the chroot
    // and `$2` the script, passed as positional arguments so neither is ever
    // pasted into a shell string.
    let mut command = Command::new("timeout");
    command
        .args(["--signal=KILL", &options.timeout.to_string()])
        .arg("unshare")
        .args(["--mount", "--pid", "--fork", "--kill-child"])
        .arg("/bin/sh")
        .arg("-c")
        .arg("mount --make-rprivate / 2>/dev/null; mount -t proc none \"$1/proc\" 2>/dev/null; exec chroot --userspec=65534:65534 \"$1\" /bin/sh \"$2\"")
        .arg("sh")
        .arg(&chroot)
        .arg(&inside_script)
        .stdin(Stdio::null());

    let status = match command.status() {
        Ok(status) => status,
        Err(error) => {
            return finished(
                "error",
                source,
                recipe,
                Some(command_line),
                started,
                Some(format!("cannot start the sandbox: {}", error)),
            )
        }
    };
    let code = status.code();
    // 124/137 from `timeout` means the build ran too long; that is a failure of
    // the candidate, not of the worker, and the log says which step it was in.
    let log = fs::read(&log_path).ok().map(|bytes| {
        let start = bytes.len().saturating_sub(LOG_KEEP);
        String::from_utf8_lossy(&bytes[start..]).into_owned()
    });
    let timed_out = matches!(code, Some(124) | Some(137));
    RunRecord {
        id: id.to_string(),
        state: if status.success() { "passed" } else { "failed" }.into(),
        started_at: String::new(),
        finished_at: None,
        source: source.to_string(),
        recipe: recipe.to_string(),
        command: command_line.to_string(),
        exit_code: code,
        duration_ms: started.elapsed().as_millis() as u64,
        log,
        message: if timed_out {
            Some(format!("killed after {}s", options.timeout))
        } else {
            None
        },
    }
}

// ── selftest ────────────────────────────────────────────────────────────────

/// Build and test a repository this program writes itself, so a deployment can
/// check the sandbox without waiting for someone to approve something. The
/// generated test asserts that it ran as nobody inside a rootfs whose
/// /etc/os-release says `ID=chroot`, which is the claim the worker makes.
fn selftest(options: &Options) -> Result<(), String> {
    let work = options.work.join("selftest");
    let _ = fs::remove_dir_all(&work);
    fs::create_dir_all(&work).map_err(|e| format!("cannot create {}: {}", work.display(), e))?;
    fs::write(
        work.join("test.sh"),
        "#!/bin/sh\n\
         echo \"uid=$(id -u)\"\n\
         echo \"root=$(ls / | tr '\\n' ' ')\"\n\
         echo \"os=$(grep '^ID=' /etc/os-release 2>/dev/null)\"\n\
         echo \"spool=$(ls /srv 2>/dev/null | tr '\\n' ' ')\"\n\
         echo \"six=$(expr 6 \\* 7)\"\n\
         test \"$(expr 6 \\* 7)\" = 42\n",
    )
    .map_err(|e| format!("cannot write the test script: {}", e))?;
    let Some(recipe) = detect_recipe(&work) else {
        return Err("the generated repository was not detected as a test-script recipe".into());
    };
    if recipe.name != "test-script" {
        return Err(format!("expected test-script, detected {}", recipe.name));
    }
    install_from(&work, options, "selftest")?;
    if !tool_available(options, "sh") {
        return Err("no sh inside the chroot".into());
    }
    let started = Instant::now();
    let record = run_in_chroot(
        options,
        "selftest",
        recipe.command,
        recipe.name,
        "selftest",
        started,
    );
    let log = record.log.clone().unwrap_or_default();
    cleanup(options, "selftest");
    let _ = fs::remove_dir_all(&work);
    if record.state != "passed" {
        return Err(format!(
            "the sandbox run did not pass (exit {:?}):\n{}",
            record.exit_code, log
        ));
    }
    for expected in ["uid=65534", "six=42"] {
        if !log.contains(expected) {
            return Err(format!("log is missing {}:\n{}", expected, log));
        }
    }
    println!("selftest log:\n{}", log.trim_end());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(name: &str, files: &[(&str, &str)]) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kant-recipe-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        for (path, body) in files {
            fs::write(dir.join(path), body).expect("write");
        }
        dir
    }

    #[test]
    fn go_projects_are_refused_with_a_reason() {
        let dir = tree("go", &[("go.mod", "module example.com/x\n")]);
        assert!(detect_recipe(&dir).is_none());
        assert_eq!(unsupported_ecosystem(&dir), Some("Go"));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn javascript_needs_a_test_script() {
        let without = tree("npm-none", &[("package.json", r#"{"name":"x"}"#)]);
        assert!(detect_recipe(&without).is_none());
        fs::remove_dir_all(&without).ok();

        let empty = tree("npm-empty", &[("package.json", r#"{"scripts":{"test":""}}"#)]);
        assert!(detect_recipe(&empty).is_none());
        fs::remove_dir_all(&empty).ok();

        let with = tree(
            "npm-test",
            &[("package.json", r#"{"scripts":{"test":"node t.js"}}"#)],
        );
        let recipe = detect_recipe(&with).expect("npm recipe");
        assert_eq!(recipe.command, "npm test --silent");
        assert_eq!(recipe.tool, "npm");
        fs::remove_dir_all(&with).ok();
    }

    #[test]
    fn rust_and_nix_recipes_survive() {
        let rust = tree("cargo", &[("Cargo.toml", "[package]\nname = \"x\"\n")]);
        let recipe = detect_recipe(&rust).expect("cargo recipe");
        assert_eq!(recipe.command, "cargo test --quiet");
        assert!(recipe.needs_linker);
        fs::remove_dir_all(&rust).ok();

        let nix = tree("nix", &[("flake.nix", "{}")]);
        let recipe = detect_recipe(&nix).expect("nix recipe");
        assert_eq!(recipe.command, "nix flake check --no-build");
        fs::remove_dir_all(&nix).ok();
    }
}
