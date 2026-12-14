# ADR-0086: Link href handler-rewrite recheck

Status: accepted (closes #116)
Date: 2026-12-14

## Context

Policy evaluated a link destination before the
action (whole-href `link_destinations` sidecar,
ADR-0082), but `js_runtime` resolved the anchor's
*current* href after click dispatch, so a click
handler could rewrite `href` after approval and
the renderer navigated to a destination policy
never evaluated — same-origin, cross-origin,
blocked-origin, or a non-http scheme — under an
approval granted for a different destination.
ADR-0085 closed the analogous form submit-handler
hole and recorded this as its residual.
Enter-on-link was partially covered by the
activation-identity recheck (Dot #105), but a
click was not, and neither path covered a
clickable descendant (button/checkbox) inside an
`<a href>`: the sidecar named a destination only
for the anchor node itself, and the identity
recheck does not include the ancestor anchor.

## Decision

1. **Activation destination.** A node's link
   destination is the whole raw `href` of its
   nearest ancestor-or-self `<a href>` — the anchor
   click dispatch would activate. The
   `link_destinations` sidecar now names it for
   every node, so policy gates the destination a
   descendant click/Enter would navigate to, and
   PressKey Enter gates it for button/checkbox/
   radio as well as link. Click policy already
   gated it for every role once the sidecar names
   it.
2. **Renderer recheck.** For agent Click and
   PressKey Enter, the renderer captures the exact
   activation destination before any handler stage
   (blur/focus/keydown/click/input/change/submit)
   and, after handlers and before any fetch,
   requires the final link destination to be
   *exactly* that string. Any rewrite refuses —
   same-origin included, `javascript:`/`data:`/
   blocked/cross-origin included, and a handler
   *adding* an href where none was evaluated
   (focus/blur/keydown handler creating the
   activation). Refusal is `NodeNotInteractive`:
   no network request to the new href, document
   URL and history untouched, and the handler
   mutation commits so the epoch advances and the
   stale approval cannot be reused for the
   rewritten destination (same posture as the
   ADR-0085 form recheck; an unchanged epoch would
   let the next action inherit the old approval
   against the mutated DOM).
3. **Provenance.** A GET navigation reported by
   the submit dispatch is a form submission and
   stays under the ADR-0085 form-identity recheck;
   a POST likewise. Only a navigation that did not
   come from the submit dispatch is the click's
   link destination under this recheck — so a
   submit control inside a link whose submission
   takes over is judged as a form, while a
   prevented/unsupported submit that leaves the
   link destination standing is judged as a link.
   `preventDefault` and href removal report no
   navigation and are not refusals.
4. **Human takeover.** The human is the approving
   principal: a handler-rewritten href navigates
   for a human click as in a browser, with no
   recheck — the same distinction as ADR-0085
   form submission. The scheme allowlist,
   blocked/restricted navigation gate, and
   redirect gate still apply to the fetch.
5. **Corpus.** The `link-href-recheck` fixture
   (14 fixtures) proves click-handler tamper
   refusal with the page unchanged and a clean
   link landing.

## Consequences

- Legitimate click handlers that rewrite `href`
  (tracking parameters, locale routing, A/B
  targets) now refuse agent navigation instead of
  following the rewrite — deliberate fail-safe,
  same posture as form identity. The agent can
  re-observe the mutated page and act on the new
  destination under a fresh policy evaluation.
- Exact-string comparison is stricter than
  resolved-URL equality: a rewrite to a different
  spelling of the same URL (`/safe` → `./safe`)
  refuses. Policy evaluated one exact destination;
  anything else needs a new approval.
- Residuals: `target`/`download` attribute
  rewrites do not change the fetched destination
  and are not rechecked on the click path (Enter
  identity still covers them for the focused
  node); a handler rewriting href and restoring
  the exact original before dispatch ends is
  indistinguishable from no rewrite, and fetches
  exactly the approved destination.
