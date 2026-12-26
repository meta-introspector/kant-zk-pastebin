//! Ops board — the report's own control surface.
//!
//! A paste that carries [`MARKER`] gets a card of buttons that check the things
//! a report talks about, from the page the reader is already on: the upload
//! round trip that lost binaries until 2026-11-28, the spool files that still
//! carry the damage, the archive endpoint over any CID, and the build the
//! service is actually running.
//!
//! Like the links and approval tiles, every button only calls the web API. The
//! page does not read the spool, the DAG or `/proc`; the handlers do, on the
//! service side, and the card shows the answer or the handler's reason.
//!
//! Gated on the marker because a card of probes on every paste would offer
//! writes (the upload probe creates a paste) that nobody asked for.

use std::collections::HashMap;

use crate::plugin::{Plugin, PluginInput, PluginResult};
use crate::priority::{self, html_escape};

/// The line that summons the board. It stays visible in the paste body: the
/// card is the control surface, the body is the record of why it is there.
pub const MARKER: &str = "[[ops-board]]";

/// Does this paste ask for the board?
pub fn is_ops(content: &str) -> bool {
    content.contains(MARKER)
}

pub struct OpsPlugin;

impl OpsPlugin {
    pub fn new() -> Self {
        Self
    }
}

impl Plugin for OpsPlugin {
    fn name(&self) -> &str {
        "ops"
    }
    fn version(&self) -> &str {
        "0.1.0"
    }
    fn description(&self) -> &str {
        "Ops board — upload integrity probe, spool damage scan, archive probe, build status"
    }

    fn execute(&self, input: &PluginInput) -> PluginResult {
        let body = String::from_utf8_lossy(priority::body_of(input.content.as_slice()));
        let mut result = HashMap::new();
        let wanted = is_ops(&body);
        result.insert("is_ops".into(), wanted.to_string());
        if wanted {
            let base_path = input
                .extra
                .get("base_path")
                .map(|s| s.as_str())
                .unwrap_or("");
            let cid = priority::extract(&body)
                .ipfs
                .first()
                .map(|ip| ip.cid.clone())
                .unwrap_or_default();
            result.insert(
                "tile_html".into(),
                render_ops_tile_html(&input.id, base_path, &cid),
            );
        }
        Ok(result)
    }
}

