# ADR-0104: Session/storage partition per agent

**Status:** Accepted
**Closes:** #146

## Context

Fase 2 P0 (Astra A3): cookie jar, cache, and all supported
origin storage isolated per SessionId/PartitionId; partition
is a mandatory parameter; no global-store fallback. Two
sessions same origin hold different logins simultaneously;
zero cross-session leakage in negative tests.

## Decision

- Cookies (owner-side, ADR-0100 custody):
  `owner_net::PartitionedCookieJars`, one jar per opaque
  `PartitionHandle` minted only by the jars registry
  (shell-trusted registration binds handle to the
  registry-issued partition; private fields, no numeric
  constructor). Every API takes the handle; no
  default/global jar. Foreign handles read nothing.
- Origin storage + cache: `ai_bridge::partition::
  PartitionedStorage`, keyed `(PartitionId, origin)` /
  `(PartitionId, url)`, reachable only via a live session;
  the partition is derived from the registry, never supplied
  by the caller. Dead session reads/writes are denied.
  Reconnect (new session, same partition) sees the
  partition's data; another agent never does. Entries are
  bounded per entry (64KiB), per origin (1024), and in
  aggregate per partition (1MiB retained incl.
  origin/key/URL bytes, 4096 entries) with explicit usage
  accounting. Origins/URLs are canonicalized via the URL
  parser (http(s) only); raw strings establish nothing.
- Negative tests (synthetic map isolation, not live
  logins): same origin, two partitions, different
  `session` cookie values simultaneously, foreign handle
  empty, teardown isolation; storage/cache leakage,
  budget/canonical-origin, dead-session denial.

## Consequences / not claimed

- In-memory only; persistence/encryption is #147 (Stage A
  approval first). No page-facing storage Web API yet, no
  dispatch wiring (fetch path does not yet select a
  partitioned jar — #148/#151 integration must), no real
  accounts. G-REAL still blocked on #136/#147/#153.
- Rollback R1: revert.
