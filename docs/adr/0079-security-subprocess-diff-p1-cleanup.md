# ADR-0079: Security, subprocess & diff P1 cleanup

Status: accepted (Gemini Neon 93/100 residual P1s, closes #100)
Date: 2026-12-13

## Context

Gemini Neon re-review of PR #93–#99 (93/100 Conditional
PASS, main `eb223d1`, CI verified green before starting)
promoted five residuals to P1 before feature expansion:
deserialized inbound origin validation unproven with a
narrow redteam test; a crate-private unchecked
`VerifiedFrame` constructor relying on caller discipline;
external `kill` commands without their own timeout and
ESRCH detection via English stderr; form raster clipping
asserted at border-box rather than content-box; and no
explicit proof that layout-only / readonly-only changes
surface in `diff_since_observed`.

## Decision

1. **Inbound origins must be canonical round-trips.**
   `FrameProvenance::validate` no longer shape-checks a
   tuple origin with a hand-rolled parser; the string
   must equal `FrameOrigin::of_url`'s output exactly
   (plus the length cap). Every non-canonical spelling
   `url` would normalize away — default port, host case,
   numeric-IP forms (`127.000.0.1`, `0x7f.1`), userinfo,
   paths, non-ASCII hosts — refuses as
   `ProvenanceError::MalformedOrigin`, so a deserialized
   origin cannot compare unequal to the snapshot /
   allow-list spelling at the policy gate. Redteam
   (append-only) now proves the full policy-denial path
   for both a deserialized non-canonical origin and a
   fine-grained redaction region.

2. **Verification is a type, not caller discipline.**
   `VerifiedProvenancedCapture` wraps a capture with
   private fields; its only constructor is `verify()`.
   `VerifiedFrame::from_verified_provenanced_capture`
   takes that token, so an unverified capture cannot
   reach the just-verified fast path from any crate.
   The tab client keeps the token through the provenance
   policy gate; PNG sha256 + decode still run exactly
   once (ADR-0077).

3. **Oracle cleanup spawns no external `kill`.**
   Process-group signalling is `libc::kill(-pgid, …)`
   (unix-only dependency, already in the lockfile via
   transitive deps); liveness classification is by OS
   errno — only ESRCH means gone, EPERM/anything else
   fails closed. Group kill, leader reap, group-gone
   verification, and reader confirmation share one
   5s cleanup deadline instead of stacking per-step
   timeouts. Non-unix keeps the bounded child kill.

4. **Form clipping is asserted at the content box.**
   The raster test uses explicit padding + border and
   requires every dark pixel to be inside the content
   box or on the border frame — glyph spill into the
   padding ring on any side fails.

5. **Diff proof on the real pipeline.** A layout test
   parses, lays out, extracts, and commits through
   `commit_observed`: a layout-only viewport resize
   (same DOM epoch) and a readonly-only attribute flip
   both surface exactly the input as an updated node in
   `diff_since_observed`.

## Consequences

- Nothing loosens `PolicyEngine` (denials only),
  `NonceFramer`, `TaintFilterConfig`, `DomEpoch`, or
  oracle thresholds. Parley remains deferred.
- One new direct dependency: `libc` 0.2, unix-only, in
  `diff_harness` (dev/oracle path, not the renderer).
- Tests 605 -> 608.
