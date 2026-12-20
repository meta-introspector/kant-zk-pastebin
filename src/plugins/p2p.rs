// P2P plugin — ZOS-compatible plugin for pastebin peer-to-peer functionality.
// Loaded via the plugin registry and callable from the browser / FFI.

use crate::plugin::{Plugin, PluginInput, PluginResult};
use std::collections::HashMap;

// ---------------------------------------------------------------------------
// FrameTag — P2P frame tag values (1=Want, 2=Have, 3=Deny)
// ---------------------------------------------------------------------------

/// Tag values for P2P frames
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum FrameTag {
    /// Want tag (value 1)
    Want = 1,
    /// Have tag (value 2)
    Have = 2,
    /// Deny tag (value 3)
    Deny = 3,
}

impl FrameTag {
    /// Convert from u8 tag value.
    pub fn from_u8(tag: u8) -> Self {
        match tag {
            1 => FrameTag::Want,
            2 => FrameTag::Have,
            3 => FrameTag::Deny,
            _ => FrameTag::Want,
        }
    }

    /// Display implementation.
    pub fn fmt_str(&self) -> &str {
        match self {
            FrameTag::Want => "1",
            FrameTag::Have => "2",
            FrameTag::Deny => "3",
        }
    }
}

// === No separate From<u8> impl — use FrameTag::from_u8() instead ===

// ---------------------------------------------------------------------------
// P2P Frame structure
// ---------------------------------------------------------------------------

/// A single P2P frame as exported by libp2p_frames / kant-libp2p.mjs
#[derive(Debug, Clone)]
pub struct P2pFrame {
    /// Frame tag (Want/Have/Deny)
    pub tag: FrameTag,
    /// 32-byte witness (CID / content identifier)
    pub witness: [u8; 32],
    /// Frame index (big-endian u32)
    pub index: u32,
    /// Total frame count for this chunk
    pub total: u32,
    /// Frame payload bytes (empty otherwise)
    pub payload: Vec<u8>,
}

// ---------------------------------------------------------------------------
// Plugin implementation
// ---------------------------------------------------------------------------

/// P2P plugin — exposes libp2p framing and chunk operations.
/// Loadable from zos and callable via the pastebin /plugin/ endpoint.
pub struct P2pPlugin;

impl P2pPlugin {
    /// Create a new P2pPlugin instance.
    pub fn new() -> Self {
        Self
    }
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#x27;")
}

/// A paste is this tile when it names it (`[[p2p]]` / libp2p) or carries at
/// least one parseable frame (`tag:witness64hex:index:total:payloadhex`).
pub fn is_p2p(content: &str) -> bool {
    content.contains("[[p2p]]")
        || content.contains("libp2p")
        || !parse_multiple_frames(content).is_empty()
}

pub fn render_p2p_tile_html(paste_id: &str, base_path: &str) -> String {
    let id = html_escape(paste_id);
    let base = html_escape(base_path);
    format!(
        r##"<div class="p2p-tile" style="background:#1a1a2e;border:1px solid #2ecc71;border-radius:8px;padding:15px;margin:15px 0;font-family:monospace">
<h3 style="color:#2ecc71;margin:0 0 10px 0">📡 P2P Frames</h3>
<div style="display:flex;gap:10px;flex-wrap:wrap">
<button class="p2p-btn" onclick="runP2p('{id}','frame')" style="background:#2ecc71;color:#000;border:none;padding:8px 16px;border-radius:4px;cursor:pointer">🎞 Frame</button>
<button class="p2p-btn" onclick="runP2p('{id}','frames')" style="background:#00aaff;color:#fff;border:none;padding:8px 16px;border-radius:4px;cursor:pointer">🎞 Frames</button>
<button class="p2p-btn" onclick="runP2p('{id}','ping')" style="background:#9933ff;color:#fff;border:none;padding:8px 16px;border-radius:4px;cursor:pointer">🏓 Ping</button>
</div>
<pre id="p2p-output-{id}" style="background:#0d0d1a;padding:10px;border-radius:4px;margin-top:10px;max-height:300px;overflow:auto;font-size:12px;display:none;white-space:pre-wrap"></pre>
</div>
<script>
function runP2p(id,action){{
  const pre=document.getElementById('p2p-output-'+id);
  if(!pre)return;
  pre.style.display='block';
  pre.textContent='⏳ Running...';
  fetch('{base}/plugin/p2p/'+id,{{method:'POST',headers:{{'Content-Type':'application/json'}},body:JSON.stringify({{action:action}})}})
  .then(r=>r.json())
  .then(data=>{{const txt=Object.entries(data).map(([k,v])=>k+': '+v).join('\n');pre.textContent=txt||'done';}})
  .catch(err=>{{pre.textContent='❌ '+err;}});
}}
</script>"##
    )
}

