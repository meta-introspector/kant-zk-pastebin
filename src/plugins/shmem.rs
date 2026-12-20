use crate::plugin::{Plugin, PluginInput, PluginResult};
use serde::Deserialize;
use std::collections::HashMap;

/// One entry of the shmem service's `/blocks` listing. Unknown fields
/// (`compressed`, `deduped`, `read_only`) are ignored rather than rejected, so
/// a service that grows a field does not break every consumer.
#[derive(Deserialize)]
struct BlockEntry {
    cid: String,
    path: String,
    description: String,
    size: u64,
}

/// `(cid, path, description, size)` — the tuple every arm below prints from.
type Block = (String, String, String, u64);

pub struct ShmemPlugin;

/// The pool this plugin reads: `host:port` of an `ipld-car-shmem-server`'s
/// HTTP API. The pools are per-purpose and each picks its own port, so the
/// address is configuration, not a constant — `KANT_SHMEM_HTTP` when set,
/// otherwise the pastebin's own block store (pool "pastes").
fn pool_addr() -> (String, u16) {
    let raw = std::env::var("KANT_SHMEM_HTTP").unwrap_or_else(|_| "127.0.0.1:8153".to_string());
    let (host, port) = raw.rsplit_once(':').unwrap_or(("127.0.0.1", "8153"));
    (host.to_string(), port.parse().unwrap_or(8153))
}

/// How many blocks one `/blocks` call asks for. The pool answers 1,000 by
/// default and the pastebin's own pool holds ~10,000, so a default-sized
/// listing would make a query that matches report "0 of 1000" while the block
/// it named is there. The reply is ~280 B per block, so this costs a few MB
/// once per press.
const LIST_LIMIT: usize = 50_000;

fn blocks_path() -> String {
    format!("/blocks?limit={}", LIST_LIMIT)
}

impl ShmemPlugin {
    pub fn new() -> Self {
        Self
    }
}

impl Plugin for ShmemPlugin {
    fn name(&self) -> &str {
        "shmem"
    }
    fn version(&self) -> &str {
        "0.2.0"
    }
    fn description(&self) -> &str {
        "IPLD CAR shmem storage — query live DASL CID blocks from the shmem HTTP service"
    }

