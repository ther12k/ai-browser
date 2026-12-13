# ADR-0072: VerifiedFrame provenance + deterministic tainted-region redaction

Status: accepted (step 3 of the Gemini sequence, PR #88)
Date: 2026-12-13

## Context

A verified frame carried only `DomEpoch` + sha256 +
dimensions. A consumer could not distinguish "clean page"
from "page with a hidden injection whose text happened not
to paint": the display list suppressed tainted *text*, but
the region itself (fill, border, position, size) still
painted, with no deterministic pixel-level guarantee.
`evaluate_capture` also had no provenance to hard-deny on:
the frame's origin was never checked against the snapshot
or task origin. ADR-0070 supplied the missing
`LayoutPaintEpoch`; this step builds on it.

## Decision

1. **Provenance types in `ipc_proto::types`.**
   `FrameProvenance { dom_epoch, layout_paint_epoch,
   primary_origin, origin_set, taint_flags,
   redacted_regions, viewport_width, viewport_height }`.
   `OriginSet` is sorted/deduplicated, capped at 16;
   `FrameOrigin` is `Tuple(serialized http(s) origin)` or
   explicit `Opaque` (never the string `"null"`).
   `TaintFlags` is manual bitflags (no new dependency):
   hidden / camouflaged / password / region-redacted /
   cross-origin-subresource / aria-hidden. Regions are
   capped at 256. `primary_origin` and the viewport
   dimensions are explicit fields beyond the original
   sketch: policy must know which origin is the document's,
   and regions must validate standalone.
   `FrameProvenance::validate` fails closed on empty/
   unsorted/over-cap/malformed origin sets, primary not in
   set, non-integer/out-of-viewport/overlapping/unsorted
   regions, unknown flag bits, and flag/list disagreement.
   Over-cap at capture time is an explicit
   `CaptureError::ProvenanceCapExceeded` — never truncation
   or partial redaction.

2. **Wrapper, not a new field.** `CapturedFramePng` keeps
   its exact shape (the append-only, sha-pinned redteam
   suite builds it literally); provenance rides beside it
   in `ProvenancedCapture`, the `ObservedSnapshot` pattern
   from ADR-0070. `FramePngCapture` carries the wrapper:
   an IPC shape change, renderer and shell ship together,
   no mixed-version compatibility promised.

3. **Renderer computes regions from the capture's own
   layout tree** (`layout::redaction`): every box whose
   text the honesty gate rejects (same
   `check_visual_honesty`, same thresholds — not weakened),
   password fields, and `aria-hidden` boxes with painted
   geometry produce a viewport region after scroll +
   ancestor clipping, quantized outward to a coarse
   fixed mask (64px origin grid, width in whole 256px
   buckets, height in 64px rows — loop 2: the 16px grid
   still leaked automatic/inline/wrapping geometry;
   secret swaps now produce the identical mask, pinned
   by tests), overlap-merged via a spatial grid over at
   most 1024 candidates with merged-away IDs removed
   from the index and an explicit work budget (over-cap
   or over-budget fails closed to the whole viewport),
   canonically sorted by
   `(y, x, height, width)`. `display:none` /
   `visibility:hidden` paint nothing, so they set flags
   without regions. Flags are document-level facts at the
   capture epoch; regions are viewport geometry. Orphaned
   (detached) boxes are excluded. A non-finite rect fails
   closed to the whole viewport, which policy then denies
   as over-area. Same tree + viewport + scroll → same
   regions → same PNG, byte for byte.

4. **Redaction is the last paint.**
   `build_display_list_with_redaction` shares one paint
   list between region computation and painting, then
   appends an opaque black fill per region after every
   clip is closed — page paint, top-layer included, cannot
   cover or clip it. No new `DisplayOp`. The plain
   `build_display_list` stays unredacted for host-side
   fixture/golden comparison only (clean-page PNG and
   golden baselines unchanged, no promotion); it must not
   produce agent-facing frames, and the only agent capture
   path (`tab_renderer::capture_frame_png`) uses the
   redacted variant. Tainted text still does not paint
   *and* its region is closed (defense in depth).

5. **Receive-side hard-deny in `PolicyEngine`.**
   `evaluate_frame_provenance` runs in the tab client
   before a frame reaches any consumer: provenance epochs
   must equal the capture's named pair
   (`StaleSnapshotEpoch` / `StaleLayoutPaintEpoch`),
   provenance must validate
   (`FrameProvenanceInconsistent`), the primary origin
   must be the snapshot origin at request time, the task
   origin, or allow-listed, and never block-listed
   (`FrameOriginNotAllowed`, no origin string in the
   error), and redacted area must not exceed 50% of the
   viewport (`FrameRedactionTooLarge`). No
   deliver-with-warning path; request-side
   `evaluate_capture` is unchanged.

6. **`VerifiedFrame` carries provenance read-only.**
   `from_provenanced_capture` validates provenance +
   epoch agreement on top of the existing sha/dimension
   checks; `provenance()` / `taint_flags()` /
   `redacted_regions()` are accessors, and
   `visual_diff_verified` reports both provenances
   (host-side). Legacy `from_capture` remains for the
   redteam suite's literal captures and yields *no*
   provenance — unverified, never "clean". The sha still
   covers only the PNG: provenance is consistency- and
   policy-checked, not cryptographically bound to the
   pixels (the renderer produces both either way; what is
   guarded is consistency + policy, not renderer honesty).

7. **LLM metadata is flags + numbers only.**
   `VerifiedFrame::llm_metadata` exposes flag names,
   redacted-region count, and epochs. Rects and origins
   stay host-side: a rect leaks hidden content's
   position/size, an origin leaks navigation targets.
   Nothing here enters `NonceFramer`.

8. **Origin set is honest about subresources.** The
   renderer fetches only the document (no subresource
   loader), so the set holds exactly the primary origin
   and `CROSS_ORIGIN_SUBRESOURCE` is never set today.
   The set/flag/validation contract is what a future
   loader must fill; including unloaded `img src` origins
   was rejected as both false and leaking.

## Consequences

- Swapping a hidden/camouflaged secret or a password
  value changes neither the PNG nor the provenance
  (redteam, append-only); a tainted overlay's region is
  redacted and its target stays non-actionable; forged
  provenance (origin swapped in IPC) hard-denies.
- A page that is mostly tainted geometry (>50% redacted)
  yields no frame at all instead of a half-black one;
  the flags/counts make heavy redaction visible rather
  than silent.
- Password fields and `aria-hidden` regions now paint
  black in agent captures. That is the intended cost:
  their geometry was information.
- Nothing loosens `PolicyEngine` (new denials only),
  `NonceFramer`, `TaintFilter` thresholds,
  `DomEpoch`/`LayoutPaintEpoch`, or the
  `js_runtime`-only-in-`tab_renderer` rule.
- Loop 2 (Dot 89/100): one shared actual-PNG
  verification path (`verify_provenanced_capture` —
  dimensions + checksum + decode) for every capture
  consumer including headless; explicit default-port
  origins (`https://host:443`, `http://host:80`)
  refused as non-canonical.
- 31 new tests; workspace 497 -> 528 tests.
