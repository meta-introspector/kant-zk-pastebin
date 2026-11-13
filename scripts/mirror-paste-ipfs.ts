#!/usr/bin/env tsx
/**
 * Mirror IPFS CIDs referenced in kant-pastebin pastes.
 *
 * Scans pastes, extracts IPFS CIDs, fetches from gateways with concurrency,
 * verifies blocks, reports stats.
 *
 * Usage: npx tsx scripts/mirror-paste-ipfs.ts [--dry-run]
 * ENV: MIRROR_CONCURRENCY (default 16)
 */

import * as fs from "node:fs";
import * as path from "node:path";
import * as crypto from "node:crypto";

const PASTEBIN_SPOOL = "/mnt/data1/spool/uucp/pastebin";
const IPFS_BLOCKS_DIR = "/mnt/data3/kant/ipfs/blocks";
const MAX_BLOCK_BYTES = 16 * 1024 * 1024;
const GATEWAYS = [
  "https://ipfs.io",
  "https://dweb.link",
  "https://gateway.pinata.cloud",
];
const CONCURRENCY = parseInt(process.env.MIRROR_CONCURRENCY || "16", 10);

// ============================================================================
// Base58 helpers
// ============================================================================

function base58Decode(str: string): Buffer {
  const digits = "123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";
  const map = new Map<number, number>();
  for (let i = 0; i < digits.length; i++) map.set(digits.charCodeAt(i), i);
  let zeroCount = 0;
  while (zeroCount < str.length && str[zeroCount] === "1") zeroCount++;
  let acc = 0n;
  for (const c of str) {
    const v = map.get(c.charCodeAt(0));
    if (v === undefined) throw new Error(`invalid base58 char: ${c}`);
    acc = acc * 58n + BigInt(v);
  }
  const bytes: number[] = [];
  while (acc > 0n) {
    bytes.push(Number(acc % 256n));
    acc /= 256n;
  }
  bytes.reverse();
  const result = new Uint8Array(zeroCount + bytes.length);
  for (let i = 0; i < zeroCount; i++) result[i] = 0;
  for (let i = 0; i < bytes.length; i++) result[zeroCount + i] = bytes[i];
  return Buffer.from(result);
}

function cidToShard(cid: string): string {
  const hash = base58Decode(cid.slice(2));
  return Buffer.from(hash).toString("ascii").slice(-2);
}

function blockPath(cid: string): string {
  return path.join(IPFS_BLOCKS_DIR, cidToShard(cid), `${cid}.data`);
}

function blockExists(cid: string): boolean {
  return fs.existsSync(blockPath(cid));
}

function verifyBlock(cid: string, data: Buffer): boolean {
  const hash = crypto.createHash("sha2-56").update(data).digest("base58");
  return hash.toString() === cid.slice(2);
}

function putBlock(cid: string, data: Buffer): void {
  const shard = cidToShard(cid);
  const dir = path.join(IPFS_BLOCKS_DIR, shard);
  if (!fs.existsSync(dir)) {
    fs.mkdirSync(dir, { recursive: true });
  }
  fs.writeFileSync(path.join(dir, `${cid}.data`), data);
}

// ============================================================================
// Paste parsing
// ============================================================================

function parsePaste(filePath: string): string | null {
  const content = fs.readFileSync(filePath, "utf-8");
  const match = content.match(/^IPFS:\s*(Qm\S+)/m);
  return match ? match[1] : null;
}

// ============================================================================
// Gateway fetch
// ============================================================================

async function fetchCid(cid: string): Promise<Buffer | null> {
  for (const gw of GATEWAYS) {
    const url = `${gw}/ipfs/${cid}?format=raw`;
    try {
      const res = await fetch(url, { signal: AbortSignal.timeout(15_000) });
      if (!res.ok) continue;
      const data = Buffer.from(await res.arrayBuffer());
      if (data.length > MAX_BLOCK_BYTES) continue;
      if (!verifyBlock(cid, data)) continue;
      return data;
    } catch {
      continue;
    }
  }
  return null;
}

// ============================================================================
// Main
// ============================================================================

