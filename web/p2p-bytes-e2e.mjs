#!/usr/bin/env node
// G2 — the browser's bytes are the pastebin's bytes.
//
//   node web/p2p-bytes-e2e.mjs [pageBase] [nodePeerId] [pastebinBase]
//
// 1. A browser publishes a file: the Rust core builds the UnixFS plan, and
//    every block (raw leaves plus the dag-pb root) is pushed to the p2p node
//    over a relay circuit and hash-verified by that node's store.
// 2. The pastebin HTTP API serves *every one of those blocks* back, and the
//    file reassembled from what the pastebin served hashes to the file the
//    browser read. That is the end-to-end claim: the bytes on the pastebin's
//    disk are the bytes the browser had, not a copy we made on the way.
// 3. A second browser fetches the root block over the circuit and the bytes it
//    gets match what the pastebin serves.
//
// Note on step 2: `/ipfs/{cid}` is `ipfs_cat`, a raw block read, so asking it
// for a chunked file's root returns the 300-odd byte dag-pb root, not the file.
// Resolving a DAG over HTTP is a gateway feature the pastebin does not have, so
// this checks the blocks themselves — which is the stronger claim anyway.
//
// Needs Playwright with a Chromium build:
//
//   npm i -D playwright && npx playwright install chromium
//   # or point at an existing install:
//   PLAYWRIGHT_MODULE=/path/to/node_modules/ node web/p2p-bytes-e2e.mjs
//
// Screenshots and report.json land in $OUT (default /tmp/kant-g2-bytes).
import { createRequire } from "node:module";
import { createHash } from "node:crypto";
import fs from "node:fs";

