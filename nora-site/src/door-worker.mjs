/* door-worker.mjs — Cloudflare Worker for ZOS Door WASM (static site edition)
 *
 * Endpoints:
 *   GET /door.wasm           → serves the compiled door-wasm.wasm (static asset)
 *   GET /door/api?url=…&…   → serves door render data (page fetch + spec parse)
 *   POST /relay/quota       → quota KV update
 *
 * The door-wasm binary is a static asset (dist/assets/door.wasm) or can be
 * served via env.ASSETS. The door-core wasm exposes the C ABI:
 *   door_alloc(len) -> ptr, door_free(ptr, len), door_render(spec_ptr, spec_len, page_ptr, page_len)
 * The client (demo-door-wasm-cf.html) uses these exports via WebAssembly.instantiate.
 */

export default {
  async fetch(request, env) {
    const url = new URL(request.url);
    const path = url.pathname;

    // Serve door.wasm from static assets (or env.ASSETS)
    if (path === '/door.wasm') {
      // Try to get the asset from the ASSETS binding
      try {
        const asset = await env.ASSETS.fetch(new Request('http://x/door.wasm'));
        if (asset.ok) return asset;
      } catch { /* fall through to env.ASSETS */ }
      try {
        const asset = await env.ASSETS.fetch('/door.wasm');
        if (asset.ok) return asset;
      } catch { /* fall through */ }
      return new Response('door.wasm asset not found', { status: 404 });
    }

    // Serve door.api endpoint — fetches a page and returns JSON for client-side WASM rendering
    if (path === '/door/api') {
      return handleDoorApi(request);
    }

    // Quota update endpoint
    if (request.method === 'POST' && path === '/relay/quota') {
      try {
        const body = await request.json();
        await env.QUOTA.put('last-check', JSON.stringify(body));
        return new Response(JSON.stringify({ ok: true }), {
          headers: { 'Content-Type': 'application/json' }
        });
      } catch { return new Response('invalid json', { status: 400 }); }
    }

    return new Response('not found', { status: 404 });
  },
};

async function handleDoorApi(request) {
  const params = Object.fromEntries(new URLSearchParams(url.search));
  const urlStr = params.url || '';
  const origin = params.origin || 'default';
  const cols = Number(params.cols) || 80;
  const rows = Number(params.rows) || 24;
  const from = Number(params.from) || 1;

  let pageText = '';
  let error = null;
  let links = [];

  try {
    const fetchUrl = new URL(urlStr);
    if (!fetchUrl.protocol) fetchUrl.protocol = 'https:';

    const resp = await fetch(fetchUrl, { timeout: 15000, redirect: 'follow' });
    if (!resp.ok) {
      error = `HTTP ${resp.status} fetching ${urlStr}`;
    } else {
      pageText = await resp.text();

      // Extract links naively (same-origin links relative to base)
      const base = fetchUrl.origin;
      const linkRegex = /<a\s+(?:[^>]*?\s+)?href="([^"]*)"/gi;
      let m;
      while ((m = linkRegex.exec(pageText)) !== null) {
        let href = m[1];
        if (href.startsWith('http')) {
          try {
            const u = new URL(href);
            if (u.origin === base) href = u.pathname + u.search + u.hash;
          } catch { /* skip */ }
        } else if (href.startsWith('/')) {
          href = href;
        } else if (href.startsWith('#') || href.startsWith('javascript:') || href.startsWith('mailto:')) {
          continue;
        } else {
          href = base + '/' + href;
        }
        if (href && !links.includes(href) && links.length < 20) links.push(href);
      }
    }
  } catch (e) {
    error = 'Fetch error: ' + (e && e.message ? e.message : String(e));
  }

  return new Response(
    JSON.stringify({
      url: urlStr,
      text: pageText,
      origin: origin,
      cols: cols,
      rows: rows,
      from: from,
      error: error,
      links: links,
    }),
    { headers: { 'Content-Type': 'application/json' } }
  );
}
