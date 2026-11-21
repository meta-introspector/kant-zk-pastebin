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
//! So the port is not chosen here: [`crate::portd`] asks the host's registry
//! for `kant-tile-<name>` on the berth's address, and portd answers with the
//! number it recorded, or with the number the name already holds. What is left
//! for this module is the zone — portd allocates sockets, not addresses — and
//! the persistence that keeps a tile's zone across restarts.
//!
//! A tile that is isolated into namespaces gets a **berth**: a zone number and
//! the port portd gave it, persisted so the same tile keeps the same socket
//! across restarts, and handed to the child in its environment (`BERTH_ADDR`,
//! `BERTH_URL`, ...). A process that wants to listen calls [`bind`], which
//! takes the socket without needing root and without the address having been
//! added to `lo` first.
//!
//! The IPv6 address is the berth's name; the IPv4 zone address is how it is
//! reachable today, because the whole of `127/8` is loopback and needs no
//! privilege at all. Adding `fd00:64:<zone>::1/128` to `lo` (which is what
//! makes the IPv6 form connectable from this host) stays the alias service's
//! job, and portd's once it owns berths.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddrV6, TcpListener};
use std::os::unix::io::FromRawFd;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::portd;

/// Where berths live until portd owns them. Overridable so a test, or a
/// second instance, need not share a registry.
const DEFAULT_BERTHS: &str = "/mnt/data3/kant-pastebin/berths.json";

/// Zones are the third octet of `127.64.<zone>.1` and the third group of
/// `fd00:64:<zone>::1`, so a zone cannot exceed a byte. The range starts at 128
/// to stay clear of the low zones the chroot aliases already hold.
const FIRST_ZONE: u16 = 128;
const LAST_ZONE: u16 = 254;

/// The range a berth falls back to when there is no portd to ask. portd hands
/// out `8400..=8999`; this one is only for the hosts that have none, and stays
/// clear of it so a fallback port can never shadow a registry port.
const FIRST_PORT: u16 = 20000;
const LAST_PORT: u16 = 39999;

/// The prefix a berth's allocation carries in portd's registry.
const ALLOC_PREFIX: &str = "kant-tile-";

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
    /// The zone of `name`, allocating one if this is the first time it is seen.
    ///
    /// The port is left at 0 here: it comes from portd, and a zone is all this
    /// registry knows before that answer arrives.
    fn zone_for(&mut self, name: &str) -> Result<u16, String> {
        if let Some(found) = self.berths.iter().find(|berth| berth.name == name) {
            return Ok(found.zone);
        }
        let zone = (FIRST_ZONE..=LAST_ZONE)
            .find(|zone| !self.berths.iter().any(|berth| berth.zone == *zone))
            .ok_or_else(|| format!("no zone left in {FIRST_ZONE}..={LAST_ZONE}"))?;
        self.berths.push(Berth { name: name.to_string(), zone, port: 0 });
        Ok(zone)
    }

    /// The port this name held the last time it was seen, as a preference to
    /// hand portd: a restarted process should get its own socket back.
    fn stored_port(&self, name: &str) -> Option<u16> {
        self.berths
            .iter()
            .find(|berth| berth.name == name)
            .map(|berth| berth.port)
            .filter(|port| *port != 0)
    }

    fn set_port(&mut self, name: &str, port: u16) {
        if let Some(found) = self.berths.iter_mut().find(|berth| berth.name == name) {
            found.port = port;
        }
    }

    /// A port in this registry's own range that nothing here holds. The
    /// fallback for a host without portd, and the reason the range is not
    /// portd's.
    fn local_port(&self) -> Result<u16, String> {
        (FIRST_PORT..=LAST_PORT)
            .find(|port| !self.berths.iter().any(|berth| berth.port == *port))
            .ok_or_else(|| format!("no port left in {FIRST_PORT}..={LAST_PORT}"))
    }
}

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

/// The name a berth's port is registered under: `kant-tile-<name>`, in the
/// alphabet portd accepts (`[A-Za-z0-9._-]`, 48 characters at most), because a
/// tile's own name is not bound by that.
pub fn alloc_name(name: &str) -> String {
    let room = 48 - ALLOC_PREFIX.len();
    let clean: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || "-._".contains(c) { c } else { '-' })
        .take(room)
        .collect();
    format!("{ALLOC_PREFIX}{clean}")
}

