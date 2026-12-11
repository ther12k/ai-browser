# ADR-0007: Dynamic DOM Creation/Removal + SemanticDiff Added/Removed

- Status: Accepted
- Date: 2026-12-11
- Deciders: Rizky, Gemini (orchestrator), Muse
- Related: Task 17 / PR 2 (Tasks 16–18)

## Context

Pages mutate the DOM at runtime: scripts create elements, append them,
and remove them. The browser's semantic snapshot had no way to represent
that — the agent saw only the document as first parsed, and a removed
node lingered in query results. Task 17 added the mutation surface;
Task 18 fixed the query side (see ADR-0008).

## Decision

- `dom_css`: `Document::create_detached_element` (monotonic
  `AgentNodeId`), `append_child`, `remove_node` (removes the node and
  its subtree from the connected tree).
- `js_runtime` bindings: `document.createElement`, `appendChild`,
  `remove()` on elements.
- `SemanticDiff` gains `added` / `removed` node lists, verified in a
  real two-process test (Tier 3) alongside the epoch bump.
- Known quirk, documented in the Task 17 result and fixed by Task 18:
  `getElementById` still scanned the full arena after `remove()`, so a
  detached node was still found. The Task 17 implementation shipped
  with the quirk documented, not hidden.

## Consequences

- The agent now observes DOM mutations as diffs instead of re-reading
  whole snapshots (the basis for the token-efficient `frame_diff` in
  Task 15).
- Test impact: 4 new tests, workspace 48 → 52, 0 warnings.
- Security/isolation: redteam green; PolicyEngine, NonceFramer,
  TaintFilterConfig, DomEpoch untouched; no blanket `#[allow]`.

## Alternatives considered

- Full re-snapshot on every mutation: rejected — defeats the diff
  design and costs tokens on every change.
- Reusing the parse-time node ids for created nodes: rejected — ids
  must be monotonic and unique across the document lifetime, so created
  nodes get fresh `AgentNodeId`s.

## References

- `~/workspace/ai-browser-task17/TASK17-RESULT.md`
- `~/workspace/ai-browser-task18/TASK18-RESULT.md`
