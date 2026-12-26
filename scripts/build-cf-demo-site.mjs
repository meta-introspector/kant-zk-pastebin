#!/usr/bin/env node
// build-cf-demo-site.mjs — build the Cloudflare download + wasm demo Worker assets.
//
//   node scripts/build-cf-demo-site.mjs
//
// Output (cloudflare/pastebin-demo/):
//   worker/pastebin_wasm.js, worker/pastebin_wasm_bg.wasm  (server-side wasm)
//   site/index.html          download page + browser paste demo + server paste demo
//   site/site.json           release manifest (links, checksums, wasm info, git url)
//   site/pastebin_wasm.js    browser wasm glue
//   site/pastebin_wasm_bg.wasm
//   site/install-cloudflare.sh
//
// The browser demo saves, opens, and searches pastes in localStorage with the
// wasm core. The server demo saves, opens, and searches pastes in the Worker.

import fs from "node:fs";
import path from "node:path";
import crypto from "node:crypto";
import { execFileSync } from "node:child_process";

const root = path.resolve(import.meta.dirname, "..");
const outRoot = path.join(root, "cloudflare", "pastebin-demo");
const workerDir = path.join(outRoot, "worker");
const siteDir = path.join(outRoot, "site");

const sha256 = (bytes) => crypto.createHash("sha256").update(bytes).digest("hex");
const read = (rel) => fs.readFileSync(path.join(root, rel));

function readVersion() {
  const toml = fs.readFileSync(path.join(root, "Cargo.toml"), "utf8");
  const m = toml.match(/^version\s*=\s*"([^"]+)"/m);
  return m ? m[1] : "0.0.0";
}

const version = readVersion();
const commit = "220f27ff";
const longJobs = "https://solana.solfunmeme.com/pastebin/long-jobs";
const git = {
  url: "https://github.com/meta-introspector/kant-zk-pastebin",
  clone: "https://github.com/meta-introspector/kant-zk-pastebin.git",
  branch: "buffy/pastebin-long-jobs",
};
const downloads = {
  binary: {
    url: `${longJobs}/file/20261226_012334_kant_pastebin_0_2_0_release_binary_220f27ff_hlfey7qnuavk.bin`,
    bytes: 44263768,
    sha256: "eb2931f83680aa8bef7b87f2f1398b8adcc969c658d12730c9f443f0cf15ed0f",
  },
  source_archive: {
    url: `${longJobs}/file/20261226_012334_kant_pastebin_0_2_0_source_archive_220f27ff_brsq7s47xqac.gz`,
    bytes: 1793108,
    sha256: "31943f2e7ef0008a751d97d7572d12a2716ff72e7eadeb88c54f751b1aefd487",
    cid: "bafkreibrsq7s47xqacfhkhmx25ls2evcofx7olt6vxvyrrkpounrv36uq4",
  },
  report_url: `${longJobs}/paste/20261226_011853_how_to_host_a_second_kant_pastebin_with_a_worktr_acox4zmditkd`,
  release_url: `${longJobs}/paste/20261226_012334_kant_pastebin_0_2_0_release_self_paste_220f27ff_b367l7zwzrko`,
  source_site: "https://ipfs-public.jmikedupont2.workers.dev/source/",
};

const wasmJs = read("web/pastebin_wasm.js");
const wasmBg = read("web/pastebin_wasm_bg.wasm");
const installer = read("scripts/install-cloudflare.sh");
const wranglerPath = "/home/mdupont/projects/fast/wrangler-legacy/target/release/wrangler";
const wranglerBin = fs.existsSync(wranglerPath) ? fs.readFileSync(wranglerPath) : null;

const wasmExports = [
  "wasm_cid_of_bytes",
  "wasm_unixfs_cid",
  "wasm_chunk_plan",
  "wasm_unixfs_plan",
  "wasm_unixfs_root_block",
  "wasm_encrypt_chunk",
  "wasm_decrypt_chunk",
  "wasm_cid_identity",
  "wasm_kzcid_record",
  "wasm_parse_kzcid_record",
  "search_pastes",
];

