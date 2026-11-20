//! Tile Isolation — spawn tiles in full user-namespace containers
//!
//! Each tile runs in a child process with:
//! - CLONE_NEWUSER:  separate UID namespace (tile sees itself as root)
//! - CLONE_NEWPID:   separate PID namespace (tile is PID 1 inside)
//! - CLONE_NEWNS:    separate mount namespace, and a rootfs when one is given
//!
//! The parent process communicates with the child via pipes (stdin/stdout).
//! The child enters its rootfs if it has one, loads the tile .so via libc
//! dlopen, executes tile_render, and writes the JSON result back.

use std::ffi::{CStr, CString};
use std::os::raw::c_char;
use std::os::unix::io::RawFd;
use std::os::unix::io::OwnedFd;
use std::os::fd::{AsRawFd, FromRawFd};
use std::path::{Path, PathBuf};

use nix::mount::MsFlags;
use nix::sched::CloneFlags;
use nix::unistd;
use nix::libc;

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Configuration for how a tile should be isolated.
#[derive(Debug, Clone)]
pub struct TileConfig {
    /// Absolute path to the tile's shared library: inside the merged root when
    /// there is one, on this filesystem when there is not.
    pub lib_path: PathBuf,
    /// Layers of the tile's rootfs, most specific first. Empty means no rootfs.
    ///
    /// A tile does not get a whole system of its own. It gets its own small
    /// layer — its `.so`, its data — and inherits everything else from layers
    /// shared with the other tiles, read-only, overlaid into one tree with a
    /// private tmpfs on top for anything it writes.
    pub rootfs: Vec<PathBuf>,
    /// Whether to run this tile natively (no namespace isolation).
    pub native: bool,
    /// The address and port that belong to this process alone.
    ///
    /// portd will own this once the pastebin talks to it; until then the berth
    /// is allocated here and handed to the child, so a chrooted tile can name
    /// its own socket instead of sharing an address with every other tile.
    pub berth: Option<crate::berths::Berth>,
}

impl Default for TileConfig {
    fn default() -> Self {
        Self {
            // Filled from the tile that was actually discovered, unless a
            // `TILE_CHROOTS` entry names the path inside its rootfs.
            lib_path: PathBuf::new(),
            rootfs: Vec::new(),
            native: false,
            berth: None,
        }
    }
}

/// The result of spawning a tile execution.
pub struct TileHandle {
    child_pid: Option<nix::unistd::Pid>,
    to_child: Option<OwnedFd>,
    from_child: Option<OwnedFd>,
    native: bool,
}