/// The port for a berth, asked of portd. The refusals are read, not just
/// reported: a name that is already registered comes back with the port it
/// holds, and that port is the berth's.
fn ask(
    client: &portd::Client,
    name: &str,
    addr: IpAddr,
    prefer: Option<u16>,
) -> Result<u16, portd::Error> {
    let note = format!("berth for {name}");
    let write = std::env::var("KANT_PORTD_WRITE").map(|v| v != "0").unwrap_or(true);
    match client.allocate(name, addr, prefer, Some(&note), write) {
        Ok(allocation) => {
            if !allocation.recorded {
                log::warn!("{name} on {}:{} is not recorded in portd", addr, allocation.port);
            }
            Ok(allocation.port)
        }
        // The name is ours and already registered: that port is the berth's.
        Err(portd::Error::Refused { taken: Some(port), message }) if message.contains(name) => {
            if prefer != Some(port) {
                log::info!("{name} is registered on port {port}; taking it back");
            }
            Ok(port)
        }
        // The preferred port went to somebody else. A berth can move; ask for
        // any free port rather than going without one.
        Err(portd::Error::Refused { message, .. }) if prefer.is_some() => {
            log::warn!("{name}: {message}; asking portd for another port");
            ask(client, name, addr, None)
        }
        Err(e) => Err(e),
    }
}

/// The berth of a named process. The same name always gets the same zone, and
/// the port portd holds for it — including after a restart, because both the
/// registry and portd are records rather than the process's memory.
pub fn for_process(name: &str) -> Result<Berth, String> {
    let client = portd::Client::from_env();
    for_process_at(&path(), client.as_ref(), name)
}

