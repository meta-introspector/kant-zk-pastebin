#!/usr/bin/env node
// collect-wasm-tapes.mjs — collect wasm modules on disk into selectable tapes
// for the static source site's wasm runtime (/source/wasm.html).
//
//   node scripts/collect-wasm-tapes.mjs --out dist/source-site/wasm
//
// Output:
//   <out>/modules/<sha256>.wasm     module bytes (content-addressed)
//   <out>/tapes/<tape>.json         one tape: module list + source paths
//   <out>/tapes.json                tape index
//
// Default sources:
//   pastebin-web   web/*.wasm + web/p2p-wasm/*.wasm from this repo
//   zos-vendor     /mnt/data3/zos-vendor-packages/artifacts/*.wasm (the vendor crates)
//   kant-data3     /mnt/data3/kant (bounded walk)
//   kant-data1     /mnt/data1/kant (bounded walk)
// Every module is deduplicated by sha256 across tapes; the first tape wins.

import fs from "node:fs";
import path from "node:path";
import crypto from "node:crypto";
import { spawnSync } from "node:child_process";

const root = path.resolve(import.meta.dirname, "..");
const args = process.argv.slice(2);
const flag = (name, fallback) => {
  const i = args.indexOf(name);
  return i >= 0 && args[i + 1] ? args[i + 1] : fallback;
};
const outDir = path.resolve(flag("--out", path.join(root, "dist/source-site/wasm")));
const repo = path.resolve(flag("--repo", root));
const MAX_BYTES = Number(flag("--max-bytes", String(4 * 1024 * 1024)));
const MAX_PER_TAPE = Number(flag("--max-per-tape", "160"));

const sha256 = (bytes) => crypto.createHash("sha256").update(bytes).digest("hex");
const safeName = (rel) => rel.replace(/[^A-Za-z0-9._-]+/g, "_").replace(/^_+/, "").slice(0, 120);

function findWasm(dir, maxDepth, timeoutMs = 20000) {
  if (!fs.existsSync(dir)) return [];
  const res = spawnSync(
    "find",
    [dir, "-maxdepth", String(maxDepth), "-type", "f", "-name", "*.wasm", "-size", "-" + (MAX_BYTES + 1) + "c", "-print"],
    { encoding: "utf8", timeout: timeoutMs, maxBuffer: 16 * 1024 * 1024 },
  );
  if (res.status !== 0 && !res.stdout) return [];
  return (res.stdout || "").split("\n").filter(Boolean).sort();
}

function pushFile(list, abs, base) {
  try {
    const st = fs.statSync(abs);
    if (!st.isFile() || st.size === 0 || st.size > MAX_BYTES) return;
    list.push({ abs, rel: path.relative(base, abs), size: st.size });
  } catch { /* skip */ }
}

const specs = [
  {
    id: "pastebin-web",
    title: "Kant pastebin web wasm",
    note: "The wasm modules shipped with kant-pastebin in web/ (pastebin core, aristotle, erdfa, Lean kernel, p2p node).",
    collect() {
      const list = [];
      const web = path.join(repo, "web");
      for (const name of ["pastebin_wasm_bg.wasm", "aristotle_wasm_bg.wasm", "erdfa_wasm_bg.wasm", "kant_kernel.wasm", "p2p-wasm/kant_p2p_wasm_bg.wasm"]) {
        pushFile(list, path.join(web, name), repo);
      }
      return list;
    },
  },
  {
    id: "zos-vendor",
    title: "zos vendor crates wasm",
    note: "Wasm builds of the 149 collected Rust vendor crates from /mnt/data3/zos-vendor-packages/artifacts.",
    collect() {
      const dir = "/mnt/data3/zos-vendor-packages/artifacts";
      const list = [];
      for (const abs of findWasm(dir, 1, 10000)) pushFile(list, abs, dir);
      return list;
    },
  },
  {
    id: "kant-data3",
    title: "kant worktrees wasm (data3)",
    note: "Wasm files found under /mnt/data3/kant (worktrees and built pages).",
    collect() {
      const dir = "/mnt/data3/kant";
      const list = [];
      for (const abs of findWasm(dir, 5, 25000)) pushFile(list, abs, dir);
      return list;
    },
  },
  {
    id: "kant-data1",
    title: "kant checkouts wasm (data1)",
    note: "Wasm files found under /mnt/data1/kant (older checkouts).",
    collect() {
      const dir = "/mnt/data1/kant";
      const list = [];
      for (const abs of findWasm(dir, 5, 25000)) pushFile(list, abs, dir);
      return list;
    },
  },
];

fs.rmSync(outDir, { recursive: true, force: true });
fs.mkdirSync(path.join(outDir, "modules"), { recursive: true });
fs.mkdirSync(path.join(outDir, "tapes"), { recursive: true });

const seenSha = new Map();
const indexTapes = [];
let totalBytes = 0;
let totalModules = 0;

for (const spec of specs) {
  const files = spec.collect().slice(0, MAX_PER_TAPE);
  const modules = [];
  for (const f of files) {
    let bytes;
    try { bytes = fs.readFileSync(f.abs); } catch { continue; }
    const sha = sha256(bytes);
    if (seenSha.has(sha)) {
      // Keep the module visible in the later tape too, pointing at the same blob.
      const owner = seenSha.get(sha);
      modules.push({ ...owner, source: owner.source + " (same bytes as " + f.rel + ")" });
      continue;
    }
    const name = safeName(f.rel || path.basename(f.abs));
    const moduleEntry = {
      name,
      sha256: sha,
      bytes: bytes.length,
      url: "modules/" + sha + ".wasm",
      source: f.rel,
    };
    fs.writeFileSync(path.join(outDir, moduleEntry.url), bytes);
    seenSha.set(sha, moduleEntry);
    modules.push(moduleEntry);
    totalBytes += bytes.length;
    totalModules += 1;
  }
  modules.sort((a, b) => a.name.localeCompare(b.name));
  const tape = {
    id: spec.id,
    title: spec.title,
    note: spec.note,
    generated_at: new Date().toISOString(),
    modules,
  };
  fs.writeFileSync(path.join(outDir, "tapes", spec.id + ".json"), JSON.stringify(tape, null, 2) + "\n");
  indexTapes.push({ id: spec.id, title: spec.title, note: spec.note, modules: modules.length, source_files: files.length });
}

const index = {
  name: "kant-pastebin-wasm-tapes",
  generated_at: new Date().toISOString(),
  module_bytes: totalBytes,
  unique_modules: totalModules,
  tapes: indexTapes,
};
fs.writeFileSync(path.join(outDir, "tapes.json"), JSON.stringify(index, null, 2) + "\n");
// The wasm runtime page lives at /source/wasm/ (index.html inside the tape dir).
for (const [src, dst] of [["web/wasm-runtime.html", "index.html"], ["web/wasm-view.js", "wasm-view.js"]]) {
  const from = path.join(repo, src);
  if (fs.existsSync(from)) fs.copyFileSync(from, path.join(outDir, dst));
}
console.log("wasm tapes: " + indexTapes.length + " tapes, " + totalModules + " unique modules, " + totalBytes + " bytes");
for (const t of indexTapes) console.log("  " + t.id + ": " + t.modules + " modules (scanned " + t.source_files + ")");
