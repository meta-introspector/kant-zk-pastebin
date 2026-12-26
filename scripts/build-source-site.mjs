#!/usr/bin/env node
// build-source-site.mjs — build a static source-code site for kant-pastebin.
//
//   node scripts/build-source-site.mjs --out dist/source-site
//
// Output:
//   index.html                     source browser (files, hashes, CIDs)
//   site.json                      machine-readable file/archive manifest
//   kant-net.js, kantzk.js, ...    relay chat client import closure
//   kant-pastebin-<v>-src.tar.gz   deterministic source archive
//
// The page links every source file to `/ipfs/<cid>` (raw CIDv1/sha2-256), so
// the same bytes are addressed in IPFS. The relay chat panel is hidden until
// the URL supplies an invite (#<invite>), ?invite=<code>, or
// ?relay=<url>&secret=<64 hex> (also accepts ?room=<64 hex> as the secret).

import fs from "node:fs";
import path from "node:path";
import crypto from "node:crypto";
import zlib from "node:zlib";
import { execFileSync } from "node:child_process";

const root = path.resolve(import.meta.dirname, "..");
const args = process.argv.slice(2);
const flag = (name, fallback) => {
  const i = args.indexOf(name);
  return i >= 0 && args[i + 1] ? args[i + 1] : fallback;
};
const has = (name) => args.includes(name);

const repo = path.resolve(flag("--repo", root));
const outDir = path.resolve(flag("--out", path.join(repo, "dist/source-site")));
const publicBase = String(flag("--public-base", "https://ipfs-public.jmikedupont2.workers.dev")).replace(/\/+$/, "");
const reportUrl = flag("--report-url", "");
const releaseUrl = flag("--release-url", "");
const gitUrl = flag("--git-url", "https://github.com/meta-introspector/kant-zk-pastebin");
const gitClone = flag("--git-clone", "https://github.com/meta-introspector/kant-zk-pastebin.git");
const gitBranch = flag("--branch", "buffy/pastebin-long-jobs");
const staticGitClone = publicBase + "/source/git/kant-zk-pastebin";
const wasmCompileUrl = "https://solana.solfunmeme.com/wasm-compile/compile";

function readVersion() {
  const toml = fs.readFileSync(path.join(repo, "Cargo.toml"), "utf8");
  const m = toml.match(/^version\s*=\s*"([^"]+)"/m);
  return m ? m[1] : "0.0.0";
}
function gitCommit() {
  try {
    return execFileSync("git", ["-C", repo, "rev-parse", "--short", "HEAD"], { encoding: "utf8" }).trim();
  } catch {
    return "unknown";
  }
}
const version = flag("--version", readVersion());
const commit = flag("--commit", gitCommit());

const ROOT_DIRS = ["src", "web", "scripts", "docs", "microsites", "static", "cloudflare", ".github"];
const ROOT_FILES = [
  "Cargo.toml", "Cargo.lock", "build.rs", "README.md", "flake.nix", "flake.lock",
  "pipelight.toml", "Makefile", "Dockerfile", "index.html", "package.json",
];
const SKIP_EXT = new Set([
  "wasm", "png", "jpg", "jpeg", "gif", "webp", "ico", "mp4", "webm", "pdf", "zip", "gz",
  "tgz", "xz", "bz2", "tar", "so", "a", "rlib", "dylib", "ttf", "woff", "woff2", "class",
  "jar", "exe", "o", "bin", "d", "pyc", "pyo", "pdb",
]);
const SKIP_DIRS = new Set(["node_modules", ".git", "target", "dist", "build", "spool", "tmp", "__pycache__"]);
const MAX_FILE_BYTES = 1024 * 1024;

const MIME = {
  ".md": "text/markdown",
  ".txt": "text/plain",
  ".rs": "text/rust",
  ".js": "text/javascript",
  ".mjs": "text/javascript",
  ".json": "application/json",
  ".toml": "application/toml",
  ".html": "text/html",
  ".htm": "text/html",
  ".css": "text/css",
  ".sh": "text/x-shellscript",
  ".py": "text/x-python",
  ".yml": "text/yaml",
  ".yaml": "text/yaml",
  ".nix": "text/plain",
  ".svg": "image/svg+xml",
  ".sql": "text/plain",
};
const mimeOf = (rel) => MIME[path.extname(rel).toLowerCase()] ?? "text/plain";

