# ADR-0006: GitHub Workflow — Pull Request, One Commit per Task, Owner Review

- Status: Accepted (approved by Rizky 2026-12-11, per Gemini's recommendations — see approval note below)
- Date: 2026-12-11
- Deciders: Rizky, Gemini (orchestrator), Muse

> Approval note (Rizky, 2026-12-11 "I approve"): all four workflow decisions in REPORT.md §6 approved as Gemini recommended ("approve with changes" for each): (1) merge-commit rule with Gemini's nuance (below); (2) this ADR Accepted + docs/ structure with updates; (3) split into TWO PRs (13–15 first, then 16–18) instead of one six-task PR; (4) ADR scope = CHANGELOG on every update + concise ADRs for architectural/design/security/IPC-boundary tasks, lightweight ADR or parent-ADR reference for trivial/test-only tasks. Dot reviewer still not set up — Gemini reviews in the meantime; Rizky still gives the final merge approval. Merge control until the new workflow is fully set: Muse controls merge under existing behavior (no merge without Rizky's approval, no direct push to main).
>
> Amendment (Rizky, 2026-12-11 09:45 WIB): (a) every issue is registered as a GitHub Issue even when already done — new tasks or anything, with type labels (`task`, `bug`, `docs`, `security`, `test`, `chore`) and priority labels (`priority: high/medium/low`); (b) PRs are never merged directly — Dot reviews first and gives a score; merge only when Dot's score passes (CI green and Rizky's review approval still apply). Update 2026-12-11 09:50 WIB (Rizky): Dot score pass threshold is **90/100**, maximum **3 review loops** per PR. If the score is still below 90 after 3 loops, stop looping and do not bother Rizky — ask Gemini whether there are additional fixes, apply them, then merge; final decision remains merge. Exception: a hard gate (red CI or security/isolation violation) still blocks the merge and is reported to Rizky. See decisions 9–10.
- Related: Task 11–17 (GitHub setup), PR flow decision 2026-12-11, standboard research (`~/workspace/ai-browser-workflow-research/REPORT.md`)

