# ADR-0088: SPA history — pushState/replaceState + popstate

Status: accepted (closes #119)
Date: 2026-12-14

## Context

Single-page apps route by `history.pushState` /
`replaceState` and re-render on `popstate`. The renderer
had no `window.history` / `window.location` at all, so an
SPA's route changes were invisible: the document URL
never moved, back/forward always re-fetched, and
`popstate` handlers never ran. Session history was a
stack of URL strings (ADR-0082) with scroll per entry;
traversal was policy-gated via `PeekHistory` +
`expected_target`, and that gate must not weaken: page JS
must never mint a history entry the agent later traverses
ungated.

## Decision

1. **Entry model.** `NavHistory` entries become a struct
   `{url, state, same_document, document_group, scroll}`.
   `state` is the serialized JSON of the push/replace
   state (`None` = `null`), capped at 64KiB, renderer-only:
   never in a snapshot, IPC message, or log (`Debug`
   redacts it to a length). `same_document` marks entries
   sharing a document with a neighbour; `document_group`
   is the identity behind the relation (two separate
   chains can both be marked). Entries cap at 100, oldest
   non-current evicting first.
2. **JS surface** (`js_runtime`, owned by `tab_renderer`
   only): `history.pushState/replaceState/state/length`,
   read-only `location` (`href/origin/protocol/host/
   hostname/port/pathname/search/hash/toString`, also
   `document.location`/`document.URL`), `window` with
   `addEventListener`/`onpopstate`. No
   `location.assign/replace/reload`, no `history.back/
   forward/go` JS API: navigation and traversal stay
   policy-gated host actions. No `hashchange` event
   (residual; a hash-only push is a same-document entry
   and traversal fires `popstate` only). Title argument
   ignored, as in browsers. `history.state` and
   `event.state` are fresh clones per read.
3. **Same-origin minting gate.** A push/replace URL must
   resolve same-origin with the current document URL,
   http/https only, no userinfo, at most 8192 bytes;
   otherwise it throws a `SecurityError`-prefixed error
   and queues nothing. Push from `about:blank` (opaque
   origin) throws. State must be JSON-serializable
   (structured-clone subset): functions, symbols,
   bigints, nested `undefined`, non-finite numbers, DOM
   nodes, and cycles throw `DataCloneError` instead of
   being silently dropped; top-level `undefined` reads
   as `null`. Serialization uses the intrinsic
   `JSON.stringify`/`parse` captured before page script
   runs. At most 32 requests queue before the host
   commits; excess calls throw.
4. **Report + host re-validation.** Calls queue in call
   order (not last-wins: a script pushing two routes
   gets both entries, and `history.length/state/location`
   read the new values synchronously). The renderer
   drains the queue at every commit point and repeats
   every check against the live document URL (origin,
   scheme, userinfo, caps, live document group) before
   committing; the first refusal drops it and everything
   queued behind it and resyncs the JS mirror to the
   last committed entry. A handler push lands before a
   default link/form navigation entry, but the
   navigation destination resolves against the pre-push
   URL, so a push cannot retarget a relative destination
   policy evaluated (ADR-0085/0086 binding preserved).
5. **DomEpoch bumps, NavigationId does not.** A committed
   push/replace advances DomEpoch in the same commit as
   the handler's DOM mutation: the URL is observable
   identity, and snapshot refs must not silently survive
   a URL change. Search-as-you-type epoch churn is the
   accepted cost; the alternative (refs surviving route
   changes) is the unsafe one. The document generation
   is unchanged, so `NavigationId` holds and diff bases
   stay valid.
6. **Traversal.** `PeekHistory` replies carry
   `same_document`; the shell policy-gates the target
   URL identically either way (blocked/restricted
   hard-deny, cross-origin and long-query exfiltration
   confirm, userinfo now hard-denies) and binds both
   URL and flag into `GoBack`/`GoForward`
   (`expected_same_document`): a mismatch refuses to
   move, fail-closed, so a same-URL entry of the other
   kind cannot be substituted between peek and
   traversal. Same-document traversal fetches nothing:
   save scroll, move cursor, restore entry scroll, sync
   JS, dispatch `popstate` (one history mutation inside
   handlers honoured, further calls throw), commit one
   epoch, present frame. Same-document requires same
   group, that group live, and the target same-origin
   with the live document URL — a redirect landing
   (entry URL pre-redirect, document cross-origin)
   therefore re-fetches through the gate instead of
   swapping the URL ungated. Cross-document traversal
   keeps the ADR-0082 fetch-first contract; the cursor
   lands inside `navigate_to` only after the fetch
   succeeds, before inline scripts, so a landing script
   reads the landed state and its push truncates the
   correct forward branch. Reload re-fetches the live
   URL (an SPA route may 404 without server fallback —
   same as a browser) and preserves entry state/group,
   so sibling entries stay same-document afterwards.

## Consequences

- SPAs route, replace, and popstate-render end to end;
  corpus fixture `spa-history` (15 fixtures) locks
  push/replace/back/forward plus cross-origin and
  oversized-state refusals, baseline explicitly
  promoted, `final_frame_verified`.
- Residuals: no `hashchange`, no `location.assign`
  family, no JS `history.back/forward/go`, state is the
  JSON subset (no `Date`/`Map`/typed arrays; `NaN` and
  friends throw rather than clone), `window.onpopstate`
  only (bare `onpopstate =` assignment is not wired),
  getters in state may run twice (validate + stringify)
  but the stored result is always capped JSON.
- PolicyEngine, NonceFramer, TaintFilter, and DomEpoch
  semantics are unchanged or stricter; `js_runtime`
  remains reachable only from `tab_renderer`.

## Amendment (Dot #120 loop 1)

- **State owner-origin isolation (P1):** each entry
  records the origin that minted its state
  (`state_origin`). State is exposed — initial sync,
  `sync_js_history`, popstate — only to a document of
  that exact origin. A traversal or reload fetch that
  redirects cross-origin lands with `history.state`
  null and the entry's stored state is cleared, so it
  cannot resurface on a later sync.
- **Mutation budget recheck (P2):** `history_mutate`
  rechecks the popstate budget (`checked_sub`) and the
  pending-request cap after URL ToString / state
  getters run, because those callbacks can re-enter
  push/replace and consume both; the outer call then
  throws instead of underflowing or over-queueing.
