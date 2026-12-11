# Workflow — A Browser

The working rules for contributing to this repo. The full rationale and the
accepted decision record live in
[`docs/adr/0006-github-workflow-pr-per-task-review.md`](adr/0006-github-workflow-pr-per-task-review.md).
Rizky's standing rule: every update creates an ADR + a changelog entry;
every feature follows best practice and ships with tests.

## Branching

- GitHub flow, single long-lived branch: `main` is the only permanent branch.
  Every change lands via a short-lived feature branch and a pull request.
  No direct pushes to `main`, no `develop`, no release branches.
- Branch naming: `task/<n>-<slug>` for Gemini tasks
  (e.g. `task/13-form-submit`, `tasks/13-15-form-history-diff` for a
  backlog split); `<type>/<slug>` for other work (`fix/`, `docs/`, `ci/`,
  `chore/`).
- Create the branch from up-to-date `main`; one PR per branch; delete the
  branch after merge. Never reuse a merged branch name. Never force-push.

## Commits — one commit per task

Format (Conventional Commits, adapted to Gemini tasks):

```
Task <N>: <imperative summary, lowercase start, no trailing period>

<what changed, which files, verification evidence — test counts,
Gemini approval>
```

- One commit = one Gemini task (or one issue / one bug fix). Never bundle
  two tasks. If a commit matches two types, split it.
- Non-task work uses a conventional type prefix instead of the task prefix:
  `fix:`, `docs:`, `ci:`, `chore:`, `test:`, `refactor:`.
- Never rewrite published history. Fix review comments with a new commit
  on the same branch; the merge method keeps history readable without
  rewriting.

## Docs — separate `docs:` commit

- The ADR + CHANGELOG entry for an update go in a separate `docs:` commit
  in the same PR, never bundled into the task's code commit.
- One ADR per architecturally significant update, in
  `docs/adr/NNNN-title.md`, following the ADR template; the index is
  `docs/adr/README.md`. ADRs are append-only history.
- Every task also adds a `CHANGELOG.md` entry under Unreleased, moved to a
  release section when merged.

## CI — required gate

The `Check, Test & Build` job (`.github/workflows/ci.yml`) must pass on the
PR head commit: `cargo check --workspace --tests --locked`,
`cargo test --workspace --locked`, `cargo build --workspace --locked`,
`RUSTFLAGS: "-D warnings"`, Rust 1.100.1. The workspace is held to
**0 warnings** and the standing three-tier test design (see
`~/workspace/ai-browser-test-design.md`): Tier 1 in-process unit,
Tier 2 mock-peer IPC, Tier 3 real two-process + local HTTP; no external
URLs in tests, no fixed sleeps.

## Issues and labels

- Every task or issue is registered as a GitHub Issue, even when already
  done — retrospective issues for completed work are closed but stay on
  record. PRs reference their issues (`Closes #N`).
- Type labels: `task`, `bug`, `docs`, `security`, `test`, `chore`.
- Priority labels: `priority: high`, `priority: medium`, `priority: low`.
  Default priority for Gemini tasks is `medium`; security / isolation /
  IPC-boundary work is `high`.

## Review loop — Rizky via Dot

1. CI must be green on the PR head commit.
2. The PR contains one commit per task, each with the `Task N:` prefix.
3. No unrelated files, no credentials, no `Cargo.lock` churn unrelated to
   the task, no blanket `#[allow(dead_code)]` / `#[allow(unused)]`.
4. New tests exist for new behaviour and follow the standing test design.
5. Security boundaries intact: `js_runtime` only in `tab_renderer`,
   `ai_bridge` dev-only in `tab_renderer`, redteam tests green,
   PolicyEngine / NonceFramer / TaintFilterConfig / DomEpoch never
   weakened.
6. Gemini's review verdict for each task is attached (approved, with any
   noted follow-up carried to the next task).

- PRs are never merged directly. Dot reviews first and gives a score out
  of 100; **pass threshold 90/100, maximum 3 review loops per PR**.
- Merge also requires CI green and Rizky's final approval.
- If the score is still below 90 after 3 loops: stop looping and do not
  bother Rizky — ask Gemini whether there are additional fixes, apply
  them, then merge. Final decision remains merge as Rizky directs.
- Exception: a hard gate (red CI, or a security/isolation violation)
  still blocks the merge and is reported to Rizky.
- Reply to every PR comment in the PR and act on it, repeating until
  approval. Scope/product decisions raised in review escalate to Main
  instead of silently expanding the PR.

## Merge method

- Merge commits only. Squash merging is disabled in repo settings (squash
  would recreate the single-commit problem). Rebase merging is disabled
  for PRs containing multiple per-task commits; for a PR that is strictly
  1 task = 1 commit (+ its `docs:` commit), either a merge commit or a
  rebase is acceptable, merge commit preferred.
- Never merge without Rizky's review approval.

## Parallel work while a PR is in review

- While a PR is being reviewed in a loop, another task may continue only
  if it is **not related** to that PR — stricter than no shared files:
  no shared crate / IPC / test-harness touchpoints and no logical or
  behavioural overlap with what the PR changes.
- Branch the parallel task from `main`, never off the PR branch.
- If a review loop requests changes in files the running task touches,
  pause the parallel task immediately and finish the review loop first.
- Re-anchor test counts to current `main` before opening or updating the
  next PR (baselines can drift).
