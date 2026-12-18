#!/usr/bin/env node
// publish-microsite.mjs — turn one pastebin post into a public microsite spec.
//
//   node scripts/publish-microsite.mjs --slug demo --paste <paste-id> \
//     --room <room> --encrypt --invite-max-uses 5 --invite-expires 2026-12-31T00:00:00Z \
//     --ipfs-base https://solana.solfunmeme.com/ipfs \
//     --cf-base https://ipfs-public.jmikedupont2.workers.dev/ipfs \
//     --attach 'git=https://github.com/...' --build
//
// What it does, in order:
//   1. reads the content: --content, --content-file, or --paste <id|url>
//      (GET {api}/raw/{id})
//   2. with --encrypt: publishes it into a room with
//      POST {api}/api/rooms/{room|__new__}/publish, which redacts secrets and
//      PII-scans first and seals under the room key into a KZR1 block on IPFS
//      (room may be __new__ to create a new room)
//   3. gets the public invite / decode link with POST {api}/api/rooms/{room}/link
//      (or uses --invite); the link carries the room key in its fragment
//   4. when there is a ciphertext CID, checks that the public IPFS gateway
//      (--ipfs-base) and the Cloudflare worker (--cf-base) serve it
//   5. writes microsites/<slug>.json with optional invite limits and
//      attachments; with --build runs scripts/build-microsite.mjs on it
//
// The spec is the same shape scripts/build-microsite.mjs reads. Nothing is
// printed with the room key; the invite link stays in the spec file.

import fs from "node:fs";
import path from "node:path";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import crypto from "node:crypto";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const args = process.argv.slice(2);

const VALUE_FLAGS = new Set([
  "--slug", "--title", "--summary", "--paste", "--content", "--content-file",
  "--api", "--public-base", "--room", "--invite", "--relay", "--cipher-cid",
  "--room-post", "--ipfs-base", "--cf-base", "--full-client", "--tags",
  "--invite-max-uses", "--invite-expires", "--attach", "--tiles", "--out",
  "--out-dir",
]);
const BOOL_FLAGS = new Set(["--encrypt", "--build", "--dry-run", "--no-verify", "--help", "-h"]);

function usage() {
  console.log(`publish-microsite [options]

  --slug NAME                 page slug (lowercase letters, digits, '-')
  --title T                   page title (also the room post title)
  --summary S                 one-line summary
  --paste ID|URL              content from {api}/raw/<id>
  --content TEXT | --content-file FILE
  --api URL                   pastebin API (default http://127.0.0.1:8090)
  --room ROOM | __new__       room to publish/encrypt into
  --encrypt                   seal the post into the room (redact + scan + IPFS)
  --room-post ID              existing kzr_ id when the post is already sealed
  --cipher-cid CID            existing ciphertext CID when already sealed
  --invite LINK|CODE          use this invite instead of asking the room
  --relay URL                 chat relay the microsite should use
  --ipfs-base URL             public IPFS gateway base (default https://solana.solfunmeme.com/ipfs)
  --cf-base URL               Cloudflare worker base to check (e.g. https://ipfs-public.<acct>.workers.dev/ipfs)
  --public-base URL           pastebin public base (default https://solana.solfunmeme.com/pastebin)
  --full-client URL           full Kant client base (default https://solana.solfunmeme.com/pastebin/)
  --tags A,B                  tags for the room publish
  --invite-max-uses N         public invite link use limit (0 = no limit)
  --invite-expires ISO        public invite expiry, e.g. 2026-12-31T00:00:00Z
  --attach LABEL=URL          attach an enrichment (git, chat, task, nora); repeatable
  --tiles URL                 web tiles server URL shown on the page
  --out FILE                  spec path (default microsites/<slug>.json)
  --out-dir DIR               build output dir (default dist/microsite)
  --build                     build the bundle after writing the spec
  --dry-run                   print the spec, write and build nothing
  --no-verify                 skip the public IPFS/Cloudflare checks`);
}

const opts = {};
const attach = [];
let i = 0;
while (i < args.length) {
  const a = args[i];
  if (BOOL_FLAGS.has(a)) {
    if (a === "--help" || a === "-h") { usage(); process.exit(0); }
    opts[a] = true;
    i += 1;
    continue;
  }
  if (!VALUE_FLAGS.has(a)) {
    console.error(`publish-microsite: unknown option ${a}`);
    process.exit(2);
  }
  const v = args[i + 1];
  if (v === undefined) {
    console.error(`publish-microsite: ${a} needs a value`);
    process.exit(2);
  }
  if (a === "--attach") attach.push(v);
  else opts[a] = v;
  i += 2;
}

const fail = (msg) => {
  console.error(`publish-microsite: ${msg}`);
  process.exit(1);
};

