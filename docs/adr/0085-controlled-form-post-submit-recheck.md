# ADR-0085: Controlled form POST + submit-handler recheck

Status: accepted (Gemini final #93-110 slice 2, closes #113)
Date: 2026-12-14

## Context

GET form submission was policy-gated end to end
(ADR-0082) and redirect hops re-gated (ADR-0084),
but `method=POST` forms did not submit at all, and
a submit handler that rewrote a field after policy
evaluation was only rechecked on the Enter path
(activation identity, Dot #105). Click-submit and
TypeText+Enter sent whatever the handlers left
behind — a handler could retarget the action
cross-origin or swap a field value under an
approval granted for different data.

## Decision

1. **One submission builder.** `Document::
   form_submission` (dom_css) is the single source
   policy evaluates, layout exposes in the
   sidecars, and `js_runtime` reports: GET keeps
   the final-URL shape; POST carries the bare
   `action` plus the exact encoded
   `application/x-www-form-urlencoded` body from
   the shared `form_data_entries` collector (same
   select/checkbox/radio/disabled semantics;
   password values never included). Only absent/
   empty/urlencoded enctype submits — multipart,
   text/plain, and unknown spellings are fail-safe
   unsupported, never sent in the wrong format.
   `method=dialog` never navigates. Submitter
   `formaction`/`formmethod`/`formenctype`/
   `formtarget` overrides are unsupported and
   refused through one shared dom_css check
   (sidecar extraction and Submit dispatch),
   never silently replaced by the form's own
   values (Dot #114 loop1 P2). Only the activated
   submitter is serialized (effective submitter:
   the target control, or the default button for
   implicit submission) — a named Save-draft/
   Publish pair sends exactly the chosen intent,
   for `<button>` and `<input type=submit>` alike,
   and sidecars/fingerprint/dispatch share that
   entry list. The shared resolver distinguishes
   no default button (implicit submission proceeds
   with no submitter entry) from a disabled
   default button (implicit Enter submits nothing
   — never intent-less, never via a later enabled
   button; sidecars expose nothing for the field,
   Dot #114 loop2 P2).
2. **Policy gate.** The `form_actions` sidecar now
   names POST destinations too, `form_post_bodies`
   carries the exact encoded body length, and
   `form_post_field_lens` the encoded length of
   the submitting node's own value, so a
   TypeText+Enter body is sized exactly (clear-
   first replaces, append extends) against the
   cap (values never cross to the shell).
   Every submission path (submit click,
   TypeText+Enter, Enter) confirms with
   `RiskReason::FormSubmission` and passes the
   full destination gate (scheme, blocked,
   restricted, userinfo hard-deny, cross-origin,
   query exfiltration). A cross-origin body over
   the unconfirmed limit adds
   `SuspectedFormDataExfiltration`; a body over
   the 64 KiB hard cap
   (`MAX_FORM_POST_BODY_BYTES`, shared by dom_css,
   policy, renderer, and net) hard-denies before
   IPC, and each later layer enforces the same
   cap again before sending.
3. **Submit-handler recheck.** The renderer
   captures the enclosing form identity policy
   evaluated (action/method/enctype, field
   fingerprint including password type/name, exact
   submitted entries) before any handler stage,
   and re-verifies it after click/input/change/
   submit handlers, before sending. The one
   intended mutation — the typed value of
   TypeText+Enter — must match exactly. Any other
   rewrite refuses the submission
   (`NodeNotInteractive`, mutation committed,
   nothing sent). Enter keeps its stricter
   whole-activation identity, now also covering
   POST and enctype.
4. **Redirect semantics.** The net client POSTs
   with the urlencoded content type and follows
   redirects manually under the ADR-0084 gate:
   303 converts to GET without the body, 301/302
   do the same (historical browser behaviour),
   307/308 preserve method and body only through
   the same gate — the body is never re-sent to a
   blocked, restricted-escape, or unapproved
   origin. History records the final URL; reload
   and traversal re-GET it (no body replay).
5. **Corpus.** The fixture server echoes POST
   bodies (escaped) and answers 303 for POST to
   `*.redirect`; the `form-post` fixture proves
   handler-tamper refusal, unsupported-enctype
   no-submit, and an exact-body POST landing.

## Consequences

- Legitimate submit handlers that mutate fields
  (token injection, value formatting, disabling
  the submit button) now refuse agent submission
  instead of sending unapproved data — deliberate
  fail-safe, same posture as Enter identity.
  Human takeover submission is unaffected (the
  human is the approving principal), but the
  enctype cap, userinfo refusal, restricted
  corpus guard, and redirect gate still apply.
- Clicking a text input/textarea inside a form
  confirms as a form submission (sidecar parity
  with implicit submission), as GET already did
  for text inputs.
- Residuals: multipart/text-plain bodies, file
  inputs, and submitter overrides remain
  unsupported; textarea newline CRLF
  normalization is not applied (consistent with
  the existing GET encoder); a link click handler
  rewriting `href` is still honoured as before
  (destination was policy-gated at observation;
  identity recheck covers form submission).
