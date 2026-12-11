# ADR-0002: Typed IPC, DomEpoch Optimistic Concurrency, TaintedText

- Status: Accepted
- Date: 2026-12-11 (retrospective; decision made during Tasks 01–02)
- Deciders: Rizky, Gemini (orchestrator), Muse
- Related: Tasks 01–02 / commit 8bd1b98

## Context

IPC between the shell and the renderer carries DOM observations and
actions. Two failure modes had to be designed out from the start:
stale observations racing with later mutations (TOCTOU), and untrusted
page text being treated as trusted instructions or data.

## Decision

- **Typed IPC:** all shell↔renderer traffic goes through `ipc_proto`
  message types with correlation ids; `GatedTabClient` (Task 02) is the
  single client the shell uses, with fail-fast RPC timeouts and
  crash-resilience (Task 08).
- **DomEpoch:** every DOM snapshot carries a monotonically increasing
  epoch. An action that arrives with a stale epoch is rejected
  (EpochExpired) instead of being applied to a document it no longer
  describes. The subagent falls back to a full snapshot on EpochExpired.
- **TaintedText:** text originating from a page is tainted; it may be
  displayed but never executed, never used as an instruction, and never
  exfiltrated through a channel it did not come from (see ADR-0003).

## Consequences

- TOCTOU races between observation and action are detected, not silently
  applied; the redteam suite includes an async-modal TOCTOU test.
- Epoch handling is a hard invariant: DomEpoch checks are never weakened.
- Test impact: Task 02 took the workspace to 9 tests (IPC correlation +
  GatedTabClient); Task 08 added crash-resilience and timeouts (22 tests).

## Alternatives considered

- Untyped byte-stream IPC: rejected — correlation and epoch checks need
  structure.
- Locking the DOM for the whole observation→action round trip: rejected —
  blocks rendering and still leaves the trust question unanswered.

## References

- `~/workspace/ai-browser-task02/TASK02-RESULT.md`
- `~/workspace/ai-browser-task08/TASK08-RESULT.md`
