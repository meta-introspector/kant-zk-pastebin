#!/usr/bin/env bash
# e2e_github_actions.sh — the GitHub tile's action tier, end to end, against
# the real github-actions-api binary.
#
#   Phase A (default)   offline sandbox: a fake mirror with a planted
#                       refs/pull/1/head, temp tasks/projects/worktrees/state,
#                       a test port. Proves the whole chain a tile click walks:
#                       attach → task → pull → worktree → test → state, plus
#                       every validation refusal on the way.
#   Phase B (LIVE=1)    real api.github.com reads for a real repo — fetch of a
#                       PR (head branch), an issue, and repo metadata. Needs
#                       network; GITHUB_TOKEN/GH_TOKEN optional.
#   Phase C (UI=1)      starts kant-pastebin on a spare port with a temp spool,
#                       posts a paste full of GitHub links, and asserts the
#                       rendered /paste/<id> carries the tile (buttons, script,
#                       gh-api base resolution) — the "from the pastebin UI"
#                       half. Needs the kant-pastebin binary.
#
# Usage:  bash tests/e2e_github_actions.sh
#         LIVE=1 UI=1 bash tests/e2e_github_actions.sh
#
# Env:    GH_E2E_PORT (8095), GH_E2E_UI_PORT (8094), GH_API_BIN, GH_BIN,
#         CARGO_TARGET_DIR — honored so a shared target dir keeps this fast.

set -uo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
PORT="${GH_E2E_PORT:-8095}"
UI_PORT="${GH_E2E_UI_PORT:-8094}"
SB="$(mktemp -d "${TMPDIR:-/tmp/opencode}/gh-e2e-XXXXXX")"
PASS=0
FAIL=0
API_PID=""

say()  { printf '%s\n' "$*"; }
ok()   { PASS=$((PASS + 1)); say "  ✅ $*"; }
bad()  { FAIL=$((FAIL + 1)); say "  ❌ $*"; }
step() { say ""; say "── $*"; }

cleanup() {
  [ -n "$API_PID" ] && kill "$API_PID" 2>/dev/null
  [ -n "${UI_PID:-}" ] && kill "$UI_PID" 2>/dev/null
  wait 2>/dev/null
}
trap cleanup EXIT

expect() { # expect <description> <command...>
  local desc="$1"; shift
  if "$@" >/dev/null 2>&1; then ok "$desc"; else bad "$desc"; fi
}

expect_grep() { # expect_grep <description> <pattern> <file>
  local desc="$1" pat="$2" file="$3"
  if grep -q -- "$pat" "$file" 2>/dev/null; then ok "$desc"; else bad "$desc (wanted /$pat/ in $file)"; fi
}

jval() { # jval <python-expr over d> <file>
  python3 -c '
import json, sys
d = json.load(open(sys.argv[2]))
v = eval(sys.argv[1], {"d": d})
print(v)
' "$1" "$2"
}

post() { # post <path> <json> <outfile>
  curl -sS -o "$3" -w '%{http_code}' -X POST \
    -H 'Content-Type: application/json' -d "$2" \
    "http://127.0.0.1:$PORT/$1"
}

find_bin() { # find_bin <env-overridable path> <name> <cargo bin name>
  local overridable="$1" name="$2" cargo_name="$3"
  if [ -n "$overridable" ] && [ -x "$overridable" ]; then printf '%s' "$overridable"; return 0; fi
  local td="${CARGO_TARGET_DIR:-$REPO_ROOT/target}"
  if [ -x "$td/debug/$name" ]; then printf '%s' "$td/debug/$name"; return 0; fi
  # stderr, not stdout: this message must not become part of the captured path.
  say "  … building $name (first run compiles)" >&2
  (cd "$REPO_ROOT" && cargo build --bin "$cargo_name" >/dev/null 2>&1) || return 1
  [ -x "$td/debug/$name" ] || return 1
  printf '%s' "$td/debug/$name"
}

# ---------------------------------------------------------------------------
# Sandbox — everything the API touches points inside $SB
# ---------------------------------------------------------------------------

