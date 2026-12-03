#!/usr/bin/env bash
# sops-env.sh — materialize registry secrets as a systemd EnvironmentFile.
#
#   scripts/sops-env.sh                     # apply .sops/pastebin.env.spec
#   scripts/sops-env.sh path/to/other.spec
#
# Why this exists: a secret in a unit's `Environment=` line is readable with
# `systemctl show -p Environment`, i.e. by anything that can talk to systemd.
# A secret in a 0600 file that systemd reads once at start is not. The spec
# below names which registry keys to publish and where; nothing is ever
# printed, and no value reaches argv.
#
# Spec syntax (one directive per line, # comments):
#   out PATH MODE OWNER    systemd EnvironmentFile: NAME=value lines; a spec
#                          may name more than one, each followed by its keys
#   key NAME               registry key to publish into the open out file
#   key NAME=REGISTRY_KEY  publish under another name, so one secret can feed
#                          two services without a second copy in the registry
#   raw NAME PATH MODE OWNER   also write the bare value to PATH (for
#                              readers that expect a token file, not env)
set -euo pipefail

REPO="${SOPS_REPO_ROOT:-$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)}"
REGISTRY="$REPO/.sops/registry.sops.yaml"
SPEC="${1:-$REPO/scripts/pastebin.env.spec}"

die() { printf 'sops-env: %s\n' "$*" >&2; exit 1; }

[ -f "$REGISTRY" ] || die "no registry at $REGISTRY"
[ -f "$SPEC" ] || die "no spec at $SPEC"
command -v sops >/dev/null 2>&1 || die "sops not found"

# The age identity that decrypts this registry lives in the registry owner's
# home (mdupont). A systemd ExecStartPre runs as root with HOME=/root, where a
# DIFFERENT age key exists that matches no recipient — so resolve by "can it
# actually decrypt", owner first, instead of trusting $HOME. An explicit
# SOPS_AGE_KEY_FILE always wins.
if [ -z "${SOPS_AGE_KEY_FILE:-}" ]; then
  OWNER_HOME="$(getent passwd "$(stat -c %u "$REGISTRY")" | cut -d: -f6)"
  for cand in "$OWNER_HOME/.config/sops/age/keys.txt" "${HOME:-}/.config/sops/age/keys.txt"; do
    [ -f "$cand" ] || continue
    if SOPS_AGE_KEY_FILE="$cand" sops -d --output-type json "$REGISTRY" >/dev/null 2>&1; then
      export SOPS_AGE_KEY_FILE="$cand"; break
    fi
  done
fi
[ -n "${SOPS_AGE_KEY_FILE:-}" ] || die "no age key can decrypt $REGISTRY — set SOPS_AGE_KEY_FILE"

# Decrypt to a 0600 scratch file in the repo's own .sops dir (never /tmp, and
# never a world-readable path), hand the path to the writer, delete it after.
WORK="$(mktemp "$REPO/.sops/.env-work.XXXXXX")"
trap 'shred -u "$WORK" 2>/dev/null || rm -f "$WORK"' EXIT
chmod 600 "$WORK"
sops -d --output-type json "$REGISTRY" > "$WORK" 2>"$WORK.err" || {
  cat "$WORK.err" >&2
  rm -f "$WORK.err"
  die "decrypt failed — check SOPS_AGE_KEY_FILE"
}
[ -s "$WORK" ] || die "registry decrypted to nothing — refusing to write an empty env file"
rm -f "$WORK.err"

# The writer takes the JSON by path and the spec by path; values never appear
# in argv, in output, or in a filename.
python3 - "$SPEC" "$WORK" <<'PY'
import json, os, re, sys

spec_path, work = sys.argv[1], sys.argv[2]
doc = json.load(open(work))

SAFE = re.compile(r'^[A-Za-z0-9_+=/:.,@%^~-]+$')
outs = []          # (path, mode, owner, [(emitted name, registry key)])
raws = []           # (name, path, mode, owner)

for lineno, line in enumerate(open(spec_path), 1):
    line = line.split('#', 1)[0].strip()
    if not line:
        continue
    parts = line.split()
    kind = parts[0]
    if kind == 'out' and len(parts) == 4:
        outs.append((parts[1], int(parts[2], 8), parts[3], []))
    elif kind == 'key' and len(parts) == 2:
        if not outs:
            sys.exit(f'sops-env: {spec_path}:{lineno}: key before out')
        emitted, _, source = parts[1].partition('=')
        outs[-1][3].append((emitted, source or emitted))
    elif kind == 'raw' and len(parts) == 5:
        raws.append((parts[1], parts[2], int(parts[3], 8), parts[4]))
    else:
        sys.exit(f'sops-env: {spec_path}:{lineno}: cannot parse {line!r}')

if not outs or not any(o[3] for o in outs):
    sys.exit(f'sops-env: {spec_path}: no out/keys')

def value(name):
    v = doc.get(name)
    if not isinstance(v, str) or not v:
        sys.exit(f'sops-env: registry has no non-empty string {name!r} '
                 f'(top level keys: {sorted(doc)})')
    if '\n' in v or not SAFE.match(v):
        sys.exit(f'sops-env: {name} is not a single-line token-safe value')
    return v

def write_atomic(path, text, mode, owner):
    tmp = f'{path}.tmp.{os.getpid()}'
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, mode)
    with os.fdopen(fd, 'w') as f:
        f.write(text)
    os.chmod(tmp, mode)
    os.replace(tmp, path)
    user, _, group = owner.partition(':')
    os.chown(path, __import__('pwd').getpwnam(user).pw_uid,
             __import__('grp').getgrnam(group or user).gr_gid)
    os.chmod(path, mode)  # chown can clear setuid bits; mode stays explicit

for path, mode, owner, keys in outs:
    body = ''.join(f'{k}={value(src)}\n' for k, src in keys)
    write_atomic(path, body, mode, owner)
    print(f'sops-env: wrote {path} ({len(keys)} keys: {", ".join(k for k, _ in keys)}, mode {mode:o}, {owner})')

for name, rpath, rmode, rowner in raws:
    write_atomic(rpath, value(name), rmode, rowner)
    print(f'sops-env: wrote {rpath} from {name} (mode {rmode:o}, {rowner})')
PY
