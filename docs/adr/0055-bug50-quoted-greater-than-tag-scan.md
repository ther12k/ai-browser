# ADR-0055: Scan tag end outside quoted attribute values (issue #50)

- Status: Accepted (implementation complete, 2026-12-12)
- Date: 2026-12-12
- Deciders: Rizky, Muse (Dot static audit of main `1c16052`)
- Related: issue #50

## Context

`parse_simple_html` found a start tag's end with a plain
`find('>')`, so `<div title="2 > 1" id="result">` truncated
inside the quoted value and lost the following `id`.

## Decision

- New `find_tag_end` scans for `>` outside single/double
  quoted attribute values. Comments, declarations,
  processing instructions, and closing tags keep the plain
  first-`>` scan (a quote inside a comment must not swallow
  the document).
- PR #67 review P2: a quote only opens quote mode at the
  start of an attribute value (previous non-whitespace byte
  is `=`); an apostrophe inside an unquoted value
  (`title=O'Reilly`) stays part of the value.

## Tests

- Tier 1 `quoted_greater_than_in_attribute_does_not_truncate_tag`
  (both quote styles + following attribute; fails pre-fix).
  Workspace 191 → 192 tests, 0 warnings.
