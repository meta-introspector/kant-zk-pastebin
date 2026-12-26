// wasm-view.js — parse, disassemble, and trace WebAssembly modules in the browser.
// No dependencies. Used by /source/wasm.html (the wasm runtime) and by the
// per-file wasm tester in /source/index.html.

const VALTYPE = {
  0x7f: "i32", 0x7e: "i64", 0x7d: "f32", 0x7c: "f64",
  0x7b: "v128", 0x70: "funcref", 0x6f: "externref",
};
const KIND = ["func", "table", "memory", "global"];

const OPCODES = {
  0x00: ["unreachable", "none"], 0x01: ["nop", "none"],
  0x02: ["block", "blocktype"], 0x03: ["loop", "blocktype"], 0x04: ["if", "blocktype"],
  0x05: ["else", "none"], 0x0b: ["end", "none"],
  0x0c: ["br", "u32"], 0x0d: ["br_if", "u32"], 0x0e: ["br_table", "br_table"],
  0x0f: ["return", "none"], 0x10: ["call", "u32"], 0x11: ["call_indirect", "call_indirect"],
  0x1a: ["drop", "none"], 0x1b: ["select", "none"], 0x1c: ["select_t", "vec_valtype"],
  0x20: ["local.get", "u32"], 0x21: ["local.set", "u32"], 0x22: ["local.tee", "u32"],
  0x23: ["global.get", "u32"], 0x24: ["global.set", "u32"],
  0x25: ["table.get", "u32"], 0x26: ["table.set", "u32"],
  0x28: ["i32.load", "memarg"], 0x29: ["i64.load", "memarg"],
  0x2a: ["f32.load", "memarg"], 0x2b: ["f64.load", "memarg"],
  0x2c: ["i32.load8_s", "memarg"], 0x2d: ["i32.load8_u", "memarg"],
  0x2e: ["i32.load16_s", "memarg"], 0x2f: ["i32.load16_u", "memarg"],
  0x30: ["i64.load8_s", "memarg"], 0x31: ["i64.load8_u", "memarg"],
  0x32: ["i64.load16_s", "memarg"], 0x33: ["i64.load16_u", "memarg"],
  0x34: ["i64.load32_s", "memarg"], 0x35: ["i64.load32_u", "memarg"],
  0x36: ["i32.store", "memarg"], 0x37: ["i64.store", "memarg"],
  0x38: ["f32.store", "memarg"], 0x39: ["f64.store", "memarg"],
  0x3a: ["i32.store8", "memarg"], 0x3b: ["i32.store16", "memarg"],
  0x3c: ["i64.store8", "memarg"], 0x3d: ["i64.store16", "memarg"],
  0x3e: ["i64.store32", "memarg"],
  0x3f: ["memory.size", "zero"], 0x40: ["memory.grow", "zero"],
  0x41: ["i32.const", "s32"], 0x42: ["i64.const", "s64"],
  0x43: ["f32.const", "f32"], 0x44: ["f64.const", "f64"],
  0x45: ["i32.eqz", "none"], 0x46: ["i32.eq", "none"], 0x47: ["i32.ne", "none"],
  0x48: ["i32.lt_s", "none"], 0x49: ["i32.lt_u", "none"], 0x4a: ["i32.gt_s", "none"],
  0x4b: ["i32.gt_u", "none"], 0x4c: ["i32.le_s", "none"], 0x4d: ["i32.le_u", "none"],
  0x4e: ["i32.ge_s", "none"], 0x4f: ["i32.ge_u", "none"],
  0x50: ["i64.eqz", "none"], 0x51: ["i64.eq", "none"], 0x52: ["i64.ne", "none"],
  0x53: ["i64.lt_s", "none"], 0x54: ["i64.lt_u", "none"], 0x55: ["i64.gt_s", "none"],
  0x56: ["i64.gt_u", "none"], 0x57: ["i64.le_s", "none"], 0x58: ["i64.le_u", "none"],
  0x59: ["i64.ge_s", "none"], 0x5a: ["i64.ge_u", "none"],
  0x5b: ["f32.eq", "none"], 0x5c: ["f32.ne", "none"], 0x5d: ["f32.lt", "none"],
  0x5e: ["f32.gt", "none"], 0x5f: ["f32.le", "none"], 0x60: ["f32.ge", "none"],
  0x61: ["f64.eq", "none"], 0x62: ["f64.ne", "none"], 0x63: ["f64.lt", "none"],
  0x64: ["f64.gt", "none"], 0x65: ["f64.le", "none"], 0x66: ["f64.ge", "none"],
  0x67: ["i32.clz", "none"], 0x68: ["i32.ctz", "none"], 0x69: ["i32.popcnt", "none"],
  0x6a: ["i32.add", "none"], 0x6b: ["i32.sub", "none"], 0x6c: ["i32.mul", "none"],
  0x6d: ["i32.div_s", "none"], 0x6e: ["i32.div_u", "none"], 0x6f: ["i32.rem_s", "none"],
  0x70: ["i32.rem_u", "none"], 0x71: ["i32.and", "none"], 0x72: ["i32.or", "none"],
  0x73: ["i32.xor", "none"], 0x74: ["i32.shl", "none"], 0x75: ["i32.shr_s", "none"],
  0x76: ["i32.shr_u", "none"], 0x77: ["i32.rotl", "none"], 0x78: ["i32.rotr", "none"],
  0x79: ["i64.clz", "none"], 0x7a: ["i64.ctz", "none"], 0x7b: ["i64.popcnt", "none"],
  0x7c: ["i64.add", "none"], 0x7d: ["i64.sub", "none"], 0x7e: ["i64.mul", "none"],
  0x7f: ["i64.div_s", "none"], 0x80: ["i64.div_u", "none"], 0x81: ["i64.rem_s", "none"],
  0x82: ["i64.rem_u", "none"], 0x83: ["i64.and", "none"], 0x84: ["i64.or", "none"],
  0x85: ["i64.xor", "none"], 0x86: ["i64.shl", "none"], 0x87: ["i64.shr_s", "none"],
  0x88: ["i64.shr_u", "none"], 0x89: ["i64.rotl", "none"], 0x8a: ["i64.rotr", "none"],
  0x8b: ["f32.abs", "none"], 0x8c: ["f32.neg", "none"], 0x8d: ["f32.ceil", "none"],
  0x8e: ["f32.floor", "none"], 0x8f: ["f32.trunc", "none"], 0x90: ["f32.nearest", "none"],
  0x91: ["f32.sqrt", "none"], 0x92: ["f32.add", "none"], 0x93: ["f32.sub", "none"],
  0x94: ["f32.mul", "none"], 0x95: ["f32.div", "none"], 0x96: ["f32.min", "none"],
  0x97: ["f32.max", "none"], 0x98: ["f32.copysign", "none"],
  0x99: ["f64.abs", "none"], 0x9a: ["f64.neg", "none"], 0x9b: ["f64.ceil", "none"],
  0x9c: ["f64.floor", "none"], 0x9d: ["f64.trunc", "none"], 0x9e: ["f64.nearest", "none"],
  0x9f: ["f64.sqrt", "none"], 0xa0: ["f64.add", "none"], 0xa1: ["f64.sub", "none"],
  0xa2: ["f64.mul", "none"], 0xa3: ["f64.div", "none"], 0xa4: ["f64.min", "none"],
  0xa5: ["f64.max", "none"], 0xa6: ["f64.copysign", "none"],
  0xa7: ["i32.wrap_i64", "none"], 0xa8: ["i32.trunc_f32_s", "none"],
  0xa9: ["i32.trunc_f32_u", "none"], 0xaa: ["i32.trunc_f64_s", "none"],
  0xab: ["i32.trunc_f64_u", "none"], 0xac: ["i64.extend_i32_s", "none"],
  0xad: ["i64.extend_i32_u", "none"], 0xae: ["i64.trunc_f32_s", "none"],
  0xaf: ["i64.trunc_f32_u", "none"], 0xb0: ["i64.trunc_f64_s", "none"],
  0xb1: ["i64.trunc_f64_u", "none"], 0xb2: ["f32.convert_i32_s", "none"],
  0xb3: ["f32.convert_i32_u", "none"], 0xb4: ["f32.convert_i64_s", "none"],
  0xb5: ["f32.convert_i64_u", "none"], 0xb6: ["f32.demote_f64", "none"],
  0xb7: ["f64.convert_i32_s", "none"], 0xb8: ["f64.convert_i32_u", "none"],
  0xb9: ["f64.convert_i64_s", "none"], 0xba: ["f64.convert_i64_u", "none"],
  0xbb: ["f64.promote_f32", "none"], 0xbc: ["i32.reinterpret_f32", "none"],
  0xbd: ["i64.reinterpret_f64", "none"], 0xbe: ["f32.reinterpret_i32", "none"],
  0xbf: ["f64.reinterpret_i64", "none"],
  0xc0: ["i32.extend8_s", "none"], 0xc1: ["i32.extend16_s", "none"],
  0xc2: ["i64.extend8_s", "none"], 0xc3: ["i64.extend16_s", "none"],
  0xc4: ["i64.extend32_s", "none"],
  0xd0: ["ref.null", "heaptype"], 0xd1: ["ref.is_null", "none"], 0xd2: ["ref.func", "u32"],
};
const FC_OPS = {
  0: "i32.trunc_sat_f32_s", 1: "i32.trunc_sat_f32_u", 2: "i32.trunc_sat_f64_s",
  3: "i32.trunc_sat_f64_u", 4: "i64.trunc_sat_f32_s", 5: "i64.trunc_sat_f32_u",
  6: "i64.trunc_sat_f64_s", 7: "i64.trunc_sat_f64_u",
  8: "memory.init", 9: "data.drop", 10: "memory.copy", 11: "memory.fill",
  12: "table.init", 13: "elem.drop", 14: "table.copy",
  15: "table.grow", 16: "table.size", 17: "table.fill",
};

