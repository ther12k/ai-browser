# ADR-0073: Form controls end-to-end

Status: accepted (step 4 of the Gemini sequence, PR #89 scope)
Date: 2026-12-13

## Context

`button`, text-like `input`, `textarea`, and `a[href]`
were only partially browser-like. Unstyled controls had
no deterministic UA box, several controls fell back to a
legacy fixed size, disabled state did not propagate from
`fieldset`, readonly fields could be typed into, focus
paint and caret behavior were incomplete, and dispatch
did not consistently run blur/focus/change or the submit
button default action. The agent loop therefore could
observe a control without a reliable guarantee that the
same control would size, paint, accept or refuse an
action, mutate through Boa, advance `DomEpoch`, relayout
without losing scroll, and produce a matching
`VerifiedFrame`.

This step is deliberately narrow. It completes those
four control families end to end and does not redesign
the existing `select`, checkbox, or radio behavior.

## Decision

1. **A narrow UA form-control tier lives in `dom_css`.**
   `apply_ua_form_control_style` runs before author
   cascade for `button`, `textarea`, and `input` except
   `hidden`, `checkbox`, and `radio`. It supplies
   deterministic padding, a 1px border, the previous
   default control border color, the previous corner
   radii (button 4px, input/textarea 2px),
   `box-sizing: border-box`, and a 13.333334px font.
   Author declarations, including per-side padding and
   `border: none`, override it. No UA margin is added.
   `hidden` continues to win over author display through
   the existing cascade rules.

2. **Intrinsic sizing is deterministic and uses the
   existing text estimator.** Character width is
   `0.55em`; line height is the computed font size times
   the computed line-height multiplier, defaulting to
   1.25. Text inputs use `size` (default 20, clamped to
   1..=200); textareas use `cols` (default 20, clamped
   to 1..=200) and `rows` (default 2, clamped to
   1..=100); submit/button inputs use their label, with
   `Submit` as the default submit label. Inline buttons
   and links shrink-wrap their text; an empty inline
   button has zero content width and one line of height;
   a block button still fills its container. The
   intrinsic content size is translated through the
   active box-sizing mode so the resulting border box is
   the same in `content-box` and `border-box`. Author
   width/height win per axis and min/max constraints
   still apply. Checkbox, radio, and select retain the
   legacy empty-leaf `120x36` behavior; an empty link is
   honestly zero-area. Percentage padding cannot be
   resolved before layout and contributes zero to the
   intrinsic formula.

3. **Disabled and readonly are document semantics, not
   paint-only flags.** `Document::is_disabled` covers a
   control's own `disabled`, `aria-disabled="true"`, and
   propagation from an ancestor `fieldset[disabled]`,
   with the HTML exception for descendants of that
   fieldset's first `legend` element child. An outer
   disabled fieldset still disables a control exempted
   from an inner one. Links are not form controls, so a
   disabled fieldset does not disable a link, but a
   link's own `disabled` remains a refusal. Readonly
   applies only to `input[readonly]` and
   `textarea[readonly]`. The first connected, enabled
   element with `autofocus` starts focused after parsing;
   no synthetic focus event is fired for autofocus.

4. **Readonly crosses IPC without changing the pinned
   snapshot shape.** `SemanticNode` and
   `SemanticSnapshot` keep their exact shapes for the
   append-only redteam suite. `ObservedSnapshot` gains
   `readonly_nodes: Vec<AgentNodeId>`, populated by the
   renderer in document order. It carries agent ids only,
   never page text. Policy hard-denies `TypeText` to a
   readonly node as `PolicyViolation::ReadOnlyField` and
   hard-denies typing into a non-text control. Click and
   focus on a readonly field remain allowed. The renderer
   repeats the checks and returns the new
   `ActionError::NodeReadOnly`, so a stale or legacy path
   cannot bypass the refusal. The framer exposes only
   our own `readonly=true` metadata.

5. **Paint is stateful, clipped, and deterministic.**
   Disabled fills, borders, checked markers, and text
   are dimmed by fixed rules; readonly input/textarea
   use a distinct fill when the author did not supply a
   background. A focused, enabled control gets a 2px
   focus ring outside its border box, including when
   author CSS supplies the border and for links, without
   changing layout. Control text is clipped to the real
   content box. Focused inputs show the value tail and
   unfocused inputs show the head. Textareas preserve
   newlines, clip each line, show the last fitting lines
   when focused, and do not double-paint their text
   child. A 1px caret paints only for a focused, enabled,
   non-password text input or textarea after the existing
   taint gate passes. Passwords remain fixed eight dots
   before clipping and never paint a caret, so neither
   clipping nor caret position leaks password length.

6. **Dispatch order is fixed.** After epoch, password,
   mouse-button, and actionability re-checks in the
   renderer, an action blurs the previously focused
   control, focuses the target, runs the primary click
   or input event, runs `change` for `TypeText` and
   `SelectOption`, then performs submit or link
   navigation when applicable. `SyntheticEvent::Blur`
   and `SyntheticEvent::Change` are target-only and do
   not bubble, matching the existing non-bubbling input
   behavior. Inline handlers run before target listeners;
   handler errors remain contained as they were for
   click. `EventDispatchReport::default_prevented` lets
   the host honor `preventDefault` for both submit
   buttons and links. Submit controls are
   `input[type=submit]` and buttons whose type is absent,
   invalid, or `submit`; `button[type=button|reset]` do
   not submit. Human takeover follows the same
   blur/focus/click/submit path, while human typing into
   disabled or readonly fields is refused and Enter in a
   readonly field can still submit.

7. **The observe-act-verify loop preserves epochs and
   scroll.** A non-scroll action advances `DomEpoch`
   exactly once; navigation reports no stale focused
   node and uses the destination page epoch. Relayout
   reapplies and clamps document and container scroll.
   If a mutation pushes the focused target out of its
   clip/viewport, the renderer scrolls it back into view
   with the minimum movement; that layout-only commit may
   advance `LayoutPaintEpoch` again but never advances
   `DomEpoch` a second time. The resulting snapshot and
   `VerifiedFrame` therefore name the same post-action
   epoch pair, and the process-level test verifies the
   mutation, focus, value, provenance, and changed pixels
   through `ai_bridge` policy and gated dispatch.

8. **Refusals are complete and repeated at both
   boundaries.** Disabled, hidden, clipped, occluded,
   offscreen, stale-epoch, password, readonly-typing,
   and non-text-typing targets fail closed. The renderer
   matrix covers button, text input, textarea, and link
   across disabled, hidden, clipped, and occluded states,
   asserting the exact error, no epoch movement, and no
   focus change. Form GET serialization excludes disabled
   fields, including fieldset-disabled fields, while
   readonly fields remain successful controls; password
   fields remain excluded as before.

## Consequences

- Unstyled forms now have stable, browser-shaped boxes
  without author CSS. The reviewed golden changes are
  limited to raster hashes for `form_controls` and
  `occlusion`, caused by text moving from a fixed 6px
  inset to the real content-box inset, plus the new
  `form_controls_states` fixture covering autofocus,
  focus ring, caret, readonly, multiline textarea,
  disabled button, and link. Geometry and snapshot gates
  for existing fixtures did not drift.
- No invariant is weakened: `PolicyEngine` gains only
  hard denials, page text still reaches the LLM only
  through `TaintedText` and the nonce framer, taint
  thresholds are unchanged, stale `DomEpoch` and
  `LayoutPaintEpoch` are still refused, and
  `js_runtime` remains a production dependency of
  `tab_renderer` only. Boa receives no policy, taint, or
  epoch authority.
- Known limits are explicit. Intrinsic widths use the
  deterministic 0.55em estimator, not Chromium font
  metrics, so this ADR does not claim a ≤2px oracle for
  free-text control widths. Percentage padding is zero
  in the intrinsic formula. `font-size: inherit` on a
  control may not defeat the UA font because the existing
  parser does not treat `inherit` as a font-size value.
  `change` does not bubble. A previously focused node
  without an agent id cannot receive a synthetic blur,
  although its focused flag is cleared by the next focus
  transition.
- 24 new tests, including two append-only redteam tests
  for readonly policy denial and fieldset-disabled
  non-actionability; workspace 528 -> 558 tests.
- Fix loop 1 (Dot 84/100): precondition revalidation
  after every mutating handler stage (focus geometry +
  change/submit safety state), content-box PushClip
  around control value/button text and caret, and an
  explicit placeholder field so a cleared textarea
  never repaints its initial text.
- Fix loop 2 (Dot 89/100): lifecycle error paths commit
  the mutation epoch (focus/main dispatch failures after
  a handler mutated); human takeover click/key share the
  handler-stage revalidation and commit-on-error rules,
  with a typing role guard (text fields only, textarea
  Enter inserts a newline); diff observations carry
  `readonly=true` metadata; persisted container scroll
  offsets are clamped in the stored map on commit;
  `input[type=submit|button]` paints its label directly,
  centered under the content-box clip.
