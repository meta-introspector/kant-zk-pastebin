#!/usr/bin/env node
// Run the door as wasm: this host fetches (or reads) the page, the module draws.
//
// The module in tiles/door-wasm is the same door-core the pastebin and the
// `door` binary use, minus the IO a sandbox does not have. So the split is:
// this file does the network and the filesystem, `door.wasm` does the layout.
// Arguments are the route's query, as in `door`: `url=/tiles from=20 cols=100`.
//
//   door-wasm url=/tiles from=20
//   door-wasm --page notes.md url=notes.md
//   door-wasm --page - < notes.md
//
// `DOOR_ORIGIN` (or `origin=`) is where relative paths point; `DOOR_WASM` (or
// `--wasm`) names the module, looked for in this directory and in
// tiles/door-wasm/.

import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const HERE = path.dirname(fileURLToPath(import.meta.url));
const DEFAULT_ORIGIN = "http://127.0.0.1:8090";

const USAGE = `door-wasm — a page in an ASCII frame, drawn by a wasm module

  door-wasm url=/tiles                      fetch /tiles and draw it
  door-wasm url=/tiles from=20              the same page, from line 20
  door-wasm --page notes.md url=notes.md    draw a file, no network
  door-wasm --page - < notes.md             ... or stdin

arguments (the /door query string, one per word)
  url=/path | URL   the page, resolved against the origin
  cols=N rows=N     window size (or door=100x30); default 80x20
  from=N skip=N     where the window starts
  origin=URL        base for relative paths; default $DOOR_ORIGIN,
                    then ${DEFAULT_ORIGIN}

options
  --page FILE       hand over a page instead of fetching; \`-\` is stdin
  --wasm FILE       the module (default: $DOOR_WASM, ./door.wasm,
                    ../tiles/door-wasm/door.wasm)
  --help            this`;

function findWasm(named) {
  const candidates = [
    named,
    process.env.DOOR_WASM,
    path.join(HERE, "door.wasm"),
    path.join(HERE, "..", "tiles", "door-wasm", "door.wasm"),
  ];
  for (const candidate of candidates) {
    if (candidate && fs.existsSync(candidate)) return candidate;
  }
  throw new Error(
    "no door.wasm: run scripts/door-install.sh, build tiles/door-wasm for wasm32-unknown-unknown, or set DOOR_WASM",
  );
}

function parse(argv) {
  const pairs = [];
  let page = null;
  let wasm = null;
  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    const [flag, inline] = arg.startsWith("--") && arg.includes("=")
      ? [arg.slice(0, arg.indexOf("=")), arg.slice(arg.indexOf("=") + 1)]
      : [arg, null];
    const value = (name) => {
      if (inline !== null) return inline;
      if (i + 1 >= argv.length) throw new Error(`${name} needs a value`);
      return argv[++i];
    };
    if (flag === "--help" || flag === "-h") return { help: true };
    else if (flag === "--page") page = value("--page");
    else if (flag === "--wasm") wasm = value("--wasm");
    else if (flag.startsWith("--")) pairs.push([flag.slice(2), value(flag)]);
    else {
      const at = arg.indexOf("=");
      if (at > 0) pairs.push([arg.slice(0, at), arg.slice(at + 1)]);
      else pairs.push(["url", arg]);
    }
  }
  return { pairs, page, wasm };
}

async function pageBytes({ page, origin, target }) {
  if (page === "-") return { body: fs.readFileSync(0), type: null };
  if (page) return { body: fs.readFileSync(page), type: null };
  const url = /^https?:\/\//.test(target)
    ? target
    : origin.replace(/\/+$/, "") + (target.startsWith("/") ? target : `/${target}`);
  const response = await fetch(url);
  if (!response.ok) throw new Error(`fetching ${url}: HTTP ${response.status}`);
  return {
    body: Buffer.from(await response.arrayBuffer()),
    type: response.headers.get("content-type"),
  };
}

async function main() {
  const options = parse(process.argv.slice(2));
  if (options.help) {
    console.log(USAGE);
    return 0;
  }
  const field = (name) =>
    options.pairs.find(([k]) => k.toLowerCase() === name)?.[1] ?? null;
  const origin = field("origin") ?? process.env.DOOR_ORIGIN ?? DEFAULT_ORIGIN;
  const target = field("url") ?? "/";

  const { body, type } = await pageBytes({ page: options.page, origin, target });

  const spec = [
    ...options.pairs.map(([k, v]) => `${k}=${v}`),
    `origin=${origin}`,
    ...(type ? [`content-type=${type}`] : []),
  ].join("\n");

  const wasmPath = findWasm(options.wasm);
  const { instance } = await WebAssembly.instantiate(fs.readFileSync(wasmPath), {});
  const ex = instance.exports;

  const write = (bytes) => {
    const length = Math.max(bytes.length, 1);
    const ptr = Number(ex.door_alloc(length));
    new Uint8Array(ex.memory.buffer, ptr, bytes.length).set(bytes);
    return [ptr, bytes.length];
  };
  const [specPtr, specLen] = write(new TextEncoder().encode(spec));
  const [pagePtr, pageLen] = write(body);
  const out = Number(ex.door_render(specPtr, specLen, pagePtr, pageLen));
  if (!out) throw new Error("the module returned no frame");

  // [u64 little-endian length][utf-8 frame]
  const length = Number(new DataView(ex.memory.buffer).getBigUint64(out, true));
  const frame = new TextDecoder().decode(
    new Uint8Array(ex.memory.buffer, out + 8, length),
  );
  ex.door_free(out, 8 + length);
  ex.door_free(specPtr, specLen);
  ex.door_free(pagePtr, pageLen);

  process.stdout.write(`${frame}\n`);
  return 0;
}

main()
  .then((code) => process.exit(code))
  .catch((error) => {
    console.error(`door-wasm: ${error.message}`);
    process.exit(1);
  });
