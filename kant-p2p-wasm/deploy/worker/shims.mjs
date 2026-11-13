// shims.mjs — what a Cloudflare Worker lacks that libp2p-websocket-websys wants.
//
// Two gaps, both discovered the hard way:
//
//  1. The transport asks the page for a "web context" only to get
//     `setInterval` for its buffered-amount tick. A page answers with a Window,
//     Node answers with nothing, and a Worker answers with nothing too — so a
//     Worker must declare the marker the crate probes for
//     (`globalThis.WorkerGlobalScope`) or the transport panics on the first
//     dial with `to have a window or worker context`.
//
//  2. Workers have no global `WebSocket` constructor; outbound sockets are
//     obtained by `fetch()`ing an http(s) URL with `Upgrade: websocket` and
//     taking `response.webSocket`. The wasm core calls `new WebSocket(url)`,
//     so a Worker needs a constructor-shaped adapter over that API. It has to
//     look enough like the browser one for web-sys: readyState, binaryType,
//     addEventListener, send, close.

export function installWorkerShims(global = globalThis) {
  if (typeof global.WorkerGlobalScope === "undefined") {
    global.WorkerGlobalScope = class WorkerGlobalScope {};
  }
  if (typeof global.window === "undefined" && typeof global.document !== "undefined") {
    global.window = global;
  }
  if (typeof global.WebSocket === "undefined") {
    global.WebSocket = makeWebSocket(global);
  }
  if (typeof global.setInterval === "undefined") {
    // Workers may have neither timers nor setInterval. A 1s self-rescheduling
    // timeout keeps the transport's tick alive; if setTimeout is also absent
    // the tick becomes a microtask, which is enough for the socket to work but
    // makes the tick a no-op in practice.
    global.setInterval = (fn, ms) => {
      let cancelled = false;
      let handle = 0;
      const tick = () => {
        if (cancelled) return;
        try { fn(); } finally { handle = global.setTimeout(tick, ms); }
      };
      handle = global.setTimeout(tick, ms);
      return handle;
    };
    global.clearInterval = (id) => global.clearTimeout(id);
  }
  if (typeof global.setTimeout === "undefined") {
    global.setTimeout = (fn) => {
      Promise.resolve().then(fn);
      return 0;
    };
    global.clearTimeout = () => {};
  }
}

function makeWebSocket(global) {
  return class WorkerWebSocket extends EventTarget {
    static CONNECTING = 0;
    static OPEN = 1;
    static CLOSING = 2;
    static CLOSED = 3;

    constructor(url) {
      super();
      this.url = String(url);
      this.readyState = 0;
      this.binaryType = "arraybuffer";
      this.bufferedAmount = 0;
      this._socket = null;
      this._connect();
    }

    async _connect() {
      const httpUrl = this.url.replace(/^ws:/, "http:").replace(/^wss:/, "https:");
      try {
        const response = await fetch(httpUrl, { headers: { Upgrade: "websocket" } });
        const socket = response.webSocket;
        if (!socket) {
          throw new Error(`upgrade rejected: HTTP ${response.status}`);
        }
        socket.accept();
        socket.binaryType = "arraybuffer";
        this._socket = socket;
        socket.addEventListener("message", (event) => {
          this.dispatchEvent(new MessageEvent("message", { data: event.data }));
        });
        socket.addEventListener("error", () => {
          this.dispatchEvent(new Event("error"));
        });
        socket.addEventListener("close", (event) => {
          this.readyState = 3;
          this.dispatchEvent(new CloseEvent("close", { code: event.code, reason: event.reason }));
        });
        this.readyState = 1;
        this.dispatchEvent(new Event("open"));
      } catch (error) {
        this.readyState = 3;
        this.dispatchEvent(new Event("error"));
        this.dispatchEvent(new CloseEvent("close", { code: 1006, reason: String(error.message) }));
      }
    }

    send(data) {
      if (!this._socket) throw new Error("socket is not open");
      this._socket.send(data);
    }

    close(code = 1000, reason = "") {
      this.readyState = 2;
      if (this._socket) this._socket.close(code, reason);
      this.readyState = 3;
    }
  };
}
