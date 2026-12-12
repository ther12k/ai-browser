# ADR-0033: Focus Management — `element.focus()`, `element.blur()`, `document.activeElement`

- Status: Accepted (Muse self-review 2026-12-11 ~15:00 WIB, per Rizky's self-do rule for small tasks — no Gemini review; verified 160/160, 0 warnings)
- Date: 2026-12-11
- Deciders: Muse (implementation + self-review, per Rizky's decision 2026-12-11 ~14:59 WIB: "Kerjakan sendiri, Gemini hanya untuk yang besar")
- Task: 43 — Focus Management. Baseline 157 + 3 new = 160 workspace tests, 0 warnings.

## Context

Scripts could read and mutate the DOM but could not move keyboard focus between elements or ask which element is currently active. Focus state already existed in the arena (`DomNode.focused: bool`), but nothing exposed it. The standard DOM answer is `element.focus()`, `element.blur()`, and the live read-only `document.activeElement`, with the standard fallback: when nothing is focused, the active element is `<body>`.

## Decision

- **DOM helpers** (`crates/dom_css/src/lib.rs`, after `node_type`):
  - `focus_element(&mut self, id: DomNodeId) -> bool` — returns `false` without mutation when `!self.is_connected(id)` (out-of-range and detached both fail here) or when the node is not an element. Already-focused no-op: when `self.nodes[id.0].focused` is already `true` it returns `false` — checked BEFORE the clear, so a re-focus does not clear-and-reset anything. Otherwise clears `focused` on every node in `self.nodes` (per the brief, verbatim — including detached ones), sets `self.nodes[id.0].focused = true`, and returns `true`.
  - `blur_element(&mut self, id: DomNodeId) -> bool` — out-of-range id or a not-focused node returns `false` (no-op). No `is_connected` check, as briefed: a node that was focused and then detached via `remove()` can still be blurred (returns `true`, clears its flag) — the JS binding decides separately whether that dirties the DOM. Never a panic.
  - `active_element(&self) -> Option<DomNodeId>` — scans the arena in order and returns the first element node with `focused == true` that is connected (`is_connected`). When none is found, falls back to the standard DOM default `self.body_element()` (Task 34 helper), which returns `None` when there is no `<body>`, and then `active_element` returns `None`. A focused node detached by `remove()` keeps its flag (removal never clears focus) but is skipped because it is no longer connected.
- **JS bindings** (`crates/js_runtime/src/lib.rs`):
  - `element.focus()` / `element.blur()` in `build_element_object` (after `insertAdjacentElement`): `focus()` calls `doc.focus_element(id)` and marks the DOM dirty only when it returns `true`. `blur()` calls `doc.blur_element(id)` and marks the DOM dirty only when `blurred && doc.is_connected(id)` — so blurring a detached-but-still-focused node clears its flag without raising `DomEpoch`. Both return `undefined`.
  - `document.activeElement` in `build_document_object`: live read-only accessor (`Attribute::READONLY | Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE`), getter built before the `ObjectInitializer` borrows `context` mutably (Task 34/35 pattern). Returns an element handle via `build_element_object` for `doc.active_element()`, or `null` with no active document / when there is no active element. Read-only: never marks the DOM dirty.
  - Doc comments on `build_element_object` (focus, blur) and `build_document_object` (activeElement) updated (Task 43).

## Tests

- Tier 1 `element_focus_blur_and_document_active_element_track_state`: initial read — `document.activeElement.tagName === 'BODY'`, `dom_mutated == false`; `first.focus()` → `activeElement.id === 'first'`, dirty; separate-eval re-focus no-op, clean; `second2.focus()` → `'second'`, dirty; `second3.blur()` → `BODY`, dirty; separate-eval re-blur no-op, clean.
- Tier 1 `element_focus_and_blur_ignore_detached_and_non_focused_nodes`: detached ghost `focus()`/`blur()` both safe no-ops, `activeElement` stays `BODY`, clean; `first3.focus()` then `first3.remove()` → `activeElement` falls back to `BODY` (flag kept, `is_connected` check skips it).
- Tier 3 `element_focus_and_active_element_update_dom_in_real_renderer`: appended at the very end of `process_ipc.rs` (line 5284); snapshot contains "Active:field", no longer "Idle"; epoch exactly +1; /page2 loads 0; no modal; clean exit 0.

## Consequences

- Scripts can now move focus between elements and read the active element, with the standard `<body>` fallback when nothing is focused. The focused-then-removed case is handled by the `is_connected` check in `active_element`, not by clearing flags on removal.
- No routine fix was needed: check, both package suites, the full workspace suite, and the build all passed on the first run with 0 warnings. The Tier 3 test was appended (not edit-matched) at the true end of `process_ipc.rs`, avoiding the Task 42 shared-shutdown-block pitfall by construction.
- Review: none from Gemini — Task 43 is the first task closed under Rizky's self-do rule (2026-12-11 ~14:59 WIB). Verification is the test suite itself (132/132, 0 warnings), the redteam byte-identical check, and the hard invariants; the PR + Dot review (score ≥90, max 3 loops) remains the merge gate.
- Security/isolation unchanged: `redteam_security` 8/8, `crates/ai_bridge/tests/redteam_security.rs` byte-identical; `PolicyEngine`, `NonceFramer`, `TaintFilterConfig`, `DomEpoch` untouched; `js_runtime` only in `tab_renderer`; no blanket `#[allow(...)]`.

## References

- Task 43 brief: `~/workspace/ai-browser-task43/TASK.md`
- Task 43 result: `~/workspace/ai-browser-task43/TASK43-RESULT.md`
- Task 27 (traversal, is_connected helper): ADR-0017
- Task 34 (document accessors, getter-before-ObjectInitializer pattern): ADR-0024
- Task 42 (live read-only accessors): ADR-0032
