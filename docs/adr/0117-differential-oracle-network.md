# ADR-0117: Differential oracle C3 — network ledger

**Status:** Accepted
**Refs:** #154 (second C3 slice; the issue stays open
for the remaining security differential)

## Context

The Chromium oracle compared layout geometry
(ADR-0071) and semantic projection (ADR-0116) from
fixture files. Neither proved what either engine puts
on the wire during document navigation: which requests
are made, in which order, with which targets, and
whether credentials ride along. Issue #154 (C3) asks
for semantic, network, visual, and security
differential; visual and semantic exist, so this slice
adds network.

## Decision

- A synthetic loopback HTTP server records an exact
  request ledger per navigation case: method, request
  target, status sent, and `Cookie`/`Authorization`
  presence. Header values are never recorded, so no
  credential material can enter the ledger, scorecard,
  or CI log.
- Our `TabNetworkClient` and headless Chromium each
  navigate the same cases against fresh servers:
  plain document, same-origin redirect chain
  (302 then 301), 404, and query-plus-fragment (the
  query reaches the server byte-for-byte; the fragment
  reaches it on neither side). Ledgers must match
  exactly, entry for entry, in order, and the final
  body text must equal the expected marker exactly —
  no substring matching anywhere in the comparison.
- Two expected divergences are asserted exactly per
  side instead of absorbed by a tolerance:
  - Cookie custody: our renderer client has no cookie
    jar (ADR-0095), so a `Set-Cookie` on a redirect is
    never echoed; Chromium echoes it on the hop. Both
    ledgers are pinned, and the case fails if the
    divergence stops happening.
  - Cross-origin redirect: our same-origin navigation
    gate (ADR-0084) refuses the hop before any request
    reaches the second origin; Chromium follows it.
    The plain (unrestricted) client is used so the
    gate, not the corpus origin guard, is measured.
- The network cases run on every completed oracle
  run, subset or all, under the same fail-closed
  SKIPPED/required rule as the fixture oracle: no
  Chromium plus required is an error, no Chromium
  locally is an explicit skip whose summary carries
  zero network cases, and a completed run whose
  network case set is not exactly the pinned six
  (shrunk, duplicated, or failing) cannot pass.
- Ledger completeness is fail-closed: shutdown drains
  connections already queued in the listen backlog
  before joining handlers, and any capture failure —
  accept error, worker panic, incomplete or
  unparseable request head, response write failure —
  invalidates the scorecard instead of returning
  surviving entries. An empty speculative socket is
  the only no-entry connection. Server cleanup is
  RAII on every failure exit. Each Chromium run uses
  an exclusively created owner-only (0700 on Unix)
  profile directory — never a predictable path
  adopted or deleted — and a cleanup failure is
  surfaced as an error. Body-text comparison is
  exact, untrimmed.
- Scorecard: per-case ledgers for both sides and both
  origins, expected-divergence flag, verdict, and
  bounded error; the summary carries case and
  mismatch counts. Ledger targets are fixture-authored
  synthetic paths, safe to print.
- Mutation tests prove every ledger field, broken one
  at a time, is detected, including extra, missing,
  reordered, and substring-similar entries; our-side
  loopback tests pin every case expectation without
  Chromium.

## Boundaries

- GET document navigation only. Subresource loading,
  form POST wire behaviour, header parity beyond
  credential presence (User-Agent/Accept differ by
  design), TLS, and HTTP/2 are not claimed.
- The two divergence cases are absolute assertions
  about our custody/gate behaviour measured against
  Chromium; they are not a full security differential.
  #154 stays open for the remaining security slice.
- Synthetic loopback fixtures only; no real accounts,
  no external network, no live shell wiring claim.
  G-REAL HOLD unchanged.
- Geometry threshold (2px), the empty allowlist, the
  fixture registry, and SKIPPED/required behavior are
  unchanged. No threshold loosening.
- Invariants (PolicyEngine, NonceFramer,
  TaintFilterConfig, DomEpoch) are untouched; this is
  test-harness code only. `diff_harness` gains `net`
  and `tokio` dependencies, both already in the
  workspace lockfile.
