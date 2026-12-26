// kant-pastebin-demo — download page, browser wasm demo, and server-side wasm demo.
//
// GET  /api/health              liveness + wasm build info
// GET  /api/wasm/demo?text=...  run the pastebin wasm core in the Cloudflare Worker
// POST /api/wasm/demo           same, with the request body as the input bytes
// GET  /api/release             release manifest (links + checksums)
// POST /api/paste               save a paste (text body), wasm CID + stored text
// GET  /api/paste/<cid>         read a saved paste back, verify its wasm CID
// GET  /api/search?q=...        search saved pastes with the wasm search core
// GET  /*                       static assets (download page, wasm, installer)

import {
  initSync,
  wasm_cid_of_bytes,
  wasm_unixfs_cid,
  wasm_chunk_plan,
  wasm_unixfs_plan,
  wasm_unixfs_root_block,
  wasm_encrypt_chunk,
  wasm_decrypt_chunk,
  search_pastes,
} from "./pastebin_wasm.js";
import wasmModule from "./pastebin_wasm_bg.wasm";

initSync({ module: wasmModule });

const encoder = new TextEncoder();
const MAX_PASTE_BYTES = 65_536;

// Demo-only fixed key/nonce for the AES-GCM round-trip check.
const DEMO_SECRET = Uint8Array.from({ length: 32 }, (_, i) => i + 7);
const DEMO_NONCE = Uint8Array.from({ length: 12 }, (_, i) => i + 1);

function demoFromBytes(bytes) {
  const root = wasm_unixfs_root_block(bytes);
  const plan = JSON.parse(wasm_unixfs_plan(bytes));
  const ciphertext = wasm_encrypt_chunk(DEMO_SECRET, DEMO_NONCE, 0, bytes);
  const plaintext = wasm_decrypt_chunk(DEMO_SECRET, DEMO_NONCE, 0, ciphertext);
  const decrypt_ok =
    plaintext.length === bytes.length && plaintext.every((b, i) => b === bytes[i]);
  return {
    engine: "cloudflare-worker",
    wasm: "pastebin_wasm_bg.wasm",
    bytes: bytes.length,
    cid: wasm_cid_of_bytes(bytes),
    unixfs_cid: wasm_unixfs_cid(bytes),
    chunk_plan: Array.from(wasm_chunk_plan(bytes.length)),
    leaves: plan.leaves.length,
    root_block_bytes: root.length,
    encrypted_bytes: ciphertext.length,
    decrypt_ok,
  };
}

// Small paste store for the demo: in-isolate map + Cloudflare cache API, so
// saved pastes are readable back across isolates without extra bindings.
const mem = new Map();
const storeKey = (key) => new Request("https://kant-pastebin-demo.internal/" + key);
const hasCache = () => typeof caches !== "undefined" && caches && caches.default;

async function storeGet(key) {
  if (mem.has(key)) return mem.get(key);
  if (!hasCache()) return null;
  try {
    const res = await caches.default.match(storeKey(key));
    if (!res) return null;
    const text = await res.text();
    mem.set(key, text);
    return text;
  } catch {
    return null;
  }
}

async function storePut(key, value) {
  mem.set(key, value);
  if (!hasCache()) return;
  try {
    await caches.default.put(
      storeKey(key),
      new Response(value, {
        status: 200,
        headers: { "Content-Type": "application/json", "Cache-Control": "public, max-age=86400" },
      }),
    );
  } catch {
    // Cache is best effort for the demo; the map still holds the value.
  }
}

async function readIndex() {
  const raw = await storeGet("index.json");
  if (!raw) return [];
  try {
    const parsed = JSON.parse(raw);
    return Array.isArray(parsed) ? parsed : [];
  } catch {
    return [];
  }
}

function json(body, status = 200) {
  return Response.json(body, {
    status,
    headers: { "Cache-Control": "no-store" },
  });
}