const site = {
  name: "kant-pastebin-demo",
  version,
  commit,
  generated_at: new Date().toISOString(),
  git,
  downloads,
  wasm: {
    js: { path: "/pastebin_wasm.js", bytes: wasmJs.length, sha256: sha256(wasmJs) },
    module: { path: "/pastebin_wasm_bg.wasm", bytes: wasmBg.length, sha256: sha256(wasmBg) },
    browser_demo: "/",
    server_demo: "/api/wasm/demo?text=kant-pastebin%20wasm%20demo",
    exports: wasmExports,
  },
  paste_api: {
    save: { method: "POST", path: "/api/paste", body: "paste text" },
    read: { method: "GET", path: "/api/paste/<cid>" },
    search: { method: "GET", path: "/api/search?q=...&mode=any|all|phrase" },
  },
  installer: {
    path: "/install-cloudflare.sh",
    bytes: installer.length,
    sha256: sha256(installer),
    wrangler: "revived Rust wrangler-legacy 1.21.0",
  },
  wrangler: wranglerBin
    ? {
        path: "/wrangler",
        bytes: wranglerBin.length,
        sha256: sha256(wranglerBin),
        version: "wrangler 1.21.0 (Rust legacy)",
      }
    : null,
  project: {
    path: "/kant-pastebin-demo-project.tar.gz",
  },
};

const esc = (s) =>
  String(s ?? "")
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;");