    fn execute(&self, input: &PluginInput) -> PluginResult {
        let content = String::from_utf8_lossy(&input.content);
        let action = input
            .extra
            .get("action")
            .map(|s| s.as_str())
            .unwrap_or("detect");
        let base_path = input
            .extra
            .get("base_path")
            .map(|s| s.as_str())
            .unwrap_or("");
        let mut result = HashMap::new();

        match action {
            "detect" => {
                let is_shmem = is_shmem(&content);
                result.insert("is_shmem".into(), is_shmem.to_string());
                if is_shmem {
                    result.insert(
                        "tile_html".into(),
                        render_shmem_tile_html(&input.id, base_path),
                    );
                }
            }
            "health" => match http_get(&pool_addr().0, pool_addr().1, "/health") {
                Ok(body) => {
                    result.insert("status".into(), "ok".into());
                    result.insert(
                        "output".into(),
                        format!("✅ Shmem service healthy\n{}", body.trim()),
                    );
                }
                Err(e) => {
                    result.insert("status".into(), "error".into());
                    result.insert(
                        "output".into(),
                        format!("❌ Shmem service unreachable: {}", e),
                    );
                }
            },
            "query" => {
                let query = input
                    .extra
                    .get("query")
                    .map(|s| s.as_str())
                    .unwrap_or("");
                let max: usize = input
                    .extra
                    .get("max")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(20);
                let mut output = String::new();
                match http_get(&pool_addr().0, pool_addr().1, &blocks_path()) {
                    Ok(body) => match parse_blocks(&body) {
                        Ok(blocks) => {
                            let matched: Vec<&Block> = blocks
                                .iter()
                                .filter(|(_, path, desc, _)| {
                                    query.is_empty()
                                        || path.contains(query)
                                        || desc.contains(query)
                                })
                                .take(max)
                                .collect();
                            output.push_str(&format!(
                                "✅ Query '{}' → {} of {} blocks (live from :{})\n",
                                if query.is_empty() { "*" } else { query },
                                matched.len(),
                                blocks.len(),
                                pool_addr().1
                            ));
                            for (cid, path, desc, size) in matched {
                                let short_cid = if cid.len() > 16 { &cid[..16] } else { cid };
                                let desc_short: String = desc.chars().take(60).collect();
                                output.push_str(&format!(
                                    "  • {}  [{}]  {}B\n    {}…\n",
                                    path, short_cid, size, desc_short
                                ));
                            }
                            result.insert("status".into(), "ok".into());
                            result.insert("output".into(), output);
                        }
                        Err(e) => {
                            result.insert("status".into(), "error".into());
                            result.insert("output".into(), format!("❌ {}", e));
                        }
                    },
                    Err(e) => {
                        result.insert("status".into(), "error".into());
                        result.insert(
                            "output".into(),
                            format!("❌ Shmem query failed: {}", e),
                        );
                    }
                }
            }
            "list" => match http_get(&pool_addr().0, pool_addr().1, &blocks_path()) {
                Ok(body) => match parse_blocks(&body) {
                    Ok(blocks) => {
                        let mut prefixes = std::collections::BTreeSet::new();
                        for (_, path, _, _) in &blocks {
                            if let Some(p) = path.split('/').next() {
                                prefixes.insert(p.to_string());
                            }
                        }
                        let mut output = format!(
                            "✅ {} blocks, {} top-level prefixes\n",
                            blocks.len(),
                            prefixes.len()
                        );
                        for prefix in &prefixes {
                            let count = blocks
                                .iter()
                                .filter(|(_, path, _, _)| path.starts_with(prefix))
                                .count();
                            output.push_str(&format!("  {}/  ({} blocks)\n", prefix, count));
                        }
                        result.insert("status".into(), "ok".into());
                        result.insert("list".into(), output);
                    }
                    Err(e) => {
                        result.insert("status".into(), "error".into());
                        result.insert("output".into(), format!("❌ {}", e));
                    }
                },
                Err(e) => {
                    result.insert("status".into(), "error".into());
                    result.insert("output".into(), format!("❌ Shmem list failed: {}", e));
                }
            },
            other => {
                result.insert("error".into(), format!("unknown action: {}", other));
                result.insert("status".into(), "error".into());
            }
        }

        Ok(result)
    }
}

/// GET `http://host:port/path` and return the body.
///
/// HTTP/1.0 with `Connection: close` and a read-to-end: the shmem pools are
/// plain local services and close the socket when the reply is done, so no
/// Content-Length bookkeeping is needed. Chunked replies are decoded if the
/// server sends them anyway. Sync on purpose — `Plugin::execute` is sync and
/// the repo's rule is no shell-out, so this is a socket, not `curl`.
fn http_get(host: &str, port: u16, path: &str) -> Result<String, String> {
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::time::Duration;

    let mut stream = TcpStream::connect((host, port))
        .map_err(|e| format!("connect {}:{}: {}", host, port, e))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .map_err(|e| format!("set timeout: {}", e))?;
    let request = format!(
        "GET {} HTTP/1.0\r\nHost: {}\r\nUser-Agent: kant-pastebin-shmem\r\nAccept: */*\r\nConnection: close\r\n\r\n",
        path, host
    );
    stream
        .write_all(request.as_bytes())
        .map_err(|e| format!("write: {}", e))?;
    let mut raw = Vec::new();
    stream
        .read_to_end(&mut raw)
        .map_err(|e| format!("read: {}", e))?;
    let text = String::from_utf8_lossy(&raw).into_owned();

    let header_end = text
        .find("\r\n\r\n")
        .ok_or_else(|| format!("no header terminator in reply from {}:{}{}", host, port, path))?;
    let head = &text[..header_end];
    let mut body = text[header_end + 4..].to_string();

    let status: u16 = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .ok_or_else(|| format!("malformed status line from {}:{}{}", host, port, path))?;
    if !(200..300).contains(&status) {
        return Err(format!(
            "HTTP {} from {}:{}{}: {}",
            status,
            host,
            port,
            path,
            body.chars().take(120).collect::<String>()
        ));
    }

    let chunked = head
        .lines()
        .any(|l| l.to_ascii_lowercase().starts_with("transfer-encoding:") && l.to_ascii_lowercase().contains("chunked"));
    if chunked {
        body = decode_chunked(&body);
    }
    Ok(body)
}

