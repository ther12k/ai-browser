# ADR-0062: Removal clears focus; reinsertion does not restore it (issue #48)

- Status: Accepted (implementation complete, 2026-12-12)
- Date: 2026-12-12
- Deciders: Rizky, Muse (Dot static audit of main `1c16052`)
- Related: issue #48

## Context

Removal cleared the parent link but not `focused`;
`active_element` merely hid the stale flag while detached,
so reinserting a removed focused element (or its ancestor)
made it active again without a focus call.

## Decision

- `clear_focus_in_subtree` (arena-bounded) runs whenever a
  subtree leaves the connected tree: `remove_node`,
  `detach_all_children` (replaceChildren/textContent), and
  connected→detached moves via `append_child` /
  `insert_before`. Connected-to-connected moves keep focus.

## Tests

- Tier 1 `removing_focused_element_clears_focus_before_reinsertion`
  (connected move keeps, ancestor removal + reinsertion
  clears, direct removal clears; fails pre-fix). Workspace
  198 → 199 tests, 0 warnings.
