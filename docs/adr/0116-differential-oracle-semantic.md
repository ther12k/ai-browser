# ADR-0116: Differential oracle C3 — semantic projection

**Status:** Accepted
**Refs:** #154 (first C3 slice; the issue stays open
for network/security differential)

## Context

The Chromium oracle (ADR-0071) compared only layout
geometry for the registered fixtures: border boxes
within the unchanged 2px threshold, empty allowlist,
fail-closed SKIPPED locally and required in CI. Golden
baselines prove we did not drift from ourselves;
geometry proves layout against a real engine. Neither
proved that the semantic projection an agent acts on —
role, accessible name, value, checked/disabled/
readonly/interactive state — agrees with Chromium for
the same elements. Issue #154 (C3) asks for semantic,
network, visual, and security differential; visual
geometry already exists, so this slice adds semantic.

## Decision

- The existing probe (injected into the temporary
  Chromium copy only) also reports, per `data-oracle`
  element: normalized role class, accessible name,
  `aria-label`/`aria-labelledby` presence, value,
  value presence, checked, disabled, readonly, and
  interactive. The
  fields are required in the probe JSON: a probe that
  stops reporting semantics is a malformed-probe
  error, never a silent geometry-only pass.
- Role class is a normalized taxonomy both sides map
  into (`button`, `link`, `textbox`, `password`,
  `checkbox`, `radio`, `select`, `textarea`,
  `heading1..6`, `navigation`, `dialog`, `image`,
  `canvas`, `generic`). Ours maps `SemanticRole`
  (`Text`/`GenericInteractive`/`Document`/none become
  `generic`); Chromium maps explicit `role` first
  (unknown explicit roles stay their token, so they
  mismatch as a real difference), else tag/type. This
  is a classification comparison, not a verbatim
  Chromium accessibility-tree dump.
- Accessible name is compared exactly
  (whitespace-collapsed, never substring) only for
  nameable role classes or elements with `aria-label`
  or `aria-labelledby`; both label-attribute flags are
  themselves equality-checked.
  A generic element's name is prohibited in Chromium
  but is descendant text in our snapshot; comparing it
  would gate on taxonomy, not behavior. The probe name
  is a DOM-derived accessible-name subset
  (labelledby/label/associated label/alt/value/text),
  not Chromium's computed accessible name: e.g.
  aria-hidden descendants are not excluded, so a shared
  mistake there would not be caught by this gate.
- Value is compared exactly for textbox/textarea/
  select, with value presence compared for every
  value-carrying class. Password is compared by
  presence only, and suppression keys on the native
  control type (`input type=password`) on both
  producers, independent of the projected role, so an
  explicit role cannot reclassify a credential into a
  value-carrying class: the probe reduces it in the
  page before serialization and our dump reduces it
  at the source, so a credential value never enters
  probe JSON, the scorecard, or a CI log; a
  projection carrying one is rejected outright.
- Checked/disabled/readonly/interactive are compared
  exactly, including effective disabled inherited
  from a disabled fieldset (first-legend exception),
  covered by the fieldset pair in the `form_controls`
  oracle copy. Set
  equality by oracle id holds on both sides, as with
  geometry.
- Scorecard: per-fixture `semantic_elements`,
  `semantic_mismatch_count`, and bounded mismatch
  entries; the summary carries the total. Mismatch
  diagnostics carry oracle id + field, enum/bool
  values verbatim, and name/value only as length +
  FNV-1a hash — no raw page text in the scorecard or
  CI log, as before; the hash is a diagnostic aid,
  not a confidentiality boundary, and stays
  synthetic-fixture-only. Any semantic mismatch fails the
  fixture verdict even when geometry agrees.
- Mutation tests prove each compared field, broken
  one at a time, is detected, including a
  substring-similar name failing exact match.

## Boundaries

- Geometry threshold (2px), the empty allowlist, the
  fixture registry, and SKIPPED/required behavior are
  unchanged. No threshold loosening.
- Synthetic fixtures only; no real accounts, no live
  shell wiring claim. G-REAL HOLD unchanged.
- Network and security differential are not claimed
  by this slice; #154 stays open for them.
- Invariants (PolicyEngine, NonceFramer,
  TaintFilterConfig, DomEpoch) are untouched; this is
  test-harness code only.
