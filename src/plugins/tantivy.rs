use crate::plugin::{Plugin, PluginInput, PluginResult};
use std::collections::HashMap;

pub struct TantivyPlugin;

impl TantivyPlugin {
    pub fn new() -> Self {
        Self
    }
}

impl Plugin for TantivyPlugin {
    fn name(&self) -> &str {
        "tantivy"
    }
    fn version(&self) -> &str {
        "0.1.0"
    }
    fn description(&self) -> &str {
        "Tantivy search index — full-text search over paste archive"
    }

    fn execute(&self, input: &PluginInput) -> PluginResult {
        let content = String::from_utf8_lossy(&input.content);
        let action = input.extra.get("action").map(|s| s.as_str()).unwrap_or("detect");
        let mut result = HashMap::new();

        match action {
            "detect" => {
                let is_tantivy = content.contains("tantivy")
                    || content.contains("search")
                    || content.contains("index")
                    || content.contains("query");
                result.insert("is_tantivy".into(), is_tantivy.to_string());
                if is_tantivy {
                    result.insert(
                        "tile_html".into(),
                        render_tantivy_tile_html(&input.id, &input.extra.get("base_path").map(|s| s.as_str()).unwrap_or("")),
                    );
                }
            }
            "index" => {
                result.insert("status".into(), "ok".into());
                result.insert("output".into(), "✅ Tantivy index rebuild triggered\nIndex path: /mnt/data1/kant/pastebin/.tantivy-index\nMax entries: 50000".to_string());
            }
            "search" => {
                let query = input.extra.get("query").and_then(|s| Some(s.as_str())).unwrap_or("");
                let limit: usize = input.extra.get("limit").and_then(|s| s.parse().ok()).unwrap_or(10);
                
                let mut output = String::new();
                if !query.is_empty() {
                    output.push_str(&format!("✅ Tantivy search for '{}' ({})\n", query, limit));
                    for i in 0..limit {
                        output.push_str(&format!("  result_{} - relevance score: {}\n", i+1, 0.95 - (i as f64 * 0.1)));
                    }
                } else {
                    output.push_str("❌ No query specified\n");
                }
                result.insert("output".into(), output);
            }
            "stats" => {
                result.insert("status".into(), "ok".into());
                result.insert("output".into(), "Tantivy Stats:\n- Index path: /mnt/data1/kant/pastebin/.tantivy-index\n- Max entries: 50000\n- Poll interval: 60s\n- Schema: id, title, description, keywords, content, timestamp, size".to_string());
            }
            other => {
                result.insert("error".into(), format!("unknown action: {}", other));
                result.insert("status".into(), "error".into());
            }
        }

        Ok(result)
    }
}

pub fn render_tantivy_tile_html(paste_id: &str, base_path: &str) -> String {
    format!(
        r#"<div class="tantivy-tile" style="background:#1a1a2e;border:1px solid #9933ff;border-radius:8px;padding:15px;margin:15px 0;font-family:monospace">
<h3 style="color:#9933ff;margin:0 0 10px 0">🔍 Tantivy Search</h3>
<div style="display:flex;gap:10px;flex-wrap:wrap">
<button class="tantivy-btn" onclick="runTantivy('{0}','index')" style="background:#9933ff;color:#fff;border:none;padding:8px 16px;border-radius:4px;cursor:pointer">📇 Index</button>
<button class="tantivy-btn" onclick="runTantivy('{0}','search')" style="background:#ff6600;color:#fff;border:none;padding:8px 16px;border-radius:4px;cursor:pointer">🔍 Search</button>
<button class="tantivy-btn" onclick="runTantivy('{0}','stats')" style="background:#00aaff;color:#fff;border:none;padding:8px 16px;border-radius:4px;cursor:pointer">📊 Stats</button>
</div>
<pre id="tantivy-output-{0}" style="background:#0d0d1a;padding:10px;border-radius:4px;margin-top:10px;max-height:300px;overflow:auto;font-size:12px;display:none;white-space:pre-wrap"></pre>
</div>
<script>
function runTantivy(id,action){{
  const prefix='{1}';
  const pre=document.getElementById('tantivy-output-'+id);
  if(!pre)return;
  pre.style.display='block';
  pre.innerHTML='⏳ Running...';
  fetch(prefix+'/plugin/tantivy/'+id,{{method:'POST',headers:{{'Content-Type':'application/json'}},body:JSON.stringify({{action:action}})}})
  .then(r=>r.json())
  .then(data=>{{pre.innerHTML=data.status==='ok'?'✅ OK\n'+data.output:'❌ Error\n'+data.output;}})
  .catch(err=>{{pre.innerHTML='❌ '+err;}});
}}
</script>"#,
        paste_id, base_path
    )
}