step "Phase A — offline sandbox in $SB"

mkdir -p "$SB/src/tests" "$SB/mirrors"
cat > "$SB/projects.json" <<'EOF'
{"default_project": "demo", "projects": {"demo": {"description": "E2E demo project", "tasks": []}}}
EOF

git -C "$SB/src" init -q 2>/dev/null || { git init -q "$SB/src"; }
git -C "$SB/src" -c user.email=e2e@test -c user.name=e2e add -A
printf '# widget\n' > "$SB/src/README.md"
cat > "$SB/src/tests/run_github_tile_tests.sh" <<'EOF'
#!/usr/bin/env bash
echo "quick suite ran in $(pwd)"
exit 0
EOF
chmod +x "$SB/src/tests/run_github_tile_tests.sh"
git -C "$SB/src" -c user.email=e2e@test -c user.name=e2e add -A
git -C "$SB/src" -c user.email=e2e@test -c user.name=e2e commit -qm 'widget'
# A pull ref the mirror will carry: this is what a GitHub PR looks like to git.
git -C "$SB/src" update-ref refs/pull/1/head "$(git -C "$SB/src" rev-parse HEAD)"
git clone --mirror -q "$SB/src" "$SB/mirrors/acme/widget.git" 2>/dev/null \
  || say "  ⚠ mirror clone failed (git clone --mirror)"

export GH_STATE_FILE="$SB/state.json"
export GH_TASKS_ROOT="$SB/tasks"
export GH_PROJECTS_FILE="$SB/projects.json"
export GH_WORKTREE_ROOT="$SB/worktrees"
export GH_MIRROR_ROOT="$SB/mirrors"
export GH_REPO_PATH="$SB/no-checkout-here"
export GH_ACTIONS_ADDR="127.0.0.1:$PORT"
export GH_TEST_TIMEOUT_SECS=120
unset GITHUB_TOKEN GH_TOKEN 2>/dev/null || true
mkdir -p "$SB/tasks" "$SB/worktrees"

API_BIN="$(find_bin "${GH_API_BIN:-}" github-actions-api github-actions-api)" || {
  say "❌ cannot build github-actions-api"; exit 1
}
say "  binary: $API_BIN"

"$API_BIN" > "$SB/api.log" 2>&1 &
API_PID=$!
for _ in $(seq 1 60); do
  curl -sf "http://127.0.0.1:$PORT/health" >/dev/null 2>&1 && break
  sleep 0.25
done
if curl -sf "http://127.0.0.1:$PORT/health" >/dev/null 2>&1; then
  ok "service is up (health)"
else
  bad "service never came up — log:"
  sed -n '1,20p' "$SB/api.log"
  exit 1
fi

step "A1 · GET /projects sees the registry"
code=$(curl -sS -o "$SB/projects.out" -w '%{http_code}' "http://127.0.0.1:$PORT/projects")
[ "$code" = 200 ] && ok "200" || bad "GET /projects → $code"
expect_grep "demo project listed" '"name":"demo"' "$SB/projects.out"

step "A2 · 📎 Attach upserts a record"
code=$(post attach '{"owner":"acme","repo":"widget","kind":"issue","number":7,"project":"demo","title":"Fix the widget"}' "$SB/attach.out")
[ "$code" = 200 ] && ok "200" || { bad "attach → $code"; cat "$SB/attach.out"; }
expect_grep "record key" 'acme/widget#issue-7' "$SB/attach.out"
expect_grep "state file written" 'acme/widget#issue-7' "$SB/state.json"
# idempotent: same key again does not duplicate
post attach '{"owner":"acme","repo":"widget","kind":"issue","number":7,"project":"demo","title":"Fix the widget (edited)"}' "$SB/attach2.out" >/dev/null
count=$(python3 -c 'import json;print(len(json.load(open("'"$SB"'/state.json"))["records"]))')
[ "$count" = 1 ] && ok "re-attach kept a single record" || bad "records=$count, want 1"

