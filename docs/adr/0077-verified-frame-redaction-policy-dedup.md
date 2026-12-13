# ADR-0077: VerifiedFrame redaction policy + dedup

Status: accepted (Gemini sequence slice 3, PR #97, closes #96)
Date: 2026-12-13

## Context

Gemini Neon (91/100 Conditional PASS on #86–#90) left
three VerifiedFrame residuals from ADR-0072: coarse
redaction geometry still discloses position/size in
64/256/64px steps with the policy living only in the
renderer's quantizer; PNG verification ran redundantly
(sha256 + decode twice on the agent path); and URL
origin normalization existed in three copies — renderer
provenance, policy snapshot origin, and a naive
`split("://")` in headless that kept userinfo, default
ports, and host case, so the allow-listed origin could
differ in spelling from the origin policy compares.

## Decision

1. **Coarse disclosure policy is a shared, enforced
   contract.** `REDACTION_GRID_PX` (64) and
   `REDACTION_WIDTH_BUCKET_PX` (256) move to
   `ipc_proto::types`; `layout::redaction` quantizes to
   them and `FrameProvenance::validate` refuses finer
   geometry on receipt (`ProvenanceError::RegionNotCoarse`):
   origin on the 64px grid, width a whole 256px bucket,
   height a whole 64px row, with a viewport-edge clip
   exception (an edge reveals the viewport, not the
   secret; the whole-viewport fail-closed mask stays
   valid and is denied by the area gate as before).
   Merged unions are re-quantized outward in the merge
   loop, so legitimate renderer output always conforms
   — merging two offset bucket masks no longer yields
   a 448px union that both leaks finer geometry and
   would fail validation. Disclosure budget, stated
   plainly: position to 64px, width to 256px steps,
   height to 64px rows, region count exact in LLM
   metadata, rects/origins host-only. Finer than that
   is now unrepresentable in a valid provenance.

2. **PNG verification runs exactly once per capture.**
   `VerifiedFrame::from_provenanced_capture` no longer
   routes through `from_capture` after
   `verify_provenanced_capture` (which already includes
   sha256 + decode). `capture_verified_frame_png` uses
   a crate-private `from_verified_provenanced_capture`
   immediately after `capture_frame_png` ran the shared
   verification and provenance policy gate. The public
   constructor still verifies; only the crate-internal
   just-verified path skips the second pass. No check
   is removed — each capture is verified once at the
   trust boundary instead of twice.

3. **One origin normalization path.**
   `FrameOrigin::of_url` in `ipc_proto` (new `url`
   dependency, already a workspace dependency
   elsewhere) is the only frame-origin parser: tuple
   origin with default port omitted, host lowercased,
   userinfo dropped for http/https; explicit `Opaque`
   otherwise. Renderer provenance, policy
   snapshot-origin comparison, and the headless
   allow-list all use it; the three local parsers are
   deleted. Navigation origin comparisons in policy
   keep their existing semantics (not frame origins).

## Consequences

- Forged fine-grained regions hard-deny as
  `FrameProvenanceInconsistent(RegionNotCoarse)`
  (redteam, append-only); secret swaps still produce
  identical masks/PNG/provenance.
- Agent capture pays one sha256 + one PNG decode.
- Origin spellings (`https://USER@BANK.example:443/…`)
  compare equal to the canonical origin everywhere,
  closing the headless allow-list spelling gap.
- Nothing loosens `PolicyEngine` (new denial only),
  `NonceFramer`, `TaintFilter` thresholds, or epochs.
- Tests 599 -> 603.
