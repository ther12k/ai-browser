# ADR-0091: Minimal hashchange + JS history.back()/forward()

Status: accepted (closes #128)
Date: 2026-12-14

## Context

ADR-0088 gave SPAs `pushState` / `replaceState` /
`popstate`, but left two residuals: no `hashchange`
event (hash-routed apps and in-page anchors were
invisible, and a fragment anchor click re-fetched the
whole document) and no JS `history.back()` /
`forward()` (a page's own back button did nothing).
This slice is recommendation 3 of the Gemini Neon
final #112–120 review (PASS 96/100). The hard
constraint is unchanged: traversal is a policy-gated
host action. Page JS must never move the history
cursor itself, mint a cross-origin entry, or summon a
confirmation modal; the `PeekHistory` +
`expected_target` / `expected_same_document` gate
(ADR-0082/0088) and owner-origin state isolation
(Dot #120 loop1) must not weaken.

## Decision

1. **JS `history.back()` / `forward()` only, no
   `go()`.** Async and spec-shaped: the call queues a
   direction in a single pending slot (repeats while
   one is pending are no-ops) and changes nothing
   synchronously — no cursor, URL, or DOM move. After
   the current commit the renderer emits
   `RendererToShell::PageHistoryTraversalRequested
   {direction, navigation_id, epoch, layout_epoch}`:
   direction + binding only, never a URL or state.
   There is no renderer-local shortcut and no sync
   reverse-RPC. Wire ordering (Dot #129 loop1 P2):
   the push is flushed BEFORE the RPC reply for the
   message that queued it (every reply site goes
   through `write_reply`), so the shell reader has
   enqueued it before the owner wakes on the reply
   and pumps; arms with no reply (human input) drain
   after the commit as a fallback.
2. **Shell owner pumps through the existing gate.**
   `GatedTabClient::reader_loop` intercepts the
   request into a capped internal queue (4; excess
   dropped, never only `push_tx`). The owner pumps
   after each action, before observing: corpus step
   loop (and after the start navigation), subagent
   action loop (and after the initial navigation),
   headless capture (after navigate). The pump
   re-checks the navigation/epoch binding against a
   fresh envelope (stale drops), peeks the exact
   target, and honours the request **only when the
   peeked entry is `same_document`**. Cross-document,
   cross-origin, `about:blank`, and history-bound
   targets drop silently: no fetch, no modal.
   Policy evaluation is otherwise unchanged
   (`evaluate_history_traversal` destination gate),
   under distinct action kinds `page_go_back` /
   `page_go_forward` for budget/approval attribution;
   an honoured traversal consumes action budget like
   any traversal. `RequireConfirmation` **denies**
   for page-initiated traversal
   (`dispatch_page_history` has no modal channel at
   all); blocked/restricted/userinfo hard-deny as
   usual. The traversal itself is the existing
   `GoBack` / `GoForward{expected_target,
   expected_same_document}` message, so a history
   change between peek and dispatch refuses
   fail-closed. Agent/human traversal is unchanged.
   Chain cap: at most 4 consecutive honoured page
   traversals without an intervening agent/human
   action (every agent navigate/action/traversal and
   human input send resets the chain), so a popstate
   ping-pong cannot walk history unboundedly.
   `reset_for_navigation` clears the pending slot, so
   a leaving document's request never fires against
   the next one. State exposure stays
   `state_for(url)` owner-origin.
3. **`hashchange` sources, exactly three.**
   (a) Same-document traversal whose fragment
   differs: `popstate` THEN `hashchange`.
   (b) Fragment-only navigation: a new same-document
   entry + `hashchange` only — the new
   `location.hash` setter (`href` setter stays
   absent; no `assign` / `replace` / `reload`) and
   an anchor click resolving to the current URL
   ± fragment, intercepted in `navigate_request`
   instead of a full fetch. A form GET submission to
   the current URL ± fragment still fetches (the
   dispatch report now names form-sourced
   navigations); an exact same-URL anchor WITH a
   fragment commits with no entry/event, while the
   identical URL with no fragment on either side is
   an ordinary link and keeps the normal fetch path
   (Dot #129 loop1 P2); an over-cap fragment URL
   commits the click only. (c) `pushState` /
   `replaceState` fragment changes fire **no**
   `hashchange` (locked by test). A fragment entry
   preserves the current entry's state +
   `state_origin` exactly. Same-value hash set
   (absent fragment reads as empty; `''` and `'#'`
   spell the same empty value) is a no-op: no entry,
   no event, no budget consumed. The event is
   `{type, oldURL, newURL}` with exact URLs;
   `window.onhashchange` slot plus
   `addEventListener` (PR #127 dedupe applies).
   Inline-script `location.hash` during load commits
   after the scripts run, like pushState. No
   scroll-to-fragment (residual).
4. **Ordering and budgets.** One commit, one
   DomEpoch advance, `NavigationId` unchanged:
   cursor → `sync_js_history` → `popstate` →
   `hashchange` → `relayout_and_commit`; fragment
   entries commit inside the same settle before the
   epoch advances. The popstate mutation budget
   becomes a shared history-event budget
   (`history_event_budget`): one history mutation
   total across both handlers of a traversal. A hash
   set inside a `hashchange` handler queues the next
   settle round; at most 4 rounds run, excess
   requests drop and the JS mirror resyncs to the
   last committed entry. Fragment requests share the
   existing caps (`MAX_HISTORY_REQUESTS` 32, entries
   100, URL 8192 bytes); the hash setter rechecks
   caps and recomputes the target from the live URL
   after ToString coercion (getter reentrancy,
   mirroring `history_mutate`), and the renderer
   re-validates the fragment-only shape before
   committing (defense in depth). `location.hash`
   from `about:blank` throws `SecurityError`, like
   pushState. A fragment navigation action reports
   `NavigationOutcome::Committed` (same document,
   new entry, no fetch).

## Consequences

- Hash-routed SPAs, in-page anchors, and page back/
  forward buttons work end to end; corpus
  `spa-history` grows hash-set, anchor, and JS
  back/forward steps (22 steps), baseline explicitly
  promoted, `final_frame_verified`.
- Residuals: GUI (desktop shell) does not pump page
  traversals — it has no standing policy owner for
  human browsing (policy is per-subagent-task), so
  requests queue capped in the client and drop;
  wiring a GUI policy owner is future work, and the
  safe failure is a page back button that does
  nothing, never an ungated move. No
  scroll-to-fragment, no `history.go()`, no
  `location.assign` family, no `href` setter, bare
  `onhashchange =` assignment is not wired (same as
  `onpopstate`), state stays the JSON subset.
  A batch of queued mutations commits before its
  `hashchange` events dispatch, so a handler reading
  `location` during the first of several queued
  fragment events sees the batch's final URL; each
  event's `oldURL` / `newURL` pair is still exact.
- PolicyEngine, NonceFramer, TaintFilter, and
  DomEpoch semantics are unchanged or stricter;
  `js_runtime` remains reachable only from
  `tab_renderer`, `ai_bridge` dev-only there.