step "A3 · 📋 Task writes SYSTEM.md and joins the project"
code=$(post task '{"owner":"acme","repo":"widget","kind":"issue","number":7,"project":"demo","title":"Fix the widget"}' "$SB/task.out")
[ "$code" = 200 ] && ok "200" || { bad "task → $code"; cat "$SB/task.out"; }
TASK_DIR="$(find "$SB/tasks" -maxdepth 1 -mindepth 1 -type d | head -1)"
if [ -n "$TASK_DIR" ]; then
  ok "task dir created: ${TASK_DIR#"$SB/tasks"/}"
  expect_grep "SYSTEM.md has Name" '\*\*Name:\*\*' "$TASK_DIR/SYSTEM.md"
  expect_grep "SYSTEM.md has Issue link" 'github.com/acme/widget/issues/7' "$TASK_DIR/SYSTEM.md"
  expect_grep "SYSTEM.md has Status" '\*\*Status:\*\* OPEN' "$TASK_DIR/SYSTEM.md"
else
  bad "no task dir under $SB/tasks"
fi
TASK_NAME="${TASK_DIR##*/}"
[ -n "$TASK_NAME" ] || TASK_NAME="none"
expect_grep "projects.json lists the task" "\"$TASK_NAME\"" "$SB/projects.json"

step "A3b · unknown project refuses with the available list"
code=$(post task '{"owner":"acme","repo":"widget","kind":"issue","number":8,"project":"nope"}' "$SB/badproj.out")
[ "$code" = 400 ] && ok "400" || bad "task(nope) → $code, want 400"
expect_grep "names the available projects" 'unknown project' "$SB/badproj.out"
expect_grep "lists demo" 'demo' "$SB/badproj.out"

step "A4 · 🔀 Pull branch fetches refs/pull/1/head"
code=$(post pull '{"owner":"acme","repo":"widget","number":1}' "$SB/pull.out")
[ "$code" = 200 ] && ok "200" || { bad "pull → $code"; cat "$SB/pull.out"; }
expect_grep "message names the branch" 'gh-pr-1' "$SB/pull.out"
if git -C "$SB/mirrors/acme/widget.git" rev-parse --verify --quiet refs/heads/gh-pr-1 >/dev/null; then
  ok "refs/heads/gh-pr-1 exists in the mirror"
else
  bad "refs/heads/gh-pr-1 missing"
fi
expect_grep "record carries the branch" '"branch": "gh-pr-1"' "$SB/state.json"

step "A5 · unsafe inputs are refused before any git runs"
code=$(post worktree '{"name":"../../evil","branch":"gh-pr-1"}' "$SB/evil.out")
[ "$code" = 400 ] && ok "worktree name ../../evil → 400" || bad "worktree ../../evil → $code, want 400"
code=$(post worktree '{"name":"ok","branch":"--upload-pack=/tmp/x"}' "$SB/evil2.out")
[ "$code" = 400 ] && ok "branch --upload-pack=… → 400" || bad "malicious branch → $code, want 400"
code=$(post test '{"worktree":"../outside","suite":"quick"}' "$SB/evil3.out")
[ "$code" = 400 ] && ok "test ../outside → 400" || bad "worktree escape → $code, want 400"
code=$(post pull '{"owner":"acme","repo":"widget","number":0}' "$SB/evil4.out")
[ "$code" = 400 ] && ok "pull #0 → 400" || bad "pull #0 → $code, want 400"

step "A6 · 🥾 Worktree cuts the pulled branch"
code=$(post worktree '{"name":"e2e-widget","branch":"gh-pr-1","owner":"acme","repo":"widget"}' "$SB/wt.out")
[ "$code" = 200 ] && ok "200" || { bad "worktree → $code"; cat "$SB/wt.out"; }
if [ -d "$SB/worktrees/e2e-widget" ] && git -C "$SB/worktrees/e2e-widget" rev-parse --show-toplevel >/dev/null 2>&1; then
  ok "worktree exists and is a git checkout"
else
  bad "worktree missing or not a checkout"