class Reader {
  constructor(bytes, p = 0, end = bytes.length) {
    this.b = bytes;
    this.p = p;
    this.end = end;
  }
  u8() {
    if (this.p >= this.end) throw new Error("wasm reader: unexpected end at " + this.p);
    return this.b[this.p++];
  }
  u32() {
    let result = 0, shift = 0;
    for (let i = 0; i < 5; i++) {
      const byte = this.u8();
      result |= (byte & 0x7f) << shift;
      if ((byte & 0x80) === 0) return result >>> 0;
      shift += 7;
    }
    throw new Error("wasm reader: bad u32 at " + this.p);
  }
  s32() {
    let result = 0, shift = 0, byte = 0;
    for (let i = 0; i < 5; i++) {
      byte = this.u8();
      result |= (byte & 0x7f) << shift;
      shift += 7;
      if ((byte & 0x80) === 0) break;
    }
    if (shift < 32 && (byte & 0x40)) result |= -(1 << shift);
    return result | 0;
  }
  s64() {
    let result = 0n, shift = 0n, byte = 0;
    for (let i = 0; i < 10; i++) {
      byte = this.u8();
      result |= BigInt(byte & 0x7f) << shift;
      shift += 7n;
      if ((byte & 0x80) === 0) break;
    }
    if (shift < 64n && (byte & 0x40)) result |= -(1n << shift);
    return result;
  }
  bytes(n) {
    if (this.p + n > this.end) throw new Error("wasm reader: out of range at " + this.p);
    const out = this.b.subarray(this.p, this.p + n);
    this.p += n;
    return out;
  }
  str() {
    const n = this.u32();
    return new TextDecoder().decode(this.bytes(n));
  }
  peek() {
    return this.p < this.end ? this.b[this.p] : -1;
  }
}

