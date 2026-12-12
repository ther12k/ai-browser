# ADR-0063: Adopt html5ever TreeSink parser; unify CSS ownership in dom_css (PR #71)

- Status: Accepted (implementation complete locally, 2026-12-12; not yet pushed)
- Date: 2026-12-12
- Deciders: Rizky, Muse (Gemini Neon sequence for PR #71)
- Related: PR #71 (branch `redesign/html5ever-dom-css`)

## Context

Two structural debts had accumulated around the DOM:

1. **Hand-written HTML parser.** `Document::parse_simple_html`
   was a ~350-line hand tokenizer/tree-builder inside a
   3,238-line `dom_css/src/lib.rs`. Every HTML quirk (quoted
   `>` in attributes #50, character references #64, raw-text
   script/style, …) was a bespoke fix, and spec behaviors —
   implicit `html`/`head`/`body`, foster parenting, adoption
   agency, implied end tags, the full named-character-reference
   table — were missing or approximated. Pages that rely on
   them parsed into a tree no real browser would produce,
   which matters for a browser whose semantic snapshot must
   match what a human sees.
2. **Split CSS ownership.** The stylesheet/inline-style parser
   lived in `layout::style_parser`, while `dom_css` had its
   own private `SimpleSelector` for
   `querySelector`/`matches`/`closest` and `layout` had a
   second, slightly different `CssSelector` grammar for the
   cascade (they disagreed on `_` in tag names, digit-led
   tags, and punctuation in id/class names).

## Decision

- **Split `dom_css/src/lib.rs`** into modules: `arena`
  (node types, `Document`, mutation), `traversal` (queries,
  head/body/title, `inner_text`), `element` (class/attr/
  dataset/focus/value), `html_parser`, `selector`,
  `semantic` (role inference), `tests`. Verbatim moves;
  public API unchanged.
- **Move `style_parser` from `layout` to `dom_css`**
  (inline style, stylesheet cascade, resolved style, and
  the `Rgba` color type). `layout::style_parser` re-exports
  it and keeps only the taffy adapter (`to_taffy_style`);
  `layout::taint_filter` re-exports `dom_css::Rgba`
  (`TaintFilterConfig` itself untouched). CSS ownership is
  now in the crate named for it.
- **Unify selectors** into one type,
  `dom_css::selector::CssSelector`, with one grammar
  (simple name = ASCII alphanumeric/`-`/`_`; tag lowercased,
  matched case-insensitively; complex selectors parse to
  `None`), shared by `querySelector`/`matches`/`closest`
  and the stylesheet cascade. Deliberate tightening versus
  the old `dom_css` grammar: id/class names with other
  punctuation (e.g. `#a$b`) no longer parse, matching the
  old stylesheet grammar and valid CSS idents.
- **Replace the hand parser with html5ever 0.40**
  (Servo's WHATWG parser, MIT OR Apache-2.0; dependency of
  `dom_css` only) driving an `ArenaSink` `TreeSink` that
  writes directly into the existing `Document` arena.
  `Document::parse_simple_html` keeps its signature;
  `DomNodeId`/`AgentNodeId` allocation, agent ref tables,
  form-control state, and taint-relevant structure are
  preserved. Arena-mapping choices:
  - text buffered per insertion target, materialized
    trimmed, whitespace-only chunks dropped — the old
    behavior `inner_text`/`textContent` joining assumes;
    adjacent runs (entities/comments) merge before trimming;
  - `script`/`style` bodies collected trimmed into
    `scripts`/`stylesheets`, `title` text into
    `Document::title`; none become DOM text nodes;
  - comments/PI/doctype produce no visible nodes;
  - `template` children go to detached template contents
    (inert; scripts not collected);
  - scripting disabled for tree construction, so
    `noscript` contents parse as DOM (old behavior);
  - foreign (SVG/MathML) element names keep spec case;
    namespaced attributes keep their prefix.
- **Hostile-input caps** (documented constants, iterative
  walks, no panics): attached depth `MAX_HTML_DEPTH` = 512,
  attached nodes `MAX_HTML_ATTACHED_NODES` = 200,000, arena
  allocation `MAX_HTML_ARENA_NODES` = 250,000. Input is fed
  in chunks and feeding stops once a cap is exceeded by a
  margin, so html5ever's O(depth) scope checks cannot be
  made quadratic by hostile nesting; the remainder of such
  a document is truncated.

## Alternatives considered

- **Keep extending the hand parser.** Rejected: each spec
  quirk is another bespoke fix (the #50/#64 pattern), and
  tree-construction recovery (foster parenting, adoption
  agency) is exactly the part that is hardest to get right
  incrementally — and most security-relevant, since a tree
  that differs from a real browser's is a snapshot-honesty
  risk.
- **html5ever's `RcDom` + convert to the arena.** Rejected:
  a second DOM representation to walk and convert, with
  `AgentNodeId` assignment and text trimming applied in a
  separate pass; writing the `TreeSink` directly into the
  arena keeps one representation and preserves allocation
  order.
- **`scraper` / `kuchiki` / `lol-html`.** Rejected: they
  wrap html5ever with their own DOM or streaming model;
  the arena `TreeSink` is the integration point we need,
  without the extra abstraction.
- **Keep CSS in `layout`, unify only the selector type.**
  Rejected: the cascade interprets the same `<style>` bodies
  `dom_css` collects, and `Rgba`/resolved style are DOM-side
  values; `layout` should consume computed style, not own
  CSS parsing. The taffy mapping stays in `layout` because
  taffy is a layout-engine dependency.

## Consequences

- Parsed trees now match spec tree construction: implicit
  `html`/`head`/`body` always exist, misnested markup
  recovers like a browser, entities use the full WHATWG
  table. Two existing tests encoded hand-parser structure
  and were adapted with intent unchanged (layout moved-text
  lookup by arena id; js `getElementsByTagName('*')` count
  7 → 8 for the implicit `head`).
- New dependency surface: html5ever + markup5ever and their
  transitive crates, confined to `dom_css`. License
  MIT OR Apache-2.0, same as the workspace.
- Documents past the hostile-input caps are truncated
  rather than fully parsed; caps are generous versus real
  pages (512 depth matches browser nesting limits).
- `querySelector('#a$b')`-style punctuation id/class
  selectors no longer parse (see Decision).
- Migration: no caller changes were required beyond the
  two test adaptations; `layout::style_parser::...` and
  `layout::taint_filter::Rgba` paths keep working via
  re-exports. New code should use `dom_css::style_parser`
  / `dom_css::CssSelector` / `dom_css::Rgba` directly.

## Tests

- Tier 1 (new, `crates/dom_css/src/tests.rs`): implicit
  structure (fragment + head content), void elements,
  named/numeric/`nbsp` entities, malformed-nesting
  recovery, duplicate attributes, unclosed tags at EOF,
  foster parenting, inert template contents, and
  hostile-input caps (100k-deep nesting, 400k-sibling
  flood) — 11 tests, `<subject>_<scenario>_<expected>`.
- Workspace 223 → 234 tests, 0 warnings;
  `cargo check/test/build --workspace` exit 0.
  `redteam_security.rs` unchanged (sha256
  `e042d7a4…272`).

## References

- html5ever: https://github.com/servo/html5ever (0.40.1)
- WHATWG HTML tree construction:
  https://html.spec.whatwg.org/multipage/parsing.html