/// Spawn a tile execution in an isolated namespace.
pub fn spawn_tile_execution(cfg: &TileConfig) -> Result<TileHandle, String> {
    if cfg.native {
        return spawn_native(cfg);
    }

    // Create pipes for IPC using raw libc. The parent writes tile input on
    // `to_child_w` and reads the tile's JSON answer from `from_child_r`; the
    // child inherits the other two ends and wires them to stdin/stdout.
    let mut p1 = std::mem::MaybeUninit::<[libc::c_int; 2]>::uninit();
    let mut p2 = std::mem::MaybeUninit::<[libc::c_int; 2]>::uninit();
    let (to_child_r, to_child_w, from_child_r, from_child_w) = unsafe {
        libc::pipe2(p1.as_mut_ptr() as *mut libc::c_int, 0);
        libc::pipe2(p2.as_mut_ptr() as *mut libc::c_int, 0);
        (
            p1.assume_init()[0],
            p1.assume_init()[1],
            p2.assume_init()[0],
            p2.assume_init()[1],
        )
    };

    // The child cannot be mapped into its user namespace by itself: the
    // parent writes the maps. Until that happens it has no uid to write files
    // with, so it waits for one byte here rather than racing ahead.
    let mut p3 = std::mem::MaybeUninit::<[libc::c_int; 2]>::uninit();
    let (start_r, start_w) = unsafe {
        libc::pipe2(p3.as_mut_ptr() as *mut libc::c_int, 0);
        (p3.assume_init()[0], p3.assume_init()[1])
    };

    let flags = CloneFlags::CLONE_NEWUSER
        | CloneFlags::CLONE_NEWPID
        | CloneFlags::CLONE_NEWNS;

    // The child keeps running on this buffer after this call returns, so the
    // stack is leaked on purpose rather than dropped with the frame.
    let mut stack: &'static mut [u8] = Box::leak(vec![0u8; 65536].into_boxed_slice());

    let child_pid = unsafe {
        nix::sched::clone(
        Box::new(move || {
            // stdin/stdout become the pipe ends the parent holds the other side of.
            unsafe {
                libc::dup2(to_child_r, 0);
                libc::dup2(from_child_w, 1);
                libc::close(to_child_w);
                libc::close(from_child_r);
                libc::close(start_w);
            }

            // Wait for the parent to map this process into the user namespace:
            // one byte means mapped, EOF means it could not and we must not run.
            let mut go = 0u8;
            let got = unsafe {
                libc::read(start_r, &mut go as *mut u8 as *mut libc::c_void, 1)
            };
            unsafe { libc::close(start_r) };
            if got != 1 {
                eprintln!("not mapped into the user namespace");
                std::process::exit(1);
            }

            let root = match setup_namespace_mounts(&cfg.rootfs) {
                Ok(root) => root,
                Err(e) => {
                    eprintln!("namespace mounts: {}", e);
                    std::process::exit(1);
                }
            };

            // The layers were mounted and merged before this point, so entering
            // the merge is what makes them a single tree for the tile.
            if let Some(root) = root {
                if let Err(e) = unistd::chroot(root.as_path()) {
                    eprintln!("chroot {}: {}", root.display(), e);
                    std::process::exit(1);
                }
            }

            let _ = unistd::chdir("/");

            // Set LD_LIBRARY_PATH to chroot libs before dlopen
            let ld_path = CString::new("LD_LIBRARY_PATH=/lib:/usr/lib").unwrap();
            unsafe { libc::putenv(ld_path.into_raw()) };

            // The process's own address and port, so a tile that wants to
            // listen does not have to guess or share. Nothing here makes the
            // child listen: a door that only renders never opens a socket.
            if let Some(berth) = &cfg.berth {
                export_berth(berth);
            }

            // Read input JSON
            let payload = match read_input_json() {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("read input: {}", e);
                    std::process::exit(1);
                }
            };
            let (input, meta) = split_payload(&payload);

            // Load tile .so via libc dlopen. `RTLD_GLOBAL` alone is not a mode
            // glibc accepts — a binding mode is required alongside it. The path
            // must be NUL-terminated: a `&str` is not, and handing its pointer
            // to dlopen reads past the end of it.
            let lib_path = match CString::new(cfg.lib_path.to_string_lossy().as_bytes()) {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("lib path: {}", e);
                    std::process::exit(1);
                }
            };
            let lib = match unsafe {
                libc::dlopen(lib_path.as_ptr(), libc::RTLD_NOW | libc::RTLD_GLOBAL)
            } {
                ptr if ptr.is_null() => {
                    eprintln!("dlopen failed: {}", dlerror_message());
                    std::process::exit(1);
                }
                ptr => ptr,
            };

            match call_tile_render(lib, input, meta) {
                Ok(result) => {
                    if let Err(e) = write_output_json(1, &result) {
                        eprintln!("write output: {}", e);
                    }
                }
                Err(e) => {
                    eprintln!("tile_render: {}", e);
                    let _ = write_output_json(1, &format!("{{\"error\":\"{}\"}}", e));
                }
            }

            0isize
        }),
        stack,
        flags,
        // Without an exit signal the child is not waitable at all: no zombie,
        // no SIGCHLD, and `waitpid` fails ECHILD.
        Some(libc::SIGCHLD),
        )
    }
    .map_err(|e| format!("clone: {}", e))?;

    // The parent keeps only its own ends of the two pipes.
    // The parent keeps only its own ends of the two pipes.
    unsafe {
        libc::close(to_child_r);
        libc::close(from_child_w);
        libc::close(start_r);
    }

    if let Err(e) = write_id_maps(child_pid.as_raw()) {
        // Closing the start pipe without a byte tells the child to give up.
        unsafe { libc::close(start_w) };
        let mut status = 0;
        unsafe { libc::waitpid(child_pid.as_raw(), &mut status, 0) };
        return Err(e);
    }
    unsafe {
        libc::write(start_w, b"1".as_ptr() as *const libc::c_void, 1);
        libc::close(start_w);
    }

    Ok(TileHandle {
        child_pid: Some(child_pid),
        to_child: Some(unsafe { OwnedFd::from_raw_fd(to_child_w) }),
        from_child: Some(unsafe { OwnedFd::from_raw_fd(from_child_r) }),
        native: false,
    })
}

