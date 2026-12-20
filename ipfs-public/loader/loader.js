// loader.js — minimal browser loader for encrypted IPFS content shared in a
// Kant room (private chat channel).  The room invite in the URL fragment is
// the only key: it never leaves the browser.
//
// Pure functions are exported for tests; the UI runs only in a document.

const textEncoder = new TextEncoder();
const textDecoder = new TextDecoder();
const CF_BASE = "https://ipfs-public.jmikedupont2.workers.dev";

// ── bytes / hex / ascii ────────────────────────────────────────────────

export function bytesToHex(b) {
  let s = "";
  for (const x of b) s += x.toString(16).padStart(2, "0");
  return s;
}

export function hexToBytes(s) {
  const out = new Uint8Array(s.length / 2);
  for (let i = 0; i < out.length; i++) out[i] = parseInt(s.slice(i * 2, i * 2 + 2), 16);
  return out;
}

function asciiBytes(s) {
  const out = new Uint8Array(s.length);
  for (let i = 0; i < s.length; i++) out[i] = s.charCodeAt(i) & 0xff;
  return out;
}

function asciiChars(b) {
  let s = "";
  for (const x of b) s += String.fromCharCode(x);
  return s;
}

function concat(parts) {
  let n = 0;
  for (const p of parts) n += p.length;
  const out = new Uint8Array(n);
  let o = 0;
  for (const p of parts) { out.set(p, o); o += p.length; }
  return out;
}

// ── Kant witness: 4 salted FNV-1a rounds, big-endian u64 each ───────────

const FNV_OFFSET = 0xcbf29ce484222325n;
const FNV_PRIME = 0x100000001b3n;
const U64 = 0xffffffffffffffffn;

function fnv1a(bytes) {
  let h = FNV_OFFSET;
  for (const b of bytes) {
    h ^= BigInt(b);
    h = (h * FNV_PRIME) & U64;
  }
  return h;
}

export function witness(bytes) {
  const out = new Uint8Array(32);
  for (let i = 0; i < 4; i++) {
    const inp = new Uint8Array(bytes.length + 1);
    inp[0] = i;
    inp.set(bytes, 1);
    const v = fnv1a(inp);
    for (let j = 0; j < 8; j++) out[i * 8 + j] = Number((v >> BigInt(56 - j * 8)) & 0xffn);
  }
  return bytesToHex(out);
}

// minimal big-endian natural number, as the Rust plugin writes it
function natToBytes(n) {
  const out = [];
  while (n > 0) { out.push(Number(n & 0xffn)); n >>= 8n; }
  out.reverse();
  return new Uint8Array(out);
}

function bytesToNat(b) {
  let n = 0n;
  for (const x of b) n = (n << 8n) | BigInt(x);
  return n;
}

// ── invite parsing ──────────────────────────────────────────────────────

export function parseInvite(text) {
  let s = String(text || "").trim();
  const hashAt = s.lastIndexOf("#");
  if (hashAt >= 0) s = s.slice(hashAt + 1);
  const m = s.match(/[0-9a-f:]{20,}/);
  if (!m) return null;
  const parts = m[0].split(":").map((p) => {
    if (p.length % 2 !== 0 || !/^[0-9a-f]*$/.test(p)) return null;
    return hexToBytes(p);
  });
  if (parts.some((p) => p === null) || parts.length < 4) return null;
  if (asciiChars(parts[0]) !== "kzinvite") return null;
  const relay = asciiChars(parts[1]).replace(/\/+$/, "");
  if (!relay) return null;
  try {
    const u = new URL(relay);
    if (u.protocol !== "https:" && u.protocol !== "http:") return null;
  } catch { return null; }
  const secret = parts[2];
  if (secret.length !== 32) return null;
  const peer = asciiChars(parts[3]);
  if (!peer) return null;
  return { relay, secret, peer, code: m[0] };
}

export function deriveRoom(secret) {
  return witness(secret);
}

// ── room chat lines ─────────────────────────────────────────────────────

function msgCore(room, sender, seq, body) {
  return concat([
    asciiBytes(room), new Uint8Array([0]),
    asciiBytes(sender), new Uint8Array([0]),
    natToBytes(seq), new Uint8Array([0]),
    body,
  ]);
}

export function parseRoomLine(line, room) {
  const env = String(line).split(":").map((p) => {
    if (p.length % 2 !== 0 || !/^[0-9a-f]*$/.test(p)) return null;
    return hexToBytes(p);
  });
  if (env.some((p) => p === null) || env.length < 6) return null;
  const tag = asciiChars(env[0]);
  if (tag !== "kzchat" && tag !== "kzat") return null;
  const msgRoom = asciiChars(env[1]);
  if (room && msgRoom !== room) return null;
  const sender = asciiChars(env[2]);
  const seq = bytesToNat(env[3]);
  const body = env[4];
  let ok = false;
  if (tag === "kzchat" && env.length === 6) {
    const w = asciiChars(env[5]);
    ok = witness(msgCore(msgRoom, sender, seq, body)) === w;
  } else if (tag === "kzat" && env.length === 7) {
    const at = bytesToNat(env[5]);
    const w = asciiChars(env[6]);
    const core = concat([asciiBytes("kzat"), new Uint8Array([0]),
      msgCore(msgRoom, sender, seq, body), new Uint8Array([0]), natToBytes(at)]);
    ok = witness(core) === w;
  }
  if (!ok) return null;
  return { room: msgRoom, sender, seq: seq.toString(), text: textDecoder.decode(body) };
}

export function parseRoomLines(lines, room) {
  const seen = new Set();
  const out = [];
  for (const line of lines || []) {
    const m = parseRoomLine(line, room);
    if (!m || seen.has(line)) continue;
    seen.add(line);
    out.push(m);
  }
  out.sort((a, b) => (BigInt(a.seq) < BigInt(b.seq) ? -1 : BigInt(a.seq) > BigInt(b.seq) ? 1 : 0));
  return out;
}

