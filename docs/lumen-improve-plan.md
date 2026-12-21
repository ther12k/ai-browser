# Lumen improve plan — interrupt/fuel, cycle GC, embed API

Status: **plan + host-side prototype only.** Spike branch
`spike/backend-lumen`, PR #209. No merge/adopt without Rizky;
Boa stays default; G-REAL HOLD. Pin: Lumen
`e77da3afbfa25b17a82f64f9845715607fb3dfe5` (evaluated HEAD;
v0.1.8 `59198706` is older). Source references below are that
pin, read 2026-12-21.

Spike measurements this plan builds on (CI run 50762894540):
bench Lumen 577.87ms vs Boa 2065.73ms (one noisy run);
512 cycles × ~64KiB retained 43,608 KiB after engine drop;
`while(true){}` not interruptible in 3s, parent kill required.
Dot eval 89 REVISE: resource-limit is a veto before renderer
integration.

## Correction to the evaluation: a cycle collector exists

The eval said "no GC cycles". At the pin that is stale:
`crates/lumen/src/value.rs` registers every heap object in a
non-owning registry; `Interp::gc_collect`
(`interpreter.rs:4841`) is a trial-deletion collector over
objects + scopes (closure env cycles included), auto-run by
`gc_check` past `GC_TRIGGER = 100_000` live objects, re-armed
at 2× live, hard `MAX_LIVE = 3_000_000` allocation limit.
`collect_garbage_for_host()` / `live_object_count()` are pub
on `Interp`, and embed `Ctx` is `Interp`, so the host can
collect explicitly today — no Lumen patch needed for GC.

Why the spike still leaked: 512 cycles ≈ 1.5k objects, far
below the 100k trigger; the probe kept them reachable
(`keep` array) until engine drop, and **nothing collects on
`Engine` drop**. Cycle objects then leak for the process
lifetime (registry is thread-local, raw slots tombstoned only
by `Object::drop`, which cycles never reach).

### GC / recycle strategy (prototype in this branch)

Host-side, no fork needed:

1. Collect-on-recycle: before dropping/recycling an engine
   (navigation, tab close), clear host roots and call
   `collect_garbage_for_host()`. Prototyped as
   `LumenSpike::collect_garbage` + `cycle_collect_probe`.
   Measured (CI 50765118920, head `2aad8ae`): reclaimed
   exactly 1024 cycle objects, but RSS stayed ~36.6MB after
   collect and after drop (before 5.0MB) — objects are freed
   to the allocator, arenas are not returned to the OS.
   Collect bounds heap growth and makes memory reusable by
   the next page; it does not shrink RSS. RSS recovery needs
   allocator trim (mimalloc purge / `malloc_trim`, platform
   specific) or renderer process recycle — decide with data
   from a long-lived-page soak, not this probe.
2. Long-lived page: rely on auto `gc_check`, but tune: the
   100k-object trigger with 2× re-arm can retain large string
   payloads between collections (objects counted, bytes not).
   Host policy: collect on navigation + when
   `live_object_count()` crosses a host threshold at task
   boundaries (never mid-script).
3. Residual risks to verify before adoption: collector
   correctness under JIT-held references (inline roots exist:
   `inline_gc_roots`), FinalizationRegistry/WeakRef semantics
   under trial deletion, pause time at 100k+ objects, and
   multi-engine same-thread registry sharing (thread-local
   `GC_STATE` — two engines on one thread share the registry;
   collecting one scans both heaps).

Upstream ask (small): collect on `Engine` drop, or document
that hosts must. Either is a tiny patch; drop-collect makes
recycle safe by default.

## Interrupt / fuel — the real gap, needs a Lumen patch

No interrupt, fuel, watchdog, or deadline API exists at the
pin (only recursion `MAX_EVAL_DEPTH` and allocation
`MAX_LIVE`). A hostile `while(true){}` in the renderer can
only be stopped by killing the process. This is the veto
item. Minimal patch design, in order of increasing cost:

### Phase 1 — fuel in bytecode VM + interpreter (fork patch)

- `Interp` gains `fuel: Cell<i64>` (negative = unlimited,
  default) and `interrupt: Arc<AtomicBool>` cloneable handle.
- `run_vm` dispatch loop (`bytecode.rs:5284`): decrement fuel
  every N ops (e.g. check `pc & 0x3FF == 0` or a countdown
  field), poll interrupt flag on the same cadence; on
  exhaustion return `Err(i.throw("RangeError", "script
  terminated: fuel exhausted"))` — an uncatchable-by-script
  variant needs a distinct `Abrupt` kind so `try/catch` in
  page script cannot swallow termination and loop again.
  That uncatchable-termination semantics is the main design
  decision; Boa's approach is the reference.
