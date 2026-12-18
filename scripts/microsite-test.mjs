#!/usr/bin/env node
// microsite-test.mjs — checks for the public microsite publish flow.
//
//   node scripts/microsite-test.mjs
//
// Covers:
//   * build-microsite.mjs carries invite limits and attachments into the page
//     config and the public manifest;
//   * publish-microsite.mjs reads a paste, seals it into a room, checks the
//     public IPFS + Cloudflare copies, writes the spec and builds the bundle,
//     and never prints the room secret.

import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import http from "node:http";
import crypto from "node:crypto";
import { spawnSync, spawn } from "node:child_process";
import { fileURLToPath } from "node:url";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "kant-microsite-test-"));
let failures = 0;

function ok(cond, label, detail = "") {
  if (cond) {
    console.log(`ok   ${label}`);
  } else {
    failures += 1;
    console.log(`FAIL ${label}${detail ? ` — ${detail}` : ""}`);
  }
}

function runNode(script, args) {
  return spawnSync(process.execPath, [script, ...args], {
    cwd: root,
    encoding: "utf8",
    maxBuffer: 32 * 1024 * 1024,
  });
}

/** Async spawn so the stub HTTP server in this process can answer while the
 *  publish script runs. spawnSync would block the event loop. */
function runNodeAsync(script, args) {
  return new Promise((resolve) => {
    const child = spawn(process.execPath, [script, ...args], { cwd: root });
    let stdout = "";
    let stderr = "";
    child.stdout.on("data", (d) => { stdout += d; });
    child.stderr.on("data", (d) => { stderr += d; });
    child.on("close", (status) => resolve({ status, stdout, stderr }));
  });
}

function configOf(html) {
  const m = html.match(/<script id="kant-microsite-config" type="application\/json">([\s\S]*?)<\/script>/);
  return m ? JSON.parse(m[1]) : null;
}

const SECRET = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const RELAY = "https://relay.example.test";
const hex = (s) => Buffer.from(s, "utf8").toString("hex");

// ---------------------------------------------------------------- builder
{
  const specPath = path.join(tmp, "limits-spec.json");
  const out = path.join(tmp, "out-limits");
  const expires = "2030-01-02T03:04:05Z";
  fs.writeFileSync(specPath, JSON.stringify({
    slug: "limits-demo",
    title: "Limits demo",
    summary: "invite limits and attachments",
    content: "hello limits",
    secret: SECRET,
    peer: "agent-test",
    relay: RELAY,
    inviteMaxUses: 2,
    inviteExpires: expires,
    attachments: [{ label: "repo", url: "https://github.com/example/repo" }],
    tilesBase: "https://tiles.example.test/",
  }, null, 2));
  const r = runNode(path.join(root, "scripts/build-microsite.mjs"), ["--spec", specPath, "--out", out]);
  ok(r.status === 0, "build-microsite builds a spec with invite limits", r.stderr);
  const htmlPath = path.join(out, "limits-demo/index.html");
  ok(fs.existsSync(htmlPath), "bundle has index.html");
  const html = fs.readFileSync(htmlPath, "utf8");
  const cfg = configOf(html);
  ok(!!cfg, "config JSON is embedded");
  ok(cfg?.inviteMaxUses === 2, "config has inviteMaxUses 2", JSON.stringify(cfg?.inviteMaxUses));
  ok(cfg?.inviteExpires === "2030-01-02T03:04:05.000Z", "config has normalized inviteExpires", cfg?.inviteExpires);
  ok(cfg?.inviteExpiresUnix === Math.floor(Date.parse(expires) / 1000), "config has inviteExpiresUnix", String(cfg?.inviteExpiresUnix));
  ok(cfg?.attachments?.[0]?.label === "repo" && cfg?.attachments?.[0]?.url === "https://github.com/example/repo",
    "config carries the attachment");
  ok(cfg?.tilesBase === "https://tiles.example.test/", "config carries tilesBase");
  ok(html.includes("invite-policy") && html.includes("inviteExpiresUnix"), "page has invite policy UI");
  ok(!html.includes("__KANT_MICROSITE_CONFIG__"), "config placeholder is replaced");
  const manifest = JSON.parse(fs.readFileSync(path.join(out, "limits-demo/manifest.json"), "utf8"));
  ok(manifest.inviteMaxUses === 2 && manifest.inviteExpiresUnix === Math.floor(Date.parse(expires) / 1000),
    "manifest carries the invite limit");
  ok(Array.isArray(manifest.attachments) && manifest.attachments.length === 1, "manifest carries attachments");
  ok(!("secret" in manifest) && !("invite" in manifest), "manifest does not carry the secret or invite");

  // bad spec refused
  const bad = path.join(tmp, "bad-spec.json");
  fs.writeFileSync(bad, JSON.stringify({ slug: "bad", content: "x", secret: SECRET, peer: "p", relay: RELAY, inviteMaxUses: -1 }));
  const rb = runNode(path.join(root, "scripts/build-microsite.mjs"), ["--spec", bad, "--out", out]);
  ok(rb.status !== 0, "build-microsite refuses a negative inviteMaxUses", rb.stderr.trim());
}

