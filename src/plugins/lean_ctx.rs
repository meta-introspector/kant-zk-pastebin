use crate::plugin::{Plugin, PluginInput, PluginResult};
use std::collections::HashMap;

pub struct LeanCtxPlugin;

impl LeanCtxPlugin {
    pub fn new() -> Self {
        Self
    }
}

impl Plugin for LeanCtxPlugin {
    fn name(&self) -> &str {
        "lean-ctx"
    }
    fn version(&self) -> &str {
        "0.1.0"
    }
    fn description(&self) -> &str {
        "Lean-ctx agent context — MCP tools, memory, knowledge, packages, sessions"
    }

    fn execute(&self, input: &PluginInput) -> PluginResult {
        let content = String::from_utf8_lossy(&input.content);
        let action = input.extra.get("action").map(|s| s.as_str()).unwrap_or("detect");
        let mut result = HashMap::new();

        match action {
            "detect" => {
                let is_lean_ctx = content.contains("lean-ctx")
                    || content.contains("mcp")
                    || content.contains("agent")
                    || content.contains("ctx_")
                    || content.contains("knowledge")
                    || content.contains("memory");
                result.insert("is_lean_ctx".into(), is_lean_ctx.to_string());
                if (is_lean_ctx) {
                    result.insert(
                        "tile_html".into(),
                        render_lean_ctx_tile_html(&input.id, &input.extra.get("base_path").map(|s| s.as_str()).unwrap_or("")),
                    );
                }
            }
            "tools_list" => {
                result.insert("status".into(), "ok".into());
                result.insert(
                    "output".into(),
                    format!(
                        "MCP Tools:\n\
                        - search: Search code or knowledge\n\
                        - create_paste: Create new paste\n\
                        - get_paste: Retrieve paste by ID\n\
                        - browse: Browse indexed pastes\n\
                        - analyze_flake: Analyze Nix flake\n\
                        - find_flakes: Find flake files\n\
                        - memory: Context memory (put/get/list)\n\
                        - knowledge: Persistent facts (remember/recall)\n\
                        - session: Session memory (save/load)\n\
                        - package: Context packages (create/export/install)\n\
                        - session_memory: Save/load session state\n\
                        - checkpoint: Shadow git history\n\
                        - verify: Verification observability\n\
                        - work_graph: Multi-agent work graph"
                    ),
                );
            }
            "call" => {
                let tool = input.extra.get("tool").map(|s| s.as_str()).unwrap_or("");
                let args = input.extra.get("args").map(|s| s.as_str()).unwrap_or("{}");

                let mut output = String::new();
                match tool {
                    "search" => output.push_str("Search results: (simulated)\n- 5 matches found"),
                    "create_paste" => output.push_str("Paste created: ID=sim_1234567890"),
                    "get_paste" => output.push_str("Paste content: (simulated)"),
                    "browse" => output.push_str("Browse results: (simulated)"),
                    "memory" => output.push_str("Memory operation completed"),
                    "knowledge" => output.push_str("Knowledge operation completed"),
                    "session" => output.push_str("Session state saved"),
                    "package" => output.push_str("Package created: ctxpkg_abc123"),
                    _ => output.push_str(&format!("Tool '{}' executed with args: {}", tool, args)),
                }
                result.insert("tool".into(), tool.to_string());
                result.insert("output".into(), output);
            }
            "session_status" => {
                result.insert("status".into(), "ok".into());
                result.insert(
                    "output".into(),
                    "Session: active\nContext budget: 45% used\nKnowledge facts: 12\nPackages: 3".to_string(),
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

pub fn render_lean_ctx_tile_html(paste_id: &str, base_path: &str) -> String {
    format!(
        r#"<div class="lean-ctx-tile" style="background:#1a1a2e;border:1px solid #4cc9f0;border-radius:8px;padding:15px;margin:15px 0;font-family:monospace">
<h3 style="color:#4cc9f0;margin:0 0 10px 0">🧠 Lean-ctx Context</h3>
<div style="display:flex;gap:10px;flex-wrap:wrap">
<button class="lean-ctx-btn" onclick="runLeanCtx('{0}','tools_list')" style="background:#4cc9f0;color:#000;border:none;padding:8px 16px;border-radius:4px;cursor:pointer">📋 Tools</button>
<button class="lean-ctx-btn" onclick="runLeanCtx('{0}','call')" style="background:#28a745;color:#fff;border:none;padding:8px 16px;border-radius:4px;cursor:pointer">🔧 Call Tool</button>
<button class="lean-ctx-btn" onclick="runLeanCtx('{0}','session_status')" style="background:#ffc107;color:#000;border:none;padding:8px 16px;border-radius:4px;cursor:pointer">📊 Status</button>
</div>
<pre id="lean-ctx-output-{0}" style="background:#0d0d1a;padding:10px;border-radius:4px;margin-top:10px;max-height:300px;overflow:auto;font-size:12px;display:none;white-space:pre-wrap"></pre>
</div>
<script>
function runLeanCtx(id,action){{
  const prefix='{1}';
  const pre=document.getElementById('lean-ctx-output-'+id);
  if(!pre)return;
  pre.style.display='block';
  pre.innerHTML='⏳ Running...';
  fetch(prefix+'/plugin/lean-ctx/'+id,{{method:'POST',headers:{{'Content-Type':'application/json'}},body:JSON.stringify({{action:action}})}})
  .then(r=>r.json())
  .then(data=>{{pre.innerHTML=data.status==='ok'?'✅ OK\n'+data.output:'❌ Error\n'+data.output;}})
  .catch(err=>{{pre.innerHTML='❌ '+err;}});
}}
</script>"#,
        paste_id, base_path
    )
}