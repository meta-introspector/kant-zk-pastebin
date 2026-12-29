#!/usr/bin/env node
// tiles-control.mjs — control plane for the ZOS tile pipeline.
//
// A single-file Node HTTP server (no external deps) that serves a control
// panel at / and a small JSON API over the tile build pipeline:
//
//   GET  /                  control panel (tiles-control.html)
//   GET  /api/status        current tile count, store paths, last build
//   GET  /api/logs?name=…   tail of a log file under ./logs
//   POST /api/build         run `nix build -f ./tiles.nix tiles-all`
//   POST /api/chroots       run `nix build -f ./tiles.nix tiles-chroots`
//   POST /api/retry         re-run the last command recorded in state.json
//   POST /api/config        rewrite TILES_DIR / TILE_CHROOTS in the unit env
//   POST /api/service       systemctl --user {start|stop|restart|status} kant-pastebin
//
// Run:  node scripts/tiles-control.mjs      → http://127.0.0.1:8095
//
// Security: binds 127.0.0.1 only. It can run shell commands on this host,
// so keep it on localhost unless you put it behind an authenticated proxy.

import http from "node:http";
import { exec, execFile } from "node:child_process";
import { promisify } from "node:util";
import { readFileSync, writeFileSync, existsSync, appendFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const run = promisify(exec);
const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const STATE = join(ROOT, "logs", "tiles-control-state.json");
const HTML = join(ROOT, "scripts", "tiles-control.html");
const PORT = process.env.PORT ? Number(process.env.PORT) : 8095;

// ---- state -----------------------------------------------------------------
let state = { lastCommand: null, lastExit: 0, history: [] };
if (existsSync(STATE)) {
  try { state = JSON.parse(readFileSync(STATE, "utf8")); } catch { /* fresh */ }
}
const saveState = () => writeFileSync(STATE, JSON.stringify(state, null, 2));

// ---- command execution -----------------------------------------------------
function logLine(msg) {
  appendFileSync(join(ROOT, "logs", "tiles-control.log"), `[${new Date().toISOString()}] ${msg}\n`);
}

async function runCommand(cmd) {
  logLine(`run: ${cmd}`);
  try {
    const { stdout, stderr } = await run(cmd, { cwd: ROOT, timeout: 15 * 60_000, maxBuffer: 16 * 1024 * 1024 });
    state.lastCommand = cmd;
    state.lastExit = 0;
    state.history.push({ cmd, exit: 0, at: new Date().toISOString() });
    state.history = state.history.slice(-50);
    saveState();
    logLine(`ok: ${cmd}`);
    return { ok: true, stdout: stdout.slice(-8192), stderr: stderr.slice(-4096) };
  } catch (err) {
    state.lastCommand = cmd;
    state.lastExit = err.code ?? 1;
    state.history.push({ cmd, exit: state.lastExit, at: new Date().toISOString() });
    state.history = state.history.slice(-50);
    saveState();
    logLine(`fail(${state.lastExit}): ${cmd}`);
    return { ok: false, stdout: (err.stdout || "").slice(-8192), stderr: (err.stderr || err.message).slice(-4096) };
  }
}

// ---- status collection -----------------------------------------------------
async function status() {
  const out = { tiles: [], tilesAll: null, chroots: [], service: null, lastBuild: state };
  // find the current tiles-all store path (cheap: ask nix, ignore errors)
  try {
    const { stdout } = await run(`nix build -f ${ROOT}/tiles.nix tiles-all --print-out-paths --no-link`, { cwd: ROOT, timeout: 120_000 });
    out.tilesAll = stdout.trim().split("\n").pop();
  } catch { /* nix unavailable or build failing — the page shows the error */ }
  try {
    const { stdout } = await run(`systemctl --user is-active kant-pastebin.service`, { timeout: 10_000 });
    out.service = stdout.trim();
  } catch (err) { out.service = err.stdout?.trim() || "unknown"; }
  return out;
}

// ---- http plumbing -----------------------------------------------------------
function json(res, code, body) {
  const s = JSON.stringify(body);
  res.writeHead(code, { "Content-Type": "application/json", "Content-Length": Buffer.byteLength(s) });
  res.end(s);
}

async function readBody(req) {
  let b = "";
  for await (const chunk of req) b += chunk;
  try { return JSON.parse(b || "{}"); } catch { return {}; }
}

const server = http.createServer(async (req, res) => {
  const url = new URL(req.url, `http://${req.headers.host}`);

  // ---- static control panel -------------------------------------------------
  if (req.method === "GET" && (url.pathname === "/" || url.pathname === "/index.html")) {
    try {
      const html = readFileSync(HTML);
      res.writeHead(200, { "Content-Type": "text/html; charset=utf-8" });
      res.end(html);
    } catch {
      json(res, 500, { error: "missing scripts/tiles-control.html" });
    }
    return;
  }

  // ---- status ---------------------------------------------------------------
  if (req.method === "GET" && url.pathname === "/api/status") {
    return json(res, 200, await status());
  }

  // ---- logs -----------------------------------------------------------------
  if (req.method === "GET" && url.pathname === "/api/logs") {
    const name = url.searchParams.get("name") || "tiles-control.log";
    const lines = Math.min(Number(url.searchParams.get("lines") || 200), 2000);
    const path = join(ROOT, "logs", name);
    if (!existsSync(path)) return json(res, 404, { error: `no log: ${name}` });
    const tail = readFileSync(path, "utf8").split("\n").slice(-lines);
    return json(res, 200, { name, lines: tail });
  }

  // ---- build / chroots / retry ----------------------------------------------
  if (req.method === "POST" && url.pathname === "/api/build") {
    return json(res, 200, await runCommand(`nix build -f ./tiles.nix tiles-all`));
  }
  if (req.method === "POST" && url.pathname === "/api/chroots") {
    return json(res, 200, await runCommand(`nix build -f ./tiles.nix tiles-chroots`));
  }
  if (req.method === "POST" && url.pathname === "/api/retry") {
    if (!state.lastCommand) return json(res, 400, { error: "nothing to retry" });
    return json(res, 200, await runCommand(state.lastCommand));
  }

  // ---- service control ------------------------------------------------------
  if (req.method === "POST" && url.pathname === "/api/service") {
    const { action } = await readBody(req);
    if (!["start", "stop", "restart", "status"].includes(action)) {
      return json(res, 400, { error: `bad action: ${action}` });
    }
    return json(res, 200, await runCommand(`systemctl --user ${action} kant-pastebin.service`));
  }

  // ---- reconfigure ------------------------------------------------------------
  if (req.method === "POST" && url.pathname === "/api/config") {
    const cfg = await readBody(req);
    // only accept the two env keys we know how to write
    const allowed = ["TILES_DIR", "TILE_CHROOTS", "RUST_LOG"];
    const entries = Object.entries(cfg).filter(([k]) => allowed.includes(k));
    if (!entries.length) return json(res, 400, { error: `nothing to write (allowed: ${allowed.join(", ")})` });
    const unit = join(ROOT, "kant-pastebin.service");
    let text = readFileSync(unit, "utf8");
    for (const [k, v] of entries) {
      const line = `Environment=${k}=${String(v)}`;
      const re = new RegExp(`^Environment=${k}=.*$`, "m");
      if (re.test(text)) text = text.replace(re, line);
      else text += `\n${line}`;
    }
    writeFileSync(unit, text);
    await runCommand(`systemctl --user daemon-reload`).catch(() => {});
    logLine(`config updated: ${entries.map(([k]) => k).join(",")}`);
    return json(res, 200, { ok: true, written: Object.fromEntries(entries) });
  }

  return json(res, 404, { error: `no route: ${req.method} ${url.pathname}` });
});

server.listen(PORT, "127.0.0.1", () => {
  console.log(`tiles control plane → http://127.0.0.1:${PORT}`);
});
