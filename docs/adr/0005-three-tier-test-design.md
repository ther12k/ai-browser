# ADR-0005: Three-Tier Test Design Standard

- Status: Accepted
- Date: 2026-12-11 (retrospective; Gemini/Neon design issued during Task 08,
  07:08 WIB; binding from Task 08 onward)
- Deciders: Rizky, Gemini (orchestrator, Neon design), Muse
- Related: Tasks 08–21 / commit 8bd1b98 and later
- Reference: `~/workspace/ai-browser-test-design.md`

## Context

Early tasks each invented their own test shape. That made test counts
hard to compare, let flaky waits and external-network dependence creep in,
and gave no rule for which layer a new test belongs to.

## Decision

Three tiers, binding for every task from Task 08 onward:

- **Tier 1 — In-Process Unit & Component:** direct Rust structs; no child
  processes, no TCP sockets, no disk I/O.
- **Tier 2 — Mock-Peer IPC Integration:** `GatedTabClient` + loopback
  `127.0.0.1:0` + deterministic mock `LlmProvider`.
- **Tier 3 — Real Two-Process + Local HTTP E2E:** real `tab_renderer`
  via `env!("CARGO_BIN_EXE_tab_renderer")` + `GatedTabClient` + local
  HTTP on `127.0.0.1:0`. No external network, no real cloud LLM keys,
  no arbitrary `sleep()` waits.

Rules: never hit external internet URLs in automated tests; test names
`<subject>_<scenario>_<expected_outcome>` in snake_case; tiny local
fixtures; invariant coverage, not line percentage; every new feature
needs 1 happy-path + 1 failure/boundary test; every bug/panic requires
a regression test; `redteam_security.rs` is append-only/non-weakening;
zero fixed sleeps, short timeouts, unique per-test SHM dirs with
cleanup; strict 0-warning gate (`RUSTFLAGS: "-D warnings"` in CI).

## Consequences

- Test counts became comparable anchors across tasks (34 → 38 → 41 → 44
  → 48 → 52 → 56 → 60 → 63 → 66 for Tasks 12–21), which is what makes
  the per-task commit reconstruction verifiable.
- No flaky network or timing failures in the suite; the whole workspace
  suite runs locally with no external dependency.
- The standard is a hard gate: a task is not complete until its tests
  pass at every tier it touches, with 0 warnings.

## Alternatives considered

- One flat integration suite against a live server: rejected — depends on
  external network and cannot run in CI without a fixture server.
- Coverage-percentage target: rejected — invariant coverage (every new
  feature + every bug gets its tests) is the binding measure, not a
  percentage.

## References

- `~/workspace/ai-browser-test-design.md`
- `~/workspace/ai-browser-task08/TASK08-RESULT.md`
