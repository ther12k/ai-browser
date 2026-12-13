# ADR-0070: LayoutPaintEpoch — scroll/resize/reflow invalidates action snapshots

Status: accepted (PR6 of the layout/paint sequence)
Date: 2026-12-13

## Context

`DomEpoch` was the only optimistic-concurrency token an
agent action named, and the renderer advanced it on every
relayout — including pure scroll and resize commits that
mutated no DOM. That conflated two facts: "the document
changed" and "the geometry moved". It also left the
integration between PR4's occlusion-aware actionability
(ADR-0068) and PR5's overflow/scroll clipping (ADR-0069)
unpinned at exactly the seams a reviewer probes: a target
clipped away by a scroll container, a `position: fixed`
or clip-escaped absolute child outside that container's
clip, an occluder that is itself clipped away, and
`pointer-events: none` inheritance with an explicit
`auto` descendant. Separately, CI formatted the whole
workspace and then restored the append-only, sha-pinned
redteam file with `git checkout` — a hack that rewrote
the protected file on every run.

## Decision

1. **Two epochs, one pair.** `LayoutPaintEpoch`
   (`ipc_proto`) advances on every layout/paint commit:
   document scroll, scroll-container scroll, viewport
   resize, and any reflow, including the relayout after a
   DOM mutation. `DomEpoch` now advances only on DOM
   mutation (navigation, script/action/human-input
   mutation). Scroll actions (`ScrollBy`,
   `ScrollContainer`, `ScrollToNode`), human wheel, and
   resize commit layout-only. Observations carry the pair
   as `ObservedSnapshot { snapshot, layout_epoch }` /
   `SnapshotEpochs { dom, layout }`; `SemanticSnapshot`
   keeps its exact established shape because the
   append-only redteam suite builds it literally.

2. **Both halves verified, twice.** `PolicyEngine`
   hard-denies a stale layout epoch
   (`StaleLayoutPaintEpoch`) before IPC, dispatch
   re-evaluates the pair after modal confirmation (a
   human scroll while the modal is open denies), the
   approval key binds both epochs, and the renderer
   re-checks both at dispatch (`ActionError::
   StaleLayoutEpoch`) before any action branch runs.
   Captures name the pair too. A scroll without a DOM
   mutation therefore invalidates a stale action
   snapshot fail-safe; the agent must re-observe.
   `LayoutPaintEpochAdvanced` pushes keep the bridge's
   live pair current; `DomEpochAdvanced`,
   `NavigationCommitted`, `FramePresented`, and
   `ViewportCaptured` carry the layout epoch alongside.
   Legacy DOM-only entry points remain for the pinned
   redteam signatures, but they name
   `LayoutPaintEpoch(0)`, which never matches a live
   renderer (starts at 1), so they fail closed at
   dispatch. Nothing here loosens `PolicyEngine`,
   `NonceFramer`, `TaintFilter`, or `DomEpoch` itself.

3. **Scroll-clip actionability pinned.** Hit-testing
   already followed PR5's clip stack; this PR pins the
   contract with tests: a target outside an
   `overflow: hidden`/`auto` clip refuses as `Clipped`,
   a partially clipped target clicks at a point inside
   the clip, a fixed or clip-escaped absolute child
   outside the container stays actionable, an occluder
   clipped away by its own ancestor does not block, and
   `pointer-events: none` lets clicks through while an
   explicit `pointer-events: auto` descendant (including
   the target itself) blocks/is actionable again.

4. **CI format isolation without restore.** Stable
   rustfmt's `ignore` key is nightly-only, so
   `rustfmt.toml` cannot exclude the redteam file on the
   pinned toolchain, and `cargo fmt` has no `--exclude`
   flag. `scripts/fmt_check.sh` is the gate locally and in
   CI: it runs `rustfmt --edition 2021 --check` over every
   tracked `.rs` file in the workspace except
   `crates/ai_bridge/tests/redteam_security.rs` (excluded
   via a git pathspec). The protected file is never
   formatted, restored, or touched; its bytes are
   unchanged.

## Consequences

- The subagent's stuck-loop streak counts a fully
  unchanged epoch pair, so legitimate scroll actions no
  longer look like a frozen page; a layout-only change
  re-observes with a full snapshot.
- Epoch-advance notifications invalidate the live
  snapshot's content (`content_valid: false`, nodes and
  geometry cleared) instead of relabeling stale content
  with the new pair; the reader loop is the single,
  monotonic publication path, so a delayed duplicate can
  never roll either epoch half back. Diffs are bound to
  the full pair: the request names the base pair and the
  response names the destination pair, which must equal
  the observation being presented or the caller falls
  back to a full snapshot (Dot review, PR #86).
- Any future paint-affecting state (transforms,
  animations, sticky thresholds) must advance
  `LayoutPaintEpoch` at commit, or stale geometry can
  dispatch. When `transform`/`filter` land, fixed
  descendants must retain ancestor effects (noted at the
  PR5 escape site) and the clip-escape tests here are
  the regression net.
- Plain `cargo fmt --check` still reports the redteam
  file on stable rustfmt; `scripts/fmt_check.sh` is the
  documented equivalent gate until `ignore` stabilizes.
