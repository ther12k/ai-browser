# ADR-0082: Policy-gated multi-document navigation & history

Status: accepted (Gemini plan slice, closes #106)
Date: 2026-12-13

## Context

Link clicks, form submits, and session history all
moved the tab between documents, but only explicit
Navigate passed the full destination gate.
`go_back/go_forward/reload` took no PolicyEngine at
all (no budget, no blocked/restricted/cross-origin
check, no confirmation), link/Enter policy skipped
`blocked_origins`, the form-submit destination was
invisible to policy (snapshot carried `href` but no
form action, and a neutrally labelled submit click
auto-allowed), the agent had no history tool, and a
failed Navigate fetch never answered its RPC.

## Decision

1. **One destination gate.** `PolicyEngine::
   destination_gate` (scheme, blocked-origin hard
   deny, restricted-origin + userinfo hard deny,
   cross-origin confirmation, long-query
   exfiltration confirmation) is shared by Navigate,
   link click, Enter-on-link, form submission, and
   history traversal. No path can skip a deny the
   others enforce.
2. **Form-action sidecar.** `ObservedSnapshot`
   gains `form_actions`, a policy-only sidecar like
   `readonly_nodes` (tainted, carried whole, never
   framed for the model; Dot #107 loop1: the value
   is the final submission URL from the shared
   `Document::form_submission_url` builder — encoded
   fields included — and a sibling
   `link_destinations` sidecar carries whole hrefs,
   since the snapshot `href` is 512-char-truncated
   for the model while the renderer navigates to
   the full attribute), set only for submit
   controls and implicit-submission text inputs
   inside a GET form with an `action` — mirroring
   exactly the destination `js_runtime` navigates
   to. POST forms never submit and expose nothing;
   plain buttons, password fields, and textareas
   expose nothing. Clicking a submit
   control now confirms as `FormSubmission` plus
   the destination gate, like Enter/TypeText+Enter.
3. **Gated history.** `PeekHistory` IPC reveals the
   exact traversal target bound to the current
   navigation/epoch pair; policy evaluates that
   target against the live ObservationEnvelope
   (budget, content validity, destination gate,
   epoch-pair-bound approval, same modal flow as
   Navigate); `GoBack/GoForward` carry
   `expected_target` and the renderer refuses to
   move if history changed since the peek. Reload
   is gated on the displayed document URL and the
   IPC binds that URL + navigation id (Dot #107
   loop1 P1): after a Back whose entry redirected
   A -> B, the renderer fetches the evaluated B,
   never the entry's A, and refuses on a navigation
   mismatch. `about:blank` and
   the history bound are in-budget no-ops. All
   three return the fresh ObservationEnvelope.
4. **Agent tool.** `navigate_history`
   (`back|forward|reload`) on the subagent tool
   surface, wired through `SubagentTabHandle`.
5. **NavigationFailed.** A failed Navigate fetch
   answers its RPC explicitly — no hang until
   timeout, no silent stay on the old document.
   Dot loop2 P1: Back/Forward/Reload fetch failure
   answers `NavigationFailed` under the same request
   id too (the shell surfaces `Err`), with document
   and history cursor preserved for a retry; only
   bounds, `about:blank`, and target-mismatch no-ops
   answer committed with the current document.
   TypeText+Enter policy bounds the final GET query
   by the snapshot query plus the encoded typed text,
   so a value crossing the exfiltration threshold
   only after typing still warns.
6. **Corpus.** `history` step kind
   (back/forward/reload) and a `navigation-history`
   fixture: cross-origin link denial, link
   navigation, form-submit navigation, back/forward
   across documents, reload, bound no-op.
   `search-results` submit click now declares its
   confirmation explicitly.

## Consequences

- Corpus: 10/10 fixtures, 93/93 steps, score 100,
  layout-box accuracy 100% (baseline promoted
  explicitly for `navigation-history`, 18 steps).
- Redteam append-only: blocked-origin link, form,
  and history targets hard-deny. The one mechanical
  edit inside the existing redteam file is the new
  `form_actions: Vec::new()` field in its existing
  `ObservedSnapshot` constructor; no assertion or
  helper behavior changed.
- Residuals: POST submission still unsupported
  (fail-safe no navigation); no pushState/history
  JS API; redirect hops in unrestricted sessions
  are not re-gated per hop (restricted sessions
  keep the renderer network guard); form `action`
  absent still does not navigate (no same-URL
  default submission); `formaction` overrides are
  identity-bound in the renderer but not honored
  as the submission destination.
