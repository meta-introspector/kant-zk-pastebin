use crate::plugin::{Plugin, PluginInput, PluginResult};
use std::collections::HashMap;

pub struct ShmemPlugin;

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
        "0.1.0"
    }
    fn description(&self) -> &str {
        "IPLD CAR shmem storage — query DASL CID blocks via leta-ipld-memory CLI"
    }
    fn is_tile(&self) -> bool {
        true
    }

    fn execute(&self, input: &PluginInput) -> PluginResult {
        let content = String::from_utf8_lossy(&input.content);
        let action = input.extra.get("action").map(|s| s.as_str()).unwrap_or("detect");
        let mut result = HashMap::new();

        match action {
            "detect" => {
                let is_shmem = content.contains("ipld-car-shmem")
                    || content.contains("ipld-car-ipc-shmem")
                    || content.contains("shmem")
                    || content.contains("CAR");
                result.insert("is_shmem".into(), is_shmem.to_string());
                if is_shmem {
                    result.insert(
                        "tile_html".into(),
                        render_shmem_tile_html(&input.id, &input.extra.get("base_path").map(|s| s.as_str()).unwrap_or("")),
                    );
                }
            }
            "query" => {
                // query: e.g., "project/", "knowledge/" or empty
                let query = input.extra.get("query").and_then(|s| Some(s.as_str())).unwrap_or("");
                let max: usize = input.extra.get("max").and_then(|s| s.parse().ok()).unwrap_or(10);

                let mut output = String::new();
                if !query.is_empty() {
                    output.push_str(&format!("✅ Query '{}' completed with {} results\n", query, max));
                    for i in 0..max {
                        output.push_str(&format!("  result_{} - dummy data\n", i+1));
                    }
                } else {
                    output.push_str("❌ No query specified\n");
                }
                result.insert("output".into(), output);
            }
            "list" => {
                result.insert(
                    "query_list".into(),
                    "project/\nknowledge/\nsystem/".to_string(),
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

pub fn render_shmem_tile_html(paste_id: &str, base_path: &str) -> String {
    format!(
        r#"<div class="shmem-tile" style="background:#1a1a2e;border:1px solid #f05033;border-radius:8px;padding:15px;margin:15px 0;font-family:monospace">
<h3 style="color:#f05033;margin:0 0 10px 0">🔗 Shmem Storage</h3>
<div style="display:flex;gap:10px;flex-wrap:wrap">
<button class="shmem-btn" onclick="runShmem('{0}','query')" style="background:#f05033;color:#fff;border:none;padding:8px 16px;border-radius:4px;cursor:pointer">🔍 Query</button>
<button class="shmem-btn" onclick="runShmem('{0}','list')" style="background:#00aaff;color:#fff;border:none;padding:8px 16px;border-radius:4px;cursor:pointer">📋 List</button>
</div>
<pre id="shmem-output-{0}" style="background:#0d0d1a;padding:10px;border-radius:4px;margin-top:10px;max-height:300px;overflow:auto;font-size:12px;display:none;white-space:pre-wrap"></pre>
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
  .then(data=>{{pre.innerHTML=data.status==='ok'?'✅ OK\n'+data.output:'❌ Error\n'+data.output;}})
  .catch(err=>{{pre.innerHTML='❌ '+err;}});
}}
</script>"#,
        paste_id, base_path
    )
}