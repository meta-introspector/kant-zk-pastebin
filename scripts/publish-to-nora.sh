#!/usr/bin/env bash
# Publish one crate of this repository to nora, without a second run failing.
#
#   scripts/publish-to-nora.sh <crate-path> <index-prefix> [--verify]
#
# Two things this does that `cargo publish` alone does not:
#
#   1. It publishes what the commit holds, not what the working tree holds. The
#      crate is extracted with `git archive HEAD <crate-path>` into a scratch
#      directory and published from there. That is not fussiness: cargo asks git
#      which files belong to the crate, and this repository has a submodule
#      (`vendor/rust-ipfs`) that is not checked out in the deploy worktree, so a
#      publish from inside the repo dies with a bare "No such file or directory"
#      before it ever reaches the registry.
#   2. It is idempotent and it verifies. If the crate's version is already in
#      the index the upload is skipped, and either way the last word comes from
#      reading the sparse-index document cargo itself would request (name
#      length 1 → 1/x/, 2 → 2/x/, 3 → 3/x/name, 4+ → ab/cd/name). nora has no
#      listing API, so "is it there" is asked per crate and names the version.
set -euo pipefail

INDEX="${NORA_INDEX:-http://127.0.0.1:4000/cargo/index}"
REGISTRY="${NORA_REGISTRY:-nora}"

if [ $# -lt 2 ]; then
    echo "usage: $0 <crate-path> <index-prefix> [--verify]" >&2
    exit 2
fi
path="$1"
prefix="$2"
verify_only=0
[ "${3:-}" = "--verify" ] && verify_only=1

repo=$(git rev-parse --show-toplevel 2>/dev/null) || {
    echo "not inside a git work tree; the published bytes must come from a commit" >&2
    exit 1
}

name=$(git show "HEAD:$path/Cargo.toml" | sed -n 's/^name[[:space:]]*=[[:space:]]*"\(.*\)"/\1/p' | head -1)
version=$(git show "HEAD:$path/Cargo.toml" | sed -n 's/^version[[:space:]]*=[[:space:]]*"\(.*\)"/\1/p' | head -1)
if [ -z "$name" ] || [ -z "$version" ]; then
    echo "HEAD:$path/Cargo.toml has no name/version" >&2
    exit 1
fi

url="$INDEX/$prefix"
headers=$(mktemp)
trap 'rm -f "$headers"' EXIT

present() {
    # The document is JSON-lines; the version is what matters, not the shape.
    curl -fsS --max-time 15 "$url" 2>/dev/null | grep -q "\"vers\":\"$version\""
}

echo "== $name $version → $url"
if [ "$verify_only" = "1" ]; then
    if present; then
        echo "   verified: $name $version is in nora"
        exit 0
    fi
    echo "   MISSING: $name $version is not in nora" >&2
    exit 1
fi

if present; then
    echo "   already published; nothing to upload"
    exit 0
fi

if [ -n "$(git status --porcelain -- "$path")" ]; then
    echo "   note: $path has uncommitted changes; publishing HEAD, not them" >&2
fi

stage=$(mktemp -d)
trap 'rm -rf "$stage" "$headers"' EXIT
git archive HEAD "$path" | tar -x -C "$stage"

crate_dir="$stage/$path"
echo "   staged from HEAD into $crate_dir"
( cd "$crate_dir" && cargo publish --registry "$REGISTRY" --allow-dirty )

# The upload answering 200 is not the same as the index publishing it.
for _ in 1 2 3 4 5 6 7 8 9 10; do
    if present; then
        echo "   published and visible in the index"
        exit 0
    fi
    sleep 1
done
echo "   cargo said it published, but $url does not name $version" >&2
exit 1