/// [`for_process`], with the registry file and the host's portd named by the
/// caller, so a test can run against a stub.
pub fn for_process_at(
    path: &PathBuf,
    client: Option<&portd::Client>,
    name: &str,
) -> Result<Berth, String> {
    let mut berths = load(path);
    let zone = berths.zone_for(name)?;
    let addr = IpAddr::V4(Ipv4Addr::new(127, 64, zone as u8, 1));
    let alloc = alloc_name(name);

    let port = match client.map(|client| ask(client, &alloc, addr, berths.stored_port(name))) {
        Some(Ok(port)) => port,
        Some(Err(portd::Error::Refused { message, .. })) => {
            return Err(format!("{alloc}: {message}"));
        }
        Some(Err(e @ portd::Error::Unavailable(_))) => {
            log::warn!("{alloc}: {e}; falling back to a local port");
            berths.local_port()?
        }
        None => berths.local_port()?,
    };

    berths.set_port(name, port);
    save(path, &berths);
    Ok(Berth { name: name.to_string(), zone, port })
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

    /// A portd that answers every request with the same reply, and hands back
    /// the requests it saw.
    fn stub_portd(reply: String) -> (String, std::sync::mpsc::Receiver<String>) {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || loop {
            let Ok((mut stream, _)) = listener.accept() else { return };
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            // Read the headers, then exactly the body: closing on a request
            // that was only half consumed resets the connection, and the reply
            // in flight with it.
            loop {
                let n = stream.read(&mut buf).unwrap();
                raw.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&raw).to_string();
                let complete = match text.find("\r\n\r\n") {
                    Some(split) => {
                        let len = text[..split]
                            .lines()
                            .find_map(|l| {
                                l.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                            })
                            .unwrap_or(0);
                        raw.len() >= split + 4 + len
                    }
                    None => false,
                };
                if complete || n == 0 {
                    break;
                }
            }
            let _ = tx.send(String::from_utf8_lossy(&raw).to_string());
            let _ = stream.write_all(reply.as_bytes());
        });
        (url, rx)
    }

    fn http_reply(status: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    fn registry_file(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("berths-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("berths.json")
    }

    #[test]
    fn a_berth_is_a_zone_and_a_port_of_its_own() {
        let mut berths = Berths::default();
        let a_zone = berths.zone_for("a_tile").unwrap();
        let b_zone = berths.zone_for("b_tile").unwrap();
        assert_ne!(a_zone, b_zone);

        // The same name again is the same zone, not a second entry.
        assert_eq!(berths.zone_for("a_tile").unwrap(), a_zone);
        assert_eq!(berths.berths.len(), 2);

        // Without portd, the ports are this registry's own and unique too.
        let a_port = berths.local_port().unwrap();
        berths.set_port("a_tile", a_port);
        let b_port = berths.local_port().unwrap();
        berths.set_port("b_tile", b_port);
        assert_ne!(a_port, b_port);
        assert_eq!(berths.stored_port("a_tile"), Some(a_port));

        // Both forms of the address name the same zone.
        let a = Berth { name: "a_tile".into(), zone: a_zone, port: a_port };
        assert_eq!(a.ipv4().to_string(), format!("127.64.{}.1", a.zone));
        assert_eq!(a.ipv6().to_string(), format!("fd00:64:{:x}::1", a.zone));
        assert_eq!(a.socket(), format!("[fd00:64:{:x}::1]:{}", a.zone, a.port));
        assert_eq!(a.url(), format!("http://127.64.{}.1:{}/", a.zone, a.port));
    }

    #[test]
    fn a_berth_is_registered_in_portd_on_its_own_zone_address() {
        let body = r#"{"allocation":{"name":"kant-tile-a_tile","port":8411,"proto":"tcp","addr":"127.64.128.1","owner":"systemd:kant-pastebin.service","scope":"loopback","aliases":[],"written":true}}"#;
        let (url, seen) = stub_portd(http_reply("200 OK", body));
        let client = portd::Client::new(&url, None, portd::DEFAULT_OWNER.into(), std::time::Duration::from_secs(3)).unwrap();
        let path = registry_file("portd");

        let berth = for_process_at(&path, Some(&client), "a_tile").unwrap();
        assert_eq!(berth.zone, FIRST_ZONE);
        assert_eq!(berth.port, 8411);
        assert_eq!(berth.ipv4().to_string(), "127.64.128.1");

        // portd was asked for the tile's own name, on the zone's address.
        let request = seen.recv().unwrap();
        assert!(request.contains(r#""name":"kant-tile-a_tile""#), "{request}");
        assert!(request.contains(r#""addr":"127.64.128.1""#), "{request}");
        assert!(request.contains(r#""owner":"systemd:kant-pastebin.service""#), "{request}");

        // The registry remembers the port for the next start.
        let saved: Berths = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved.berths.len(), 1);
        assert_eq!(saved.berths[0].port, 8411);
    }

    #[test]
    fn a_restart_asks_for_its_own_port_and_keeps_it() {
        let mut before = Berths::default();
        before.zone_for("a_tile").unwrap();
        before.set_port("a_tile", 8405);
        let path = registry_file("restart");
        save(&path, &before);

        // portd knows the name already, and says which port holds it.
        let body = r#"{"error":"name 'kant-tile-a_tile' is already registered on port 8405"}"#;
        let (url, seen) = stub_portd(http_reply("409 Conflict", body));
        let client = portd::Client::new(&url, None, portd::DEFAULT_OWNER.into(), std::time::Duration::from_secs(3)).unwrap();

        let berth = for_process_at(&path, Some(&client), "a_tile").unwrap();
        assert_eq!(berth.port, 8405);
        assert_eq!(berth.zone, before.berths[0].zone);

        // It asked for the port it remembered rather than for a new one.
        assert!(seen.recv().unwrap().contains(r#""prefer":8405"#));
    }

    #[test]
    fn a_host_without_portd_still_gives_the_process_a_socket() {
        let path = registry_file("noportd");
        let berth = for_process_at(&path, None, "a_tile").unwrap();
        assert_eq!(berth.zone, FIRST_ZONE);
        assert!((FIRST_PORT..=LAST_PORT).contains(&berth.port));

        // And an unreachable portd is the same case, not a failure.
        let port = {
            let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
            listener.local_addr().unwrap().port()
        };
        let client = portd::Client::new(&format!("http://127.0.0.1:{port}"), None, portd::DEFAULT_OWNER.into(), std::time::Duration::from_millis(300)).unwrap();
        let other = for_process_at(&path, Some(&client), "b_tile").unwrap();
        assert!((FIRST_PORT..=LAST_PORT).contains(&other.port));
        assert_ne!(other.port, berth.port);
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
        let path = registry_file("reread");
        let mut berths = Berths::default();
        let zone = berths.zone_for("first").unwrap();
        berths.set_port("first", FIRST_PORT);
        save(&path, &berths);

        let mut loaded = load(&path);
        assert_eq!(loaded.berths, berths.berths);

        // A second process asking after a restart gets the same berth.
        assert_eq!(loaded.zone_for("first").unwrap(), zone);
        assert_eq!(loaded.stored_port("first"), Some(FIRST_PORT));
        assert_eq!(loaded.berths.len(), 1);
    }

    #[test]
    fn an_allocation_name_is_one_portd_accepts() {
        assert_eq!(alloc_name("org_tile"), "kant-tile-org_tile");
        // A tile name is not bound by portd's alphabet; its allocation is.
        let awkward = alloc_name("a tile/with spaces");
        assert!(awkward.starts_with(ALLOC_PREFIX));
        assert!(awkward.chars().all(|c| c.is_ascii_alphanumeric() || "-._".contains(c)), "{awkward}");
        assert!(alloc_name(&"x".repeat(200)).len() <= 48);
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
