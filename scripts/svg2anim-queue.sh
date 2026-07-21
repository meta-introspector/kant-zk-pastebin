#!/usr/bin/env bash
set -euo pipefail

JOBS_DIR="/srv/kant/svg2anim-jobs"
RESULTS_DIR="/srv/kant/svg2anim-results"
ARISTO_LIST="${1:-$HOME/aristotle-results/all_svg.txt}"

mkdir -p "$JOBS_DIR" "$RESULTS_DIR"

declare -A seen

while IFS= read -r src; do
  [ -n "$src" ] || continue
  [[ "$src" == *.svg ]] || continue
  [[ -f "$src" ]] || continue

  # dedup by content hash
  h=$(sha256sum "$src" | cut -c1-16)
  if [[ -n "${seen[$h]:-}" ]]; then
    continue
  fi
  seen[$h]=1

  # skip static SVGs
  if ! grep -qiE '<(animate|animateTransform|animateMotion|set)[> ]' "$src" && \
     ! grep -qiE '<script[> ]|javascript:' "$src"; then
    continue
  fi

  echo "$src" > "$JOBS_DIR/$h"
done < "$ARISTO_LIST"

echo "Queued ${#seen[@]} unique animated SVG jobs"
