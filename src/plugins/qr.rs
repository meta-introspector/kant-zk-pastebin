//! `[[qr-forge]]` — multi-symbol QR transfer you can steer, and
//! `[[qr-telemetry]]` — what came of it.
//!
//! The tile holds no algorithm: it posts to `/api/qr/split` and `/api/qr/join`
//! and draws the matrices the service returns, so a frame drawn here is the
//! same frame `qrctl` prints in a terminal. What it does hold is the camera-
//! facing part — canvas drawing at a scale a phone can read — and the controls
//! that write the shared config, which is how a CLI or another browser steers
//! this page.

use crate::plugin::{Plugin, PluginInput, PluginResult};
use std::collections::HashMap;

pub const FORGE_MARKER: &str = "[[qr-forge]]";
pub const TELEMETRY_MARKER: &str = "[[qr-telemetry]]";

pub fn is_forge(body: &str) -> bool {
    body.contains(FORGE_MARKER)
}

pub fn is_telemetry(body: &str) -> bool {
    body.contains(TELEMETRY_MARKER)
}

pub fn is_qr(body: &str) -> bool {
    is_forge(body) || is_telemetry(body)
}

pub struct QrPlugin;

impl QrPlugin {
    pub fn new() -> Self {
        Self
    }
}

impl Default for QrPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for QrPlugin {
    fn name(&self) -> &str {
        "qr"
    }

    fn version(&self) -> &str {
        "1.0.0"
    }

    fn description(&self) -> &str {
        "Multi-symbol QR transfer: chunk a payload into frames with a checksum, draw the codes, verify a reassembly, and chart the log."
    }

