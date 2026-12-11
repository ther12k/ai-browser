# ADR-0038: Parent-first style resolution and statement-form at-rule handling (PR #5 review 1/3)

- Status: Accepted (implementation complete, Dot Review 1/3 78/100, 2026-12-11)
- Date: 2026-12-11
- Deciders: Rizky, Muse (Dot review; Gemini not involved — review-loop fix)
- Related: PR #5 (Tasks 16–18) / Dot Review 1/3, comment https://github.com/ther12k/ai-browser/pull/5#issuecomment-7622503022

## Context

Dot's Review 1/3 on PR #5 (78/100, merge held) found two correctness bugs
in the Task 16 stylesheet pipeline, both about order assumptions that
dynamic DOM operations break:

- P1: `SemanticExtractor::layout_document` resolved styles by iterating
  `doc.nodes` in arena order, with the comment that parents are always
  appended before their children. `Document::append_child` is a move: it
  can reparent an older node under a later-allocated parent, so the child
  was resolved before its new parent and got defaults instead of inheriting
  from it.
- P2: `Stylesheet::parse_all` read up to the first `{` and treated
  everything before it as the selector. An unsupported semicolon-terminated
  at-rule (`@charset "utf-8";`, `@import "...";`) before a normal selector
  glued onto that selector, and the `@` check then discarded the whole
  combined block, losing a valid rule.

## Decision

- P1: styles are resolved in connected-tree parent-first order. A new
  private helper `resolve_node_style` resolves one node against its
  parent's already-resolved style; `layout_document` walks the connected
  tree from `doc.root` (a parent is always resolved before its children),
  then resolves any node unreachable from the root (detached/orphaned) in
  arena order, reusing whatever parent resolution is available. The
  resolved vector stays indexed by `DomNodeId`, so all later pipeline
  stages are unchanged. A final fallback (unreachable in practice) keeps
  the conversion panic-free.
- P2: `parse_all` consumes unsupported statement-form at-rules separately
  before looking for `{`. A new helper `first_unquoted_terminator` finds
  the first `;` or `{` outside single/double quotes (backslash-aware); if
  the at-rule prelude ends at `;` first, the parser skips past it and keeps
  parsing. A prelude ending at `{` first is block-form (e.g. `@media
  { ... }`) and is still skipped whole by the existing brace-matching code.

## Consequences

Good: reparented nodes now inherit from their new parent; stylesheets
starting with `@charset` / `@import` no longer lose the rules after them.
Test impact: 3 new Tier 1 layout tests (P1 reparenting regression; P2
`Stylesheet::parse` unit test covering `@charset`, `@import`, quoted `;`
in the prelude, and block-form `@media`; P2 end-to-end test through
`layout_document`), workspace 69 -> 72, 0 warnings. Each new test was
verified to fail on the pre-fix code (stash check) and pass after.
Security/isolation: redteam sha256 unchanged, PolicyEngine / NonceFramer /
TaintFilterConfig / DomEpoch untouched, js_runtime only in tab_renderer,
no blanket `#[allow]`.

## Alternatives considered

- P1: keep arena order and re-sort nodes on every reparent: rejected —
  sorting on mutation spreads the invariant across `dom_css` instead of
  fixing the consumer that assumed it.
- P1: resolve styles lazily on demand with memoisation: rejected — more
  machinery for the same result; the tree walk is one pass and total.
- P2: cut at the first `;` before `{` without quote tracking: rejected —
  a quoted `;` in the prelude (e.g. `@charset "a;b";`) would cut the
  at-rule early and lose the following rule the same way as the bug.

## References

- PR #5: https://github.com/ther12k/ai-browser/pull/5
- Dot Review 1/3: https://github.com/ther12k/ai-browser/pull/5#issuecomment-7622503022
- Task record: `~/workspace/ai-browser-split/stream-c-fix1/RECORD.md`