export function encodeChatLine(room, sender, seq, text) {
  const seqBig = typeof seq === "bigint" ? seq : BigInt(seq);
  const body = textEncoder.encode(String(text));
  const w = witness(msgCore(String(room), String(sender), seqBig, body));
  return [
    bytesToHex(asciiBytes("kzchat")),
    bytesToHex(asciiBytes(String(room))),
    bytesToHex(asciiBytes(String(sender))),
    bytesToHex(natToBytes(seqBig)),
    bytesToHex(body),
    bytesToHex(asciiBytes(w)),
  ].join(":");
}

// Post one chat line.  The owner invite in x-kant-invite avoids the relay's
// anonymous rate limit; a valid line still carries its own witness.
export async function postChat(invite, room, sender, seq, text, fetchFn = fetch) {
  const line = encodeChatLine(room, sender, seq, text);
  const headers = { "content-type": "text/plain" };
  if (invite && invite.code) headers["x-kant-invite"] = invite.code;
  const res = await fetchFn(`${invite.relay}/room/${encodeURIComponent(room)}`, {
    method: "POST", headers, body: line,
  });
  let out = null;
  try { out = await res.json(); } catch {}
  if (!res.ok || !out || out.ok !== true) {
    throw new Error((out && out.error) || `HTTP ${res.status}`);
  }
  return { line, ...out };
}

export function kzpubRecords(messages) {
  const out = [];
  for (const m of messages) {
    const t = m.text.trimStart();
    if (!t.startsWith("KZPUB1 ")) continue;
    let rec;
    try { rec = JSON.parse(t.slice(7).trim()); } catch { continue; }
    if (!rec || typeof rec.cid !== "string" || !rec.cid || typeof rec.key !== "string") continue;
    if (!/^[0-9a-f]{64}$/.test(rec.key)) continue;
    out.push({ ...rec, sender: m.sender, seq: m.seq });
  }
  return out;
}

// ── virtual site helpers ────────────────────────────────

export function fileName(rec) {
  const n = String(rec.name || rec.cid || "file").replace(/\\/g, "/").split("/").pop();
  return n || String(rec.cid || "file");
}

// Latest record for each file name (higher seq wins).
export function latestByName(records) {
  const best = new Map();
  for (const rec of records || []) {
    const name = fileName(rec);
    const cur = best.get(name);
    if (!cur || BigInt(rec.seq || "0") >= BigInt(cur.seq || "0")) best.set(name, rec);
  }
  return best;
}

const EXT_MIME = {
  html: "text/html; charset=utf-8",
  htm: "text/html; charset=utf-8",
  js: "text/javascript; charset=utf-8",
  mjs: "text/javascript; charset=utf-8",
  css: "text/css; charset=utf-8",
  wasm: "application/wasm",
  json: "application/json",
  svg: "image/svg+xml",
  png: "image/png",
  jpg: "image/jpeg",
  jpeg: "image/jpeg",
  gif: "image/gif",
  webp: "image/webp",
  ico: "image/x-icon",
  md: "text/markdown; charset=utf-8",
  txt: "text/plain; charset=utf-8",
  xml: "application/xml",
  pdf: "application/pdf",
  woff2: "font/woff2",
};

export function mimeFor(name, mime) {
  if (typeof mime === "string" && mime.trim()) return mime.trim();
  const ext = String(name || "").toLowerCase().split(".").pop();
  return EXT_MIME[ext] || "application/octet-stream";
}

// ── XChaCha20-Poly1305 (pure JS, no dependencies) ───────────────────────

const CHACHA_CONST = [0x61707865, 0x3320646e, 0x79622d32, 0x6b206574];

function u32le(b, o) {
  return (b[o] | (b[o + 1] << 8) | (b[o + 2] << 16) | (b[o + 3] << 24)) >>> 0;
}

function rotl(v, c) {
  return ((v << c) | (v >>> (32 - c))) >>> 0;
}

function qr(x, a, b, c, d) {
  x[a] = (x[a] + x[b]) >>> 0; x[d] = rotl(x[d] ^ x[a], 16);
  x[c] = (x[c] + x[d]) >>> 0; x[b] = rotl(x[b] ^ x[c], 12);
  x[a] = (x[a] + x[b]) >>> 0; x[d] = rotl(x[d] ^ x[a], 8);
  x[c] = (x[c] + x[d]) >>> 0; x[b] = rotl(x[b] ^ x[c], 7);
}

function doubleRounds(x) {
  for (let i = 0; i < 10; i++) {
    qr(x, 0, 4, 8, 12); qr(x, 1, 5, 9, 13); qr(x, 2, 6, 10, 14); qr(x, 3, 7, 11, 15);
    qr(x, 0, 5, 10, 15); qr(x, 1, 6, 11, 12); qr(x, 2, 7, 8, 13); qr(x, 3, 4, 9, 14);
  }
}

function chachaBlock(key, counter, nonce12) {
  const init = new Uint32Array(16);
  for (let i = 0; i < 4; i++) init[i] = CHACHA_CONST[i];
  for (let i = 0; i < 8; i++) init[4 + i] = u32le(key, i * 4);
  init[12] = counter >>> 0;
  for (let i = 0; i < 3; i++) init[13 + i] = u32le(nonce12, i * 4);
  const x = new Uint32Array(init);
  doubleRounds(x);
  const out = new Uint8Array(64);
  for (let i = 0; i < 16; i++) {
    const v = (x[i] + init[i]) >>> 0;
    out[i * 4] = v & 0xff;
    out[i * 4 + 1] = (v >>> 8) & 0xff;
    out[i * 4 + 2] = (v >>> 16) & 0xff;
    out[i * 4 + 3] = (v >>> 24) & 0xff;
  }
  return out;
}

