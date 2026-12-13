# ADR-0075: Epoch/diff identity binding + focus-lifecycle revalidation

Status: accepted (step 1 of the Gemini #91–#94 sequence, PR #93)
Date: 2026-12-13

## Context

Gemini Neon review of the #86–#90 sequence (91/100,
Conditional PASS) elevated three residual seams to P1.
First, `SemanticHistory::diff_since(since.dom)` ignored
the layout half of the epoch pair (ADR-0070): a
scroll/resize-only advance could not be diffed against
the exact geometry the agent saw, and the subagent only
attempted a diff when the DOM epoch moved. Second, a
readonly-only form mutation produced no diff update
(ADR-0073 residual): readonly ids rode beside the
snapshot, but the diff ring never stored them, so a field
that silently locked looked unchanged. Third, navigation
identity was only the URL string: a same-URL reload or
traversal reallocates agent node ids, yet a diff base
from the previous document could still be presented as a
delta of the new one. Relatedly, `dispatch_focus_transition`
fired focus immediately after blur with no intermediate
validation, so a blur handler could disable the next
target and its focus handler still ran.

## Decision

1. **`NavigationId` identity.** A monotonically
   increasing identity per committed navigation (seeded
   document = 1, incremented on every navigation commit
   including same-URL reload/traversal and
   `about:blank` restore; `NavigationId(0)` = unknown
   and never matches a live renderer). It rides beside
   the pinned snapshot/epoch shapes in IPC variants —
   `SemanticTree { observed, navigation_id }`,
   `NavigationCommitted { .., navigation_id }`,
   `DiffSemanticTree { since, since_navigation }`,
   `SemanticDiff { .., destination_navigation }` — so
   the append-only redteam suite's literal constructions
   keep compiling unchanged.
2. **History entries carry identity metadata.** Each
   `SemanticHistory` commit records the layout epoch,
   navigation id, and readonly node ids beside the
   snapshot (`commit_observed`). `diff_since_observed`
   resolves the base by the full (dom, layout) pair
   within the same navigation; a base from a previous
   navigation returns `DiffError::NavigationChanged`
   and the caller falls back to a full snapshot. A
   layout-only advance diffs against the exact base
   geometry; an uncommitted pair expires honestly
   (`EpochExpired`), never a guessed empty diff.
3. **Readonly membership is diff state.** Gaining or
   losing `readonly` surfaces the node in `updated` and
   counts as an interactive change at commit time.
4. **Subagent diff binding is triple-checked.** The
   last observation records (epoch pair, URL,
   navigation); a diff is attempted on any pair advance
   (DOM or layout) within the same navigation, and is
   framed only when base, destination pair, and
   destination navigation all match the observation
   being presented. `GatedTabClient` tracks the live
   navigation id, updated by the reader before the RPC
   that carried it resolves.
5. **Blur → revalidate → focus.** `dispatch_focus_transition`
   takes the main action's validation spec; after a
   mutating blur handler it revalidates the target
   (geometry, disabled/hidden/removed/occluded,
   readonly/password for typing, select option) before
   dispatching focus. Refusal commits the mutation
   epoch exactly once and propagates the error; the
   focus and main events never fire on an invalidated
   target. Human takeover click uses the same path
   (password allowed).

## Consequences

- Observe → act → verify is bound to one document
  generation end to end; same-URL reloads can no longer
  smuggle stale node ids through a diff.
- Scroll/resize observations get compact diffs instead
  of full snapshots, with the same fail-closed expiry
  as DOM diffs.
- No invariant is weakened: PolicyEngine, NonceFramer,
  TaintFilterConfig, and DomEpoch semantics are
  unchanged; the new identity only refuses more.
- Tests: 587 → 594 (layout-only diff, readonly-only
  update, previous-navigation refusal, blur-disables-
  target focus block; fix loop 1: old-document epoch
  pair refusal, unknown-navigation refusal, readonly
  removal).
- Amendment (Dot 88/100 fix loop 1, PR #93): snapshot
  and navigation identity travel as one
  `ObservationEnvelope` from a single renderer
  response — the trait has no navigation re-read and
  the client's atomic copy is gone, so a same-URL
  reload between reads cannot bind old nodes to the
  new navigation. `diff_since_observed` also requires
  the base ring entry itself to belong to the claimed
  navigation, and `NavigationId(0)` fails closed on
  the observed path.
