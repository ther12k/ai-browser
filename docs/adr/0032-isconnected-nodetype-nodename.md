# ADR-0032: Node Identity & Connection Accessors — `element.isConnected`, `element.nodeType`, `element.nodeName`

- Status: Accepted (Gemini approved 2026-12-11 ~14:54 WIB, Neon, second-account thread, on a fresh re-post after the first review attempt failed twice with error replies at ~14:50–14:51 WIB)
- Date: 2026-12-11
- Deciders: Gemini (orchestrator, Neon review of Task 42, then Auto), Muse (implementation)
- Task: 42 — Node Identity & Connection Accessors. Baseline 154 + 3 new = 157 workspace tests, 0 warnings.

## Context

Scripts could mutate the DOM (Tasks 28–41) and read attributes, traversal, and properties, but they could not ask the two most basic identity questions about a node: is it still connected to the document, and what kind/name of node is it? `element.isConnected`, `element.nodeType`, and `element.nodeName` are the standard DOM answers. All three are pure reads — they must never mark the DOM dirty and never mutate the arena — and they must be live, so a node that is attached or removed later reports its current state.

## Decision

- **DOM helper** (`crates/dom_css/src/lib.rs`):
  - `node_type(&self, id: DomNodeId) -> u8` (after `tag_name`) — returns the DOM `Node.nodeType` code by matching on the arena node's `NodeKind`: `NodeKind::Document` → 9 (DOCUMENT_NODE — the document root's kind, so the brief's `NodeKind::Document / id == self.root` parenthetical is satisfied by the kind match itself), `NodeKind::Element { .. }` → 1 (ELEMENT_NODE), `NodeKind::Text(_)` → 3 (TEXT_NODE). Text nodes are real arena nodes in this codebase (`NodeKind::Text(String)`), so 3 is reachable — nothing was invented. Out-of-range ids return 0. Never a panic.
  - `is_connected` (Task 27) and `tag_name` (Task 30) were reused as-is; no new helpers were needed for them.
- **JS bindings** (`crates/js_runtime/src/lib.rs`, `build_element_object`):
  - Three live read-only accessors (`Attribute::READONLY | Attribute::NON_ENUMERABLE | Attribute::CONFIGURABLE`), all three getters built before the `ObjectInitializer` borrows `context` mutably, following the Task 27/30/34 pattern:
    - `element.isConnected` — JS boolean from `doc.is_connected(id)`, or `false` with no active document.
    - `element.nodeType` — JS number via `JsValue::from(u32::from(doc.node_type(id)))`, or `0` with no active document.
    - `element.nodeName` — JS string from `doc.tag_name(id)`, or `""` with no active document / for a non-element. `tag_name` already returns the tag in ASCII uppercase (Task 30), so no second conversion is applied in the getter.
  - All three are read-only and never mark the DOM dirty. Doc comment on `build_element_object` updated (Task 42), plus the accessor-registration comment now lists Task 42 alongside Tasks 27/30/31/34.

## Tests

- Tier 1 `element_is_connected_node_type_and_node_name_track_lifecycle`: read eval — `wrap.isConnected === true`, `btn.isConnected === true`, `btn.nodeType === 1`, `btn.nodeName === 'BUTTON'`, `wrap.nodeName === 'DIV'`, `dom_mutated == false`; lifecycle eval — created `<span>` starts detached (`isConnected === false`, `nodeType === 1`, `nodeName === 'SPAN'`), `wrap2.appendChild(dyn)` → `isConnected === true`, `dyn.remove()` → `isConnected === false` with `nodeType`/`nodeName` unchanged, `dom_mutated == true`. `appendChild` is used verbatim as the brief writes it — it is a pre-existing binding (Task 28), verified in the code before writing the test.
- Tier 1 `element_identity_accessors_are_read_only_and_work_on_detached`: detached `<section>` via split-eval + `globalThis` — `isConnected === false`, `nodeType === 1`, `nodeName === 'SECTION'`; non-strict assignments (`isConnected = true`, `nodeType = 9`, `nodeName = 'FAKE'`) are silently ignored (Boa 0.20 sloppy mode, no error thrown), values unchanged, `dom_mutated == false`.
- Tier 3 `element_is_connected_and_node_identity_update_dom_in_real_renderer`: appended at the very end of `process_ipc.rs` (line 5003); snapshot contains "Node:BUTTON:1:OldConn:false", no longer "Idle"/"OldItem"; epoch exactly +1; /page2 loads 0; no modal; clean exit 0.

## Consequences

- Scripts can now branch on connectedness and node identity without mutating anything, and can prove a node survived a detach/re-attach cycle by reading the live accessors. The read-only pattern (READONLY + sloppy-mode silent ignore) is now proven for three more accessors.
- One routine fix, test-placement only: the first edit for the Tier 3 test matched the shared shutdown block (repeated identically at the end of every Tier 3 test) and inserted the new test mid-file (line 1969) instead of at the end — the exact shared-shutdown-block pitfall the brief warns about. The misplaced test was removed and re-appended at the true end of the file (line 5003), verified to appear exactly once. Implementation untouched; no test weakened.
- Review: approved on a fresh re-post (~14:54 WIB) after the first review attempt failed twice with Gemini Neon error replies (~14:50–14:51 WIB) — the same recovery that worked for Tasks 39, 40, and 41.
- Security/isolation unchanged: `redteam_security` 8/8, `crates/ai_bridge/tests/redteam_security.rs` byte-identical; `PolicyEngine`, `NonceFramer`, `TaintFilterConfig`, `DomEpoch` untouched; `js_runtime` only in `tab_renderer`; no blanket `#[allow(...)]`.

## References

- Task 42 brief: `~/workspace/ai-browser-task42/TASK.md`
- Task 42 result: `~/workspace/ai-browser-task42/TASK42-RESULT.md`
- Task 27 (traversal, is_connected helper): ADR-0017
- Task 30 (tagName accessor): ADR-0020
- Task 34 (document accessors, getter-before-ObjectInitializer pattern): ADR-0024
