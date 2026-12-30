#!/usr/bin/env node
/* build-site.js — Build the ZOS Nora Static Site
 *
 * Generates:
 *   dist/index.html        main site (package list + WASM worker demo)
 *   dist/packages.json     package list from nora registry + IPFS CIDs
 *   dist/assets/*.wasm     client-side WASM packages (including door.wasm)
 *   dist/worker.js         WASM worker (quota + ipfs/iroh/torrent/git backends)
 *   dist/manifest.json     site manifest
 *
 * Usage: node scripts/build-site.js
 *
 * To also deploy the Cloudflare door-worker, run:
 *   npx wrangler deploy --config wrangler-door.toml
 */
const fs = require('node:fs');
const path = require('node:path');
const crypto = require('node:crypto');

const ROOT = path.resolve(__dirname, '..');
const DIST = path.join(ROOT, 'dist');
const ASSETS = path.join(DIST, 'assets');

const sha256 = (b) => crypto.createHash('sha256').update(b).digest('hex');
const pseudoCid = (s) => 'bafkrei' + crypto.createHash('sha256').update(s).digest('hex').slice(0, 48);

// IPFS Cloudflare gateways (used globally by worker + client HTML)
const IPFS_GW = 'https://ipfs-public.jmikedupont2.workers.dev/ipfs/';
const CF_GW = 'https://solana.solfunmeme.com/ipfs/';

function collectPackages() {
  const packages = [];
  const NORA_STORAGE = '/mnt/data1/nora/storage/cargo';
  const TILE_WASM = '/mnt/data2/pastebin-tile-pages/tiles/door-wasm/target/wasm32-unknown-unknown/release/door_wasm.wasm';

  if (fs.existsSync(NORA_STORAGE)) {
    for (const entry of fs.readdirSync(NORA_STORAGE).sort()) {
      const meta = path.join(NORA_STORAGE, entry, 'metadata.json');
      const toml = path.join(NORA_STORAGE, entry, 'Cargo.toml');
      try {
        if (fs.existsSync(meta)) {
          const m = JSON.parse(fs.readFileSync(meta, 'utf8'));
          packages.push({ name: m.name || entry, version: m.version || '0.0.0', description: m.description || '', sha256: m.sha256 || '', source: 'nora' });
          continue;
        }
      } catch { /* fall through */ }
      if (fs.existsSync(toml)) {
        const t = fs.readFileSync(toml, 'utf8');
        packages.push({
          name: /name\s*=\s*"([^"]+)"/.exec(t)?.[1] || entry,
          version: /version\s*=\s*"([^"]+)"/.exec(t)?.[1] || '0.0.0',
          description: /description\s*=\s*"([^"]*)"/.exec(t)?.[1] || '',
          sha256: '', source: 'nora',
        });
      }
    }
  }
  if (fs.existsSync(TILE_WASM)) {
    const bytes = fs.readFileSync(TILE_WASM);
    packages.push({
      name: 'door-wasm', version: '0.1.0',
      description: 'C ABI door tile compiled to wasm32-unknown-unknown',
      sha256: sha256(bytes), wasm: 'assets/door.wasm', source: 'tile',
    });
  }
  return packages;
}

function enrich(packages) {
  return packages.map((p) => {
    const cid = pseudoCid(p.name + '@' + p.version + ':' + p.sha256);
    return { ...p, cid, ipfsUrl: IPFS_GW + cid, cloudflareUrl: CF_GW + cid, type: p.wasm ? 'wasm-cdylib' : 'cargo-crate' };
  });
}

function copyAssets(packages) {
  const TILE_WASM = '/mnt/data2/pastebin-tile-pages/tiles/door-wasm/target/wasm32-unknown-unknown/release/door_wasm.wasm';
  for (const p of packages) {
    if (!p.wasm) continue;
    // p.wasm is the destination path (e.g., 'assets/door.wasm')
    // source is the actual compiled wasm file
    let src;
    if (p.name === 'door-wasm') src = TILE_WASM;
    else src = path.join(ROOT, p.wasm);
    if (!fs.existsSync(src)) continue;
    fs.mkdirSync(path.dirname(path.join(DIST, p.wasm)), { recursive: true });
    fs.copyFileSync(src, path.join(DIST, p.wasm));
    console.log(`✓ asset: ${p.wasm} (${fs.statSync(path.join(DIST, p.wasm)).size} B)`);
  }
}

