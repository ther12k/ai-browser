# Rust supply-chain governance

The Supply chain workflow runs on pull requests, pushes, and weekly on the
default branch. `Dependency policy` checks the locked workspace graph with all
features for advisories, bans, licenses, and sources. `RustSec audit` checks
`Cargo.lock` and fails on vulnerabilities and unignored warnings. Neither job
allows failures. Maintainers triage failed scheduled runs even when no code has
changed.

Require both checks in the main-branch ruleset. Passing CI is not approval to
add a dependency: the maintainer must also verify Dot sign-off for changes
covered by the review gate below. Repeat review after a dependency change to
an already-reviewed PR.

## New-dependency review gate

For a new direct dependency or a change that introduces new transitive
packages, attaches a new source, or enables new features, put the following
evidence in the PR before requesting Dot review:

- [ ] Explain why the dependency is needed and what alternatives were considered,
  including using the standard library or an existing dependency.
- [ ] Identify its registry/source and license expression. Confirm an approved
  license choice, review any obligations, and update `THIRD_PARTY_NOTICES` if
  needed. Do not add a license to the allowlist just to make a PR pass.
- [ ] Review advisories and maintenance status, including proc macros and build
  scripts. Link the evidence and any separately reviewed exception.
- [ ] Enable only the features needed. Disable default features when practical
  and describe any new native, build-time, or platform-specific dependencies.
- [ ] Review the lockfile diff: versions, sources, checksums, new and removed
  packages, and unexpected transitive changes. Explain duplicate versions
  introduced by the change.
- [ ] Record Dot sign-off on the final dependency and lockfile diff before merge.

## Lockfile policy

Commit `Cargo.lock` and review every change to it, including version-only
updates. Pair an intentional lockfile refresh with its manifest change or a
documented dependency update. Use `--locked` for Cargo commands that resolve
the workspace graph in CI and for verification, except the deliberate lockfile
refresh itself. `cargo audit` reads the existing lockfile without resolving or
rewriting it.

Crates.io is the only permitted external source. Registry version wildcards are
denied; local path dependency declarations are permitted. Multiple versions
are reported for review rather than categorically blocked. License policy
applies to third-party and publishable workspace crates; the private-workspace
exemption is not a third-party license waiver.

## Advisory exceptions

Prefer upgrading or removing the affected package. If neither is feasible,
open a reviewed triage PR for each specific RustSec ID. Record the affected
version and dependency paths, relevant exposure, attempted remediation, why
temporary acceptance is justified, the accountable owner, review date,
expiry, and an event that triggers earlier re-review or removal. Use UTC dates
and a maximum 90-day window. The expiry date is the first day the exception
is no longer valid. An expired or mismatched exception fails CI. Remove both
entries once they are no longer needed; any renewal requires fresh evidence
and review, not an automatic date extension.

Add the same ID to `deny.toml` and `.cargo/audit.toml`. In `deny.toml` use
`reason | owner=... | reviewed=YYYY-MM-DD | expires=YYYY-MM-DD | trigger=...`
as the `reason` value. Mirror the rationale and dates in the audit comments.
Do not replace an ID with a crate-wide or warning-class exemption.

Triage log, starting with the 2026-12-14 RustSec scan and later advisories as dated in each row:

