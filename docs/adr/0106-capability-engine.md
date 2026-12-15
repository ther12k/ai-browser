# ADR-0106: Capability engine (default-deny, scoped, revocable)

**Status:** Accepted
**Closes:** #148

## Context

Fase 2 (Astra A5): agent authority must be an explicit,
scoped grant validated in the shell — not implied by a
live session (#144), tab ownership (#145), or partition
(#146). MCP read (#149) and actions (#150) will present
capabilities; page content must never expand authority
(#138), and redirects must re-evaluate scope.

## Decision

- `ai_bridge::capability::CapabilityEngine` is the
  shell-side issuer + validator. A grant binds
  {agent, session, tab scope (`OwnedTabs` or an explicit
  bounded tab list), canonical http(s) origins, actions
  (read/navigate/click/type/submit), expiry, approval
  mode, revocation generation}. `CapabilityId` is
  opaque (private fields, no `Deserialize`); presenting
  a number is never authentication.
- Default-deny: unknown, revoked, stale-generation,
  expired (expiry is exclusive), session-mismatched,
  out-of-tab-scope, ungranted-action, and
  ungranted-origin requests all deny with a redacted
  reason category. Tab ownership and session liveness
  are rechecked live against `IdentityRegistry` on
  every authorization, so disconnect, reconnect (new
  session), retire, and tab close all kill authority
  even for an unexpired grant.
- Grants are immutable: no API widens scope, extends
  expiry, or changes approval. TTL is bounded to 24h
  at issue; origin/tab/action scopes are bounded, and
  retained usable grants are capped (revoked/expired/
  stale records are reclaimed at issue, IDs never
  reused, reclaimed handles deny as unknown); invalid
  specs issue nothing.
- Revocation is three-level: single capability,
  per-session, and per-agent generation bump (every
  prior grant becomes stale, replay included; grants
  issued after the bump carry the new generation).
  Revocation is one-way.
- Approval mode `HumanConfirmationRequired` yields
  `RequireConfirmation`, never `Allow`, until the
  shell re-authorizes with its own human-confirmed
  flag; confirmation never widens scope.
- Redirect hops are re-authorized against the target
  origin (`authorize_redirect`); an allowed initial
  origin authorizes nothing downstream.
- Audit is redacted and bounded (256): sequence,
  action kind, decision/reason only — no origins,
  URLs, or capability/session values.
- Time is caller-supplied (`now_unix`) for
  determinism; the shell supplies its clock at
  dispatch.

## Consequences / not claimed

- Engine only: no dispatch/MCP wiring yet — #149/#150
  must present capabilities on every call, bind each
  fresh human confirmation to the exact pending
  operation (the engine receives a shell boolean and
  does not prove approval freshness itself), never log
  the engine's full `Debug` output (only the redacted
  audit records), and #151 proves the composed
  milestone. No persistence of
  grants across restart (a restart revokes everything
  by construction). No real accounts; G-REAL remains
  HOLD on #136 endpoint S1 + wiring + headed proof.
- `PolicyEngine`, `NonceFramer`, `TaintFilterConfig`,
  and `DomEpoch` are untouched; capability checks sit
  on top of, never instead of, policy gating.
- Rollback R1: revert (no persisted state).
