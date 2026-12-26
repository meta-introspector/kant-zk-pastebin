// worker.mjs — the Kant libp2p node, running on Cloudflare.
//
// This is the *same* wasm artifact the browser loads (`kant_p2p_wasm`); the
// only Worker-specific parts are in shims.mjs. That is the point of the whole
// exercise: a page, a Worker and a chroot server all speak /kant/block/1, and
// the Worker is reachable in the swarm the same way a page is — by reserving a
// slot on the relay and being dialled through a circuit.
//
// Routes:
//   GET  /                    who this node is and where its circuit lives
//   GET  /p2p/status          counters from the driver loop
//   GET  /p2p/block/<cid>     fetch a block from a peer over the relay
//   PUT  /p2p/block/<cid>     hand this node a block to serve (token-gated)
//
// Vars/secrets (wrangler.toml):
//   RELAY_ADDR      /dns4/relay.example/tcp/443/tls/ws/p2p/12D3… (required)
//   PEER_ADDR       default peer to ask, so a caller can omit ?peer=
//   P2P_WRITE_TOKEN secret; without it PUT is refused, because a Worker is on
//                   the public internet and an unauthenticated block write is
//                   a cache-poisoning vector, not a feature.

import { KantP2p } from "./pkg/kant_p2p_wasm.js";
import { installWorkerShims } from "./shims.mjs";

installWorkerShims();

// One node per isolate: the Durable Object machinery is not needed to answer
// blocks, and per-isolate state keeps the Worker cheap. A request that lands
// on a cold isolate pays the reservation latency, which is why `wait_for_
// reservation` is only awaited on demand rather than on every request.
let instance = null;
let starting = null;

async function node(env) {
  if (instance) return instance;
  if (!env.RELAY_ADDR) throw new Error("RELAY_ADDR is not configured");
  starting ??= (async () => {
    const created = new KantP2p({ relay: env.RELAY_ADDR, peer: env.PEER_ADDR || undefined });
    created.start();
    instance = created;
    return created;
  })();
  return starting;
}

const json = (value, status = 200) =>
  new Response(JSON.stringify(value, null, 2), {
    status,
    headers: { "content-type": "application/json; charset=utf-8" },
  });

export default {
  async fetch(request, env) {
    const url = new URL(request.url);
    try {
      if (url.pathname === "/" || url.pathname === "/p2p") {
        const live = await node(env);
        return json({
          peer_id: live.peer_id(),
          circuit: live.circuit_address(),
          relay: env.RELAY_ADDR,
          protocol: "/kant/block/1",
          worker: true,
        });
      }

      if (url.pathname === "/p2p/status") {
        const live = await node(env);
        return new Response(await live.status(), {
          headers: { "content-type": "application/json; charset=utf-8" },
        });
      }

      const blockMatch = url.pathname.match(/^\/p2p\/block\/([^/]+)$/);
      if (blockMatch) {
        const cid = decodeURIComponent(blockMatch[1]);
        const live = await node(env);
        if (request.method === "GET") {
          const peer = url.searchParams.get("peer") || undefined;
          await live.wait_for_reservation(15000);
          const bytes = await live.fetch_block(cid, peer);
          return new Response(new Uint8Array(bytes), {
            headers: {
              "content-type": "application/vnd.ipld.raw",
              "x-cid": cid,
            },
          });
        }
        if (request.method === "PUT" || request.method === "POST") {
          if (!env.P2P_WRITE_TOKEN) {
            return json({ error: "block writes are disabled (P2P_WRITE_TOKEN unset)" }, 403);
          }
          const given = request.headers.get("x-ipfs-token") || "";
          if (given !== env.P2P_WRITE_TOKEN) {
            return json({ error: "bad token" }, 403);
          }
          const data = new Uint8Array(await request.arrayBuffer());
          live.provide_block(cid, Array.from(data));
          return json({ cid, bytes: data.length, stored: true });
        }
        return json({ error: "method not allowed" }, 405);
      }

      return json({ error: "not found" }, 404);
    } catch (error) {
      // A wasm exception arrives as a string, not an Error object; stringify
      // defensively so a failed fetch never returns an empty 500.
      return json({ error: String(error && error.message ? error.message : error) }, 502);
    }
  },
};
