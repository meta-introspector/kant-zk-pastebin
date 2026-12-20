// kant-archive — serve archived results by raw IPFS CID from Workers assets.
//
// GET /                  list of archived CIDs
// GET /api/list          same list
// GET /ipfs/<cid>        raw bytes of the result (media type from manifest)
// GET /ipfs/<cid>?format=raw or Accept: application/vnd.ipld.raw
//                        trustless raw block response
//
// Assets layout (built by scripts/build-archive-worker.py):
//   /manifest.json       { "<cid>": { "type": "...", "bytes": N, "sha256": "..." } }
//   /files/<cid>         exact bytes of the result

const MANIFEST_TTL_MS = 15000;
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
  headers.set("Access-Control-Allow-Headers", "Accept, Content-Type");
  headers.set("Access-Control-Expose-Headers", "Content-Length, ETag, X-Ipfs-Roots, X-Ipfs-Sha256, X-Ipfs-Cid");
  return headers;
}

function json(status, obj) {
  return Response.json(obj, { status, headers: cors(new Headers({ "Cache-Control": "no-store" })) });
}

export default {
  async fetch(request, env) {
    const url = new URL(request.url);
    if (request.method === "OPTIONS") {
      return new Response(null, { status: 204, headers: cors(new Headers({ "Access-Control-Max-Age": "86400" })) });
    }
    if (request.method !== "GET" && request.method !== "HEAD") {
      return new Response("method not allowed\n", {
        status: 405,
        headers: cors(new Headers({ "Content-Type": "text/plain" })),
      });
    }
    if (url.pathname === "/" || url.pathname === "/api/list") {
      const man = await manifest(env);
      const cids = Object.keys(man);
      return Response.json(
        { service: "kant archive ipfs", count: cids.length, cids },
        { headers: cors(new Headers({ "Cache-Control": "no-store" })) },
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
    const man = await manifest(env);
    const meta = man[cid];
    if (!meta) return json(404, { error: "cid is not archived here", cid });
    const res = await env.ASSETS.fetch(new Request(new URL(`/files/${cid}`, url.origin).toString()));
    if (!res.ok) return json(500, { error: "archived but file missing in assets", cid });
    const wantsRaw =
      url.searchParams.get("format") === "raw" ||
      (request.headers.get("Accept") || "").includes(RAW_TYPE);
    const h = cors(new Headers());
    h.set("Content-Type", wantsRaw ? RAW_TYPE : meta.type || "application/octet-stream");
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