/// The card. `cid` pre-fills the archive probe with the first IPFS link the
/// paste names, so the report's own subject is one click away.
pub fn render_ops_tile_html(paste_id: &str, base_path: &str, cid: &str) -> String {
    let bp = html_escape(base_path.trim_end_matches('/'));
    let cid = html_escape(cid);
    let paste = html_escape(paste_id);

    // The script is built apart from the markup so its braces stay literal.
    let js = SCRIPT.replace("__BP__", &bp);

    format!(
        r##"<div class="ops-board" data-paste="{paste}" style="background:#0f1419;border:1px solid #4cc9f0;border-radius:8px;padding:14px;margin:15px 0;font-family:monospace;color:#cfe">
<h3 style="color:#4cc9f0;margin:0 0 4px 0">🛠 ops board · check and steer this pastebin</h3>
<div style="color:#8aa;font-size:11px;margin-bottom:10px">Every button asks the service that serves this page. Nothing here is a stored answer: a green line means the probe ran now and passed. The upload probe writes one paste (the test file it reads back).</div>

<div style="border-left:3px solid #4cc9f0;padding:6px 10px;margin:8px 0">
<div style="color:#9df;font-size:12px">1 · upload round trip · the 2026-11-28 regression</div>
<button style="background:#1f6feb;color:#fff;border:none;padding:4px 10px;border-radius:4px;cursor:pointer" onclick="opsProbe()">🧪 Upload 4 KiB of non-UTF-8 and read it back</button>
<div id="ops-probe-out" style="color:#8aa;font-size:11px;margin-top:4px;white-space:pre-wrap">not run</div>
</div>

<div style="border-left:3px solid #4cc9f0;padding:6px 10px;margin:8px 0">
<div style="color:#9df;font-size:12px">2 · spool damage scan · files written by the lossy path</div>
<button style="background:#1f6feb;color:#fff;border:none;padding:4px 10px;border-radius:4px;cursor:pointer" onclick="opsSpool()">🩺 Scan the spool for U+FFFD</button>
<div id="ops-spool-out" style="color:#8aa;font-size:11px;margin-top:4px;white-space:pre-wrap">not run</div>
</div>

<div style="border-left:3px solid #4cc9f0;padding:6px 10px;margin:8px 0">
<div style="color:#9df;font-size:12px">3 · archive probe · any CID, as a manifest or one .tar</div>
<input id="ops-cid" value="{cid}" placeholder="bafy… / Qm…" spellcheck="false" style="background:#0a0f12;color:#4cc9f0;border:1px solid #2b3138;padding:3px 6px;width:62%;font-family:monospace">
<button style="background:#2b3138;color:#ddd;border:none;padding:4px 10px;border-radius:4px;cursor:pointer" onclick="opsArchiveInfo()">ℹ Manifest</button>
<button style="background:#2b3138;color:#ddd;border:none;padding:4px 10px;border-radius:4px;cursor:pointer" onclick="opsArchive()">⬇ .tar</button>
<div id="ops-cid-out" style="color:#8aa;font-size:11px;margin-top:4px;white-space:pre-wrap">not run</div>
</div>

<div style="border-left:3px solid #4cc9f0;padding:6px 10px;margin:8px 0">
<div style="color:#9df;font-size:12px">4 · the build behind this page</div>
<button style="background:#2b3138;color:#ddd;border:none;padding:4px 10px;border-radius:4px;cursor:pointer" onclick="opsHealth()">🩺 Health and version</button>
<div id="ops-health-out" style="color:#8aa;font-size:11px;margin-top:4px;white-space:pre-wrap">not run</div>
</div>

<button style="background:#0f0;color:#000;border:none;padding:5px 12px;border-radius:4px;cursor:pointer;font-weight:bold" onclick="opsAll()">▶ Run 1, 2 and 4</button>
<span style="color:#4a5;font-size:11px;margin-left:8px">the archive probe needs a CID in the box above</span>
<div style="color:#5a6;font-size:11px;margin-top:8px">same service: <a href="{bp}/tiles" style="color:#4cc9f0">/tiles</a> · <a href="{bp}/priority" style="color:#4cc9f0">/priority</a> · <a href="{bp}/ipfs" style="color:#4cc9f0">/ipfs</a> · <a href="{bp}/api/diagnostics" style="color:#4cc9f0">/api/diagnostics</a> · <a href="{bp}/health" style="color:#4cc9f0">/health</a></div>
{js}
</div>"##,
        cid = cid,
        paste = paste,
        bp = bp,
        js = js,
    )
}