export function hchacha20(key, nonce16) {
  const x = new Uint32Array(16);
  for (let i = 0; i < 4; i++) x[i] = CHACHA_CONST[i];
  for (let i = 0; i < 8; i++) x[4 + i] = u32le(key, i * 4);
  for (let i = 0; i < 4; i++) x[12 + i] = u32le(nonce16, i * 4);
  doubleRounds(x);
  const out = new Uint8Array(32);
  const idx = [0, 1, 2, 3, 12, 13, 14, 15];
  for (let i = 0; i < 8; i++) {
    const v = x[idx[i]];
    out[i * 4] = v & 0xff;
    out[i * 4 + 1] = (v >>> 8) & 0xff;
    out[i * 4 + 2] = (v >>> 16) & 0xff;
    out[i * 4 + 3] = (v >>> 24) & 0xff;
  }
  return out;
}

function leToBig(bytes) {
  let n = 0n;
  for (let i = bytes.length - 1; i >= 0; i--) n = (n << 8n) | BigInt(bytes[i]);
  return n;
}

function bigToLe(n, len) {
  const out = new Uint8Array(len);
  for (let i = 0; i < len; i++) { out[i] = Number(n & 0xffn); n >>= 8n; }
  return out;
}

function poly1305(msg, key32) {
  const r = leToBig(key32.slice(0, 16)) & 0x0ffffffc0ffffffc0ffffffc0fffffffn;
  const s = leToBig(key32.slice(16, 32));
  const p = (1n << 130n) - 5n;
  let acc = 0n;
  for (let i = 0; i < msg.length; i += 16) {
    const chunk = msg.slice(i, i + 16);
    const b = new Uint8Array(chunk.length + 1);
    b.set(chunk);
    b[chunk.length] = 1;
    acc = ((acc + leToBig(b)) * r) % p;
  }
  return bigToLe((acc + s) & ((1n << 128n) - 1n), 16);
}

function pad16(n) {
  return (16 - (n % 16)) % 16;
}

export function aeadOpen(key, nonce12, sealed) {
  if (sealed.length < 16) throw new Error("sealed data is too short");
  const ct = sealed.slice(0, sealed.length - 16);
  const tag = sealed.slice(sealed.length - 16);
  const block0 = chachaBlock(key, 0, nonce12);
  const polyKey = block0.slice(0, 32);
  const lens = concat([
    bigToLe(0n, 8),
    bigToLe(BigInt(ct.length), 8),
  ]);
  const macData = concat([ct, new Uint8Array(pad16(ct.length)), lens]);
  const expected = poly1305(macData, polyKey);
  let diff = 0;
  for (let i = 0; i < 16; i++) diff |= expected[i] ^ tag[i];
  if (diff !== 0) throw new Error("decryption failed: wrong key or changed ciphertext");
  const out = new Uint8Array(ct.length);
  for (let off = 0, counter = 1; off < ct.length; off += 64, counter++) {
    const ks = chachaBlock(key, counter, nonce12);
    const n = Math.min(64, ct.length - off);
    for (let i = 0; i < n; i++) out[off + i] = ct[off + i] ^ ks[i];
  }
  return out;
}

// Open a KZC1 blob: KZC1 || nonce(24) || ciphertext || tag(16)
export function xchachaOpen(key, blob) {
  if (key.length !== 32) throw new Error("key must be 32 bytes");
  if (blob.length < 4 + 24 + 16) throw new Error("sealed blob is not KZC1");
  if (asciiChars(blob.slice(0, 4)) !== "KZC1") throw new Error("sealed blob is not KZC1");
  const nonce24 = blob.slice(4, 28);
  const subkey = hchacha20(key, nonce24.slice(0, 16));
  const nonce12 = new Uint8Array(12);
  nonce12.set(nonce24.slice(16, 24), 4);
  return aeadOpen(subkey, nonce12, blob.slice(28));
}

export async function sha256Hex(bytes) {
  const d = await crypto.subtle.digest("SHA-256", bytes);
  return bytesToHex(new Uint8Array(d));
}

// Fetch, verify and decrypt one KZPUB1 record.
export async function decodeRecord(rec, fetchFn = fetch) {
  const key = hexToBytes(rec.key);
  const url = rec.url || `${CF_BASE}/ipfs/${rec.cid}`;
  const res = await fetchFn(url);
  if (!res.ok) throw new Error(`GET ${url} -> HTTP ${res.status}`);
  if (typeof rec.sha256 !== "string" || !rec.sha256 || typeof rec.cipher_sha256 !== "string" || !rec.cipher_sha256) {
    throw new Error("missing integrity metadata");
  }
  const blob = new Uint8Array(await res.arrayBuffer());
  const cipherSha = await sha256Hex(blob);
  if (rec.cipher_sha256 !== cipherSha) {
    throw new Error("cipher sha256 mismatch");
  }
  const plain = xchachaOpen(key, blob);
  const plainSha = await sha256Hex(plain);
  if (rec.sha256 !== plainSha) throw new Error("plaintext sha256 mismatch");
  return { bytes: plain, sha256: plainSha, cipherSha, url };
}

// ── run a decoded wasm module in the browser ────────────────────────────

function readWasmString(memory, ptr) {
  if (!ptr) return "";
  const u8 = new Uint8Array(memory.buffer);
  let end = ptr;
  while (end < u8.length && u8[end] !== 0) end++;
  return textDecoder.decode(u8.subarray(ptr, end));
}

function readWasmBytes(memory, ptr, len) {
  return new Uint8Array(memory.buffer, ptr, len).slice();
}

function writeWasmString(exports, s) {
  const mem = exports.memory;
  const bytes = textEncoder.encode(s);
  const ptr = mem.grow(1) * 65536;
  new Uint8Array(mem.buffer, ptr, bytes.length + 1).set(bytes);
  return ptr;
}

const ZOS_OPS = ["detect", "meta", "content", "html"];