impl Plugin for P2pPlugin {
    fn name(&self) -> &str {
        "p2p"
    }

    fn version(&self) -> &str {
        "0.1.0"
    }

    fn description(&self) -> &str {
        "P2P plugin — libp2p framing, chunk operations, and transport actions.
         Callable from the pastebin UI or external FFI consumers."
    }

    fn execute(&self, input: &PluginInput) -> PluginResult {
        let content = String::from_utf8_lossy(&input.content);
        let action = input
            .extra
            .get("action")
            .map(|s| s.as_str())
            .unwrap_or("frame");

        let mut result = HashMap::new();

        match action {
            "detect" => {
                let hit = is_p2p(&content);
                result.insert("is_p2p".into(), hit.to_string());
                result.insert("action".into(), "detect".into());
                if hit {
                    let base = input
                        .extra
                        .get("base_path")
                        .map(|s| s.as_str())
                        .unwrap_or("");
                    result.insert(
                        "tile_html".into(),
                        render_p2p_tile_html(&input.id, base),
                    );
                }
            }
            "frame" => {
                let frame = match parse_p2p_frame(&content) {
                    Ok(f) => {
                        result.insert("tag".into(), f.tag.fmt_str().to_string());
                        result.insert(
                            "witness_hex".into(),
                            hex::encode(f.witness),
                        );
                        result.insert("index".into(), f.index.to_string());
                        result.insert("total".into(), f.total.to_string());
                        result.insert("payload_len".into(), f.payload.len().to_string());
                        "ok".into()
                    }
                    Err(e) => {
                        result.insert("error".into(), e);
                        "error".into()
                    }
                };
                result.insert("action".into(), "frame".into());
                result.insert("result".into(), frame);
            }

            "frames" => {
                let frames = parse_multiple_frames(&content);
                result.insert("action".into(), "frames".into());
                result.insert("count".into(), frames.len().to_string());
                for (i, f) in frames.iter().enumerate() {
                    result.insert(format!("tag{}", i), f.tag.fmt_str().to_string());
                    result.insert(format!("witness_hex{}", i), hex::encode(f.witness));
                    result.insert(format!("index{}", i), f.index.to_string());
                    result.insert(format!("total{}", i), f.total.to_string());
                    result.insert(format!("payload_len{}", i), f.payload.len().to_string());
                }
            }

            "encode" => {
                let tag_val = input
                    .extra
                    .get("tag")
                    .map(|s| s.as_str())
                    .unwrap_or("1")
                    .parse::<u8>()
                    .unwrap_or(1);
                let frame_tag = FrameTag::from_u8(tag_val);
                let witness_hex = input
                    .extra
                    .get("witness_hex")
                    .map(|s| s.as_str())
                    .unwrap_or("");
                let witness = if !witness_hex.is_empty() {
                    let mut w = [0u8; 32];
                    if let Ok(bytes) = hex::decode(witness_hex) {
                        let n = bytes.len().min(32);
                        w[..n].copy_from_slice(&bytes[..n]);
                    }
                    w
                } else {
                    [0u8; 32]
                };
                let index: u32 = input
                    .extra
                    .get("index")
                    .and_then(|s| s.parse::<u32>().ok())
                    .unwrap_or(0);
                let total: u32 = input
                    .extra
                    .get("total")
                    .and_then(|s| s.parse::<u32>().ok())
                    .unwrap_or(1);
                let payload: Vec<u8> = input
                    .extra
                    .get("payload")
                    .and_then(|s| hex::decode(s).ok())
                    .unwrap_or_default();

                let frame = P2pFrame {
                    tag: frame_tag,
                    witness,
                    index,
                    total,
                    payload,
                };
                let encoded = encode_p2p_frame(&frame);
                result.insert("action".into(), "encode".into());
                result.insert("encoded_hex".into(), hex::encode(&encoded));
                result.insert("tag".into(), frame_tag.fmt_str().to_string());
                result.insert("witness_hex".into(), hex::encode(frame.witness));
                result.insert("index".into(), frame.index.to_string());
                result.insert("total".into(), frame.total.to_string());
                result.insert("payload_len".into(), frame.payload.len().to_string());
            }

            "decode" => {
                let encoded_hex = input
                    .extra
                    .get("encoded_hex")
                    .map(|s| s.as_str())
                    .unwrap_or("");
                let bytes = match hex::decode(encoded_hex) {
                    Ok(b) => b,
                    Err(e) => {
                        result.insert("error".into(), e.to_string());
                        result.insert("action".into(), "decode".into());
                        return Ok(result);
                    }
                };
                let frame = match decode_p2p_frame(&bytes) {
                    Ok(f) => {
                        result.insert("action".into(), "decode".into());
                        result.insert("tag".into(), f.tag.fmt_str().to_string());
                        result.insert("witness_hex".into(), hex::encode(f.witness));
                        result.insert("index".into(), f.index.to_string());
                        result.insert("total".into(), f.total.to_string());
                        result.insert("payload_len".into(), f.payload.len().to_string());
                        "ok".into()
                    }
                    Err(e) => {
                        result.insert("error".into(), e);
                        result.insert("action".into(), "decode".into());
                        "error".into()
                    }
                };
                result.insert("result".into(), frame);
            }

            "ping" => {
                result.insert("action".into(), "ping".into());
                result.insert("status".into(), "pong".into());
                result.insert("node".into(), input.id.clone());
            }

            other => {
                result.insert("error".into(), format!("unknown action: {}", other));
                result.insert("status".into(), "error".into());
            }
        }

        Ok(result)
    }
}

