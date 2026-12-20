//! Fast tile — the tile-service in `~/projects/fast/crates/tile-service`.
//!
//! That service (`fast-tile-service`, loopback :8870) is where the pastebin's
//! tiles were moved so the web tier stopped also being the renderer: it owns
//! `GET /api/tiles`, `POST /tiles/{name}`, `/status`, `/ipfs`, lean/rust/linkchain
//! forwarding. This plugin is the paste-side surface for it: a paste that names
//! the fast tile service gets a card whose buttons ask this plugin, and the
//! plugin asks the service over a loopback socket — the same no-shell-out HTTP
//! GET the shmem plugin uses against :8150. Nothing is spawned here.

use crate::plugin::{Plugin, PluginInput, PluginResult};
use std::collections::HashMap;

pub struct FastPlugin;

impl FastPlugin {
    pub fn new() -> Self {
        Self
    }
}

pub fn is_fast(content: &str) -> bool {
    content.contains("[[fast]]")
        || content.contains("fast-tile-service")
        || content.contains("tile-service")
        || content.contains("fast-tile")
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#x27;")
}

pub fn render_fast_tile_html(paste_id: &str, base_path: &str) -> String {
    let id = html_escape(paste_id);
    let base = html_escape(base_path);
    format!(
        r##"<div class="fast-tile" style="background:#1a1a2e;border:1px solid #00cc88;border-radius:8px;padding:15px;margin:15px 0;font-family:monospace">
<h3 style="color:#00cc88;margin:0 0 10px 0">⚡ Fast Tile Service</h3>
<div style="display:flex;gap:10px;flex-wrap:wrap">
<button class="fast-btn" onclick="runFast('{id}','health')" style="background:#00cc88;color:#000;border:none;padding:8px 16px;border-radius:4px;cursor:pointer">💓 Health</button>
<button class="fast-btn" onclick="runFast('{id}','manifest')" style="background:#00aaff;color:#fff;border:none;padding:8px 16px;border-radius:4px;cursor:pointer">🗂 Manifest</button>
<button class="fast-btn" onclick="runFast('{id}','status')" style="background:#9933ff;color:#fff;border:none;padding:8px 16px;border-radius:4px;cursor:pointer">📊 Status</button>
</div>
<pre id="fast-output-{id}" style="background:#0d0d1a;padding:10px;border-radius:4px;margin-top:10px;max-height:300px;overflow:auto;font-size:12px;display:none;white-space:pre-wrap"></pre>
</div>
<script>
function runFast(id,action){{
  const pre=document.getElementById('fast-output-'+id);
  if(!pre)return;
  pre.style.display='block';
  pre.textContent='⏳ Running...';
  fetch('{base}/plugin/fast/'+id,{{method:'POST',headers:{{'Content-Type':'application/json'}},body:JSON.stringify({{action:action}})}})
  .then(r=>r.json())
  .then(data=>{{pre.textContent=data.status==='ok'?'✅ OK\n'+(data.output||''):'❌ Error\n'+(data.output||data.error||'');}})
  .catch(err=>{{pre.textContent='❌ '+err;}});
}}
</script>"##
    )
}

/// Loopback HTTP/1.0 GET against the tile service — a socket, not a shell-out.
/// The service closes the socket when done, so read-to-end suffices; a
/// chunked reply is decoded well enough by taking de-chunked lines as-is in
/// `http_get_body` callers (status text is diagnostic only).
fn http_get(port_path: &str) -> Result<String, String> {
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::time::Duration;
    let mut stream =
        TcpStream::connect(("127.0.0.1", 8870)).map_err(|e| format!("connect 127.0.0.1:8870: {e}"))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .map_err(|e| format!("set timeout: {e}"))?;
    let request = format!(
        "GET {port_path} HTTP/1.0\r\nHost: 127.0.0.1\r\nUser-Agent: kant-pastebin-fast-tile\r\nAccept: */*\r\nConnection: close\r\n\r\n"
    );
    stream
        .write_all(request.as_bytes())
        .map_err(|e| format!("write: {e}"))?;
    let mut raw = Vec::new();
    stream
        .read_to_end(&mut raw)
        .map_err(|e| format!("read: {e}"))?;
    let text = String::from_utf8_lossy(&raw).into_owned();
    let header_end = text
        .find("\r\n\r\n")
        .ok_or_else(|| "no header terminator in reply from tile-service".to_string())?;
    let head = &text[..header_end];
    let status: u16 = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .ok_or_else(|| "malformed status line from tile-service".to_string())?;
    if !(200..300).contains(&status) {
        return Err(format!("HTTP {status} from tile-service{port_path}"));
    }
    Ok(text[header_end + 4..].to_string())
}

impl Plugin for FastPlugin {
    fn name(&self) -> &str {
        "fast"
    }
    fn version(&self) -> &str {
        "0.1.0"
    }
    fn description(&self) -> &str {
        "Fast tile-service (~/projects/fast, :8870) — health, tile manifest, live status"
    }

    fn execute(&self, input: &PluginInput) -> PluginResult {
        let content = String::from_utf8_lossy(&input.content);
        let action = input.extra.get("action").map(|s| s.as_str()).unwrap_or("detect");
        let base = input.extra.get("base_path").map(|s| s.as_str()).unwrap_or("").to_string();
        let mut result = HashMap::new();
        match action {
            "detect" => {
                let hit = is_fast(&content);
                result.insert("is_fast".into(), hit.to_string());
                if hit {
                    result.insert(
                        "tile_html".into(),
                        render_fast_tile_html(&input.id, &base),
                    );
                }
            }
            "health" | "manifest" | "status" => {
                let path = match action {
                    "health" => "/health",
                    "manifest" => "/api/tiles",
                    _ => "/status.json",
                };
                match http_get(path) {
                    Ok(body) => {
                        result.insert("status".into(), "ok".into());
                        let trimmed: String = body.chars().take(4000).collect();
                        result.insert("output".into(), trimmed);
                    }
                    Err(e) => {
                        result.insert("status".into(), "error".into());
                        result.insert(
                            "output".into(),
                            format!("❌ fast tile-service unreachable at 127.0.0.1:8870{path}: {e}"),
                        );
                    }
                }
            }
            other => {
                result.insert("error".into(), format!("unknown action: {}", other));
                result.insert("status".into(), "error".into());
            }
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin::PluginInput;
    use std::collections::HashMap as Map;

    fn input(content: &str, action: &str) -> PluginInput {
        let mut extra = Map::new();
        extra.insert("action".to_string(), action.to_string());
        PluginInput {
            id: "p1".into(),
            content: content.as_bytes().to_vec(),
            mime: "text/plain".into(),
            url: "http://x/p1".into(),
            extra,
        }
    }

    #[test]
    fn detect_only_on_marker() {
        assert!(is_fast("[[fast]]"));
        assert!(is_fast("fast-tile-service :8870"));
        assert!(!is_fast("a fast paste about indexes"));
        let hit = FastPlugin::new().execute(&input("[[fast]]", "detect")).unwrap();
        assert!(hit.get("tile_html").unwrap().contains("fast-tile"));
        let miss = FastPlugin::new().execute(&input("plain", "detect")).unwrap();
        assert!(!miss.contains_key("tile_html"));
    }
}
