#!/usr/bin/env node
// G1 — two independent browsers chat through the Rust node compiled to wasm,
// over a relay circuit. No HTTP room endpoint is involved:
//
//   browser tab → libp2p websocket → relay circuit → other browser tab
//
//   node web/p2p-wasm-e2e.mjs [baseUrl]
//
// A hosts the room (its own mailbox, read locally), B is a client that posts to
// A and polls A. Needs Playwright with a Chromium build:
//
//   npm i -D playwright && npx playwright install chromium
//   # or point at an existing install:
//   PLAYWRIGHT_MODULE=/path/to/node_modules/ node web/p2p-wasm-e2e.mjs
//
// Screenshots and report.json land in $OUT (default /tmp/kant-wasm-e2e).
import { createRequire } from "node:module";
import fs from "node:fs";

function loadPlaywright() {
  const require = createRequire(import.meta.url);
  // Absolute entries name the package directory itself (its package.json "main"
  // is what resolves), because a bare directory path is not a module.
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

const base = (process.argv[2] || "http://127.0.0.1:8787").replace(/\/$/, "");
const url = `${base}/p2p-wasm.html`;
const out = process.env.OUT || "/tmp/kant-wasm-e2e";
const lineA = `hello from A ${Date.now()}`;
const lineB = `and hello back from B ${Date.now()}`;
fs.rmSync(out, { recursive: true, force: true });
fs.mkdirSync(out, { recursive: true });

const log = [];
const say = (m) => { log.push(m); console.log(m); };

async function open(browser, tag) {
  const ctx = await browser.newContext({ viewport: { width: 1100, height: 900 } });
  const page = await ctx.newPage();
  page.on("console", (m) => { if (m.type() === "error") say(`${tag} console: ${m.text()}`); });
  page.on("pageerror", (e) => say(`${tag} pageerror: ${e.message}`));
  await page.goto(url, { waitUntil: "domcontentloaded" });
  await page.click("#connect");
  // Node start waits for a real circuit reservation, so allow a generous window.
  await page.waitForFunction(
    () => document.getElementById("myid")?.textContent !== "not started",
    null,
    { timeout: 120000 },
  );
  const id = (await page.textContent("#myid")).trim();
  const circuit = (await page.textContent("#mycircuit")).trim();
  if (!id.startsWith("12D3") && !id.startsWith("Qm")) throw new Error(`${tag}: not a peer id: ${id}`);
  if (!circuit.includes("p2p-circuit")) throw new Error(`${tag}: no circuit address: ${circuit}`);
  say(`${tag} node up: ${id.slice(0, 12)}…`);
  return { ctx, page, id, circuit };
}

async function waitForChat(page, needle, tag) {
  try {
    await page.waitForFunction((n) => document.querySelector("#chat")?.innerText.includes(n), needle, { timeout: 30000 });
    return true;
  } catch {
    await page.screenshot({ path: `${out}/${tag}-miss.png` });
    say(`${tag} did NOT see "${needle}"; chat: ${JSON.stringify((await page.innerText("#chat")).slice(0, 300))}`);
    return false;
  }
}

const browser = await chromium.launch({ headless: true });
const result = { url, ok: false, steps: [] };
try {
  const A = await open(browser, "A");
  const B = await open(browser, "B");
  result.peers = { A: A.id, B: B.id, A_circuit: A.circuit };

  // B is a client of A: every post and poll is a libp2p request on the circuit.
  await B.page.fill("#peer", A.id);
  say(`B will talk to A (${A.id.slice(0, 12)}…)`);

  // A hosts, so its line goes into its own mailbox and B reads it remotely.
  await A.page.fill("#say", lineA);
  await A.page.click("#send");
  await A.page.waitForFunction(
    () => document.querySelector("#sendstatus")?.textContent.includes("stored locally"),
    null,
    { timeout: 20000 },
  );
  say("A stored its line in its own mailbox");
  const bSeesA = await waitForChat(B.page, lineA, "B");
  say(bSeesA ? "B read A's line over the circuit" : "B did not read A's line");
  result.steps.push({ step: "A -> B over circuit", ok: bSeesA });

  // B posts into A's room over the circuit; A reads it from its own mailbox.
  await B.page.fill("#say", lineB);
  await B.page.click("#send");
  await B.page.waitForFunction(
    () => /delivered to/.test(document.querySelector("#sendstatus")?.textContent || ""),
    null,
    { timeout: 30000 },
  );
  say("B posted into A's room");
  const aSeesB = await waitForChat(A.page, lineB, "A");
  say(aSeesB ? "A read B's line from its own mailbox" : "A did not read B's line");
  result.steps.push({ step: "B -> A over circuit", ok: aSeesB });

  for (const [tag, p] of [["A", A.page], ["B", B.page]]) {
    await p.evaluate(() => window.scrollTo(0, 0));
    await p.locator("#chat").screenshot({ path: `${out}/${tag}-chat.png` });
    await p.screenshot({ path: `${out}/${tag}.png` });
  }
  result.chat = { A: await A.page.innerText("#chat"), B: await B.page.innerText("#chat") };
  result.ok = bSeesA && aSeesB;
} catch (e) {
  say(`FAILED: ${e.message}`);
  result.error = e.message;
} finally {
  await browser.close();
  result.log = log;
  fs.writeFileSync(`${out}/report.json`, JSON.stringify(result, null, 2));
  console.log(`\n${result.ok ? "ok: two browsers chatted through the wasm node over a relay circuit" : "NOT ok: see report"}`);
  console.log(`report: ${out}/report.json`);
  process.exit(result.ok ? 0 : 1);
}
