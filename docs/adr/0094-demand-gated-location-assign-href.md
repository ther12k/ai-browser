# ADR-0094: Demand-gated `location.assign` and `location.href`

**Status:** Accepted (closes #132)

## Decision

Expose `location.assign(url)` and the `location.href` setter. They do not
synchronously change the URL, history, DOM or epochs, and never fetch in JS.
`assign` requires an argument. Both coerce present values with JS `ToString`.
An opaque/non-HTTP(S) document (including `about:blank`) throws before coercion.
Resolve the result against the current URL **after** coercion, which may re-enter
page handlers. Require HTTP(S), no userinfo and at most 8192 serialized bytes.

Assign, href, and page `history.back()` / `forward()` share one pending slot:
the first valid request wins until the renderer drains it. Later assign/href
calls still coerce and validate. A document reset clears the slot. A page
request queued by an event handler suppresses that dispatch's default
link/form navigation, so the default destination and the queued request
cannot both fetch.

After the commit and before the associated IPC reply, the renderer emits an
unsolicited request with the call kind, target URL, navigation ID and DOM/layout
epoch pair. The shell intercepts it in the same ordered, four-entry queue as
page history requests. The owner pumps against fresh content; stale bindings
are dropped. Both paths share a cap of four successful consecutive requests
without an intervening agent/human action. JS history remains same-document only.

The policy engine checks the epoch pair, content validity, action budget and
shared destination rules. Same-origin normally auto-allows; an explicitly
allowed cross-origin destination can auto-allow, but blocked and restricted
rules still take precedence. Confirmation-required (including unapproved
cross-origin or suspected long-query exfiltration) silently denies. Page JS
cannot summon a modal or use approval grants. Audits carry only the static
`page_location_assign` / `page_location_href` kind and policy decision, not URLs.
Denied or stale requests send no navigation IPC and make zero network requests.

On allow, the shell sends bound `PageNavigate` with its redirect-hop gate. The
renderer rechecks the binding and HTTP(S), userinfo and length before network
activity. Ordinary targets use the existing GET/Push path. Redirect hops are
checked before following; a rejected hop can leave an initial hit but cannot
contact the refused destination. Fragment-only targets use the existing local
commit, preserving history state, dispatching `hashchange` on a changed
fragment, and scrolling instantly without a fetch. A landed page can enqueue
the next request; a failed navigation does not count toward the chain cap.
No network credential or cookie behavior changes.

The corpus sanitizer permits `location.assign` and `location.href`, but keeps
its external URL scan and other navigation/network API bans. The restricted
fixture origin and redirect-hop gate enforce the runtime boundary.

## Residuals

Owners must pump: corpus, subagent, headless and the GUI input snapshot barrier
use their existing pump points. A non-pumping owner cannot trigger a fetch;
its queue is capped. `location.replace`, `location.reload`, bare assignment,
`window.open` and `history.go` remain unsupported. No synchronous location
update, page-driven cross-document history traversal or confirmation UI is added.