- Tree-walking tier: same check in `run_loop` / statement
  list entry (`eval.rs`), coarser cadence is fine.
- Host API on `Engine`: `set_fuel(i64)`,
  `interrupt_handle() -> Arc<AtomicBool>`,
  `set_deadline(Instant)` sugar over the flag + watchdog
  thread owned by the host, not the engine.
- JIT tier: while fuel/interrupt is armed, cap tier at
  Bytecode (`set_tier` exists). Honest interim: JIT loops
  have no backedge poll today, so armed scripts lose JIT.
  Phase 2 adds a backedge counter poll in loop headers
  (`jit.rs` loop plans) — larger, unsafe-adjacent, upstream
  collaboration territory.

Cost estimate: Phase 1 is a few hundred lines in 3 files
(`interpreter.rs`, `bytecode.rs`, `eval.rs`) plus tests;
main risk is termination semantics interacting with
generators/coroutines/microtask draining, and perf cost of
the cadence check (measure with existing bench; expect
<1% at 1024-op cadence). The fork job (`c0a9a515`) implements
and CI-tests this on the fork; this plan is its spec.

### What does not work

- Host watchdog thread alone: no flag to set, nothing polls.
- Process isolation only: already the sandbox story, but
  per-script fuel is what Boa gives js_runtime today;
  regressing to kill-the-renderer is the veto.
- `MAX_LIVE` allocation limit: bounds memory, not CPU.

## Embed API stabilization

Used surface in the spike is small: `Engine::new/eval`,
`ctx().op_state()`, `define_global`, `global_this`,
`ctx().new_object/set_member`, `embed::Value`. Friction
found: native fns are bare `fn` (state via `OpState` type
map), `Ctx` is the whole `Interp` (curated by visibility,
not a narrow trait), no crates.io release, `embed` feature
doc-hidden. js_runtime is ~11k lines of Boa-shaped bindings;
rewriting against a moving 0.1.x API is the migration cost,
not eval.

Stabilization strategy:

1. Keep all Lumen types behind one js_runtime-internal
   wrapper module (the spike's `lumen_spike.rs` shape) so
   churn lands in one file; never leak `embed::Value` into
   bridge/document code.
2. Pin exact rev (done); bump only with subset-agreement +
   probe tests green, treat each bump as a mini-migration.
3. Upstream asks, in priority order: fuel/interrupt API
   (above), drop-time collect or documented recycle
   contract, crates.io publish or tagged embed-API changelog,
   `Ctx` narrowing. No upstream PR without Rizky.

## Vendor patch vs upstream proposal

| Route | Pros | Cons |
|---|---|---|
| Fork + `[patch]`/git-pin to fork | Fuel now, our cadence/semantics, CI-proven on our probes | Rebase churn on a daily-push 0.1.x upstream; we own JIT-adjacent risk |
| Upstream PR proposal | No fork debt if accepted; collector already shows they care about embedder needs | Timeline/acceptance unknown; termination semantics is a design discussion, not a drive-by |
| Wait / park | Zero cost; Boa works | No JIT, test262 gap stays |

Recommendation: fork for Phase-1 fuel prototype only
(job `c0a9a515`), keep the patch minimal and upstream-shaped
(same API names a maintainer would accept), and propose it
upstream once CI-proven — with Rizky's approval before any
upstream contact. GC needs no fork (host collect today).
Adoption gate unchanged: fuel proven + collect-on-recycle
proven + subset agreement on the real js_runtime surface,
then Rizky decides. Boa stays default until then.

## Verification checklist (fork job + adoption)

- [x] Cycle-collect probe: reclaimed 1024 objects (CI
      50765118920); post-drop RSS retention ≈31.5MB — freed
      to allocator, not returned to OS (see above).
- [ ] Allocator trim / process-recycle decision for RSS.
- [ ] Fuel: `while(true){}` terminates uncatchably within
      budget in bytecode and interp tiers; `try/catch` cannot
      resume; generators/microtasks do not resurrect it.
- [ ] Interrupt flag from another thread stops a running
      script; deadline sugar tested.
- [ ] Bench delta with fuel armed vs unarmed reported.
- [ ] Two engines one thread: collect/recycle isolation.
- [ ] Dot gate-95 review of this plan and of the fork patch.
