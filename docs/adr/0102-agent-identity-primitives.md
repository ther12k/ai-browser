# ADR-0102: Agent identity primitives

**Status:** Accepted
**Closes:** #144

## Context

Fase 2 (Astra A1): typed IDs issued by the shell only; a page or
agent cannot choose another principal's ID; explicit lifecycle.
Partition (persistent) vs Session (ephemeral connection) distinct.
Reconnect creates a new session, not automatic authority.

## Decision

`crates/ai_bridge/src/identity.rs` — shell-side `IdentityRegistry`:

- `AgentId` / `SessionId` / `PartitionId` are opaque newtypes with
  private fields and no `Deserialize`: only the registry mints
  them, monotonic, checked (exhaustion fails closed, never wraps),
  and bound to the issuing registry instance, so IDs from
  another registry never compare equal or authorize here.
- `register_agent` issues an `AgentId` with its own persistent
  `PartitionId` (the #146 storage boundary; survives reconnects
  and retirement for cleanup addressing).
- `connect` mints a fresh `SessionId` per (re)connect for a live
  agent; `disconnect` ends it. `session_belongs_to` requires the
  session to be live, belong to the named agent, and the agent to
  be live — checked against the registry every time, so an old
  session never regains authority and a session cannot authorize
  another agent.
- `issue_tab` binds a `TabId` (ipc_proto) to exactly one live
  agent; `close_tab` unbinds; IDs are never reused. Tab groups
  and the ownership registry surface are #145.
- `retire_agent` revokes all sessions and tab bindings; the
  partition record remains addressable but nothing can act as
  the agent again.

Lifecycle tests cover distinctness/no-reuse, reconnect semantics,
cross-agent session rejection, tab binding, and retirement.

## Consequences / not claimed

- Primitives only: no caller is wired to the registry yet (#145
  tab ownership, #146 partition storage, #148 capability engine
  consume it). No persistence across shell restarts (#147 scope),
  no credential material, no real accounts — G-REAL still blocked
  on #136/#146/#147/#153.
- Rollback R1: revert (new module + tests + docs).
