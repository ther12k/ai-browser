# ADR-0120: Demo harness composition (headless)

**Status:** Accepted
**Refs:** #155 (second C4 slice; issue stays open)

## Context

ADR-0119 landed the repeat/classify/no-retry core.
Issue #155 wants one command composing fixture,
browser, two agents, assertions, and artifacts.

## Decision

- `scripts/reliability_demo.sh [runs]` is the one
  command: full Chromium oracle repeated (default 10,
  bound 1..=100, classified, no hidden retry) plus the
  two-agent synthetic E2E (`two_agents_e2e`, itself 20
  consecutive scenario repeats, #151). Each stage runs
  exactly once; exit codes are classified into a
  sanitized `target/demo-report.json` (stage classes,
  runs, retries 0, artifact names only).
- Headed browser is reported `blocked:#135/#143` in
  the report — never claimed from a headless run.
- Fixture-child execution errors are classified Error
  (not Mismatch) with a dedicated regression test,
  closing the PR #196 residual P3.

## Boundaries

- #155 stays open until headed composition (#135/#143)
  lands. Synthetic only, G-REAL HOLD, thresholds and
  invariants unchanged.
