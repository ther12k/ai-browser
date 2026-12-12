# ADR-0034: Class List API — `element.classList` (add / remove / toggle / contains)

- Status: Accepted (Muse self-review 2026-12-11 ~15:06 WIB, per Rizky's self-do rule for small tasks — no Gemini review; verified 163/163, 0 warnings)
- Date: 2026-12-11
- Deciders: Muse (implementation + self-review, per Rizky's decision 2026-12-11 ~14:59 WIB: "Kerjakan sendiri, Gemini hanya untuk yang besar")
- Task: 44 — Class List API. Baseline 160 + 3 new = 163 workspace tests, 0 warnings.

## Context

Scripts could toggle classes only through the non-standard `addClass` / `removeClass` / `toggleClass` bindings (Task 18, coercive arguments, unconditional dirty marking) or by editing the `class` attribute string by hand. `element.classList` is the standard DOM API for this: a live object with `add`, `remove`, `toggle`, and `contains`, with strict token rules (a token must be non-empty and contain no whitespace) and no-ops instead of throws.

## Decision

- **DOM helpers** (`crates/dom_css/src/lib.rs`, after `toggle_class`):
  - Private `valid_class_token(class: &str) -> bool` — a token is valid when it is non-empty and contains no ASCII whitespace. Stricter than the Task 18 helpers' `trim()` — a token with leading/trailing whitespace is invalid here, not trimmed into a valid token.
  - `class_list_contains(&self, id: DomNodeId, class: &str) -> bool` — `true` only when the token is valid, the id is in arena range, the node is an element, and its `class` attribute (split on whitespace) contains the exact token. `false` otherwise; never a panic. (Note: `get_attribute` indexes `nodes` directly without a range check — the new helpers range-check first.)
  - `class_list_add(&mut self, id: DomNodeId, class: &str) -> bool` — returns `true` only when the `class` attribute actually changed; `false` without mutation for an invalid token, out-of-range id, non-element, or a token already present. Delegates token manipulation to the Task 18 `add_class`.
  - `class_list_remove(&mut self, id: DomNodeId, class: &str) -> bool` — returns `true` only when the attribute actually changed; delegates to the Task 18 `remove_class`, which drops the `class` attribute entirely when no tokens remain.
  - `class_list_toggle(&mut self, id: DomNodeId, class: &str) -> (bool, bool)` — follows the `toggle_attribute` pattern (Task 37): returns `(present_after, mutated)`. The Task 18 `toggle_class` was deliberately NOT reused: it returns `true` without mutating for a non-element (it reads `present == false` and then `add_class` no-ops on the non-element, but still returns `true`), which would lie about the mutation in the new `(present_after, mutated)` contract — so `class_list_toggle` does its own element check first and delegates to `add_class` / `remove_class` directly.
  - No `is_connected` gate on any of the four helpers (consistent with `toggleAttribute`, Task 37): class mutation works on detached elements too; connectedness only determines the dirty flag in the binding. The rewritten `class` attribute is the tokens joined with single ASCII spaces, in original order with new tokens appended at the end; the attribute is removed (not left as an empty string) when the list becomes empty.
- **JS bindings** (`crates/js_runtime/src/lib.rs`, `build_element_object`):
  - `element.classList` — live read-only accessor (`Attribute::READONLY | Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE`), getter built before the `ObjectInitializer` borrows `context` mutably (Task 27/30/34 pattern), registered after `nodeName`.
  - Closure mechanism: the getter is a `NativeFunction::from_copy_closure` with a `move` closure capturing `bridge` (a `*const HostBridge`) and `id` (a `DomNodeId`) — both `Copy`, so the closure itself is `Copy`, exactly like the element methods. Inside the getter, the raw pointer is dereferenced once, and an `ObjectInitializer::new(ctx)` builds the fresh classList object with its four methods; each method is another `NativeFunction::from_copy_closure` capturing the getter scope's `&HostBridge` reference and `id`. No new handle type was added.
  - Each access builds a FRESH classList object (no identity is promised across accesses), but every method closes over the same `(bridge, element id)` and reads the live arena at call time, so the object behaves like the standard live `DOMTokenList`. No test assumes object identity.
  - `classList.add(class)` / `remove(class)` — argument via `arg_string_strict` (non-string / missing → safe no-op returning `undefined`); dirty only when `changed && doc.is_connected(id)`. `toggle(class)` — returns a JS boolean `present_after` (`false` for an invalid token or no active document); dirty only when `mutated && doc.is_connected(id)`. `contains(class)` — read-only, never dirties, non-string / missing → `false`.
  - Out of scope: `classList.length`, indexed access, `classList.value`, and `toggle`'s `force` parameter — none implemented.
  - Doc comment on `build_element_object` updated (Task 44).

## Tests

- Tier 1 `element_class_list_add_remove_toggle_contains_work_accurately`: `contains('a'/'b') === true`, `contains('c') === false`; `add('c')` → tokens `a,b,c`; re-`add('a')` no-op; `remove('b')` → tokens `a,c`; `toggle('d')` → `true` then `false`, back to `a,c`; `dom_mutated == true`. Token assertions compare sorted tokens.
- Tier 1 `element_class_list_enforces_guards_and_detached_behavior`: invalid tokens (`''`, `'x y'`) and non-string (`123`) all safe no-ops, class stays exactly `'a b'`, `dom_mutated == false`; detached ghost `add('g2')` succeeds in the detached subtree (`g1,g2`), `dom_mutated == false`; verified the Task 39/40 way (attach ghost to the connected wrap, class still `g1,g2`).
- Tier 3 `element_class_list_updates_dom_in_real_renderer`: appended at the very end of `process_ipc.rs` (line 5287); snapshot contains "HasActive:true" and "active", no longer "Idle"; epoch exactly +1; /page2 loads 0; no modal; clean exit 0.

## Consequences

- Scripts now have the standard class-manipulation API, layered on the Task 18 helpers with strict token validation and honest change reporting. The Task 18 non-standard bindings are untouched.
- One routine fix, binding-only: the first `cargo check` failed the 0-warning gate with 4 `unused_unsafe` warnings — each classList method closure had `let bridge = unsafe { &*bridge };`, but inside the getter scope `bridge` is already the `&HostBridge` reference dereferenced once there, so the inner `&*bridge` was a reborrow of a reference and `unsafe` was unnecessary. Fixed by removing the four redundant derefs (replaced with a comment recording the capture). No helper or test change; the check re-run is warning-free.
- Review: none from Gemini — Task 44 is the second task closed under Rizky's self-do rule (2026-12-11 ~14:59 WIB). Verification is the test suite itself (135/135, 0 warnings), the redteam byte-identical check, and the hard invariants; the PR + Dot review (score ≥90, max 3 loops) remains the merge gate.
- Security/isolation unchanged: `redteam_security` 8/8, `crates/ai_bridge/tests/redteam_security.rs` byte-identical; `PolicyEngine`, `NonceFramer`, `TaintFilterConfig`, `DomEpoch` untouched; `js_runtime` only in `tab_renderer`; no blanket `#[allow(...)]`.

## References

- Task 44 brief: `~/workspace/ai-browser-task44/TASK.md`
- Task 44 result: `~/workspace/ai-browser-task44/TASK44-RESULT.md`
- Task 18 (class toggling, add_class/remove_class/toggle_class): ADR-0008
- Task 37 (toggleAttribute, (present_after, mutated) pattern): ADR-0027
- Task 42 (live read-only accessors, getter-before-ObjectInitializer pattern): ADR-0032