> Numbering per `~/workspace/ai-browser-docs/ADR-INDEX.md`: this is ADR 0006. ADR 0001–0005 and 0007 are retrospective architecture ADRs to be written from Tasks 01–17; 0008 follows Task 18. Template: `~/workspace/ai-browser-docs/ADR-TEMPLATE.md` (modelled on standboard's `docs/adr` form: Context → Decision → Consequences, with Deciders / Alternatives / References added).

## Context

1. The A Browser repo was created with a single commit `8bd1b98` containing Tasks 01–12 (54 files). Individual tasks cannot be traced, reviewed, or reverted from that history.
2. Tasks 13–18 were completed locally and left uncommitted, piling up as one diff in shared files (`bins/tab_renderer/tests/process_ipc.rs`, `crates/ai_bridge/src/tab_client.rs`, `crates/dom_css/src/lib.rs`, `crates/js_runtime/src/lib.rs`). Working checkout: `~/workspace/ai-browser-task01/work/ai-browser/`, branch `main`, 14 modified files, all `M` (as of the Tasks 13–17 audit; Tasks 18–19 add to the same diff — see the split note in decision 8).
3. Work is Gemini-orchestrated: Gemini assigns tasks, the Muse task assistant executes them, Rizky reviews. Review must happen before code reaches `main`, and Rizky reviews using Dot.
4. CI already exists (`.github/workflows/ci.yml`, job `Check, Test & Build`: `cargo check --workspace --tests --locked`, `cargo test --workspace --locked`, `cargo build --workspace --locked`, `RUSTFLAGS: "-D warnings"`, Rust 1.100.1), run #1 Success, but nothing enforces that it passes before merge.
5. Rizky's standing repo standard: every update creates an ADR + changelog entry; every feature follows best practice and ships with tests.

## Decision

1. **GitHub flow, PR-only `main`.** Every change lands via a short-lived branch and a pull request. No direct pushes to `main`.
2. **Branch naming.** `task/<n>-<slug>` for Gemini tasks (e.g. `task/13-form-submit`); `<type>/<slug>` for other work (`fix/`, `docs/`, `ci/`, `chore/`). Delete the branch after merge.
3. **One commit per task.** Format: `Task <N>: <imperative summary>`, with a body stating what changed and the test evidence. Non-task work uses a conventional type prefix (`fix:`, `docs:`, `ci:`, `test:`). Never bundle two tasks in one commit. Commit 8bd1b98 stays as history.
4. **Docs in their own commit.** The ADR + CHANGELOG entry for an update go in a separate `docs:` commit in the same PR, never bundled into the task's code commit.
5. **CI is a required gate.** The `Check, Test & Build` job must pass on the PR head commit. Branch protection on `main` requires a pull request, 1 approving review, the CI check, and resolved conversations.
6. **Review loop with Rizky via Dot.** Rizky reviews the PR; the agent replies to each comment in the PR and acts on it, repeating until he approves. Scope/product decisions raised in review escalate to Main instead of silently expanding the PR. (Update 2026-12-11: Dot reviewer not set up yet — Gemini reviews in the meantime, as it already does for each task; Rizky still gives the final merge approval, and review returns to Rizky via Dot once Dot is set up.)
7. **Merge only after approval, with a merge commit.** Never merge without Rizky's review approval. Use a merge commit so each `Task N:` commit survives verbatim; squash merging is disabled in repo settings because squash would recreate the single-commit problem. Rebase merging stays disabled for PRs containing multiple per-task commits; for a PR that is strictly 1 task = 1 commit (+ its `docs:` commit), either a merge commit or rebase is acceptable, with merge commit preferred for explicit PR linkage. (Approved 2026-12-11 per Gemini's recommendation. The repo-settings change itself — disabling squash/rebase in Settings → General → Pull Requests — is still to be applied on GitHub; it needs authentication and is pending the fine-grained token.)
8. **Commit promptly.** From Task 18 on, commit as soon as a task finishes, on its own branch. The Tasks 13–18 split is a one-time repair, not a pattern — and per Gemini's recommendation (approved 2026-12-11) it goes out as TWO PRs, not one: PR 1 Tasks 13–15, then PR 2 Tasks 16–18, each with its code commits + separate `docs:` commits. Note: Tasks 19–21 are also uncommitted in the same work dir; the split starts after Task 21 completes so the diff stays as clean as possible, and Tasks 19–21 get their own branches/PRs after the backlog PRs.
9. **Every issue registered (amendment 2026-12-11 09:45 WIB).** Every task, bug, docs change, test, or chore is a GitHub Issue — including already-done work, registered retrospectively (closed, still on record). Each issue carries a type label (`task`, `bug`, `docs`, `security`, `test`, `chore`) and a priority label (`priority: high/medium/low`; default `medium` for Gemini tasks, `high` for anything touching security/isolation/IPC boundaries). Labels are created in the repo before the first issue. Each PR references its issue (`Closes #N`).
10. **Dot review score gates merge (amendment 2026-12-11 09:45 WIB, threshold set 09:50 WIB, fallback set 09:51 WIB).** No PR is merged directly. Dot reviews first and assigns a score out of 100; **pass threshold is 90, maximum 3 review loops per PR**. Merge only when Dot's score is ≥ 90. CI green and Rizky's review approval remain required. A failing score means fix the PR and request re-review — never force-merge. If the score is still below 90 after 3 loops, stop looping and do not bother Rizky (he is sometimes busy — 09:52 WIB): ask Gemini whether there are additional fixes so it can be merged, apply them, then merge — the final decision remains merge. Exception: a hard gate (red CI or a security/isolation violation) still blocks the merge and is reported to Rizky. (Gemini remains the task-loop reviewer; Dot is the PR reviewer.)
11. **Parallel work while a PR is in review (amendment 2026-12-11 09:49 WIB, Gemini's structure confirmed 09:51 WIB, Auto).** While a PR is being reviewed in a loop, work may continue on another task that is NOT related to that PR, to avoid idling and to avoid conflicts. (a) Branching: branch the parallel task from `main`, never off the PR branch, so PR review fixes stay isolated; each task keeps its own commit on its own branch until its PR merges cleanly. (b) "Not related" bar (stricter than just "no shared files"): no shared crate/IPC/test-harness touchpoints and no logical or behavioral overlap with what the PR is changing, especially when the PR is in a Dot review loop (< 90, up to 3 loops). (c) File collision mid-review: pause the parallel task immediately, resolve the PR review items cleanly on the PR branch first, and only resume or rebase/re-scope the parallel task afterward. (d) What can break: parallel test-count baselines in task briefs can drift if a parallel task lands or edits shared test files first, and concurrent edits to shared test suites/harnesses or docs/changelogs can create merge friction — re-anchor test counts to current `main` before opening or updating the next PR.

## Consequences

- Every task is traceable, reviewable, and individually revertible (`git revert <task-commit>`).
- `main` stays green: no code lands without CI and without Rizky's approval.
- Every update leaves a written decision record (ADR) and a changelog entry, so the repo documents itself as it grows.
- Merges are slightly slower (review round-trip per PR) and history contains merge commits; accepted as the price of traceability.
- Splitting the piled-up Tasks 13–17 diff costs a one-time reconstruction effort (hunk-level staging per task, verified green after each commit).
- Test-count anchors for the split: 34 (Tasks 01–12) → 38 (Task 13) → 41 (Task 14) → 44 (Task 15) → 48 (Task 16) → 52 (Task 17), all verified from `TASKnn-RESULT.md`.

## Alternatives considered

- **Squash merge** (standboard's apparent method, `(#N)`-suffixed commits): rejected — collapses per-task commits and destroys the traceability Rizky mandated.
- **Rebase merge + require linear history**: rejected for now — rewrites SHAs, drops PR linkage; revisit only if Rizky explicitly asks for linear history.
- **One PR per task for Tasks 13–18**: rejected for the backlog only — the tasks share files and build on each other; two PRs (13–15, then 16–18), each with its code commits + separate `docs:` commits, is the practical repair (approved 2026-12-11 per Gemini). One task = one PR is the default from Task 18 on.
- **ADR for every single task, no exceptions**: narrowed (approved 2026-12-11 per Gemini) — CHANGELOG entry on every update; concise ADRs for architectural/design/security/IPC-boundary tasks; trivial/test-only tasks may use a lightweight ADR or reference the parent task's ADR. Retrospective ADRs 0001–0005 & 0007 are batch-created in a dedicated `docs:` commit alongside or right after the backlog PRs, not blocking forward progress.

## References

- Research report: `~/workspace/ai-browser-workflow-research/REPORT.md` (+ `evidence.md`)
- Example repo: https://github.com/ihalotec/standboard (workflow file, PRs, `docs/adr/0001`, `0003`, `CHANGELOG.md`)
- Standing workflow note: `~/workspace/ai-browser-github-workflow.md`
- Docs drafts: `~/workspace/ai-browser-docs/` (ADR-TEMPLATE.md, ADR-INDEX.md, CHANGELOG.md)
- Test standard: `~/workspace/ai-browser-test-design.md`