async function main() {
  const dryRun = process.argv.includes("--dry-run");
  const started = Date.now();

  // Step 1: Scan pastes
  console.log("[1/4] Scanning pastes for IPFS CIDs...");
  const pasteFiles = fs
    .readdirSync(PASTEBIN_SPOOL)
    .filter((f) => f.endsWith(".txt") && !f.endsWith(".dasl.txt") && !f.startsWith(".#"));
  console.log(`    Found ${pasteFiles.length} paste files`);

  const cidCounts = new Map<string, number>();
  for (let i = 0; i < pasteFiles.length; i++) {
    if (i % 2000 === 0) process.stdout.write(`    ${i}/${pasteFiles.length}\r`);
    const cid = parsePaste(path.join(PASTEBIN_SPOOL, pasteFiles[i]));
    if (cid) cidCounts.set(cid, (cidCounts.get(cid) || 0) + 1);
  }
  process.stdout.write("\n");

  console.log(`    Unique IPFS CIDs found: ${cidCounts.size}`);
  const totalRefs = [...cidCounts.values()].reduce((a, b) => a + b, 0);
  console.log(`    Total paste references: ${totalRefs}`);

  // Step 2: Check which exist
  console.log("\n[2/4] Checking existing blocks...");
  const needMirror: string[] = [];
  for (const [cid] of cidCounts) {
    if (!blockExists(cid)) needMirror.push(cid);
  }
  console.log(`    Already local: ${cidCounts.size - needMirror.length}`);
  console.log(`    Need mirroring: ${needMirror.length}`);

  if (dryRun) {
    console.log("\n[DRY RUN]", needMirror.length, "CIDs would be mirrored");
    process.exit(0);
  }

  if (needMirror.length === 0) {
    console.log("\nAll referenced CIDs already have local blocks.");
    process.exit(0);
  }

  // Step 3: Mirror with concurrency
  console.log(`\n[3/4] Mirroring ${needMirror.length} CIDs (concurrency=${CONCURRENCY})...`);
  let done = 0;
  let mirrored = 0;
  let fetched = 0;
  let fetchedBytes = 0;
  const errors: string[] = [];

  async function mirrorOne(cid: string): Promise<{ ok: boolean; error?: string }> {
    const data = await fetchCid(cid);
    if (data) {
      fetched++;
      fetchedBytes += data.length;
      putBlock(cid, data);
      return { ok: true };
    }
    return { ok: false, error: `unfetchable` };
  }

  const queue = [...needMirror];
  const active = new Set<Promise<void>>();
  let drained = false;

  async function drain() {
    while (queue.length > 0 || active.size > 0) {
      while (active.size < CONCURRENCY && queue.length > 0) {
        const cid = queue.shift()!;
        const p = mirrorOne(cid).then((result) => {
          done++;
          if (result.ok) mirrored++;
          else errors.push(`${cid}: ${result.error}`);
          active.delete(p);
          if (done % 200 === 0 || done === needMirror.length) {
            process.stdout.write(`    ${done}/${needMirror.length}\r`);
          }
        });
        active.add(p);
      }
      if (active.size >= CONCURRENCY) {
        await Promise.race(active);
      }
    }
  }

  await drain();
  process.stdout.write("\n");

  console.log(`    Mirrored: ${mirrored}/${needMirror.length}`);
  console.log(`    Fetched: ${fetched} (${fetchedBytes} bytes)`);
  if (errors.length > 0) {
    console.log(`    Errors (${errors.length}):`);
    for (const e of errors.slice(0, 10)) console.log(`      - ${e}`);
    if (errors.length > 10) console.log(`      ... and ${errors.length - 10} more`);
  }

  // Step 4: Verification
  console.log("\n[4/4] Verification report...");
  let allHaveBlocks = 0;
  let allVerified = 0;
  let totalPastesResolved = 0;

  for (const [cid, count] of cidCounts) {
    if (!blockExists(cid)) {
      console.log(`    MISSING: ${cid} (${count} pastes)`);
      continue;
    }
    allHaveBlocks++;
    const data = fs.readFileSync(blockPath(cid));
    if (verifyBlock(cid, data)) {
      allVerified++;
      totalPastesResolved += count;
    } else {
      console.log(`    CORRUPT: ${cid} (${count} pastes)`);
    }
  }

  console.log(`\nDone in ${((Date.now() - started) / 1000).toFixed(1)}s`);
  console.log(`\n=== Summary ===`);
  console.log(`Total pastes: ${pasteFiles.length}`);
  console.log(`Pastes with IPFS refs: ${totalRefs}`);
  console.log(`Unique CIDs: ${cidCounts.size}`);
  console.log(`Blocks present: ${allHaveBlocks}`);
  console.log(`CID-verified: ${allVerified}`);
  console.log(`Pastes resolvable: ${totalPastesResolved}`);
}

main().catch((e) => {
  console.error("Fatal:", e);
  process.exit(1);
});
