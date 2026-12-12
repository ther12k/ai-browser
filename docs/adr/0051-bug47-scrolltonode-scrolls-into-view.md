# ADR-0051: ScrollToNode scrolls into view without focus (issue #47)

- Status: Accepted (implementation complete, 2026-12-12)
- Date: 2026-12-12
- Deciders: Rizky, Muse (Dot static audit of main `1c16052`)
- Related: issue #47

## Context

`execute_action` in tab_renderer mapped
`AgentAction::ScrollToNode` to a synthetic Focus event; only
`ScrollBy` adjusted `scroll_offset`. A successful
scroll-to-node could leave the target off screen and change
focus instead.

## Decision

- ScrollToNode early-returns like ScrollBy: minimal
  `scroll_offset` change computed from the target's
  document-space border box (align start when the box is
  larger than the viewport on that axis; clamp >= 0), then
  relayout/commit so the epoch advances and the shell
  repaints. No synthetic event, `focused_node: None`.
- A target with no layout box (e.g. `display:none`) reports
  `NodeNotFound`; the password-field block is preserved.

## Tests

- Tier 3 `scroll_to_node_below_viewport_brings_target_into_view_without_focus`
  (fails pre-fix: offset stays `(0,0)`). Workspace 181 → 182
  tests, 0 warnings; redteam suite unchanged.