function base32NoPad(bytes) {
  const alphabet = "abcdefghijklmnopqrstuvwxyz234567";
  let bits = 0;
  let value = 0;
  let out = "";
  for (const b of bytes) {
    value = (value << 8) | b;
    bits += 8;
    while (bits >= 5) {
      out += alphabet[(value >>> (bits - 5)) & 31];
      bits -= 5;
    }
  }
  if (bits > 0) out += alphabet[(value << (5 - bits)) & 31];
  return out;
}
/** CIDv1, raw codec (0x55), multihash sha2-256 (0x12 0x20), base32. */
function rawCidV1(bytes) {
  const digest = crypto.createHash("sha256").update(bytes).digest();
  return "b" + base32NoPad(Buffer.concat([Buffer.from([0x01, 0x55, 0x12, 0x20]), digest]));
}
const sha256Hex = (bytes) => crypto.createHash("sha256").update(bytes).digest("hex");

function collect() {
  const paths = [];
  function walk(abs, relDir) {
    const entries = fs.readdirSync(abs, { withFileTypes: true }).sort((a, b) => a.name.localeCompare(b.name));
    for (const e of entries) {
      if (e.name === ".DS_Store") continue;
      const rel = relDir ? `${relDir}/${e.name}` : e.name;
      const full = path.join(abs, e.name);
      if (e.isDirectory()) {
        if (!SKIP_DIRS.has(e.name)) walk(full, rel);
      } else if (e.isFile()) {
        paths.push(rel);
      }
    }
  }
  for (const dir of ROOT_DIRS) {
    const abs = path.join(repo, dir);
    if (fs.existsSync(abs) && fs.statSync(abs).isDirectory()) walk(abs, dir);
  }
  for (const name of ROOT_FILES) {
    if (fs.existsSync(path.join(repo, name))) paths.push(name);
  }
  paths.sort();
  const files = [];
  const skipped = [];
  for (const rel of paths) {
    const abs = path.join(repo, rel);
    const st = fs.statSync(abs);
    const ext = path.extname(rel).slice(1).toLowerCase();
    if (SKIP_EXT.has(ext)) {
      skipped.push(`${rel} (binary .${ext})`);
      continue;
    }
    if (st.size > MAX_FILE_BYTES) {
      skipped.push(`${rel} (${st.size} bytes > ${MAX_FILE_BYTES})`);
      continue;
    }
    const bytes = fs.readFileSync(abs);
    files.push({
      path: rel,
      bytes,
      size: bytes.length,
      sha256: sha256Hex(bytes),
      cid: rawCidV1(bytes),
      mime: mimeOf(rel),
    });
  }
  return { files, skipped };
}

function tarHeader(fullName, size) {
  const h = Buffer.alloc(512, 0);
  let name = fullName;
  let prefix = "";
  if (Buffer.byteLength(name) > 100) {
    // ustar prefix field: split at a slash so name <= 100 and prefix <= 155.
    let cut = -1;
    for (let i = 0; i < fullName.length; i += 1) {
      if (fullName[i] !== "/") continue;
      const pre = fullName.slice(0, i);
      const suf = fullName.slice(i + 1);
      if (Buffer.byteLength(suf) <= 100 && Buffer.byteLength(pre) <= 155) cut = i;
    }
    if (cut < 0) throw new Error(`tar path too long: ${fullName}`);
    prefix = fullName.slice(0, cut);
    name = fullName.slice(cut + 1);
  }
  h.write(name, 0, 100, "utf8");
  if (prefix) h.write(prefix, 345, 155, "utf8");
  h.write("0000644\0", 100, 8, "ascii");
  h.write("0000000\0", 108, 8, "ascii");
  h.write("0000000\0", 116, 8, "ascii");
  h.write(size.toString(8).padStart(11, "0") + "\0", 124, 12, "ascii");
  h.write("00000000000\0", 136, 12, "ascii");
  h.write("        ", 148, 8, "ascii");
  h.write("0", 156, 1, "ascii");
  h.write("ustar\0", 257, 6, "ascii");
  h.write("00", 263, 2, "ascii");
  let sum = 0;
  for (let i = 0; i < 512; i += 1) sum += h[i];
  h.write(sum.toString(8).padStart(6, "0") + "\0 ", 148, 8, "ascii");
  return h;
}
function makeTarGz(files) {
  const chunks = [];
  for (const f of files) {
    chunks.push(tarHeader(`kant-pastebin/${f.path}`, f.size));
    chunks.push(f.bytes);
    const pad = (512 - (f.size % 512)) % 512;
    if (pad) chunks.push(Buffer.alloc(pad, 0));
  }
  chunks.push(Buffer.alloc(1024, 0));
  return zlib.gzipSync(Buffer.concat(chunks), { level: 9 });
}

