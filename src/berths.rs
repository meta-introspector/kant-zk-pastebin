//! Berths — a unique address and port for every process the pastebin spawns.
//!
//! A port is not an identity when every chrooted process shares one address
//! space: two tiles that both want to listen collide, and a socket cannot be
//! named on its own. The chroot aliases (`chroot-loopback-aliases.service`)
//! already give every jail its own zone — `127.64.<zone>.1` with
//! `fd00:64:<zone>::1` alongside — and portd already records which service
//! owns which socket. Neither of those is what this module is: portd and
//! harbourmaster are the destination, and when the pastebin talks to them this
//! file goes away.
//!
//! Until then the pastebin is its own portd for the one thing it spawns
//! itself. A tile that is isolated into namespaces gets a **berth**: a zone
//! number and a port that belong to it alone, persisted so the same tile keeps
//! the same socket across restarts, and handed to the child in its
//! environment (`BERTH_ADDR`, `BERTH_URL`, ...). A process that wants to listen
//! calls [`bind`], which takes the socket without needing root and without the
//! address having been added to `lo` first.
//!
//! The IPv6 address is the berth's name; the IPv4 zone address is how it is
//! reachable today, because the whole of `127/8` is loopback and needs no
//! privilege at all. Adding `fd00:64:<zone>::1/128` to `lo` (which is what
//! makes the IPv6 form connectable from this host) stays the alias service's
//! job, and portd's once it owns berths.

use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddrV6, TcpListener};
use std::os::unix::io::FromRawFd;
use std::path::PathBuf;
use std::sync::Mutex;

use once_cell::sync::Lazy;
use serde::{Deserialize, Serialize};

/// Where berths live until portd owns them. Overridable so a test, or a
/// second instance, need not share a registry.
const DEFAULT_BERTHS: &str = "/mnt/data3/kant-pastebin/berths.json";

/// Zones are the third octet of `127.64.<zone>.1` and the third group of
/// `fd00:64:<zone>::1`, so a zone cannot exceed a byte. The range starts at 128
/// to stay clear of the low zones the chroot aliases already hold.
const FIRST_ZONE: u16 = 128;
const LAST_ZONE: u16 = 254;

/// A berth's port is its own, so the range only has to be clear of berths.
const FIRST_PORT: u16 = 20000;
const LAST_PORT: u16 = 39999;

/// `IPV6_FREEBIND`: bind an address that is not assigned to this host.
const IPV6_FREEBIND: libc::c_int = 78;

/// One process's address and port.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Berth {
    /// The process the berth belongs to — a tile's name, as registered.
    pub name: String,
    /// The zone, shared by the berth's IPv4 and IPv6 addresses.
    pub zone: u16,
    /// The port this process alone listens on.
    pub port: u16,
}

impl Berth {
    /// `127.64.<zone>.1`: the reachable half, loopback by construction.
    pub fn ipv4(&self) -> Ipv4Addr {
        Ipv4Addr::new(127, 64, self.zone as u8, 1)
    }

    /// `fd00:64:<zone>::1`: the half portd and harbourmaster will route.
    pub fn ipv6(&self) -> Ipv6Addr {
        Ipv6Addr::new(0xfd00, 0x0064, self.zone, 0, 0, 0, 0, 1)
    }

    /// `[fd00:64:<zone>::1]:<port>`, the address as a socket names it.
    pub fn socket(&self) -> String {
        format!("[{}]:{}", self.ipv6(), self.port)
    }

    /// `http://127.64.<zone>.1:<port>/`: a URL a client on this host can use.
    pub fn url(&self) -> String {
        format!("http://{}:{}/", self.ipv4(), self.port)
    }

    /// What a process needs in its environment to know its own berth.
    pub fn env(&self) -> Vec<(&'static str, String)> {
        vec![
            ("BERTH_NAME", self.name.clone()),
            ("BERTH_ZONE", self.zone.to_string()),
            ("BERTH_IPV4", self.ipv4().to_string()),
            ("BERTH_IPV6", self.ipv6().to_string()),
            ("BERTH_PORT", self.port.to_string()),
            ("BERTH_ADDR", self.socket()),
            ("BERTH_URL", self.url()),
        ]
    }
}

/// The registry, as it is stored: a list, in allocation order, so the first
/// process to ask gets the first zone and the file stays readable by eye.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Berths {
    #[serde(default)]
    berths: Vec<Berth>,
}