const slug = String(opts["--slug"] ?? "").trim();
if (!/^[a-z0-9][a-z0-9-]*$/.test(slug)) fail(`invalid --slug: ${slug || "(empty)"}`);
const title = String(opts["--title"] ?? slug).trim();
const api = String(opts["--api"] ?? "http://127.0.0.1:8090").replace(/\/+$/, "");
const publicBase = String(opts["--public-base"] ?? "https://solana.solfunmeme.com/pastebin").replace(/\/+$/, "");
const fullClient = String(opts["--full-client"] ?? "https://solana.solfunmeme.com/pastebin/").trim();
const ipfsBase = String(opts["--ipfs-base"] ?? "https://solana.solfunmeme.com/ipfs").replace(/\/+$/, "");
const cfBase = String(opts["--cf-base"] ?? "").trim().replace(/\/+$/, "");
const dryRun = !!opts["--dry-run"];
const noVerify = !!opts["--no-verify"] || dryRun;
const outPath = path.resolve(root, String(opts["--out"] ?? `microsites/${slug}.json`));
const outDir = String(opts["--out-dir"] ?? "dist/microsite");

async function httpJson(method, url, body) {
  const res = await fetch(url, {
    method,
    headers: body ? { "content-type": "application/json" } : undefined,
    body: body ? JSON.stringify(body) : undefined,
  });
  const text = await res.text();
  let json = null;
  try { json = JSON.parse(text); } catch { /* not json */ }
  return { status: res.status, ok: res.ok, json, text };
}