/// The card's client side. `__BP__` and `__PASTE__` are substituted as escaped
/// values, never re-parsed.
const SCRIPT: &str = r##"<script>
(function () {
  var bp = "__BP__";
  function out(id) { return document.getElementById(id); }
  function say(id, text, color) {
    var el = out(id);
    if (!el) { return; }
    el.textContent = text;
    el.style.color = color || '#8aa';
  }
  function esc(s) {
    return String(s === null || s === undefined ? '' : s)
      .replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;');
  }
  function hex(buf) {
    return Array.prototype.map.call(new Uint8Array(buf), function (b) {
      return ('0' + b.toString(16)).slice(-2);
    }).join('');
  }
  function reason(res) {
    return res.text().then(function (t) {
      var msg = (t || '').trim().slice(0, 300);
      try { var j = JSON.parse(t); if (j.error) { msg = j.error; } } catch (e) {}
      throw new Error(msg || ('HTTP ' + res.status));
    });
  }

  // 1. The regression test: bytes that are not UTF-8 go up through the same
  // multipart path a browser upload takes, and are compared to what came back.
  window.opsProbe = function () {
    say('ops-probe-out', 'building 4 KiB with a gzip header and non-UTF-8 bytes…');
    var payload = new Uint8Array(4096);
    payload[0] = 0x1f; payload[1] = 0x8b; payload[2] = 0x08; payload[3] = 0x00;
    for (var i = 4; i < payload.length; i++) { payload[i] = (i * 37 + 0x80) & 0xff; }
    var form = new FormData();
    form.append('file', new Blob([payload], { type: 'application/gzip' }), 'ops-probe.tar.gz');
    var uploaded = null;
    fetch(bp + '/upload', { method: 'POST', body: form })
      .then(function (r) { return r.ok ? r.json() : reason(r); })
      .then(function (d) {
        if (d.error) { throw new Error(d.error); }
        uploaded = d;
        var name = d.filename || (d.id + '.gz');
        return fetch(bp + '/file/' + encodeURIComponent(name));
      })
      .then(function (r) { return r.ok ? r.arrayBuffer() : reason(r); })
      .then(function (buf) {
        var got = new Uint8Array(buf);
        var sameLength = got.length === payload.length;
        var sameBytes = sameLength;
        for (var i = 0; sameBytes && i < got.length; i++) {
          if (got[i] !== payload[i]) { sameBytes = false; }
        }
        var head = 'uploaded ' + payload.length + ' B · stored ' + got.length + ' B'
          + ' · bytes ' + (sameBytes ? 'identical' : 'DIFFERENT')
          + ' · first bytes ' + hex(got.slice(0, 4));
        var link = bp + '/paste/' + encodeURIComponent(uploaded.id);
        if (!sameBytes) {
          say('ops-probe-out', '❌ FAIL · ' + head + ' — the multipart path is rewriting bytes again', '#f55');
          return;
        }
        // The server's own hash is the second opinion: it hashed what it wrote.
        if (!window.crypto || !window.crypto.subtle) {
          say('ops-probe-out', '✅ PASS · ' + head + ' · sha256 not checked (no crypto.subtle on this origin)');
          out('ops-probe-out').innerHTML = '✅ PASS · ' + esc(head) + ' · <a style="color:#4cc9f0" href="' + esc(link) + '">test paste</a>';
          return;
        }
        return window.crypto.subtle.digest('SHA-256', buf).then(function (digest) {
          var mine = hex(digest);
          var theirs = uploaded.witness || '';
          var ok = !theirs || mine === theirs;
          var text = '✅ PASS · ' + head + ' · sha256 ' + mine.slice(0, 16) + '…'
            + (theirs ? (ok ? ' = stored witness' : ' ≠ stored witness ' + theirs.slice(0, 16) + '…') : ' (no witness returned)');
          say('ops-probe-out', ok ? text : '❌ FAIL · ' + text, ok ? '#0f0' : '#f55');
          if (ok) {
            out('ops-probe-out').innerHTML = esc(text) + ' · <a style="color:#4cc9f0" href="' + esc(link) + '">test paste</a>';
          }
        });
      })
      .catch(function (e) { say('ops-probe-out', '❌ ' + e.message, '#f55'); });
  };

  // 2. What the lossy path already wrote. One request; the scan runs in the
  // service, over a bounded prefix of each file.
  window.opsSpool = function () {
    say('ops-spool-out', 'scanning the spool…');
    fetch(bp + '/api/spool-integrity')
      .then(function (r) { return r.ok ? r.json() : reason(r); })
      .then(function (d) {
        if (d.error) { throw new Error(d.error); }
        var lines = ['scanned ' + d.scanned + ' binary files · ' + d.skipped + ' text/meta/small skipped'
          + ' · ' + d.damaged.length + ' damaged · ' + d.elapsed_ms + ' ms'
          + (d.truncated ? ' (budget ' + d.budget_ms + ' ms reached — partial)' : '')];
        d.damaged.slice(0, 8).forEach(function (f) {
          lines.push('  ' + f.bytes + ' B · ' + f.replacement_chars + ' ×U+FFFD · ' + f.name);
        });
        if (d.damaged.length > 8) { lines.push('  … ' + (d.damaged.length - 8) + ' more'); }
        if (!d.damaged.length) { lines.push('  none: no file in this spool carries the signature'); }
        say('ops-spool-out', lines.join('\n'), d.damaged.length ? '#ffcc00' : '#0f0');
      })
      .catch(function (e) { say('ops-spool-out', '❌ ' + e.message, '#f55'); });
  };

  function cidFromBox() {
    var box = out('ops-cid');
    return box ? box.value.trim() : '';
  }

  // 3. Any CID through the archive endpoint: the manifest is a JSON answer, the
  // tar is a blob the page saves. A failure is the handler's sentence.
  window.opsArchiveInfo = function () {
    var cid = cidFromBox();
    if (!cid) { say('ops-cid-out', 'put a CID in the box first', '#ffcc00'); return; }
    say('ops-cid-out', 'reading the root block of ' + cid + '…');
    fetch(bp + '/api/ipfs/archive/' + encodeURIComponent(cid) + '?manifest=1')
      .then(function (r) { return r.ok ? r.json() : reason(r); })
      .then(function (d) {
        if (d.error) { throw new Error(d.error); }
        var lines = [d.kind + ' · ' + d.bytes + ' B · ' + d.entries.length + ' entries · ' + d.cid];
        d.entries.slice(0, 20).forEach(function (e) { lines.push('  ' + e.name + '  ' + e.bytes + ' B'); });
        if (d.entries.length > 20) { lines.push('  … ' + (d.entries.length - 20) + ' more'); }
        say('ops-cid-out', lines.join('\n'));
      })
      .catch(function (e) { say('ops-cid-out', '❌ ' + e.message, '#f55'); });
  };
  window.opsArchive = function () {
    var cid = cidFromBox();
    if (!cid) { say('ops-cid-out', 'put a CID in the box first', '#ffcc00'); return; }
    say('ops-cid-out', 'assembling ' + cid + ' — fetching every block…');
    fetch(bp + '/api/ipfs/archive/' + encodeURIComponent(cid))
      .then(function (r) { return r.ok ? r : reason(r); })
      .then(function (r) {
        var files = r.headers.get('X-Archive-Files');
        var bytes = r.headers.get('X-Archive-Bytes');
        return r.blob().then(function (blob) {
          var url = URL.createObjectURL(blob);
          var a = document.createElement('a');
          a.href = url;
          a.download = cid + '.tar';
          document.body.appendChild(a);
          a.click();
          document.body.removeChild(a);
          setTimeout(function () { URL.revokeObjectURL(url); }, 60000);
          say('ops-cid-out', '✓ ' + files + ' files · ' + bytes + ' B — saved as ' + cid + '.tar', '#0f0');
        });
      })
      .catch(function (e) { say('ops-cid-out', '❌ ' + e.message, '#f55'); });
  };

  // 4. Which binary, built when. The page cannot read the host; this is the
  // service's own answer about itself.
  window.opsHealth = function () {
    say('ops-health-out', 'asking the service…');
    Promise.all([
      fetch(bp + '/health').then(function (r) { return r.ok ? r.json() : reason(r); }),
      fetch(bp + '/api/version').then(function (r) { return r.ok ? r.json() : reason(r); })
    ]).then(function (parts) {
      var h = parts[0], v = parts[1];
      say('ops-health-out', [
        'status ' + h.status + ' · ' + h.service,
        'git_commit ' + (h.git_commit || 'unknown') + ' · build_time ' + (h.build_time || 'unknown'),
        'version ' + v.version + ' · rust ' + v.rustc + ' · nix_build ' + v.nix_build,
        'binary ' + h.binary
      ].join('\n'), h.status === 'ok' ? '#0f0' : '#f55');
    }).catch(function (e) { say('ops-health-out', '❌ ' + e.message, '#f55'); });
  };

  window.opsAll = function () {
    window.opsProbe();
    window.opsSpool();
    window.opsHealth();
  };
})();
</script>"##;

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
    fn the_marker_is_what_summons_the_board() {
        assert!(is_ops("run [[ops-board]] please"));
        assert!(!is_ops("an ordinary paste"));
        let quiet = OpsPlugin::new().execute(&input("hello")).unwrap();
        assert!(quiet.get("tile_html").is_none());
    }

    #[test]
    fn the_board_carries_the_four_probes() {
        let html = render_ops_tile_html("p1", "/pastebin", "");
        assert!(html.contains("/api/spool-integrity"));
        assert!(html.contains("/upload"));
        assert!(html.contains("/api/ipfs/archive/"));
        assert!(html.contains("/api/version"));
        assert!(html.contains("opsProbe"));
        // The base path reaches the script as a JS literal, once.
        assert!(html.contains(r#"var bp = "/pastebin";"#));
    }

    #[test]
    fn the_cid_box_is_prefilled_from_the_paste() {
        let body = "root bafybeibmyulujyhydc24ir7uolw27ick5onel4ifwxugle5zdjkf5z3k6y here [[ops-board]]";
        let mut i = input(body);
        i.extra.insert("base_path".into(), "".into());
        let out = OpsPlugin::new().execute(&i).unwrap();
        let html = out.get("tile_html").expect("card");
        assert!(html.contains("bafybeibmyulujyhydc24ir7uolw27ick5onel4ifwxugle5zdjkf5z3k6y"));
    }

    #[test]
    fn a_hostile_base_path_cannot_close_the_script() {
        let html = render_ops_tile_html("p<1>", "/x\"</script><script>alert(1)", "");
        assert!(!html.contains("</script><script>alert(1)"));
        assert!(html.contains("&quot;"));
    }
}