fi
wt_branch=$(git -C "$SB/worktrees/e2e-widget" branch --show-current 2>/dev/null)
[ "$wt_branch" = "gh-pr-1" ] && ok "checked out on gh-pr-1" || bad "branch=$wt_branch, want gh-pr-1"
expect_grep "record carries the worktree" '"worktree": .*e2e-widget' "$SB/state.json"
# twice is an error, not a clobber
code=$(post worktree '{"name":"e2e-widget","branch":"gh-pr-1"}' "$SB/wt2.out")
[ "$code" != 200 ] && ok "duplicate worktree refused → $code" || bad "duplicate worktree allowed"

step "A7 · 🧪 Test runs the suite inside that worktree"
code=$(post test '{"worktree":"e2e-widget","suite":"quick"}' "$SB/test.out")
[ "$code" = 200 ] && ok "200" || { bad "test → $code"; cat "$SB/test.out"; }
expect_grep "suite reported ok" '"status":"ok"' "$SB/test.out"
expect_grep "the planted suite actually ran" 'quick suite ran in' "$SB/test.out"
code=$(post test '{"worktree":"e2e-widget","suite":"nosuch"}' "$SB/test2.out")
[ "$code" != 200 ] && ok "unknown suite refused → $code" || bad "unknown suite allowed"

step "A8 · 📄 State tells the whole story"
curl -sS -o "$SB/state.out" "http://127.0.0.1:$PORT/state"
python3 - "$SB/state.out" <<'PYEOF' && ok "state has the task and the branch+worktree records" \
  || bad "state is missing a record"
import json, sys
d = json.load(open(sys.argv[1]))["result"]["records"]
by_key = {r["key"]: r for r in d}
issue = by_key.get("acme/widget#issue-7", {})
pull = by_key.get("acme/widget#pull-1", {})
assert issue.get("task"), "issue record has no task"
assert issue.get("project") == "demo", issue.get("project")
assert pull.get("branch") == "gh-pr-1", pull.get("branch")
assert "e2e-widget" in (pull.get("worktree") or ""), pull.get("worktree")
PYEOF

if command -v task-runner >/dev/null 2>&1 && [ -n "${TASK_DIR:-}" ] && [ -d "${TASK_DIR:-/nonexistent}" ]; then
  step "A9 · task-runner reads the created task"
  if task-runner info --task "$TASK_DIR" 2>&1 | grep -q 'SYSTEM.md'; then
    ok "task-runner info lists SYSTEM.md"
  else
    bad "task-runner cannot read the task"
  fi
fi

# ---------------------------------------------------------------------------
# Phase B — the real API
# ---------------------------------------------------------------------------

if [ "${LIVE:-0}" = "1" ]; then
  step "Phase B — live fetch from api.github.com (meta-introspector/kant-zk-pastebin)"
  if [ -n "${GITHUB_TOKEN:-}${GH_TOKEN:-}" ]; then ok "token present"; else say "  ⚠ no token (60 req/h)"; fi
  code=$(post fetch '{"owner":"meta-introspector","repo":"kant-zk-pastebin","kind":"pull","number":35}' "$SB/lpull.out")
  [ "$code" = 200 ] && ok "fetch PR #35 → 200" || { bad "fetch PR → $code"; cat "$SB/lpull.out"; }
  expect_grep "kind is pull" '"kind":"pull"' "$SB/lpull.out"
  python3 - "$SB/lpull.out" <<'PYEOF' && ok "head branch is populated" || bad "head.ref missing"
import json, sys
d = json.load(open(sys.argv[1]))["result"]["data"]
assert d["kind"] == "pull" and d.get("head", {}).get("ref"), d
assert d.get("title"), d
PYEOF
  code=$(post fetch '{"owner":"meta-introspector","repo":"kant-zk-pastebin","kind":"issue","number":8}' "$SB/lishue.out")
  [ "$code" = 200 ] && ok "fetch issue #8 → 200" || bad "fetch issue → $code"
  expect_grep "kind is issue" '"kind":"issue"' "$SB/lishue.out"
  code=$(post fetch '{"owner":"meta-introspector","repo":"kant-zk-pastebin","kind":"repo"}' "$SB/lrepo.out")
  [ "$code" = 200 ] && ok "fetch repo → 200" || bad "fetch repo → $code"
  expect_grep "open pulls listed" 'open_pulls' "$SB/lrepo.out"
