# Lumen backend spike (branch `spike/backend-lumen`)

Status: **spike only, not adopted.** Default build is unchanged
(Boa 0.20). No merge to main / adoption without Rizky.

## Pin reconciliation

- Evaluated upstream HEAD: `e77da3afbfa25b17a82f64f9845715607fb3dfe5`
  (2026-12-21, "run sync generators on the bytecode VM").
- Latest release commit: `591987060dd3987300376047ac1bfbc2d1373d4d`
  (v0.1.8), older than the evaluated HEAD.
- This spike pins the evaluated HEAD exactly, per brief.
  `default-features = false` (no Intl/Temporal) + `embed`.

## What is measured (CI, `--features backend-lumen`)

1. Embed friction: eval + host function (`__hostAdd`, state via
   `Ctx::op_state`) + host object (`document.title`).
2. Subset agreement: same scripts on Boa and Lumen must render
   identical completions.
3. Fixture benchmark: fixed compute script, both backends,
   timings printed (`BENCH ...`), no perf gate (CI noise).
4. Cycle retention: child-process probe builds 512 reference
   cycles retaining ~64 KiB strings each, drops the engine,
   prints RSS before/after (`CYCLE retained_kib=...`). Lumen
   has a trial-deletion cycle collector, but it runs only on
   allocation pressure (100k live objects) or explicit host
   request — never on engine drop — so retained growth after
   drop is the recycle hazard. The collect-on-recycle
   prototype (`cycle-collect-rss`, reclaimed count + RSS) is
   the proposed host strategy; see
   `docs/lumen-improve-plan.md`.
5. Interruptibility: child-process probe evaluates
   `while (true) {}`; the pinned embed surface exposes no
   interrupt/fuel API, so the expected outcome is parent kill
   (`INTERRUPT not interruptible within 3s...`).

## Follow-up jobs folded in (not done here)

- Improve plan (interrupt/fuel API, cycle GC/recycle, embed API
  stabilization; vendor patch vs upstream proposal) and the
  Lumen fork live in their own queued jobs; this spike supplies
  the measurements they need. No upstream PR/publish without
  Rizky.

## Removal

Delete the feature, `lumen_spike.rs`, probe bin/test, the
`deny.toml` allow-git entry, and this file; regenerate the
lockfile. Nothing shipped depends on any of it.
