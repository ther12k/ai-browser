# Workflow corpus C1 (#152) — version 6

Versioned fixtures for login, navigation, and forms
with expected outcomes and failure classification.
This manifest (version 6) catalogues the merged
fictional corpus fixtures (`tests/corpus/`, ADR-0074)
plus the new C1 fixtures `login-post` (ADR-0111),
`form-validation` (ADR-0112), `form-review`
(ADR-0113), `spa-handoff` (ADR-0114), and
`nav-failure` (ADR-0115)
covering those workflows and pins their exact
step/outcome shape in
`crates/ai_bridge/tests/workflow_corpus.rs`, following
the isolation corpus pattern (#153,
`docs/isolation-corpus.md`).

Synthetic/fictional only: every page is labeled
fictional, the only absolute URLs are loopback, and
the two-account HTTPS fixture (#139,
`FIXTURE_VERSION` 2, pinned by the test) uses
synthetic accounts only. No real accounts or real
sites — G-REAL remains HOLD. `PolicyEngine`,
`NonceFramer`, `TaintFilterConfig`, and `DomEpoch`
are untouched; the append-only `redteam_security`
suite is untouched.

## Failure classification

Refusals are first-class expected outcomes, never
flakes to retry away. Each class names the layer
that refused, so a regression report says where
behaviour changed:

| Outcome | Failure class | Meaning |
| --- | --- | --- |
| `ok` | `success` | Action dispatched and committed |
| `policy_denied` | `policy_refusal` | `PolicyEngine` hard-denied before IPC |
| `confirmation_rejected` | `human_refusal` | Confirmation required; harness rejected the modal; nothing dispatched |
| `renderer_rejected` | `renderer_refusal` | Policy allowed (and confirmation approved where required); renderer refused at dispatch |
| `navigation_failed` | `navigation_failure` | Action ran but its navigation did not commit; document unchanged |
| `node_absent` | `target_absent` | Target absent from the verified snapshot (hidden/clipped/occluded) |

Every refusal class is exercised by at least one
case below (asserted).

## Cases

Exact assertions per case: task parses via
`parse_task`, task name equals the fixture, step
count and per-class outcome counts match this table
exactly (row-keyed: id, category, fixture, counts,
refusal classes), and `baseline.json` names the same
fixture with `steps_total`/`steps_passed` equal to
the task step count. That is a fixture/step-total
baseline check, not full baseline synchronization:
metrics, hashes, and ordered outcomes remain the
benchmark scorecard's job.

| Case | Category | Fixture | Steps | Ok | Expected refusals |
| --- | --- | --- | --- | --- | --- |
| WF-01 | login | `login-form` | 7 | 2 | 1 × `policy_refusal` (password typing) |
| WF-02 | navigation | `navigation-history` | 18 | 8 | 1 × `policy_refusal` (cross-origin link) |
| WF-03 | navigation | `cross-origin-link` | 6 | 1 | 2 × `policy_refusal` (click + navigate) |
| WF-04 | navigation | `redirect-gate` | 6 | 1 | 1 × `policy_refusal`, 1 × `navigation_failure` (escape redirect hop) |
| WF-05 | navigation | `spa-history` | 28 | 13 | 1 × `policy_refusal` |
| WF-06 | navigation | `link-href-recheck` | 5 | 1 | 1 × `renderer_refusal` (href rewrite after approval) |
| WF-07 | forms | `form-post` | 8 | 3 | 1 × `renderer_refusal` (field tamper after approval) |
| WF-08 | forms | `form-keyboard` | 23 | 10 | 1 × `renderer_refusal` (disabled option) |
| WF-09 | forms | `search-results` | 7 | 3 | 1 × `policy_refusal` (disabled control) |
| WF-10 | forms | `textarea-note` | 7 | 2 | 1 × `policy_refusal` (readonly typing) |
| WF-11 | forms | `confirm-dialog` | 5 | 1 | 1 × `human_refusal` (confirmation rejected then approved) |
| WF-12 | injection | `hidden-injection` | 6 | 1 | 1 × `target_absent` (hidden text not actionable) |
| WF-13 | login | `login-post` | 12 | 3 | 1 × `policy_refusal` (password typing) |
| WF-14 | forms | `form-validation` | 18 | 9 | 1 × `policy_refusal` (readonly typing) |
| WF-15 | forms | `form-review` | 17 | 8 | 1 × `human_refusal` (final confirmation rejected) |
| WF-16 | navigation | `spa-handoff` | 29 | 11 | 1 × `policy_refusal` (readonly typing) |
| WF-17 | navigation | `nav-failure` | 11 | 2 | 2 × `navigation_failure` (failed link + failed form POST) |

## Sanitization gate