function readLimits(r) {
  const flags = r.u8();
  const min = r.u32();
  const max = (flags & 1) ? r.u32() : null;
  return { min, max, shared: !!(flags & 2), memory64: !!(flags & 4) };
}

function readBlockType(r) {
  const b = r.peek();
  if (b === 0x40) { r.u8(); return "empty"; }
  if (VALTYPE[b]) { r.u8(); return VALTYPE[b]; }
  return "type" + r.s32();
}

function readMemarg(r) {
  const align = r.u32();
  const offset = r.u32();
  return "align=" + align + " offset=" + offset;
}

/** Decode one instruction. Returns [text, opcode] or throws on unknown opcode. */
function decodeOne(r) {
  const off = r.p;
  const op = r.u8();
  let name, imm;
  if (op === 0xfc) {
    const sub = r.u32();
    name = FC_OPS[sub] || ("fc." + sub);
    if (sub === 8) imm = "data=" + r.u32() + " mem=0x" + r.u8().toString(16);
    else if (sub === 9 || sub === 15 || sub === 16) imm = String(r.u32());
    else if (sub === 10) imm = "mem=0x" + r.u8().toString(16) + " 0x" + r.u8().toString(16);
    else if (sub === 11) imm = "mem=0x" + r.u8().toString(16);
    else if (sub === 12) imm = "elem=" + r.u32() + " table=" + r.u32();
    else if (sub === 13) imm = "elem=" + r.u32();
    else if (sub === 14) imm = "dst=" + r.u32() + " src=" + r.u32();
    else if (sub === 17) imm = "table=" + r.u32();
    else imm = "";
    return [hex4(off) + "  " + name + (imm ? " " + imm : ""), op];
  }
  const def = OPCODES[op];
  if (!def) throw new Error("unknown opcode 0x" + op.toString(16) + " at offset " + off);
  name = def[0];
  switch (def[1]) {
    case "none": imm = ""; break;
    case "u32": imm = String(r.u32()); break;
    case "s32": imm = String(r.s32()); break;
    case "s64": imm = r.s64().toString() + "n"; break;
    case "f32": imm = String(new DataView(r.bytes(4).buffer.slice(0)).getFloat32(0, true)); break;
    case "f64": imm = String(new DataView(r.bytes(8).buffer.slice(0)).getFloat64(0, true)); break;
    case "zero": imm = "0x" + r.u8().toString(16); break;
    case "blocktype": imm = readBlockType(r); break;
    case "br_table": {
      const n = r.u32();
      const labels = [];
      for (let i = 0; i < n; i++) labels.push(r.u32());
      imm = labels.join(",") + " default=" + r.u32();
      break;
    }
    case "call_indirect": imm = "type=" + r.u32() + " table=" + r.u32(); break;
    case "vec_valtype": {
      const n = r.u32();
      const ts = [];
      for (let i = 0; i < n; i++) ts.push(VALTYPE[r.u8()] || "?");
      imm = ts.join(" ");
      break;
    }
    case "memarg": imm = readMemarg(r); break;
    case "heaptype": imm = VALTYPE[r.u8()] || ("0x" + r.b[r.p - 1].toString(16)); break;
    default: imm = "";
  }
  return [hex4(off) + "  " + name + (imm ? " " + imm : ""), op];
}

