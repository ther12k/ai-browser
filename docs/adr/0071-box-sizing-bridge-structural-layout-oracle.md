# ADR-0071: Box-sizing bridge locked + structural layout-box oracle vs Chromium

Status: accepted (step 2 of the Gemini sequence, PR #87 scope)
Date: 2026-12-13

## Context

`box-sizing` parsing (`dom_css`) and the taffy mapping
(`layout::style_parser::to_taffy_style`, ADR-0066) already
existed, but two `taffy::Style::DEFAULT` constructions
outside that mapping were unpinned, and the Chromium
"oracle" was only a non-blank screenshot of one fixture
at a hardcoded window size. Golden baselines prove we do
not drift from ourselves; they cannot prove geometry
against a real engine, and a baseline can enshrine a
deviation (the ADR-0066 `box_model` lesson).

The unpinned constructions were the anonymous line
container (manual `box_sizing = BorderBox`) and the
empty interactive leaf size override (`120x36` written
into `style.size` after `to_taffy_style`), whose
interaction with authored padding/border under
`content-box` vs `border-box` was undecided.

## Decision

1. **One element-style path.** `to_taffy_style` is the
   only way to build an element style; unit tests pin
   both box-sizing values and the initial
   (`content-box`, never taffy's `BorderBox` default).
   The anonymous line container is extracted to
   `anonymous_line_container_style`: it keeps
   `BorderBox`, which is inert only because the wrapper
   has no authored size, padding, border, or margin.
   A test pins those zero/auto fields, and a geometry
   test pins padded inline-block children inside it, so
   a future wrapper change cannot silently alter the
   children's box model.

2. **Leaf override semantics.** The `120x36` empty-leaf
   override is a CSS width/height value, not a
   border-box promise: the element's own `box-sizing`
   still applies, so initial `content-box` adds authored
   padding/border on top (`144x60` for 10px padding +
   2px border) and `border-box` keeps the border box at
   `120x36`. Both are locked by tests. Intrinsic control
   sizing replaces the numbers in a later step; this ADR
   only fixes the box-sizing meaning.

3. **Oracle identity.** Fixtures mark elements with
   `data-oracle="<id>"`. `LayoutBox` gains one narrow
   field, `oracle_id: Option<String>`, filled only from
   that attribute after sanitization (1–64 chars of
   `[a-z0-9_-]`; anything else is dropped, not
   truncated). It never enters the semantic snapshot,
   IPC, or any LLM-facing surface; matching by document
   order was rejected as fragile and silently wrong.

4. **Structural comparison, no new dependency.** The
   oracle (`diff_harness::oracle`) dumps our border
   boxes (document space, scroll 0) and runs Chromium
   `--headless=new --dump-dom` on a temporary copy of
   the fixture with an injected probe script that
   reports `getBoundingClientRect()` + `offsetWidth/
   Height` for every `[data-oracle]` element as JSON
   between unique markers. The fixture our engine
   renders is never modified and never contains the
   script. CDP/WebSocket was rejected for this step:
   new dependency and surface for a need dump-dom
   serves. Marker/JSON/duplicate/missing-element and
   offset-vs-rect disagreement are all errors.

5. **Viewport calibration.** `--window-size` is the
   browser window, not the layout viewport, under
   `--headless=new` (observed: 1280x720 window →
   1280x633 viewport, 1280x520 with a fresh profile).
   The probe reports `innerWidth/innerHeight`; the
   oracle grows the window by the shortfall and retries
   (max 3 attempts) until the viewport equals the
   fixture viewport exactly. Non-convergence is an
   oracle error, never a comparison at the wrong
   viewport. This was found by running the oracle, not
   by inspection: the fixed bottom bar was 200px off
   before calibration.

6. **Gate and scorecard.** Per-side delta
   (`x/y/width/height`) must be ≤2px for every marked
   element across 14 registered fixtures (`box_sizing`,
   `box_model`, `flex_core`, `flex_row`, `inline_block`,
   `positioning`, `stacking`, `overflow_clip`,
   `scroll_container`, `centered_card`, `form_controls`,
   plus new `box_sizing_minmax`, `box_sizing_percent`
   including a negative margin, and
   `box_sizing_flex_basis`). Fixture geometry is
   CSS-determined (explicit sizes/line-heights; text is
   filler). `text_wrap` and five other golden fixtures
   are excluded with written reasons in the registry,
   not silently. Relief exists only as an explicit
   allowlist entry `{fixture, oracle_id, max_delta_px,
   reason}`, printed as `excepted` in the scorecard; a
   stale entry (no longer needed) also fails. The
   allowlist is currently empty. CI prints one numeric
   JSON scorecard per fixture plus a summary (fixture
   count, threshold, worst-case and mean delta,
   excepted count, screenshot byte count/nonblank as
   the pixel signal; `ssim: null` — no pixel-similarity
   score is computed, the structural gate is
   authoritative) and writes `target/oracle-scorecard.json`.

7. **Fail-closed.** `AI_BROWSER_REQUIRE_CHROMIUM_ORACLE=1`
   (CI, all 14 fixtures) makes a missing/failing
   Chromium exit non-zero with the reason named. Without
   it, a missing binary is an explicit `SKIPPED` with
   `oracle: "skipped"` in the scorecard, final verdict
   `SKIPPED` and exit 3 — never a final PASS; a
   present-but-failing Chromium is an error either way.
   The golden 4px geometry tolerance is unchanged; the
   two gates have different purposes.

8. **Fixture determinism edits live in oracle copies.**
   Where marked geometry depended on font metrics or UA
   control padding, the determinism-edited copy under
   `tests/golden/fixtures/oracle/` states it explicitly
   (explicit heights, `line-height`, form controls
   `display:block` with `padding:0; border:0` — UA
   control padding/border is the form-controls step's
   subject, not this one's). The golden fixtures keep
   their original scenarios and baselines: regenerating
   a golden baseline still protects the original
   scenario, never the oracle-edited one (Dot P2 fix
   loop). Registry completeness is enforced at runtime:
   every golden fixture is registered or excluded with
   a reason, and oracle copies match the registry
   exactly. Chromium output caps are enforced while
   reading, one deadline covers exit/drain/join, and
   cleanup kills the whole process group.

## Consequences

- First real run (Chromium for Testing 160, local):
  14/14 fixtures pass, worst-case delta 0.75px
  (`positioning` shifted box y), mean delta 0.0034px,
  0 exceptions. The box-sizing fixtures agree exactly
  (0.0px), including min/max, percent, flex-basis, and
  negative margin.
- A layout change that moves a marked box more than
  2px from Chromium now fails CI with the element,
  side, and both values named, instead of passing
  against a self-baseline.
- Nothing here loosens `PolicyEngine`, `NonceFramer`,
  `TaintFilter`, `DomEpoch`/`LayoutPaintEpoch`, or the
  `js_runtime`-only-in-`tab_renderer` rule; the oracle
  lives in `diff_harness`, which stays Boa-free.
- New layout features should add marked fixture
  geometry to the registry (or a written exclusion);
  an unregistered fixture run manually under
  `REQUIRE=1` fails rather than passing by omission.
