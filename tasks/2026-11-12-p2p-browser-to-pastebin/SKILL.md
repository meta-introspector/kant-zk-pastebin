---
name: 2026-11-12-p2p-browser-to-pastebin
description: Promote the kant-p2p work through the deploy ladder — commit, localhost, chroot, Cloudflare, GitHub Actions — until a browser p2p chat round-trips bytes through the localhost pastebin, proven by gui2proof, then merge.
---

# 2026-11-12-p2p-browser-to-pastebin

The queue is G0–G8 in `SYSTEM.md`, one checkbox each. This file is the short
form an agent needs to start.

## Objective in one line

A user opens the p2p chat in a browser, talks to a peer, and the bytes they share
are served back by the pastebin — locally, in chroot, through Cloudflare, and in
GitHub Actions — with gui2proof as the proof and a commit as the unit of evidence.

## Start here

1. **G0 first.** Nothing else is worth running until the p2p tree is one commit
   (`kant-p2p*`, `scripts/p2p-*`, `deploy/`, `Makefile`) separated from the ten
   unrelated dirty files on `feature/archive-select`.
2. Then walk the rungs in order: G1 localhost chat → G2 localhost↔pastebin bytes
   → G3 chroot → G4 Cloudflare → G5 Actions → G6 gui2proof → G7 the contributor
   doc → G8 merge.
3. Each gate has its own Verify line. A green command from another gate proves
   nothing about this one.

## Have running

| thing | where |
|---|---|
| relay + node | `kant-p2p-relay.service`, `kant-p2p-node.service` (loopback 4101/4102, node 4201) |
| public route | `https://solana.solfunmeme.com/kant-relay` (nginx → ws relay → circuit) |
| pastebin | `kant-pastebin` on `127.0.0.1:8090`, store `/mnt/data3/kant/ipfs` (36 582 blocks) |
| chroot | `/mnt/data2/chroot-v2` (what `deploy.sh` ships to) |
| CF twin | `kant-relay-v1` on the kant account; Pages via `.github/workflows/pages.yml` |
| browser checks | `scripts/p2p-{browser,deploy}-check.mjs`, `scripts/kant-file-e2e.mjs`, `web/p2p-page-test.mjs` |

## Traps already paid for

- The browser has never spoken to libp2p — `web/p2p.html` is written against the
  ws room relay. G1 is new code, not a re-run.
- Playwright is imported from `/home/mdupont/projects/arist/gui2lean4/node_modules`,
  which is gone. Fix that before trusting any browser check.
- The node advertises `127.0.0.1/tcp/4101/...` as its circuit: derived from the
  relay's observed address. Config cannot fix it; it needs a code change.
- `systemctl reload nginx` is broken here (dead nix-store conf in `ExecReload`).
  Use `nginx -c /etc/nginx-sm-merged/nginx.conf -s reload`.
- `502` at `/kant-relay` for a plain GET is the healthy answer; `404` means the
  route is gone.
- `cargo build -p kant-p2p-cli` doesn't resolve — use `--manifest-path kant-p2p-cli/Cargo.toml`.
- Kill leftovers with `pkill -x kant-p2p`.

## Done means

All of G0–G8 checked, each with its Verify command run in this session and its
observed output recorded, plus a gui2proof `result.json` from `main` with every
step `ok:true`.
