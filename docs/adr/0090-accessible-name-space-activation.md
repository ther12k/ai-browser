# ADR-0090: Accessible-name parity + Space activation

Status: accepted (Gemini Neon final #112-120 96/100 next slice 2, closes #125)
Date: 2026-12-14

## Context

The semantic snapshot named elements by a local
`aria-label > placeholder > alt > inner_text` formula,
while the renderer's activation identity used
`aria-label > inner_text`. A control named by its
`<label>` or `aria-labelledby` therefore showed one
name to the agent and bound approval to another, and
placeholder-named fields diverged the same way.
Keyboard support (ADR-0081) had Tab/Shift+Tab/Enter/
Escape only: no Space activation, the standard key
for buttons, checkboxes, and radios; on a select,
Space cycling is this tool's deterministic substitute
for a native dropdown, not native select parity.

## Decision

1. **One accessible name.** `Document::accessible_name`
   in `dom_css` is the only computation; layout's
   snapshot name and the renderer's activation
   identity both call it, so parity holds by
   construction. Bounded simplified accName:
   `aria-labelledby` (max 16 connected refs, no
   recursion into a ref's own labelledby, self-refs
   skipped) > non-empty `aria-label` > associated
   `<label for>` / wrapping `<label>` for labelable
   controls (nested control subtrees excluded, so a
   wrapped select's options never pollute the name)
   > `alt` (img, input[type=image]) > `value`
   (input submit/reset/button) > descendant text
   (never for input/select/textarea, whose text is
   value/options) > `placeholder` > `title`.
   Whitespace collapses.
2. **Space key.** `KeyboardKey::Space` joins the
   deterministic key set (`press_key` tool and corpus
   spelling `space`, DOM `key` is `" "`). Space
   activates a focused button/checkbox/radio through
   the exact Enter path — same policy confirmation
   (button confirms as form submission, high-impact
   labels, form/link destination gates), same
   observed-identity and link-rewrite rechecks after
   keydown/click/submit handlers, same explicit
   navigation-failure outcome (ADR-0089). Space on a
   focused select advances to the next enabled option
   (wrapping, disabled/optgroup-disabled skipped),
   firing `input` then `change`, like Enter and
   `SelectOption`.
3. **Explicit refusals, zero policy regression.**
   Space never inserts text: on text input/textarea
   it hard-denies in policy (`NonActionableTarget`)
   and refuses in the renderer, so it cannot bypass
   `TypeText` policy. Space does not activate links
   (browser parity) and denies on generic/other
   roles instead of faking success. Focused password
   still hard-denies every key. Disabled /
   non-actionable / fully-occluded targets hard-deny;
   partial occlusion confirms — identical to Enter.

## Consequences

- Corpus gains `accessible-space` (17 fixtures):
  label/aria-labelledby names observed, Space toggle,
  Space select advance skipping a disabled option,
  Space on text policy-denied, Space submit confirmed.
- Residuals: no arbitrary keys, no native dropdown
  UI (Enter/Space advance deterministically), no
  `aria-describedby`, accName is the bounded subset
  above (no embedded-control name-from-content).
