// ipfs-public — serve the published IPFS files from Cloudflare Workers assets.
// GET /ipfs/<cid> returns the file bytes with the published content type.
// With format=raw or Accept: application/vnd.ipld.raw it is a trustless raw
// gateway response (our files are raw CIDs, so the bytes are the block).
// GET / and /api/list return the list of published CIDs.
// CORS is open so browser IPFS clients and checkers can read blocks.
// The same Worker also serves the Kant relay under /relay/ (same origin as
// the loader and the IPFS files, so browsers need no cross-origin request).
import { handleRelay, Room } from "./relay.js";
export { Room };

// A warm isolate must not keep an old manifest after a new deploy.
const MANIFEST_TTL_MS = 15000;
const EMPTY_RAW_CID = "bafkqaaa";
const RAW_TYPE = "application/vnd.ipld.raw";
let manifestCache = null;
let manifestAt = 0;

async function manifest(env) {
  const now = Date.now();
  if (manifestCache && now - manifestAt < MANIFEST_TTL_MS) return manifestCache;
  const res = await env.ASSETS.fetch("https://assets.local/manifest.json");
  if (!res.ok) return manifestCache || {};
  manifestCache = await res.json();
  manifestAt = now;
  return manifestCache;
}

function cors(headers) {
  headers.set("Access-Control-Allow-Origin", "*");
  headers.set("Access-Control-Allow-Methods", "GET, HEAD, OPTIONS");
  headers.set("Access-Control-Allow-Headers", "Accept, Range, Content-Type");
  headers.set("Access-Control-Expose-Headers", "Content-Length, Content-Range, ETag, X-Ipfs-Roots, X-Ipfs-Sha256, X-Ipfs-Cid");
  return headers;
}

function json(status, obj) {
  return Response.json(obj, { status, headers: cors(new Headers({ "Cache-Control": "no-store" })) });
}

export default {
  async fetch(request, env) {
    const url = new URL(request.url);
    if (url.pathname === "/relay" || url.pathname.startsWith("/relay/")) {
      return handleRelay(request, env);
    }
    if (url.pathname === "/favicon.ico") {
      return new Response(null, { status: 204, headers: cors(new Headers({ "Cache-Control": "public, max-age=86400" })) });
    }
    if (request.method === "OPTIONS") {
      return new Response(null, { status: 204, headers: cors(new Headers({ "Access-Control-Max-Age": "86400" })) });
    }
    if (request.method !== "GET" && request.method !== "HEAD") {
      return new Response("method not allowed\n", {
        status: 405,
        headers: cors(new Headers({ "Content-Type": "text/plain" })),
      });
    }
    if (url.pathname === "/loader-sw.js") {
      const res = await env.ASSETS.fetch(new Request(new URL("/loader-sw.js", url.origin).toString()));
      if (!res.ok) {
        return new Response("loader-sw asset missing\n", { status: 404, headers: cors(new Headers({ "Content-Type": "text/plain" })) });
      }
      const h = cors(new Headers(res.headers));
      h.set("Content-Type", "text/javascript; charset=utf-8");
      h.set("Cache-Control", "no-cache");
      return new Response(request.method === "HEAD" ? null : res.body, { status: 200, headers: h });
    }
    if (url.pathname === "/loader" || url.pathname === "/loader/" || url.pathname === "/loader.html" || url.pathname === "/loader.js") {
      const assetPath = url.pathname.endsWith(".js") ? "/loader.js" : "/loader.html";
      const res = await env.ASSETS.fetch(new Request(new URL(assetPath, url.origin).toString()));
      if (!res.ok) {
        return new Response("loader asset missing\n", { status: 404, headers: cors(new Headers({ "Content-Type": "text/plain" })) });
      }
      const h = cors(new Headers(res.headers));
      h.set("Content-Type", assetPath.endsWith(".js") ? "text/javascript; charset=utf-8" : "text/html; charset=utf-8");
      h.set("Cache-Control", "no-cache");
      return new Response(request.method === "HEAD" ? null : res.body, { status: 200, headers: h });
    }
    if (url.pathname === "/" || url.pathname === "/api/list") {
      const man = await manifest(env);
      const cids = Object.keys(man);
      return Response.json(
        { service: "zos ipfs public", count: cids.length, cids },
        { headers: cors(new Headers({ "Cache-Control": "no-store" })) }
      );
    }
    const m = url.pathname.match(/^\/ipfs\/([A-Za-z0-9]+)\/?$/);
    if (!m) {
      return new Response("not found: GET /ipfs/<cid>\n", {
        status: 404,
        headers: cors(new Headers({ "Content-Type": "text/plain" })),
      });
    }
    const cid = m[1];
    const wantsRaw =
      url.searchParams.get("format") === "raw" ||
      (request.headers.get("Accept") || "").includes(RAW_TYPE);
    if (cid === EMPTY_RAW_CID) {
      const h = cors(new Headers({ "Content-Type": RAW_TYPE, "Cache-Control": "public, max-age=31536000, immutable", "X-Ipfs-Roots": cid, "ETag": `"${cid}"` }));
      return new Response(request.method === "HEAD" ? null : new Uint8Array(0), { status: 200, headers: h });
    }
    const man = await manifest(env);
    const meta = man[cid];
    if (!meta) {
      return json(404, { error: "cid is not published here", cid });
    }
    const res = await env.ASSETS.fetch(new Request(new URL(`/files/${cid}`, url.origin).toString()));
    if (!res.ok) {
      return json(500, { error: "published but file missing in assets", cid });
    }
    const h = cors(new Headers());
    h.set("Content-Type", wantsRaw ? RAW_TYPE : (meta.type || "application/octet-stream"));
    h.set("Content-Length", String(meta.bytes));
    h.set("Cache-Control", "public, max-age=31536000, immutable");
    h.set("ETag", `"${cid}"`);
    h.set("X-Ipfs-Roots", cid);
    h.set("X-Ipfs-Cid", cid);
    h.set("X-Content-Type-Options", "nosniff");
    if (meta.sha256) h.set("X-Ipfs-Sha256", meta.sha256);
    return new Response(request.method === "HEAD" ? null : res.body, { status: 200, headers: h });
  },
};
