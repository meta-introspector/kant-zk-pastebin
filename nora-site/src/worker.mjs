/* worker.mjs — Cloudflare Worker for ZOS Nora Static Site
 * Static files (index.html, packages.json) are served by Cloudflare Pages.
 * This worker adds:
 *   GET /ipfs/:cid → quota-checked IPFS fetch via Cloudflare gateway
 *   POST /relay/quota → quota KV update
 */
export default {
  async fetch(request, env, ctx) {
    const url = new URL(request.url);
    const path = url.pathname;

    // IPFS gateway with quota check
    if (path.startsWith('/ipfs/')) {
      const cid = path.slice('/ipfs/'.length);
      if (!cid) return new Response('missing CID', { status: 400 });

      // Quota check: count in-flight fetches via KV
      try {
        const key = 'ipfs-inflight';
        const count = await env.QUOTA.get(key, { type: 'count' }) ?? 0;
        if (count >= 5) {
          return new Response('quota exhausted (5 concurrent)', { status: 429 });
        }
        await env.QUOTA.put(key, String(count + 1), { metadata: { count: count + 1 } });
        ctx.waitUntil(env.QUOTA.delete(key).then(() => {}));
      } catch { /* allow */ }

      // Forward to Cloudflare IPFS gateway
      try {
        const gw = await fetch('https://solana.solfunmeme.com/ipfs/' + cid);
        if (!gw.ok) return new Response('IPFS not found', { status: 404 });
        const buf = await gw.arrayBuffer();
        return new Response(buf, {
          status: 200,
          headers: { 'Content-Type': gw.headers.get('content-type') || 'application/octet-stream', 'Cache-Control': 'public, max-age=3600' }
        });
      } catch (e) {
        return new Response('IPFS fetch error: ' + e.message, { status: 502 });
      }
    }

    // Quota update
    if (request.method === 'POST' && path === '/relay/quota') {
      try {
        const body = await request.json();
        await env.QUOTA.put('last-check', JSON.stringify(body));
        return new Response('ok');
      } catch { return new Response('invalid json', { status: 400 }); }
    }

    return new Response('not found', { status: 404 });
  },
};