// ---------------------------------------------------------------------------
// Frame parsing / encoding — byte-identical to the JS kant-libp2p.mjs format
// ---------------------------------------------------------------------------

fn parse_p2p_frame(content: &str) -> Result<P2pFrame, String> {
    let trimmed = content.trim();
    let parts: Vec<&str> = trimmed.splitn(5, ':').collect();

    if parts.len() < 5 {
        return Err(format!("not enough parts in frame: {} (need 5)", trimmed));
    }

    let tag_u8 = parts[0].parse::<u8>().map_err(|e| format!("invalid tag: {}", e))?;
    let tag = FrameTag::from_u8(tag_u8);
    let witness_hex = parts[1];
    if witness_hex.len() != 64 {
        return Err(format!("witness must be 64 hex chars, got {}: {}", witness_hex.len(), witness_hex));
    }
    let witness = match hex::decode(witness_hex) {
        Ok(b) => {
            if b.len() != 32 {
                return Err(format!("witness bytes must be 32, got {}", b.len()));
            }
            let mut w = [0u8; 32];
            w.copy_from_slice(&b);
            w
        }
        Err(e) => return Err(format!("invalid witness hex: {}", e)),
    };
    let index = parts[2].parse::<u32>().map_err(|e| format!("invalid index: {}", e))?;
    let total = parts[3].parse::<u32>().map_err(|e| format!("invalid total: {}", e))?;
    let payload_str = parts[4];
    let payload = if payload_str.is_empty() {
        Vec::new()
    } else {
        hex::decode(payload_str).map_err(|e| format!("invalid payload hex: {}", e))?
    };

    Ok(P2pFrame {
        tag,
        witness,
        index,
        total,
        payload,
    })
}

