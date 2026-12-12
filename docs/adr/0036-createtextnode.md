# ADR-0036: `document.createTextNode(text)`

- Status: Accepted (Muse self-review 2026-12-11 ~15:15 WIB, per Rizky's self-do rule for small tasks — no Gemini review; verified 170/170, 0 warnings)
- Date: 2026-12-11
- Deciders: Muse (implementation + self-review, per Rizky's decision 2026-12-11 ~14:59 WIB: "Kerjakan sendiri, Gemini hanya untuk yang besar")
- Task: 46 — `document.createTextNode(text)`. Baseline 167 + 3 new = 170 workspace tests, 0 warnings.

## Context

Scripts could create elements (`document.createElement`, Task 17) but not text nodes, so building text content required either parsing it from HTML or writing it through `textContent` setters. `document.createTextNode(text)` completes node creation: it allocates a detached text node that scripts can then attach with the existing `appendChild` / `insertBefore` / `prepend` / `append` methods.

## Decision

- **DOM helper** (`crates/dom_css/src/lib.rs`, after `create_detached_element`):
  - `create_text_node(&mut self, text: &str) -> DomNodeId` — allocates `DomNode { id: DomNodeId(self.nodes.len()), parent: None, children: Vec::new(), kind: NodeKind::Text(text.to_string()), agent_id: None, role: None, value: None, checked: None, focused: false }`, pushes it to the arena, returns the id. No `is_connected` gate — a new node is always detached when created.
  - Follows the `create_detached_element` (Task 17) allocation pattern exactly: arena push, fresh id, `focused: false`. The one deliberate difference is `agent_id: None, role: None`: a text node has no tag to infer a semantic role from, and no parent to condition a role on (contrast `append_text`, which assigns `SemanticRole::Text` + a fresh `AgentNodeId` only when the parent has no role and the text is non-empty). Assigning `SemanticRole::Text` unconditionally at creation would double-report text in snapshots once attached under a parent that already has a role (the parent's `inner_text` already includes it) — so the conservative choice is no role: a script-created text node contributes to snapshots through its ancestors' `inner_text`, not as a standalone `SemanticNode`.
- **JS binding** (`crates/js_runtime/src/lib.rs`, `build_document_object`, after `createElement`):
  - `document.createTextNode(text)` — argument via `arg_string_strict`: a non-string or missing argument is a safe no-op returning `null` without creating a node — never `ToString` coercion. An empty string is a valid argument and creates an empty text node (verified: `arg_string_strict` returns `Some("")` for `""`). Returns a handle via `build_element_object` for the new id (proven safe for text-node ids in Task 45), or `null` with no active document.
  - Dirty rule — verified in code, not guessed: the `createElement` binding marks `bridge.mutated.set(true)` unconditionally after `create_detached_element`, with no `is_connected` check. `createTextNode` does exactly the same after `create_text_node`, even though the new node is detached.
  - Doc comment on `build_document_object` updated (Task 46).

## Tests

- Tier 1 `document_create_text_node_creates_detached_text_nodes`: `createTextNode('Hello')` → non-null, `nodeType === 3`, `nodeName === ''`, `isConnected === false`, `dom_mutated == true`; `createTextNode('')` → nodeType 3; `wrap.appendChild(t2)` → connected, `wrap.textContent === 'Kid World'` (not `'KidWorld'`: `inner_text` / `collect_text` inserts a single space between sibling text runs when the next run does not start with whitespace, then trims).
- Tier 1 `document_create_text_node_rejects_non_string_arguments`: `createTextNode(123)`, `(null)`, `()` all `null`, `dom_mutated == false` (the eval creates nothing).
- Tier 3 `document_create_text_node_updates_dom_in_real_renderer`: appended at the very end of `process_ipc.rs`; snapshot contains `"Text:CoreItem Fresh"` and `"Fresh"`, no longer `"Idle"`; epoch exactly +1; /page2 loads 0; no modal; clean exit 0. (The brief's `"Text:CoreItemFresh"` form was superseded by the verified form with the single-space join from `collect_text`; `textContent` itself was not changed.)

## Consequences

- Scripts can now create and attach text nodes with the standard API. The created text node has no semantic role and no agent id at creation — it contributes to snapshots through ancestors' `inner_text`. If a future task needs script-created text to appear as its own `SemanticNode`, that is a design question (role assignment on attach), recorded here as out of scope.
- No routine fix was needed: check, both package suites, the full workspace suite, and the build all passed on the first run with 0 warnings. All edits were sequential, one file at a time, verified with `grep` after each — the Task 45 parallel-edit pitfall was avoided by construction.
- Review: none from Gemini — Task 46 is the fourth task closed under Rizky's self-do rule (2026-12-11 ~14:59 WIB). Verification is the test suite itself (170/170, 0 warnings), the redteam byte-identical check, and the hard invariants; the PR + Dot review (score ≥90, max 3 loops) remains the merge gate.
- Security/isolation unchanged: `redteam_security` 8/8, `crates/ai_bridge/tests/redteam_security.rs` byte-identical; `PolicyEngine`, `NonceFramer`, `TaintFilterConfig`, `DomEpoch` untouched; `js_runtime` only in `tab_renderer`; no blanket `#[allow(...)]`.

## References

- Task 46 brief: `~/workspace/ai-browser-task46/TASK.md`
- Task 46 result: `~/workspace/ai-browser-task46/TASK46-RESULT.md`
- Task 17 (dynamic DOM creation, create_detached_element): ADR-0007
- Task 32 (textContent accessor, inner_text/collect_text): ADR-0022
- Task 45 (text-node handles, nodeName "" deviation): ADR-0035