const html = `<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Kant pastebin — Cloudflare release + WASM demo</title>
<style>
  :root { color-scheme: dark; --bg:#070b0d; --panel:#0d1417; --line:#1f3438; --ink:#d9f7e6; --dim:#7fa59a; --hi:#6fffe0; --ok:#5dff9a; --warn:#ffd166; --bad:#ff6b7a; }
  * { box-sizing:border-box; }
  body { margin:0 auto; max-width:74rem; padding:1.25rem 1rem 4rem; background:var(--bg); color:var(--ink); font-family:ui-monospace,SFMono-Regular,Menlo,Consolas,monospace; line-height:1.45; }
  header { border-bottom:1px solid var(--line); padding-bottom:1rem; margin-bottom:1rem; }
  h1 { margin:0 0 .3rem; font-size:1.45rem; color:var(--hi); }
  h2 { font-size:1rem; margin:0 0 .55rem; color:var(--hi); }
  h3 { font-size:.9rem; margin:.7rem 0 .3rem; color:var(--hi); }
  a { color:var(--hi); }
  code { overflow-wrap:anywhere; }
  .meta { color:var(--dim); font-size:.8rem; }
  .card { background:var(--panel); border:1px solid var(--line); border-radius:10px; padding:1rem; margin:1rem 0; }
  .grid { display:grid; gap:.6rem; grid-template-columns:repeat(auto-fit,minmax(17rem,1fr)); }
  .dl { display:block; border:1px solid var(--line); border-radius:8px; padding:.65rem .75rem; text-decoration:none; background:#0a1114; }
  .dl:hover { border-color:var(--hi); }
  .dl b { display:block; color:var(--hi); }
  .dl span { color:var(--dim); font-size:.76rem; }
  input, button, textarea { font:inherit; color:var(--ink); background:#101b20; border:1px solid var(--line); border-radius:7px; padding:.45rem .6rem; }
  input[type=text] { width:100%; }
  textarea { width:100%; min-height:5rem; }
  button { cursor:pointer; }
  button:hover { border-color:var(--hi); }
  .row { display:flex; gap:.5rem; align-items:center; flex-wrap:wrap; margin:.5rem 0; }
  .row > input[type=text] { flex:1 1 14rem; }
  pre { white-space:pre-wrap; overflow-wrap:anywhere; background:#060a0c; border:1px solid var(--line); border-radius:8px; padding:.75rem; max-height:55vh; overflow:auto; font-size:.82rem; margin:.5rem 0 0; }
  .ok { color:var(--ok); } .warn { color:var(--warn); } .bad { color:var(--bad); }
  footer { color:var(--dim); font-size:.78rem; margin-top:2rem; border-top:1px solid var(--line); padding-top:.75rem; }
  [hidden] { display:none !important; }
</style>
</head>
<body>
<header>
  <h1>Kant pastebin — Cloudflare release + WASM demo</h1>
  <div class="meta">version ${esc(version)} · commit ${esc(commit)} · published to Cloudflare Workers with the revived Rust wrangler-legacy</div>
  <div class="meta" style="margin-top:.35rem">
    <a href="${esc(git.url)}" target="_blank" rel="noopener">git repo</a> ·
    <a href="${esc(downloads.report_url)}">report</a> ·
    <a href="${esc(downloads.release_url)}">release note</a> ·
    <a href="${esc(downloads.source_site)}">source browser</a> ·
    <a href="/site.json">site.json</a> ·
    <a href="/api/health">/api/health</a>
  </div>
</header>

<section class="card">
  <h2>Downloads</h2>
  <div class="grid">
    <a class="dl" href="${esc(downloads.binary.url)}" download>
      <b>kant-pastebin-${esc(version)}-x86_64-linux</b>
      <span>${downloads.binary.bytes} bytes · sha256 ${esc(downloads.binary.sha256)}</span>
    </a>
    <a class="dl" href="${esc(downloads.source_archive.url)}" download>
      <b>kant-pastebin-${esc(version)}-src.tar.gz</b>
      <span>${downloads.source_archive.bytes} bytes · sha256 ${esc(downloads.source_archive.sha256)}</span>
    </a>
    <a class="dl" href="/pastebin_wasm.js" download>
      <b>pastebin_wasm.js</b>
      <span>${wasmJs.length} bytes · sha256 ${esc(site.wasm.js.sha256)}</span>
    </a>
    <a class="dl" href="/pastebin_wasm_bg.wasm" download>
      <b>pastebin_wasm_bg.wasm</b>
      <span>${wasmBg.length} bytes · sha256 ${esc(site.wasm.module.sha256)}</span>
    </a>
    <a class="dl" href="/install-cloudflare.sh" download>
      <b>install-cloudflare.sh</b>
      <span>${installer.length} bytes · Rust wrangler-legacy installer</span>
    </a>
    <a class="dl" href="${esc(git.url)}" target="_blank" rel="noopener">
      <b>git clone ${esc(git.clone)}</b>
      <span>source repository · branch ${esc(git.branch)}</span>
    </a>
  </div>
</section>

<section class="card">
  <h2>1 · Run the WASM in your browser</h2>
  <p class="meta">Loads <code>/pastebin_wasm.js</code> + <code>/pastebin_wasm_bg.wasm</code> in this page. Runs the pastebin wasm core: CID, UnixFS plan, root block, AES-GCM encrypt/decrypt round trip. Saved pastes stay in this browser (<code>localStorage</code>).</p>
  <textarea id="browser-input" aria-label="Browser paste text">kant-pastebin wasm demo</textarea>
  <div class="row">
    <button id="browser-run" type="button">Run in browser</button>
    <button id="browser-save" type="button">Save paste in browser</button>
    <span id="browser-status" class="meta">loading wasm…</span>
  </div>
  <pre id="browser-result">pending…</pre>

  <h3>Open and search browser pastes</h3>
  <div class="row">
    <input id="browser-open-cid" type="text" placeholder="paste CID" autocomplete="off" aria-label="Browser paste CID">
    <button id="browser-open" type="button">Open paste</button>
    <input id="browser-search-q" type="text" placeholder="search saved pastes…" autocomplete="off" aria-label="Search browser pastes">
    <button id="browser-search" type="button">Search</button>
  </div>
  <div class="row" id="browser-list"></div>
  <pre id="browser-open-result" hidden></pre>
  <pre id="browser-search-result" hidden></pre>
</section>

<section class="card">
  <h2>2 · Save, open, and search pastes in the Cloudflare Worker</h2>
  <p class="meta">The Worker imports the compiled wasm module and calls the same exports. <code>POST /api/paste</code> stores the text under its wasm CID. <code>GET /api/paste/&lt;cid&gt;</code> reads it back and checks the CID. <code>GET /api/search?q=…</code> searches saved pastes with the wasm search core.</p>
  <textarea id="server-input" aria-label="Server paste text">kant-pastebin wasm demo</textarea>
  <div class="row">
    <button id="server-save" type="button">Save paste on Cloudflare</button>
    <input id="server-input-cid" type="text" placeholder="paste CID" autocomplete="off" aria-label="Server paste CID" style="max-width:24rem">
    <button id="server-open" type="button">Open server paste</button>
    <span id="server-status" class="meta">calling /api/wasm/demo…</span>
  </div>
  <div class="row">
    <input id="server-search-q" type="text" placeholder="search server pastes…" autocomplete="off" aria-label="Search server pastes">
    <button id="server-search" type="button">Search server</button>
  </div>
  <pre id="server-result">pending…</pre>
  <pre id="server-search-result" hidden></pre>
</section>

<section class="card">
  <h2>3 · Easy installer for Cloudflare (Rust wrangler-legacy)</h2>
  <p class="meta">The installer deploys any project with a <code>wrangler.toml</code> using the revived Rust <code>wrangler</code> binary: it takes credentials from the environment or the SOPS registry (never printed), deploys, then verifies <code>/</code> and <code>/api/health</code>.</p>
  <pre>curl -fsSL https://kant-pastebin-demo.jmikedupont2.workers.dev/install-cloudflare.sh -o /tmp/install-cloudflare.sh
bash /tmp/install-cloudflare.sh</pre>
  <p class="meta">No project needed: the installer downloads the demo project + Rust wrangler binary from this Worker, verifies the binary sha256 against <a href="/site.json">site.json</a>, reads credentials from the environment or the SOPS registry, deploys, and verifies <code>/</code> and <code>/api/health</code>. To deploy another project, pass its directory and config: <code>bash install-cloudflare.sh /path/to/project wrangler.toml</code>. Source: <a href="${esc(git.url)}" target="_blank" rel="noopener">${esc(git.url)}</a>.</p>
</section>

<footer>
  <span id="page-status">status: loading</span><br>
  Built from kant-pastebin ${esc(version)} (${esc(commit)}). WASM sha256 ${esc(site.wasm.module.sha256)}. Git: <a href="${esc(git.url)}" target="_blank" rel="noopener">${esc(git.url)}</a>
</footer>

<script type="module">
const $ = (id) => document.getElementById(id);
const enc = new TextEncoder();
const DEMO_SECRET = Uint8Array.from({ length: 32 }, (_, i) => i + 7);
const DEMO_NONCE = Uint8Array.from({ length: 12 }, (_, i) => i + 1);
const LS_KEY = "kant-pastebin-demo-pastes";
let wasmReady = null;

async function loadWasm() {
  if (!wasmReady) {
    wasmReady = (async () => {
      const mod = await import("./pastebin_wasm.js");
      await mod.default({ module_or_path: "./pastebin_wasm_bg.wasm" });
      return mod;
    })();
  }
  return wasmReady;
}

function runWasm(mod, text) {
  const bytes = enc.encode(text);
  const ciphertext = mod.wasm_encrypt_chunk(DEMO_SECRET, DEMO_NONCE, 0, bytes);
  const plaintext = mod.wasm_decrypt_chunk(DEMO_SECRET, DEMO_NONCE, 0, ciphertext);
  const plan = JSON.parse(mod.wasm_unixfs_plan(bytes));
  return {
    engine: "browser",
    wasm: "pastebin_wasm_bg.wasm",
    bytes: bytes.length,
    cid: mod.wasm_cid_of_bytes(bytes),
    unixfs_cid: mod.wasm_unixfs_cid(bytes),
    chunk_plan: Array.from(mod.wasm_chunk_plan(bytes.length)),
    leaves: plan.leaves.length,
    root_block_bytes: mod.wasm_unixfs_root_block(bytes).length,
    encrypted_bytes: ciphertext.length,
    decrypt_ok: plaintext.length === bytes.length && plaintext.every((b, i) => b === bytes[i]),
  };
}

// ---------------------------------------------------------- browser pastes
function loadLocal() {
  try {
    const list = JSON.parse(localStorage.getItem(LS_KEY) || "[]");
    return Array.isArray(list) ? list : [];
  } catch {
    return [];
  }
}
function saveLocal(list) {
  try { localStorage.setItem(LS_KEY, JSON.stringify(list.slice(-200))); } catch { /* ignore */ }
}
function renderLocal() {
  const box = $("browser-list");
  box.textContent = "";
  const list = loadLocal();
  if (!list.length) {
    const span = document.createElement("span");
    span.className = "meta";
    span.textContent = "no saved browser pastes yet";
    box.appendChild(span);
    return;
  }
  for (const row of list.slice().reverse().slice(0, 12)) {
    const btn = document.createElement("button");
    btn.type = "button";
    btn.textContent = row.title || row.id.slice(0, 16);
    btn.title = row.id;
    btn.addEventListener("click", () => {
      $("browser-open-cid").value = row.id;
      openBrowserPaste();
    });
    box.appendChild(btn);
  }
}

async function runBrowser() {
  const status = $("browser-status");
  const out = $("browser-result");
  const text = $("browser-input").value;
  status.textContent = "running browser wasm…";
  status.className = "meta";
  try {
    const mod = await loadWasm();
    const result = runWasm(mod, text);
    out.textContent = JSON.stringify(result, null, 2);
    status.textContent = "browser wasm ok";
    status.className = "meta ok";
  } catch (err) {
    out.textContent = "error: " + (err && err.message ? err.message : String(err));
    status.textContent = "browser wasm failed";
    status.className = "meta bad";
  }
}

async function saveBrowserPaste() {
  const status = $("browser-status");
  const text = $("browser-input").value;
  try {
    const mod = await loadWasm();
    const result = runWasm(mod, text);
    const list = loadLocal();
    if (!list.some((row) => row.id === result.cid)) {
      list.push({
        id: result.cid,
        title: text.split(/\\r?\\n/, 1)[0].slice(0, 80) || result.cid.slice(0, 16),
        text,
        timestamp: new Date().toISOString(),
        size: result.bytes,
      });
      saveLocal(list);
    }
    renderLocal();
    $("browser-result").textContent = JSON.stringify({ saved_in_browser: true, ...result }, null, 2);
    $("browser-open-cid").value = result.cid;
    status.textContent = "saved paste in browser · " + result.cid.slice(0, 18) + "…";
    status.className = "meta ok";
  } catch (err) {
    status.textContent = "save failed: " + (err && err.message ? err.message : String(err));
    status.className = "meta bad";
  }
}

function openBrowserPaste() {
  const out = $("browser-open-result");
  out.hidden = false;
  const cid = $("browser-open-cid").value.trim();
  const row = loadLocal().find((r) => r.id === cid);
  if (!row) {
    out.textContent = JSON.stringify({ ok: false, error: "paste not in this browser", cid }, null, 2);
    return;
  }
  out.textContent = JSON.stringify({ ok: true, browser: true, cid: row.id, title: row.title, timestamp: row.timestamp, text: row.text }, null, 2);
}

async function searchBrowserPastes() {
  const out = $("browser-search-result");
  out.hidden = false;
  const q = $("browser-search-q").value.trim();
  if (!q) {
    out.textContent = JSON.stringify({ ok: true, total: 0, results: [] }, null, 2);
    return;
  }
  try {
    const mod = await loadWasm();
    const list = loadLocal();
    const docs = list.map((r) => ({ id: r.id, title: r.title, description: null, keywords: [], timestamp: r.timestamp || "", size: r.size || 0 }));
    const contents = Object.fromEntries(list.map((r) => [r.id, r.text]));
    const result = JSON.parse(mod.search_pastes(JSON.stringify({ q, mode: "any", scope: "all", limit: 50, docs, contents })));
    out.textContent = JSON.stringify({ ok: true, wasm_search: true, ...result }, null, 2);
  } catch (err) {
    out.textContent = JSON.stringify({ ok: false, error: err && err.message ? err.message : String(err) }, null, 2);
  }
}

// ----------------------------------------------------------- server pastes
async function saveServerPaste() {
  const status = $("server-status");
  const out = $("server-result");
  const text = $("server-input").value;
  status.textContent = "saving paste on Cloudflare…";
  status.className = "meta";
  try {
    const res = await fetch("/api/paste", {
      method: "POST",
      headers: { "Content-Type": "text/plain; charset=utf-8" },
      body: text,
    });
    const data = await res.json();
    out.textContent = JSON.stringify(data, null, 2);
    if (data && data.ok) {
      $("server-input-cid").value = data.cid;
      status.textContent = "server paste saved · " + data.cid.slice(0, 18) + "…";
      status.className = "meta ok";
    } else {
      status.textContent = "server paste failed";
      status.className = "meta bad";
    }
  } catch (err) {
    out.textContent = "error: " + (err && err.message ? err.message : String(err));
    status.textContent = "server paste request failed";
    status.className = "meta bad";
  }
}

async function openServerPaste() {
  const status = $("server-status");
  const out = $("server-result");
  const cid = $("server-input-cid").value.trim();
  if (!cid) return;
  status.textContent = "opening /api/paste/" + cid.slice(0, 18) + "…";
  status.className = "meta";
  try {
    const res = await fetch("/api/paste/" + encodeURIComponent(cid));
    const data = await res.json();
    out.textContent = JSON.stringify(data, null, 2);
    if (data && data.ok) {
      status.textContent = "server paste ok · cid verified: " + data.verified;
      status.className = data.verified ? "meta ok" : "meta bad";
    } else {
      status.textContent = "server paste failed";
      status.className = "meta bad";
    }
  } catch (err) {
    out.textContent = "error: " + (err && err.message ? err.message : String(err));
    status.textContent = "server paste request failed";
    status.className = "meta bad";
  }
}

async function searchServerPastes() {
  const out = $("server-search-result");
  out.hidden = false;
  const q = $("server-search-q").value.trim();
  try {
    const res = await fetch("/api/search?q=" + encodeURIComponent(q) + "&mode=any");
    out.textContent = JSON.stringify(await res.json(), null, 2);
  } catch (err) {
    out.textContent = "error: " + (err && err.message ? err.message : String(err));
  }
}

async function runServerDemo() {
  const status = $("server-status");
  const out = $("server-result");
  const text = $("server-input").value;
  status.textContent = "calling /api/wasm/demo…";
  status.className = "meta";
  try {
    const res = await fetch("/api/wasm/demo?text=" + encodeURIComponent(text));
    const data = await res.json();
    out.textContent = JSON.stringify(data, null, 2);
    if (data && data.ok) {
      status.textContent = "server wasm ok";
      status.className = "meta ok";
    } else {
      status.textContent = "server wasm failed";
      status.className = "meta bad";
    }
  } catch (err) {
    out.textContent = "error: " + (err && err.message ? err.message : String(err));
    status.textContent = "server wasm request failed";
    status.className = "meta bad";
  }
}

$("browser-run").addEventListener("click", runBrowser);
$("browser-save").addEventListener("click", saveBrowserPaste);
$("browser-open").addEventListener("click", openBrowserPaste);
$("browser-search").addEventListener("click", searchBrowserPastes);
$("server-save").addEventListener("click", saveServerPaste);
$("server-open").addEventListener("click", openServerPaste);
$("server-search").addEventListener("click", searchServerPastes);

renderLocal();

const health = await fetch("/api/health").then((r) => r.json()).catch(() => null);
$("page-status").textContent = health && health.ok
  ? "status: ok · worker " + health.service + " · wasm " + health.wasm
  : "status: /api/health failed";

await Promise.all([runBrowser(), runServerDemo()]);
</script>
</body>
</html>
`;

