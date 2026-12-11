# ADR-0039: Canceled default actions, removal during dispatch, and late href resolution (PR #6 review 1/3)

- Status: Accepted (implementation complete, Dot Review 1/3 82/100, 2026-12-11)
- Date: 2026-12-11
- Deciders: Rizky, Muse (Dot review; Gemini not involved — review-loop fix)
- Related: PR #6 (Tasks 19–24) / Dot Review 1/3, comment https://github.com/ther12k/ai-browser/pull/6#issuecomment-7626270814

## Context

Dot's Review 1/3 on PR #6 (82/100, merge held) found three correctness
bugs in the `JsRuntime::dispatch_synthetic_event` Click arm and in
`invoke_listeners` (`crates/js_runtime/src/lib.rs`), all about default
actions and listener dispatch assuming a state that listeners can change
mid-dispatch:

- P1: the Click arm flipped a checkbox's `checked` unconditionally after
  the listeners ran. `preventDefault()` cleared the pending navigation
  but the toggle still happened, so a canceled checkbox click changed
  state.
- P2: `invoke_listeners` cloned the registry and invoked every callback
  in the clone. A listener that removed a later listener (via
  `removeEventListener`, matched by JS object identity) could not stop
  it from running in the same dispatch.
- P2: the Click arm captured the `<a href>` navigation URL before any
  handler ran. A listener that updated the link's href during dispatch
  was ignored and the default action used the stale href.

## Decision

- P1: the `checked` flip is guarded by `!default_prevented`, next to the
  navigation handling: a canceled checkbox click leaves `checked`
  unchanged; an uncanceled click still toggles (unchecked -> checked,
  checked -> unchecked). The flip stays target-only (the clicked node).
- P2 (removal): before invoking each snapshotted callback,
  `invoke_listeners` checks the live registry still holds that callback
  (by `JsObject::equals`, the same identity `removeEventListener` uses)
  and skips it if it was removed. The registry borrow is dropped before
  the call, so a callback that registers or removes listeners cannot
  panic on the `RefCell` borrow. Snapshot semantics for listeners added
  mid-dispatch are unchanged: they are not in the snapshot and never run
  in that dispatch.
- P2 (href): the pre-dispatch scan now records only the activation
  target — the nearest `<a>` with an href on the bubble path (Task 24
  rule, unchanged) — and the href is read from that node when applying
  the uncanceled default action, after the listeners run. If the href is
  gone by then, there is no navigation; `preventDefault()` still cancels
  it. The anchor node stays readable in the arena even if a listener
  detached it, so the target stays fixed as resolved.

## Consequences

Good: canceled checkbox clicks no longer change state; removal during
dispatch is honoured; the default navigation uses the link's current
href. Test impact: 5 new Tier 1 js_runtime tests (P1 canceled +
uncanceled checkbox clicks; P2 removed-later-listener regression +
mid-dispatch-add guard; P2 listener-updated href + no-href anchor),
workspace 91 -> 96, 0 warnings. Each new test was verified to fail on
the pre-fix code and pass after (the no-href test is a guard for the
late-resolution None branch and passed pre-fix).
Security/isolation: redteam sha256 unchanged, PolicyEngine / NonceFramer /
TaintFilterConfig / DomEpoch untouched, js_runtime only in tab_renderer,
no blanket `#[allow]`.

Known limitation: a listener removing href mid-dispatch cannot be
covered in this branch yet — `removeAttribute` does not exist here (it
lands with Task 30, PR 5, Tasks 28–31), so no JS listener in this branch
can remove an attribute. The fix's None branch (href absent at apply
time) is covered by the no-href-anchor test, and the mid-dispatch
removal case should be covered once `removeAttribute` exists. The fix
itself already handles it (`attrs.get("href")` returning `None` yields
no navigation).

## Alternatives considered

- P1: clear `checked` in the same `if default_prevented` block that
  clears navigation: rejected — the toggle needs the opposite branch
  (run only when NOT prevented), and a separate guard reads clearer
  next to the navigation handling.
- P2 (removal): rebuild the snapshot from the live registry before each
  callback: rejected — it would also pick up listeners added
  mid-dispatch, breaking the snapshot semantics the Task 21/22 tests
  pin down.
- P2 (removal): mark removed callbacks in a side set instead of
  consulting the registry: rejected — the registry already is the
  source of truth, and a second structure could drift from it.
- P2 (href): re-run the whole bubble-path scan after dispatch:
  rejected — the scan could pick a different anchor if a listener
  reparented nodes; the review asks for the target to stay fixed.

## References

- PR #6: https://github.com/ther12k/ai-browser/pull/6
- Dot Review 1/3: https://github.com/ther12k/ai-browser/pull/6#issuecomment-7626270814
- Task record: `~/workspace/ai-browser-split/stream-pr3-fix1/RECORD.md`
