# ADR-0101: Failure recovery — crash, timeout, malformed IPC

**Status:** Accepted
**Closes:** #142

## Context

Fase 1 failure recovery: renderer crash, timeout, malformed IPC,
and tab close during a pending action must not corrupt other
tabs/sessions; stale actions are rejected. Building blocks already
landed: reader-loop pending drain + disconnect marking, bounded
RPC timeout with waiter cleanup (#137 admission), IPC admission/
limits + fuzz corpus (ADR-0097), DomEpoch-bound stale rejection.

## Decision / proof

This slice adds the missing cross-tab recovery proofs; no
production behavior change was needed:

- Tier3: two real renderers (tabs 41/42). Tab A navigates to a
  slow origin (connection accepted, never responds — genuinely
  pending), then the owner closes A (Shutdown frame + terminate the owned child; no tab registry exists yet, that is #145). The pending navigation fails fast
  (<2s, not the RPC timeout), only A disconnects, tab B's
  document/epoch are unchanged and B still answers snapshots,
  and a stale-epoch action on B is still rejected.
- Tier2: a peer sending malformed IPC bytes disconnects only its
  own client (pending RPC fails fast, marked disconnected)
  while a second client against a healthy mock renderer keeps
  working at its epoch.
- Existing proofs retained: single-tab crash fails fast
  (`renderer_crash_fails_subsequent_rpcs_fast`), stalled peer
  timeout is not a disconnect and cleans its waiter, IPC
  tamper/fuzz admission (ADR-0097).

## Consequences / not claimed

- No automatic renderer restart/recovery of the crashed tab's
  document; recovery means fail-fast + isolation, tab state is
  lost with the process. Session restore is #146/#147 scope.
- Rollback R1: revert (tests + docs only, plus a test-harness
  tab-id parameter).
