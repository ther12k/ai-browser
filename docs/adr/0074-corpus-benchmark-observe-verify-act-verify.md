# ADR-0074: Sanitized offline corpus + scripted observe-verify-act-verify benchmark

Status: accepted (step 5 of the Gemini sequence, PR #90)
Date: 2026-12-13

## Context

Steps 2-4 (ADR-0071/0072/0073) locked the box-sizing
bridge against a Chromium oracle, gave verified frames
provenance with deterministic tainted-region redaction,
and completed the form-control loop end to end. Each was
proven by unit, golden, oracle, and process tests, but
nothing yet exercised the whole agent loop —
observe a snapshot, verify actionability and provenance,
act through gated dispatch and policy, verify the new
epoch, value, URL, and frame — repeatedly over
representative pages with the refusal paths included.
A scripted corpus benchmark closes that gap without an
LLM in the loop, so a regression in any layer (layout,
taint filter, policy, dispatch, Boa mutation, raster,
provenance) fails one named fixture step instead of
surfacing as a vague agent failure later.

## Decision

1. **Corpus of eight fictional fixtures** under
   `tests/corpus/<name>/`, each with `page.html` (plus
   local sibling pages where navigation is the point),
   `task.json` (scripted steps), and `baseline.json`
   (committed scorecard): `login-form`,
   `search-results`, `confirm-dialog`, `scroll-list`,
   `occluded-overlay`, `hidden-injection`,
   `textarea-note`, and `cross-origin-link`. Every
   fixture proves at least one expected refusal —
   password typing, disabled control, rejected
   high-impact confirmation, below-fold target absent
   from the snapshot, occluded click, hidden target
   absent, readonly typing, and cross-origin click and
   navigate both hard-denied by the restricted-origin
   policy — so the corpus
   is not a happy-path suite. No HTML is copied from a
   real site and all data is fictional.

2. **Sanitization is a gate, not a promise.**
   `ai_bridge::corpus::sanitize_corpus_dir` scans the
   whole corpus tree before any renderer spawns and
   refuses the run on: external (non-loopback) URLs,
   forbidden schemes, any subresource reference
   (`script src`, `img`, `iframe`, `link`, CSS `url(` /
   `@import`, any `src=` attribute, protocol-relative
   URLs), credential patterns (token prefixes in the
   spirit of the policy engine's
   `looks_like_sensitive_secret`, JWT shape, private-key
   markers, credential-shaped assignments),
   email/phone/card-number patterns, unsupported
   extensions, symlinks, oversized files, and pages
   without a visible fictional label. Violations report
   file + rule only; matched content is never echoed, so
   a credential-shaped hit cannot leak into a log.

3. **The benchmark runs the real agent path.**
   `browser_shell --headless --benchmark --corpus
   tests/corpus` extends the existing headless mode. Per
   fixture it serves the fixture directory from a
   loopback-only server (ephemeral port, GET only,
   `.html` only, canonicalized path must stay inside the
   fixture directory, traversal and query handling
   explicit, size and request-count caps), spawns the
   real `tab_renderer`, and drives it through
   `GatedTabClient`, `dispatch_gated_action_epochs` /
   `dispatch_gated_navigate`, a real `PolicyEngine`, and
   `VerifiedFrame` provenance. There is no benchmark
   bypass mode. The corpus origin is allow-listed as
   the operator-named origin (the headless pattern);
   every other origin still goes through confirmation
   or denial, and the per-fixture action budget is sized
   to the bounded task and still enforced. Confirmation
   modals are answered by the harness only where a step
   explicitly declares `confirm: approve|reject`; an
   unexpected prompt, or a declared confirmation that
   never fires, fails the step.

4. **Observe-verify-act-verify per step.** A fresh
   snapshot precedes every step; targets are found by
   role + fixture-authored name, never node id. Steps
   assert visible/absent text, URL fragments, node
   actionability/value/focus/disabled state, and capture
   taint flags and redaction counts. Action steps
   declare an expected outcome — `ok`, `policy_denied`,
   `confirmation_rejected`, `renderer_rejected`, or
   `node_absent` — with an optional refusal-message
   substring. The initial and final frames are verified
   captures whose provenance must be present and
   epoch-matched. A failed step stops the fixture (later
   steps would only cascade) and the failure names the
   fixture, step index, kind, and outcome — never page
   text, origins, or rects.

5. **Baseline scorecard, compared in both directions.**
   Each fixture reports steps passed/total, dispatched
   actions, epoch range, initial/final frame SHA-256,
   PNG diff percent between the initial and final
   frames, layout-box accuracy (percent of baseline
   boxes matched by role+name within the 2px oracle
   tolerance, plus worst per-side delta), taint flags,
   and redaction count. Deterministic fields must match
   the committed `baseline.json` exactly: a regression
   and an unexpected improvement (more steps or better
   accuracy than the baseline records) both fail until
   the baseline is promoted with the explicit
   `--promote-baseline` flag and the diff is reviewed.
   Promotion refuses a failing fixture, and CI never
   passes the flag, so CI cannot promote. Capture and
   hit-test latency p95 (snapshot extraction recomputes
   actionability hit-tests in the renderer; sampled
   captures must reproduce the final frame hash exactly)
   are reported in the scorecard but never gated, since
   CI machines vary.

6. **Bounded and offline.** Hard caps on fixtures,
   files, file/total bytes, steps, text fields, viewport,
   baseline boxes, latency samples, server requests, RPC
   timeout, and a per-fixture wall-clock timeout keep
   memory and time finite; every breach is an explicit
   error, never a silent truncation. The benchmark
   touches no network beyond loopback: the fixture
   server binds `127.0.0.1`, absolute URLs in tasks must
   be loopback, and the cross-origin fixture proves a
   foreign origin is never navigated to silently. CI
   runs the benchmark as its own gate step after the
   Chromium oracle, printing the JSON scorecard to the
   log.

## Amendment — Dot review loop 1 (PR #90, 82/100)

7. **Offline isolation is enforced at runtime, not only
   scanned.** The sanitizer decodes HTML entities,
   percent-encoding, and JS string escapes and scans a
   string-concat-compacted variant, and refuses dynamic
   network/navigation APIs (`fetch`, `XMLHttpRequest`,
   `WebSocket`, `sendBeacon`, `eval`, `location` writes,
   `window.open`, meta refresh, absolute form actions).
   Behind it, two runtime guards bind the fixture
   origin: `SessionPolicy::restricted_origin` hard-denies
   navigate/link-click off-origin in policy (no
   confirmation can approve it), and the renderer is
   spawned with `AI_BROWSER_ALLOWED_ORIGIN`, restricting
   its `TabNetworkClient` so every fetch and redirect
   hop must stay on the fixture origin (proxies off,
   userinfo refused, invalid origin fails startup).
   JS/form/redirect navigation the sanitizer never saw
   as text still cannot leave the fixture.
8. **Baseline honesty.** `layout_box_max_delta_px` is
   gated against the 2px tolerance and against the
   recorded baseline value; extra/duplicate boxes lower
   accuracy; an empty expected-box set scores 0 and
   fails comparison and promotion; more than 64 named
   boxes is an explicit failure, never a silent prefix.
   Promotion writes atomically (temp file + rename).
9. **Resource caps bind before work.** Corpus
   enumeration runs on an entry budget with the
   32-files-per-fixture cap enforced while walking;
   fixture discovery caps during enumeration and refuses
   symlinks; file reads are metadata-checked and
   `take`-capped (task, baseline, fixture server,
   sanitizer) with the total-bytes cap checked before
   each read. Per-fixture timeout cleanup is RAII: the
   shared-memory directory and confirmation responder
   are removed/aborted on drop, including when the
   timeout drops the run future mid-step.
10. **Viewport is bound and verified.** The runner
    resizes the renderer to the task viewport before
    navigating, and every snapshot (initial, per-step,
    final, latency samples) plus every capture's
    provenance must name exactly that viewport —
    geometry is never measured at the renderer default
    and compared against an 800x600 baseline.

## Amendment — Dot review loop 2 (PR #90, 89/100)

11. **Duplicates, decoding, and reads stay honest at
    the edges.** `snapshot_boxes` preserves duplicate
    role+name boxes so `layout_box_accuracy` actually
    penalizes them (promotion refuses duplicates, which
    a role+name-keyed baseline cannot represent);
    percent-decoding for the sanitizer scan is
    byte-safe and cannot panic on a multi-byte UTF-8
    character after `%`; capped corpus reads refuse
    anything that is not a regular file (checked before
    open and on the opened handle), so a FIFO or device
    cannot block or stream into the benchmark. A
    declared confirmation decision is one-shot —
    consumed by the first prompt, later prompts default
    to reject — and diagnostics/scorecard failures carry
    static labels and outcome words only, never raw
    errors that could embed page-derived text. The PNG
    diff range above now quotes the committed baseline
    values exactly (0.3729% to 17.6563%).

## Consequences

- The full loop is now locked by 8 fixtures / 52 steps
  at score 100, layout-box accuracy 100% (worst delta
  0px) on every fixture, with PNG diff percents from
  0.3729% (confirm-dialog) to 17.6563% (search-results)
  recording how much each task visibly changes the
  page. Debug-build capture latency p95 is roughly
  0.8-1.0s per 800x600 frame and hit-test p95 a few
  milliseconds; both are reported, not gated.
- No invariant is weakened: `PolicyEngine` hard-denies
  are exercised, not bypassed; page text still reaches
  an LLM only through `TaintedText` and the nonce
  framer (the benchmark has no LLM and its scorecard
  carries no page text); taint thresholds are unchanged
  and the hidden-injection fixture proves suppression
  plus redaction; stale `DomEpoch`/`LayoutPaintEpoch`
  handling is untouched; `js_runtime` remains a
  production dependency of `tab_renderer` only — the
  corpus module lives in `ai_bridge` and adds no new
  dependency there.
- Known limits are explicit. The benchmark tests the
  engine, policy, and loop with scripted steps; it says
  nothing about model quality, which the subagent loop
  tests cover separately. Snapshot values are
  whitespace-normalized by the taint filter, so the
  textarea fixture types multiline text and verifies
  the normalized value plus the painted frame hash.
  Baseline frame hashes bind the deterministic raster:
  a legitimate paint change must promote baselines with
  a reviewed diff, not disable the comparison. The
  fixture server is deliberately not a general file
  server.
- 16 new tests (12 corpus unit tests including
  sanitizer/parser/scorecard negatives, 1 headless CLI
  parser test, 3 real-renderer E2E tests covering the
  committed corpus, cross-run determinism, and a
  corrupted expectation failing by fixture+step);
  workspace 558 -> 574 tests.