/// Put a berth into this process's environment, where the tile it is about to
/// dlopen can read it.
///
/// `putenv` rather than a fresh environment because the child is a fork, not an
/// exec: its environment is already the parent's, and nothing outside this
/// process is affected by adding to it.
fn export_berth(berth: &crate::berths::Berth) -> usize {
    let mut exported = 0;
    for (key, value) in berth.env() {
        if let Ok(pair) = CString::new(format!("{key}={value}")) {
            // The CString is handed to the environment, which keeps the
            // pointer: leaking it is what `putenv` requires.
            unsafe { libc::putenv(pair.into_raw()) };
            exported += 1;
        }
    }
    exported
}

/// Map this process's uid and gid into the child's new user namespace.
///
/// Without a mapping the child's filesystem identity is the unnamed 65534, and
/// mkdir in a filesystem it mounted itself fails `EOVERFLOW` — which is how the
/// overlay's upper directory could not be created at all.
fn write_id_maps(child: libc::pid_t) -> Result<(), String> {
    let uid = unsafe { libc::getuid() };
    let gid = unsafe { libc::getgid() };

    // An unprivileged gid_map write is only allowed after setgroups is denied.
    let _ = std::fs::write(format!("/proc/{}/setgroups", child), "deny");
    std::fs::write(format!("/proc/{}/uid_map", child), format!("0 {} 1\n", uid))
        .map_err(|e| format!("map uid {} in the tile namespace: {}", uid, e))?;
    std::fs::write(format!("/proc/{}/gid_map", child), format!("0 {} 1\n", gid))
        .map_err(|e| format!("map gid {} in the tile namespace: {}", gid, e))?;
    Ok(())
}

/// Write tile input JSON to the child process.
/// Send the tile its input and its metadata.
///
/// The tile ABI is one C string, so the pipe carries two NUL-terminated
/// strings: content first, then the paste's header as JSON. The child splits
/// them and only hands the second to a tile that exports `tile_render_meta` —
/// so a tile written against the one-string ABI reads content up to the first
/// NUL, which is byte-for-byte what it read before.
pub fn write_input(
    handle: &mut TileHandle,
    input_json: &str,
    meta_json: &str,
) -> Result<(), String> {
    let fd = handle.to_child.as_ref().ok_or("to_child not available")?;
    let mut payload = Vec::with_capacity(input_json.len() + meta_json.len() + 2);
    payload.extend_from_slice(input_json.as_bytes());
    payload.push(0);
    payload.extend_from_slice(meta_json.as_bytes());
    payload.push(0);

    // A pipe write may be partial, and the child reads until EOF.
    let mut written = 0;
    while written < payload.len() {
        match unistd::write(fd, &payload[written..]) {
            Ok(0) => return Err("write to child: no progress".to_string()),
            Ok(n) => written += n,
            Err(e) => return Err(format!("write to child: {}", e)),
        }
    }

    // EOF is how the child learns the payload is complete, and it is the end of
    // *our* handle that sends it: leaving this open deadlocked every isolated
    // tile — the child waited for the rest of its input, we waited for its
    // answer. Dropping the write end is part of writing the input.
    handle.to_child = None;
    Ok(())
}

/// Split a tile payload into content and metadata at the first NUL. A payload
/// with no NUL is all content, which is what an older parent sent.
fn split_payload(payload: &str) -> (&str, &str) {
    match payload.split_once('\0') {
        Some((input, meta)) => (input, meta.trim_end_matches('\0')),
        None => (payload, ""),
    }
}

/// Read tile result JSON from the child process.
pub fn read_result(handle: &mut TileHandle) -> Result<String, String> {
    let fd = handle
        .from_child
        .as_ref()
        .ok_or("from_child not available")?
        .as_raw_fd();
    let mut output = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match unistd::read(fd, &mut buf) {
            Ok(0) => break,
            Ok(n) => output.extend_from_slice(&buf[..n]),
            Err(_) => continue, // retry on all errors (EAGAIN/EINTR/others)
        }
    }
    String::from_utf8(output).map_err(|e| format!("decode output: {}", e))
}

/// Wait for child to finish.
pub fn wait_finish(handle: &mut TileHandle) -> Result<(), String> {
    if let Some(pid) = handle.child_pid.take() {
        nix::sys::wait::waitpid(Some(pid), None).map_err(|e| format!("wait child: {}", e))?;
    }
    Ok(())
}

/// Clean up pipe fds. Consumes the handle: dropping the `OwnedFd`s closes them.
pub fn cleanup_pipes(handle: TileHandle) {
    drop(handle.to_child);
    drop(handle.from_child);
}

