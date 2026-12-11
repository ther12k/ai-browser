# Changelog — A Browser

Format: Keep a Changelog. Every task adds an entry under Unreleased; entries
move to a release section when merged via PR.

## Unreleased

### Added
- Task 15: token-efficient `DiffSemanticTree` / `frame_diff` with fallback
  to full snapshot. Workspace 44 tests, 0 warnings.
- Task 14: session navigation history (GoBack, GoForward, Reload).
  Workspace 41 tests, 0 warnings.
- Task 13: interactive form typing and `<form>` submission; password
  inputs never in GET queries. Workspace 38 tests, 0 warnings.

### Fixed
- PR #4 review 1/3 (78/100, merge held): POST forms no longer submit as
  GET — a form asking for POST does not submit at all (POST unsupported),
  so field values cannot leak into the URL or history; `method` is read
  case-insensitively, absent/invalid values still default to GET.
- PR #4 review 1/3: GoBack/GoForward move the history cursor only after
  the re-fetch succeeds, so a failed traversal can no longer leave
  Reload targeting a URL the displayed page never reached; GoBack onto
  the seeded about:blank now restores the blank page (closes the Task 14
  deferred edge).
- PR #4 review 1/3: the subagent sends a full snapshot when its
  reference snapshot was trimmed from the 12-message history window or
  the previous observation was truncated by the token budget, instead of
  sending a dangling diff.
- PR #4 review 2/3 (87/100, merge held): the subagent now predicts
  whether this step's own push+trim would remove the diff's reference
  snapshot and sends a full snapshot in the same turn instead of a
  diff whose base is about to disappear — the fallback no longer
  arrives one turn late.

### Security
- Redteam security suite green throughout Tasks 13–15; PolicyEngine,
  NonceFramer, TaintFilterConfig, DomEpoch never weakened; js_runtime only
  in tab_renderer, ai_bridge dev-only in tab_renderer.

## 0.1.0 — 2026-12-11 (commit 8bd1b98, Tasks 01–12, pushed to GitHub)

- Workspace extraction, Rust 1.100.1 toolchain, end-to-end IPC correlation
  + GatedTabClient, live tab_renderer spawning + wgpu/egui wiring
  (wgpu 23), real PNG encoding, CSS parsing + taffy layout, sandboxed
  boa_engine JS runtime, raw-text `<script>` parsing + live-HTTP E2E,
  crash-resilience + RPC timeouts, persistent per-document JS context,
  headless browser_shell state machine + take-over/resume, paint-order
  rasterizer + vision-escalation circuit-breaker, human click passthrough
  + link navigation.
- Workspace 34 tests, 0 warnings. CI: GitHub Actions (check, test, build,
  `--locked`, `RUSTFLAGS: "-D warnings"`).
