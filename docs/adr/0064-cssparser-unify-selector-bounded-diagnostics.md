# ADR-0064: Adopt cssparser, unify selector grammar in dom_css, bounded CssDiagnostics (PR #72)

- Status: Accepted (implementation complete locally, 2026-12-12)
- Date: 2026-12-12
- Deciders: Rizky, Muse (Gemini Neon sequence for PR #72)
- Related: PR #72 (branch `redesign/cssparser-diagnostics`), ADR-0063

## Context

After PR #71, `dom_css` owned CSS, but the stylesheet parser
was still a hand-written scanner (`rest.find('{')`,
brace counting, comment stripping) — the class of bug that
kept recurring (quoted `;`/`{` in at-rule preludes, comments
inside declarations, escapes). Unsupported CSS vanished
silently, so layout deltas against real pages were
undebuggable, and the selector grammar stopped at a single
tag/class/id with 1/10/100 specificity weights that break
for compound selectors.

## Decision

- **Adopt Servo `cssparser` 0.38** (MPL-2.0) as a dependency
  of `crates/dom_css` only. It owns tokenization, qualified
  rules, at-rules, and declaration lists (CSS Syntax L3
  error recovery: invalid rule/declaration skipped, parsing
  continues). We keep our own selectors, declaration-value
  validation (`parse_length`/`parse_color`/…), and cascade —
  no Stylo, no `selectors` crate in this PR.
- **One selector grammar** (`dom_css::selector::CssSelector`)
  for `querySelector`/`matches`/`closest` and the cascade,
  extended with compounds (`tag.class`, `tag#id`, `.a.b`)
  and CSS escape decoding. Specificity is the lexicographic
  tuple `(ids, classes, tags)`, replacing 1/10/100 (same
  ordering for the old grammar; eleven classes no longer
  beat one id). Combinators (descendant/child) and
  pseudo-classes remain unsupported and parse to `None`,
  except `:link` (matches `<a href>`) and `:visited`
  (recognised, never matches — visited state must not leak
  into the snapshot), so example.com's
  `a:link, a:visited` rule styles links with zero
  diagnostics (mailbox prep-spec review refinement).
  Revisit combinators when a real page needs them for the
  snapshot, with cascade tests first.
- **Selector-list deviation (deliberate):** CSS L3 drops a
  whole rule when one selector in the list is invalid
  (`a:link, a { … }`). We skip only the invalid selector
  and keep valid siblings, recording an `InvalidSelector`
  diagnostic. For an agent snapshot, keeping the `a` rule
  is worth more than spec-pure all-or-nothing.
- **`!important`** is parsed and cascaded in four tiers:
  normal stylesheet < normal inline < important stylesheet
  < important inline.
- **Bounded `CssDiagnostics`** (`dom_css::diagnostics`):
  non-fatal telemetry per `DomEpoch`, reset on epoch change,
  at most 256 unique `(kind, key)` entries, keys capped at
  64 bytes (property/at-rule/selector-head names only, never
  raw page content), duplicates bump a counter, overflow
  bumps `dropped` and sets the truncated flag. Kinds:
  `UnsupportedProperty`, `UnsupportedAtRule`,
  `InvalidSelector`, `InvalidDeclaration`,
  `UnsupportedMediaQuery`, `Truncated`. It does not enter
  IPC or the semantic snapshot; exposing it to the agent is
  a separate policy decision. `assert_no_diagnostics()` is
  the strict CI gate for our own fixtures (golden fixtures
  in PR #73 must be diagnostic-free).
- **At-rules:** `@media` width queries are evaluated
  (`(max-width: Npx)` / `(min-width: Npx)`, `and`
  conjunctions, comma alternatives, `screen`/`all` match,
  `print`/`speech` never, unknown feature/type never
  matches + diagnostic) against an explicit `viewport_width`
  parameter to `cascaded_style` — never a global. `@charset`
  is silently ignored (net owns charset). Everything else
  (`@import`, `@font-face`, `@keyframes`, unknown) is
  skipped whole + `UnsupportedAtRule`; `@import` is never
  fetched (network stays in net + policy).
- **Feature scope (example.com-driven):** `margin: … auto`
  and per-side margin/padding, `max-width`/`min-width`,
  `em` (own font size; parent's for `font-size` itself) and
  `rem` (16px root) resolved in `resolve_style`,
  `border-radius` parsed/cascaded (paint consumes it in
  PR #73).
- **Hostile-input caps:** stylesheet ≤ 2 MiB (rejected
  whole, never prefix-parsed — a prefix could silently
  change the cascade), aggregate ≤ 8 MiB, ≤ 10,000 rules,
  ≤ 512 declarations per rule, `@media` nesting ≤ 8. Every
  cap records `Truncated` and parsing continues where safe.

## Licensing

`cssparser` and `cssparser-macros`/`dtoa-short` are MPL-2.0
(file-level copyleft; we do not modify their sources, and
ordinary dependency use is fine). Transitives checked via
`cargo tree -p dom_css`: `dtoa`/`itoa`/`smallvec`
MIT OR Apache-2.0, `phf` MIT. Recorded in
`THIRD_PARTY_NOTICES`. html5ever (PR #71) remains
MIT/Apache-2.0 separately.

## Consequences

- Brace-in-string, comment-in-declaration, escaped ident,
  and unclosed-block cases now behave per CSS Syntax L3;
  the scanner bug class is closed, with Tier 1 tests for
  each.
- Cascade behaviour changes are deliberate and tested:
  compound selectors match, tuple specificity, `!important`
  tiers, `@media` rules apply per viewport, selector-list
  siblings survive. One existing layout test that encoded
  "@media skipped whole" was updated to the new semantics.
- Stylo/`selectors` evaluation is deferred; trigger to
  revisit: combinator/pseudo-class support becoming
  necessary for snapshot fidelity on real pages, weighed
  against MPL + version-conflict cost.