// Instantiate a decoded wasm module and run what it exports.
// ctx may carry { secret, room } for the Kant kernel witness check.
export async function runWasm(bytes, ctx = {}) {
  const { instance, module } = await WebAssembly.instantiate(bytes, {});
  const ex = instance.exports;
  const exportsList = WebAssembly.Module.exports(module);
  const results = [];
  let kind = "module";

  if (ex.memory && typeof ex.zos_plugin_invoke === "function") {
    kind = "zos-plugin";
    const info = [];
    for (const n of ["zos_plugin_name", "zos_plugin_version", "zos_plugin_description"]) {
      if (typeof ex[n] === "function") {
        try { info.push(`${n}: ${readWasmString(ex.memory, ex[n]())}`); } catch (e) { info.push(`${n}: ${e.message}`); }
      }
    }
    if (info.length) results.push({ title: "plugin info", text: info.join("\n") });
    const handle = typeof ex.zos_plugin_init === "function" ? ex.zos_plugin_init(0) : 0;
    for (const op of ZOS_OPS) {
      try {
        const opPtr = writeWasmString(ex, op);
        const r = ex.zos_plugin_invoke(handle, opPtr, 0);
        const text = readWasmString(ex.memory, r);
        if (typeof ex.zos_plugin_free_string === "function") ex.zos_plugin_free_string(r);
        results.push({ title: `zos_plugin_invoke("${op}")`, text, op });
      } catch (e) {
        results.push({ title: `zos_plugin_invoke("${op}")`, text: `error: ${e.message}`, error: true, op });
      }
    }
    if (typeof ex.zos_plugin_destroy === "function" && handle) ex.zos_plugin_destroy(handle);
    return { kind, exports: exportsList, results };
  }

  // plain data accessors (html_len/html_ptr, meta_len/meta_ptr, post_len/post_ptr)
  for (const [label, lenName, ptrName] of [
    ["html", "html_len", "html_ptr"],
    ["meta", "meta_len", "meta_ptr"],
    ["post", "post_len", "post_ptr"],
  ]) {
    if (ex.memory && typeof ex[lenName] === "function" && typeof ex[ptrName] === "function") {
      const data = readWasmBytes(ex.memory, ex[ptrName](), ex[lenName]());
      results.push({ title: `${label} (${data.length} bytes)`, text: textDecoder.decode(data), op: label });
    }
  }
  if (results.length) { kind = "data"; return { kind, exports: exportsList, results }; }

  // Kant kernel: 21 proved i64 functions.  Recompute the room witness in wasm
  // and check it against the room id, plus run a few sample functions.
  const has = (n) => typeof ex[n] === "function";
  if (has("fnv_offset") && has("fnv1a_step") && has("u64_byte") && has("hex_hi") && has("hex_lo")) {
    kind = "kant-kernel";
    const u64 = (x) => BigInt.asUintN(64, BigInt(x));
    const step = (h, b) => u64(ex.fnv1a_step(h, BigInt(b)));
    const digest = (data) => {
      const out = [];
      for (let i = 0; i < 4; i++) {
        let h = step(u64(ex.fnv_offset()), i);
        for (const b of data) h = step(h, b);
        for (let j = 0; j < 8; j++) out.push(Number(u64(ex.u64_byte(h, BigInt(j)))));
      }
      return out;
    };
    const hex = (arr) => Array.from(arr, (b) =>
      String.fromCharCode(Number(ex.hex_hi(BigInt(b)))) +
      String.fromCharCode(Number(ex.hex_lo(BigInt(b))))).join("");
    if (ctx.secret instanceof Uint8Array && ctx.secret.length) {
      const w = hex(digest(ctx.secret));
      const ok = ctx.room ? w === ctx.room : null;
      results.push({
        title: "witness of the room secret computed in wasm",
        text: `wasm witness: ${w}` + (ok === null ? "" : `\nroom id:      ${ctx.room}\n${ok ? "MATCH: the wasm kernel reproduces the room id" : "MISMATCH"}`),
      });
    }
    const samples = [];
    for (const [name, args] of [
      ["cantor_pair", [37n, 58n]],
      ["rotate71", [37n, 58n]],
      ["reflect59", [58n, 27n]],
      ["dual47", [27n, 37n]],
    ]) {
      if (!has(name)) continue;
      try { samples.push(`${name}(${args.join(", ")}) = ${u64(ex[name](...args))}`); }
      catch (e) { samples.push(`${name}: error: ${e.message}`); }
    }
    if (samples.length) results.push({ title: "sample kernel calls", text: samples.join("\n") });
    return { kind, exports: exportsList, results };
  }

  return { kind, exports: exportsList, results };
}

// ── browser UI ──────────────────────────────────────────────────────────

function isBrowser() {
  return typeof document !== "undefined" && typeof window !== "undefined";
}