| Advisory | Observed dependency path | Decision |
| --- | --- | --- |
| RUSTSEC-2024-0436 | `paste` 1.0.15 via `boa_string` and `metal` | Unmaintained build-time proc macro. Temporarily accept; recheck on Boa or metal upgrades. Build-time execution is not risk-free. |
| RUSTSEC-2026-0192 | `ttf-parser` 0.25.1 via `fontdue` and `ab_glyph` | Unmaintained font parser. No removal in this change; recheck on `fontdue`, `ab_glyph`, or `egui` upgrades. |
| RUSTSEC-2023-0089 and RUSTSEC-2026-0574 through RUSTSEC-2026-0582 | `atomic-polyfill` 1.0.3 and `heapless` 0.7.17 via postcard's default features | Removed the dependency path by disabling postcard's default features while retaining `use-std` (also dropped `byteorder`, `critical-section`, `hash32`, `spin`). The postcard encoding is unchanged. |
| RUSTSEC-2026-0724 | `zbus` 4.4.0 via `secret-service` (keyring weak feature dep, #147) | Lockfile-only; async stack not selected/compiled/linked (locked-graph check proves no async zbus). Temporarily accept with expiry 2027-02-12; recheck on keyring upgrades. |
| RUSTSEC-2026-0752 | `zbus` 4.4.0 via `secret-service` (keyring weak feature dep, #147, tracking #250) | Lockfile-only; async stack not selected/compiled/linked (locked-graph check proves no async zbus). Patched zbus ^5.19.3 or >=6.12.0 is not reachable without a keyring/secret-service major upgrade. Temporarily accept through 2027-02-12; recheck on keyring upgrades. |
| RUSTSEC-2026-0740 | `zbus` 4.4.0 via `secret-service` (keyring weak feature dep, #147, tracking #250) | Lockfile-only; async stack not selected/compiled/linked (locked-graph check proves no async zbus). Patched zbus ^5.19.2 or >=6.10.0 is not reachable without a keyring/secret-service major upgrade. Temporarily accept through 2027-02-12; recheck on keyring upgrades. |
| RUSTSEC-2026-0741 | `zvariant` 4.2.0 via `zbus`/`secret-service` (keyring weak feature dep, #147, tracking #250) | Lockfile-only; async stack not selected/compiled/linked (locked-graph check proves no async zbus). Patched zvariant >=5.15.2 is not reachable without a keyring/secret-service major upgrade. Temporarily accept through 2027-02-12; recheck on keyring upgrades. |
| Yanked crate (no RustSec ID) | `owned_ttf_parser` 0.25.1 via `ab_glyph` | Updated to 0.25.3 with ab_glyph 0.2.32→0.2.33 (0.2.32 does not compile against 0.25.3) in the same lockfile change; `yanked = "deny"` keeps this class failing. |

License note: `epaint_default_fonts` is `(MIT OR Apache-2.0) AND OFL-1.1
AND LicenseRef-UFL-1.0`; the UFL term is accepted only through a
crate-scoped, version-scoped `exceptions` entry in `deny.toml`, not the
global allowlist. Workspace crates set `publish = false` (they are not
published), which is what scopes the private/path-dependency treatment
to this workspace.

## Enforcement status and bootstrap

The workflow executes on every PR/push and weekly, and this repository's
merge gate (Dot ≥90 + CI green at exact head) treats a red Supply chain
job as blocking. That is process enforcement, not yet GitHub-enforced:
at #140 landing, the repository rulesets list was empty and classic
branch protection was not verifiable from the available tooling, and no
settings change was made without owner authorization. Bootstrap step for
the owner (Rizky), to make enforcement mechanical: in GitHub Settings →
Rules → Rulesets, add a ruleset for `main` requiring status checks
`Dependency policy`, `RustSec audit`, and `Check, Test & Build` (strict,
exact head), then verify with a throwaway PR that a red supply-chain job
blocks merge and record the ruleset ID + date here. Until that evidence
exists, do not claim GitHub-enforced required checks; claim only
CI-executed + merge-gate-enforced.

## Failing-control evidence

Verified 2026-12-14 locally (cargo-deny 0.22.3, cargo-audit 0.23.0,
RustSec DB 1645 advisories) and in CI (Supply chain workflow success on
PR #164): clean `cargo deny check all` (advisories/bans/licenses/sources
ok) and `cargo audit --deny warnings` exit 0; removing the paste ignore
makes audit exit 1 naming RUSTSEC-2024-0436; emptying the license
allowlist makes deny exit 4 with rejected licenses; an expired exception
makes the expiry checker exit 1. Re-run these three controls after any
config change and record exits in the PR.

## Local verification

Use Python 3.11 or later and the reviewed CLI versions, `cargo-deny` 0.22.3
and `cargo-audit` 0.23.0. Install the pinned versions or use their verified
release binaries:

```sh
cargo install --locked cargo-deny --version 0.22.3
cargo install --locked cargo-audit --version 0.23.0

python3 .github/scripts/check-supply-chain-exceptions.py
cargo deny --locked --workspace --all-features check all
cargo audit --deny warnings
```

Both tool versions are explicit in CI (cargo-deny 0.22.3, cargo-audit
0.23.0, matching the local baseline) and workflow actions are pinned to
reviewed commit SHAs. The CI logs are the reports for all four deny
checks and the RustSec audit. Include tool versions, database snapshot
or fetch date, dependency paths, and relevant output when recording a
triage decision.

## Rollback (R4b)

If the CI integration itself regresses, use a reviewed revert to the last
known-good CI/oracle configuration. Record the failure and the conditions for
re-enabling the checks. If required check names must change, coordinate the
ruleset change with the revert and keep equivalent manual checks and Dot
review in place until the checks are restored. Do not loosen a threshold,
expand the allowlist, suppress a warning class, or add an ignore merely to
make CI pass. A real advisory finding is a remediation or bounded triage
case, not a reason to roll back the gate.
