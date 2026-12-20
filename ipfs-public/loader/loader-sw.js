// loader-sw.js — service worker for the room's virtual site.
// The loader page decodes every file of the room in the browser, then sends
// the plaintext map here.  Requests under /v/ answer from that map with the
// right content type, so HTML pages load their relative scripts, styles,
// images and wasm like a normal web site.  Nothing is stored on a server.

const FILES = new Map(); // path -> { mime, body }
const PREFIX = "/v/";

self.addEventListener("install", () => self.skipWaiting());
self.addEventListener("activate", (event) => event.waitUntil(self.clients.claim()));

self.addEventListener("message", (event) => {
  const data = event.data || {};
  const port = event.ports && event.ports[0];
  if (data.type === "site-files") {
    FILES.clear();
    for (const [p, f] of Object.entries(data.files || {})) {
      FILES.set(cleanPath(p), f);
    }
    if (port) port.postMessage({ ok: true, count: FILES.size });
  } else if (data.type === "site-clear") {
    FILES.clear();
    if (port) port.postMessage({ ok: true, count: 0 });
  }
});

function cleanPath(raw) {
  const parts = [];
  for (const seg of String(raw).split("/")) {
    if (!seg || seg === ".") continue;
    if (seg === "..") { parts.pop(); continue; }
    parts.push(seg);
  }
  return parts.join("/");
}

function notFound(path) {
  return new Response(`not found in room site: ${path}\n`, {
    status: 404,
    headers: {
      "Content-Type": "text/plain; charset=utf-8",
      "Cache-Control": "no-store",
      "Access-Control-Allow-Origin": "*",
    },
  });
}

self.addEventListener("fetch", (event) => {
  const req = event.request;
  const url = new URL(req.url);
  if (url.origin !== self.location.origin) return;
  if (url.pathname !== "/v" && !url.pathname.startsWith(PREFIX)) return;
  event.respondWith(serve(req, url));
});

async function serve(req, url) {
  if (req.method === "OPTIONS") {
    return new Response(null, {
      status: 204,
      headers: {
        "Access-Control-Allow-Origin": "*",
        "Access-Control-Allow-Methods": "GET, HEAD, OPTIONS",
        "Access-Control-Allow-Headers": "Content-Type, Range, Accept",
      },
    });
  }
  if (req.method !== "GET" && req.method !== "HEAD") {
    return new Response("method not allowed\n", { status: 405, headers: { "Content-Type": "text/plain; charset=utf-8" } });
  }
  const raw = url.pathname.slice(PREFIX.length);
  let decoded;
  try { decoded = decodeURIComponent(raw); } catch { decoded = raw; }
  let rel = cleanPath(decoded);
  if (!rel || decoded.endsWith("/")) rel = cleanPath(rel + "/index.html");
  const entry = FILES.get(rel);
  if (!entry) return notFound("/" + rel);
  const body = entry.body instanceof Uint8Array ? entry.body : new Uint8Array(entry.body);
  const headers = {
    "Content-Type": entry.mime || "application/octet-stream",
    "Content-Length": String(body.byteLength),
    "Cache-Control": "no-store",
    "Access-Control-Allow-Origin": "*",
  };
  return new Response(req.method === "HEAD" ? null : body, { status: 200, headers });
}