export default {
  async fetch(request, env) {
    const url = new URL(request.url);

    if (url.pathname === "/api/health") {
      return json({
        ok: true,
        service: "kant-pastebin-demo",
        wasm: "pastebin_wasm_bg.wasm",
        exports: [
          "wasm_cid_of_bytes",
          "wasm_unixfs_cid",
          "wasm_chunk_plan",
          "wasm_unixfs_plan",
          "wasm_unixfs_root_block",
          "wasm_encrypt_chunk",
          "wasm_decrypt_chunk",
          "search_pastes",
        ],
        routes: ["/api/wasm/demo", "/api/paste", "/api/paste/<cid>", "/api/search"],
      });
    }

    if (url.pathname === "/api/wasm/demo") {
      let bytes;
      if (request.method === "POST") {
        const body = await request.arrayBuffer();
        bytes = new Uint8Array(body);
        if (bytes.length === 0) bytes = encoder.encode(url.searchParams.get("text") || "");
      } else if (request.method === "GET") {
        bytes = encoder.encode(url.searchParams.get("text") || "kant-pastebin wasm demo");
      } else {
        return json({ ok: false, error: "method not allowed" }, 405);
      }
      try {
        return json({ ok: true, ...demoFromBytes(bytes) });
      } catch (err) {
        return json({ ok: false, error: String(err?.message ?? err) }, 500);
      }
    }

    if (url.pathname === "/api/paste" && request.method === "POST") {
      let text;
      const contentType = request.headers.get("content-type") || "";
      if (contentType.includes("application/json")) {
        const body = await request.json().catch(() => ({}));
        text = typeof body.text === "string" ? body.text : "";
      } else {
        text = await request.text();
      }
      const bytes = encoder.encode(text);
      if (bytes.length === 0) return json({ ok: false, error: "paste text is empty" }, 400);
      if (bytes.length > MAX_PASTE_BYTES) {
        return json({ ok: false, error: `paste is larger than ${MAX_PASTE_BYTES} bytes` }, 413);
      }
      try {
        const info = demoFromBytes(bytes);
        const record = { cid: info.cid, text, bytes: info.bytes, ts: Date.now() };
        await storePut(`paste/${info.cid}`, JSON.stringify(record));
        const index = await readIndex();
        if (!index.some((row) => row.id === info.cid)) {
          const title = text.split(/\r?\n/, 1)[0].slice(0, 80);
          index.push({
            id: info.cid,
            title,
            description: null,
            keywords: [],
            timestamp: new Date(record.ts).toISOString(),
            size: info.bytes,
          });
          await storePut("index.json", JSON.stringify(index));
        }
        return json({
          ok: true,
          cid: info.cid,
          unixfs_cid: info.unixfs_cid,
          bytes: info.bytes,
          chunk_plan: info.chunk_plan,
          url: "/api/paste/" + info.cid,
        });
      } catch (err) {
        return json({ ok: false, error: String(err?.message ?? err) }, 500);
      }
    }

    const pasteMatch = url.pathname.match(/^\/api\/paste\/(b[a-z2-7]+)$/);
    if (pasteMatch && request.method === "GET") {
      const cid = pasteMatch[1];
      const raw = await storeGet(`paste/${cid}`);
      if (!raw) return json({ ok: false, error: "paste not found", cid }, 404);
      try {
        const record = JSON.parse(raw);
        const verified = wasm_cid_of_bytes(encoder.encode(record.text)) === cid;
        return json({
          ok: true,
          cid,
          text: record.text,
          bytes: record.bytes,
          ts: record.ts,
          verified,
          url: "/api/paste/" + cid,
        });
      } catch (err) {
        return json({ ok: false, error: String(err?.message ?? err) }, 500);
      }
    }

    if (url.pathname === "/api/search" && request.method === "GET") {
      const q = (url.searchParams.get("q") || "").trim();
      if (!q) return json({ ok: true, query: "", total: 0, results: [] });
      try {
        const index = await readIndex();
        const contents = {};
        for (const doc of index) {
          const raw = await storeGet(`paste/${doc.id}`);
          if (!raw) continue;
          try {
            contents[doc.id] = JSON.parse(raw).text;
          } catch {
            // Skip unreadable records.
          }
        }
        const result = JSON.parse(
          search_pastes(
            JSON.stringify({
              q,
              mode: url.searchParams.get("mode") || "any",
              scope: url.searchParams.get("scope") || "all",
              limit: 50,
              docs: index,
              contents,
            }),
          ),
        );
        return json({ ok: true, ...result });
      } catch (err) {
        return json({ ok: false, error: String(err?.message ?? err) }, 500);
      }
    }

    if (url.pathname === "/api/release") {
      const res = await env.ASSETS.fetch(new Request(new URL("/site.json", url.origin).toString()));
      if (!res.ok) return json({ ok: false, error: "site.json missing" }, 404);
      return json({ ok: true, ...(await res.json()) });
    }

    return env.ASSETS.fetch(request);
  },
};