// ---------------------------------------------------------------------------
// Namespace setup
// ---------------------------------------------------------------------------

/// Prepare the child's filesystem. `root` is the rootfs it will enter, if any.
///
/// The mounts are made at `root`'s own paths rather than at this process's
/// Where the merge of the layers is assembled. A mount point cannot live inside
/// the tree it is made of, so it sits here; every child has its own mount
/// namespace, so they can all use the same path without meeting.
const UNION_SCRATCH: &str = "/tmp/.kant-union";
/// A tile gets a writable /tmp of its own; bound so a tile that allocates cannot
/// take the machine's memory with it.
const UNION_SIZE: &str = "size=64m";

/// Build the child's root from its layers and return the directory to chroot
/// into, or `None` when the tile keeps this filesystem.
///
/// The layers are overlaid, most specific first, with a private tmpfs for the
/// upper — so a tile sees its own files on top of the shared ones it inherits,
/// and anything it writes dies with it. `/proc`, `/dev` and `/tmp` are mounted
/// inside the merged tree, never on the host's own directories.
fn setup_namespace_mounts(layers: &[PathBuf]) -> Result<Option<PathBuf>, String> {
    // Cut this namespace off from the host's before mounting anything. `clone`
    // copies the parent's propagation type, and on a systemd host `/` is
    // shared, so without this the mounts below would also appear on the host.
    nix::mount::mount(
        None::<&str>,
        "/",
        None::<&str>,
        MsFlags::MS_REC | MsFlags::MS_PRIVATE,
        None::<&str>,
    )
    .map_err(|e| format!("make / private: {}", e))?;

    // Without layers the tile keeps this filesystem: isolation of *the
    // filesystem* is what a rootfs is for.
    if layers.is_empty() {
        return Ok(None);
    }

    for layer in layers {
        if !layer.is_dir() {
            return Err(format!("rootfs layer {} is not a directory", layer.display()));
        }
    }

    // An unprivileged user namespace refuses `devtmpfs`, and a tile needs no
    // devices; a tmpfs for the union's own bookkeeping is all this is.
    std::fs::create_dir_all(UNION_SCRATCH)
        .map_err(|e| format!("create {}: {}", UNION_SCRATCH, e))?;
    nix::mount::mount(
        Some("tmpfs"),
        UNION_SCRATCH,
        Some("tmpfs"),
        MsFlags::empty(),
        Some(UNION_SIZE),
    )
    .map_err(|e| format!("mount tmpfs on {}: {}", UNION_SCRATCH, e))?;

    let upper = format!("{}/upper", UNION_SCRATCH);
    let work = format!("{}/work", UNION_SCRATCH);
    let merged = PathBuf::from(format!("{}/root", UNION_SCRATCH));
    for dir in [&upper, &work] {
        std::fs::create_dir_all(dir).map_err(|e| format!("create {}: {}", dir, e))?;
    }
    std::fs::create_dir_all(&merged)
        .map_err(|e| format!("create {}: {}", merged.display(), e))?;

    let lower = layers
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join(":");
    let opts = format!("lowerdir={},upperdir={},workdir={}", lower, upper, work);
    nix::mount::mount(
        Some("overlay"),
        &merged,
        Some("overlay"),
        MsFlags::empty(),
        Some(opts.as_str()),
    )
    .map_err(|e| format!("overlay {}: {}", opts, e))?;

    let proc_dir = merged.join("proc");
    let dev_dir = merged.join("dev");
    let tmp_dir = merged.join("tmp");
    for dir in [&proc_dir, &dev_dir, &tmp_dir] {
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("create {}: {}", dir.display(), e))?;
    }

    nix::mount::mount(
        Some("proc"),
        &proc_dir,
        Some("proc"),
        MsFlags::empty(),
        None::<&str>,
    )
    .map_err(|e| format!("mount proc: {}", e))?;

    nix::mount::mount(
        Some("tmpfs"),
        &dev_dir,
        Some("tmpfs"),
        MsFlags::empty(),
        None::<&str>,
    )
    .map_err(|e| format!("mount tmpfs on {}: {}", dev_dir.display(), e))?;

    nix::mount::mount(
        Some("tmpfs"),
        &tmp_dir,
        Some("tmpfs"),
        MsFlags::empty(),
        Some(UNION_SIZE),
    )
    .map_err(|e| format!("mount tmpfs on {}: {}", tmp_dir.display(), e))?;

    Ok(Some(merged))
}

