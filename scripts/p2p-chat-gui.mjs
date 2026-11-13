#!/usr/bin/env node
// G6 — the chat flow as a GUI proof.
//
//   node scripts/p2p-chat-gui.mjs --node <store peer id> [--base <url>]
//                                 [--pastebin <url>] [--relay <multiaddr>]
//                                 [--out <dir>] [--label local|cf] [--headed]
//
// Two real browsers, no shortcuts through `window.app` for the chat itself:
//
//   A joins (host), A's join link names the room and A's peer id, B joins by
//   opening that link, A says a line, B sees it, B replies, A sees it, A drops
//   a file, the blocks go over the circuit into the store node, the pastebin
//   serves every one of them, and B fetches the root block back over libp2p.
//
// Every step is screenshotted and recorded in `result.json` (the
// `gui2lean4-proof/v1` shape gui2proof reads: `capturedAt`, `checks[]`,
// `artifacts{}`, `summary`). Any failed step exits non-zero — a proof with a
// red step is not a proof.
//
// The bytes are checked block for block, not through `/ipfs/{root}`: that route
// is `ipfs_cat`, a raw block read, so a chunked file's root returns the ~308
// byte dag-pb root rather than the file. Reassembling the file from the leaves
// the pastebin serves is the stronger claim anyway.
//
//   local:  --base http://127.0.0.1:8787 --label local
//   CF:     --base https://<page host> --relay /dns4/<relay host>/tcp/443/tls/ws/p2p/<id> --label cf
//
// Playwright is resolved the way the other checks in this repo resolve it
// (PLAYWRIGHT_MODULE, then the repo's own install, then the gui2proof copy),
// and falls back to a system Chromium when the module and the browser build
// disagree.

import { createRequire } from "node:module";
import { createHash } from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");

function arg(name, fallback = null) {
  const i = process.argv.indexOf(`--${name}`);
  return i >= 0 && process.argv[i + 1] ? process.argv[i + 1] : fallback;
}

const headed = process.argv.includes("--headed");
const base = (arg("base", process.env.PAGE_BASE ?? "http://127.0.0.1:8787")).replace(/\/+$/, "");
const pastebin = (arg("pastebin", process.env.PASTEBIN ?? "http://127.0.0.1:8090")).replace(/\/+$/, "");
const relay = arg("relay", process.env.RELAY ?? null);
const nodePeer = arg("node", process.env.NODE_PEER ?? null);
const label = arg("label", /127\.0\.0\.1|localhost|\[::1\]/.test(base) ? "local" : "cf");
const run = new Date().toISOString().replace(/[:.]/g, "-");
const out = path.resolve(arg("out", path.join(root, "data", "gui2proof", `p2p-chat-${label}`)));

if (!nodePeer) {
  console.error("usage: node scripts/p2p-chat-gui.mjs --node <store peer id> [--base url] [--relay multiaddr]");
  process.exit(2);
}

function loadPlaywright() {
  const require = createRequire(import.meta.url);
  const candidates = [
    process.env.PLAYWRIGHT_MODULE,
    path.join(root, "node_modules", "playwright"),
    "playwright",
    "/home/mdupont/.vibe/worktrees/arist-search-feat/gui2lean4/node_modules/playwright",
  ].filter(Boolean);
  const tried = [];
  for (const c of candidates) {
    try {
      return require(c);
    } catch (e) {
      tried.push(`${c} (${e.code || e.message})`);
    }
  }
  throw new Error(`playwright not found. Tried:\n  ${tried.join("\n  ")}\nSet PLAYWRIGHT_MODULE.`);
}

const { chromium } = loadPlaywright();

async function launch() {
  const system = ["/snap/bin/chromium", "/usr/bin/chromium", "/usr/bin/chromium-browser"].find((p) => fs.existsSync(p));
  const opts = { headless: !headed };
  if (process.env.PLAYWRIGHT_CHROMIUM) opts.executablePath = process.env.PLAYWRIGHT_CHROMIUM;
  try {
    return await chromium.launch(opts);
  } catch (e) {
    if (!system) throw e;
    say(`bundled chromium unavailable (${String(e).split("\n")[0]}); using ${system}`);
    return chromium.launch({ ...opts, executablePath: system });
  }
}