impl Berths {
    /// The berth of `name`, allocating one if this is the first time it is seen.
    fn berth(&mut self, name: &str) -> Result<Berth, String> {
        if let Some(found) = self.berths.iter().find(|berth| berth.name == name) {
            return Ok(found.clone());
        }
        let zone = (FIRST_ZONE..=LAST_ZONE)
            .find(|zone| !self.berths.iter().any(|berth| berth.zone == *zone))
            .ok_or_else(|| format!("no zone left in {FIRST_ZONE}..={LAST_ZONE}"))?;
        let port = (FIRST_PORT..=LAST_PORT)
            .find(|port| !self.berths.iter().any(|berth| berth.port == *port))
            .ok_or_else(|| format!("no port left in {FIRST_PORT}..={LAST_PORT}"))?;

        let berth = Berth {
            name: name.to_string(),
            zone,
            port,
        };
        self.berths.push(berth.clone());
        Ok(berth)
    }
}

static BERTHS: Lazy<Mutex<Option<Berths>>> = Lazy::new(|| Mutex::new(None));

fn path() -> PathBuf {
    std::env::var("KANT_BERTHS")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(DEFAULT_BERTHS))
}

/// Read the registry, or start an empty one. A registry that cannot be read is
/// not fatal: a process without its old berth is better than a process that
/// does not start, and the file is rewritten on the next allocation.
fn load(path: &PathBuf) -> Berths {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

/// Write the registry, creating its directory. Losing an assignment on disk
/// costs a different zone at the next start, which is cheaper than refusing to
/// give the process an address at all.
fn save(path: &PathBuf, berths: &Berths) {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(text) = serde_json::to_string_pretty(berths) {
        let _ = std::fs::write(path, text + "\n");
    }
}

/// The berth of a named process, allocating it the first time the name is seen.
///
/// The same name always gets the same zone and port, including after a restart,
/// because the registry is the record and not the process's memory.
pub fn for_process(name: &str) -> Result<Berth, String> {
    let path = path();
    let mut guard = BERTHS.lock().map_err(|e| format!("berths registry: {e}"))?;
    let berths = guard.get_or_insert_with(|| load(&path));
    let before = berths.berths.len();
    let berth = berths.berth(name)?;
    if berths.berths.len() != before {
        save(&path, berths);
    }
    Ok(berth)
}

/// Listen on a berth's own socket: the IPv6 identity and the IPv4 zone.
///
/// Both listeners share the berth's port, because they are the same service
/// named two ways. The IPv6 one needs `IPV6_FREEBIND` — a berth is not an
/// address the kernel was told about, and a process must be able to take the
/// socket it was given without root and without the alias service having run
/// first. The IPv4 one needs nothing: `127/8` is loopback in its entirety.
pub fn bind(berth: &Berth) -> Result<(TcpListener, TcpListener), String> {
    let v6 = freebind_listener(SocketAddrV6::new(berth.ipv6(), berth.port, 0, 0))
        .map_err(|e| format!("listen on {}: {e}", berth.socket()))?;
    // `V6ONLY` above keeps the IPv4 port free for this second listener.
    let v4 = TcpListener::bind((berth.ipv4(), berth.port))
        .map_err(|e| format!("listen on {}:{}: {e}", berth.ipv4(), berth.port))?;
    Ok((v6, v4))
}

/// A listening socket on an address this host may not own yet.
fn freebind_listener(addr: SocketAddrV6) -> io::Result<TcpListener> {
    unsafe {
        let fd = libc::socket(libc::AF_INET6, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }

        let one: libc::c_int = 1;
        let set = |level: libc::c_int, name: libc::c_int| -> io::Result<()> {
            let rc = libc::setsockopt(
                fd,
                level,
                name,
                &one as *const libc::c_int as *const libc::c_void,
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
            if rc < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        };
        if let Err(e) = set(libc::IPPROTO_IPV6, IPV6_FREEBIND)
            .and_then(|_| set(libc::IPPROTO_IPV6, libc::IPV6_V6ONLY))
            .and_then(|_| set(libc::SOL_SOCKET, libc::SO_REUSEADDR))
        {
            libc::close(fd);
            return Err(e);
        }

        let mut sa: libc::sockaddr_in6 = std::mem::zeroed();
        sa.sin6_family = libc::AF_INET6 as libc::sa_family_t;
        sa.sin6_port = addr.port().to_be();
        sa.sin6_addr.s6_addr = addr.ip().octets();
        let rc = libc::bind(
            fd,
            &sa as *const libc::sockaddr_in6 as *const libc::sockaddr,
            std::mem::size_of::<libc::sockaddr_in6>() as libc::socklen_t,
        );
        if rc < 0 {
            let e = io::Error::last_os_error();
            libc::close(fd);
            return Err(e);
        }
        if libc::listen(fd, 128) < 0 {
            let e = io::Error::last_os_error();
            libc::close(fd);
            return Err(e);
        }
        Ok(TcpListener::from_raw_fd(fd))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    #[test]
    fn a_berth_is_a_zone_and_a_port_of_its_own() {
        let mut berths = Berths::default();
        let a = berths.berth("a_tile").unwrap();
        let b = berths.berth("b_tile").unwrap();

        assert_ne!(a.zone, b.zone);
        assert_ne!(a.port, b.port);

        // The same name again is the same berth, not a second one.
        assert_eq!(berths.berth("a_tile").unwrap(), a);
        assert_eq!(berths.berths.len(), 2);

        // Both forms of the address name the same zone.
        assert_eq!(a.ipv4().to_string(), format!("127.64.{}.1", a.zone));
        assert_eq!(a.ipv6().to_string(), format!("fd00:64:{:x}::1", a.zone));
        assert_eq!(a.socket(), format!("[fd00:64:{:x}::1]:{}", a.zone, a.port));
        assert_eq!(a.url(), format!("http://127.64.{}.1:{}/", a.zone, a.port));
    }

    #[test]
    fn a_zone_is_a_loopback_address_and_a_port_is_not_privileged() {
        let berth = Berth {
            name: "x".into(),
            zone: FIRST_ZONE,
            port: FIRST_PORT,
        };
        assert!(berth.ipv4().is_loopback());
        assert!(berth.port >= 1024);
        assert!(berth.zone <= u8::MAX as u16);
    }

    #[test]
    fn a_process_learns_its_mail_from_its_environment() {
        let berth = Berth {
            name: "org_tile".into(),
            zone: 200,
            port: 20000,
        };
        let env = berth.env();
        let field = |key: &str| {
            env.iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| v.clone())
                .unwrap_or_default()
        };
        assert_eq!(field("BERTH_NAME"), "org_tile");
        assert_eq!(field("BERTH_ZONE"), "200");
        assert_eq!(field("BERTH_IPV4"), "127.64.200.1");
        assert_eq!(field("BERTH_IPV6"), "fd00:64:c8::1");
        assert_eq!(field("BERTH_PORT"), "20000");
        assert_eq!(field("BERTH_ADDR"), "[fd00:64:c8::1]:20000");
        assert_eq!(field("BERTH_URL"), "http://127.64.200.1:20000/");
    }

    #[test]
    fn a_registry_survives_being_written_and_read() {
        let dir = std::env::temp_dir().join(format!("berths-test-{}", std::process::id()));
        let path = dir.join("berths.json");
        let mut berths = Berths::default();
        berths.berth("first").unwrap();
        save(&path, &berths);

        let mut loaded = load(&path);
        assert_eq!(loaded.berths, berths.berths);

        // A second process asking after a restart gets the same berth.
        assert_eq!(loaded.berth("first").unwrap(), berths.berths[0]);
        assert_eq!(loaded.berths.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_berth_can_take_its_socket_without_the_address_existing() {
        // Port 0 keeps the test off the registry's ports and off a busy
        // machine's: what is under test is the freebind bind itself.
        let berth = Berth {
            name: "listener".into(),
            zone: FIRST_ZONE,
            port: 0,
        };
        let v6 = freebind_listener(SocketAddrV6::new(berth.ipv6(), 0, 0, 0)).unwrap();
        assert_eq!(v6.local_addr().unwrap().ip(), berth.ipv6());

        // The socket is real: a client reaches it over the berth's IPv4 zone,
        // which is the half that is loopback today.
        let v4 = TcpListener::bind((berth.ipv4(), 0)).unwrap();
        let port = v4.local_addr().unwrap().port();
        let client = std::thread::spawn(move || {
            let mut stream = std::net::TcpStream::connect((berth.ipv4(), port)).unwrap();
            stream.write_all(b"ping").unwrap();
        });
        let (mut accepted, _) = v4.accept().unwrap();
        let mut buf = [0u8; 4];
        accepted.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"ping");
        client.join().unwrap();
    }
}
