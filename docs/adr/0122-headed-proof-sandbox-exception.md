# ADR-0122: Headed-proof-only sandbox exception on non-Linux

**Status:** Accepted
**Refs:** #135, #143, #136, ADR-0096, ADR-0121

## Context

The renderer OS sandbox (ADR-0096) is Linux-only
(Landlock/seccomp); on other platforms `tab_renderer` refuses
launch, fail-closed. That made the Windows real-display headed
proof (#135/#143) impossible: the window and GPU came up, then
the renderer refused launch and the window stayed black
(phase-2 proof at main `bf93f4e`, both runs). A Windows sandbox
implementation is separate, larger work; the headed proof only
ever loads a synthetic loopback fixture named by the operator.

## Decision

Add an explicit, narrow exception, declared only by the
shell's `--headed-proof` CLI mode (ADR-0121):

- Only in `--headed-proof` mode does the shell declare
  `AI_BROWSER_SANDBOX=headed-proof-exception` in the scrubbed
  renderer spawn environment. Normal headed/headless browsing
  still declares `required`; ambient operator env and
  page/renderer input cannot trigger the exception because the
  spawn environment is cleared and rebuilt by the owner.
- The renderer honours the exception only when the
  owner-declared allowed origin is an exact loopback HTTP
  origin (`127.0.0.1`/`localhost`/`[::1]` with explicit port,
  no userinfo/path/query/fragment) — the synthetic fixture.
  Any other or missing origin refuses launch.
- On Linux nothing is waived: the real OS sandbox still
  applies in headed-proof mode.
- On non-Linux the renderer launches without an OS sandbox
  and records mode
  `headed_proof_exception_no_os_sandbox` in its startup log;
  the shell records `sandbox_mode` +
  `sandbox_exception_reason` in the `proof_started` JSONL
  event, and the harness validates/records it per run in the
  evidence manifest (`runs[].sandbox`), failing closed if a
  non-Linux run claims `os_sandbox` or omits the record.

## Consequences

- Windows headed proof can exercise window/GPU/navigation/
  frame/input/submit against the loopback fixture. It proves
  display/input behaviour only: it is **not** sandbox or S1
  confinement evidence, does not close #136, and G-REAL stays
  HOLD.
- Default behaviour is unchanged fail-closed everywhere else.
- A real Windows sandbox remains future work; when it lands,
  this exception should be removed.