    /// The tile is drawn by `get_paste` so it can sit with the report's prose
    /// rather than in the plugin grid; this only reports that the paste asked.
    fn execute(&self, input: &PluginInput) -> PluginResult {
        let body = String::from_utf8_lossy(&input.content);
        let mut out = HashMap::new();
        if !is_qr(&body) {
            return Ok(out);
        }
        let base = input
            .extra
            .get("base_path")
            .map(|s| s.as_str())
            .unwrap_or("");
        let mut html = String::new();
        if is_forge(&body) {
            html.push_str(&render_forge_html(base));
        }
        if is_telemetry(&body) {
            html.push_str(&render_telemetry_html(base));
        }
        out.insert("is_qr".into(), "true".into());
        out.insert("tile_html".into(), html);
        Ok(out)
    }
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

const STYLE: &str = "background:#0f1419;border:1px solid #4cc9f0;border-radius:8px;padding:14px;margin:15px 0;font-family:monospace;color:#cfe";
const BUTTON: &str = "background:#1f6feb;color:#fff;border:none;padding:4px 10px;border-radius:4px;cursor:pointer;font-family:monospace";
const BUTTON_QUIET: &str = "background:#2b3138;color:#ddd;border:none;padding:4px 10px;border-radius:4px;cursor:pointer;font-family:monospace";
const INPUT: &str = "background:#0a0f12;color:#4cc9f0;border:1px solid #2b3138;padding:3px 6px;font-family:monospace";
const OUT: &str = "color:#8aa;font-size:11px;margin-top:6px;white-space:pre-wrap";
const MUTED: &str = "color:#8aa;font-size:11px";

/// The interactive tile: payload in, codes out, a scan you can test right here.
pub fn render_forge_html(base_path: &str) -> String {
    let bp = escape(base_path.trim_end_matches('/'));
    let js = SCRIPT.replace("__BP__", &bp);
    format!(
        r##"<div class="qr-forge" style="{STYLE}">
<h3 style="color:#4cc9f0;margin:0 0 4px 0">▦ qr forge · one payload, many codes</h3>
<div style="{MUTED};margin-bottom:10px">Each code carries its own header — set id, position, count, checksum and label — so parts can be scanned in any order and a lost part is named, not guessed. The split happens on the server; this page draws it and can verify a reassembly.</div>

<div style="display:flex;gap:8px;flex-wrap:wrap;align-items:center;margin-bottom:8px">
  <input id="qr-label" placeholder="caption beside the codes" spellcheck="false" style="{INPUT};width:180px" oninput="qrLabelChanged()">
  <label style="{MUTED}">chunk <span id="qr-chunk-n">300</span> chars
    <input id="qr-chunk" type="range" min="48" max="1200" step="4" value="300" style="vertical-align:middle;width:160px" oninput="qrChunkChanged()">
  </label>
  <label style="{MUTED}">correction
    <select id="qr-ec" style="{INPUT}">
      <option value="L">L · 7%</option>
      <option value="M" selected>M · 15%</option>
      <option value="Q">Q · 25%</option>
      <option value="H">H · 30%</option>
    </select>
  </label>
  <button style="{BUTTON}" onclick="qrSplit()">Split &amp; draw</button>
  <button style="{BUTTON_QUIET}" onclick="qrSaveConfig()">Save config</button>
  <button style="{BUTTON_QUIET}" onclick="qrLoadConfig()">Reload config</button>
</div>

<textarea id="qr-text" placeholder="paste a URL, a Wi-Fi password, a short config — up to 16 KiB" spellcheck="false" style="width:100%;height:70px;background:#0a0f12;color:#cfe;border:1px solid #2b3138;padding:6px;font-family:monospace;box-sizing:border-box"></textarea>
<div id="qr-status" style="{OUT}">idle · nothing split yet</div>

<div id="qr-grid" style="display:flex;flex-wrap:wrap;gap:10px;margin-top:10px"></div>

<div style="border-top:1px solid #2b3138;margin-top:12px;padding-top:10px">
  <div style="color:#9df;font-size:12px">the other end · paste frames back and prove the set</div>
  <div style="{MUTED};margin:4px 0">One frame per line, any order, duplicates welcome. A missing part is listed by number; a tampered payload fails the checksum rather than arriving wrong.</div>
  <textarea id="qr-frames" placeholder="QR1|a1b2c3|1/3|0f3d9a11|label|YmFzZTY0…" spellcheck="false" style="width:100%;height:60px;background:#0a0f12;color:#cfe;border:1px solid #2b3138;padding:6px;font-family:monospace;box-sizing:border-box"></textarea>
  <button style="{BUTTON}" onclick="qrJoin()">Verify &amp; join</button>
  <button style="{BUTTON_QUIET}" onclick="qrCopyFrames()">Copy frames</button>
  <button style="{BUTTON_QUIET}" onclick="qrSavePaste()">Save as paste</button>
  <div id="qr-join-out" style="{OUT}">not verified</div>
</div>
</div>
<script>{js}</script>"##
    )
}

/// The visualization tile: counts, hours, and the fit.
pub fn render_telemetry_html(base_path: &str) -> String {
    let bp = escape(base_path.trim_end_matches('/'));
    let js = TELEMETRY_SCRIPT.replace("__BP__", &bp);
    format!(
        r##"<div class="qr-telemetry" style="{STYLE}">
<h3 style="color:#4cc9f0;margin:0 0 4px 0">▤ qr telemetry · what the codes cost</h3>
<div style="{MUTED};margin-bottom:10px">Every split, verify and save the forge performs lands here. The fit is least squares on (payload bytes, number of codes): its <code>codes per KiB</code> is the cost of this carrier, and <code>payload/code</code> is how many payload bytes one code actually carried. The body is base64, so that lands near three quarters of the configured chunk minus the header — a drift from that means the framing changed.</div>
<div>
  <button style="{BUTTON}" onclick="qrTelRefresh()">Refresh</button>
  <button style="{BUTTON_QUIET}" onclick="qrTelPublish()">Publish report as paste</button>
</div>
<div id="qr-tel-counts" style="display:flex;gap:14px;flex-wrap:wrap;margin-top:10px;font-size:12px">loading…</div>
<div id="qr-tel-chart" style="margin-top:10px"></div>
<div id="qr-tel-model" style="margin-top:8px;font-size:12px;color:#9df"></div>
<div id="qr-tel-recent" style="{OUT}"></div>
<div id="qr-tel-out" style="{OUT}"></div>
</div>
<script>{js}</script>"##
    )
}

const SCRIPT: &str = r##"(function () {
  var bp = "__BP__";
  var last = null;