// ---------------------------------------------------------------------------
// FFI: call tile_render via libc dlopen
// ---------------------------------------------------------------------------

/// The current dynamic-loader error, cleared as `dlerror(3)` requires.
fn dlerror_message() -> String {
    unsafe {
        let ptr = libc::dlerror();
        if ptr.is_null() {
            "unknown dynamic-loader error".to_string()
        } else {
            CStr::from_ptr(ptr).to_string_lossy().into_owned()
        }
    }
}

/// Call tile_render from a dlopen'd shared library handle.
fn call_tile_render(lib: *mut libc::c_void, input_json: &str, meta_json: &str) -> Result<String, String> {
    let name = CString::new("tile_render").map_err(|e| format!("CString: {}", e))?;
    let render = unsafe { libc::dlsym(lib, name.as_ptr()) };

    if render.is_null() {
        return Err(format!("symbol tile_render not found: {}", dlerror_message()));
    }

    let free_fn: Option<unsafe extern "C" fn(*mut libc::c_char)> = {
        let name = CString::new("tile_free_result").map_err(|e| format!("CString: {}", e))?;
        let ptr = unsafe { libc::dlsym(lib, name.as_ptr()) };
        if ptr.is_null() { None } else { Some(unsafe { std::mem::transmute(ptr) }) }
    };

    let c_input = CString::new(input_json).map_err(|e| format!("CString input: {}", e))?;
    let c_meta = CString::new(meta_json).map_err(|e| format!("CString meta: {}", e))?;

    // Optional: a tile that exports `tile_render_meta` is handed the paste's
    // header as JSON next to the content; one that does not is called through
    // `tile_render` alone, exactly as before this existed.
    let render_meta = {
        let name = CString::new("tile_render_meta").map_err(|e| format!("CString: {}", e))?;
        unsafe { libc::dlsym(lib, name.as_ptr()) }
    };

    let result_ptr = unsafe {
        if render_meta.is_null() {
            std::mem::transmute::<_, unsafe extern "C" fn(*const c_char) -> *mut c_char>(render)(
                c_input.as_ptr(),
            )
        } else {
            std::mem::transmute::<_, unsafe extern "C" fn(*const c_char, *const c_char) -> *mut c_char>(
                render_meta,
            )(c_input.as_ptr(), c_meta.as_ptr())
        }
    };

    if result_ptr.is_null() {
        return Err("tile_render returned null".to_string());
    }

    let output = unsafe {
        CStr::from_ptr(result_ptr)
            .to_str()
            .map_err(|e| format!("CStr: {}", e))?
            .to_string()
    };

    if let Some(free) = free_fn {
        unsafe { free(result_ptr) };
    }

    Ok(output)
}

// ---------------------------------------------------------------------------
// IPC helpers
// ---------------------------------------------------------------------------

fn read_input_json() -> Result<String, String> {
    let mut input = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match unistd::read(0, &mut buf) {
            Ok(0) => break,
            Ok(n) => input.extend_from_slice(&buf[..n]),
            Err(_) => continue,
        }
    }
    String::from_utf8(input).map_err(|e| format!("decode input: {}", e))
}

