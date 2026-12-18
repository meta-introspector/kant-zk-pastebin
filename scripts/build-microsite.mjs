#!/usr/bin/env node
// build-microsite.mjs — turn one public content spec into a self-contained
// microsite directory.
//
//   node scripts/build-microsite.mjs --all --out dist/microsite
//   node scripts/build-microsite.mjs --spec microsites/test.json --out dist/microsite
//
// Each output directory contains:
//
//   index.html                       web/microsite.html with the config inlined
//   manifest.json                    public facts (no secret beyond the invite)
//   kant-net.js, kantzk.js, ...      the page's whole import closure
//   pastebin_wasm.js / _bg.wasm      the Rust client core the page verifies with
//
// Source `.mjs` modules are emitted as `.js` ES modules so a plain static
// nginx (whose mime.types often maps js but not mjs) serves them with the
// JavaScript content type browsers require for module scripts.
//
// The room invite is derived from the spec's `secret` and `relay`, so the
// same room works from the Rust server, GitHub Pages, or the Cloudflare
// Worker without rewriting the page by hand.

import fs from "node:fs";
import path from "node:path";
import { pathToFileURL } from "node:url";

const root = path.resolve(import.meta.dirname, "..");
const webDir = path.join(root, "web");

const args = process.argv.slice(2);
const flag = (name) => {
  const i = args.indexOf(name);
  return i >= 0 ? args[i + 1] : undefined;
};
const has = (name) => args.includes(name);

const web = path.resolve(flag("--web") ?? webDir);
const outRoot = path.resolve(root, flag("--out") ?? "dist/microsite");
const specArg = flag("--spec");
const all = has("--all") || !specArg;

// Load the browser modules in Node so the generator and page use one codec.
const N = await import(pathToFileURL(path.join(web, "kant-net.mjs")).href);
const I = await import(pathToFileURL(path.join(web, "kant-ipfs.mjs")).href);

const hexBytes = (hex) => {
  const s = String(hex).trim().toLowerCase();
  if (!/^[0-9a-f]{64}$/.test(s)) throw new Error("secret must be 64 hex characters (32 bytes)");
  const out = new Uint8Array(32);
  for (let i = 0; i < 32; i += 1) out[i] = parseInt(s.slice(i * 2, i * 2 + 2), 16);
  return Array.from(out);
};

/** The filename a web/ source file gets in the built bundle. */
const outName = (rel) => (rel.endsWith(".mjs") ? `${rel.slice(0, -4)}.js` : rel);

