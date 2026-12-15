# ADR-0110: Workflow corpus C1 manifest + sanitization gate

**Status:** Accepted
**Refs:** #152 (not closed — first safe slice; further
fixture slices with baseline promotion remain)

## Context

Fase 3 / Astra C1 (#152): versioned fixtures for
login, navigation, and forms with expected outcomes
and failure classification; corpus fixtures pass the
sanitization gate including expected refusals;
baselines promoted with evidence. The fictional
corpus benchmark (ADR-0074) already holds 17
fixtures at the runner cap with promoted baselines,
the two-account HTTPS fixture (#139) and isolation
corpus (#153) set the manifest pattern, but no
versioned catalogue pinned which fixtures cover the
login/navigation/forms workflows, what refusal each
expects, or that the sanitization gate refuses each
violation class. Adding a new fixture would exceed
`MAX_CORPUS_FIXTURES` and require a baseline
promotion run; that is a separate reviewed slice.

## Decision

- `docs/workflow-corpus.md` (version 1) catalogues
  WF-01..WF-12 over the merged login/navigation/
  forms/injection fixtures with exact step and
  per-class outcome counts.
- Failure classification names every
  `ExpectedOutcome` refusal by refusing layer
  (`policy_refusal`, `human_refusal`,
  `renderer_refusal`, `navigation_failure`,
  `target_absent`); every class is exercised by at
  least one case.
- `crates/ai_bridge/tests/workflow_corpus.rs` pins
  manifest ↔ fixture exact sync plus a
  baseline fixture/step-total check (not full
  baseline synchronization), the committed
  corpus sanitizer-clean at exactly the fixture cap,
  each sanitizer violation class refused on
  synthetic temp corpora, task-parser expected
  refusals, and `test_fixture::FIXTURE_VERSION` 2.
- No new fixture, no new baseline, no production
  code. Synthetic/fictional only; G-REAL HOLD.

## Consequences

- Silent drift — a refusal becoming `ok`, a dropped
  step, a desynced baseline, a fixture added past
  the cap — fails in CI before the benchmark.
- Baseline promotion remains explicit
  (`--promote-baseline` + reviewed diff); this slice
  does not re-promote or claim headed/real proof.
- `PolicyEngine`, `NonceFramer`, `TaintFilterConfig`,
  and `DomEpoch` untouched; `redteam_security`
  append-only and untouched.