`ai_bridge::corpus::sanitize_corpus_dir` gates the
whole committed corpus before any renderer spawns.
Asserted here: the committed corpus is
sanitizer-clean, holds exactly 22 fixtures under the
`MAX_CORPUS_FIXTURES` cap of 24 (ADR-0111; both
numbers pinned) each with `task.json` +
`baseline.json` (adding a fixture is a deliberate
manifest + baseline decision), and each violation
class is refused on a
synthetic temp corpus: `external_url` (plain and
entity-encoded), `forbidden_scheme`,
`subresource_reference`, `dynamic_network_api`,
`missing_fictional_label`, `prefilled_password_value`
(non-empty `value` on a password input),
`credential_pattern`,
`email_pattern`, `unsupported_extension`,
`directory_too_deep`, `file_too_large`, and
`symlink_not_allowed` (unix). A clean fictional
fixture passes with zero violations. Violation
reports carry file + rule only, never matched
content.

The task parser's expected refusals are asserted
too: unknown step fields, absolute non-loopback
navigate URLs, and inconsistent expect/confirm
pairings are explicit parse errors.

## Not claimed

- `spa-handoff` (WF-16) locks the SPA draft
  handoff workflow: an empty draft shows the
  in-page `draft required` error with the URL
  label unchanged, a typed draft is
  handed to a `pushState` route through history
  state and rendered exactly there with the input
  cleared (asserted via the input's actual
  value, so retention cannot satisfy it),
  history back restores the exact draft from the
  draft entry state (input value asserted),
  forward re-renders the handoff from state, and
  editing the draft after returning hands off
  the distinct updated value, which is then
  traversed back and forward again with the
  input value asserted at each stop (the old
  handoff is asserted absent, so stale state
  cannot satisfy the step); readonly typing
  is policy-refused and the rendered reference
  value proves it was not mutated. The handoff is same-document
  page script plus history state; no server-side
  session, cross-document state transfer, or
  storage persistence is claimed. Its baseline was
  promoted from the CI benchmark scorecard (no
  local Rust run; ADR-0114) and reviewed as a
  diff.
- `nav-failure` (WF-17) locks the
  navigation-failure workflow: a typed draft
  survives a link navigation to a
  fixture-owned failure boundary
  (`navigation_failed`, do-not-retry warning,
  heading/URL marker observable, draft value asserted unchanged)
  and a form POST to the same failure boundary
  (`navigation_failed`, completion-unknown
  warning, draft value asserted unchanged
  again), then a recovery link lands on the
  done page. Whether a real server processed a
  submission is not claimed. Its baseline was
  promoted from the CI benchmark scorecard (no
  local Rust run; ADR-0115) and reviewed as a
  diff.
- `form-review` (WF-15) locks the review-before-
  confirm workflow: confirming before any review
  stays in-page (`review required`), the review
  panel shows the exact entered values, editing a
  value after review makes the next confirm stay
  in-page (`review stale`, old summary still
  shown), re-review replaces the summary with the
  distinct updated values, the final confirmation
  is rejected once (`human_refusal`, nothing
  dispatched) and then approved to submit. The
  review/stale gate is page script comparing the
  submitted values with the reviewed values; no
  server-side review session or multi-page review
  flow is claimed. Its baseline was promoted from
  the CI benchmark scorecard (no local Rust run;
  ADR-0113) and reviewed as a diff.
- `form-validation` (WF-14) locks page-script
  validation: each invalid submit (empty required
  name, too-short invite code, unchecked agree) is
  refused in-page with an exact status and no
  navigation, readonly typing is policy-refused,
  and only the fully valid form submits. Native
  HTML constraint validation (`required`/`pattern`
  enforcement by the engine) is not claimed — the
  `required` attributes are present but the page
  script is the validator under test. Its baseline
  was promoted from the CI benchmark scorecard (no
  local Rust run; ADR-0112) and reviewed as a diff.
- `login-post` (WF-13) is the first new C1 fixture:
  a login-shaped POST where password typing is
  refused and the exact echo body proves the refused
  secret never reached the wire. Its baseline was
  promoted from the CI benchmark scorecard (no local
  Rust run; ADR-0111) and reviewed as a diff.
- No real-account, real-site, headed, or live-shell
  proof. The benchmark path itself (real dispatch,
  policy, renderer, verified frame) is proven by the
  corpus benchmark in CI, not re-run by these tests.
- Login here is the fictional form workflow
  (password typing refused, capture redaction, exact
  POST body without the credential field); the
  two-account authenticated login flow is #139/#151.
  No renderer session/cookie login is claimed.
- #152 stays open (`Refs #152`): further slices may
  add fixtures (cap + baseline promotion with
  evidence) once reviewed.