fs.rmSync(out, { recursive: true, force: true });
fs.mkdirSync(out, { recursive: true });

const log = [];
const say = (m) => {
  log.push(m);
  console.log(m);
};
const sha = (b) => createHash("sha256").update(b).digest("hex");
const errText = (e) => (e && e.message ? e.message : String(e));

// A deterministic payload whose leaves are all distinct: hashed 32-byte words,
// because a repeating pattern with a period dividing the 256 KiB block size
// makes every leaf the same block, and six pushes of one block prove little.
// The seed moves every run so a store that still holds the last run's blocks
// cannot make this pass.
const seed = Number(process.env.PAYLOAD_SEED ?? Date.now() % 1_000_000);
const payload = Buffer.alloc(1_572_864);
for (let off = 0; off < payload.length; off += 32) {
  createHash("sha256").update(`gui:${seed}:${off}`).digest().copy(payload, off);
}
const payloadSha = sha(payload);
fs.writeFileSync(path.join(out, "payload.bin"), payload);

const room = `gui2proof-${seed}`;
const checks = [];
const artifacts = {};

async function openContext(browser, tag) {
  const ctx = await browser.newContext({ viewport: { width: 1100, height: 1000 } });
  const page = await ctx.newPage();
  // A console error is a failure: the proof is of a page that works, not of a
  // page that recovers from its own errors.
  page.on("console", (m) => {
    if (m.type() === "error") page.__errors.push(m.text());
  });
  page.on("pageerror", (e) => page.__errors.push(e.message));
  page.__errors = [];
  page.__tag = tag;
  return page;
}

async function shot(page, name) {
  const file = `${String(checks.length).padStart(2, "0")}-${name}-${page.__tag}.png`;
  const p = path.join(out, file);
  await page.screenshot({ path: p });
  artifacts[file] = { sha256: sha(fs.readFileSync(p)), bytes: fs.statSync(p).size };
  return file;
}

async function step(name, fn) {
  const started = Date.now();
  try {
    const detail = await fn();
    checks.push({ name, ok: true, detail: detail ?? null, ms: Date.now() - started });
    say(`PASS  ${name}${detail ? ` — ${detail}` : ""}`);
    return detail;
  } catch (e) {
    checks.push({ name, ok: false, detail: errText(e), ms: Date.now() - started });
    say(`FAIL  ${name} — ${errText(e)}`);
    throw e;
  }
}

const startedAt = new Date().toISOString();
let browser = null;
let hostId = null;
let clientId = null;
const result = {
  schema: "gui2lean4-proof/v1",
  variant: "p2p-chat",
  run,
  capturedAt: startedAt,
  url: `${base}/p2p-wasm.html`,
  mode: headed ? "headed" : "headless",
  label,
  relay: relay ?? "(page default)",
  node_peer: nodePeer,
  pastebin,
  room,
  payload_seed: seed,
  payload_sha256: payloadSha,
  checks,
};

