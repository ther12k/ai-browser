# Headed proof runbook — #135 H1 + #143 H2

This prepares and runs the real-display proof for the headed
`browser_shell`. It does not by itself prove H1/H2: proof exists
only after the interactive sequence below passes on a real
display, twice, and the screenshots are visually reviewed.

## What is proven by each part

- `browser_shell --headed-proof` proves the native window was
  created, wgpu initialized, the loopback fixture navigated,
  a renderer frame was received, the surface presented, human
  input was forwarded, and shutdown completed. Its JSONL log
  deliberately does not contain typed characters or screenshots.
- `scripts/headed_proof.py` serves the synthetic fixture,
  captures full-screen OS-level screenshots from outside the
  shell process, guides real operator input, repeats the run,
  validates shell/server/screenshot evidence, and writes
  `manifest.json` with hashes.
- A virtual display is preparation evidence only. The harness
  records `--display-kind` as an operator declaration and
  returns `virtual_pass_not_real_proof` for virtual runs.
- Sandbox mode is recorded, never assumed (ADR-0122): on
  Linux the renderer applies the real OS sandbox
  (`sandbox_mode: os_sandbox`). On non-Linux (e.g. Windows)
  headed proof uses the explicit headed-proof-only exception
  for the loopback fixture and records
  `sandbox_mode: headed_proof_exception_no_os_sandbox` plus
  the exception reason in `shell.jsonl` (`proof_started`) and
  per run in the manifest (`runs[].sandbox`). That exception
  proves display/input behaviour only — it is not sandbox/S1
  confinement evidence, does not close #136, and G-REAL stays
  HOLD. Normal browsing remains fail-closed `required`.

## Prerequisites

- A real display for H1/H2. Close or hide private windows:
  screenshots are full-screen.
- Rust toolchain and Python 3.
- Linux screenshot tool, one of `grim`, `scrot`, ImageMagick
  `import`, or `gnome-screenshot`. Windows uses built-in
  PowerShell + System.Drawing.
- No real account or external site is used. The fixture is
  served from `127.0.0.1` on an ephemeral port.

## Build

From the repository root:

```sh
cargo build --locked -p browser_shell -p tab_renderer
```