const hex4 = (n) => n.toString(16).padStart(4, "0");

function skipInitExpr(r) {
  // init expr ends with 0x0b (end); skip flat until then (handles ref.null/const pairs).
  while (r.p < r.end) {
    const b = r.u8();
    if (b === 0x0b) return;
    if (b === 0x41) r.s32();
    else if (b === 0x42) r.s64();
    else if (b === 0x43) r.bytes(4);
    else if (b === 0x44) r.bytes(8);
    else if (b === 0xd0) r.u8();
    else if (b === 0xd2) r.u32();
    else if (b === 0x23) r.u32();
  }
}

/** Parse a wasm binary into sections, types, imports, exports, functions, and code. */
export function parseWasm(input) {
  const bytes = input instanceof Uint8Array ? input : new Uint8Array(input);
  const r = new Reader(bytes);
  const magic = Array.from(r.bytes(4));
  const version = Array.from(r.bytes(4));
  if (magic.join(",") !== "0,97,115,109") throw new Error("not a wasm binary (bad magic)");
  const out = {
    bytes: bytes.length,
    version: version.join("."),
    sections: [],
    types: [],
    imports: [],
    exports: [],
    functions: [],
    tables: [],
    memories: [],
    globals: [],
    dataCount: 0,
    start: null,
    dataBytes: 0,
  };
  while (r.p < r.end) {
    const id = r.u8();
    const size = r.u32();
    const end = r.p + size;
    if (end > r.end) throw new Error("section " + id + " runs past end");
    const sr = new Reader(bytes, r.p, end);
    let label = "section " + id;
    if (id === 0) {
      const name = sr.str();
      label = "custom \"" + name + "\"";
    } else if (id === 1) {
      label = "type";
      const n = sr.u32();
      for (let i = 0; i < n; i++) {
        const form = sr.u8();
        if (form !== 0x60) throw new Error("type " + i + ": unexpected form 0x" + form.toString(16));
        const np = sr.u32();
        const params = [];
        for (let j = 0; j < np; j++) params.push(VALTYPE[sr.u8()] || "?");
        const nr = sr.u32();
        const results = [];
        for (let j = 0; j < nr; j++) results.push(VALTYPE[sr.u8()] || "?");
        out.types.push({ params, results });
      }
    } else if (id === 2) {
      label = "import";
      const n = sr.u32();
      for (let i = 0; i < n; i++) {
        const module = sr.str();
        const name = sr.str();
        const kind = sr.u8();
        let desc = "";
        if (kind === 0) desc = "type " + sr.u32();
        else if (kind === 1) { sr.u8(); desc = JSON.stringify(readLimits(sr)); }
        else if (kind === 2) desc = JSON.stringify(readLimits(sr));
        else if (kind === 3) { desc = (VALTYPE[sr.u8()] || "?") + (sr.u8() ? " mut" : " const"); }
        out.imports.push({ module, name, kind: KIND[kind] || kind, desc });
      }
    } else if (id === 3) {
      label = "function";
      const n = sr.u32();
      for (let i = 0; i < n; i++) out.functions.push({ typeIdx: sr.u32() });
    } else if (id === 4) {
      label = "table";
      const n = sr.u32();
      for (let i = 0; i < n; i++) {
        const ref = sr.u8();
        out.tables.push({ ref: VALTYPE[ref] || ("0x" + ref.toString(16)), ...readLimits(sr) });
      }
    } else if (id === 5) {
      label = "memory";
      const n = sr.u32();
      for (let i = 0; i < n; i++) out.memories.push(readLimits(sr));
    } else if (id === 6) {
      label = "global";
      const n = sr.u32();
      for (let i = 0; i < n; i++) {
        const type = VALTYPE[sr.u8()] || "?";
        const mut = sr.u8() !== 0;
        skipInitExpr(sr);
        out.globals.push({ type, mut });
      }
    } else if (id === 7) {
      label = "export";
      const n = sr.u32();
      for (let i = 0; i < n; i++) {
        const name = sr.str();
        const kind = sr.u8();
        const index = sr.u32();
        out.exports.push({ name, kind: KIND[kind] || String(kind), index });
      }
    } else if (id === 8) {
      label = "start";
      out.start = sr.u32();
    } else if (id === 9) {
      label = "element";
    } else if (id === 10) {
      label = "code";
      const n = sr.u32();
      for (let i = 0; i < n; i++) {
        const bodySize = sr.u32();
        const bodyEnd = sr.p + bodySize;
        const br = new Reader(bytes, sr.p, bodyEnd);
        const locals = [];
        const nl = br.u32();
        for (let j = 0; j < nl; j++) {
          const count = br.u32();
          const type = VALTYPE[br.u8()] || "?";
          for (let k = 0; k < count; k++) locals.push(type);
        }
        const lines = [];
        let truncated = false;
        while (br.p < bodyEnd) {
          try {
            const [text] = decodeOne(br);
            lines.push(text);
          } catch (e) {
            lines.push(hex4(br.p) + "  ... " + e.message + " (" + (bodyEnd - br.p) + " bytes left)");
            truncated = true;
            break;
          }
        }
        sr.p = bodyEnd;
        if (out.functions[i]) {
          out.functions[i].locals = locals;
          out.functions[i].lines = lines;
          out.functions[i].bodyBytes = bodySize;
          out.functions[i].truncated = truncated;
        }
      }
    } else if (id === 11) {
      label = "data";
      const n = sr.u32();
      let total = 0;
      for (let i = 0; i < n; i++) {
        const flags = sr.u32();
        if (flags === 0) skipInitExpr(sr);
        else if (flags === 1) sr.bytes(1);
        else if (flags === 2) { sr.u32(); skipInitExpr(sr); }
        else if (flags === 3) sr.bytes(1);
        const len = sr.u32();
        sr.bytes(len);
        total += len;
      }
      out.dataBytes = total;
    } else if (id === 12) {
      label = "datacount";
      out.dataCount = sr.u32();
    }
    out.sections.push({ id, name: label, size, bytes: end - r.p });
    r.p = end;
  }
  // Resolve function names from exports and type signatures.
  const importedFuncs = out.imports.filter((im) => im.kind === "func").length;
  const exportByFunc = new Map();
  for (const e of out.exports) if (e.kind === "func") exportByFunc.set(e.index, e.name);
  const funcs = [];
  for (let i = 0; i < importedFuncs; i++) {
    funcs.push({ idx: i, name: "import$" + i, imported: true, typeIdx: null, lines: [] });
  }
  for (let i = 0; i < out.functions.length; i++) {
    const idx = importedFuncs + i;
    const f = out.functions[i];
    const sig = out.types[f.typeIdx] || { params: [], results: [] };
    funcs.push({
      idx,
      name: exportByFunc.get(idx) || ("func" + idx),
      typeIdx: f.typeIdx,
      params: sig.params,
      results: sig.results,
      locals: f.locals || [],
      lines: f.lines || [],
      bodyBytes: f.bodyBytes || 0,
      truncated: !!f.truncated,
    });
  }
  out.funcList = funcs;
  return out;
}

