#!/usr/bin/env bash
# host-static-git.sh — host the branch as a clone-able static git repo.
#
#   bash scripts/host-static-git.sh --repo . --out dist/source-site/git
#
# Builds a one-commit bare snapshot of HEAD and makes it servable over git's
# dumb HTTP protocol (git update-server-info): HEAD, info/refs,
# objects/info/packs, objects/pack/*.pack + *.idx. The bare repo is written to
#   <out>/kant-zk-pastebin
# (no .git suffix: Cloudflare Workers assets do not serve directories whose
# name ends in .git) so the Worker serves it at /source/git/kant-zk-pastebin and
#   git clone https://ipfs-public.jmikedupont2.workers.dev/source/git/kant-zk-pastebin
# works with no server-side git process.
#
# Why a snapshot: the branch history pack is ~450 MiB (larger than a Worker
# asset can hold). A one-commit snapshot of HEAD is ~10 MiB, and still clones
# into a real git repo with all files and the same branch name.
set -euo pipefail

repo="."
out="git"
branch="buffy/pastebin-long-jobs"
while [ $# -gt 0 ]; do
  case "$1" in
    --repo) repo="$2"; shift 2 ;;
    --out) out="$2"; shift 2 ;;
    --branch) branch="$2"; shift 2 ;;
    *) echo "host-static-git: unknown argument $1" >&2; exit 2 ;;
  esac
done
repo="$(cd "$repo" && pwd)"
out_abs="$(mkdir -p "$out" && cd "$out" && pwd)"

commit="$(git -C "$repo" rev-parse --short HEAD)"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
mkdir -p "$tmp/tree"
git -C "$repo" archive HEAD | tar -x -C "$tmp/tree"

cd "$tmp/tree"
git init -q -b "$branch"
git add -A
git -c user.name='Kant Pastebin' -c user.email='noreply@meta-introspector.example' \
  commit -q -m "static mirror snapshot of $branch ($commit)"
git clone -q --bare --no-hardlinks . "$tmp/kant-zk-pastebin.git"
cd "$tmp/kant-zk-pastebin.git"
rm -rf hooks logs
git gc -q --prune=now
git branch main HEAD 2>/dev/null || true
git symbolic-ref HEAD refs/heads/main
git update-server-info

rm -rf "$out_abs/kant-zk-pastebin"
cp -a "$tmp/kant-zk-pastebin.git" "$out_abs/kant-zk-pastebin"
rm -f "$out_abs/kant-zk-pastebin/description"
gbk="$out_abs/kant-zk-pastebin"
size="$(du -sk "$gbk" | awk '{print $1}')"
pack="$(find "$gbk/objects/pack" -name '*.pack' -printf '%s\n' 2>/dev/null | sort -n | tail -1)"
pack="${pack:-0}"
echo "static git: $gbk ($((size / 1024)) MiB total, pack $((pack / 1048576)) MiB, branch $branch + mirror branch main, commit $commit)"
if [ "$pack" -gt $((24 * 1024 * 1024)) ]; then
  echo "host-static-git: pack is larger than 24 MiB; a Worker asset cannot hold it" >&2
  exit 1
fi
