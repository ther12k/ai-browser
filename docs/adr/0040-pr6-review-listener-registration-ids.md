# ADR-0040: Per-registration listener IDs for remove-then-re-register during dispatch (PR #6 review 2/3)

- Status: Accepted (implementation complete, Dot Review 2/3 89/100, 2026-12-12)
- Date: 2026-12-12
- Deciders: Rizky, Muse (Dot review; Gemini not involved — review-loop fix)
- Related: PR #6 (Tasks 19–24) / Dot Review 2/3, comment https://github.com/ther12k/ai-browser/pull/6#issuecomment-7627524525

## Context

Dot's Review 2/3 on PR #6 (89/100, merge held) confirmed the Review 1/3
fixes (canceled checkbox, stale href, plain removal now skips) and found
one remaining edge case in `invoke_listeners`
(`crates/js_runtime/src/lib.rs:602–634`): the snapshot stored callback
identity and the liveness check compared that identity, so a callback
removed and then re-registered during dispatch was mistaken for the old
registration and still ran in that dispatch.

## Decision

- Each `addEventListener` registration gets a fresh, monotonically
  increasing ID from a `next_listener_id: Cell<u64>` counter on the
  bridge. The registry stores `(u64, JsObject)` pairs instead of bare
  `JsObject`s.
- `invoke_listeners` snapshots the IDs and checks liveness by ID: a
  re-registered copy (new ID) is skipped in the current dispatch, but
  runs on later dispatches, when a fresh snapshot includes its new ID.
- `removeEventListener` semantics are unchanged: it still removes every
  matching copy by JS object identity. The counter is never reset —
  IDs stay unique for the bridge's lifetime (u64 overflow is not a
  practical concern). `reset_for_navigation` clears the registry as
  before; the counter keeps increasing, which is harmless because old
  snapshots cannot outlive their synchronous dispatch.
- Snapshot semantics for listeners added mid-dispatch are unchanged:
  they are not in the snapshot and never run in that dispatch.

## Consequences

Good: remove-then-re-register during dispatch is now honoured; the
callback runs on the next dispatch. Test impact: 1 new Tier 1
js_runtime test (remove-then-re-register skips the current dispatch
but runs later), workspace 96 -> 97, 0 warnings. The new test was
verified to fail on the pre-fix code (log `Idle+First+Second`) and
pass after.
Security/isolation: redteam sha256 unchanged, PolicyEngine / NonceFramer /
TaintFilterConfig / DomEpoch untouched, js_runtime only in tab_renderer,
no blanket `#[allow]`.

## Alternatives considered

- A removed flag per registration: rejected — the registry already is
  the source of truth; a flag would need a second structure that could
  drift from it, and removal already deletes the entry, so the ID
  check against the live registry is enough.
- Rebuild the snapshot from the live registry before each callback:
  rejected — it would also pick up listeners added mid-dispatch,
  breaking the snapshot semantics the Task 21/22 tests pin down (same
  rejection as ADR-0039).
- Deduplicate `addEventListener` by (type, callback) per the DOM spec:
  out of scope — this codebase's Task 19 semantics register duplicates;
  changing that would alter behavior the Task 19–24 tests pin down.
  The ID approach fixes the dispatch edge case without touching
  registration semantics.

## References

- PR #6: https://github.com/ther12k/ai-browser/pull/6
- Dot Review 2/3: https://github.com/ther12k/ai-browser/pull/6#issuecomment-7627524525
- Task record: `~/workspace/ai-browser-split/stream-pr3-fix2/RECORD.md`
