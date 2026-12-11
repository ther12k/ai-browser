# ADR-0003: Defense-in-Depth — PolicyEngine + NonceFramer + TaintFilter

- Status: Accepted
- Date: 2026-12-11 (retrospective; decision made during Tasks 01, 04–07)
- Deciders: Rizky, Gemini (orchestrator), Muse
- Related: Tasks 01, 04–07 / commit 8bd1b98

## Context

Web content is adversarial input. The browser must not let a page
exfiltrate secrets, smuggle instructions into the AI layer, or inject
hidden content that the user cannot see but the agent acts on.

## Decision

Three independent layers, all hard invariants (never weakened):

- **PolicyEngine:** decides what a page may do — blocks dangerous URL
  schemes, gates secret-text exfiltration, blocks password fields from
  ever appearing in GET queries (Task 13 later relied on this).
- **NonceFramer:** frames AI observations with nonces and enforces a
  token budget; prevents nonce-delimiter breakout so page text cannot
  forge a frame boundary.
- **TaintFilter (TaintFilterConfig):** rejects hidden CSS injection,
  white-on-white and alpha-camouflaged text, and strips unicode tag
  smuggling and zero-width controls, so content invisible to the user is
  never presented to the agent as visible content.

## Consequences

- `crates/ai_bridge/tests/redteam_security.rs` is append-only and
  non-weakening: new attacks get a regression test; existing tests are
  never loosened. 7 redteam tests in the Task 01 baseline, 8/8 green
  throughout Tasks 13–17.
- Every feature that touches page text must pass the taint filter; the
  `<style>` cascade (Task 16) and class toggling (Task 18) are verified
  through it in real two-process tests.
- The 0-warnings gate started with Task 04, so security-adjacent code is
  also warning-free.

## Alternatives considered

- A single filter at the AI-bridge boundary only: rejected — a page can
  reach the DOM, layout, and IPC layers before the bridge; each layer
  needs its own check.
- Allow-listing page text as trusted after sanitisation: rejected —
  sanitisation is lossy; taint is carried, not removed.

## References

- `~/workspace/ai-browser-task01/TASK01-RESULT.md` (redteam 7 tests)
- `~/workspace/ai-browser-task04/TASK04-RESULT.md` (0-warnings gate)
- `~/workspace/ai-browser-task07/TASK07-RESULT.md`