function pasteIdFrom(value) {
  const s = String(value).trim();
  if (!s) return "";
  if (!/^https?:\/\//i.test(s)) return s.replace(/^\/+|\/+$/g, "").split("/").pop();
  const u = new URL(s);
  const parts = u.pathname.split("/").filter(Boolean);
  return parts[parts.length - 1] || "";
}

// --------------------------------------------------------------- content
const sources = ["--content", "--content-file", "--paste"].filter((k) => opts[k] !== undefined);
if (sources.length > 1) fail("use only one of --content, --content-file, --paste");
if (!sources.length) fail("needs content: --paste <id|url>, --content TEXT or --content-file FILE");
let content = "";
let pasteId = "";
if (opts["--content"] !== undefined) {
  content = String(opts["--content"]);
} else if (opts["--content-file"] !== undefined) {
  content = fs.readFileSync(path.resolve(root, opts["--content-file"]), "utf8");
} else {
  pasteId = pasteIdFrom(opts["--paste"]);
  if (!pasteId) fail("--paste needs a paste id or URL");
  const res = await fetch(`${api}/raw/${encodeURIComponent(pasteId)}`);
  if (!res.ok) fail(`GET ${api}/raw/${pasteId}: HTTP ${res.status}`);
  content = await res.text();
}
if (!content.trim()) fail("content is empty");

// ------------------------------------------------------- room + encryption
let room = String(opts["--room"] ?? "").trim();
let roomPost = String(opts["--room-post"] ?? "").trim();
let cipherCid = String(opts["--cipher-cid"] ?? "").trim();
let cipherSha = "";
let cipherBytes = 0;
let redacted = false;
if (opts["--encrypt"]) {
  if (!room) room = "__new__";
  const body = { title, text: content };
  if (pasteId) body.paste_id = pasteId;
  if (opts["--tags"]) body.tags = String(opts["--tags"]).split(",").map((t) => t.trim()).filter(Boolean);
  const res = await httpJson("POST", `${api}/api/rooms/${encodeURIComponent(room)}/publish`, body);
  if (!res.ok || !res.json || res.json.ok !== true) {
    fail(`publish to room ${room}: ${res.json?.error || `HTTP ${res.status}`}`);
  }
  const v = res.json;
  if (v.scan && v.scan.clean === false) fail("privacy scan refused the post");
  if (v.room_created?.room) room = v.room_created.room;
  if (!room || room === "__new__") fail("room publish answered no room");
  roomPost = String(v.id ?? "");
  cipherCid = String(v.cipher_cid ?? "");
  cipherSha = String(v.sha256_cipher ?? "");
  cipherBytes = Number(v.bytes ?? 0);
  redacted = !!v.redacted;
  if (!cipherCid) fail("room publish answered no ciphertext CID");
  console.log(`sealed  ${roomPost} -> ${cipherCid} (${cipherBytes} bytes${redacted ? ", secrets masked" : ""})`);
}
if (room === "__new__") fail("--room __new__ needs --encrypt");

// ---------------------------------------------------------- invite + relay
const N = await import(new URL("../web/kant-net.mjs", import.meta.url).href);
let inviteLink = String(opts["--invite"] ?? "").trim();
if (!inviteLink) {
  if (!room) fail("needs --invite, or --room with --encrypt, or --room and --api");
  const res = await httpJson("POST", `${api}/api/rooms/${encodeURIComponent(room)}/link`, {});
  if (!res.ok || !res.json || res.json.ok !== true || !res.json.link) {
    fail(`room link for ${room}: ${res.json?.error || `HTTP ${res.status}`}`);
  }
  inviteLink = res.json.link;
}
const inv = N.parseInviteUrl(inviteLink) ?? N.pasteInvite(inviteLink);
if (!inv) fail("the invite link or code is not a kzinvite value");
if (!room) room = N.inviteRoom(inv);
const relay = String(opts["--relay"] ?? inv.relay ?? "").trim().replace(/\/+$/, "");
if (!/^https?:\/\//i.test(relay)) fail("no http(s) relay: pass --relay");

// ------------------------------------------- public IPFS / Cloudflare check
async function checkServed(label, url) {
  const res = await fetch(url, { redirect: "follow" });
  if (!res.ok) fail(`${label} ${url}: HTTP ${res.status}`);
  const buf = Buffer.from(await res.arrayBuffer());
  const sha = crypto.createHash("sha256").update(buf).digest("hex");
  if (cipherBytes && buf.length !== cipherBytes) {
    fail(`${label} ${url}: ${buf.length} bytes, sealed ${cipherBytes}`);
  }
  if (cipherSha && sha !== cipherSha) {
    fail(`${label} ${url}: sha256 ${sha.slice(0, 12)} does not match sealed ${cipherSha.slice(0, 12)}`);
  }
  console.log(`checked ${label}: ${buf.length} bytes sha ${sha.slice(0, 12)}`);
}
if (cipherCid && !noVerify) {
  if (ipfsBase) await checkServed("public ipfs", `${ipfsBase}/${cipherCid}`);
  if (cfBase) await checkServed("cloudflare", `${cfBase}/${cipherCid}`);
}

// ------------------------------------------------------------- attachments
const attachments = [];
for (const raw of attach) {
  const at = raw.indexOf("=");
  if (at <= 0) fail(`--attach needs LABEL=URL, got '${raw}'`);
  const label = raw.slice(0, at).trim();
  const url = raw.slice(at + 1).trim();
  if (!label || !/^https?:\/\//i.test(url)) fail(`--attach needs LABEL=http(s)://URL, got '${raw}'`);
  attachments.push({ label, url });
}

// --------------------------------------------------------------- invite limits
let inviteMaxUses = 0;
if (opts["--invite-max-uses"] !== undefined) {
  inviteMaxUses = Number(opts["--invite-max-uses"]);
  if (!Number.isInteger(inviteMaxUses) || inviteMaxUses < 0) fail("--invite-max-uses must be a non-negative integer");
}
let inviteExpires = "";
if (opts["--invite-expires"] !== undefined) {
  const ms = Date.parse(String(opts["--invite-expires"]));
  if (!Number.isFinite(ms)) fail("--invite-expires is not a date");
  inviteExpires = new Date(ms).toISOString();
}

// -------------------------------------------------------------------- spec
const spec = {
  slug,
  title,
  summary: String(opts["--summary"] ?? "").trim(),
  content,
  room,
  secret: Array.from(inv.secret, (b) => b.toString(16).padStart(2, "0")).join(""),
  peer: inv.peer,
  relay,
  roomPost,
  cipherCid,
  ipfsBase,
  sourcePaste: pasteId ? `${publicBase}/paste/${pasteId}` : "",
  fullClient,
};
if (inviteMaxUses > 0) spec.inviteMaxUses = inviteMaxUses;
if (inviteExpires) spec.inviteExpires = inviteExpires;
if (attachments.length) spec.attachments = attachments;
if (opts["--tiles"]) spec.tilesBase = String(opts["--tiles"]).trim();

if (dryRun) {
  console.log(JSON.stringify(spec, null, 2));
  process.exit(0);
}
fs.mkdirSync(path.dirname(outPath), { recursive: true });
fs.writeFileSync(outPath, JSON.stringify(spec, null, 2) + "\n");
console.log(`spec    ${path.relative(root, outPath)}`);
console.log(`room    ${room}`);
console.log(`relay   ${relay}`);
if (cipherCid) console.log(`ipfs    ${ipfsBase}/${cipherCid}`);
if (inviteMaxUses > 0) console.log(`limit   ${inviteMaxUses} use(s)`);
if (inviteExpires) console.log(`expires ${inviteExpires}`);

if (opts["--build"]) {
  const r = spawnSync(process.execPath, [
    path.join(root, "scripts/build-microsite.mjs"),
    "--spec", outPath,
    "--out", outDir,
  ], { cwd: root, stdio: "inherit" });
  process.exit(r.status ?? 1);
}
