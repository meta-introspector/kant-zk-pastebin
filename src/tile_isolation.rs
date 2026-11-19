//! Tile Isolation — spawn tiles in full user-namespace containers
//!
//! Each tile runs in a child process with:
//! - CLONE_NEWUSER:  separate UID namespace (tile sees itself as root)
//! - CLONE_NEWPID:   separate PID namespace (tile is PID 1 inside)
//! - CLONE_NEWNS:    separate mount namespace (chroot)
//!
//! The parent process communicates with the child via pipes (stdin/stdout).
//! The child enters the chroot, loads the tile .so via libc dlopen with
//! RTLD_GLOBAL, executes tile_render, and writes the JSON result back.

use std::ffi::{CStr, CString};
use std::os::raw::c_char;
use std::os::unix::io::RawFd;
use std::os::unix::io::OwnedFd;
use std::os::fd::{AsRawFd, FromRawFd};
use std::path::PathBuf;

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
    /// Absolute path to the tile's shared library inside the chroot.
    pub lib_path: PathBuf,
    /// Absolute path to the chroot rootfs (e.g. /nix/store/...-chroot).
    pub chroot_path: PathBuf,
    /// Whether to run this tile natively (no namespace isolation).
    pub native: bool,
}

impl Default for TileConfig {
    fn default() -> Self {
        Self {
            lib_path: PathBuf::from("/lib/libtile.so"),
            chroot_path: PathBuf::from("/"),
            native: false,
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
            }

            if let Err(e) = setup_namespace_mounts() {
                eprintln!("namespace mounts: {}", e);
                std::process::exit(1);
            }

            if let Err(e) = unistd::chroot(cfg.chroot_path.as_os_str()) {
                eprintln!("chroot: {}", e);
                std::process::exit(1);
            }

            let _ = unistd::chdir("/");

            // Set LD_LIBRARY_PATH to chroot libs before dlopen
            let ld_path = CString::new("LD_LIBRARY_PATH=/lib:/usr/lib").unwrap();
            unsafe { libc::putenv(ld_path.into_raw()) };

            // Read input JSON
            let payload = match read_input_json() {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("read input: {}", e);
                    std::process::exit(1);
                }
            };
            let (input, meta) = split_payload(&payload);

            // Load tile .so via libc dlopen with RTLD_GLOBAL
            let lib = match unsafe {
                libc::dlopen(cfg.lib_path.to_str().unwrap().as_ptr() as *const libc::c_char, libc::RTLD_GLOBAL)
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
        None,
        )
    }
    .map_err(|e| format!("clone: {}", e))?;

    // The parent keeps only its own ends of the two pipes.
    unsafe {
        libc::close(to_child_r);
        libc::close(from_child_w);
    }

    Ok(TileHandle {
        child_pid: Some(child_pid),
        to_child: Some(unsafe { OwnedFd::from_raw_fd(to_child_w) }),
        from_child: Some(unsafe { OwnedFd::from_raw_fd(from_child_r) }),
        native: false,
    })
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

fn setup_namespace_mounts() -> Result<(), String> {
    let _ = std::fs::create_dir_all("/proc");
    let _ = std::fs::create_dir_all("/dev");
    let _ = std::fs::create_dir_all("/tmp");

    nix::mount::mount(
        Some("proc"), "/proc", Some("proc"), MsFlags::empty(), None::<&str>,
    )
    .map_err(|e| format!("mount proc: {}", e))?;

    nix::mount::mount(
        Some("devtmpfs"), "/dev", Some("devtmpfs"), MsFlags::empty(), None::<&str>,
    )
    .map_err(|e| format!("mount devtmpfs: {}", e))?;

    nix::mount::mount(
        Some("tmpfs"), "/tmp", Some("tmpfs"), MsFlags::empty(), None::<&str>,
    )
    .map_err(|e| format!("mount tmpfs: {}", e))?;

    Ok(())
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

    let lib = unsafe {
        libc::dlopen(cfg.lib_path.to_str().unwrap().as_ptr() as *const libc::c_char, 0)
    };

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
    use super::split_payload;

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
