//! Vendormod tile — cargo-vendormod's control surface, from a paste.
//!
//! cargo-vendormod (git-submodule vendoring for Cargo: ingest, memecache,
//! scan-index/catalog/tree, deep-scan) already has its data published as
//! DAG-CBOR in IPLD shmem and described by tile definitions in `~/DOCS`
//! (`vendormod-*-tile-def.json`, `VENDORMOD_CONTROL_TILES.md`): module tree,
//! refactor replay, shmem index, command catalog. This plugin is the
//! paste-side card for that surface — a paste that mentions vendormod gets
//! buttons for its catalog actions. Actions answer from the plugin like its
//! siblings (no shell-out in the web tier); the data itself lives in shmem
//! and is read through the shmem tile.

use crate::plugin::{Plugin, PluginInput, PluginResult};
use std::collections::HashMap;

pub struct VendormodPlugin;

impl VendormodPlugin {
    pub fn new() -> Self {
        Self
    }
}

pub fn is_vendormod(content: &str) -> bool {
    content.contains("[[vendormod]]")
        || content.contains("vendormod")
        || content.contains("cargo-vendormod")
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#x27;")
}

pub fn render_vendormod_tile_html(paste_id: &str, base_path: &str) -> String {
    let id = html_escape(paste_id);
    let base = html_escape(base_path);
    format!(
        r##"<div class="vendormod-tile" style="background:#1a1a2e;border:1px solid #f7b731;border-radius:8px;padding:15px;margin:15px 0;font-family:monospace">
<h3 style="color:#f7b731;margin:0 0 10px 0">📦 Vendormod</h3>
<div style="display:flex;gap:10px;flex-wrap:wrap">
<button class="vendormod-btn" onclick="runVendormod('{id}','modules')" style="background:#f7b731;color:#000;border:none;padding:8px 16px;border-radius:4px;cursor:pointer">🌲 Modules</button>
<button class="vendormod-btn" onclick="runVendormod('{id}','catalog')" style="background:#00aaff;color:#fff;border:none;padding:8px 16px;border-radius:4px;cursor:pointer">🗂 Catalog</button>
<button class="vendormod-btn" onclick="runVendormod('{id}','shmem')" style="background:#9933ff;color:#fff;border:none;padding:8px 16px;border-radius:4px;cursor:pointer">🔗 Shmem index</button>
<button class="vendormod-btn" onclick="runVendormod('{id}','health')" style="background:#2ecc71;color:#000;border:none;padding:8px 16px;border-radius:4px;cursor:pointer">💓 Health</button>
</div>
<pre id="vendormod-output-{id}" style="background:#0d0d1a;padding:10px;border-radius:4px;margin-top:10px;max-height:300px;overflow:auto;font-size:12px;display:none;white-space:pre-wrap"></pre>
</div>
<script>
function runVendormod(id,action){{
  const pre=document.getElementById('vendormod-output-'+id);
  if(!pre)return;
  pre.style.display='block';
  pre.textContent='⏳ Running...';
  fetch('{base}/plugin/vendormod/'+id,{{method:'POST',headers:{{'Content-Type':'application/json'}},body:JSON.stringify({{action:action}})}})
  .then(r=>r.json())
  .then(data=>{{pre.textContent=data.status==='ok'?'✅ OK\n'+(data.output||' done'):'❌ Error\n'+(data.output||data.error||'');}})
  .catch(err=>{{pre.textContent='❌ '+err;}});
}}
</script>"##
    )
}

impl Plugin for VendormodPlugin {
    fn name(&self) -> &str {
        "vendormod"
    }
    fn version(&self) -> &str {
        "0.1.0"
    }
    fn description(&self) -> &str {
        "cargo-vendormod — submodule vendoring catalog, module tree, shmem index (data in IPLD shmem)"
    }

    fn execute(&self, input: &PluginInput) -> PluginResult {
        let content = String::from_utf8_lossy(&input.content);
        let action = input.extra.get("action").map(|s| s.as_str()).unwrap_or("detect");
        let base = input.extra.get("base_path").map(|s| s.as_str()).unwrap_or("").to_string();
        let mut result = HashMap::new();
        match action {
            "detect" => {
                let hit = is_vendormod(&content);
                result.insert("is_vendormod".into(), hit.to_string());
                if hit {
                    result.insert(
                        "tile_html".into(),
                        render_vendormod_tile_html(&input.id, &base),
                    );
                }
            }
            "modules" | "catalog" | "shmem" | "health" => {
                result.insert("status".into(), "error".into());
                result.insert(
                    "output".into(),
                    "vendormod data lives in IPLD shmem (vendormod/ prefix) and its tile server; \
                     no shell-out from the web tier — see the shmem tile"
                        .to_string(),
                );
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
        assert!(is_vendormod("[[vendormod]]"));
        assert!(is_vendormod("cargo-vendormod scan-index"));
        assert!(!is_vendormod("vendoring considered harmful, generally"));
        let hit = VendormodPlugin::new()
            .execute(&input("cargo-vendormod", "detect"))
            .unwrap();
        assert!(hit.get("tile_html").unwrap().contains("vendormod-tile"));
        let miss = VendormodPlugin::new().execute(&input("plain", "detect")).unwrap();
        assert!(!miss.contains_key("tile_html"));
    }
}