// ------------------------------------------------------- publish script stub
const CIPHER = Buffer.from("CIPHERTEXT-BYTES", "utf8");
const CIPHER_CID = "bafkreitestciphercid0000000000000000000000000000000000000000000";
const CIPHER_SHA = crypto.createHash("sha256").update(CIPHER).digest("hex");
const KN = await import(new URL("../web/kant-net.mjs", import.meta.url).href);
const ROOM = KN.inviteRoom({ relay: RELAY, secret: Array.from(Buffer.from(SECRET, "hex")), peer: "agent-test", addrs: [] });
let sawPublish = null;
let sawLink = 0;

const server = http.createServer((req, res) => {
  const chunks = [];
  req.on("data", (c) => chunks.push(c));
  req.on("end", () => {
    const body = Buffer.concat(chunks).toString("utf8");
    const send = (status, obj) => {
      res.writeHead(status, { "content-type": "application/json" });
      res.end(JSON.stringify(obj));
    };
    if (req.method === "GET" && req.url === "/raw/paste1") {
      res.writeHead(200, { "content-type": "text/plain" });
      res.end("hello from the paste\n");
      return;
    }
    if (req.method === "POST" && req.url === `/api/rooms/${ROOM}/publish`) {
      sawPublish = JSON.parse(body);
      send(200, {
        ok: true, room: ROOM, id: "kzr_abababababab_000001", cipher_cid: CIPHER_CID,
        bytes: CIPHER.length, sha256_cipher: CIPHER_SHA, redacted: false,
        scan: { ok: true, clean: true, findings: [] },
      });
      return;
    }
    if (req.method === "POST" && req.url === `/api/rooms/${ROOM}/link`) {
      sawLink += 1;
      send(200, { ok: true, room: ROOM, link: `https://solana.solfunmeme.com/pastebin/rooms#6b7a696e76697465:${hex(RELAY)}:${SECRET}:${hex("agent-test")}` });
      return;
    }
    if (req.method === "GET" && req.url === `/ipfs/${CIPHER_CID}`) {
      res.writeHead(200, { "content-type": "application/octet-stream" });
      res.end(CIPHER);
      return;
    }
    if (req.method === "GET" && req.url === `/cf/${CIPHER_CID}`) {
      res.writeHead(200, { "content-type": "application/octet-stream" });
      res.end(CIPHER);
      return;
    }
    send(404, { ok: false, error: "not found" });
  });
});

await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
const port = server.address().port;
const base = `http://127.0.0.1:${port}`;

