#!/usr/bin/env bash
# One-command reliability/demo harness (ADR-0119/0120, #155).
# Headless composition: full Chromium oracle repeated
# (classified, no hidden retry) + two-agent synthetic E2E.
# Headed browser proof remains blocked on #135/#143 and is
# reported as blocked, never claimed.
# Usage: scripts/reliability_demo.sh [runs 1..100, default 10]
set -uo pipefail
cd "$(dirname "$0")/.." || exit 2
if [ "$#" -ge 1 ]; then RUNS="$1"; else RUNS=10; fi
case "$RUNS" in
  ''|*[!0-9]*|????*) echo "runs must be an integer in 1..=100" >&2; exit 2 ;;
esac
# At most 3 digits here, so arithmetic cannot overflow.
if [ "$RUNS" -lt 1 ] || [ "$RUNS" -gt 100 ]; then
  echo "runs must be an integer in 1..=100" >&2; exit 2
fi
mkdir -p target || exit 2
# No stale evidence: a prior report must never look
# current if this run fails before writing a fresh one.
rm -f target/demo-report.json target/demo-report.json.tmp target/reliability-report.json || exit 2

# Each stage runs exactly once; failures are classified in
# the report, never retried silently.
cargo run --quiet -p diff_harness --bin agent_visual_verify -- \
  --reliability-runs "$RUNS"
ORACLE_RC=$?

cargo test --quiet --locked -p ai_bridge --test two_agents_e2e
AGENTS_RC=$?

ORACLE_RC="$ORACLE_RC" AGENTS_RC="$AGENTS_RC" RUNS="$RUNS" python3 - <<'PY'
import json, os
def classify(rc):
    return {0: "pass", 3: "skipped"}.get(rc, "fail")
report = {
    "harness": "reliability_demo",
    "runs_requested": int(os.environ["RUNS"]),
    "oracle_repeat": classify(int(os.environ["ORACLE_RC"])),
    "two_agent_e2e": classify(int(os.environ["AGENTS_RC"])),
    "headed": "blocked:#135/#143",
    "artifacts": ["target/reliability-report.json"] if os.path.exists("target/reliability-report.json") else [],
    "retries": 0,
}
report["verdict"] = (
    "pass"
    if report["oracle_repeat"] == "pass" and report["two_agent_e2e"] == "pass"
    else "skipped"
    if "skipped" in (report["oracle_repeat"], report["two_agent_e2e"])
    and "fail" not in (report["oracle_repeat"], report["two_agent_e2e"])
    else "fail"
)
with open("target/demo-report.json.tmp", "w") as f:
    json.dump(report, f, indent=2)
    f.write("\n")
os.replace("target/demo-report.json.tmp", "target/demo-report.json")
print("demo_report:", json.dumps(report))
PY
REPORT_RC=$?
if [ "$REPORT_RC" -ne 0 ]; then
  echo "demo report generation failed" >&2
  rm -f target/demo-report.json.tmp
  exit 2
fi
echo "demo artifact: target/demo-report.json"
# Exit status follows the combined verdict (#202): failure
# takes precedence over skip, so an oracle skip (3) can
# never mask a failed two-agent stage. Exit 0 requires
# both stages to pass; report-write errors stay exit 2.
if [ "$ORACLE_RC" -ne 0 ] && [ "$ORACLE_RC" -ne 3 ]; then
  exit "$ORACLE_RC"
fi
if [ "$AGENTS_RC" -ne 0 ] && [ "$AGENTS_RC" -ne 3 ]; then
  exit "$AGENTS_RC"
fi
if [ "$ORACLE_RC" -eq 3 ] || [ "$AGENTS_RC" -eq 3 ]; then
  exit 3
fi
exit 0
