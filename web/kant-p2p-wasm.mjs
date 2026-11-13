// The Rust node, in the page.
//
// `p2p-wasm/kant_p2p_wasm.js` is wasm-bindgen output from `kant-p2p-wasm`, the
// same crate (and the same swarm, behaviour and driver) as the native
// `kant-p2p` binary. Nothing here re-implements the protocol; this module only
// turns the six wasm methods into something a page can await.
//
// A wasm node cannot listen: browsers expose no listening socket, so
// `libp2p-websocket-websys` is dial-only. Reachability therefore comes from a
// reservation on the relay (`<relay>/p2p/<relay-id>/p2p-circuit`), and that
// circuit address is what a peer dials to reach this tab. The relay carries the
// connection; it does not store the room.
import init, { KantP2p } from "./p2p-wasm/kant_p2p_wasm.js";

let ready = null;

/** Instantiate the module once per page. */
export function wasmReady() {
  ready ??= init();
  return ready;
}

/**
 * Start a node and wait until the relay accepted its circuit reservation.
 *
 * @param {object} opts
 * @param {string} opts.relay  relay multiaddr ending in `/p2p/<peer id>`,
 *   e.g. `/ip4/127.0.0.1/tcp/4102/ws/p2p/12D3Koo…`
 * @param {string} [opts.peer] default peer to post to / poll from
 * @param {Uint8Array} [opts.seed] 32 bytes, keeps the peer id across reloads
 * @param {number} [opts.timeoutMs] how long to wait for the reservation
 * @param {(msg: string) => void} [opts.log]
 */
export async function startNode({ relay, peer = null, seed = null, timeoutMs = 20000, log = () => {} }) {
  await wasmReady();
  const config = { relay };
  if (peer) config.peer = peer;
  if (seed) config.seed = seed;
  const node = new KantP2p(config);
  const me = node.peer_id();
  log(`node ${me.slice(0, 12)}… starting`);
  node.start();
  log(`reserving a circuit on the relay…`);
  await node.wait_for_reservation(timeoutMs);
  log(`circuit reserved: ${node.circuit_address()}`);
  return new WasmRoom(node, { log });
}

/** One running wasm node, with the room calls the page needs. */
export class WasmRoom {
  constructor(node, { log = () => {} } = {}) {
    this.node = node;
    this.log = log;
    this.cursor = 0;
  }

  get peerId() {
    return this.node.peer_id();
  }

  /** The address another node dials to reach this one, through the relay. */
  get circuitAddress() {
    return this.node.circuit_address();
  }

  async status() {
    return JSON.parse(await this.node.status());
  }

  async lastError() {
    return this.node.last_error();
  }

  /**
   * Append `lines` to `room` on `peer` (defaults to the configured peer).
   * The room lives on that peer; the relay only forwards.
   */
  async post(room, lines, peer = undefined) {
    const r = JSON.parse(await this.node.room_post(room, lines, peer || undefined));
    if (r.error) throw new Error(r.error);
    return r;
  }

  /** Everything in `room` on `peer` after `since`. */
  async lines(room, since = 0, peer = undefined) {
    const r = JSON.parse(await this.node.room_lines(room, since, peer || undefined));
    if (r.error) throw new Error(r.error);
    return r;
  }

  /**
   * Append to a room this node hosts. A node has no route to itself, so a tab
   * that hosts a room writes its own lines here — into the same mailbox a
   * peer's `post` reaches.
   */
  async hostPost(room, lines) {
    const r = JSON.parse(await this.node.room_local_post(room, lines));
    if (r.error) throw new Error(r.error);
    return r;
  }

  /** Read a room this node hosts, from a cursor. No network hop. */
  async hostLines(room, since = 0) {
    const r = JSON.parse(await this.node.room_local_lines(room, since));
    if (r.error) throw new Error(r.error);
    return r;
  }

  /**
   * Give a block to `peer`. Their store verifies the multihash before writing,
   * so this resolving means the bytes are now on the far side under `cid`.
   */
  async pushBlock(cid, bytes, peer = undefined) {
    await this.node.push_block(cid, bytes, peer || undefined);
    return cid;
  }

  /** Fetch a block by CID, verified against the CID before it is returned. */
  async fetchBlock(cid, peer = undefined) {
    const bytes = await this.node.fetch_block(cid, peer || undefined);
    return new Uint8Array(bytes);
  }

  /** Hand a block to this node so it can serve it to others. */
  provideBlock(cid, bytes) {
    this.node.provide_block(cid, bytes);
    return this.node.block_count();
  }
}