function outName(rel) {
  return rel.endsWith(".mjs") ? `${rel.slice(0, -4)}.js` : rel;
}
const rewriteImports = (source) =>
  source.replace(/(["'`])\.\/[^"'`]+\.mjs\1/g, (spec) => spec.replace(/\.mjs(["'`])$/, ".js$1"));
function localImports(source) {
  const out = [];
  for (const re of [
    /\bfrom\s+["'`]\.\/([^"'`]+)["'`]/g,
    /\bimport\(\s*["'`]\.\/([^"'`]+)["'`]/g,
  ]) {
    for (const m of source.matchAll(re)) {
      if (!m[1].startsWith("node:") && !m[1].includes("://")) out.push(m[1]);
    }
  }
  return out;
}
function closure(entryRel) {
  const seen = new Set();
  const queue = [entryRel];
  while (queue.length) {
    const rel = queue.shift();
    if (seen.has(rel)) continue;
    const abs = path.join(repo, "web", rel);
    if (!fs.existsSync(abs)) throw new Error(`missing web/${rel}`);
    seen.add(rel);
    if (/\.(m?js)$/.test(rel)) queue.push(...localImports(fs.readFileSync(abs, "utf8")));
  }
  return [...seen].sort();
}

const { files, skipped } = collect();
if (!files.length) {
  console.error("build-source-site: no source files found");
  process.exit(1);
}
const archiveName = `kant-pastebin-${version}-src.tar.gz`;
const archiveBytes = makeTarGz(files);
const archive = {
  name: archiveName,
  bytes: archiveBytes.length,
  sha256: sha256Hex(archiveBytes),
  cid: rawCidV1(archiveBytes),
};
const totalBytes = files.reduce((n, f) => n + f.size, 0);

const site = {
  name: "kant-pastebin",
  version,
  commit,
  generated_at: new Date().toISOString(),
  public_base: publicBase,
  git: { url: gitUrl, clone: gitClone, static_clone: staticGitClone, branch: gitBranch, static_branch: "main" },
  wasm_runtime: "/source/wasm-runtime",
  wasm_tapes: "/source/wasm/tapes.json",
  report_url: reportUrl || null,
  release_url: releaseUrl || null,
  archive,
  files: files.map(({ path: p, size, sha256, cid, mime }) => ({ path: p, bytes: size, sha256, cid, mime })),
  skipped,
};
if (has("--no-generated-at")) delete site.generated_at;

const esc = (s) =>
  String(s ?? "")
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;");

const groups = new Map();
for (const f of files) {
  const key = f.path.includes("/") ? f.path.split("/")[0] + "/" : "(root)";
  if (!groups.has(key)) groups.set(key, []);
  groups.get(key).push(f);
}

const rowsHtml = [...groups.entries()]
  .sort(([a], [b]) => a.localeCompare(b))
  .map(([group, list]) => {
    const rows = list
      .map(
        (f) => `<tr data-path="${esc(f.path.toLowerCase())}">
  <td><button type="button" class="file-link" data-path="${esc(f.path)}" data-cid="${esc(f.cid)}">${esc(f.path)}</button></td>
  <td class="num">${f.size}</td>
  <td><code title="${esc(f.sha256)}">${esc(f.sha256.slice(0, 12))}</code></td>
  <td class="links"><a href="/ipfs/${esc(f.cid)}" target="_blank" rel="noopener">IPFS</a></td>
</tr>`,
      )
      .join("\n");
    return `<details open data-group="${esc(group)}">
<summary>${esc(group)} <span class="meta">(${list.length} files)</span></summary>
<table>
<thead><tr><th>path</th><th class="num">bytes</th><th>sha256</th><th>raw</th></tr></thead>
<tbody>
${rows}
</tbody>
</table>
</details>`;
  })
  .join("\n");

const linkLine = [
  `<a href="${esc(gitUrl)}">git repo</a>`,
  `<a href="/source/git/kant-zk-pastebin">static git</a>`,
  `<a href="/source/wasm-runtime">wasm runtime</a>`,
  `<a href="/source/wasm/tapes.json">wasm tapes</a>`,
  reportUrl ? `<a href="${esc(reportUrl)}">report</a>` : "",
  releaseUrl ? `<a href="${esc(releaseUrl)}">release note</a>` : "",
  `<a href="/source/site.json">site.json</a>`,
  `<a href="/ipfs/${esc(archive.cid)}">source archive (${archive.bytes} bytes)</a>`,
]
  .filter(Boolean)
  .join(" · ");

const html = `<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Kant pastebin — source code</title>
<style>
  :root { color-scheme: dark; --bg:#070b0d; --panel:#0d1417; --line:#1f3438; --ink:#d9f7e6; --dim:#7fa59a; --hi:#6fffe0; --ok:#5dff9a; --warn:#ffd166; --bad:#ff6b7a; }
  * { box-sizing: border-box; }
  body { margin:0 auto; max-width: 74rem; padding: 1.25rem 1rem 4rem; background: var(--bg); color: var(--ink); font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace; line-height: 1.45; }
  header { border-bottom:1px solid var(--line); padding-bottom:1rem; margin-bottom:1rem; }
  h1 { margin:0 0 .3rem; font-size:1.45rem; color:var(--hi); }
  h2 { font-size:1rem; margin:0 0 .55rem; color:var(--hi); }
  a { color:var(--hi); }
  code { overflow-wrap:anywhere; }
  .meta { color:var(--dim); font-size:.8rem; }
  .card { background:var(--panel); border:1px solid var(--line); border-radius:10px; padding:1rem; margin:1rem 0; }
  input, button, select, textarea { font:inherit; color:var(--ink); background:#101b20; border:1px solid var(--line); border-radius:7px; padding:.45rem .6rem; }
  textarea { width:100%; min-height:14rem; resize:vertical; font-size:.82rem; line-height:1.4; }
  button { cursor:pointer; }
  button:hover { border-color:var(--hi); }
  .row { display:flex; gap:.5rem; align-items:center; flex-wrap:wrap; }
  .row > input[type=text], .row > input:not([type]) { flex:1 1 16rem; }
  details { border:1px solid var(--line); border-radius:8px; margin:.6rem 0; background:var(--panel); }
  summary { cursor:pointer; padding:.55rem .75rem; color:var(--hi); font-weight:600; }
  table { width:100%; border-collapse:collapse; font-size:.84rem; }
  th, td { text-align:left; padding:.32rem .55rem; border-top:1px solid var(--line); vertical-align:top; }
  th { color:var(--dim); font-weight:500; }
  td.num, th.num { text-align:right; white-space:nowrap; }
  td.links a { margin-left:.4rem; }
  td.links a:first-child { margin-left:0; }
  .file-link { background:none; border:0; padding:0; color:var(--hi); text-align:left; cursor:pointer; }
  .file-link:hover { text-decoration:underline; }
  pre { white-space:pre-wrap; overflow-wrap:anywhere; background:#060a0c; border:1px solid var(--line); border-radius:8px; padding:.75rem; max-height:70vh; overflow:auto; font-size:.82rem; }
  #messages { min-height:7rem; max-height:45vh; overflow-y:auto; border:1px solid var(--line); border-radius:8px; background:#060a0c; padding:.5rem; white-space:pre-wrap; }
  #messages .empty { color:var(--dim); }
  .msg { padding:.2rem 0; overflow-wrap:anywhere; }
  .msg .who { color:var(--hi); }
  .msg.own .who { color:var(--ok); }
  .msg .seq { color:var(--dim); font-size:.75rem; }
  .ok { color:var(--ok); } .warn { color:var(--warn); } .bad { color:var(--bad); }
  footer { color:var(--dim); font-size:.78rem; margin-top:2rem; border-top:1px solid var(--line); padding-top:.75rem; }
  [hidden] { display:none !important; }
</style>
</head>
<body>
<header>
  <h1>Kant pastebin — source code</h1>
  <div class="meta">version ${esc(version)} · commit ${esc(commit)} · ${files.length} source files · ${totalBytes} bytes</div>
  <div class="meta" style="margin-top:.35rem">${linkLine}</div>
</header>

<main>
  <section class="card">
    <h2>Source files</h2>
    <p class="meta">Every file is served as its raw CIDv1/sha2-256 blob at <code>/ipfs/&lt;cid&gt;</code>. Click a path to read it here, or open the IPFS link for the exact bytes. Archive sha256: <code>${esc(archive.sha256)}</code>.</p>
    <div class="row" style="margin:.6rem 0">
      <input id="filter" type="text" placeholder="filter paths…" autocomplete="off" aria-label="Filter paths">
      <button type="button" id="clear-filter">Clear</button>
    </div>
    ${rowsHtml}
  </section>

  <section class="card" id="viewer-card" hidden>
    <h2 id="viewer-title">File</h2>
    <div class="meta" id="viewer-meta"></div>
    <pre id="viewer"></pre>
  </section>

  <section class="card" id="wasm-tester" hidden>
    <h2>Wasm tester <span class="meta" id="tester-status"></span></h2>
    <p class="meta">This is a Rust file. Edit it, compile to wasm32, then view and trace the wasm in this page. Compile posts this Rust source to the host rustc service (<code>${wasmCompileUrl}</code>); the wasm bytes come back here to be loaded, viewed, and traced.</p>
    <textarea id="rust-editor" rows="16" spellcheck="false" aria-label="Rust source"></textarea>
    <div class="row" style="margin:.6rem 0">
      <button type="button" id="compile-btn">Compile to wasm</button>
      <select id="tester-module" aria-label="Wasm tape module"><option value="">load wasm from tape…</option></select>
      <button type="button" id="tester-load">Load</button>
      <input id="tester-args" type="text" placeholder="export args: 2, 3" style="max-width:14rem" aria-label="Export arguments">
    </div>
    <pre id="tester-compile" hidden></pre>
    <div class="row" id="tester-exports" style="margin:.5rem 0"></div>
    <h3 style="font-size:.9rem; margin:.8rem 0 .4rem; color:var(--hi)">Wasm view</h3>
    <pre id="tester-view">(load a module to view it)</pre>
    <h3 style="font-size:.9rem; margin:.8rem 0 .4rem; color:var(--hi)">Trace</h3>
    <pre id="tester-trace">(call an export to see the trace)</pre>
  </section>

  <section class="card" id="relay-chat" hidden>
    <h2>Relay chat <span class="meta" id="chat-context"></span></h2>
    <p class="meta" id="chat-status">starting the relay chat plugin…</p>
    <div id="messages" aria-live="polite"><div class="empty">(nothing said yet)</div></div>
    <form id="say-form" class="row" style="margin-top:.6rem">
      <input id="say" maxlength="2000" placeholder="say something in this room" autocomplete="off" aria-label="Message">
      <button type="submit" id="send">Send</button>
    </form>
    <div class="row" style="margin-top:.6rem">
      <label for="your-name" class="meta">name</label>
      <input id="your-name" maxlength="64" placeholder="shown beside your messages" autocomplete="off">
      <button type="button" id="copy-invite">Copy invite link</button>
      <a id="full-client" rel="noopener" hidden>Open in loader</a>
    </div>
    <div class="meta" style="margin-top:.5rem">invite link (contains the room key):</div>
    <code id="invite-link" class="meta"></code>
  </section>
</main>

<footer>
  Static source site generated by <code>scripts/build-source-site.mjs</code> from the Kant pastebin repository
  (<a href="${esc(gitUrl)}">${esc(gitUrl)}</a>, <code>git clone ${esc(gitClone)}</code>).
  Clone the hosted static mirror from this site: <code>git clone ${esc(staticGitClone)}</code> (mirror branch <code>main</code>, snapshot of <code>${esc(gitBranch)}</code>).
  The relay chat plugin starts only when this page is opened with an invite in the URL
  (<code>#&lt;invite&gt;</code>, <code>?invite=&lt;code&gt;</code>, or <code>?relay=&lt;url&gt;&amp;secret=&lt;64 hex&gt;</code>).
</footer>

<script type="module">
const $ = (id) => document.getElementById(id);

// ------------------------------------------------------------ file browser
const filter = $("filter");
function applyFilter() {
  const q = filter.value.trim().toLowerCase();
  for (const details of document.querySelectorAll("details[data-group]")) {
    let shown = 0;
    for (const row of details.querySelectorAll("tr[data-path]")) {
      const hit = !q || row.dataset.path.includes(q);
      row.hidden = !hit;
      if (hit) shown += 1;
    }
    details.hidden = q !== "" && shown === 0;
    if (q !== "" && shown > 0) details.open = true;
  }
}
filter.addEventListener("input", applyFilter);
$("clear-filter").onclick = () => { filter.value = ""; applyFilter(); filter.focus(); };

async function showFile(path, cid) {
  const card = $("viewer-card");
  card.hidden = false;
  $("viewer-title").textContent = path;
  $("viewer-meta").textContent = "loading /ipfs/" + cid + " …";
  $("viewer").textContent = "";
  try {
    const res = await fetch("/ipfs/" + cid);
    if (!res.ok) throw new Error("HTTP " + res.status);
    const text = await res.text();
    $("viewer").textContent = text;
    $("viewer-meta").textContent = text.length + " chars · CID " + cid + " · /ipfs/" + cid;
    const tester = $("wasm-tester");
    if (/\.rs$/.test(path)) {
      tester.hidden = false;
      $("rust-editor").value = text;
      testerReset();
      setTesterStatus("ready · " + text.split("\n").length + " lines", "");
    } else {
      tester.hidden = true;
    }
    card.scrollIntoView({ behavior: "smooth", block: "start" });
  } catch (err) {
    $("viewer").textContent = "";
    $("viewer-meta").textContent = "could not load file: " + (err?.message ?? err);
  }
}
for (const btn of document.querySelectorAll(".file-link")) {
  btn.addEventListener("click", () => showFile(btn.dataset.path, btn.dataset.cid));
}

// ---------------------------------------------------------- wasm tester
import { parseWasm, formatWasmInfo, disassemble, createTracer } from "./wasm-view.js";

let testerTracer = null;
let testerTapes = null;

function setTesterStatus(text, cls = "") {
  const el = $("tester-status");
  el.textContent = text ? "· " + text : "";
  el.className = "meta " + cls;
}

function b64ToBytes(b64) {
  const bin = atob(String(b64 || ""));
  const out = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
  return out;
}

async function sha256Hex(bytes) {
  if (globalThis.crypto?.subtle) {
    const d = await crypto.subtle.digest("SHA-256", bytes);
    return Array.from(new Uint8Array(d), (b) => b.toString(16).padStart(2, "0")).join("");
  }
  return "";
}

function testerParseArgs(text) {
  const t = String(text || "").trim();
  if (!t) return [];
  return t.split(",").map((s) => {
    const v = s.trim();
    if (/^[0-9]+n$/.test(v)) return BigInt(v.slice(0, -1));
    if (/^-?[0-9]+$/.test(v)) return parseInt(v, 10);
    if (/^-?[0-9]*\.[0-9]+$/.test(v)) return parseFloat(v);
    throw new Error("bad argument " + JSON.stringify(v));
  });
}

function testerShowTrace() {
  $("tester-trace").textContent = testerTracer ? (testerTracer.traceText() || "(empty)") : "(load a module first)";
}

function testerReset() {
  testerTracer = null;
  $("tester-exports").replaceChildren();
  $("tester-view").textContent = "(load a module to view it)";
  $("tester-trace").textContent = "(call an export to see the trace)";
  $("tester-compile").hidden = true;
  $("tester-compile").textContent = "";
}

async function testerLoadBytes(bytes, label) {
  $("tester-exports").replaceChildren();
  testerTracer = null;
  let info;
  try {
    info = parseWasm(bytes);
  } catch (e) {
    $("tester-view").textContent = "could not parse wasm: " + (e?.message ?? e);
    setTesterStatus("not wasm", "bad");
    return;
  }
  const sha = await sha256Hex(bytes);
  $("tester-view").textContent = label + "\n" + bytes.length + " bytes" + (sha ? " · sha256 " + sha : "") + "\n\n" +
    formatWasmInfo(info) + "\n\n" + disassemble(bytes);
  $("tester-trace").textContent = "(loading tracer…)";
  try {
    testerTracer = await createTracer(bytes);
  } catch (e) {
    $("tester-trace").textContent = "could not instantiate: " + (e?.message ?? e);
    setTesterStatus("load ok, instantiate failed", "warn");
    return;
  }
  for (const [name, val] of Object.entries(testerTracer.exports)) {
    if (typeof val !== "function") continue;
    const btn = document.createElement("button");
    btn.type = "button";
    btn.textContent = name;
    btn.title = "call " + name;
    btn.addEventListener("click", () => {
      try {
        const args = testerParseArgs($("tester-args").value);
        const out = testerTracer.call(name, args);
        setTesterStatus("called " + name + " -> " + String(out), "ok");
      } catch (e) {
        setTesterStatus(name + " failed: " + (e?.message ?? e), "bad");
      }
      testerShowTrace();
    });
    $("tester-exports").appendChild(btn);
  }
  testerShowTrace();
  setTesterStatus("loaded " + label, "ok");
}

async function testerCompile() {
  const code = $("rust-editor").value;
  const btn = $("compile-btn");
  const box = $("tester-compile");
  btn.disabled = true;
  box.hidden = true;
  setTesterStatus("compiling to wasm32…", "warn");
  try {
    const res = await fetch("${wasmCompileUrl}", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ code }),
    });
    let data;
    try { data = await res.json(); } catch { data = { ok: false, error: "HTTP " + res.status }; }
    if (!res.ok || !data.ok) {
      const detail = (data.error || ("HTTP " + res.status)) + (data.stderr ? "\n" + data.stderr : "");
      box.hidden = false;
      box.textContent = detail.trim();
      setTesterStatus("compile failed", "bad");
      return;
    }
    const bytes = b64ToBytes(data.wasm_base64);
    if (data.stderr && data.stderr.trim()) {
      box.hidden = false;
      box.textContent = "rustc warnings:\n" + data.stderr.trim();
    }
    await testerLoadBytes(bytes, "compiled Rust -> wasm32 (cdylib), " + (data.ms ?? "?") + " ms");
  } catch (e) {
    setTesterStatus("compile request failed: " + (e?.message ?? e), "bad");
  } finally {
    btn.disabled = false;
  }
}

async function testerLoadTapes() {
  if (testerTapes) return testerTapes;
  const res = await fetch("./wasm/tapes.json");
  if (!res.ok) throw new Error("HTTP " + res.status);
  const index = await res.json();
  const list = [];
  for (const t of index.tapes || []) {
    const r = await fetch("./wasm/tapes/" + t.id + ".json");
    if (!r.ok) continue;
    const tape = await r.json();
    list.push(tape);
  }
  testerTapes = list;
  const sel = $("tester-module");
  sel.replaceChildren();
  const empty = document.createElement("option");
  empty.value = "";
  empty.textContent = "load wasm from tape…";
  sel.appendChild(empty);
  for (const tape of list) {
    const group = document.createElement("optgroup");
    group.label = tape.id;
    tape.modules.forEach((m, i) => {
      const opt = document.createElement("option");
      opt.value = tape.id + ":" + i;
      opt.textContent = m.name + " (" + m.bytes + " B)";
      group.appendChild(opt);
    });
    sel.appendChild(group);
  }
  return list;
}

$("compile-btn").addEventListener("click", testerCompile);
$("tester-load").addEventListener("click", async () => {
  const value = $("tester-module").value;
  if (!value) return;
  try {
    const list = await testerLoadTapes();
    const [tapeId, idx] = value.split(":");
    const tape = list.find((t) => t.id === tapeId);
    const m = tape && tape.modules[parseInt(idx, 10)];
    if (!m) return;
    setTesterStatus("fetching " + m.name + " …", "warn");
    const res = await fetch("./wasm/" + m.url);
    if (!res.ok) throw new Error("HTTP " + res.status);
    await testerLoadBytes(new Uint8Array(await res.arrayBuffer()), m.name + " (tape " + tapeId + ")");
  } catch (e) {
    setTesterStatus("tape load failed: " + (e?.message ?? e), "bad");
  }
});
testerLoadTapes().catch(() => { /* tape menu stays empty if tapes are absent */ });

// ------------------------------------------------------- relay chat plugin
import { KantNode, RelayClient, copyInvite, parseInviteUrl, pasteInvite, invite, msgText } from "./kant-net.js";

const hexBytes = (hex) => {
  const s = String(hex || "").trim().toLowerCase();
  if (!/^[0-9a-f]{64}$/.test(s)) return null;
  const out = new Uint8Array(32);
  for (let i = 0; i < 32; i += 1) out[i] = parseInt(s.slice(i * 2, i * 2 + 2), 16);
  return Array.from(out);
};
const safeUrl = (u) => (/^https?:\\/\\//i.test(String(u || "")) ? String(u) : "");

function contextInvite() {
  // A fragment invite: loader link or any page link carrying #<kzinvite...>.
  let inv = parseInviteUrl(location.href);
  if (inv) return { inv, source: "fragment", relay: inv.relay || "" };
  const q = new URLSearchParams(location.search);
  const rawInvite = q.get("invite");
  if (rawInvite) {
    inv = pasteInvite(rawInvite) ?? parseInviteUrl(rawInvite) ?? parseInviteUrl(location.origin + location.pathname + "#" + rawInvite);
    if (inv) return { inv, source: "?invite", relay: inv.relay || "" };
  }
  const relay = safeUrl(q.get("relay"));
  const secretHex = q.get("secret") || q.get("room");
  const secret = hexBytes(secretHex);
  if (relay && secret) {
    inv = invite(relay.replace(/\\/+$/, ""), secret, q.get("peer") || "source-site", []);
    return { inv, source: "?relay+secret", relay: relay.replace(/\\/+$/, "") };
  }
  return null;
}

let node = null;
let profileSet = false;

function setChatStatus(text, cls = "") {
  const el = $("chat-status");
  el.textContent = text;
  el.className = "meta " + cls;
}

function renderMessages() {
  const box = $("messages");
  const msgs = node ? node.view() : [];
  const atBottom = box.scrollHeight - box.scrollTop - box.clientHeight < 40;
  box.replaceChildren();
  if (!msgs.length) {
    const empty = document.createElement("div");
    empty.className = "empty";
    empty.textContent = "(nothing said yet)";
    box.appendChild(empty);
    return;
  }
  for (const m of msgs) {
    const row = document.createElement("div");
    row.className = "msg" + (node && m.sender === node.self ? " own" : "");
    const who = document.createElement("span");
    who.className = "who";
    who.textContent = (node ? node.displayName(m.sender) : m.sender) + ": ";
    const seq = document.createElement("span");
    seq.className = "seq";
    seq.textContent = "#" + m.seq + " ";
    const body = document.createElement("span");
    body.textContent = msgText(m);
    row.append(seq, who, body);
    box.appendChild(row);
  }
  if (atBottom) box.scrollTop = box.scrollHeight;
}

function renderInvite() {
  if (!node) return;
  const code = node.inviteText();
  if (!code) return;
  const base = location.href.split("#")[0];
  const link = base + "#" + code;
  $("invite-link").textContent = link;
  const full = $("full-client");
  full.href = "${publicBase}/loader#" + code;
  full.hidden = false;
}

function startChat(ctx) {
  $("relay-chat").hidden = false;
  $("chat-context").textContent = "(" + ctx.source + ")";
  node = new KantNode({ relay: ctx.relay || "", onChange: renderMessages });
  const joined = node.joinInvite(copyInvite(ctx.inv));
  if (!joined) {
    setChatStatus("the URL invite is not valid", "bad");
    return;
  }
  if (safeUrl(ctx.relay) && node.relayBase !== ctx.relay) {
    node.relayBase = ctx.relay;
    node.client = new RelayClient(ctx.relay, { fetchImpl: globalThis.fetch?.bind(globalThis), log: node.log });
  }
  renderInvite();
  renderMessages();
  setChatStatus("joined room " + node.room.slice(0, 12) + "… via " + (node.relayBase || "(no relay)"));
  node.startPolling({ wait: 20, interval: 400, idleMs: 4000, maxIdleMs: 30000 })
    .catch((e) => setChatStatus("chat polling stopped: " + (e?.message ?? e), "bad"));
}

$("copy-invite").onclick = async () => {
  const text = $("invite-link").textContent;
  if (!text) return;
  try {
    await navigator.clipboard.writeText(text);
    $("copy-invite").textContent = "Copied";
    setTimeout(() => { $("copy-invite").textContent = "Copy invite link"; }, 1200);
  } catch {
    $("copy-invite").textContent = "Copy failed";
  }
};

$("say-form").onsubmit = async (e) => {
  e.preventDefault();
  if (!node) return;
  const input = $("say");
  const text = input.value.trim();
  if (!text) return;
  input.value = "";
  $("send").disabled = true;
  try {
    const name = $("your-name").value.trim();
    if (name && !profileSet) {
      await node.setProfile(name);
      profileSet = true;
    }
    await node.say(text);
    renderMessages();
    setChatStatus("sent to room " + node.room.slice(0, 12) + "… via " + (node.relayBase || "(no relay)"));
  } catch (err) {
    setChatStatus("could not send: " + (err?.message ?? err), "bad");
  } finally {
    $("send").disabled = false;
    input.focus();
  }
};

$("say").addEventListener("keydown", (e) => {
  if (e.key === "Enter" && !e.shiftKey) {
    e.preventDefault();
    $("say-form").requestSubmit();
  }
});

const ctx = contextInvite();
if (ctx) startChat(ctx);
</script>
</body>
</html>
`;

fs.rmSync(outDir, { recursive: true, force: true });
fs.mkdirSync(outDir, { recursive: true });
fs.writeFileSync(path.join(outDir, "index.html"), html);
fs.writeFileSync(path.join(outDir, "site.json"), JSON.stringify(site, null, 2) + "\n");
fs.writeFileSync(path.join(outDir, archiveName), archiveBytes);
for (const rel of closure("kant-net.mjs")) {
  const src = fs.readFileSync(path.join(repo, "web", rel), "utf8");
  const dst = path.join(outDir, outName(rel));
  fs.mkdirSync(path.dirname(dst), { recursive: true });
  fs.writeFileSync(dst, /\.(m?js)$/.test(rel) ? rewriteImports(src) : src);
}
// Shared wasm parser/disassembler/tracer and the wasm runtime page.
fs.copyFileSync(path.join(repo, "web/wasm-view.js"), path.join(outDir, "wasm-view.js"));
fs.copyFileSync(path.join(repo, "web/wasm-runtime.html"), path.join(outDir, "wasm-runtime"));

console.log(`built source site: ${path.relative(process.cwd(), outDir)}/`);
console.log(`  version ${version} commit ${commit}`);
console.log(`  files   ${files.length} (${totalBytes} bytes), skipped ${skipped.length}`);
console.log(`  archive ${archiveName} ${archive.bytes} bytes ${archive.cid}`);