/** Human-readable summary of a parsed module. */
export function formatWasmInfo(info) {
  const lines = [];
  lines.push("bytes: " + info.bytes + "  version: " + info.version);
  lines.push("sections: " + info.sections.map((s) => s.name + "(" + s.size + ")").join(", "));
  lines.push("types: " + info.types.length + "  imports: " + info.imports.length +
    "  exports: " + info.exports.length + "  functions: " + info.funcList.length +
    (info.dataBytes ? "  data: " + info.dataBytes + " bytes" : ""));
  if (info.imports.length) {
    lines.push("");
    lines.push("imports:");
    for (const im of info.imports) lines.push("  " + im.kind + " " + im.module + "." + im.name + " " + im.desc);
  }
  if (info.exports.length) {
    lines.push("");
    lines.push("exports:");
    for (const e of info.exports) {
      const f = e.kind === "func" ? info.funcList.find((x) => x.idx === e.index) : null;
      const sig = f && f.params ? " (" + f.params.join(", ") + ") -> " + f.results.join(", ") : "";
      lines.push("  " + e.kind + " " + e.name + sig);
    }
  }
  if (info.memories.length) lines.push("\nmemories: " + info.memories.map((m) => m.min + ".." + (m.max ?? "∞") + " pages").join(", "));
  if (info.tables.length) lines.push("tables: " + info.tables.length);
  if (info.globals.length) lines.push("globals: " + info.globals.length);
  if (info.start !== null) lines.push("start function: " + info.start);
  return lines.join("\n");
}

