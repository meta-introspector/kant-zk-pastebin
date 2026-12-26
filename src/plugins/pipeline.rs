//! Pipeline tile — a single named pipeline's card.
//!
//! `pipelight` owns a paste that *declares* pipelines (`[[pipelines]]` TOML/YAML
//! with one Run button per declared name, posted to the pipeline API). This
//! tile is the narrower sibling for a paste that names *one* pipeline to work
//! on: `[[pipeline]]` or a top-level `pipeline: <name>` line. Detection is
//! deliberately narrower than pipelight's so a declaration paste does not draw
//! both cards; the name scan is shared with pipelight (`pipeline_names`), which
//! only ever feeds a request the API re-checks against its allowlist.
//!
//! Like pipelight, nothing runs in the web tier: buttons POST to this plugin,
//! which answers the same refusal a pipelight-adjacent action would, and the
//! actual start goes through the pipeline API the pipelight tile already uses.

use crate::plugin::{Plugin, PluginInput, PluginResult};
use std::collections::HashMap;

pub struct PipelinePlugin;

impl PipelinePlugin {
    pub fn new() -> Self {
        Self
    }
}

/// Narrow on purpose (see module docs): `[[pipeline]]` or a `pipeline:` line,
/// never the plural declaration forms pipelight claims.
pub fn is_pipeline(content: &str) -> bool {
    if content.contains("[[pipeline]]") {
        return true;
    }
    content
        .lines()
        .any(|l| l.trim_start().starts_with("pipeline:"))
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#x27;")
}

/// Names this paste declares, via pipelight's scanner (shared, tested there).
pub fn pipeline_names_of(content: &str) -> Vec<String> {
    crate::plugins::pipelight::pipeline_names(content)
}

pub fn render_pipeline_tile_html(paste_id: &str, base_path: &str, names: &[String]) -> String {
    let id = html_escape(paste_id);
    let base = html_escape(base_path);
    let listed: Vec<String> = names
        .iter()
        .take(12)
        .map(|n| format!("<code>{}</code>", html_escape(n)))
        .collect();
    let names_html = if listed.is_empty() {
        "no pipeline name declared — add `name = \"…\"` (TOML) or `- name: …` (YAML)".to_string()
    } else {
        listed.join(" · ")
    };
    format!(
        r##"<div class="pipeline-tile" style="background:#1a1a2e;border:1px solid #ff8800;border-radius:8px;padding:15px;margin:15px 0;font-family:monospace">
<h3 style="color:#ff8800;margin:0 0 6px 0">🔁 Pipeline</h3>
<div style="color:#ccc;font-size:12px;margin-bottom:8px">{names_html}</div>
<div style="display:flex;gap:10px;flex-wrap:wrap">
<button class="pipeline-btn" onclick="runPipeline('{id}','list')" style="background:#ff8800;color:#000;border:none;padding:8px 16px;border-radius:4px;cursor:pointer">📋 List</button>
<button class="pipeline-btn" onclick="runPipeline('{id}','status')" style="background:#6c757d;color:#fff;border:none;padding:8px 16px;border-radius:4px;cursor:pointer">📊 Status</button>
<button class="pipeline-btn" onclick="runPipeline('{id}','run')" style="background:#00aaff;color:#fff;border:none;padding:8px 16px;border-radius:4px;cursor:pointer">▶ Run</button>
</div>
<pre id="pipeline-output-{id}" style="background:#0d0d1a;padding:10px;border-radius:4px;margin-top:10px;max-height:300px;overflow:auto;font-size:12px;display:none;white-space:pre-wrap"></pre>
</div>
<script>
function runPipeline(id,action){{
  const pre=document.getElementById('pipeline-output-'+id);
  if(!pre)return;
  pre.style.display='block';
  pre.textContent='⏳ Running...';
  fetch('{base}/plugin/pipeline/'+id,{{method:'POST',headers:{{'Content-Type':'application/json'}},body:JSON.stringify({{action:action}})}})
  .then(r=>r.json())
  .then(data=>{{pre.textContent=data.status==='ok'?'✅ OK\n'+(data.output||' done'):'❌ Error\n'+(data.output||data.error||'');}})
  .catch(err=>{{pre.textContent='❌ '+err;}});
}}
</script>"##
    )
}

impl Plugin for PipelinePlugin {
    fn name(&self) -> &str {
        "pipeline"
    }
    fn version(&self) -> &str {
        "0.1.0"
    }
    fn description(&self) -> &str {
        "Pipeline — one named pipeline's status/run card (starts go through the pipeline API)"
    }

    fn execute(&self, input: &PluginInput) -> PluginResult {
        let content = String::from_utf8_lossy(&input.content);
        let action = input.extra.get("action").map(|s| s.as_str()).unwrap_or("detect");
        let base = input.extra.get("base_path").map(|s| s.as_str()).unwrap_or("").to_string();
        let mut result = HashMap::new();
        match action {
            "detect" => {
                let hit = is_pipeline(&content);
                result.insert("is_pipeline".into(), hit.to_string());
                if hit {
                    let names = pipeline_names_of(&content);
                    result.insert(
                        "tile_html".into(),
                        render_pipeline_tile_html(&input.id, &base, &names),
                    );
                }
            }
            "list" | "status" | "run" => {
                result.insert("status".into(), "error".into());
                result.insert(
                    "output".into(),
                    "pipeline actions run through the pipeline API (see the pipelight tile); \
                     no shell-out from the web tier"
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
    fn narrow_detection_does_not_claim_pipelight_declarations() {
        assert!(is_pipeline("[[pipeline]]\nname = \"build\""));
        assert!(is_pipeline("pipeline: build"));
        // pipelight's declaration forms are pipelight's card, not this one.
        assert!(!is_pipeline("[[pipelines]]\nname = \"build\""));
        assert!(!is_pipeline("pipelines:\n  - name: build"));
        assert!(!is_pipeline("plain prose about pipelines"));
    }

    #[test]
    fn detect_renders_names() {
        let hit = PipelinePlugin::new()
            .execute(&input("[[pipeline]]\nname = \"build\"", "detect"))
            .unwrap();
        let html = hit.get("tile_html").unwrap();
        assert!(html.contains("pipeline-tile"));
        assert!(html.contains("build"));
        let miss = PipelinePlugin::new().execute(&input("plain", "detect")).unwrap();
        assert!(!miss.contains_key("tile_html"));
    }
}
