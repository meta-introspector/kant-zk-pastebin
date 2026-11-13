/* tslint:disable */
/* eslint-disable */

export class KantP2p {
    free(): void;
    [Symbol.dispose](): void;
    block_count(): number;
    /**
     * The address a peer dials to reach this node through the relay.
     */
    circuit_address(): string | undefined;
    /**
     * Fetch a block, verifying it against the CID before returning it. With no
     * `peer` argument the one from the constructor is used.
     */
    fetch_block(cid: string, peer?: string | null): Promise<Uint8Array>;
    /**
     * A block already in this node's memory.
     */
    get_block(cid: string): Uint8Array | undefined;
    /**
     * The last outbound error the swarm reported, if any.
     */
    last_error(): Promise<string | undefined>;
    /**
     * `config` is an object:
     * `{ relay: "/dns4/relay.example/tcp/443/tls/ws/p2p/12D3…",
     *     peer?: "12D3…",  // the node to ask by default
     *     seed?: Uint8Array(32) }`  // keeps the peer id across reloads
     */
    constructor(config: any);
    /**
     * Peer id of this node, stable when a seed was supplied.
     */
    peer_id(): string;
    /**
     * Dial one address with a throwaway swarm and report what happened.
     * Exists because a wasm page has no stderr: without this, "the socket
     * never opened" and "the reservation was refused" look identical.
     */
    probe_dial(addr: string): Promise<string>;
    /**
     * Reserve a slot on `relay` with a throwaway swarm and return the first
     * listen address it reports. Isolates "the reservation never started"
     * from "the node is configured wrong".
     */
    probe_reserve(relay: string): Promise<string>;
    /**
     * Hand a block to the node so it can serve it. Verified like any other
     * write: bytes that do not hash to the CID are refused.
     */
    provide_block(cid: string, data: Uint8Array): void;
    /**
     * Give a block to `peer` (default: the constructor's peer) over the
     * circuit. Their store verifies the multihash, so this resolves only when
     * the bytes are on the far side under that CID — which is what makes a
     * browser publish land in the pastebin's own store.
     */
    push_block(cid: string, data: Uint8Array, peer?: string | null): Promise<void>;
    /**
     * Everything posted to `room` on `peer` after `since` (a line count, the
     * same cursor `room_post` returns). Polling this is the whole read path.
     */
    room_lines(room: string, since: number, peer?: string | null): Promise<string>;
    /**
     * Read a room this node hosts, from a cursor. No network hop: the mailbox
     * is already in this process.
     */
    room_local_lines(room: string, since: number): Promise<string>;
    /**
     * Append lines to a room *this* node hosts. A tab that hosts a room has
     * no route to itself, so this is how its own lines enter the same mailbox
     * a peer's `room_post` reaches.
     */
    room_local_post(room: string, lines: string[]): Promise<string>;
    /**
     * Append `lines` to `room` on `peer` (default: the constructor's peer),
     * reached through the relay circuit. The room lives on that peer, not on
     * the relay: the relay only carries the connection, so there is nothing
     * to trust in the middle and nothing stored there to leak.
     *
     * Returns the responder's `RoomResponse` as JSON:
     * `{cursor, lines: [], accepted, truncated, error}`.
     */
    room_post(room: string, lines: string[], peer?: string | null): Promise<string>;
    /**
     * Build the swarm and start the driver on the wasm executor. Returns once
     * the loop is spawned; the reservation lands asynchronously, so call
     * `wait_for_reservation` before telling anyone this node is reachable.
     */
    start(): void;
    /**
     * JSON: peer id, circuit address, counters. Cheap enough to poll.
     */
    status(): Promise<string>;
    /**
     * Resolve once the relay accepted a reservation.
     */
    wait_for_reservation(timeout_ms: number): Promise<void>;
}

export type InitInput = RequestInfo | URL | Response | BufferSource | WebAssembly.Module;