{
  const specOut = path.join(tmp, "stub.json");
  const out = path.join(tmp, "out-stub");
  const r = await runNodeAsync(path.join(root, "scripts/publish-microsite.mjs"), [
    "--slug", "stub-demo", "--title", "Stub demo", "--summary", "from the publish test",
    "--paste", "paste1", "--api", base, "--room", ROOM, "--encrypt",
    "--tags", "demo,test",
    "--ipfs-base", `${base}/ipfs`, "--cf-base", `${base}/cf`,
    "--invite-max-uses", "3", "--invite-expires", "2031-01-01T00:00:00Z",
    "--attach", "git=https://github.com/example/repo",
    "--tiles", "https://tiles.example.test/",
    "--out", specOut, "--build", "--out-dir", out,
  ]);
  ok(r.status === 0, "publish-microsite exits 0", r.stderr.trim());
  ok(sawPublish?.title === "Stub demo" && sawPublish?.paste_id === "paste1",
    "publish called with the paste and title", JSON.stringify(sawPublish));
  ok(Array.isArray(sawPublish?.tags) && sawPublish.tags.includes("test"), "publish got the tags");
  ok(sawLink === 1, "room link fetched once", String(sawLink));
  ok(!r.stdout.includes(SECRET), "stdout does not print the room secret");
  ok(r.stdout.includes("sealed") && r.stdout.includes(CIPHER_CID), "stdout names the sealed ciphertext");
  ok(r.stdout.includes("checked public ipfs") && r.stdout.includes("checked cloudflare"),
    "public IPFS and Cloudflare copies were verified");
  ok(fs.existsSync(specOut), "spec written");
  const spec = JSON.parse(fs.readFileSync(specOut, "utf8"));
  ok(spec.content === "hello from the paste\n", "spec content matches the paste");
  ok(spec.room === ROOM && spec.cipherCid === CIPHER_CID && spec.roomPost === "kzr_abababababab_000001",
    "spec names room, post and ciphertext");
  ok(spec.inviteMaxUses === 3 && spec.inviteExpires === "2031-01-01T00:00:00.000Z", "spec has the invite limits");
  ok(spec.attachments?.[0]?.label === "git" && spec.tilesBase === "https://tiles.example.test/", "spec has attachments and tiles");
  ok(spec.secret === SECRET, "spec keeps the room secret for build-microsite");
  const html = fs.readFileSync(path.join(out, "stub-demo/index.html"), "utf8");
  const cfg = configOf(html);
  ok(cfg?.cipherCid === CIPHER_CID && cfg?.room === ROOM, "built page config matches the spec");
  ok(cfg?.inviteMaxUses === 3 && cfg?.inviteExpiresUnix === Math.floor(Date.parse("2031-01-01T00:00:00Z") / 1000),
    "built page carries the invite limit");
  ok(cfg?.ipfsUrl === `${base}/ipfs/${CIPHER_CID}`, "built page links the public IPFS CID", cfg?.ipfsUrl);
  ok(!r.stdout.includes("Decode link") && !r.stdout.includes("kzinvite"), "stdout does not print the invite");
}

// a mismatched ciphertext on Cloudflare is refused
{
  server.close();
  const badServer = http.createServer((req, res) => {
    if (req.method === "GET" && req.url.startsWith("/cf/")) {
      res.writeHead(200, { "content-type": "application/octet-stream" });
      res.end(Buffer.from("WRONG", "utf8"));
      return;
    }
    res.writeHead(404);
    res.end();
  });
  await new Promise((resolve) => badServer.listen(0, "127.0.0.1", resolve));
  const p = badServer.address().port;
  const r = await runNodeAsync(path.join(root, "scripts/publish-microsite.mjs"), [
    "--slug", "stub-bad", "--content", "x", "--room", ROOM, "--api", base,
    "--invite", `6b7a696e76697465:${hex(RELAY)}:${SECRET}:${hex("agent-test")}`,
    "--cipher-cid", CIPHER_CID, "--cf-base", `http://127.0.0.1:${p}/cf`,
    "--out", path.join(tmp, "bad.json"),
  ]);
  ok(r.status !== 0, "publish-microsite refuses a Cloudflare copy with the wrong bytes", r.stdout.trim());
  badServer.close();
}

server.close();
fs.rmSync(tmp, { recursive: true, force: true });
console.log(failures ? `FAILED ${failures} check(s)` : "all microsite checks passed");
process.exit(failures ? 1 : 0);