// ---- worker.js ----
function writeWorker(packageList) {
  const worker = `/* worker.js — ZOS Nora WASM worker (module worker)
 * Runs client-side. Checks quota, then serves packages over
 * ipfs / iroh / torrent / git backends (whichever are available).
 */
const PACKAGES = ${JSON.stringify(packageList, null, 2)};
const IPFS_GATEWAY = '${IPFS_GW}';
const CLOUDFLARE_GATEWAY = '${CF_GW}';

self.onmessage = async (event) => {
  const { type, data } = event.data || {};
  try {
    switch (type) {
      case 'check-quota': return post('quota-check', await checkQuota());
      case 'load-package': return post('package-loaded', await loadPackage(data.packageId));
      case 'fetch-ipfs': return post('ipfs-fetch', await fetchIPFS(data.cid));
      case 'fetch-git': return post('git-fetch', await fetchGit(data.repoUrl));
      case 'fetch-torrent': return post('torrent-fetch', await fetchTorrent(data.torrentUrl));
      case 'fetch-iroh': return post('iroh-fetch', await fetchIroh(data.nodeId));
      case 'list': return post('package-list', { packages: PACKAGES.map(p => ({name:p.name, version:p.version})) });
      default: return post('error', { message: 'unknown worker type: ' + type });
    }
  } catch (err) { post('error', { message: String(err && err.message || err) }); }
};
function post(type, data) { self.postMessage({ type, data }); }

async function checkQuota() {
  let quota = null;
  try {
    const r = await fetch('${IPFS_GW}../relay/quota');
    if (r.ok) quota = await r.json();
  } catch { /* offline */ }
  return {
    quota,
    quotaAvailable: !quota || (quota.remaining ?? 1) > 0,
    backends: { ipfs: true, iroh: !!self.Iroh, torrent: !!self.WebTorrent, git: true },
    timestamp: new Date().toISOString(),
  };
}

async function loadPackage(packageId) {
  const pkg = PACKAGES.find(p => p.name === packageId);
  if (!pkg) throw new Error('package not found: ' + packageId);
  const url = pkg.wasm || (IPFS_GATEWAY + pkg.cid);
  const r = await fetch(url);
  if (!r.ok) throw new Error('fetch ' + url + ': HTTP ' + r.status);
  const bytes = await r.arrayBuffer();
  const mod = await WebAssembly.compile(bytes);
  const inst = await WebAssembly.instantiate(mod, {});
  return { name: pkg.name, version: pkg.version, exports: Object.keys(inst.exports), bytes: bytes.byteLength };
}

async function fetchIPFS(cid) {
  for (const gw of [IPFS_GATEWAY, CLOUDFLARE_GATEWAY]) {
    try {
      const r = await fetch(gw + cid);
      if (!r.ok) continue;
      const buf = await r.arrayBuffer();
      return { cid, size: buf.byteLength, gateway: gw };
    } catch { /* next */ }
  }
  throw new Error('all IPFS gateways failed for ' + cid);
}

async function fetchGit(repoUrl) {
  const r = await fetch(repoUrl.replace(/\\/+$/, '') + '/info/refs?service=git-upload-pack');
  if (!r.ok) throw new Error('git info/refs HTTP ' + r.status);
  return { url: repoUrl, refs: (await r.text()).slice(0, 2000), status: 'ok' };
}

async function fetchTorrent(torrentUrl) {
  const r = await fetch(torrentUrl);
  if (!r.ok) throw new Error('torrent fetch HTTP ' + r.status);
  const buf = await r.arrayBuffer();
  const head = new Uint8Array(buf.slice(0, 1))[0];
  if (head !== 0x64) throw new Error('not a bencoded torrent');
  return { url: torrentUrl, bytes: buf.byteLength, status: 'ok' };
}

async function fetchIroh(nodeId) {
  const r = await fetch('https://relay.iroh.network./blob/' + nodeId);
  if (!r.ok) throw new Error('iroh blob HTTP ' + r.status);
  return { nodeId, bytes: (await r.arrayBuffer()).byteLength };
}
`;
  fs.writeFileSync(path.join(DIST, 'worker.js'), worker);
  console.log('✓ worker.js');
}

