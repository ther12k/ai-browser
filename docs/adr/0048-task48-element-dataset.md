# ADR-0048: element.dataset as a live Proxy over data-* attributes (Task 48)

- Status: Accepted (implementation complete, pending Dot review)
- Date: 2026-12-12
- Deciders: Rizky, Muse (design approved by Gemini Neon review,
  2026-12-12)
- Related: Issue #46; ADR-0034 (classList live accessor pattern)

## Context

Tasks 16–47 built out the DOM surface; `element.dataset`
(HTML `DOMStringMap`) was the next approved feature. It is the
first API that needs dynamic property names, so a plain object
with fixed methods (the `classList` shape) cannot express it:
`dataset.userId`, `'userId' in dataset`, `Object.keys(dataset)`,
and `delete dataset.userId` must all reflect the element's live
`data-*` attributes. The Gemini Neon design review approved a
full Boa Proxy with six traps and two v1 simplifications:
`el.dataset === el.dataset` identity is not required, and
Symbol properties pass through to the target.

## Decision

- `dataset` is a live read-only accessor on element handles.
  Each access builds a fresh Proxy (no identity promised, the
  `classList` pattern) whose traps close over the element id
  and read/write the live arena at trap time: `get`, `set`,
  `has`, `deleteProperty`, `ownKeys`,
  `getOwnPropertyDescriptor`.
- The proxy is constructed through the realm's intrinsic
  `Proxy` constructor, captured on the host bridge in
  `build_context` before any page script runs — never through
  `globalThis.Proxy` — so page script cannot break or hijack
  `element.dataset` by overwriting the global. The handle is
  refreshed on every context rebuild (navigation reset).
- Name conversion lives in `dom_css` helpers
  (`dataset_get` / `dataset_has` / `dataset_set` /
  `dataset_remove` / `dataset_entries` /
  `dataset_name_valid`), spec-exact: property to attribute
  prefixes `data-` and maps ASCII uppercase to `-` + lowercase;
  attribute to property drops `-` before a lowercase letter and
  uppercases it. A set name containing `-` followed by a
  lowercase letter throws `SyntaxError` (it could not
  round-trip) and mutates nothing. Values coerce with
  ToString.
- `ownKeys` returns data properties sorted by property name
  (deterministic despite the `HashMap` attribute store, the
  `attribute_names` pattern); descriptors report writable /
  enumerable / configurable, so `Object.keys` and spread see
  live values. Symbol properties pass through to the empty
  target object in every trap.
- Dirty marking follows `classList`: writes/deletes mark the
  DOM dirty only on a real change to a connected element.
  Same-value writes, missing deletes, symbol writes, and
  detached-subtree writes stay clean; detached elements still
  read/write their own attributes.

## Consequences

- Two-way sync is exact: `setAttribute('data-user-id', …)` is
  visible as `dataset.userId` and vice versa, with no cached
  copy to go stale.
- Because each access is a fresh proxy, symbol properties
  stored through one `dataset` reference are not visible
  through the next access (string data properties always are,
  via the attributes). This is the approved v1 simplification;
  a future identity cache can lift it without changing traps.
- No new crate, IPC surface, or security boundary: traps run
  inside the existing sandboxed `js_runtime`, and the captured
  intrinsic removes a page-controlled-global dependency.

## Tests

- 4 Tier 1 (`js_runtime`): live read/write both directions +
  ToString coercion; keys / `in` / delete / descriptor /
  spread; invalid name `SyntaxError` without mutation +
  dash-digit round-trip; detached / same-value / symbol
  behavior without dirty marking.
- 1 Tier 3 (`process_ipc`): real renderer click writes
  `dataset.userName` / `dataset.count`, reads parsed
  `data-user-id` back, epoch advances by exactly one.
- Workspace 174 → 179 tests, 0 warnings; redteam suite
  unchanged.