/** Rewrite local module specifiers from .mjs to the emitted .js names. */
const rewriteImports = (source) =>
  source.replace(/(["'`])\.\/[^"'`]+\.mjs\1/g, (spec) =>
    spec.replace(/\.mjs(["'`])$/, ".js$1"));

/** Local `./x` specifiers, static or dynamic, ignoring node: and URLs. */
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

function closure(entrySource) {
  const seen = new Set();
  const queue = localImports(entrySource);
  const runtime = ["pastebin_wasm_bg.wasm", "kant-logo.svg"];
  for (const rel of runtime) queue.push(rel);
  while (queue.length) {
    const rel = queue.shift();
    if (seen.has(rel)) continue;
    const abs = path.join(web, rel);
    if (!fs.existsSync(abs)) {
      if (runtime.includes(rel)) continue;
      throw new Error(`import closure references missing web/${rel}`);
    }
    seen.add(rel);
    if (/\.(m?js)$/.test(rel)) queue.push(...localImports(fs.readFileSync(abs, "utf8")));
  }
  return [...seen].sort();
}

function buildConfig(spec, contentCid) {
  const slug = String(spec.slug ?? "").trim();
  if (!/^[a-z0-9][a-z0-9-]*$/.test(slug)) throw new Error(`invalid slug: ${slug || "(empty)"}`);
  const title = String(spec.title ?? slug).trim();
  const content = String(spec.content ?? "");
  if (!content) throw new Error(`${slug}: content is empty`);
  const relay = String(spec.relay ?? "").trim().replace(/\/+$/, "");
  if (!/^https?:\/\//i.test(relay)) throw new Error(`${slug}: relay must be an http(s) URL`);

  let inv = null;
  if (spec.invite) inv = N.parseInviteUrl(spec.invite) ?? N.pasteInvite(spec.invite);
  else if (spec.secret) inv = N.invite(relay, hexBytes(spec.secret), String(spec.peer ?? "kant-microsite"), []);
  if (!inv) throw new Error(`${slug}: needs an invite or a 32-byte secret`);
  // Normalise the relay to the one this deployment should use. The room
  // depends only on the secret, so replacing a dead relay in an old invite
  // keeps the same room.
  inv = N.invite(relay, inv.secret, inv.peer, inv.addrs ?? []);
  const room = N.inviteRoom(inv);
  if (spec.room && spec.room !== room) {
    throw new Error(`${slug}: secret derives room ${room}, not the declared ${spec.room}`);
  }
  const cipherCid = String(spec.cipherCid ?? "").trim();
  const ipfsUrl = String(
    spec.ipfsUrl ?? (cipherCid && spec.ipfsBase ? `${String(spec.ipfsBase).replace(/\/+$/, "")}/${cipherCid}` : ""),
  ).trim();
  if (ipfsUrl && !/^https?:\/\//i.test(ipfsUrl)) throw new Error(`${slug}: ipfsUrl must be http(s)`);
  const sourcePaste = String(spec.sourcePaste ?? "").trim();
  if (sourcePaste && !/^https?:\/\//i.test(sourcePaste)) throw new Error(`${slug}: sourcePaste must be http(s)`);
  const fullClient = String(spec.fullClient ?? "").trim();
  if (fullClient && !/^https?:\/\//i.test(fullClient)) throw new Error(`${slug}: fullClient must be http(s)`);

  // Public invite limits: a use count and/or an expiry. The Rust microsite
  // server reads both from manifest.json and refuses the page after the
  // limit; the page itself checks the expiry before it starts chat.
  let inviteMaxUses = 0;
  if (spec.inviteMaxUses !== undefined && spec.inviteMaxUses !== null && spec.inviteMaxUses !== "") {
    inviteMaxUses = Number(spec.inviteMaxUses);
    if (!Number.isInteger(inviteMaxUses) || inviteMaxUses < 0) {
      throw new Error(`${slug}: inviteMaxUses must be a non-negative integer`);
    }
  }
  let inviteExpires = "";
  let inviteExpiresUnix = 0;
  if (spec.inviteExpires !== undefined && spec.inviteExpires !== null && String(spec.inviteExpires).trim() !== "") {
    const ms = Date.parse(String(spec.inviteExpires));
    if (!Number.isFinite(ms)) throw new Error(`${slug}: inviteExpires is not a date`);
    inviteExpires = new Date(ms).toISOString();
    inviteExpiresUnix = Math.floor(ms / 1000);
  }
  const attachments = [];
  if (spec.attachments !== undefined && spec.attachments !== null) {
    if (!Array.isArray(spec.attachments)) throw new Error(`${slug}: attachments must be a list`);
    for (const a of spec.attachments) {
      const label = String(a?.label ?? "").trim();
      const url = String(a?.url ?? "").trim();
      if (!label || !/^https?:\/\//i.test(url)) {
        throw new Error(`${slug}: every attachment needs a label and an http(s) url`);
      }
      attachments.push({ label, url, kind: String(a?.kind ?? "").trim() });
    }
  }
  const tilesBase = String(spec.tilesBase ?? "").trim();
  if (tilesBase && !/^https?:\/\//i.test(tilesBase)) throw new Error(`${slug}: tilesBase must be http(s)`);

  const cfg = {
    slug,
    title,
    summary: String(spec.summary ?? "").trim(),
    content,
    contentCid,
    cipherCid,
    ipfsUrl,
    sourcePaste,
    roomPost: String(spec.roomPost ?? "").trim(),
    relay,
    room,
    invite: N.copyInvite(inv),
    fullClient,
    inviteMaxUses,
    inviteExpires,
    inviteExpiresUnix,
    attachments,
    tilesBase,
  };
  // A bootstrapped version names its number and the version it came from.
  if (Number.isInteger(spec.version)) cfg.version = spec.version;
  if (typeof spec.previous === "string" && spec.previous.trim()) cfg.previous = spec.previous.trim();
  return cfg;
}

async function buildOne(specPath) {
  const spec = JSON.parse(fs.readFileSync(specPath, "utf8"));
  const contentCid = await I.cidOf(new TextEncoder().encode(String(spec.content ?? "")));
  if (spec.contentCid && spec.contentCid !== contentCid) {
    throw new Error(`${spec.slug}: contentCid ${spec.contentCid} does not match content (${contentCid})`);
  }
  const cfg = buildConfig(spec, contentCid);

  const template = fs.readFileSync(path.join(web, "microsite.html"), "utf8");
  if (!template.includes("__KANT_MICROSITE_CONFIG__")) {
    throw new Error("web/microsite.html has no __KANT_MICROSITE_CONFIG__ placeholder");
  }
  // `<` is escaped so the embedded JSON can never close the script element.
  const json = JSON.stringify(cfg).replace(/</g, "\\u003c").replace(/>/g, "\\u003e").replace(/&/g, "\\u0026");
  const html = rewriteImports(template.replace("__KANT_MICROSITE_CONFIG__", json));

  const outDir = path.join(outRoot, cfg.slug);
  fs.rmSync(outDir, { recursive: true, force: true });
  fs.mkdirSync(outDir, { recursive: true });
  fs.writeFileSync(path.join(outDir, "index.html"), html);

  const files = closure(template);
  const emitted = files.map(outName);
  for (const rel of files) {
    const src = path.join(web, rel);
    const dst = path.join(outDir, outName(rel));
    fs.mkdirSync(path.dirname(dst), { recursive: true });
    if (/\.(m?js)$/.test(rel)) {
      fs.writeFileSync(dst, rewriteImports(fs.readFileSync(src, "utf8")));
    } else {
      fs.copyFileSync(src, dst);
    }
  }

  const manifest = {
    slug: cfg.slug,
    title: cfg.title,
    summary: cfg.summary,
    room: cfg.room,
    relay: cfg.relay,
    roomPost: cfg.roomPost,
    contentCid: cfg.contentCid,
    cipherCid: cfg.cipherCid,
    ipfsUrl: cfg.ipfsUrl,
    sourcePaste: cfg.sourcePaste,
    inviteMaxUses: cfg.inviteMaxUses,
    inviteExpires: cfg.inviteExpires,
    inviteExpiresUnix: cfg.inviteExpiresUnix,
    attachments: cfg.attachments,
    tilesBase: cfg.tilesBase,
    ...(cfg.version !== undefined ? { version: cfg.version } : {}),
    ...(cfg.previous !== undefined ? { previous: cfg.previous } : {}),
    generatedBy: "scripts/build-microsite.mjs",
    files: ["index.html", "manifest.json", ...emitted],
  };
  fs.writeFileSync(path.join(outDir, "manifest.json"), JSON.stringify(manifest, null, 2) + "\n");
  return { cfg, outDir, files: emitted };
}

let specs;
if (all) {
  const specDir = path.join(root, "microsites");
  specs = fs.readdirSync(specDir).filter((f) => f.endsWith(".json")).sort().map((f) => path.join(specDir, f));
  if (!specs.length) throw new Error("no microsites/*.json specs found");
} else {
  specs = [path.resolve(root, specArg)];
}

fs.mkdirSync(outRoot, { recursive: true });
let count = 0;
for (const specPath of specs) {
  const { cfg, outDir, files } = await buildOne(specPath);
  count += 1;
  console.log(`built ${cfg.slug}: ${path.relative(root, outDir)}/`);
  console.log(`  room   ${cfg.room}`);
  console.log(`  relay  ${cfg.relay}`);
  console.log(`  content CID ${cfg.contentCid}`);
  console.log(`  closure ${files.length} file(s)`);
}
console.log(`microsites built: ${count} -> ${path.relative(root, outRoot)}/`);
