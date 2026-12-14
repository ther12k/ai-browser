# ADR-0089: Explicit navigation-failure outcome for actions

Status: accepted (closes #122)
Date: 2026-12-14

## Context

Gemini Neon final review #112-120 (96/100 PASS) P2-1:
a click whose navigation fetch fails returned
`ActionResult` Ok with `triggered_navigation: false` —
indistinguishable from a plain non-navigating click.
The agent saw a success snapshot of the old document
and could not tell "nothing was supposed to happen"
from "the destination died" (silent no-op). The same
pattern covered Enter activation and form submission
(GET and POST) in the renderer. Direct `Navigate`,
traversal, and reload already answered
`RendererToShell::NavigationFailed` explicitly
(ADR-0082); only page-requested navigation from an
action was silent. The corpus `redirect-gate` fixture
even encoded the silence: its escape-redirect click
expected `ok` while staying on the start page.

## Decision

1. **Tri-state outcome.** `ActionOutcome` replaces
   `triggered_navigation: bool` with
   `navigation: NavigationOutcome`
   (`NotTriggered` / `Committed` / `Failed`), so the
   invalid bool pair (triggered and failed) is
   unrepresentable.
2. **Failed means requested-but-not-committed.** In
   both agent action paths (`execute_action`,
   `execute_press_key`), a dispatch report requesting
   navigation (link GET, form GET/POST) whose
   `navigate_request` does not commit — destination
   fetch failure, redirect-hop or navigation-gate
   refusal, non-http resolution, POST userinfo
   refusal, or the over-cap POST backstop (reported
   submission with no body to send) — reports
   `Failed`. The action itself ran: handler side
   effects commit at the outcome epochs. Document,
   URL, and history are unchanged (navigation commits
   only after a successful fetch, as before), so a
   retry traverses/clicks the same target.
3. **No page-derived text.** `Failed` carries no URL
   or error string, matching `NavigationFailed`.
4. **Shell surfaces an explicit error.**
   `execute_gated_action` maps `Failed` to
   `navigation failed: ...` instead of returning a
   success snapshot. The error states completion is
   unknown — a submission may already have succeeded
   server-side despite the unchanged document — and
   forbids automatic retry; the agent must verify the
   outcome and re-observe before any retry (the epoch
   advanced under it). Corpus
   gains the matching `navigation_failed` expected
   outcome (including the confirm-approve pairing for
   an approved cross-origin navigation that then
   dies), and `redirect-gate` now expects it.
5. **Human takeover unchanged.** A human click/key
   whose navigation fails already commits + pushes
   epoch/frame visibly; there is no RPC waiter to
   answer. `preventDefault` still reports
   `NotTriggered` — no navigation was requested.

## Consequences

- Agents can distinguish dead destinations from
  inert controls and stop retrying blindly or
  assuming success.
- IPC shape changes (`ActionOutcome` field); shell
  and renderer ship together, no wire compat needed.
- A POST whose request reached the server but whose
  response fetch failed reports `Failed` with the
  document unchanged; the submission may have been
  processed server-side, so blind retry can double-
  submit — the error text says exactly that and
  forbids automatic retry.
