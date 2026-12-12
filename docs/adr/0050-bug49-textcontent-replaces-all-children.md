# ADR-0050: textContent assignment replaces all children (issue #49)

- Status: Accepted (implementation complete, 2026-12-12)
- Date: 2026-12-12
- Deciders: Rizky, Muse (Dot static audit of main `1c16052`)
- Related: issue #49; ADR-0044 (title cache), ADR-0047
  (nodeValue title sync)

## Context

Dot's static audit found `Document::set_text_content` retained
every non-text child: assigning `box.textContent = 'Fresh'` on
`<div>Lead<span>Old</span></div>` left the span in the DOM
(`"Old Fresh"`), and removed text children kept their parent
link, so saved references still reported `isConnected`.

## Decision

- `set_text_content` detaches ALL children via the existing
  `detach_all_children` (parent links cleared), then appends
  the single new text node. Title-cache sync for the current
  `<title>` element is preserved.
- The JS setter's same-value no-op applies only when children
  already are plain text (`is_plain_text_content`); nested
  element children are replaced even when the assigned text
  equals the current inner text. The current `<title>` may
  hold parsed text only in the cache, so text-only children
  (`has_no_element_children`) suffice there.
- Legacy `setText` shares the helper and gets the same
  spec-consistent replace-all semantics; no caller relied on
  retention.

## Tests

- `textcontent_assignment_with_nested_element_replaces_all_children`
  and `textcontent_same_text_with_nested_element_still_replaces_children`
  (both fail pre-fix). Workspace 179 → 181 tests, 0 warnings;
  redteam suite unchanged.
