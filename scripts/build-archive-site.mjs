#!/usr/bin/env node
// build-archive-site.mjs — mount archived results as static pages by IPFS CID.
//
//   node scripts/build-archive-site.mjs \
//     --manifest archive/manifest.json --items archive/items --out dist/archive
//
// Output:
//   index.html            list of archived results (perf data, reports)
//   manifest.json         copy of the archive manifest
//   cid/<cid>/index.html  one page per CID with metadata and the data mounted
//   cid/<cid>/data        raw bytes of the result (same bytes as the IPFS block)
//
// Links are relative, so the output works under any base path on GitHub Pages.
// A missing manifest yields a valid empty page instead of failing the build.

import fs from "node:fs";
import path from "node:path";

const args = process.argv.slice(2);
const flag = (name, fallback) => {
  const i = args.indexOf(name);
  return i >= 0 && args[i + 1] ? args[i + 1] : fallback;
};

const manifestPath = path.resolve(flag("--manifest", "archive/manifest.json"));
const itemsDir = path.resolve(flag("--items", "archive/items"));
const outDir = path.resolve(flag("--out", "dist/archive"));

let manifest = { schema: 1, items: [] };
if (fs.existsSync(manifestPath)) {
  try {
    manifest = JSON.parse(fs.readFileSync(manifestPath, "utf8"));
  } catch (err) {
    console.error(`warning: cannot parse ${manifestPath}: ${err.message}`);
  }
}
const items = Array.isArray(manifest.items) ? manifest.items.filter((x) => x && x.cid) : [];

const esc = (s) =>
  String(s ?? "")
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;");

const fmtBytes = (n) => {
  const v = Number(n) || 0;
  if (v < 1024) return `${v} B`;
  if (v < 1024 * 1024) return `${(v / 1024).toFixed(1)} KB`;
  return `${(v / 1024 / 1024).toFixed(2)} MB`;
};

const css = `
:root { color-scheme: light dark; --fg:#1b1f23; --muted:#5b6570; --bg:#f6f8fa; --card:#fff; --line:#d0d7de; --link:#0969da; }
@media (prefers-color-scheme: dark) { :root { --fg:#e6edf3; --muted:#8b949e; --bg:#0d1117; --card:#161b22; --line:#30363d; --link:#58a6ff; } }
* { box-sizing: border-box; }
body { margin:0; font:16px/1.55 system-ui, -apple-system, Segoe UI, sans-serif; color:var(--fg); background:var(--bg); }
main { max-width: 980px; margin: 0 auto; padding: 28px 18px 56px; }
h1 { font-size: 1.7rem; margin: 0 0 6px; }
p.lead { color: var(--muted); margin: 0 0 20px; }
a { color: var(--link); }
code { font: 0.88em ui-monospace, SFMono-Regular, Menlo, Consolas, monospace; word-break: break-all; }
.card { background: var(--card); border:1px solid var(--line); border-radius: 8px; padding: 14px 16px; margin: 0 0 12px; }
.meta { color: var(--muted); font-size: 0.9rem; }
.tag { display:inline-block; padding: 1px 8px; border:1px solid var(--line); border-radius: 999px; font-size: 0.78rem; text-transform: uppercase; letter-spacing: .03em; margin-right: 6px; }
.links a { margin-right: 12px; }
pre { white-space: pre-wrap; word-break: break-word; background: var(--bg); border:1px solid var(--line); border-radius: 6px; padding: 12px; overflow: auto; max-height: 70vh; }
nav { margin-bottom: 16px; font-size: 0.92rem; }
`;

function page(title, body) {
  return `<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>${esc(title)}</title>
<style>${css}</style>
</head>
<body>
<main>
${body}
</main>
</body>
</html>
`;
}

function write(rel, data) {
  const dest = path.join(outDir, rel);
  fs.mkdirSync(path.dirname(dest), { recursive: true });
  fs.writeFileSync(dest, data);
}