function fmtSize(n) {
  if (typeof n !== "number") return "";
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KB`;
  return `${(n / 1024 / 1024).toFixed(1)} MB`;
}

function el(tag, attrs = {}, ...children) {
  const n = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs)) {
    if (k === "class") n.className = v;
    else if (k.startsWith("on")) n.addEventListener(k.slice(2), v);
    else if (v !== null && v !== undefined) n.setAttribute(k, v);
  }
  for (const c of children) {
    if (c === null || c === undefined) continue;
    n.append(c instanceof Node ? c : document.createTextNode(String(c)));
  }
  return n;
}

const state = {
  invite: null, room: "", rawLines: [], messages: [], records: [], latest: new Map(),
  decoded: new Map(), cards: new Map(), cursor: 0, session: 0, pollTimer: null,
  pollError: false, pollFailures: 0, pollIdleMs: 0, pollInFlight: false,
  sw: null, siteKey: "", siteBusy: false, siteDirty: false,
  profile: null,
};
const seenLines = new Set();

// Poll pacing, ported from the old chat room's startPolling: a busy room is
// polled tightly, an idle room backs off (with jitter so clients do not return
// as one herd), and failures back off separately.
const POLL_WAIT_S = 20;
const POLL_INTERVAL_MS = 200;
const POLL_IDLE_MS = 4000;
const POLL_MAX_IDLE_MS = 300000;
const POLL_MAX_BACKOFF_MS = 15000;

export function pollGapMs({ failures = 0, idleMs = 0 } = {}, rng = Math.random) {
  const base = failures > 0
    ? Math.min(POLL_INTERVAL_MS * failures, POLL_MAX_BACKOFF_MS)
    : idleMs > 0 ? idleMs : POLL_INTERVAL_MS;
  return Math.round(base * (0.5 + rng() * 0.5));
}

// ── local profile cookie ────────────────────────────────────────────────
// On the first visit the room gives a random temporary name and stores it in
// a local cookie.  The welcome card asks the user to create a profile.

const PROFILE_COOKIE = "kz_profile";
const GUEST_ADJ = ["calm", "brave", "bright", "quick", "silent", "lucky", "gentle", "wild", "clever", "sunny", "misty", "golden"];
const GUEST_NOUN = ["otter", "falcon", "tiger", "panda", "fox", "raven", "dolphin", "koala", "sparrow", "wolf", "lynx", "heron"];

export function randomGuestName(rand = Math.random) {
  const pick = (list) => list[Math.floor(rand() * list.length) % list.length];
  return `guest-${pick(GUEST_ADJ)}-${pick(GUEST_NOUN)}-${10 + Math.floor(rand() * 90)}`;
}

function readProfile() {
  if (typeof document === "undefined") return null;
  const m = document.cookie.match(/(?:^|;\s*)kz_profile=([^;]*)/);
  if (!m) return null;
  try {
    const p = JSON.parse(decodeURIComponent(m[1]));
    if (!p || typeof p.name !== "string" || !p.name.trim()) return null;
    return { name: p.name.trim().slice(0, 64), guest: !!p.guest };
  } catch { return null; }
}

function writeProfile(profile) {
  const value = encodeURIComponent(JSON.stringify({ name: profile.name, guest: !!profile.guest, t: Date.now() }));
  document.cookie = `${PROFILE_COOKIE}=${value}; path=/; max-age=31536000; SameSite=Lax`;
}

function currentPeerName() {
  if (state.profile && state.profile.name) return state.profile.name;
  if (state.invite && state.invite.peer) return state.invite.peer;
  return "anon";
}

function avatarColor(name) {
  let h = 0;
  for (const ch of String(name)) h = (h * 31 + ch.codePointAt(0)) >>> 0;
  return `hsl(${h % 360} 60% 70%)`;
}

function renderProfile() {
  const chip = document.getElementById("profile-chip");
  const label = document.getElementById("profile-name-label");
  const avatar = document.getElementById("profile-avatar");
  const edit = document.getElementById("edit-profile");
  if (!chip) return;
  if (!state.profile) { chip.hidden = true; return; }
  chip.hidden = false;
  if (label) label.textContent = state.profile.name;
  if (avatar) {
    avatar.textContent = state.profile.name.replace(/^guest-/, "").slice(0, 1).toUpperCase() || "?";
    avatar.style.background = avatarColor(state.profile.name);
  }
  if (edit) edit.textContent = state.profile.guest ? "Create profile" : "Change name";
}

function showWelcome(show) {
  const box = document.getElementById("welcome");
  if (!box) return;
  box.hidden = !show;
  const guest = document.getElementById("guest-name");
  if (guest && state.profile) guest.textContent = state.profile.name;
  const input = document.getElementById("profile-name");
  if (input && show) {
    input.value = state.profile && !state.profile.guest ? state.profile.name : "";
    setTimeout(() => input.focus(), 0);
  }
}

function initProfile() {
  state.profile = readProfile();
  const firstVisit = !state.profile;
  if (!state.profile) {
    state.profile = { name: randomGuestName(), guest: true };
    writeProfile(state.profile);
  }
  renderProfile();
  showWelcome(firstVisit);
}

function saveProfileName(raw) {
  const name = String(raw || "").trim().replace(/\s+/g, " ").slice(0, 64);
  if (!name) return false;
  state.profile = { name, guest: false };
  writeProfile(state.profile);
  renderProfile();
  showWelcome(false);
  renderChat(true);
  return true;
}

function keepGuest() {
  if (!state.profile) state.profile = { name: randomGuestName(), guest: true };
  writeProfile({ name: state.profile.name, guest: true });
  renderProfile();
  showWelcome(false);
}

function setChatStatus(text, cls = "muted") {
  const node = document.getElementById("chat-status");
  if (!node) return;
  node.className = cls;
  node.textContent = text;
}

function setChatEnabled(on) {
  for (const id of ["say", "send"]) {
    const node = document.getElementById(id);
    if (node) node.disabled = !on;
  }
}

function addRawLines(lines) {
  let added = false;
  for (const raw of lines || []) {
    const line = String(raw).trim();
    if (!line || seenLines.has(line)) continue;
    seenLines.add(line);
    state.rawLines.push(line);
    added = true;
  }
  return added;
}

async function loadRoom() {
  const status = document.getElementById("status");
  const list = document.getElementById("list");
  const chat = document.getElementById("chat");
  const frame = document.getElementById("site-frame");
  const siteStatus = document.getElementById("site-status");
  const session = ++state.session;
  if (state.pollTimer) clearTimeout(state.pollTimer);
  state.rawLines = [];
  state.messages = [];
  state.records = [];
  state.latest = new Map();
  state.decoded.clear();
  state.cards.clear();
  state.cursor = 0;
  state.pollError = false;
  state.pollFailures = 0;
  state.pollIdleMs = 0;
  state.pollInFlight = false;
  state.siteKey = "";
  seenLines.clear();
  list.replaceChildren(el("p", { class: "muted" }, "No files yet."));
  chat.replaceChildren(el("p", { class: "muted" }, "No messages yet."));
  setChatStatus("");
  setChatEnabled(false);
  if (frame) { frame.hidden = true; frame.removeAttribute("src"); }
  if (siteStatus) siteStatus.textContent = "waiting for files…";

  const hash = decodeURIComponent(location.hash || "");
  state.invite = parseInvite(hash);
  if (!state.invite) {
    status.textContent = "No invite in the URL. Open the full invite link to join the room.";
    return;
  }
  state.room = deriveRoom(state.invite.secret);
  status.textContent = "Reading the room…";
  const url = `${state.invite.relay}/room/${state.room}?cursor=0`;
  let data;
  try {
    const res = await fetch(url);
    if (!res.ok) throw new Error(`HTTP ${res.status}`);
    data = await res.json();
  } catch (e) {
    if (session !== state.session) return;
    status.textContent = `Could not read the room: ${e.message}`;
    setChatStatus(`Could not read the room: ${e.message}`, "err");
    return;
  }
  if (session !== state.session) return;
  const lines = Array.isArray(data.lines) ? data.lines : [];
  state.cursor = Number.isFinite(data.cursor) ? data.cursor : lines.length;
  addRawLines(lines);
  setChatEnabled(true);
  setChatStatus("connected");
  refreshFromLines({ forceScroll: true });
  pollLoop(session);
}

function refreshFromLines({ forceScroll = false } = {}) {
  state.messages = parseRoomLines(state.rawLines, state.room);
  state.records = kzpubRecords(state.messages);
  state.latest = latestByName(state.records);
  const status = document.getElementById("status");
  if (status) {
    status.textContent = `Connected · ${state.messages.length} message(s) · ${state.latest.size} file(s)`;
  }
  const detail = document.getElementById("room-detail");
  if (detail) {
    detail.textContent = `room ${state.room} · relay ${state.invite ? state.invite.relay : ""} · ${state.messages.length} message(s) · ${state.records.length} file record(s) · ${state.latest.size} current file(s)`;
  }
  renderChat(forceScroll);
  syncFileCards();
}

function renderChat(forceScroll = false) {
  const chat = document.getElementById("chat");
  const count = document.getElementById("chat-count");
  if (!chat) return;
  const stick = forceScroll || chat.scrollTop + chat.clientHeight >= chat.scrollHeight - 40;
  chat.replaceChildren();
  if (count) count.textContent = state.messages.length ? `${state.messages.length} message(s)` : "";
  if (!state.messages.length) {
    chat.append(el("p", { class: "muted" }, "No chat messages yet. Say something below."));
    return;
  }
  const me = currentPeerName();
  for (const m of state.messages) {
    const text = m.text.trimStart();
    const isShare = text.startsWith("KZPUB1 ");
    const row = el("div", {
      class: "msg" + (isShare ? " share" : "") + (m.sender === me ? " mine" : ""),
    });
    row.append(el("span", { class: "who" }, `#${m.seq} ${m.sender}: `));
    const body = el("span", { class: "body" });
    if (isShare) {
      let r = null;
      try { r = JSON.parse(text.slice(7).trim()); } catch {}
      if (r && r.cid) {
        body.append(`${r.name || "file"} · ${r.mime || "application/octet-stream"} · ${fmtSize(r.size)} · cid `);
        body.append(el("code", {}, r.cid));
      } else {
        body.textContent = m.text;
      }
    } else {
      body.textContent = m.text;
    }
    row.append(body);
    chat.append(row);
  }
  if (stick) chat.scrollTop = chat.scrollHeight;
}

