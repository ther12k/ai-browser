# ADR-0001: Process Isolation — Privileged browser_shell vs Sandboxed tab_renderer

- Status: Accepted
- Date: 2026-12-11 (retrospective; decision made during Task 01)
- Deciders: Rizky, Gemini (orchestrator), Muse
- Related: Task 01 / commit 8bd1b98

## Context

A browser that runs web content must assume the renderer can be
compromised. The workspace therefore separates a privileged shell from an
unprivileged renderer process, so a renderer compromise cannot directly
reach the shell's capabilities (network, filesystem, AI provider).

## Decision

Two binaries: `browser_shell` (privileged) and `tab_renderer`
(sandboxed). They share only the `ipc_proto` contract crate — typed IPC
messages, no shared mutable state, no direct function calls across the
boundary. The workspace is a Cargo workspace with 7 library crates
(`ipc_proto`, `net`, `dom_css`, `layout`, `js_runtime`, `compositor`,
`ai_bridge`) and the 2 binaries. `js_runtime` lives only in
`tab_renderer`; `ai_bridge` is dev-only for `tab_renderer`.

## Consequences

- A renderer compromise is contained to the tab process; the shell mediates
  all privileged operations through the IPC contract.
- Cross-process features cost an IPC round trip and a typed message
  definition; this is accepted as the price of the boundary.
- Test impact: Task 01 baseline 8 tests, including the two-process
  live-HTTP E2E shape that later tasks build on. `browser_shell` has only
  been compiled and headless-tested in this VM (no display); it has never
  been launched headed here.

## Alternatives considered

- Single-process browser: rejected — no containment for compromised web
  content.
- Shared-memory frame passing without a typed contract: rejected — the
  typed `ipc_proto` contract is what makes the boundary reviewable.

## References

- `~/workspace/ai-browser-task01/TASK01-RESULT.md`
- Architecture export: `~/workspace/ai-browser-task16/gemini-export.txt`
  (Gemini thread export PDF, 142 pages)
