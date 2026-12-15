# ADR-0108: MCP actions capability-scoped

**Status:** Accepted
**Closes:** #150

## Context

Fase 2 (Astra A7): after identity (#144), tab
ownership (#145), partition (#146), encrypted jars
(#147), isolation corpus (#153), the capability
engine (#148), and read-only MCP (#149, ADR-0107),
agents get actions — navigate/click/type/submit —
only through capability + `PolicyEngine` +
`DomEpoch`, with submit approval by risk and session
create/destroy by explicit grant only. No real
accounts (G-REAL HOLD on #136 endpoint S1 + headed
proof); this slice is server core + synthetic source
only, like #149. #182 P3 carry-overs (snapshot
binding/freshness + expiry revalidation, stalled
stdio/disconnect guarantees, deriving owned tabs
inside authorize, source-not-called asserts for
expired/stale-generation/missing-Read) are folded in.

## Decision

- `ai_bridge::mcp::McpServer` (renamed from
  `McpReadOnlyServer`; no external callers existed)
  keeps the ADR-0107 transport and identity rules:
  local stdio JSON-RPC, shell-bound session +
  capability, identity/confirmation parameters
  rejected, strict bounded arguments, generic
  indistinguishable denial, shell-supplied time. The
  shell additionally binds one `PolicyEngine`.
- Six tools: `tabs.list`, `page.observe` (unchanged
  semantics), and `page.navigate`, `page.click`,
  `page.type`, `page.submit`. Every action names
  `tab_id` + the exact `dom_epoch`/`layout_epoch`
  pair observed; URL ≤ 2048 bytes, type text ≤ 4096
  bytes, node IDs typed and nonzero.
- Gate order per action, zero side-effect on any
  denial (the action source is never invoked):
  1. tab ownership (`TabOp::Control`) + capability
     preflight (live grant, generation, expiry,
     session, action granted, tab scope) — before
     any shell source is invoked;
  2. live snapshot epoch-pair + `content_valid`
     freshness;
  3. capability authorization against the canonical
     origin(s) affected, effect-based: navigate
     against its target, click/type/submit against
     the page origin, a form-control click also
     `Submit` against the form destination, a link
     click also `Navigate` against the link
     destination — a `Click`-only grant cannot submit
     a form or navigate by clicking;
  4. `PolicyEngine` evaluation (`evaluate_navigate` /
     `evaluate_action_epochs` with the real snapshot
     sidecars). Hard-deny (password field, blocked
     origin, userinfo, budget, non-actionable) can
     never be confirmed away.
- Confirmation by risk: anything capability- or
  policy-marked confirmation-required — human-
  confirmation grants, form submission (always, so
  `page.submit` is highest-risk), high-impact
  labels, cross-origin destinations, sensitive typed
  payloads — runs only after the shell-supplied
  confirmer approves that exact operation (action +
  tab + epoch pair + node, policy summary/reasons).
  The default confirmer denies all; the client has
  no confirmation parameter. Approval is single-use:
  the policy approval key is consumed by
  re-evaluation, and capability re-authorization
  carries `human_confirmed` only for that operation.
- Freshness revalidation immediately before dispatch
  (#182 P3): the snapshot is re-observed and must be
  identical to the decided snapshot (page URL, nodes,
  sidecars, epoch pair, content validity), the
  resolved effects must equal the authorized/shown
  effects, and every affected origin is re-authorized
  against fresh shell time (optional shell clock; the
  stdio clock drives it), so mutation/revocation/
  expiry during a slow snapshot or confirmation
  denies. `page.observe` likewise revalidates expiry
  against fresh time before output.
- `page.type` replaces field text (`clear_first`,
  never `press_enter` — submission is `page.submit`
  only, and only on a node with a form action).
- Session create/destroy: explicit shell grant only.
  There is deliberately no MCP tool for session
  lifecycle and no capability action invented for it;
  `session.create`/`session.destroy` deny generically
  like `cookies.export`. The shell creates the
  session + capability before binding; teardown is
  `disconnect()` (revokes session grants, then
  disconnects), guaranteed on stdio EOF, on transport
  error, and on drop (#182 P3). A stalled peer is
  bounded by the line cap plus the shell's read
  timeout on the underlying pipe/socket.
- `authorize_session_read_tabs` now derives owned
  tabs from the registry internally (#182 P3), never
  caller-supplied; capability preflight is generalized
  to any action (`authorize_action_preflight`).
- Audit complete and redacted: every capability
  preflight/authorization in the capability audit,
  every policy auto-allow/hard-deny/confirmation
  outcome in the policy audit, and a terminal denial
  record for every action failure path (ownership,
  snapshot unavailable before or after approval,
  freshness/effects mismatch). No URLs, origins, or
  typed text in either.

## Consequences / not claimed

- Server core + synthetic source only: no shell
  binary wiring to live tabs, no milestone E2E
  (#151), no real accounts. G-REAL remains HOLD.
  Live wiring must preserve the binding proven here
  (observed tab/origin/epoch, confirmer as the real
  modal channel, policy turn-budget resets per turn,
  renderer epoch recheck at dispatch).
- `PolicyEngine`, `NonceFramer`, `TaintFilterConfig`,
  and `DomEpoch` semantics are untouched and not
  weakened; MCP actions sit on top of capability +
  policy, never instead of either. No new deps.
- Rollback R1: revert (no persisted state).