function renderRecord(rec) {
  const wrap = el("details", { class: "file" });
  const title = rec.name || rec.cid;
  wrap.append(el("summary", {},
    el("span", { class: "fname" }, title),
    el("span", { class: "muted" }, `${fmtSize(rec.size)} · from ${rec.sender}`)));
  const out = el("div", { class: "out" });
  wrap.append(out);
  return { wrap, out, decoded: false };
}

function syncFileCards() {
  const list = document.getElementById("list");
  const count = document.getElementById("file-count");
  if (!list) return;
  if (count) count.textContent = state.latest.size ? `· ${state.latest.size} file(s)` : "";
  if (!state.latest.size) {
    list.replaceChildren(el("p", { class: "muted" }, "No files in this room yet."));
    state.cards.clear();
    return;
  }
  const keep = new Set();
  let changed = false;
  for (const [name, rec] of state.latest) {
    keep.add(name);
    const cur = state.cards.get(name);
    if (cur && cur.cid === rec.cid) continue;
    const card = renderRecord(rec);
    card.wrap.addEventListener("toggle", () => {
      if (card.wrap.open && !card.decoded) {
        card.decoded = true;
        decodeCard(rec, card);
      }
    });
    const wasOpen = cur && cur.wrap.open;
    if (cur) cur.wrap.replaceWith(card.wrap);
    else list.append(card.wrap);
    if (wasOpen) card.wrap.open = true;
    state.cards.set(name, { ...card, cid: rec.cid });
    changed = true;
  }
  for (const [name, cur] of state.cards) {
    if (keep.has(name)) continue;
    cur.wrap.remove();
    state.cards.delete(name);
  }
  const empty = list.querySelector("p.muted");
  if (empty && state.latest.size) empty.remove();
  if (changed) setupSite();
}

async function decodeCard(rec, card) {
  card.out.replaceChildren(el("p", { class: "muted" }, "fetching ciphertext, checking sha256, decrypting in your browser…"));
  try {
    let item = state.decoded.get(rec.cid);
    if (!item) {
      item = await decodeRecord(rec);
      state.decoded.set(rec.cid, item);
    }
    card.out.replaceChildren();
    card.out.append(el("div", { class: "cid" }, "cid ", el("code", {}, rec.cid)));
    card.out.append(renderPlain(rec, item));
  } catch (e) {
    card.out.replaceChildren(el("p", { class: "err" }, `Error: ${e.message}`));
  }
}

