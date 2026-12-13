# ADR-0084: Redirect-hop PolicyEngine re-gating

Status: accepted (Gemini final #93-110 P1 slice 1, closes #111)
Date: 2026-12-14

## Context

ADR-0082 gated every navigation destination, but
only the *initial* destination. In unrestricted
sessions the renderer net client used reqwest's
default redirect following (up to 10 hops, no
validation): a destination that passed
`PolicyEngine` could 3xx-redirect to a blocked or
internal origin and the tab landed there silently.
Restricted (corpus) sessions already refused hops
off the fixture origin in the net client.

## Decision

1. **Shell-issued gate.** `NavigationGate`
   (ipc_proto) carries the session's blocked
   origins, approved origins (from/task/allowed),
   restricted origin, from-origin, and max
   unconfirmed query length. `PolicyEngine::
   navigation_gate` issues it and dispatch attaches
   it to every navigation-capable IPC message
   (`Navigate`, `PerformAction`, `GoBack`,
   `GoForward`, `Reload`), so the gate is bound to
   the same approval as the destination. The
   renderer stores the latest gate and applies it
   to every fetch, including JS/human-triggered
   navigation (before any shell message, a
   same-origin-only default).
2. **Manual hops, validated before connecting.**
   The net client disables reqwest redirect
   following in all sessions and follows 3xx
   manually, at most 5 hops. Every hop is
   re-validated before its request is sent:
   http/https only, no userinfo, restricted
   exact-origin, blocked-origin hard deny (even
   when approved), hop origin must be the initial
   policy-approved destination origin or an
   approved origin, and a hop leaving the
   from-origin may not carry a query longer than
   the unconfirmed limit (exfiltration).
3. **Refusal is NavigationFailed.** A refused hop
   is a fetch error (`NetError::RedirectRefused`,
   no URL carried): Navigate/history answer
   `NavigationFailed` under the same request id,
   document, history cursor, DomEpoch, and
   navigation generation are untouched, and a
   retry traverses the same target. The refused
   hop target is never connected to.
4. **Corpus.** Fixture server answers 302 for
   `*.redirect` files (first line = Location);
   `redirect-gate` fixture proves an escape hop is
   refused (page unchanged) and a same-origin hop
   lands. Redteam append-only: gate issuance never
   pre-approves a page-chosen origin.

## Consequences

- Legitimate cross-origin redirect chains to a
  third origin now refuse unless that origin is
  allow-listed — deliberate: the user confirmed
  the initial destination, not wherever it sends
  the tab. Same-origin and approved-origin chains
  (the common www/apex and SSO-return shapes when
  allow-listed) keep working.
- Hop bound is 5 everywhere (was reqwest default
  10 unrestricted, 5 restricted).
- Residuals: redirect *response* headers/body of
  a refused hop are discarded unread; POST still
  unsupported (next slice); cookies are per-host
  and only sent to the hop's own host.
