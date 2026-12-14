# ADR-0092: GUI history pump and instant scroll-to-fragment

Status: accepted (closes #130)
Date: 2026-12-14

## Context

ADR-0091 added hashchange and policy-gated JS back/forward, but
left desktop human browsing without a pump and fragment navigation
without scrolling. This decision supersedes those two residuals.

## Decision

- The desktop human-input task owns a standing default session policy.
  After a successful click or key send, it waits for an ordered snapshot
  reply so the fire-and-forget input's traversal request has reached the
  client queue, then pumps. If history moves, it wakes the UI with the
  resulting DOM epoch; the renderer already pushed the frame. Errors
  warn without stopping the input loop. Wheel input does not pump: it
  cannot run JS and its layout commit would stale the binding.
- The existing gate is unchanged: same-document only, exact PeekHistory
  binding, confirmation required means deny, capped chains, no fetch and
  no modal. Each human activation starts a new policy turn; a traversal
  chain shares that turn's budget. Corpus, subagent, and headless pump
  owners are unchanged.
- A committed fragment change from `location.hash`, a fragment anchor
  click (including re-click of the current anchor), or a fresh navigation
  with a fragment on the final URL can schedule an instant reveal. The
  last committed fragment request wins; push/replaceState alone neither
  schedules nor cancels a reveal. Back/Forward and reload restore saved
  scroll instead of revealing a target merely because the URL has a hash.
  The network client preserves the final approved hop's fragment in the
  returned document URL even when reqwest strips it from its response URL,
  with redirect fragment inheritance (a Location without a fragment keeps
  the fragment it redirects from; a Location fragment replaces it).
- The renderer resolves the pending fragment against the fresh layout
  before snapshot extraction. Percent escapes decode to bytes (invalid
  escapes stay literal; UTF-8 is lossy). Exact connected ID wins over the
  first connected `<a name>` in document order. An empty fragment or an
  unmatched ASCII-case-insensitive `top` scrolls the document to origin.
  Missing targets, display-none chains and fixed subtrees do not scroll.
  Other targets align start/start through nested scroll containers, then
  the document, clamped to the available scroll range. The final viewport
  and container offsets are saved to the landed history entry.
- Same-document Back/Forward saves the leaving entry's live viewport and
  container offsets and restores the destination entry's offsets. Relayout
  prunes missing container IDs and clamps offsets to current extents.
  Fetched traversal does not restore saved container offsets: agent node
  IDs are reallocated, so saved offsets could target unrelated nodes.
  Fetching into a history group invalidates that group's saved container
  offsets even for later same-document traversal. Existing live-offset
  preservation on a same-URL fetch is unchanged.

## Consequences

- The scroll and resulting snapshot are part of the same commit; there
  is no animation or additional epoch. Layout DOM IDs are internal and
  never exported to snapshots, IPC, or the agent.
- The GUI pump only runs after a human click/key. Requests from inline
  load scripts with no subsequent input remain queued subject to the cap
  and drop when stale or over capacity; there is no GUI load pump.
- PolicyEngine, NonceFramer, TaintFilterConfig and DomEpoch semantics are
  unchanged. `js_runtime` remains renderer-only and `ai_bridge` remains
  dev-only in the renderer.
