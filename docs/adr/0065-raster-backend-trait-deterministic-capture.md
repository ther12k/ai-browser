# ADR-0065: Raster backend trait + deterministic headless capture

Status: accepted (headless PNG sequence)
Date: 2026-12-12

## Context

The agent needs a visual ground truth that is stable
enough to gate CI on: same page, same viewport, same
bytes — on every run and every runner. The headed shell
(winit/wgpu/egui) cannot provide that (GPU/driver/font
variance, display required), and screenshot paths that
bypass policy/taint would break the security model.

## Decision

1. **Narrow raster backend trait** in `compositor`
   (`RasterBackend::rasterize(&DisplayList, RasterTarget)
   -> RgbaFrame`). The display list is the only input;
   backends never see the DOM.
2. **CPU backend is the default and only backend**:
   pure-Rust `fontdue` text rasterization with a pinned,
   vendored DejaVu Sans (SHA-256 checked in tests),
   deterministic rounded-rect fills/strokes, greedy word
   wrap, faux-bold. No GPU, no system fonts, no wall
   clock, no randomness.
3. **Metadata-free PNG**: fixed encoder settings, no
   `tIME`/`tEXt`/`zTXt`/`iTXt` chunks, byte-identical
   across runs (asserted in tests, including through the
   real two-process IPC path).
4. **Capture is an agent action**: `CaptureFramePng` IPC
   is policy-gated (`PolicyEngine::evaluate_capture` —
   action budget, current `DomEpoch` required, viewport/
   scale caps) and the display-list builder applies the
   same visual-honesty taint rules as the semantic
   snapshot, so hidden/camouflaged/`aria-hidden` text and
   password values cannot leak into a frame. Stale-epoch
   and oversized captures are hard-denied before IPC.
5. **Golden 3-gate differential** (`crates/diff_harness`):
   profile (zero CSS diagnostics in our fixtures),
   geometry (semantic bounds within 4px), raster (exact
   PNG/RGBA digest, non-blank). Failure is bidirectional —
   an unexpected improvement also fails until the baseline
   is explicitly promoted (`UPDATE_GOLDEN=1`) and reviewed.
   A Chromium screenshot oracle runs non-blocking when a
   binary is available; golden gates stay blocking.
6. **Skia deferred**: no Skia dependency. Revisit only on
   a measured Canvas/SVG/filter trigger, CPU-only and
   sandboxed, behind this same trait, via a new ADR.

## Consequences

- Text metrics are estimate-based (0.55em advance) in
  layout and fontdue-measured at paint; wrapping can
  differ slightly from a real browser. Recorded in
  `docs/FINDINGS-headless-raster.md`.
- One pinned typeface for capture/CI; production font
  choice is not locked by this ADR.
- `scripts/agent_visual_verify.sh` is the required
  visual check after layout/compositor/css changes.