/// Decode an HTTP/1.1 chunked body: `<hex size>\r\n<data>\r\n…0\r\n\r\n`.
fn decode_chunked(body: &str) -> String {
    let mut out = String::new();
    let mut rest = body;
    loop {
        let Some(nl) = rest.find("\r\n") else { break };
        let size_str = rest[..nl].split(';').next().unwrap_or("").trim();
        let Ok(size) = usize::from_str_radix(size_str, 16) else { break };
        let start = nl + 2;
        if size == 0 || start + size > rest.len() {
            break;
        }
        out.push_str(&rest[start..start + size]);
        rest = &rest[start + size..];
        if rest.starts_with("\r\n") {
            rest = &rest[2..];
        }
    }
    out
}

/// `/blocks` → the tuples the arms print. Deserialization happens once, here,
/// so a malformed reply is one error and not three.
fn parse_blocks(body: &str) -> Result<Vec<Block>, String> {
    let blocks: Vec<BlockEntry> =
        serde_json::from_str(body).map_err(|e| format!("parse error: {}", e))?;
    Ok(blocks
        .into_iter()
        .map(|b| (b.cid, b.path, b.description, b.size))
        .collect())
}

pub fn is_shmem(content: &str) -> bool {
    content.contains("[[shmem]]")
        || content.contains("ipld-car-shmem")
        || content.contains("ipld-car-ipc-shmem")
        || content.contains("shmem")
        || content.contains("CAR")
}

pub fn render_shmem_tile_html(paste_id: &str, base_path: &str) -> String {
    format!(
        r#"<div class="shmem-tile" style="background:#1a1a2e;border:1px solid #f05033;border-radius:8px;padding:15px;margin:15px 0;font-family:monospace">
<h3 style="color:#f05033;margin:0 0 10px 0">🔗 Shmem Storage</h3>
<div style="display:flex;gap:10px;flex-wrap:wrap;align-items:center">
<input id="shmem-query-{0}" placeholder="path prefix e.g. task-run/" style="padding:8px;border-radius:4px;border:1px solid #444;background:#0d0d1a;color:#eee;min-width:200px" />
<button class="shmem-btn" onclick="runShmem('{0}','query')" style="background:#f05033;color:#fff;border:none;padding:8px 16px;border-radius:4px;cursor:pointer">🔍 Query</button>
<button class="shmem-btn" onclick="runShmem('{0}','list')" style="background:#00aaff;color:#fff;border:none;padding:8px 16px;border-radius:4px;cursor:pointer">📋 List</button>
<button class="shmem-btn" onclick="runShmem('{0}','health')" style="background:#2ecc71;color:#fff;border:none;padding:8px 16px;border-radius:4px;cursor:pointer">💓 Health</button>
</div>
<pre id="shmem-output-{0}" style="background:#0d0d1a;padding:10px;border-radius:4px;margin-top:10px;max-height:400px;overflow:auto;font-size:12px;display:none;white-space:pre-wrap"></pre>
</div>
<script>
function runShmem(id,action){{
  const prefix='{1}';
  const pre=document.getElementById('shmem-output-'+id);
  if(!pre)return;
  pre.style.display='block';
  pre.innerHTML='⏳ Running...';
  fetch(prefix+'/plugin/shmem/'+id,{{method:'POST',headers:{{'Content-Type':'application/json'}},body:JSON.stringify({{action:action}})}})
  .then(r=>r.json())
  .then(data=>{{pre.innerHTML=data.status==='ok'?'✅ OK\n'+(data.output||data.list):'❌ Error\n'+(data.output||data.error||'');}})
  .catch(err=>{{pre.innerHTML='❌ '+err;}});
}}
</script>"#,
        paste_id, base_path
    )
}
