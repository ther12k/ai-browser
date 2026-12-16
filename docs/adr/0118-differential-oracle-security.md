# ADR-0118: Differential oracle C3 — security (absolute)

**Status:** Accepted
**Refs:** #154 (final C3 slice: visual ADR-0071,
semantic ADR-0116, network ADR-0117, security here)

## Context

Issue #154 (C3) asks for semantic, network, visual
(tolerance), and security (absolute) differential
against a reference browser, with an automated diff
report and unchanged thresholds. Visual, semantic, and
network exist. Security must be absolute: no tolerance,
no allowlist, exact per-side ledgers.

## Decision

- Five security cases join the pinned network-oracle
  case set (now exactly eleven; a shrunk or duplicated set
  fails the summary, ADR-0117):
  - `userinfo_initial_url` (expected divergence):
    synthetic URL userinfo credentials are refused by
    our client before any socket opens — ledger empty,
    error `origin_not_allowed` — while Chromium strips
    them and loads without `Authorization` (no 401
    challenge in this fixture). This required
    a real fix: `TabNetworkClient` now refuses userinfo
    on the initial URL for every client, not only
    restricted ones (custody ADR-0095). The URL never
    rides the error.
  - `redirect_to_userinfo` (expected divergence): a
    same-origin redirect hop carrying userinfo is
    refused by our navigation gate (ADR-0084); Chromium
    follows with userinfo stripped, no `Authorization`.
  - `cookie_foreign_domain` (absolute agreement): a
    `Set-Cookie` for a foreign `Domain` is echoed by
    neither side.
  - `cookie_path_scope` (absolute agreement): a
    `Path`-scoped cookie is not sent outside its path
    by either side.
  - `cookie_path_in_scope` (matched control): the same
    `Path=/other` stimulus redirected inside its path
    is echoed by Chromium and never by our client,
    proving the scoped stimulus is real. Route-level
    tests also assert the exact scoped `Set-Cookie`
    stimulus for every cookie case, so omitting the
    header cannot trivially pass.
- Credential material is synthetic and presence-only:
  ledgers record `Cookie`/`Authorization` presence,
  never values; the synthetic password appears in no
  ledger, scorecard, or error.
- Capture completeness stays fail-closed (ADR-0117):
  any capture failure invalidates the case.

## Boundaries

- Synthetic loopback GET document navigation only.
  Subresources, form POST wire behaviour, TLS, mixed
  content, CSP, sandbox/endpoint confinement (#136),
  headed behaviour (#135/#143), and general browser
  security parity are not claimed.
- Invariants PolicyEngine, NonceFramer,
  TaintFilterConfig, DomEpoch untouched. Oracle
  geometry threshold 2px and empty allowlist
  unchanged. G-REAL HOLD unchanged; no real accounts.
- With this slice the #154 DoD is met: automated diff
  report covering visual, semantic, network, and
  security; regressions documented per slice;
  thresholds unchanged.