fn write_output_json(fd: RawFd, json: &str) -> Result<(), String> {
    let data = json.as_bytes();
    let mut written = 0;
    while written < data.len() {
        // Raw fd here, so go through libc rather than nix's AsFd-based write.
        let n = unsafe {
            libc::write(
                fd,
                data[written..].as_ptr() as *const libc::c_void,
                data.len() - written,
            )
        };
        if n < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(format!("write output: {}", err));
        }
        written += n as usize;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Native mode (direct dlopen in parent)
// ---------------------------------------------------------------------------

fn spawn_native(cfg: &TileConfig) -> Result<TileHandle, String> {
    let mut p1 = std::mem::MaybeUninit::<[libc::c_int; 2]>::uninit();
    let mut p2 = std::mem::MaybeUninit::<[libc::c_int; 2]>::uninit();
    let (to_child_r, to_child_w, from_child_r, from_child_w) = unsafe {
        libc::pipe2(p1.as_mut_ptr() as *mut libc::c_int, 0);
        libc::pipe2(p2.as_mut_ptr() as *mut libc::c_int, 0);
        (
            p1.assume_init()[0],
            p1.assume_init()[1],
            p2.assume_init()[0],
            p2.assume_init()[1],
        )
    };

    // `0` is not a binding mode, and a `&str` is not NUL-terminated: both had
    // to be fixed before a native tile could load either.
    let lib_path = CString::new(cfg.lib_path.to_string_lossy().as_bytes())
        .map_err(|e| format!("lib path: {}", e))?;
    let lib = unsafe { libc::dlopen(lib_path.as_ptr(), libc::RTLD_NOW) };

    if lib.is_null() {
        return Err(format!("dlopen native: {}", dlerror_message()));
    }

    let name = CString::new("tile_ping").map_err(|e| format!("CString: {}", e))?;
    let ping = unsafe { libc::dlsym(lib, name.as_ptr()) };
    if ping.is_null() {
        unsafe { libc::dlclose(lib) };
        return Err("symbol tile_ping not found".to_string());
    }

    let alive = unsafe { std::mem::transmute::<_, unsafe extern "C" fn() -> i32>(ping)() };
    if alive != 1 {
        unsafe { libc::dlclose(lib) };
        return Err(format!("tile not alive: {}", alive));
    }

    // The parent keeps only its own ends of the two pipes.
    unsafe {
        libc::close(to_child_r);
        libc::close(from_child_w);
    }

    unsafe { libc::write(to_child_w, b"R1\n".as_ptr() as *const libc::c_void, 3) };

    Ok(TileHandle {
        child_pid: None,
        to_child: Some(unsafe { OwnedFd::from_raw_fd(to_child_w) }),
        from_child: Some(unsafe { OwnedFd::from_raw_fd(from_child_r) }),
        native: true,
    })
}

#[cfg(test)]
mod payload_tests {
    use super::{split_payload, write_input, TileHandle};
    use std::os::fd::AsRawFd;

    /// Writing the input must also close our end of the pipe: the child learns
    /// the payload is complete from EOF, and the parent reads its answer next.
    /// Leaving the write end open deadlocked every isolated tile, which no
    /// amount of compiling could show.
    #[test]
    fn writing_input_ends_with_eof() {
        let (read_end, write_end) = nix::unistd::pipe().unwrap();
        let mut handle = TileHandle {
            child_pid: None,
            to_child: Some(write_end),
            from_child: None,
            native: false,
        };
        write_input(&mut handle, "* one", "{\"title\":\"t\"}").unwrap();
        assert!(handle.to_child.is_none(), "the write end is still open");

        // Read as the child would: until EOF, which returns at once only
        // because the parent dropped its handle above.
        let mut got = Vec::new();
        let mut buf = [0u8; 64];
        loop {
            match nix::unistd::read(read_end.as_raw_fd(), &mut buf) {
                Ok(0) => break,
                Ok(n) => got.extend_from_slice(&buf[..n]),
                Err(e) => panic!("read: {}", e),
            }
        }
        assert_eq!(got, b"* one\0{\"title\":\"t\"}\0");
        assert_eq!(split_payload(std::str::from_utf8(&got).unwrap()), ("* one", "{\"title\":\"t\"}"));
    }

    #[test]
    fn content_and_metadata_split_at_the_first_nul() {
        assert_eq!(split_payload("* one\0{\"title\":\"t\"}\0"), ("* one", "{\"title\":\"t\"}"));
    }

    #[test]
    fn a_one_string_payload_is_all_content() {
        // What an older parent sent, and what a tile without `tile_render_meta`
        // ends up reading: the content, unchanged.
        assert_eq!(split_payload("* one\n* two"), ("* one\n* two", ""));
    }

    #[test]
    fn a_nul_in_the_metadata_is_not_a_second_split() {
        assert_eq!(split_payload("a\0b\0c\0"), ("a", "b\0c"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_child_can_read_its_berth_from_the_environment() {
        let berth = crate::berths::Berth {
            name: "isolation_test".to_string(),
            zone: 201,
            port: 20001,
        };
        assert_eq!(export_berth(&berth), 7);

        // The same function the child runs before it dlopens the tile.
        assert_eq!(std::env::var("BERTH_NAME").unwrap(), "isolation_test");
        assert_eq!(std::env::var("BERTH_IPV4").unwrap(), "127.64.201.1");
        assert_eq!(std::env::var("BERTH_IPV6").unwrap(), "fd00:64:c9::1");
        assert_eq!(std::env::var("BERTH_PORT").unwrap(), "20001");
        assert_eq!(std::env::var("BERTH_ADDR").unwrap(), "[fd00:64:c9::1]:20001");
        assert_eq!(std::env::var("BERTH_URL").unwrap(), "http://127.64.201.1:20001/");
    }
}