export interface InitOutput {
    readonly memory: WebAssembly.Memory;
    readonly __wbg_kantp2p_free: (a: number, b: number) => void;
    readonly kantp2p_block_count: (a: number) => number;
    readonly kantp2p_circuit_address: (a: number) => [number, number];
    readonly kantp2p_fetch_block: (a: number, b: number, c: number, d: number, e: number) => any;
    readonly kantp2p_get_block: (a: number, b: number, c: number) => [number, number, number, number];
    readonly kantp2p_last_error: (a: number) => any;
    readonly kantp2p_new: (a: any) => [number, number, number];
    readonly kantp2p_peer_id: (a: number) => [number, number];
    readonly kantp2p_probe_dial: (a: number, b: number, c: number) => any;
    readonly kantp2p_probe_reserve: (a: number, b: number, c: number) => any;
    readonly kantp2p_provide_block: (a: number, b: number, c: number, d: number, e: number) => [number, number];
    readonly kantp2p_push_block: (a: number, b: number, c: number, d: number, e: number, f: number, g: number) => any;
    readonly kantp2p_room_lines: (a: number, b: number, c: number, d: number, e: number, f: number) => any;
    readonly kantp2p_room_local_lines: (a: number, b: number, c: number, d: number) => any;
    readonly kantp2p_room_local_post: (a: number, b: number, c: number, d: number, e: number) => any;
    readonly kantp2p_room_post: (a: number, b: number, c: number, d: number, e: number, f: number, g: number) => any;
    readonly kantp2p_start: (a: number) => [number, number];
    readonly kantp2p_status: (a: number) => any;
    readonly kantp2p_wait_for_reservation: (a: number, b: number) => any;
    readonly wasm_bindgen_3ee0e53167c98a53___closure__destroy___dyn_core_14224ea893c4cc80___ops__function__FnMut__web_sys_d17f06a2ce7c82cb___features__gen_CloseEvent__CloseEvent____Output_______: (a: number, b: number) => void;
    readonly wasm_bindgen_3ee0e53167c98a53___closure__destroy___dyn_core_14224ea893c4cc80___ops__function__FnMut__wasm_bindgen_3ee0e53167c98a53___JsValue____Output_______: (a: number, b: number) => void;
    readonly wasm_bindgen_3ee0e53167c98a53___closure__destroy___dyn_core_14224ea893c4cc80___ops__function__FnMut_____Output_______: (a: number, b: number) => void;
    readonly wasm_bindgen_3ee0e53167c98a53___convert__closures_____invoke___wasm_bindgen_3ee0e53167c98a53___JsValue__wasm_bindgen_3ee0e53167c98a53___JsValue_____: (a: number, b: number, c: any, d: any) => void;
    readonly wasm_bindgen_3ee0e53167c98a53___convert__closures_____invoke___web_sys_d17f06a2ce7c82cb___features__gen_CloseEvent__CloseEvent_____: (a: number, b: number, c: any) => void;
    readonly wasm_bindgen_3ee0e53167c98a53___convert__closures_____invoke___wasm_bindgen_3ee0e53167c98a53___JsValue_____: (a: number, b: number, c: any) => void;
    readonly wasm_bindgen_3ee0e53167c98a53___convert__closures_____invoke______: (a: number, b: number) => void;
    readonly __wbindgen_malloc: (a: number, b: number) => number;
    readonly __wbindgen_realloc: (a: number, b: number, c: number, d: number) => number;
    readonly __wbindgen_exn_store: (a: number) => void;
    readonly __externref_table_alloc: () => number;
    readonly __wbindgen_externrefs: WebAssembly.Table;
    readonly __wbindgen_free: (a: number, b: number, c: number) => void;
    readonly __externref_table_dealloc: (a: number) => void;
    readonly __wbindgen_start: () => void;
}

export type SyncInitInput = BufferSource | WebAssembly.Module;

/**
 * Instantiates the given `module`, which can either be bytes or
 * a precompiled `WebAssembly.Module`.
 *
 * @param {{ module: SyncInitInput }} module - Passing `SyncInitInput` directly is deprecated.
 *
 * @returns {InitOutput}
 */
export function initSync(module: { module: SyncInitInput } | SyncInitInput): InitOutput;

/**
 * If `module_or_path` is {RequestInfo} or {URL}, makes a request and
 * for everything else, calls `WebAssembly.instantiate` directly.
 *
 * @param {{ module_or_path: InitInput | Promise<InitInput> }} module_or_path - Passing `InitInput` directly is deprecated.
 *
 * @returns {Promise<InitOutput>}
 */
export default function __wbg_init (module_or_path?: { module_or_path: InitInput | Promise<InitInput> } | InitInput | Promise<InitInput>): Promise<InitOutput>;
