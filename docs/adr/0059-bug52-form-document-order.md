# ADR-0059: GET form fields serialize in document order (issue #52)

- Status: Accepted (implementation complete, 2026-12-12)
- Date: 2026-12-12
- Deciders: Rizky, Muse (Dot static audit of main `1c16052`)
- Related: issue #52

## Context

`form_query_string` promised document order but walked
breadth-first, so a nested earlier field serialized after a
later direct field — wrong for repeated field names.

## Decision

- Depth-first pre-order stack (children pushed reversed),
  arena-bounded so a corrupted cycle terminates. Password
  exclusion and encoding unchanged.

## Tests

- Tier 1 `submit_serializes_nested_fields_in_document_order`
  (same-name nested-first vs direct-second; fails pre-fix).
  Workspace 195 → 196 tests, 0 warnings.