  function out(id) { return document.getElementById(id); }
  function say(id, text, color) {
    var el = out(id);
    if (!el) { return; }
    el.textContent = text;
    el.style.color = color || '#8aa';
  }
  function reason(r) {
    return r.text().then(function (t) {
      try { var j = JSON.parse(t); return { error: j.error || t }; } catch (e) { return { error: t || ('HTTP ' + r.status) }; }
    });
  }
  window.qrChunkChanged = function () {
    var v = out('qr-chunk') ? out('qr-chunk').value : '300';
    var n = out('qr-chunk-n');
    if (n) { n.textContent = v; }
  };
  window.qrLabelChanged = function () {};

  function config() {
    return {
      chunk_size: parseInt(out('qr-chunk').value, 10) || 300,
      ec: out('qr-ec').value,
      label: out('qr-label').value
    };
  }

  window.qrLoadConfig = function () {
    fetch(bp + '/api/qr/config')
      .then(function (r) { return r.ok ? r.json() : reason(r); })
      .then(function (d) {
        if (d.error) { throw new Error(d.error); }
        out('qr-chunk').value = d.config.chunk_size;
        out('qr-chunk-n').textContent = d.config.chunk_size;
        out('qr-ec').value = d.config.ec;
        out('qr-label').value = d.config.label || '';
        say('qr-status', 'config loaded: ' + d.config.chunk_size + ' chars · ' + d.config.ec
          + (d.config.label ? ' · "' + d.config.label + '"' : ''));
      })
      .catch(function (e) { say('qr-status', '❌ ' + e.message, '#f55'); });
  };