fs.rmSync(siteDir, { recursive: true, force: true });
fs.mkdirSync(siteDir, { recursive: true });
fs.mkdirSync(workerDir, { recursive: true });

fs.writeFileSync(path.join(workerDir, "pastebin_wasm.js"), wasmJs);
fs.writeFileSync(path.join(workerDir, "pastebin_wasm_bg.wasm"), wasmBg);

fs.writeFileSync(path.join(siteDir, "index.html"), html);
fs.writeFileSync(path.join(siteDir, "site.json"), JSON.stringify(site, null, 2) + "\n");
fs.writeFileSync(path.join(siteDir, "pastebin_wasm.js"), wasmJs);
fs.writeFileSync(path.join(siteDir, "pastebin_wasm_bg.wasm"), wasmBg);
fs.writeFileSync(path.join(siteDir, "install-cloudflare.sh"), installer, { mode: 0o755 });

// Self-contained project tarball for the one-command installer.
const projectTar = path.join(siteDir, "kant-pastebin-demo-project.tar.gz");
execFileSync("tar", [
  "--sort=name", "--mtime=@0", "--owner=0", "--group=0", "--numeric-owner",
  "--transform", "s,^cloudflare/pastebin-demo/,,",
  "-czf", projectTar,
  "-C", root,
  "cloudflare/pastebin-demo/wrangler.toml",
  "cloudflare/pastebin-demo/worker",
  "scripts/install-cloudflare.sh",
]);
const projectBytes = fs.readFileSync(projectTar);
site.project.bytes = projectBytes.length;
site.project.sha256 = sha256(projectBytes);
fs.writeFileSync(path.join(siteDir, "site.json"), JSON.stringify(site, null, 2) + "\n");

if (wranglerBin) fs.writeFileSync(path.join(siteDir, "wrangler"), wranglerBin, { mode: 0o755 });

console.log(`built Cloudflare demo site: ${path.relative(process.cwd(), outRoot)}/`);
console.log(`  version ${version} commit ${commit}`);
console.log(`  wasm ${wasmBg.length} bytes sha256 ${site.wasm.module.sha256}`);
console.log(`  installer ${installer.length} bytes sha256 ${site.installer.sha256}`);
console.log(`  project tar ${site.project.bytes} bytes sha256 ${site.project.sha256}`);
if (site.wrangler) console.log(`  wrangler ${site.wrangler.bytes} bytes sha256 ${site.wrangler.sha256}`);
