# ADR-0103: Tab ownership registry + tab groups

**Status:** Accepted
**Closes:** #145

## Context

Fase 2 (Astra A2): shell authoritative ownership; every tab
operation validates owner + session. Tab group is UI
organization, not a security boundary. Cross-agent
read/control/close/takeover always denied in tests; groups per
agent shown in minimal UI.

## Decision

Extends the ADR-0102 `IdentityRegistry` (the one authoritative
tab allocator):

- `authorize_tab_op(session, tab, op)` for
  Read/Control/Close/Takeover: allowed only when the session is
  live and its agent owns the tab. There is no ownership
  transfer path, so takeover by a non-owner is always denied.
  Capability checks for the action itself stay #148, on top.
- `close_tab_authorized` closes only for the owner's live
  session; a disconnected session loses tab access immediately.
- `TabGroupId` is issuer-bound opaque like the other IDs.
  `create_tab_group` / `assign_tab_to_group` require the
  session's agent to own both tab and group. Grouping grants no
  access: a foreign agent still fails `authorize_tab_op`.
- Minimal-UI data: `tab_groups_of(agent)` (label + sorted tabs)
  and `ungrouped_tabs(agent)`, deterministic ordering.
  Rendering this in the headed shell is #135/#143 scope (real
  display); this slice proves the data + denial semantics.
- Retire/close clean up group bindings.

## Consequences / not claimed

- Registry-level proof only: dispatch paths are not yet wired
  through `authorize_tab_op` (MCP/capability wiring #148–#150
  must call it at their boundary). No persistence (#146/#147),
  no real accounts, G-REAL still blocked.
- Rollback R1: revert.
