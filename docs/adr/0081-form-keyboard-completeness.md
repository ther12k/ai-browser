# ADR-0081: Form + keyboard completeness

Status: accepted (Gemini Neon 93/100 next slice, closes #104)
Date: 2026-12-13

## Context

Checkbox/radio/select roles, click toggling, and the
`SelectOption` action existed, but the agent had no
keyboard at all, select value/label were not derived
from options (initial value empty, paint showed the raw
value, option text double-painted, disabled options
selectable), checkbox/radio toggles fired no
`input`/`change`, and form GET omitted `<select>` while
including unchecked checkbox/radio. Gemini's slice:
checkbox/radio/select minimal end-to-end, deterministic
Tab/Shift+Tab/Enter/Escape, content-box raster, corpus.

## Decision

1. **`AgentAction::PressKey { key }`** with
   `KeyboardKey::{Tab, ShiftTab, Enter, Escape}` and a
   `press_key` tool (`tab|shift_tab|enter|escape`). No
   node id is carried: the focused node at the observed
   epoch pair is the target, policy binds it before IPC,
   the renderer re-checks after keydown handlers.
   Arbitrary keys/text stay out of contract; typing is
   `TypeText`.
2. **Policy.** Focused password hard-denies every key
   (`PasswordFieldForbidden` in policy,
   `SensitiveFieldBlocked` in the renderer — defense in
   depth). Enter on a text input requires confirmation
   (`RiskReason::FormSubmission`); Enter on a button
   also confirms as form submission (the snapshot
   cannot distinguish submit from plain buttons, so a
   neutrally labelled submit control never auto-allows)
   plus high-impact labels; Enter on links checks
   high-impact labels and forbidden-scheme/restricted-
   origin, and cross-origin links confirm. Disabled/
   non-actionable/fully-occluded focused nodes hard-
   deny Enter; partial occlusion confirms. The renderer
   binds Enter to the complete observed activation
   identity (tag/role, accessible name, href/type/name/
   value/checked/disabled, submit overrides, enclosing
   form identity/action/method and its submittable-field
   fingerprint plus the exact submitted data set from
   the one shared `dom_css::form_data_entries`
   collector that GET submission also serializes) and
   re-checks it after keydown and
   again before any navigation, so handlers cannot
   retarget the approval. Tab/Shift+Tab/Escape
   auto-allow off password.
3. **Deterministic keyboard.** `keydown` fires first
   (inline `onkeydown`, then bubbling listeners with
   `key`/`shiftKey`); `preventDefault()` cancels the
   default. Tab/Shift+Tab walk sequential focus order
   (positive `tabindex` first, then document order;
   radio group = one stop, checked wins; disabled,
   hidden, clipped/occluded, negative-tabindex, and
   password stops excluded; offscreen stops revealed),
   wrapping at both ends. Escape closes the focused
   node's open `<dialog>` ancestor (else last open
   dialog) and blurs. Enter clicks button/link/
   checkbox/radio, submits from text input/submit
   control, inserts a newline in textarea, and on
   select advances to the next enabled option
   (wrapping) — the deterministic minimal substitute
   for a native dropdown, which does not exist here.
4. **Select model.** `Document::select_options/value/
   label`: value = stored live value naming an enabled
   option, else selected enabled option, else first
   enabled option, else empty; disabled includes
   disabled `<optgroup>`. Snapshot `raw_value` and
   paint use value/label respectively; option/optgroup
   never paint as boxes; `SelectOption` refuses
   disabled options (`InvalidOption`); JS
   `element.value` agrees. Intrinsic size: checkbox/
   radio 16x16, select = longest option label + arrow.
5. **Form events + GET.** Checkbox/radio checked
   changes (click or Enter, not when prevented) fire
   `input` then `change`; select Enter does the same.
   GET query includes select, excludes unchecked
   checkbox/radio, still excludes password/disabled.
6. **Content-box raster.** Checked marker and select
   arrow paint inside the content box; the raster
   clipping test gains a select-label case asserted on
   all four sides of the padding ring.

## Consequences

- Corpus gains `form-keyboard` (23 steps: Tab order,
  Enter toggle, disabled-option refusal, select_option,
  Shift+Tab, Escape blur, submit): 9/9 fixtures,
  75/75 steps, score 100, layout-box accuracy 100%.
- Residuals: no arbitrary keys, no Space activation,
  no native dropdown UI (Enter advances), focus-order
  radio grouping is by `name` only (click grouping
  also scopes by form/tree), option text suppression
  surfaces as `hidden_text_suppressed` taint.
- Tests 611 -> 614.
