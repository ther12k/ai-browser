#!/usr/bin/env bash
# Wrapper-level regression for #202: the demo harness exit
# status must follow the combined verdict. Failure takes
# precedence over skip; exit 0 requires both stages to pass.
# A stub `cargo` on PATH stands in for both stages, so this
# runs display-free with no build.
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
mkdir -p "$TMP/scripts" "$TMP/bin"
cp "$ROOT/scripts/reliability_demo.sh" "$TMP/scripts/"
cat > "$TMP/bin/cargo" <<'STUB'
#!/usr/bin/env bash
case "$*" in
  *--reliability-runs*) exit "${ORACLE_STUB_RC:-0}" ;;
  *two_agents_e2e*) exit "${AGENTS_STUB_RC:-0}" ;;
  *) echo "unexpected cargo args: $*" >&2; exit 99 ;;
esac
STUB
chmod +x "$TMP/bin/cargo" "$TMP/scripts/reliability_demo.sh"

failures=0
check() {
  # check <name> <oracle_rc> <agents_rc> <want_exit> <want_verdict>
  local name="$1" oracle_rc="$2" agents_rc="$3"
  local want_exit="$4" want_verdict="$5"
  # No stale report may satisfy this case's verdict assert.
  rm -f "$TMP/target/demo-report.json" || {
    echo "FAIL $name: cannot remove stale report" >&2
    failures=$((failures + 1))
    return
  }
  ORACLE_STUB_RC="$oracle_rc" AGENTS_STUB_RC="$agents_rc" \
    PATH="$TMP/bin:$PATH" \
    bash "$TMP/scripts/reliability_demo.sh" 1 >/dev/null 2>&1
  local got_exit=$?
  local got_verdict
  got_verdict="$(python3 -c \
    'import json,sys; print(json.load(open(sys.argv[1]))["verdict"])' \
    "$TMP/target/demo-report.json" 2>/dev/null || echo MISSING)"
  if [ "$got_exit" -ne "$want_exit" ] || [ "$got_verdict" != "$want_verdict" ]; then
    echo "FAIL $name: exit=$got_exit (want $want_exit)" \
      "verdict=$got_verdict (want $want_verdict)" >&2
    failures=$((failures + 1))
  else
    echo "ok $name: exit=$got_exit verdict=$got_verdict"
  fi
}

# Oracle skip (3) must not mask a two-agent failure (101).
check skip-plus-fail 3 101 101 fail
check skip-plus-pass 3 0 3 skipped
check pass-plus-pass 0 0 0 pass
check pass-plus-fail 0 101 101 fail
# Failure also wins when it is the oracle stage that fails.
check fail-plus-skip 1 3 1 fail
check fail-plus-pass 1 0 1 fail
check pass-plus-skip 0 3 3 skipped
check skip-plus-skip 3 3 3 skipped
check fail-plus-fail 1 101 1 fail

if [ "$failures" -ne 0 ]; then
  echo "reliability_demo exit regression: $failures failure(s)" >&2
  exit 1
fi
echo "reliability_demo exit regression: pass"
