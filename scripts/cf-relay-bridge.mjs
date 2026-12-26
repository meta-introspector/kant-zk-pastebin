#!/usr/bin/env node
// A websocket bridge in front of the libp2p relay's ws listener, so a
// Cloudflare tunnel can carry the relay socket to a browser served from a CF
// origin.
//
// Why it is needed: `solana.solfunmeme.com` — the address the relay advertises
// — resolves to a private `192.168.68.x` even from 1.1.1.1, and to `127.0.0.1`
// through /etc/hosts. A page served from a public CF origin therefore cannot
// dial it: Chrome blocks the request (`ERR_BLOCKED_BY_LOCAL_NETWORK_ACCESS_CHECKS`,
// a public page touching a private address) and the address is not routable
// from the internet anyway. A tunnel gives the relay a genuinely public
// hostname; this bridge is what the tunnel points at.
//
// Why a bridge and not a raw TCP passthrough: the relay's ws listener speaks
// HTTP/1.1 and closes on a plain GET, so cloudflared's origin leg reports
// `502 ... EOF` when it is handed the socket directly. Terminating the browser
// websocket here and opening a fresh one to the relay means the origin only
// ever sees a clean handshake this process made.
//
//   RELAY_PORT=4102 BRIDGE_PORT=4182 node scripts/cf-relay-bridge.mjs
//
// Nothing here is part of a deploy: it exists to prove the rung, and it only
// listens on loopback.

import http from "node:http";
import { WebSocket, WebSocketServer } from "ws";

const relayPort = Number(process.env.RELAY_PORT ?? 4102);
const bridgePort = Number(process.env.BRIDGE_PORT ?? 4182);
const relayPath = process.env.RELAY_PATH ?? "/";

const server = http.createServer((_req, res) => {
  res.writeHead(426, { "content-type": "text/plain", upgrade: "websocket" });
  res.end("this port carries the relay websocket only\n");
});

const wss = new WebSocketServer({ noServer: true });

server.on("upgrade", (req, socket, head) => {
  wss.handleUpgrade(req, socket, head, (client) => {
    const upstream = new WebSocket(`ws://127.0.0.1:${relayPort}${relayPath}`, {
      // libp2p ws carries its own protocol; leaving this off keeps the
      // handshake identical to what a browser does against the relay.
      perMessageDeflate: false,
    });
    const queued = [];
    client.on("message", (data, isBinary) => {
      if (upstream.readyState === WebSocket.OPEN) upstream.send(data, { binary: isBinary });
      else queued.push([data, isBinary]);
    });
    upstream.on("open", () => {
      for (const [data, isBinary] of queued.splice(0)) upstream.send(data, { binary: isBinary });
    });
    upstream.on("message", (data, isBinary) => {
      if (client.readyState === WebSocket.OPEN) client.send(data, { binary: isBinary });
    });
    const close = () => {
      client.close();
      upstream.close();
    };
    client.on("close", close);
    upstream.on("close", close);
    client.on("error", close);
    upstream.on("error", close);
  });
});

server.listen(bridgePort, "127.0.0.1", () => {
  console.log(`ws bridge 127.0.0.1:${bridgePort} -> ws://127.0.0.1:${relayPort}${relayPath}`);
});

for (const sig of ["SIGINT", "SIGTERM"]) {
  process.on(sig, () => server.close(() => process.exit(0)));
}