function loadPlaywright() {
  const require = createRequire(import.meta.url);
  const candidates = [
    process.env.PLAYWRIGHT_MODULE,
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
  throw new Error(`playwright not found. Tried:\n  ${tried.join("\n  ")}\nSet PLAYWRIGHT_MODULE or npm i -D playwright.`);
}

const { chromium } = loadPlaywright();
const pageBase = (process.argv[2] || "http://127.0.0.1:8787").replace(/\/$/, "");
const nodePeer = process.argv[3] || process.env.NODE_PEER;
const pastebin = (process.argv[4] || "http://127.0.0.1:8090").replace(/\/$/, "");
if (!nodePeer) throw new Error("pass the node's peer id (or NODE_PEER)");

const out = process.env.OUT || "/tmp/kant-g2-bytes";
fs.rmSync(out, { recursive: true, force: true });
fs.mkdirSync(out, { recursive: true });
const log = [];
const say = (m) => {
  log.push(m);
  console.log(m);
};
const sha = (b) => createHash("sha256").update(b).digest("hex");

// 1.5 MiB, deterministic but not constant. The plan uses 256 KiB blocks, so
// this is six leaves plus a root. PAYLOAD_SEED changes the bytes, so a rerun
// against a store that already holds the last run's blocks cannot pass on those.
const seed = Number(process.env.PAYLOAD_SEED ?? 7);
const payload = Buffer.alloc(1_572_864);
// Hashed blocks, not a repeating byte pattern: a pattern with a period that
// divides 256 KiB makes every leaf the same block, so six pushes become one
// block stored six times and the run proves much less than it looks like.
for (let off = 0; off < payload.length; off += 32) {
  createHash("sha256").update(`g2:${seed}:${off}`).digest().copy(payload, off);
}
const payloadSha = sha(payload);
fs.writeFileSync(`${out}/payload.bin`, payload);

async function open(browser, tag) {
  const ctx = await browser.newContext({ viewport: { width: 1100, height: 1000 } });
  const page = await ctx.newPage();
  page.on("console", (m) => {
    if (m.type() === "error") say(`${tag} console: ${m.text()}`);
  });
  page.on("pageerror", (e) => say(`${tag} pageerror: ${e.message}`));
  await page.goto(`${pageBase}/p2p-wasm.html`, { waitUntil: "domcontentloaded" });
  // RELAY replaces the loopback relay the page ships with. A page served over
  // HTTPS cannot use ws://, so this is how the Cloudflare rung points the
  // browser at the public wss relay.
  if (process.env.RELAY) await page.fill("#relay", process.env.RELAY);
  await page.click("#connect");
  await page.waitForFunction(() => document.getElementById("myid")?.textContent !== "not started", null, {
    timeout: 120000,
  });
  return page;
}

const browser = await chromium.launch({ headless: true });
const result = { ok: false, steps: [], payload_sha256: payloadSha, payload_seed: seed, node_peer: nodePeer, page_base: pageBase, relay: process.env.RELAY || null };
try {
  const page = await open(browser, "P");
  await page.fill("#peer", nodePeer);
  await page.setInputFiles("#pubfile", {
    name: "g2-payload.bin",
    mimeType: "application/octet-stream",
    buffer: payload,
  });
  await page.click("#publish");
  await page.waitForFunction(
    () => /stored at the peer/.test(document.getElementById("pubstatus")?.textContent || ""),
    null,
    { timeout: 180000 },
  );
  const published = await page.textContent("#pubstatus");
  const href = await page.getAttribute("#publink a", "href");
  say(`browser: ${published}`);
  say(`root url: ${href}`);
  const root = href.split("/ipfs/")[1];
  const plan = await page.evaluate(() => window.app?.lastPublish?.plan || null);
  if (!plan) throw new Error("the page did not keep its publish plan");
  result.root = root;
  result.leaves = plan.leaves.length;
  result.steps.push({
    step: "browser published blocks over the circuit",
    ok: Boolean(root) && plan.leaves.length > 0,
  });

  // 2. Every block of that file, served by the pastebin from its own store.
  const assembled = [];
  const leaves = [];
  for (const leaf of plan.leaves) {
    const res = await fetch(`${pastebin}/api/ipfs/block/${leaf.cid}`);
    if (!res.ok) throw new Error(`pastebin answered ${res.status} for leaf ${leaf.cid}`);
    const got = Buffer.from(await res.arrayBuffer());
    const want = payload.subarray(leaf.offset, leaf.offset + leaf.size);
    const same = got.length === want.length && sha(got) === sha(want);
    leaves.push({ cid: leaf.cid, bytes: got.length, ok: same });
    if (!same) throw new Error(`leaf ${leaf.cid} differs from the bytes at ${leaf.offset}`);
    assembled.push(got);
  }
  const file = Buffer.concat(assembled);
  const fileSha = sha(file);
  const identical = file.length === payload.length && fileSha === payloadSha;
  say(`pastebin served ${leaves.length}/${plan.leaves.length} leaf block(s), ${file.length} bytes reassembled`);
  say(identical ? `reassembled sha256 ${fileSha.slice(0, 16)}… matches the browser's file` : "MISMATCH");
  result.steps.push({ step: "pastebin serves every block of the file", ok: identical, reassembled_sha256: fileSha });
  result.leaves_detail = leaves;

  // The root block too: without it the leaves are not a file anybody can name.
  const rootServed = Buffer.from(
    await (await fetch(`${pastebin}/api/ipfs/block/${root}`)).arrayBuffer(),
  );
  const rootSha = await page.evaluate(() => window.app?.lastPublish?.rootSha || null);
  const rootOk = Boolean(rootSha) && sha(rootServed) === rootSha;
  say(`pastebin root block: ${rootServed.length} bytes`);
  result.steps.push({ step: "pastebin serves the root block", ok: rootOk });

  // 3. A second browser reads the root block back over the circuit, not HTTP.
  const second = await open(browser, "Q");
  await second.fill("#peer", nodePeer);
  const back = await second.evaluate(
    async ([cid, peer]) => {
      const bytes = new Uint8Array(await window.app.fetchBlock(cid, peer));
      const digest = await crypto.subtle.digest("SHA-256", bytes);
      return {
        length: bytes.length,
        sha: [...new Uint8Array(digest)].map((b) => b.toString(16).padStart(2, "0")).join(""),
      };
    },
    [root, nodePeer],
  );
  const overCircuit = back.length === rootServed.length && back.sha === sha(rootServed);
  say(`second browser fetched the root block over libp2p: ${back.length} bytes, sha ${back.sha.slice(0, 16)}…`);
  result.steps.push({ step: "second peer read the block over libp2p", ok: overCircuit });

  await page.screenshot({ path: `${out}/publisher.png` });
  await second.screenshot({ path: `${out}/reader.png` });
  result.ok = Boolean(root) && identical && rootOk && overCircuit;
} catch (e) {
  say(`FAILED: ${e.message}`);
  result.error = e.message;
} finally {
  await browser.close();
  result.log = log;
  fs.writeFileSync(`${out}/report.json`, JSON.stringify(result, null, 2));
  console.log(
    `\n${result.ok ? "ok: the browser's bytes are the pastebin's bytes, block for block" : "NOT ok: see report"}`,
  );
  console.log(`report: ${out}/report.json`);
  process.exit(result.ok ? 0 : 1);
}