try {
  browser = await launch();
  const a = await openContext(browser, "A");
  const b = await openContext(browser, "B");

  await step("A loads the chat page", async () => {
    await a.goto(`${base}/p2p-wasm.html`, { waitUntil: "domcontentloaded", timeout: 120000 });
    if (relay) await a.fill("#relay", relay);
    await a.fill("#room", room);
    await a.waitForFunction(
      () => /wasm ready|wasm failed/.test(document.getElementById("status")?.textContent || ""),
      null,
      { timeout: 180000 },
    );
    const status = await a.textContent("#status");
    if (!/wasm ready/.test(status)) throw new Error(status);
    await shot(a, "loads");
    return status.trim();
  });

  hostId = await step("A joins the room", async () => {
    await a.click("#connect");
    await a.waitForFunction(
      () => {
        const id = document.getElementById("myid")?.textContent || "";
        return id && id !== "not started";
      },
      null,
      { timeout: 180000 },
    );
    // The circuit is what makes A reachable at all: a wasm node cannot listen.
    await a.waitForFunction(
      () => (document.getElementById("mycircuit")?.textContent || "—") !== "—",
      null,
      { timeout: 180000 },
    );
    await shot(a, "joins");
    return (await a.textContent("#myid")).trim();
  });

  const joinHref = await step("A's join link carries the room and A's peer id", async () => {
    await a.waitForSelector("#joinlink a", { timeout: 30000 });
    const href = await a.getAttribute("#joinlink a", "href");
    const u = new URL(href);
    const got = { room: u.searchParams.get("room"), peer: u.searchParams.get("peer"), relay: u.searchParams.get("relay") };
    if (got.room !== room) throw new Error(`link room ${got.room} != ${room}`);
    if (got.peer !== hostId) throw new Error(`link peer ${got.peer} != ${hostId}`);
    if (relay && got.relay !== relay) throw new Error(`link relay ${got.relay} != ${relay}`);
    await shot(a, "join-link");
    return href;
  });

  clientId = await step("B joins by opening that link", async () => {
    await b.goto(joinHref, { waitUntil: "domcontentloaded", timeout: 120000 });
    await b.waitForFunction(
      () => /wasm ready|wasm failed/.test(document.getElementById("status")?.textContent || ""),
      null,
      { timeout: 180000 },
    );
    // The link, not the harness, has to have filled these in.
    const peer = await b.inputValue("#peer");
    const gotRoom = await b.inputValue("#room");
    if (peer !== hostId) throw new Error(`#peer was ${peer}, not the host ${hostId}`);
    if (gotRoom !== room) throw new Error(`#room was ${gotRoom}, not ${room}`);
    await b.click("#connect");
    await b.waitForFunction(
      () => {
        const id = document.getElementById("myid")?.textContent || "";
        return id && id !== "not started";
      },
      null,
      { timeout: 180000 },
    );
    await b.waitForFunction(
      () => (document.getElementById("mycircuit")?.textContent || "—") !== "—",
      null,
      { timeout: 180000 },
    );
    await shot(b, "joined-by-link");
    const id = (await b.textContent("#myid")).trim();
    if (id === hostId) throw new Error("B got the host's identity, so the seed was reused");
    return id;
  });

  const lineA = `hello from A ${seed}`;
  await step("A says a line", async () => {
    await a.fill("#say", lineA);
    await a.click("#send");
    await a.waitForFunction(
      () => /stored locally|delivered to|send failed/.test(document.getElementById("sendstatus")?.textContent || ""),
      null,
      { timeout: 60000 },
    );
    const status = (await a.textContent("#sendstatus")).trim();
    if (/send failed/.test(status)) throw new Error(status);
    await shot(a, "says");
    return status;
  });

  await step("B sees A's line", async () => {
    await b.waitForFunction(
      (t) => (document.getElementById("chat")?.textContent || "").includes(t),
      lineA,
      { timeout: 90000 },
    );
    await shot(b, "sees-a");
    return `"${lineA}" in B's chat`;
  });

  const lineB = `hello from B ${seed}`;
  await step("B replies", async () => {
    await b.fill("#say", lineB);
    await b.click("#send");
    await b.waitForFunction(
      () => /delivered to|send failed/.test(document.getElementById("sendstatus")?.textContent || ""),
      null,
      { timeout: 60000 },
    );
    const status = (await b.textContent("#sendstatus")).trim();
    if (/send failed/.test(status)) throw new Error(status);
    await shot(b, "replies");
    return status;
  });

  await step("A sees B's reply", async () => {
    await a.waitForFunction(
      (t) => (document.getElementById("chat")?.textContent || "").includes(t),
      lineB,
      { timeout: 90000 },
    );
    await shot(a, "sees-b");
    return `"${lineB}" in A's chat`;
  });

  let rootCid = null;
  let plan = null;
  await step("A publishes a file into the store node's store", async () => {
    // `publish` pushes to the node named in #peer, and A has been the room's
    // host so far (empty #peer), so this is where the store node is named.
    await a.fill("#peer", nodePeer);
    await a.fill("#pastebin", pastebin);
    await a.setInputFiles("#pubfile", {
      name: "gui2proof-payload.bin",
      mimeType: "application/octet-stream",
      buffer: payload,
    });
    await a.click("#publish");
    await a.waitForFunction(
      () => /stored at the peer|publish failed/.test(document.getElementById("pubstatus")?.textContent || ""),
      null,
      { timeout: 300000 },
    );
    const status = (await a.textContent("#pubstatus")).trim();
    if (/publish failed/.test(status)) throw new Error(status);
    const href = await a.getAttribute("#publink a", "href");
    rootCid = href.split("/ipfs/")[1];
    plan = await a.evaluate(() => window.app?.lastPublish?.plan ?? null);
    if (!rootCid || !plan) throw new Error(`no root/plan from the page (href ${href})`);
    await shot(a, "publishes");
    return `${plan.leaves.length} leaf block(s), root ${rootCid.slice(0, 16)}…`;
  });

  let rootServed = null;
  await step("the pastebin serves every block of that file", async () => {
    const assembled = [];
    for (const leaf of plan.leaves) {
      const res = await fetch(`${pastebin}/api/ipfs/block/${leaf.cid}`);
      if (!res.ok) throw new Error(`pastebin answered ${res.status} for leaf ${leaf.cid}`);
      const got = Buffer.from(await res.arrayBuffer());
      const want = payload.subarray(leaf.offset, leaf.offset + leaf.size);
      if (got.length !== want.length || sha(got) !== sha(want)) {
        throw new Error(`leaf ${leaf.cid} is not the bytes at offset ${leaf.offset}`);
      }
      assembled.push(got);
    }
    const file = Buffer.concat(assembled);
    if (file.length !== payload.length || sha(file) !== payloadSha) {
      throw new Error(`reassembled ${file.length} bytes sha ${sha(file).slice(0, 16)}… != the page's file`);
    }
    const res = await fetch(`${pastebin}/api/ipfs/block/${rootCid}`);
    if (!res.ok) throw new Error(`pastebin answered ${res.status} for the root`);
    rootServed = Buffer.from(await res.arrayBuffer());
    const rootSha = await a.evaluate(() => window.app?.lastPublish?.rootSha ?? null);
    if (!rootSha || sha(rootServed) !== rootSha) throw new Error("the root block the pastebin serves is not the one the page built");
    return `${plan.leaves.length}/${plan.leaves.length} leaves + root (${rootServed.length} B), ${file.length} bytes, sha ${sha(file).slice(0, 16)}…`;
  });

  await step("B fetches the root block over the circuit", async () => {
    await b.fill("#peer", nodePeer);
    const back = await b.evaluate(
      async ([cid, peer]) => {
        const bytes = new Uint8Array(await window.app.fetchBlock(cid, peer));
        const digest = await crypto.subtle.digest("SHA-256", bytes);
        return {
          length: bytes.length,
          sha: [...new Uint8Array(digest)].map((x) => x.toString(16).padStart(2, "0")).join(""),
        };
      },
      [rootCid, nodePeer],
    );
    if (back.length !== rootServed.length || back.sha !== sha(rootServed)) {
      throw new Error(`B got ${back.length} B sha ${back.sha.slice(0, 16)}…, the pastebin serves ${rootServed.length} B`);
    }
    await shot(b, "fetches-root");
    return `${back.length} B over libp2p, sha ${back.sha.slice(0, 16)}… matches the pastebin`;
  });

  for (const page of [a, b]) {
    if (page.__errors.length) throw new Error(`${page.__tag} reported: ${page.__errors.join(" | ")}`);
  }
} catch (e) {
  result.error = errText(e);
} finally {
  if (browser) await browser.close();
}

result.finishedAt = new Date().toISOString();
result.host_peer = hostId;
result.client_peer = clientId;
const passed = checks.filter((c) => c.ok).length;
const allPassed = checks.length > 0 && passed === checks.length && !result.error;
result.artifacts = artifacts;
result.summary = { passed, total: checks.length, allPassed };
result.ok = allPassed;
result.log = log;

const resultPath = path.join(out, "result.json");
fs.writeFileSync(resultPath, JSON.stringify(result, null, 2));
console.log(`\n${allPassed ? "ok: chat and bytes, GUI to pastebin" : "NOT ok: see result.json"}`);
console.log(`result: ${resultPath}`);
process.exit(allPassed ? 0 : 1);