function renderPlain(rec, item) {
  const frag = document.createDocumentFragment();
  const bytes = item.bytes;
  const name = rec.name || "file.bin";
  const mime = mimeFor(name, rec.mime).toLowerCase();
  const sha = el("p", { class: "muted" },
    `plaintext sha256 ${item.sha256} · ${fmtSize(bytes.length)} · decrypted client-side`);
  frag.append(sha);
  const blobUrl = URL.createObjectURL(new Blob([bytes], { type: mime }));
  const dl = el("p", { class: "actions" });
  dl.append(el("a", { href: blobUrl, download: name }, `download ${name}`));
  frag.append(dl);

  if (mime.includes("wasm") || /\.wasm$/i.test(name)) {
    const box = el("div", { class: "wasm" });
    frag.append(box);
    box.append(el("p", { class: "muted" }, "running wasm in your browser…"));
    runWasm(bytes, { secret: state.invite && state.invite.secret, room: state.room })
      .then((run) => {
        box.replaceChildren();
        box.append(el("p", { class: "ok" }, `wasm decoded, instantiated and run (${run.kind}): ${run.exports.length} export(s)`));
        const det = el("details");
        det.append(el("summary", {}, "exports"));
        const ul = el("ul");
        for (const e of run.exports) ul.append(el("li", {}, `${e.name} (${e.kind})`));
        det.append(ul);
        box.append(det);
        for (const r of run.results) {
          const sec = el("div", { class: "run" });
          sec.append(el("p", { class: r.error ? "err" : "muted" }, r.title));
          if (r.op === "html" && !r.error && /<html/i.test(r.text)) {
            const url = URL.createObjectURL(new Blob([r.text], { type: "text/html" }));
            sec.append(el("iframe", { sandbox: "allow-scripts", class: "preview", src: url }));
            const dd = el("details");
            dd.append(el("summary", {}, `HTML source (${r.text.length} chars)`));
            dd.append(el("pre", { class: "text" }, r.text));
            sec.append(dd);
          } else {
            sec.append(el("pre", { class: "text" }, r.text));
          }
          box.append(sec);
        }
      })
      .catch((e) => { box.replaceChildren(); box.append(el("p", { class: "err" }, `wasm run failed: ${e.message}`)); });
    return frag;
  }
  if (mime.includes("html")) {
    const previewUrl = URL.createObjectURL(new Blob([bytes], { type: "text/html" }));
    const iframe = el("iframe", { sandbox: "allow-scripts", class: "preview", src: previewUrl });
    frag.append(iframe);
    const source = el("details");
    source.append(el("summary", {}, `HTML source (${bytes.length} bytes)`));
    source.append(el("pre", { class: "text" }, textDecoder.decode(bytes)));
    frag.append(source);
    return frag;
  }
  if (mime.startsWith("image/")) {
    frag.append(el("img", { src: blobUrl, alt: name, class: "image" }));
    return frag;
  }
  if (mime.startsWith("text/") || mime.includes("json") || /\.(md|txt|json|js|mjs|css|svg)$/i.test(name)) {
    frag.append(el("pre", { class: "text" }, textDecoder.decode(bytes)));
    return frag;
  }
  frag.append(el("p", { class: "muted" }, `binary content (${bytes.length} bytes); use the download link.`));
  return frag;
}

// ── chat posting and polling ─────────────────────────────────────────────

function nextSeq(sender) {
  let max = 0n;
  for (const m of state.messages) {
    if (m.sender !== sender) continue;
    const s = BigInt(m.seq);
    if (s > max) max = s;
  }
  return max + 1n;
}

async function sendChat(event) {
  event.preventDefault();
  const say = document.getElementById("say");
  const send = document.getElementById("send");
  if (!say || !send || !state.invite) return;
  const text = say.value.trim();
  if (!text) return;
  const sender = currentPeerName();
  if (sender.length > 64) { setChatStatus("name is too long", "err"); return; }
  const seq = nextSeq(sender);
  send.disabled = true;
  setChatStatus(`sending #${seq}…`);
  try {
    const out = await postChat(state.invite, state.room, sender, seq, text);
    if (out.line && !seenLines.has(out.line)) {
      seenLines.add(out.line);
      state.rawLines.push(out.line);
    }
    say.value = "";
    refreshFromLines({ forceScroll: true });
    wakePoll();
    setChatStatus(`sent #${seq}`, "ok");
  } catch (e) {
    setChatStatus(`send failed: ${e.message}`, "err");
  } finally {
    send.disabled = false;
    say.focus();
  }
}

function wakePoll() {
  if (!state.invite) return;
  state.pollFailures = 0;
  state.pollIdleMs = 0;
  if (state.pollInFlight) return;
  if (state.pollTimer) {
    clearTimeout(state.pollTimer);
    state.pollTimer = null;
  }
  pollLoop(state.session);
}