  window.qrSaveConfig = function () {
    say('qr-status', 'saving config…');
    fetch(bp + '/api/qr/config', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify(config())
    })
      .then(function (r) { return r.ok ? r.json() : reason(r); })
      .then(function (d) {
        if (d.error) { throw new Error(d.error); }
        say('qr-status', '✓ config saved: ' + d.config.chunk_size + ' chars · ' + d.config.ec
          + ' — the CLI and other browsers start from it', '#0f0');
      })
      .catch(function (e) { say('qr-status', '❌ ' + e.message, '#f55'); });
  };

  // One canvas per frame. Scale is chosen for a screen: a phone needs roughly
  // 4 device pixels per module, so a 41-module code is drawn at 4x and a dense
  // 97-module code at 2x, never smaller.
  function draw(canvas, width, b64) {
    var raw = atob(b64);
    var quiet = 4;
    var scale = width <= 45 ? 5 : (width <= 77 ? 4 : 3);
    var side = (width + quiet * 2) * scale;
    canvas.width = side;
    canvas.height = side;
    var ctx = canvas.getContext('2d');
    ctx.fillStyle = '#ffffff';
    ctx.fillRect(0, 0, side, side);
    ctx.fillStyle = '#000000';
    for (var i = 0; i < width * width; i++) {
      var bit = (raw.charCodeAt(i >> 3) >> (7 - (i & 7))) & 1;
      if (!bit) { continue; }
      var row = Math.floor(i / width), col = i % width;
      ctx.fillRect((col + quiet) * scale, (row + quiet) * scale, scale, scale);
    }
  }

  function frameCard(chunk, total) {
    var card = document.createElement('div');
    card.style.cssText = 'border:1px solid #2b3138;border-radius:6px;padding:6px;background:#0a0f12';
    var canvas = document.createElement('canvas');
    draw(canvas, chunk.width, chunk.bits_b64);
    canvas.style.cssText = 'display:block;max-width:100%;image-rendering:pixelated';
    card.appendChild(canvas);
    var cap = document.createElement('div');
    cap.style.cssText = 'color:#9df;font-size:11px;margin-top:4px';
    cap.textContent = chunk.index + '/' + total + ' · ' + chunk.chars + ' chars · ' + chunk.width + '×' + chunk.width;
    card.appendChild(cap);
    var copy = document.createElement('button');
    copy.textContent = 'copy frame';
    copy.style.cssText = 'background:#2b3138;color:#ddd;border:none;padding:2px 6px;border-radius:3px;cursor:pointer;font-size:10px;margin-top:4px';
    copy.onclick = function () {
      if (navigator.clipboard) { navigator.clipboard.writeText(chunk.frame); copy.textContent = 'copied'; }
    };
    card.appendChild(copy);
    return card;
  }

  window.qrSplit = function () {
    var text = out('qr-text').value;
    if (!text) { say('qr-status', 'put something in the payload box first', '#ffcc00'); return; }
    say('qr-status', 'splitting…');
    var body = config();
    body.text = text;
    body.record = true;
    fetch(bp + '/api/qr/split', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify(body)
    })
      .then(function (r) { return r.ok ? r.json() : reason(r); })
      .then(function (d) {
        if (d.error) { throw new Error(d.error); }
        last = d;
        var grid = out('qr-grid');
        while (grid.firstChild) { grid.removeChild(grid.firstChild); }
        d.chunks.forEach(function (c) { grid.appendChild(frameCard(c, d.total)); });
        say('qr-status', d.total + ' code' + (d.total === 1 ? '' : 's') + ' · ' + d.bytes + ' bytes · id '
          + d.id + ' · crc ' + d.crc32 + ' · ' + d.chunk_size + ' char chunks · ' + d.ec, '#0f0');
      })
      .catch(function (e) { say('qr-status', '❌ ' + e.message, '#f55'); });
  };

  window.qrCopyFrames = function () {
    if (!last) { say('qr-join-out', 'split something first', '#ffcc00'); return; }
    var all = last.chunks.map(function (c) { return c.frame; }).join('\n');
    if (navigator.clipboard) {
      navigator.clipboard.writeText(all).then(function () {
        say('qr-join-out', '✓ ' + last.chunks.length + ' frames on the clipboard', '#0f0');
      });
    } else {
      out('qr-frames').value = all;
      say('qr-join-out', 'clipboard unavailable — frames put in the box below', '#ffcc00');
    }
  };

  window.qrJoin = function () {
    var text = out('qr-frames').value;
    if (!text.trim()) { say('qr-join-out', 'paste the frames first', '#ffcc00'); return; }
    say('qr-join-out', 'checking…');
    fetch(bp + '/api/qr/join', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ text: text })
    })
      .then(function (r) { return r.ok ? r.json() : reason(r); })
      .then(function (d) {
        if (d.error) { throw new Error(d.error); }
        if (!d.ok) {
          say('qr-join-out', '❌ ' + d.error + ' (' + d.received + '/' + d.total + ' frames)', '#f55');
          return;
        }
        say('qr-join-out', '✓ ' + d.total + ' frames → ' + d.bytes + ' bytes · crc ' + d.crc32
          + ' verified · payload below', '#0f0');
        out('qr-text').value = d.text;
      })
      .catch(function (e) { say('qr-join-out', '❌ ' + e.message, '#f55'); });
  };

  // The result becomes a paste, which is the other carrier this page offers:
  // codes for a room, a paste for a reader who was not in it.
  window.qrSavePaste = function () {
    if (!last) { say('qr-join-out', 'split something first', '#ffcc00'); return; }
    var lines = ['QR transfer · ' + last.total + ' code(s) · ' + last.bytes + ' bytes · crc ' + last.crc32,
      'chunk_size ' + last.chunk_size + ' · ec ' + last.ec + (last.label ? ' · label ' + last.label : ''),
      'id ' + last.id + ' · reassemble in any order; a lost part is named by number',
      ''];
    last.chunks.forEach(function (c) { lines.push(c.frame); });
    say('qr-join-out', 'creating the paste…');
    fetch(bp + '/paste', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({
        title: 'QR frames · ' + last.bytes + ' bytes in ' + last.total + ' code(s) · crc ' + last.crc32,
        description: 'Frames from the qr-forge tile. Paste them into its verify box in any order.',
        content: lines.join('\n'),
        keywords: ['qr', 'transfer', 'frames', last.id]
      })
    })
      .then(function (r) { return r.ok ? r.json() : reason(r); })
      .then(function (d) {
        if (d.error) { throw new Error(d.error); }
        var link = bp + (d.url || ('/paste/' + d.id));
        out('qr-join-out').innerHTML = '✓ saved as a paste · <a style="color:#4cc9f0" href="'
          + link.replace(/"/g, '&quot;') + '">' + d.id + '</a>';
        fetch(bp + '/api/qr/telemetry', {
          method: 'POST',
          headers: { 'content-type': 'application/json' },
          body: JSON.stringify({ events: [{ kind: 'save', bytes: last.bytes, chunks: last.total, chunk_size: last.chunk_size, ec: last.ec }] })
        });
      })
      .catch(function (e) { say('qr-join-out', '❌ ' + e.message, '#f55'); });
  };

  if (document.readyState !== 'loading') { window.qrLoadConfig(); }
  else { document.addEventListener('DOMContentLoaded', window.qrLoadConfig); }
})();"##;

