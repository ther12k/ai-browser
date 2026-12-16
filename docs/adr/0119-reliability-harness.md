# ADR-0119: Reliability harness core (repeat, classify, no retry)

**Status:** Accepted
**Refs:** #155 (first C4 slice; issue stays open)

## Context

Issue #155 (C4) asks for one command — fixture, headed
browser, two agents, assertions, artifacts — repeatable
without flaky failure or hidden retry; DoD: repeat runs
recorded, artifacts sanitized, failures classified not
retried silently. Headed proof is blocked on #135/#143,
so this slice lands the headless repeat core honestly
and keeps #155 open.

## Decision

- `diff_harness::reliability::run_reliability` invokes
  the oracle exactly `runs` times: no retry, no early
  exit. Every run is recorded with a class — `pass`,
  `mismatch`, `skipped`, `error` — plus bounded metrics
  (fixture/network counts, worst delta, mismatch
  counts).
- Mixed pass/non-pass is `flaky: true` and fails, even
  if most runs pass. All-skipped is verdict `skipped`
  (exit 3 in the CLI), never pass. Zero runs fails.
- Artifacts are sanitized by construction: counts,
  classes, and metrics only — no paths, page text,
  error strings, or credential material.
- One command: `agent_visual_verify --reliability-runs N`
  (10 for local/demo; CI gate runs 3 to bound time),
  writing `target/reliability-report.json`.
- Tests prove exact invocation count under failure
  (no hidden retry), flaky classification, error/skip
  classification, artifact sanitization, zero-run fail.

## Boundaries

- Headless oracle repeat only. Headed browser, two
  agents in one demo command, and screenshot artifacts
  remain #155 follow-ups (#135/#143 headed proof;
  two-agent synthetic E2E exists separately, #151).
- Synthetic fixtures only, G-REAL HOLD, thresholds
  unchanged, invariants untouched.
