# ADR-0124: Linux virtual-display headed proof in CI

**Status:** Accepted
**Refs:** #135, #143, #136, ADR-0121, ADR-0123

## Context

The Windows real-display proof path needs a disposable
isolated environment (ADR-0123) and a physical PC session,
which is not always available. On Linux the shipped
renderer applies the real OS sandbox, so the shipped pair
can run headed without any test-only exception — the only
missing piece in CI is a display and input.

## Decision

- **Shipped pair, real sandbox.** CI builds
  `browser_shell` + `tab_renderer` with default features
  (`--locked`, no `isolated-headed-proof-test-only`) and
  runs them under Xvfb. `proof_started` must record
  `build_kind: shipped`, `sandbox_mode: os_sandbox`,
  `os: linux`; the harness validation already enforces
  this combination.
- **Automated OS input, honestly labeled.**
  `scripts/headed_proof.py --input-driver xdotool` injects
  X11 pointer/key/wheel events from outside the shell
  process (click proof button, type `proof`, scroll,
  submit, close) and records `input_driver: xdotool` in
  the manifest. The driver is restricted to Linux +
  `--display-kind virtual`; it can never produce
  real-display evidence.
- **Virtual verdict only.** A passing run is
  `virtual_pass_not_real_proof`. It does not close
  #135/#143 (real display, human operator, visual review
  still required), does not prove S1/G-REAL (#136), and
  the display is a virtual framebuffer with software GL,
  not physical hardware.
- **Evidence artifact.** The workflow uploads the proof
  directory (manifest, per-run JSONL, result JSON,
  screenshots) and gates on the harness exit code; a
  failed checkpoint fails the job with evidence retained.

## Consequences

Every PR gets headed window/GPU/navigation/input/submit
regression evidence on the shipped Linux build. Physical
display, human input timing, and real GPU behaviour remain
unproven until the operator runbook in
`docs/headed-proof.md` passes on real hardware.
