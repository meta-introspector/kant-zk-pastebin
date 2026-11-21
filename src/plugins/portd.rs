//! Portd tile — the host's port registry, as a view and as an API.
//!
//! portd owns port allocation on this host: `ports/ports.json`, the marked
//! block inside `/etc/services`, and the refusal of anything already taken.
//! The berths this server hands its isolated tiles come from it (see
//! `src/berths.rs`), so the registry is not somebody else's bookkeeping — half
//! of every berth lives in it. This tile is that book, readable from the
//! pastebin and callable over the same `/plugin/<name>/<id>` route every other
//! plugin answers on.
//!
//! The tile reads and may give back, but only inside its own namespace: portd
//! holds `nginx-front`, `host-ssh`, `postgresql-main` and eighty other rows,
//! and a paste must not be able to unregister the host's web front. So writes
//! are refused for any name that does not start with `kant-tile-`.

use crate::plugin::{Plugin, PluginInput, PluginResult};
use crate::portd::Client;
use std::collections::HashMap;

/// HTML-escape a registry name before it is written into the tile. The names
/// come from portd, not from a paste, but a registry row is still data.
fn escape_html(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// The name this plugin answers to: `/tile/plugin/portd`, `/plugin/portd/<id>`.
pub const NAME: &str = "portd";

/// The only allocations this server may create or give back.
pub const NAMESPACE: &str = "kant-tile-";

pub struct PortdPlugin {
    /// `None` when the host has no portd, or `KANT_PORTD=off` was set: the
    /// tile still exists and says so rather than 404ing.
    client: Option<Client>,
}

impl PortdPlugin {
    pub fn new() -> Self {
        Self { client: Client::from_env() }
    }

    /// With a client of our own, for tests: a stub daemon on a real socket.
    pub fn with_client(client: Client) -> Self {
        Self { client: Some(client) }
    }

    fn client(&self) -> Result<&Client, String> {
        self.client
            .as_ref()
            .ok_or_else(|| "no portd on this host (KANT_PORTD=off)".to_string())
    }
}

impl Default for PortdPlugin {
    fn default() -> Self {
        Self::new()
    }
}

/// The rows portd has rendered into `/etc/services`, as `(name, port, proto)`.
fn managed(json: &serde_json::Value) -> Vec<(String, u16, String)> {
    json.get("managed")
        .and_then(|m| m.as_array())
        .map(|rows| {
            rows.iter()
                .filter_map(|row| {
                    Some((
                        row.get("name")?.as_str()?.to_string(),
                        u16::try_from(row.get("port")?.as_u64()?).ok()?,
                        row.get("proto").and_then(|p| p.as_str()).unwrap_or("tcp").to_string(),
                    ))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Whether the registry and what `/etc/services` renders still agree. portd
/// answers `null` when they do, and a sentence when they do not.
fn drift(json: &serde_json::Value) -> Option<String> {
    json.get("drift").and_then(|d| d.as_str()).map(str::to_string)
}

/// One line about a name being taken or given back, for the API's `output`.
fn summarise(alloc: &crate::portd::Allocation) -> String {
    format!(
        "{} → {}/{} on {} (owner {}{})",
        alloc.name,
        alloc.port,
        "tcp",
        alloc.addr,
        alloc.owner,
        if alloc.recorded { "" } else { ", dry run: not recorded" }
    )
}

impl Plugin for PortdPlugin {
    fn name(&self) -> &str {
        NAME
    }

    fn version(&self) -> &str {
        "0.1.0"
    }

    fn description(&self) -> &str {
        "portd — the host's port registry: every allocation, the berths this server asked for"
    }

    /// The registry is one of the views this server offers, so it is a tile:
    /// `/tile/plugin/portd` renders it on its own.
    fn is_tile(&self) -> bool {
        true
    }

    fn execute(&self, input: &PluginInput) -> PluginResult {
        let content = String::from_utf8_lossy(&input.content);
        let action = input.extra.get("action").map(|s| s.as_str()).unwrap_or("view");
        let base_path = input.extra.get("base_path").cloned().unwrap_or_default();
        let mut result = HashMap::new();

        match action {
            // A paste that *is* portd's own output gets the tile as a card.
            "detect" => {
                let is_portd = content.contains("\"managed_block_lines\"")
                    || content.contains("\"drift\"") && content.contains("\"managed\"")
                    || content.contains("# >>> portd begin");
                result.insert("is_portd".into(), is_portd.to_string());
                if is_portd {
                    result.insert("html".into(), render_portd_html(&input.id, &base_path, None));
                }
            }
            "view" | "ports" => match self.client().and_then(|c| c.ports().map_err(|e| e.to_string())) {
                Ok(json) => {
                    let rows = managed(&json);
                    let drift = drift(&json);
                    result.insert("status".into(), "ok".into());
                    result.insert("allocations".into(), rows.len().to_string());
                    result.insert(
                        "drift".into(),
                        drift.clone().unwrap_or_else(|| "in step with /etc/services".into()),
                    );
                    let table: Vec<String> = rows
                        .iter()
                        .map(|(name, port, proto)| format!("{name}\t{port}/{proto}"))
                        .collect();
                    result.insert("output".into(), table.join("\n"));
                    result.insert(
                        "html".into(),
                        render_portd_html(&input.id, &base_path, Some((&rows, drift.as_deref()))),
                    );
                }
                Err(why) => {
                    result.insert("status".into(), "error".into());
                    result.insert("output".into(), why.clone());
                    result.insert("html".into(), render_portd_html(&input.id, &base_path, None));
                    result.insert("error".into(), why);
                }
            },
            "health" => match self.client().and_then(|c| c.health().map_err(|e| e.to_string())) {
                Ok(json) => {
                    result.insert("status".into(), "ok".into());
                    result.insert("output".into(), serde_json::to_string_pretty(&json).unwrap_or_default());
                }
                Err(why) => {
                    result.insert("status".into(), "error".into());
                    result.insert("output".into(), why);
                }
            },
            "allocate" => {
                let name = input.extra.get("name").map(|s| s.trim().to_string()).unwrap_or_default();
                if !name.starts_with(NAMESPACE) {
                    result.insert("status".into(), "error".into());
                    result.insert(
                        "output".into(),
                        format!("this server only allocates names under `{NAMESPACE}`; refused `{name}`"),
                    );
                    return Ok(result);
                }
                let addr = input
                    .extra
                    .get("addr")
                    .map(|a| a.trim().to_string())
                    .unwrap_or_else(|| "127.0.0.1".to_string());
                let Ok(addr) = addr.parse() else {
                    result.insert("status".into(), "error".into());
                    result.insert("output".into(), format!("not an address: {addr}"));
                    return Ok(result);
                };
                let prefer = input.extra.get("port").and_then(|p| p.trim().parse::<u16>().ok());
                match self.client() {
                    Ok(client) => match client.allocate(&name, addr, prefer, Some("allocated from the portd tile"), true) {
                        Ok(alloc) => {
                            result.insert("status".into(), "ok".into());
                            result.insert("output".into(), summarise(&alloc));
                            result.insert("port".into(), alloc.port.to_string());
                        }
                        Err(why) => {
                            result.insert("status".into(), "error".into());
                            result.insert("output".into(), why.to_string());
                        }
                    },
                    Err(why) => {
                        result.insert("status".into(), "error".into());
                        result.insert("output".into(), why);
                    }
                }
            }
            "release" => {
                let name = input.extra.get("name").map(|s| s.trim().to_string()).unwrap_or_default();
                if !name.starts_with(NAMESPACE) {
                    result.insert("status".into(), "error".into());
                    result.insert(
                        "output".into(),
                        format!("`{name}` is not this server's to give back: only `{NAMESPACE}*` is"),
                    );
                    return Ok(result);
                }
                match self.client() {
                    Ok(client) => match client.release(&name) {
                        Ok(()) => {
                            result.insert("status".into(), "ok".into());
                            result.insert("output".into(), format!("{name} released"));
                        }
                        Err(why) => {
                            // A portd refusal is the useful part of the answer:
                            // it names the listener that is still holding the port.
                            result.insert("status".into(), "error".into());
                            result.insert("output".into(), why.to_string());
                        }
                    },
                    Err(why) => {
                        result.insert("status".into(), "error".into());
                        result.insert("output".into(), why);
                    }
                }
            }
            other => {
                result.insert("status".into(), "error".into());
                result.insert(
                    "error".into(),
                    format!("unknown action: {other} (view, health, allocate, release)"),
                );
            }
        }

        Ok(result)
    }
}

/// The tile as HTML. With `rows` it is the registry; without them — portd
/// absent, or the tile being rendered as a card on a paste — it is the same
/// frame with the buttons and a line about why it is empty.
pub fn render_portd_html(
    paste_id: &str,
    base_path: &str,
    rows: Option<(&Vec<(String, u16, String)>, Option<&str>)>,
) -> String {
    let body = match rows {
        None => r#"<p class="portd-empty" style="color:#888;margin:8px 0">portd is not answering on this host. The berths still exist; they just have no registry to be recorded in.</p>"#.to_string(),
        Some((rows, drift)) => {
            let drift_line = match drift {
                Some(why) => format!(
                    "<p class=\"portd-drift\" style=\"color:#ffcc00;margin:8px 0\">⚠︎ {}</p>",
                    escape_html(why)
                ),
                None => String::from("<p class=\"portd-drift\" style=\"color:#0f0;margin:8px 0\">✓ /etc/services in step with the registry</p>"),
            };
            let mut table = String::from(
                "<table style=\"width:100%;border-collapse:collapse;font-size:12px\"><thead><tr style=\"color:#888;text-align:left\"><th style=\"padding:3px 8px\">name</th><th style=\"padding:3px 8px\">port</th><th style=\"padding:3px 8px\">proto</th><th></th></tr></thead><tbody>",
            );
            let mut berths = 0usize;
            for (name, port, proto) in rows.iter() {
                let ours = name.starts_with(NAMESPACE);
                if ours {
                    berths += 1;
                }
                let release = if ours {
                    format!(
                        "<button onclick=\"portdRelease('{name}')\" style=\"background:#dc3545;color:#fff;border:none;padding:2px 8px;border-radius:3px;cursor:pointer;font-size:11px\">release</button>",
                        name = escape_html(name)
                    )
                } else {
                    String::new()
                };
                table.push_str(&format!(
                    "<tr style=\"border-top:1px solid #26263a\"><td style=\"padding:3px 8px;color:{color}\">{name}</td><td style=\"padding:3px 8px\">{port}</td><td style=\"padding:3px 8px\">{proto}</td><td style=\"padding:3px 8px;text-align:right\">{release}</td></tr>",
                    color = if ours { "#0ff" } else { "#ddd" },
                    name = escape_html(name),
                    port = port,
                    proto = escape_html(proto),
                    release = release
                ));
            }
            table.push_str("</tbody></table>");
            format!(
                "{drift_line}<p style=\"color:#888;margin:8px 0\">{n} allocation(s), {berths} of them berth(s) this server asked for</p>{table}",
                drift_line = drift_line,
                n = rows.len(),
                berths = berths,
                table = table
            )
        }
    };

    format!(
        r#"<div class="portd-tile" style="background:#1a1a2e;border:1px solid #0ff;border-radius:8px;padding:15px;margin:15px 0;font-family:monospace">
<h3 style="color:#0ff;margin:0 0 10px 0">🛰 portd — the host's port registry</h3>
{body}
<div style="display:flex;gap:10px;flex-wrap:wrap;margin-top:10px">
<button onclick="location.reload()" style="background:#00aaff;color:#fff;border:none;padding:6px 14px;border-radius:4px;cursor:pointer">↻ refresh</button>
<button onclick="portdHealth()" style="background:#9933ff;color:#fff;border:none;padding:6px 14px;border-radius:4px;cursor:pointer">♥ health</button>
</div>
<pre id="portd-output-{id}" style="background:#0d0d1a;padding:10px;border-radius:4px;margin-top:10px;max-height:300px;overflow:auto;font-size:12px;display:none;white-space:pre-wrap"></pre>
</div>
<script>
function portdCall(action,extra){{
  const prefix={base};
  const pre=document.getElementById('portd-output-{id}');
  if(!pre)return;
  pre.style.display='block';
  pre.innerHTML='⏳ '+action+'...';
  const body=Object.assign({{action:action}},extra||{{}});
  fetch(prefix+'/plugin/portd/{id}',{{method:'POST',headers:{{'Content-Type':'application/json'}},body:JSON.stringify(body)}})
  .then(r=>r.json())
  .then(data=>{{pre.innerHTML=(data.status==='ok'?'✅ ':'❌ ')+action+'\n'+(data.output||data.error||'');if(data.status==='ok')setTimeout(()=>location.reload(),700);}})
  .catch(err=>{{pre.innerHTML='❌ '+err;}});
}}
function portdRelease(name){{ if(confirm('Give '+name+' back to the registry?')) portdCall('release',{{name:name}}); }}
function portdHealth(){{ portdCall('health'); }}
</script>"#,
        body = body,
        id = escape_html(paste_id),
        // `base_path` is the server's own prefix, not paste content: quoting it
        // as a JS string keeps a path containing a quote from ending it.
        base = serde_json::to_string(base_path).unwrap_or_else(|_| "\"\"".to_string())
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::time::Duration;

    /// A portd that answers one request, and hands back what it was asked.
    fn stub(status: &'static str, body: &'static str) -> (Client, mpsc::Receiver<String>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                let n = stream.read(&mut buf).unwrap();
                raw.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&raw).to_string();
                if let Some(split) = text.find("\r\n\r\n") {
                    let len = text[..split]
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                        })
                        .unwrap_or(0);
                    if raw.len() >= split + 4 + len || n == 0 {
                        break;
                    }
                } else if n == 0 {
                    break;
                }
            }
            tx.send(String::from_utf8_lossy(&raw).to_string()).unwrap();
            let reply = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(reply.as_bytes()).unwrap();
        });
        let client = Client::new(&url, None, "test".into(), Duration::from_secs(3)).unwrap();
        (client, rx)
    }

    fn input(extra: &[(&str, &str)]) -> PluginInput {
        let mut map = HashMap::new();
        for (k, v) in extra {
            map.insert(k.to_string(), v.to_string());
        }
        PluginInput {
            id: "portd".into(),
            content: Vec::new(),
            mime: "text/plain".into(),
            url: "http://h/paste/portd".into(),
            extra: map,
            meta: Default::default(),
        }
    }

    const REGISTRY: &str = r#"{"drift":null,"managed_block_lines":81,"managed":[{"name":"nginx-front","port":80,"proto":"tcp"},{"name":"kant-tile-org_tile","port":8405,"proto":"tcp"}]}"#;

    #[test]
    fn the_tile_lists_the_registry_and_marks_the_berths() {
        let (client, seen) = stub("200 OK", REGISTRY);
        let plugin = PortdPlugin::with_client(client);
        let out = plugin.execute(&input(&[("action", "view")])).unwrap();

        assert_eq!(out["status"], "ok");
        assert_eq!(out["allocations"], "2");
        // The tile reads, so it asks with a GET and no body.
        let request = seen.recv().unwrap();
        assert!(request.starts_with("GET /ports HTTP/1.1"));
        assert!(!request.to_ascii_lowercase().contains("content-length"));

        let html = &out["html"];
        assert!(html.contains("nginx-front"));
        assert!(html.contains("kant-tile-org_tile"));
        // Only this server's own rows may be given back: one button, on the
        // berth, and none on nginx's row. (`portdRelease` is also the name of
        // the function, so count the onclick that calls it.)
        assert_eq!(html.matches(r#"onclick="portdRelease("#).count(), 1);
        assert!(html.contains("1 of them berth"));
    }

    #[test]
    fn another_services_row_is_not_this_servers_to_release() {
        let (client, seen) = stub("200 OK", "{}");
        let plugin = PortdPlugin::with_client(client);
        let out = plugin.execute(&input(&[("action", "release"), ("name", "nginx-front")])).unwrap();

        assert_eq!(out["status"], "error");
        assert!(out["output"].contains("not this server's to give back"));
        // Refused here, before portd is bothered.
        assert!(seen.try_recv().is_err());
    }

    #[test]
    fn an_allocation_carries_the_name_and_the_port_the_daemon_chose() {
        let body = r#"{"allocation":{"name":"kant-tile-x","port":8411,"proto":"tcp","addr":"127.64.129.1","owner":"systemd:kant-pastebin.service","scope":"loopback","aliases":[],"written":true}}"#;
        let (client, seen) = stub("200 OK", body);
        let plugin = PortdPlugin::with_client(client);
        let out = plugin
            .execute(&input(&[("action", "allocate"), ("name", "kant-tile-x"), ("addr", "127.64.129.1"), ("port", "8405")]))
            .unwrap();

        assert_eq!(out["status"], "ok");
        assert_eq!(out["port"], "8411");
        assert!(out["output"].contains("8411"));
        let request = seen.recv().unwrap();
        assert!(request.starts_with("POST /ports/allocate "));
        assert!(request.contains("\"addr\":\"127.64.129.1\""));
        assert!(request.contains("\"prefer\":8405"));
    }

    #[test]
    fn a_host_without_portd_says_so_instead_of_failing_the_page() {
        let plugin = PortdPlugin { client: None };
        let out = plugin.execute(&input(&[("action", "view")])).unwrap();
        assert_eq!(out["status"], "error");
        assert!(out["output"].contains("no portd"));
        // Still a tile: the frame renders, with the reason in it.
        assert!(out["html"].contains("portd is not answering"));
    }

    #[test]
    fn a_paste_of_the_registry_gets_the_tile_as_a_card() {
        let plugin = PortdPlugin { client: None };
        let mut paste = input(&[("action", "detect")]);
        paste.content = REGISTRY.as_bytes().to_vec();
        let out = plugin.execute(&paste).unwrap();
        assert_eq!(out["is_portd"], "true");
        assert!(out["html"].contains("portd"));

        let mut prose = input(&[("action", "detect")]);
        prose.content = b"Title: not about ports\n\njust words\n".to_vec();
        assert_eq!(plugin.execute(&prose).unwrap()["is_portd"], "false");
    }
}