const TELEMETRY_SCRIPT: &str = r##"(function () {
  var bp = "__BP__";
  var summary = null;

  function out(id) { return document.getElementById(id); }
  function esc(s) { return String(s).replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;'); }
  function reason(r) {
    return r.text().then(function (t) {
      try { var j = JSON.parse(t); return { error: j.error || t }; } catch (e) { return { error: t || ('HTTP ' + r.status) }; }
    });
  }

  function stat(value, label) {
    return '<div><div style="color:#4cc9f0;font-size:16px">' + esc(value) + '</div>'
      + '<div style="color:#8aa;font-size:10px">' + esc(label) + '</div></div>';
  }

  // Bars rather than a line: events arrive in bursts and a bar per hour says
  // "when" without implying the gaps were measured.
  function chart(hours) {
    if (!hours.length) {
      return '<div style="color:#8aa;font-size:11px">no events yet — split something in the forge</div>';
    }
    var max = 1;
    hours.forEach(function (h) { if (h.events > max) { max = h.events; } });
    var w = Math.max(24, Math.floor(640 / hours.length));
    var h = 80;
    var parts = ['<svg width="100%" height="' + (h + 22) + '" viewBox="0 0 ' + (w * hours.length) + ' ' + (h + 22) + '" preserveAspectRatio="none">'];
    hours.forEach(function (hour, i) {
      var bh = Math.max(1, Math.round(hour.events / max * h));
      var x = i * w;
      parts.push('<rect x="' + (x + 1) + '" y="' + (h - bh) + '" width="' + (w - 2) + '" height="' + bh
        + '" fill="#4cc9f0"><title>' + esc(hour.hour) + ' · ' + hour.events + ' events · ' + hour.bytes + ' B</title></rect>');
      if (hours.length <= 12) {
        parts.push('<text x="' + (x + w / 2) + '" y="' + (h + 14) + '" fill="#8aa" font-size="9" text-anchor="middle">'
          + esc(hour.hour.slice(11)) + 'h</text>');
      }
    });
    parts.push('</svg>');
    return parts.join('');
  }

  // The fit for this tile's own engine. The log is shared with the chain
  // worker, so `model.fits` can hold both; this tile draws the forge's series
  // and falls back to the pooled fit when only one engine has recorded.
  function forgeFit(m) {
    if (!m) { return null; }
    if (m.fits && m.fits.forge) { return m.fits.forge; }
    return m.fit || null;
  }

  function render(d) {
    summary = d;
    var s = d.summary, m = s.model;
    out('qr-tel-counts').innerHTML = [
      stat(s.total, 'events'),
      stat(s.split_events, 'splits'),
      stat(s.verified + ' / ' + s.failed, 'verified / failed'),
      stat(s.bytes + ' B', 'payload bytes'),
      stat(s.chunks, 'codes drawn'),
      stat(s.common || '—', 'most common config')
    ].join('');
    out('qr-tel-chart').innerHTML = chart(s.hourly);
    var f = forgeFit(m);
    out('qr-tel-model').innerHTML = !f
      ? 'model: ' + m.samples + ' split(s) with a size — a fit needs at least three'
      : 'model · n=' + f.n + ' · <b>' + f.codes_per_kib.toFixed(3) + ' codes per KiB</b> (r² '
        + f.r2.toFixed(3) + ') · payload/code ' + f.payload_per_code.toFixed(0)
        + ' B · framing ' + f.framing_per_symbol.toFixed(0) + ' chars/frame · predicts '
        + f.at_1k.toFixed(1) + ' codes at 1 KiB, ' + f.at_8k.toFixed(1) + ' at 8 KiB'
        + ' · config ' + d.config.chunk_size + ' chars / ' + d.config.ec
        + (m.fits && m.fits.chain ? ' · chain engine also recorded' : '');
    var rows = s.recent.map(function (e) {
      var when = new Date(e.ts).toISOString().replace('T', ' ').slice(0, 19);
      return when + '  ' + (e.kind + '          ').slice(0, 8) + (e.ok ? ' ok  ' : ' FAIL')
        + ' ' + String(e.bytes).padStart(6) + ' B  ' + String(e.chunks).padStart(3) + ' codes  '
        + e.chunk_size + '/' + e.ec;
    });
    out('qr-tel-recent').textContent = rows.length ? rows.join('\n') : 'no events';
  }

  window.qrTelRefresh = function () {
    out('qr-tel-out').textContent = 'loading…';
    fetch(bp + '/api/qr/telemetry')
      .then(function (r) { return r.ok ? r.json() : reason(r); })
      .then(function (d) {
        if (d.error) { throw new Error(d.error); }
        render(d);
        out('qr-tel-out').textContent = 'log ' + d.log_bytes + ' bytes · refreshed ' + new Date().toISOString().slice(11, 19) + 'Z';
        out('qr-tel-out').style.color = '#8aa';
      })
      .catch(function (e) {
        out('qr-tel-out').textContent = '❌ ' + e.message;
        out('qr-tel-out').style.color = '#f55';
      });
  };

  window.qrTelPublish = function () {
    if (!summary) { out('qr-tel-out').textContent = 'nothing loaded yet'; return; }
    var s = summary.summary, m = s.model, f = forgeFit(m);
    var lines = [
      'QR telemetry report · ' + new Date().toISOString(),
      '',
      'events ' + s.total + ' · splits ' + s.split_events + ' · verified ' + s.verified + ' · failed ' + s.failed,
      'payload bytes ' + s.bytes + ' · codes drawn ' + s.chunks + ' · mean ' + s.mean_chunks.toFixed(2)
      + ' codes per split · most common ' + (s.common || 'n/a'),
      '',
      'by kind: ' + Object.keys(s.by_kind).map(function (k) { return k + '=' + s.by_kind[k]; }).join(' '),
      '',
      f ? [
        'model (least squares on payload bytes / chunk size -> codes)',
        '  n=' + f.n + ' slope=' + f.slope.toFixed(3) + ' r2=' + f.r2.toFixed(3)
          + ' at ' + f.chunk_size.toFixed(0) + ' chars/frame',
        '  ' + f.codes_per_kib.toFixed(3) + ' codes per KiB · payload per code '
          + f.payload_per_code.toFixed(0) + ' B · framing ' + f.framing_per_symbol.toFixed(0) + ' chars/frame',
        '  predicts ' + f.at_1k.toFixed(1) + ' codes at 1 KiB, ' + f.at_8k.toFixed(1) + ' at 8 KiB',
        '  reading: a 1 KiB URL costs about ' + Math.round(f.at_1k) + ' phone-scannable codes at this chunk size;',
        '  framing far from the QR1 header + base64 arithmetic means the frames gained or lost weight.'
      ].join('\n') : '  model: ' + m.samples + ' split(s) — a fit needs three'
    ];
    if (m.notes && m.notes.length) {
      lines.push('', 'notes: ' + m.notes.join('; '));
    }
    lines.push('', 'hours (UTC): ' + s.hourly.map(function (h) { return h.hour.slice(11) + '=' + h.events; }).join(' '),
      '', 'The numbers above are a snapshot; the tile below reads the same log live.', '', '[[qr-telemetry]]');
    var published = { bytes: s.bytes, chunks: s.chunks, chunk_size: summary.config.chunk_size, ec: summary.config.ec };
    out('qr-tel-out').textContent = 'creating the paste…';
    fetch(bp + '/paste', {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({
        title: 'QR telemetry · ' + s.split_events + ' splits, ' + s.chunks + ' codes, '
          + (f ? f.codes_per_kib.toFixed(3) + ' codes/KiB' : 'model pending'),
        description: 'Generated by the qr-telemetry tile from the live event log.',
        content: lines.join('\n'),
        keywords: ['qr', 'telemetry', 'model']
      })
    })
      .then(function (r) { return r.ok ? r.json() : reason(r); })
      .then(function (d) {
        if (d.error) { throw new Error(d.error); }
        var link = bp + (d.url || ('/paste/' + d.id));
        out('qr-tel-out').innerHTML = '✓ report pasted · <a style="color:#4cc9f0" href="'
          + link.replace(/"/g, '&quot;') + '">' + esc(d.id) + '</a>';
        fetch(bp + '/api/qr/telemetry', {
          method: 'POST',
          headers: { 'content-type': 'application/json' },
          body: JSON.stringify({ events: [{ kind: 'save', bytes: published.bytes,
            chunks: published.chunks, chunk_size: published.chunk_size, ec: published.ec }] })
        });
      })
      .catch(function (e) {
        out('qr-tel-out').textContent = '❌ ' + e.message;
        out('qr-tel-out').style.color = '#f55';
      });
  };

  window.qrTelRefresh();
})();"##;

