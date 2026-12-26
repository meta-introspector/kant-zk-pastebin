// Screenshot plugin - headless chromium PNG/PDF capture.
// Capture itself is disabled in the web tier (no shell-out, same rule as the
// git/forgejo tiles): the tile renders the request surface, `detect` answers
// with the card, and capture actions answer with the refusal the buttons show.
use crate::plugin::{Plugin, PluginInput, PluginResult};
use std::collections::HashMap;

pub struct ScreenshotPlugin;

impl ScreenshotPlugin {
    pub fn new() -> Self {
        Self
    }
}

pub fn is_screenshot(content: &str) -> bool {
    content.contains("[[screenshot]]") || content.contains("screenshot")
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#x27;")
}

pub fn render_screenshot_tile_html(paste_id: &str, base_path: &str) -> String {
    let id = html_escape(paste_id);
    let base = html_escape(base_path);
    format!(
        r##"<div class="screenshot-tile" style="background:#1a1a2e;border:1px solid #e91e63;border-radius:8px;padding:15px;margin:15px 0;font-family:monospace">
<h3 style="color:#e91e63;margin:0 0 10px 0">📸 Screenshot</h3>
<div style="display:flex;gap:10px;flex-wrap:wrap">
<button class="screenshot-btn" onclick="runScreenshot('{id}','png')" style="background:#e91e63;color:#fff;border:none;padding:8px 16px;border-radius:4px;cursor:pointer">🖼 PNG</button>
<button class="screenshot-btn" onclick="runScreenshot('{id}','pdf')" style="background:#00aaff;color:#fff;border:none;padding:8px 16px;border-radius:4px;cursor:pointer">📄 PDF</button>
</div>
<pre id="screenshot-output-{id}" style="background:#0d0d1a;padding:10px;border-radius:4px;margin-top:10px;max-height:300px;overflow:auto;font-size:12px;display:none;white-space:pre-wrap"></pre>
</div>
<script>
function runScreenshot(id,action){{
  const pre=document.getElementById('screenshot-output-'+id);
  if(!pre)return;
  pre.style.display='block';
  pre.textContent='⏳ Running...';
  fetch('{base}/plugin/screenshot/'+id,{{method:'POST',headers:{{'Content-Type':'application/json'}},body:JSON.stringify({{action:action}})}})
  .then(r=>r.json())
  .then(data=>{{pre.textContent=data.status==='ok'?'✅ OK\n'+(data.output||' done'):'❌ Error\n'+(data.output||data.error||'');}})
  .catch(err=>{{pre.textContent='❌ '+err;}});
}}
</script>"##
    )
}

impl Plugin for ScreenshotPlugin {
    fn name(&self) -> &str {
        "screenshot"
    }
    fn version(&self) -> &str {
        "0.1.0"
    }
    fn description(&self) -> &str {
        "Headless chromium PNG/PDF capture (disabled: no shell-out)"
    }

    fn execute(&self, input: &PluginInput) -> PluginResult {
        let content = String::from_utf8_lossy(&input.content);
        let action = input.extra.get("action").map(|s| s.as_str()).unwrap_or("detect");
        let base = input.extra.get("base_path").map(|s| s.as_str()).unwrap_or("");
        let mut result = HashMap::new();
        match action {
            "detect" => {
                let hit = is_screenshot(&content);
                result.insert("is_screenshot".into(), hit.to_string());
                if hit {
                    result.insert(
                        "tile_html".into(),
                        render_screenshot_tile_html(&input.id, base),
                    );
                }
            }
            "png" | "pdf" | "capture" => {
                result.insert("status".into(), "error".into());
                result.insert(
                    "output".into(),
                    "screenshot capture disabled: no shell-out allowed".to_string(),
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
        assert!(is_screenshot("[[screenshot]] url=https://example.com"));
        assert!(!is_screenshot("plain prose"));
        let hit = ScreenshotPlugin::new().execute(&input("[[screenshot]]", "detect")).unwrap();
        assert!(hit.get("tile_html").unwrap().contains("screenshot-tile"));
        let miss = ScreenshotPlugin::new().execute(&input("plain", "detect")).unwrap();
        assert!(!miss.contains_key("tile_html"));
    }
}