async function pollLoop(session) {
  if (session !== state.session || !state.invite) return;
  state.pollInFlight = true;
  let arrived = 0;
  try {
    const res = await fetch(`${state.invite.relay}/room/${state.room}?cursor=${state.cursor}&wait=${POLL_WAIT_S}`);
    if (session !== state.session) return;
    if (!res.ok) throw new Error(`HTTP ${res.status}`);
    const data = await res.json();
    if (session !== state.session) return;
    if (Number.isFinite(data.cursor)) state.cursor = data.cursor;
    const lines = Array.isArray(data.lines) ? data.lines : [];
    arrived = lines.length;
    const added = addRawLines(lines);
    state.pollFailures = 0;
    if (added) refreshFromLines();
    if (state.pollError) {
      state.pollError = false;
      setChatStatus("connected");
    }
  } catch (e) {
    if (session !== state.session) return;
    state.pollFailures += 1;
    state.pollError = true;
    setChatStatus(`room poll failed: ${e.message}; retrying…`, "err");
  } finally {
    if (session === state.session) state.pollInFlight = false;
  }
  if (session !== state.session || !state.invite) return;
  if (arrived > 0) state.pollIdleMs = 0;
  else state.pollIdleMs = Math.min(Math.max(state.pollIdleMs * 2, POLL_IDLE_MS), POLL_MAX_IDLE_MS);
  const delay = pollGapMs({ failures: state.pollFailures, idleMs: state.pollIdleMs });
  state.pollTimer = setTimeout(() => pollLoop(session), delay);
}

// ── virtual site: decode all files, serve them under /v/ ─────────────────

const SW_URL = "/loader-sw.js";
const SITE_BASE = "/v/";

function pickEntry(names) {
  if (names.includes("index.html")) return "index.html";
  return names.find((n) => /\.html?$/i.test(n)) || names.find((n) => /\.htm$/i.test(n)) || null;
}

async function decodeAllRecords(records) {
  const latest = latestByName(records);
  const files = {};
  const errors = [];
  for (const [name, rec] of latest) {
    try {
      let item = state.decoded.get(rec.cid);
      if (!item) {
        item = await decodeRecord(rec);
        state.decoded.set(rec.cid, item);
      }
      files[name] = { mime: mimeFor(name, rec.mime), body: item.bytes };
    } catch (e) {
      errors.push(`${name}: ${e.message}`);
    }
  }
  return { files, errors };
}

function waitForActive(reg) {
  if (reg.active) return Promise.resolve(reg.active);
  const worker = reg.installing || reg.waiting;
  if (!worker) return Promise.resolve(null);
  return new Promise((resolve) => {
    const done = () => {
      if (worker.state === "activated") resolve(worker);
      else if (worker.state === "redundant") resolve(null);
    };
    worker.addEventListener("statechange", done);
    done();
  });
}

async function ensureServiceWorker() {
  if (state.sw) return state.sw;
  // scope "/" lets the worker control this page too, so it intercepts the
  // site view's requests and navigations under /v/.
  const reg = await navigator.serviceWorker.register(SW_URL, { scope: "/" });
  const sw = await waitForActive(reg);
  if (sw) state.sw = sw;
  return sw;
}

async function setupSite() {
  const status = document.getElementById("site-status");
  const frame = document.getElementById("site-frame");
  if (!status || !frame) return;
  if (state.siteBusy) { state.siteDirty = true; return; }
  if (!state.latest.size) {
    status.textContent = "No files in the room to show.";
    frame.hidden = true;
    return;
  }
  const key = [...state.latest.values()].map((r) => `${fileName(r)}:${r.cid}`).join("|");
  if (key === state.siteKey && !frame.hidden) return;
  state.siteBusy = true;
  try {
    status.textContent = "decoding all files in your browser…";
    const { files, errors } = await decodeAllRecords(state.records);
    const names = Object.keys(files);
    const entry = pickEntry(names);
    const notes = errors.length ? ` · errors: ${errors.join("; ")}` : "";
    if (!("serviceWorker" in navigator)) {
      status.textContent = `decoded ${names.length} file(s); this browser has no service worker support, so the site view is not available.${notes}`;
      return;
    }
    let sw;
    try {
      sw = await ensureServiceWorker();
    } catch (e) {
      status.textContent = `decoded ${names.length} file(s); service worker registration failed: ${e.message}${notes}`;
      return;
    }
    if (!sw) {
      status.textContent = `decoded ${names.length} file(s); service worker is not active yet.${notes}`;
      return;
    }
    const ack = await new Promise((resolve) => {
      const ch = new MessageChannel();
      ch.port1.onmessage = (e) => resolve(e.data || {});
      sw.postMessage({ type: "site-files", files }, [ch.port2]);
    });
    if (!ack.ok) {
      status.textContent = `decoded ${names.length} file(s); could not hand them to the service worker.${notes}`;
      return;
    }
    if (!entry) {
      frame.hidden = true;
      status.textContent = `site ready: ${names.length} file(s) decoded from the room; no HTML page to open. Files: ${names.join(", ")}${notes}`;
      return;
    }
    const src = SITE_BASE + encodeURI(entry);
    if (frame.getAttribute("src") !== src || frame.hidden) frame.src = src;
    frame.hidden = false;
    state.siteKey = key;
    status.textContent = `site ready: ${names.length} file(s) decoded from the room; entry ${entry}. HTML pages load their scripts, styles, images and wasm from the same room files.${notes}`;
  } catch (e) {
    status.textContent = `site failed: ${e.message}`;
  } finally {
    state.siteBusy = false;
    if (state.siteDirty) {
      state.siteDirty = false;
      setupSite();
    }
  }
}

if (isBrowser()) {
  window.addEventListener("DOMContentLoaded", () => {
    initProfile();
    const form = document.getElementById("chat-form");
    if (form) form.addEventListener("submit", sendChat);
    const profileForm = document.getElementById("profile-form");
    if (profileForm) profileForm.addEventListener("submit", (e) => {
      e.preventDefault();
      const input = document.getElementById("profile-name");
      if (!saveProfileName(input && input.value) && input) input.focus();
    });
    const keep = document.getElementById("keep-guest");
    if (keep) keep.addEventListener("click", keepGuest);
    const edit = document.getElementById("edit-profile");
    if (edit) edit.addEventListener("click", () => showWelcome(true));
    loadRoom();
  });
  window.addEventListener("hashchange", loadRoom);
  document.addEventListener("visibilitychange", () => {
    if (document.visibilityState === "visible") wakePoll();
  });
  window.addEventListener("online", wakePoll);
}