fn decode_p2p_frame(bytes: &[u8]) -> Result<P2pFrame, String> {
    if bytes.len() < 5 {
        return Err("frame too short: need at least 5 bytes".into());
    }

    let tag = FrameTag::from_u8(bytes[0]);
    if bytes.len() < 37 {
        return Err("frame too short for witness+index+total".into());
    }

    let mut witness = [0u8; 32];
    witness.copy_from_slice(&bytes[1..33]);
    let index = u32::from_be_bytes([bytes[33], bytes[34], bytes[35], bytes[36]]);
    let total = u32::from_be_bytes([bytes[37], bytes[38], bytes[39], bytes[40]]);

    let payload = if bytes.len() > 41 {
        bytes[41..].to_vec()
    } else {
        Vec::new()
    };

    Ok(P2pFrame {
        tag,
        witness,
        index,
        total,
        payload,
    })
}

fn encode_p2p_frame(frame: &P2pFrame) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(41 + frame.payload.len());
    bytes.push(frame.tag as u8);
    bytes.extend_from_slice(&frame.witness);
    bytes.extend_from_slice(&frame.index.to_be_bytes());
    bytes.extend_from_slice(&frame.total.to_be_bytes());
    bytes.extend_from_slice(&frame.payload);
    bytes
}

fn parse_multiple_frames(content: &str) -> Vec<P2pFrame> {
    let mut frames = Vec::new();
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Ok(frame) = parse_p2p_frame(line) {
            frames.push(frame);
        }
    }
    if frames.is_empty() {
        for part in content.split(',') {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            if let Ok(frame) = parse_p2p_frame(part) {
                frames.push(frame);
            }
        }
    }
    frames
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_p2p_plugin_name() {
        let plugin = P2pPlugin::new();
        assert_eq!(plugin.name(), "p2p");
        assert_eq!(plugin.version(), "0.1.0");
        assert!(plugin.description().contains("P2P"));
    }

    #[test]
    fn test_frame_parse_and_encode_roundtrip() {
        let original = P2pFrame {
            tag: FrameTag::Have,
            witness: [0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88,
                      0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff, 0x00,
                      0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88,
                      0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff, 0x01],
            index: 42,
            total: 100,
            payload: b"hello p2p world".to_vec(),
        };

        let encoded = encode_p2p_frame(&original);
        let decoded = decode_p2p_frame(&encoded).unwrap();

        assert_eq!(decoded.tag.fmt_str(), original.tag.fmt_str());
        assert_eq!(decoded.index, original.index);
        assert_eq!(decoded.total, original.total);
        assert_eq!(decoded.witness, original.witness);
        assert_eq!(decoded.payload, original.payload);
    }

    #[test]
    fn test_frame_parse_action_via_plugin() {
        use crate::plugin::{Plugin, PluginInput, PluginResult};

        let plugin = P2pPlugin::new();

        let input = PluginInput {
            id: "test-paste".into(),
            content: b"1:1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef:0:5:aabbccdd".to_vec(),
            mime: "text/plain".into(),
            url: "http://example.com".into(),
            extra: [("action".into(), "frame".into())].iter().cloned().collect(),
        };

        let result = plugin.execute(&input);
        assert!(result.is_ok());
        let result = result.unwrap();
        assert!(result.contains_key("tag"));
        assert_eq!(result.get("tag"), Some(&"1".into())); // "1" = Want tag fmt_str
        assert_eq!(result.get("action"), Some(&"frame".into()));
    }

    #[test]
    fn test_plugin_registry_integration() {
        use crate::plugin::{Plugin, PluginInput, PluginResult, PluginRegistry};

        let mut registry = PluginRegistry::new();
        registry.register(Box::new(P2pPlugin::new()));

        let listed = registry.list();
        assert!(listed.iter().any(|(name, _, _)| *name == "p2p"));

        let input = PluginInput {
            id: "test".into(),
            content: b"1:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa:0:5:aabbccdd".to_vec(),
            mime: "text/plain".into(),
            url: "".into(),
            extra: [("action".into(), "frame".into())].iter().cloned().collect(),
        };

        let executed = registry.execute("p2p", &input);
        assert!(executed.is_ok());
        let executed = executed.unwrap();
        assert!(executed.contains_key("tag"));
    }
}
