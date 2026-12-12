# ADR-0041: Deep-clone sibling order + structural no-ops do not mark the DOM dirty (PR #8 review)

- Status: Accepted (implementation complete, Dot review of PR #8, 2026-12-12)
- Date: 2026-12-12
- Deciders: Rizky, Muse (Dot review; Gemini not involved — review-loop fix)
- Related: PR #8 (PR 5, Tasks 28–31) / Dot review, comment https://github.com/ther12k/ai-browser/pull/8#issuecomment-7641359572

## Context

Dot's review of PR #8 (head `09902bd`, no score given, merge held)
found two issues in the Tasks 28–31 reconstruction:

- P2: `clone_node`'s deep-copy walk (`crates/dom_css/src/lib.rs`)
  iterated source children in reverse — to arrange the DFS stack —
  and appended each clone to the destination children list inside
  the same loop, so cloned siblings (mixed text and elements) came
  out reversed. The comment claimed clones were "attached in
  document order", which was false. Existing tests only cloned a
  single-child subtree, so nothing caught it. Attaching such a
  clone would change rendering and traversal order.
- P3: `insert_before` (insert a node before itself) and
  `replace_child` (replace a child with itself) are successful
  structural no-ops in dom_css, but the JS bindings marked every
  successful call dirty, so these calls advanced the DomEpoch
  despite changing nothing.

## Decision

- `clone_node` attaches child clones in source document order
  first, collecting `(source, clone)` pairs, then pushes the pairs
  reversed onto the DFS stack separately. The arena-size iteration
  cap and partial-clone-on-corrupted-cycle behavior are unchanged.
- The `insertBefore` binding marks the DOM dirty only when the
  reference node is not the inserted node itself; the
  `replaceChild` binding marks dirty only when the new and old
  child differ. Return values are unchanged (both no-ops still
  succeed and return the node handle). A real move/insert/replace
  still marks dirty exactly as before.

## Consequences

Good: deep clones preserve sibling order at every level, and
structural no-ops no longer raise spurious DomEpoch advances.
Test impact: 2 new Tier 1 js_runtime regression tests
(`deep_clone_preserves_sibling_order_with_nested_content` comparing
source and clone child order with distinct children, mixed text,
and nested content; `structural_noop_insert_and_replace_do_not_mark_dom_dirty`
covering both no-ops plus a real move still marking dirty),
workspace 118 -> 120, 0 warnings. Both tests were verified to fail
on the pre-fix code and pass after.
Security/isolation: redteam sha256 unchanged, PolicyEngine /
NonceFramer / TaintFilterConfig / DomEpoch untouched, js_runtime
only in tab_renderer, no blanket `#[allow]`.

## Alternatives considered

- Keep reverse iteration and reverse the destination children list
  afterwards: rejected — it would also reverse children attached
  by an earlier partial pass on a corrupted cycle, and the
  attach-in-order-then-arrange-stack form states the invariant
  directly.
- Change the dom_css helpers to report "unchanged success"
  distinctly (e.g. an enum): rejected for this fix — the bindings
  already know the node identities, so the no-op check is exact at
  the binding layer without changing helper signatures other
  callers rely on.

## References

- PR #8: https://github.com/ther12k/ai-browser/pull/8
- Dot review: https://github.com/ther12k/ai-browser/pull/8#issuecomment-7641359572
- Task record: `~/workspace/ai-browser-split/stream-pr5/RECORD.md`