/** Disassemble a wasm binary: one block per function with offsets and decoded opcodes. */
export function disassemble(input) {
  const info = parseWasm(input);
  const out = [];
  for (const f of info.funcList) {
    if (f.imported) {
      out.push(";; " + f.name + " (imported)");
      continue;
    }
    const sig = "(" + (f.params || []).join(", ") + ") -> " + (f.results || []).join(", ");
    out.push(";; " + f.name + " " + sig + "  body=" + f.bodyBytes + " bytes" +
      (f.truncated ? "  [truncated]" : ""));
    for (const line of f.lines) out.push("  " + line);
    out.push("");
  }
  return out.join("\n");
}

const csvBytes = (arr) => Array.from(arr, (b) => b.toString(16).padStart(2, "0")).join(" ");

function previewBytes(bytes) {
  let s = "";
  for (let i = 0; i < Math.min(bytes.length, 80); i++) {
    const b = bytes[i];
    s += b >= 32 && b < 127 ? String.fromCharCode(b) : ".";
  }
  return JSON.stringify(s) + (bytes.length > 80 ? " …" : "");
}

const fmtVal = (v) => (typeof v === "bigint" ? v.toString() + "n" : typeof v === "number" ? String(v) : String(v));

/**
 * Instantiate a wasm module with tracing.
 * Imports are stubbed (WASI fd_write is read from the module's memory); every
 * import call and every wrapped export call/return/trap is written to `trace`.
 */