fi

# ---------------------------------------------------------------------------
# Phase C — through the pastebin UI
# ---------------------------------------------------------------------------

if [ "${UI:-0}" = "1" ]; then
  step "Phase C — the tile renders on /paste/<id>"
  PB_BIN="$(find_bin "${GH_BIN:-}" kant-pastebin kant-pastebin)" || {
    say "  ⚠ cannot build kant-pastebin — skipping UI phase"
  }
  if [ -n "${PB_BIN:-}" ] && [ -x "${PB_BIN:-}" ]; then
    mkdir -p "$SB/spool"
    UUCP_SPOOL="$SB/spool" \
    BIND_ADDR="127.0.0.1:$UI_PORT" \
      "$PB_BIN" > "$SB/pastebin.log" 2>&1 &
    UI_PID=$!
    for _ in $(seq 1 120); do
      curl -sf "http://127.0.0.1:$UI_PORT/api/version" >/dev/null 2>&1 && break
      sleep 0.5
    done
    if curl -sf "http://127.0.0.1:$UI_PORT/api/version" >/dev/null 2>&1; then
      ok "pastebin up on :$UI_PORT"
      # A paste that mentions an issue, a PR and a repo.
      resp=$(curl -sS -X POST -H 'Content-Type: application/json' \
        -d '{"title":"GitHub tile e2e","content":"Track https://github.com/acme/widget/issues/7 and the PR github.com/acme/widget/pull/1 — also see https://github.com/acme/widget for context."}' \
        "http://127.0.0.1:$UI_PORT/paste")
      paste_id=$(printf '%s' "$resp" | python3 -c 'import json,sys;
try:
  d=json.load(sys.stdin); print(d.get("id") or d.get("paste_id") or "")
except Exception: print("")')
      if [ -n "$paste_id" ]; then
        ok "paste created: $paste_id"
        curl -sS "http://127.0.0.1:$UI_PORT/paste/$paste_id" -o "$SB/paste.html"
        expect_grep "tile container rendered" 'github-tile' "$SB/paste.html"
        expect_grep "issue ref labelled" 'acme/widget#7' "$SB/paste.html"
        expect_grep "pull ref labelled" 'acme/widget#1' "$SB/paste.html"
        expect_grep "repo ref labelled" 'acme/widget</code>' "$SB/paste.html"
        expect_grep "Fetch buttons" 'ghTile(.*fetch' "$SB/paste.html"
        # The Pull button must appear exactly once — on the PR row, not on the
        # issue or repo rows.
        n_pull=$(grep -o '🔀 Pull branch' "$SB/paste.html" | wc -l)
        [ "$n_pull" = 1 ] && ok "Pull branch button exactly once (PR row only)" \
          || bad "Pull branch buttons: $n_pull, want 1"
        expect_grep "control bar: worktree + test" 'ghCtl(.*worktree' "$SB/paste.html"
        expect_grep "gh-api base resolution script" "/gh-api'" "$SB/paste.html"
        if grep -q '/plugin/github/' "$SB/paste.html"; then
          bad "tile references /plugin/github/ (would run in the web tier)"
        else
          ok "tile never references /plugin/github/"
        fi
      else
        bad "paste creation returned no id: $resp"
      fi
    else
      bad "pastebin did not come up on :$UI_PORT — log:"
      sed -n '1,30p' "$SB/pastebin.log"
    fi
  fi
fi

# ---------------------------------------------------------------------------

say ""
say "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"
say "  passed: $PASS   failed: $FAIL"
say "  sandbox: $SB"
if [ "$FAIL" -gt 0 ]; then
  say "  api log: $SB/api.log"
  exit 1
fi
exit 0
