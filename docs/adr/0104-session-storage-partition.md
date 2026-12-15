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
  `owner_net::PartitionedCookieJars`, one jar per
  `PartitionKey(issuer, value)` — the shell maps its
  issuer-bound `PartitionId` (ADR-0102) to the key. Every API
  takes the key; there is no default/global jar. Unknown
  partition reads return nothing. `clear_partition` is
  teardown for exactly one partition.
- Origin storage + cache: `ai_bridge::partition::
  PartitionedStorage`, keyed `(PartitionId, origin)` /
  `(PartitionId, url)`, reachable only via a live session;
  the partition is derived from the registry, never supplied
  by the caller. Dead session reads/writes are denied.
  Reconnect (new session, same partition) sees the
  partition's data; another agent never does. Entries are
  bounded (1024/origin, 64KiB/entry).
- Negative E2E-style tests: same origin, two partitions,
  different `session` cookie logins simultaneously, unknown
  partition empty, teardown isolation; storage/cache
  cross-session leakage, remove isolation, dead-session
  denial, reconnect continuity.

## Consequences / not claimed

- In-memory only; persistence/encryption is #147 (Stage A
  approval first). No page-facing storage Web API yet, no
  dispatch wiring (fetch path does not yet select a
  partitioned jar — #148/#151 integration must), no real
  accounts. G-REAL still blocked on #136/#147/#153.
- Rollback R1: revert.