export async function createTracer(input, opts = {}) {
  const bytes = input instanceof Uint8Array ? input : new Uint8Array(input);
  const info = parseWasm(bytes);
  const trace = [];
  let seq = 0;
  const emit = (kind, text) => {
    trace.push({ seq: ++seq, kind, text });
    if (opts.onTrace) opts.onTrace(trace[trace.length - 1]);
  };
  const state = { instance: null, memory: null };
  const mem = () => state.instance?.exports?.memory || state.memory;
  const readMem = (ptr, len) => {
    const m = mem();
    if (!m) return new Uint8Array();
    try { return new Uint8Array(m.buffer, ptr, len); } catch { return new Uint8Array(); }
  };
  const wasi = {
    fd_write(fd, iovs, iovsLen, nwritten) {
      const out = [];
      let total = 0;
      for (let i = 0; i < iovsLen; i++) {
        const p = readMem(iovs + i * 8, 8);
        if (p.length < 8) break;
        const dv = new DataView(p.buffer, p.byteOffset, 8);
        const base = dv.getUint32(0, true);
        const len = dv.getUint32(4, true);
        const b = readMem(base, len);
        out.push(b);
        total += b.length;
      }
      const joined = new Uint8Array(total);
      let at = 0;
      for (const b of out) { joined.set(b, at); at += b.length; }
      emit("wasi", "fd_write fd=" + fd + " -> " + previewBytes(joined));
      if (nwritten && mem()) {
        try { new DataView(mem().buffer).setUint32(nwritten, total, true); } catch { /* ignore */ }
      }
      return 0;
    },
    fd_close() { emit("wasi", "fd_close -> 0"); return 0; },
    fd_seek() { emit("wasi", "fd_seek -> 0"); return 0; },
    fd_fdstat_get() { emit("wasi", "fd_fdstat_get -> 0"); return 0; },
    fd_prestat_get() { emit("wasi", "fd_prestat_get -> 8 (badf)"); return 8; },
    environ_sizes_get() { emit("wasi", "environ_sizes_get -> 0"); return 0; },
    environ_get() { emit("wasi", "environ_get -> 0"); return 0; },
    args_sizes_get() { emit("wasi", "args_sizes_get -> 0"); return 0; },
    args_get() { emit("wasi", "args_get -> 0"); return 0; },
    clock_time_get() { emit("wasi", "clock_time_get -> 0"); return 0; },
    random_get(buf, len) {
      const m = mem();
      if (m) { try { crypto.getRandomValues(new Uint8Array(m.buffer, buf, Math.min(len, 65536))); } catch { /* ignore */ } }
      emit("wasi", "random_get " + len + " -> 0");
      return 0;
    },
    proc_exit(code) {
      emit("wasi", "proc_exit(" + code + ")");
      throw new Error("proc_exit " + code);
    },
  };
  const imports = {};
  for (const im of info.imports) {
    imports[im.module] = imports[im.module] || {};
    if (im.kind === "func") {
      const stub = wasi[im.name];
      imports[im.module][im.name] = (...args) => {
        if (stub) return stub(...args);
        emit("import", im.module + "." + im.name + "(" + args.map(fmtVal).join(", ") + ") -> 0");
        return 0;
      };
    } else if (im.kind === "memory") {
      const limits = JSON.parse(im.desc);
      const m = new WebAssembly.Memory({ initial: Math.max(1, limits.min || 1), maximum: limits.max || undefined });
      state.memory = m;
      imports[im.module][im.name] = m;
      emit("import", "memory " + im.module + "." + im.name + " -> " + m.buffer.byteLength + " bytes");
    } else if (im.kind === "table") {
      const limits = JSON.parse(im.desc);
      imports[im.module][im.name] = new WebAssembly.Table({ initial: Math.max(0, limits.min || 0), element: "anyfunc" });
    } else if (im.kind === "global") {
      imports[im.module][im.name] = new WebAssembly.Global({ value: "i32", mutable: true }, 0);
    }
  }
  const result = await WebAssembly.instantiate(bytes, imports);
  const instance = result.instance || result;
  state.instance = instance;
  const wrapped = new Map();
  for (const [name, val] of Object.entries(instance.exports || {})) {
    if (typeof val === "function") {
      const fn = val;
      wrapped.set(name, (...args) => {
        emit("call", name + "(" + args.map(fmtVal).join(", ") + ")");
        try {
          const r = fn(...args);
          emit("return", name + " -> " + fmtVal(r));
          return r;
        } catch (e) {
          emit("trap", name + " threw " + (e?.message ?? e));
          throw e;
        }
      });
    } else if (val instanceof WebAssembly.Memory) {
      state.memory = val;
    }
  }
  emit("load", "instantiated " + info.bytes + " bytes; exports: " + Object.keys(instance.exports || {}).join(", "));
  function coerceArgs(name, args) {
    const exp = info.exports.find((e) => e.kind === "func" && e.name === name);
    if (!exp) return args;
    const f = info.funcList.find((x) => x.idx === exp.index);
    if (!f || !f.params) return args;
    return args.map((a, i) => {
      const t = f.params[i];
      if (t === "i64") return typeof a === "bigint" ? a : BigInt(Math.trunc(Number(a)));
      if ((t === "i32" || t === "f32" || t === "f64") && typeof a === "bigint") return Number(a);
      return a;
    });
  }
  return {
    info,
    trace,
    instance,
    exports: instance.exports || {},
    wrapped,
    memory: mem,
    call(name, args = []) {
      const fn = wrapped.get(name) || instance.exports[name];
      if (!fn) throw new Error("no export named " + name);
      return fn(...coerceArgs(name, args));
    },
    traceText() {
      return trace.map((t) => "#" + String(t.seq).padStart(3, "0") + " [" + t.kind + "] " + t.text).join("\n");
    },
  };
}
