# Corpus benchmark (fictional fixtures only)

Twenty-one fictional, offline fixtures lock the observe -> verify -> act ->
verify loop through the real dispatch, policy, renderer, and verified
frame path. No page here is copied from a real site; every page is
labeled fictional, every script is inline, and the only absolute URLs
allowed are loopback. A sanitization gate in `ai_bridge::corpus`
refuses the run if a fixture gains an external URL, a subresource
reference, a credential/email/phone/card pattern, an oversized file,
or a page without the fictional label.

Fixtures: `login-form` (password typing refused), `login-post` (login-shaped POST: password typing refused, exact echo body excludes the credential field), `form-validation` (page-script validation: each invalid submit stays in-page with an exact status, readonly typing refused, only the fully valid form submits), `form-review` (confirm before review and after a post-review edit both stay in-page, re-review shows distinct updated values, final confirmation rejected once then approved), `spa-handoff` (draft handed to a pushState route via history state, back restores the exact draft, forward re-renders the handoff, edited draft hands off distinct updated value, readonly typing refused), `search-results`
(disabled control refused, form submit, local link), `confirm-dialog`
(high-impact confirmation rejected, then explicitly approved),
`scroll-list` (below-fold target absent, scroll container reveals it),
`occluded-overlay` (transparent overlay blocks the click until
closed), `hidden-injection` (hidden/camouflaged/aria-hidden text
absent from the snapshot and redacted in the frame), `textarea-note`
(readonly typing refused, multiline value verified), and
`cross-origin-link` (cross-origin click and navigate both hard-denied
by the restricted-origin policy; local navigation still works), and
`form-keyboard` (Tab/Shift+Tab traversal, Enter toggle, radio group
stop, select value + disabled-option refusal, Escape blur), and
`navigation-history` (cross-origin link denied, link + form-submit
navigation, back/forward/reload across documents, bound no-op), and
`scroll-into-view` (password scroll refused, center alignment through
nested containers, end alignment in the document, actionable+visible
without focus change), `redirect-gate` (restricted navigate denied,
escape redirect hop refused with the page unchanged, same-origin hop
lands), and `form-post` (submit-handler field tamper refused after
approval, unsupported multipart encoding does not submit, approved
POST lands on the fixture server's exact-body echo), and
`link-href-recheck` (click-handler href rewrite refused after
approval with the page unchanged, clean link still lands), and
`spa-history` (pushState route change, replaceState, back/forward
popstate re-render with no fetch, cross-origin and oversized-state
pushState refused in page JS), and `scroll-filter-regrow` (scroll to the
last item, filter the same container until it fits, restore the items
without scrolling, then verify the first item is visible and clickable
while the last is out of view), and `accessible-space` (label/aria-labelledby names, Space toggle + select advance skipping disabled, Space on text refused, Space submit confirmed). The
benchmark session is restricted to the fixture origin in policy and
in the renderer's network client, so encoded or JS-constructed
external URLs cannot leave the fixture either.

Run it headless:

```sh
cargo build -p browser_shell -p tab_renderer --locked
./target/debug/browser_shell --headless --benchmark --corpus tests/corpus
```

The scorecard prints one JSON line per fixture plus a summary:
steps, actions, epoch range, initial/final frame hashes, PNG diff
percent between the initial and final frames, layout-box accuracy
against the baseline boxes, taint flags, redaction count, and
capture / hit-test latency p95 with its sample count, the binary's
`build_profile` (debug/release), and `final_frame_verified` (provenance
present, epoch pair and viewport matching the final snapshot, sampled
recaptures reproducing the final hash). Deterministic fields must match each
fixture's committed `baseline.json` in both directions — a regression
and an unexpected improvement both fail. Latency p95 is reported on
every run and gated only when `--capture-p95-budget-ms` /
`--hit-test-p95-budget-ms` are passed (release CI passes loose
ADR-0087 budgets; local/debug runs report only). Promote a baseline
only explicitly, after reviewing the diff:

```sh
./target/debug/browser_shell --headless --benchmark --corpus tests/corpus --promote-baseline
```

This benchmark exercises the engine, policy, and loop with scripted
steps and no LLM. It does not measure model quality; the subagent
loop is tested separately.
