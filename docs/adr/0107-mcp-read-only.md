# ADR-0107: MCP read-only (stdio, owned tabs only)

**Status:** Accepted
**Closes:** #149

## Context

Fase 2 (Astra A6): agents get a local MCP surface
only after identity (#144), tab ownership (#145),
partition (#146), encrypted jars (#147), isolation
corpus (#153), and the capability engine (#148).
Read comes before actions (#150); no real accounts
(G-REAL HOLD on #136 endpoint S1 + headed proof).

## Decision

- `ai_bridge::mcp::McpReadOnlyServer` is local stdio
  only: newline-delimited JSON-RPC 2.0, one hard
  64 KiB physical line bound enforced at the byte
  framing layer before dispatch (oversized lines
  drained in bounded chunks, answered once; invalid
  UTF-8 answers one parse error; neither aborts
  serving), no batch, no network listener.
- Identity comes from the authenticated connection,
  never a tool parameter: the shell binds one live
  session + one capability at construction, and
  identity-shaped or otherwise unexpected arguments
  are rejected (`additionalProperties: false` on
  both tools, enforced server-side).
- Exactly two read-only tools:
  - `tabs.list` — tab IDs owned by the connection's
    agent, restricted to the grant's tab scope (an
    explicit tab grant enumerates only its scoped
    tabs), gated on a capability read preflight
    (grant live, current generation, unexpired,
    session-bound, `Read` granted). No cross-agent
    enumeration.
  - `page.observe` — ownership and the capability
    preflight (live grant, action, tab scope,
    confirmation mode) are proven before the shell
    snapshot source is even asked; the snapshot is
    then withheld unless the capability authorizes
    `Read` against the snapshot's own canonical
    origin; stale (`content_valid: false`) snapshots
    deny. Output is only
    `NonceFramer`-framed untrusted data (password
    values redacted, URL userinfo stripped, 32 KiB
    budget).
- `cookies.export`, `credentials.read`,
  `javascript.eval`, and every unknown tool deny
  with one generic message; foreign tab, nonexistent
  tab, revoked/expired/out-of-origin capability,
  and stale content are indistinguishable.
- Time is shell-supplied per request; the client
  never supplies the clock its expiry is judged
  against. Human-confirmation capabilities never
  allow here — read-only MCP has no confirmation
  channel, so `RequireConfirmation` denies (#150
  must bind confirmation to the exact operation).
- Teardown (#181 P3): `disconnect()` explicitly
  revokes every grant bound to the session before
  disconnecting it, so disconnected grants release
  engine capacity instead of lingering until TTL.

## Consequences / not claimed

- Server core + synthetic source only: no shell
  binary wiring to live tabs, no actions (#150),
  no milestone E2E (#151), no real accounts.
  G-REAL remains HOLD.
- `PolicyEngine`, `NonceFramer`, `TaintFilterConfig`,
  and `DomEpoch` are untouched; MCP reads sit on
  top of identity + capability checks, never
  instead of policy gating.
- Rollback R1: revert (no persisted state).