#[cfg(test)]
mod tests {
    use super::*;

    fn input(body: &str) -> PluginInput {
        PluginInput {
            id: "p1".into(),
            content: body.as_bytes().to_vec(),
            mime: "text/plain".into(),
            url: "http://x/paste/p1".into(),
            extra: HashMap::new(),
        }
    }

    #[test]
    fn the_markers_are_what_summons_each_tile() {
        assert!(is_forge("x [[qr-forge]] y"));
        assert!(!is_forge("[[qr-telemetry]]"));
        assert!(is_qr("[[qr-telemetry]]"));
        assert!(!is_qr("nothing here"));
        let quiet = QrPlugin::new().execute(&input("plain")).unwrap();
        assert!(quiet.get("tile_html").is_none());
    }

    #[test]
    fn the_forge_carries_its_controls_and_its_api() {
        let mut i = input("[[qr-forge]]");
        i.extra.insert("base_path".into(), "/pastebin".into());
        let html = QrPlugin::new().execute(&i).unwrap().get("tile_html").cloned().unwrap();
        for needle in ["/api/qr/split", "/api/qr/join", "/api/qr/config", "/paste", "qr-text", "qr-frames", "canvas"] {
            assert!(html.contains(needle), "missing {needle}");
        }
        assert!(html.contains(r#"var bp = "/pastebin";"#));
    }

    #[test]
    fn the_telemetry_tile_charts_and_publishes() {
        let mut i = input("[[qr-telemetry]]");
        i.extra.insert("base_path".into(), "".into());
        let html = QrPlugin::new().execute(&i).unwrap().get("tile_html").cloned().unwrap();
        for needle in ["/api/qr/telemetry", "svg", "qrTelPublish", "codes per KiB"] {
            assert!(html.contains(needle), "missing {needle}");
        }
    }

    #[test]
    fn a_paste_asking_for_both_gets_both_in_order() {
        let mut i = input("[[qr-forge]] then [[qr-telemetry]]");
        i.extra.insert("base_path".into(), "".into());
        let html = QrPlugin::new().execute(&i).unwrap().get("tile_html").cloned().unwrap();
        let forge = html.find("qr-forge").unwrap();
        let telemetry = html.find("qr-telemetry").unwrap();
        assert!(forge < telemetry);
    }

    #[test]
    fn a_hostile_base_path_cannot_close_the_script() {
        let html = render_forge_html("/x\"</script><script>alert(1)");
        assert!(!html.contains("</script><script>alert(1)"));
        assert!(html.contains("&quot;"));
    }
}
