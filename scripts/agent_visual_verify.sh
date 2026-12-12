#!/usr/bin/env bash
# Render a golden fixture, run the 3-gate differential, and
# write the PNG next to the report. Usage:
#   scripts/agent_visual_verify.sh [fixture]
# Required after layout/compositor/css changes; attach the
# output + PNG to the PR report.
set -euo pipefail
cd "$(dirname "$0")/.."
FIXTURE="${1:-centered_card}"
OUT="${TMPDIR:-/tmp}/ai_browser_visual_${FIXTURE}.png"
cargo run --quiet -p diff_harness --bin agent_visual_verify -- "$FIXTURE" --out "$OUT"
echo "visual artifact: $OUT"
