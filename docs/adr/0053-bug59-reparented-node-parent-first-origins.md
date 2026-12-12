# ADR-0053: Absolute layout origins computed parent-first (issue #59)

- Status: Accepted (implementation complete, 2026-12-12)
- Date: 2026-12-12
- Deciders: Rizky, Muse (Dot static audit of main `46af1c7`)
- Related: issue #59

## Context

`layout_document` in `crates/layout/src/semantic_extractor.rs`
converted taffy parent-relative layouts to absolute boxes
iterating `doc.nodes` in arena order. Arena order is not
parent-first: an older node reparented under a later-created
container precedes its parent in the arena, read the parent's
still-zero absolute origin, and rendered at wrong coordinates.
Style resolution already fixed the same trap for inheritance
(PR #5 P1); origin accumulation was missed.

## Decision

- Compute absolute origins in a connected-tree parent-first
  walk from `doc.root` (same pattern as style resolution),
  then emit boxes in arena order reading the precomputed
  origins, preserving `LayoutBoxId == arena index`.
- Orphaned arena nodes (detached, unreachable) keep zero
  origin and zero-size boxes, as before.

## Tests

- Tier 1 `reparented_older_text_node_into_newer_container_uses_parent_origin`
  (fails pre-fix: text y=0, container y=200). Workspace
  189 → 190 tests, 0 warnings; redteam suite unchanged.