// ---- index.html ----
function writeIndex(packages) {
  const cards = packages.map((p) => `      <div class="card" data-name="${p.name}">
        <div class="head"><b>${p.name}</b><span class="ver">v${p.version}</span></div>
        <p class="desc">${p.description || '(no description)'}</p>
        <div class="cid">CID: ${p.cid}</div>
        <button class="btn" data-action="load" data-name="${p.name}">Run in WASM</button>
        <a class="btn" href="${p.ipfsUrl}" target="_blank" rel="noopener">IPFS</a>
        <a class="btn" href="${p.cloudflareUrl}" target="_blank" rel="noopener">Cloudflare</a>
        <div class="status" id="status-${p.name}"></div>
      </div>`).join('\n');

  const html = `<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="UTF-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>ZOS Nora Static Site — client-side WASM packages</title>
<style>
:root{--bg:#f8f9fa;--card:#fff;--accent:#1a237e;--text:#222;--muted:#555;--border:#e0e7ff;}
*{box-sizing:border-box;margin:0;padding:0;}
body{font:14px system-ui,sans-serif;background:var(--bg);color:var(--text);}
header{background:var(--accent);color:#fff;padding:24px;text-align:center;}
header h1{margin:0 0 6px;}
main{max-width:1100px;margin:20px auto;padding:0 20px;}
.quota{margin:20px 0;padding:12px 16px;background:#e8f0fe;border-radius:8px;}
.ok{color:#2e7d32;font-weight:bold;}.err{color:#c62828;font-weight:bold;}
.grid{display:grid;grid-template-columns:repeat(auto-fill,minmax(320px,1fr));gap:16px;}
.card{background:var(--card);border:1px solid var(--border);border-radius:8px;padding:16px;}
.card:hover{transform:translateY(-2px);}
.head{display:flex;justify-content:space-between;align-items:baseline;margin-bottom:8px;}
.ver{color:var(--muted);font-size:.85em;}
.desc{color:var(--muted);margin:6px 0 10px;font-size:.9em;min-height:2.4em;}
.cid{background:#f0f4f8;padding:6px 8px;border-radius:4px;font-family:monospace;font-size:.75em;overflow:hidden;text-overflow:ellipsis;white-space:nowrap;margin-bottom:10px;}
.btn{display:inline-block;padding:6px 12px;background:var(--accent);color:#fff;border:none;border-radius:4px;font-size:.85em;cursor:pointer;text-decoration:none;margin:2px;}
.btn:hover{background:#0d175a;}
.status{color:var(--muted);font-size:.8em;margin-top:8px;font-family:monospace;word-break:break-all;}
#log{background:#263238;color:#aed581;padding:14px;border-radius:8px;margin:20px 0;min-height:100px;font:12px monospace;white-space:pre-wrap;max-height:300px;overflow:auto;}
</style>
</head>
<body>
<header>
  <h1>ZOS Nora Static Site</h1>
  <p>Packages run client-side as WASM — served over IPFS (Cloudflare), Iroh, Torrent and Git</p>
</header>
<main>
  <div class="quota">Quota: <span id="quota">checking…</span> · Backends: <span id="backends">—</span></div>
  <div class="grid" id="packages">
${cards}
  </div>
  <div id="log">worker output…</div>
</main>
<script type="module">
const log = (l) => { const el = document.getElementById('log'); el.textContent += '\\n' + l; };
const w = new Worker('/worker.js', { type: 'module' });
w.onmessage = (ev) => {
  const { type, data } = ev.data;
  if (type === 'quota-check') {
    document.getElementById('quota').innerHTML = data.quotaAvailable ? '<span class="ok">available</span>' : '<span class="err">exhausted</span>';
    document.getElementById('backends').textContent = Object.entries(data.backends).filter(([k,v])=>v).map(([k])=>k).join(', ') || 'none';
  } else if (type === 'package-loaded') {
    const el = document.getElementById('status-' + data.name);
    if (el) el.textContent = 'loaded ' + data.bytes + ' B · exports: ' + data.exports.slice(0,5).join(', ');
    log('loaded ' + data.name + ' → ' + data.exports.length + ' exports');
  } else if (type === 'error') { log('error: ' + data.message); }
  else if (type === 'ipfs-fetch') { log('ipfs ' + data.cid + ' (' + data.size + ' B via ' + data.gateway + ')'); }
};
w.onerror = (e) => log('worker error: ' + e.message);
w.postMessage({ type: 'check-quota' });
document.querySelectorAll('[data-action="load"]').forEach((btn) => {
  btn.addEventListener('click', () => {
    const name = btn.getAttribute('data-name');
    const el = document.getElementById('status-' + name);
    if (el) el.textContent = 'loading…';
    w.postMessage({ type: 'load-package', data: { packageId: name } });
    log('loading ' + name + '…');
  });
});
</script>
</body>
</html>`;

  fs.writeFileSync(path.join(DIST, 'index.html'), html);
  console.log('✓ index.html');
}

// ---- manifest ----
function writeManifest(packages) {
  fs.writeFileSync(path.join(DIST, 'manifest.json'), JSON.stringify({
    name: 'zos-nora-static-site',
    generated: new Date().toISOString(),
    packages: packages.map(p => ({ name: p.name, version: p.version, cid: p.cid, type: p.type, wasm: p.wasm || null })),
  }, null, 2));
  console.log('✓ manifest.json');
}

// ---- run ----
const packages = collectPackages();
const epackages = enrich(packages);
fs.writeFileSync(path.join(DIST, 'packages.json'), JSON.stringify({ generated: new Date().toISOString(), count: epackages.length, packages: epackages }, null, 2));
console.log(`✓ packages.json: ${epackages.length} packages`);
copyAssets(packages);
writeWorker(epackages);
writeIndex(epackages);
writeManifest(epackages);
console.log('\n✅ Build complete → ' + DIST);