const rows = items.map((item) => {
  const cid = item.cid;
  const title = item.title || cid;
  const date = item.created_at || "";
  const kind = item.kind || "result";
  const bytes = item.bytes ?? 0;
  const sha = item.sha256 || "";
  const shortSha = sha ? `${sha.slice(0, 16)}…` : "";
  const gateway = item.ipfs_url || `https://solana.solfunmeme.com/ipfs/${cid}`;
  return `<article class="card" id="${esc(cid)}">
  <div><span class="tag">${esc(kind)}</span><a href="cid/${esc(cid)}/"><strong>${esc(title)}</strong></a></div>
  <div class="meta">${esc(date)} · ${fmtBytes(bytes)} · sha256 <code>${esc(shortSha)}</code></div>
  <div class="meta">CID <code>${esc(cid)}</code></div>
  <div class="links"><a href="cid/${esc(cid)}/">Static page</a><a href="cid/${esc(cid)}/data">Raw data</a><a href="${esc(gateway)}">IPFS gateway</a></div>
</article>`;
});

const indexBody = `<nav><a href="../">← Site root</a></nav>
<h1>Kant archive</h1>
<p class="lead">Perf data and reports stored on IPFS and archived in this repository. Each CID is the content address; this site mounts a local copy at <code>cid/&lt;cid&gt;/</code>.</p>
${rows.length ? rows.join("\n") : `<div class="card">No archived results yet. Run the <code>archive-results</code> workflow to collect and publish perf data and reports.</div>`}
<p class="meta">Manifest: <a href="manifest.json">manifest.json</a></p>`;

fs.rmSync(outDir, { recursive: true, force: true });
fs.mkdirSync(outDir, { recursive: true });
write("index.html", page("Kant archive — results and IPFS CIDs", indexBody));
write("manifest.json", JSON.stringify(manifest, null, 2) + "\n");

const textKinds = /^(text\/|application\/json)/i;
let mounted = 0;
for (const item of items) {
  const cid = item.cid;
  const rawPath = path.join(itemsDir, cid);
  let raw = null;
  if (fs.existsSync(rawPath)) {
    raw = fs.readFileSync(rawPath);
    write(`cid/${cid}/data`, raw);
    mounted += 1;
  }
  const gateway = item.ipfs_url || `https://solana.solfunmeme.com/ipfs/${cid}`;
  const isText = textKinds.test(item.media_type || "") && raw && raw.length <= 300 * 1024;
  let viewer = "";
  if (raw) {
    if (isText) {
      viewer = `<h2>Data</h2>\n<pre>${esc(raw.toString("utf8"))}</pre>`;
    } else {
      viewer = `<p>Raw data: <a href="data">data</a> (${fmtBytes(raw.length)})</p>`;
    }
  } else {
    viewer = `<p class="meta">Raw bytes are not stored in the repository for this CID. Fetch them from the IPFS gateway.</p>`;
  }
  const src = item.source || {};
  const sourceLine = [src.repo, src.branch, src.commit, src.run_url].filter(Boolean).map(esc).join(" · ");
  const body = `<nav><a href="../../">← All archive results</a></nav>
<h1>${esc(item.title || cid)}</h1>
<p class="meta"><span class="tag">${esc(item.kind || "result")}</span>${esc(item.created_at || "")} · ${fmtBytes(item.bytes ?? raw?.length ?? 0)}</p>
<div class="card">
  <div><strong>CID</strong> <code>${esc(cid)}</code></div>
  <div><strong>sha256</strong> <code>${esc(item.sha256 || "")}</code></div>
  <div><strong>Media type</strong> <code>${esc(item.media_type || "")}</code></div>
  ${sourceLine ? `<div><strong>Source</strong> ${sourceLine}</div>` : ""}
  <div class="links"><a href="data">Raw static data</a><a href="${esc(gateway)}">IPFS gateway</a><a href="../../manifest.json">Manifest</a></div>
</div>
${viewer}`;
  write(`cid/${cid}/index.html`, page(`${item.title || cid} — Kant archive`, body));
}

console.log(JSON.stringify({ out: outDir, items: items.length, mounted }, null, 2));
