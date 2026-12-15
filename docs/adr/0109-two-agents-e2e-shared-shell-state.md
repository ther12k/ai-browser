# ADR-0109: Two-agents E2E + shared MCP shell state

**Status:** Accepted
**Refs:** #151 (not closed — headed/process
remainder owed, see `docs/two-agents-e2e.md`)

## Context

Fase 2 milestone (#151): two MCP agents, same HTTPS
fixture, different synthetic accounts, own tab
group + session, interleaved actions, cross-access
denied, injection gains no privilege, restart
preserves logins, revoke one only. All primitives
are merged (#139 fixture, #144 identity, #145 tab
groups, #146 partitions, #147 encrypted jars, #148
capability, #149/#150 MCP). One composition gap
remained: `McpServer` owned its `IdentityRegistry`
and `CapabilityEngine` by value, so two connections
of one browser could only authorize against
per-connection copies — cross-agent denial and
revoke-one would have been proven against mirrored
state, not one shell. Headed proof still needs a
real display (#135/#143); G-REAL remains HOLD
(#136).

## Decision

- Shared shell state seam (the only production
  change): `McpServer::new_shared(Arc<Mutex<
  IdentityRegistry>>, Arc<Mutex<CapabilityEngine>>,
  ...)` binds one connection to the shell's shared
  registry/engine; `McpServer::new` keeps its
  signature and wraps owned values. Every
  connection of one browser authorizes against the
  same tabs, sessions, and grants; revoking or
  disconnecting one agent is visible to every
  subsequent authorization check on the other.
  Locks are held only for the authorization
  decision (engine before registry, one lock
  order), never across a shell source or confirmer
  call, and a poisoned lock fails closed with the
  generic denial instead of authorizing against
  possibly torn state (covered by unit test).
  `registry_mut` / `engine_mut` return
  `Option<MutexGuard<..>>` (`None` = poisoned); the
  shell must not hold a guard across `handle_line`
  or across connection teardown (`disconnect` /
  drop), which acquires the same mutexes.
  Revocation ordering: final authorization and
  source dispatch are separate steps, so this slice
  requires the shell to serialize lifecycle
  operations (revoke/disconnect/retire) with
  dispatch admission — only the serialized case is
  proven. Concurrent/live wiring must define a
  single trusted dispatch admission point ordered
  with revocation (without holding locks through
  callbacks) before claiming immediate revocation.
- Milestone E2E as a test-only composition
  (`crates/ai_bridge/tests/two_agents_e2e.rs`, dev
  deps `owner_net` + `test_fixture` + `zeroize`, all
  already in the lockfile): the harness plays the
  shell (registration, groups, capability issue,
  confirmer, clock), an owner-worker thread holds
  cookie custody + the encrypted store (fake
  keyring), tab snapshots derive from real fetch
  results, and every phase asserts exact fixture
  ledger deltas. Login is MCP type (username) +
  owner-side password fill + confirmed MCP submit;
  the agent never sees or types a password. The
  scenario repeats 20 consecutive times in-process.
- `docs/two-agents-e2e.md` maps the 12 Astra
  criteria to evidence with honest per-criterion
  status (proven / partial / owed).

## Consequences / not claimed

- Synthetic headless core only: no headed display
  or screenshots (criterion 11 owed, #135/#143), no
  live `browser_shell`/`tab_renderer` pair, no
  renderer-crash recovery (criterion 10 owed), no
  renderer DOM form fill, fake keyring instead of
  OS Secret Service, synthetic accounts only.
  #151 stays open; G-REAL remains HOLD.
- Live shell wiring must preserve the shared-state
  binding proven here (one registry/engine for all
  connections, lock scope/order, poison fail-closed,
  serialized lifecycle/dispatch or an ordered
  dispatch admission point, confirmer as the real
  modal channel, owner-side credential custody).
- `PolicyEngine`, `NonceFramer`, `TaintFilterConfig`,
  and `DomEpoch` semantics are untouched;
  `redteam_security` is untouched. No new packages.
- Rollback R1: revert (no persisted state; the
  encrypted-jar format is unchanged).
