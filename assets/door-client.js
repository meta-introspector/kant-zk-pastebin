// The browser side of a door: fetch the page's text, draw the frame here.
//
// The server offers `/door/api` — the page's text, the window, and the links in
// it — and `door.wasm`, which is `door-core` built for wasm. So this file does
// what `scripts/door-wasm.mjs` does in a terminal, with `fetch` instead of
// `node:fs`: the host gets the bytes, the module lays them out. The frame in the
// browser and the frame `curl` gets are drawn by the same code.
//
// The ABI is `door-wasm`'s: `door_alloc(len) -> ptr`, `door_free(ptr, len)`, and
// `door_render(spec_ptr, spec_len, page_ptr, page_len)` returning a pointer to
// `[u64 little-endian length][utf-8 frame]`.

(function () {
  "use strict";

  const root = document.getElementById("door");
  if (!root) return;

  const api = root.dataset.api;
  const wasmUrl = root.dataset.wasm;
  const form = document.getElementById("door-form");
  const frameBox = document.getElementById("frame");
  const status = document.getElementById("status");
  const links = document.getElementById("links");

  let modulePromise = null;

  function module() {
    if (!modulePromise) {
      modulePromise = WebAssembly.compileStreaming(fetch(wasmUrl)).catch(async () => {
        const response = await fetch(wasmUrl);
        if (!response.ok) {
          throw new Error(`no door.wasm at ${wasmUrl} (HTTP ${response.status})`);
        }
        return WebAssembly.compile(await response.arrayBuffer());
      });
    }
    return modulePromise;
  }

  function put(ex, bytes) {
    const ptr = Number(ex.door_alloc(Math.max(bytes.length, 1)));
    new Uint8Array(ex.memory.buffer, ptr, bytes.length).set(bytes);
    return [ptr, bytes.length];
  }

  // The query string is the spec, one `key=value` per line, exactly as the
  // route's own query. `renderer=source` because the text is already the
  // renderer's output: the server did the fetching and the dumping.
  function specText(data) {
    const lines = [
      `url=${data.url}`,
      `origin=${data.origin}`,
      `cols=${data.cols}`,
      `rows=${data.rows}`,
      "renderer=source",
    ];
    if (data.from > 1) lines.push(`from=${data.from}`);
    return lines.join("\n");
  }

  function render(ex, data) {
    const spec = put(ex, new TextEncoder().encode(specText(data)));
    const page = put(ex, new TextEncoder().encode(data.text || ""));
    const out = Number(ex.door_render(spec[0], spec[1], page[0], page[1]));
    ex.door_free(spec[0], spec[1]);
    ex.door_free(page[0], page[1]);
    if (!out) throw new Error("the module returned no frame");
    const length = Number(new DataView(ex.memory.buffer).getBigUint64(out, true));
    const text = new TextDecoder().decode(new Uint8Array(ex.memory.buffer, out + 8, length));
    ex.door_free(out, 8 + length);
    return text;
  }

  function paint(data, clientMs) {
    const where = data.from > 1 ? ` from line ${data.from}` : "";
    if (data.error) {
      status.className = "note err";
      status.textContent = `door could not open: ${data.error}`;
    } else {
      status.className = "note";
      status.textContent =
        `${data.cols}x${data.rows} of ${data.url}${where} · ${data.lines} line(s) · ` +
        `${data.took_ms} ms to fetch at the server · ${clientMs} ms to draw here`;
    }
    links.replaceChildren();
    (data.links || []).slice(0, 12).forEach((href) => {
      const anchor = document.createElement("a");
      anchor.href = href;
      anchor.textContent = href;
      anchor.addEventListener("click", (event) => {
        event.preventDefault();
        draw({ url: href, cols: data.cols, rows: data.rows, from: 1 });
      });
      links.append(anchor, document.createTextNode(" "));
    });
  }

  async function draw(params) {
    status.className = "note";
    status.textContent = "drawing…";
    const started = performance.now();
    try {
      const query = new URLSearchParams();
      for (const [key, value] of Object.entries(params)) {
        if (value !== "" && value !== null && value !== undefined) {
          query.set(key, value);
        }
      }
      const response = await fetch(`${api}?${query}`);
      if (!response.ok) throw new Error(`/door/api said HTTP ${response.status}`);
      const data = await response.json();
      const instance = await WebAssembly.instantiate(await module(), {});
      frameBox.textContent = render(instance.exports, data);
      paint(data, Math.round(performance.now() - started));
      // The address bar names this door, so a reload or a copied link is the
      // door it shows rather than the one the page opened with.
      history.replaceState(null, "", `${location.pathname}?${query}`);
      for (const name of ["url", "cols", "rows", "from"]) {
        const field = form?.elements?.namedItem(name);
        if (field) field.value = params[name] ?? "";
      }
    } catch (error) {
      frameBox.textContent = "";
      status.className = "note err";
      status.textContent = `door: ${error.message}`;
    }
  }

  form?.addEventListener("submit", (event) => {
    event.preventDefault();
    const values = new FormData(form);
    draw({
      url: values.get("url") || "/",
      cols: values.get("cols") || "80",
      rows: values.get("rows") || "20",
      from: values.get("from") || "1",
    });
  });

  const here = new URLSearchParams(location.search);
  draw({
    url: here.get("url") || "/",
    cols: here.get("cols") || "80",
    rows: here.get("rows") || "20",
    from: here.get("from") || "1",
  });
})();
