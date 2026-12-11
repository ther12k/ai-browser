# ADR index — A Browser

Rule (Rizky, 2026-12-11): every update creates an ADR, plus a changelog
entry. Best practice on every feature, test framework on every feature
(the standing 3-tier test standard: Tier 1 unit, Tier 2 mock-peer IPC,
Tier 3 real two-process + local HTTP; redteam_security append-only;
0-warnings gate).

## ADRs

| ADR | Title | Status |
| --- | --- | --- |
| 0001 | Process isolation: privileged browser_shell vs sandboxed tab_renderer, sharing only ipc_proto | Accepted 2026-12-11 (retrospective, from Task 01 + architecture) |
| 0002 | Typed IPC, DomEpoch optimistic concurrency, TaintedText | Accepted 2026-12-11 (retrospective, Tasks 01–02) |
| 0003 | Defense-in-depth: PolicyEngine + NonceFramer + TaintFilter | Accepted 2026-12-11 (retrospective, Tasks 01, 04–07, redteam) |
| 0004 | wgpu 24 -> 23 downgrade for egui-wgpu 0.30 | Accepted 2026-12-11 (retrospective, Task 03) |
| 0005 | Three-tier test design standard (no external URLs, no sleeps, 0 warnings) | Accepted 2026-12-11 (retrospective, Task 08, Neon design 2026-12-11 07:08 WIB) |
| 0006 | GitHub flow: pull request, one commit per task, Rizky reviews with Dot, no merge without approval | Accepted 2026-12-11 (Rizky "I approve", per Gemini recommendations) — scope updated to Tasks 13–18, two PRs (13–15 then 16–18), merge-commit rule with Gemini nuance; repo-settings change (disable squash/rebase) still to apply on GitHub, pending fine-grained token |

| 0007 | Dynamic DOM (createElement/appendChild/remove) + SemanticDiff added/removed | Accepted 2026-12-11 (Task 17) |
| 0008 | Connected-tree getElementById + querySelector + class toggling | Accepted 2026-12-11 (Task 18, Gemini approved 09:15 WIB) |
| 0038 | Parent-first style resolution + statement-form at-rule handling (PR #5 review 1/3) | Accepted 2026-12-11 (Dot review 1/3, 78/100) |

ADRs 0009–0011 follow in later PRs: 0009 addEventListener (Task 19),
0010 getInnerText / this-binding (Task 20), 0011 preventDefault /
removeEventListener (Task 21). ADRs 0009–0037 are reserved for Tasks 19–47
(PRs 3–9); 0038 is the next free number after that range and was taken by
this review fix, so future task ADRs continue from 0039.

## How it works going forward

- One ADR per architecturally significant update, in `docs/adr/NNNN-title.md`,
  using the ADR template (Context → Decision → Consequences, with Deciders /
  Alternatives / References).
- Every task also gets a `CHANGELOG.md` entry under Unreleased, moved to a
  version/release entry when merged.
- ADR + changelog for a task go in their own docs commit (`docs: ADR-XXXX ...`),
  never bundled into the task's code commit — per the one-commit-per-task rule.
- ADRs are append-only history: never rewrite a decision, supersede it with
  a new ADR.