On a Windows proof PC without a Rust toolchain, use the
`Windows headed proof exe` workflow artifact instead: download
`windows-headed-proof-exe-<git-sha>` for the exact commit under
proof, verify `browser_shell.exe` and `tab_renderer.exe`
against `SHA256SUMS` and the `git_sha` in `manifest.json`,
then place both exes plus `manifest.json` and `SHA256SUMS`
in `target\debug\` (the harness default, renderer beside the
shell). Git is not required in this mode: the harness records
`git_status: unavailable`. The artifact manifest beside the
exes only proves `bytes_match` (adjacent metadata agrees
with the exe bytes), not provenance. For real-display
evidence pass `--expected-git-sha <merged-main-sha>` plus
trusted GitHub provenance `--trusted-run-id <run-id>`,
`--trusted-artifact-digest sha256:<digest>`, and
`--trusted-artifact-archive <downloaded-artifact.zip>`,
all obtained independently from GitHub metadata (never
copied from the artifact; use the push-to-main artifact,
not a PR merge-tree artifact). Keep the downloaded zip:
the harness hashes the actual archive against the digest
and reads the exe pair and `manifest.json` back from
inside it, comparing them with the executed pair. A
digest string alone binds nothing -- correct metadata
paired with an extracted pair from another local package
must not confirm. Local manifest self-agreement alone
-- including a rewritten manifest around repackaged old
exes with recalculated checksums -- is only
`self_consistent_artifact_unprovenanced` preparation.
`source_identity` is `confirmed_artifact` only when bytes
match, manifest `git_sha` equals the expected SHA, the
manifest `workflow_run_id` equals the trusted run id, and
the archive verification above passes. Metadata without
the archive is `pending_provenance_verification`
(`incomplete_pending_provenance_verification`, never
pending visual review); a supplied archive that does not
bind the executed pair fails as
`fail_identity_unconfirmed`. The pair is staged into a
private `staged-pair/` run directory and verified before
any launch; both attempts execute the same staged copies
with an explicit staged-identity record before and after
each attempt, so rebuilding or re-extracting at the
operator paths between or after attempts cannot change
what provenance describes. The archive verifier hashes
and reads one stable open handle, never reopening by
path between the digest check and reading the pair. and no expected SHA
is recorded as `unverified_no_expected_sha`. When artifact evidence is
present beside the exe pair it is authoritative for the
pair: a matching checkout HEAD never overrides a discordant
or stale artifact manifest, because checkout identity proves
the source tree, not the binaries actually run.
A bare matching checkout with no manifest beside the pair
is `source_only_checkout` preparation evidence, never
confirmed executable identity: stale binaries left in
`target/debug` from a previous build are not linked to the
checkout by HEAD alone, so a functional real pass on that
path is `incomplete_identity_unconfirmed`. Confirmation
requires the trusted provenance binding above; a supplied
identity mismatch fails even a virtual preparation run.
Malformed artifact
metadata is recorded as invalid evidence, never a crash. The CI build is not proof by
itself; H1/H2 still requires the interactive real-display run
below.

## Run on a real display

Linux or Windows:

```sh
python3 scripts/headed_proof.py --display-kind real --runs 2
```

Windows may use `py` instead of `python3`:

```powershell
py scripts\headed_proof.py --display-kind real --runs 2 --expected-git-sha <merged-main-sha> --trusted-run-id <actions-run-id> --trusted-artifact-digest sha256:<artifact-digest> --trusted-artifact-archive <downloaded-artifact.zip>
```

For each run, keep the headed window visible and follow the
terminal checkpoints exactly:

1. Click **Click proof button** once.
2. Click the **Type proof** input and type exactly `proof`.
3. Scroll inside the bordered scroll box.
4. Click **Submit proof** and wait for **Submitted proof**.
5. Close the headed proof window.

The harness captures `01-initial.png` through
`05-submitted.png`, records the fixture requests, validates at
least two forwarded clicks, five forwarded keys, one scroll,
the submitted `q=proof` request, changed screenshots, clean
shell exit, renderer exit, and proof completion.

## Virtual-display preparation run

```sh
python3 scripts/headed_proof.py --display-kind virtual --runs 2
```

This exercises the same path where a virtual display exists,
but the verdict remains `virtual_pass_not_real_proof`. Do not
close #135 or #143 from a virtual run.

## Evidence to return

Return the complete output directory printed by the harness,
normally `target/headed-proof/<timestamp>/`, containing:

- `manifest.json`
- per-run `result.json`
- per-run `shell.jsonl`
- per-run `fixture.html`
- per-run screenshots `01-initial.png` … `05-submitted.png`
- shell stdout/stderr logs

Reviewers must visually confirm the screenshots show the
headed window and the expected state changes. Hashes in the
manifest bind the reviewed files to the run.

## PASS / FAIL

PASS for H1/H2 requires all of:

- `--display-kind real`
- interactive run, not `--non-interactive`
- two runs, both `verdict: pass`
- confirmed executable identity
  (`environment.source_identity` is `confirmed_artifact`:
  manifest bytes verified against an independently supplied
  `--expected-git-sha` plus trusted run-id/digest binding
  of the actual downloaded archive to the executed pair;
  metadata without the archive is
  `pending_provenance_verification`, local self-agreement
  alone is `self_consistent_artifact_unprovenanced`, a bare
  matching checkout is `source_only_checkout` preparation
  only);
  omitting it makes a functional real
  pass `incomplete_identity_unconfirmed`, never
  `pass_pending_visual_review`
- manifest `verdict: pass_pending_visual_review`
- screenshots visually reviewed
- no `gpu_failed` or `navigation_failed` shell event

Anything else is FAIL or preparation evidence. In particular,
CI, headless PNG capture, a virtual display, and a
non-interactive launch do not close #135 or #143.

## Self-test

The display-free harness logic is checked in CI, including
a synthetic entry-point wiring run (fake shell,
argument → run → manifest; preparation evidence only) and
stored-fail shapes for missing/locked files during
staging or hashing — an I/O error writes a fail manifest
with the reason instead of crashing with a traceback:

```sh
python3 scripts/headed_proof.py --self-test
```
