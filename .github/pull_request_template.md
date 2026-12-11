## Task / issue

<!-- Gemini task number, or issue link. Example: Task 18 -->

## What changed

<!-- One bullet per commit; keep it short -->

## Verification

- [ ] `cargo check --workspace --tests --locked` — 0 warnings
- [ ] `cargo test --workspace --locked` — ___ passed, 0 failed (baseline ___ + ___ new)
- [ ] `cargo build --workspace --locked` — exit 0
- [ ] Gemini review: approved / pending (Neon, then Auto)
- [ ] ADR written (`docs/adr/NNNN-...md`) + CHANGELOG entry under Unreleased, in a separate `docs:` commit
- [ ] No unrelated files changed; no secrets in diff; no blanket `#[allow]`

## Review notes for Rizky

<!-- Anything Dot should look at first, or a known limitation -->
