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
- Sandbox mode is recorded, never assumed (ADR-0123,
  superseding ADR-0122): on Linux the renderer applies the
  real OS sandbox (`sandbox_mode: os_sandbox`). The shipped
  renderer is fail-closed on non-Linux in every mode,
  including `--headed-proof`. Non-Linux proof uses a
  separate test-only build
  (`isolated-headed-proof-test-only` Cargo feature, never
  shipped) inside a disposable isolated environment
  (Windows Sandbox or a disposable VM) and records
  `build_kind: isolated_headed_proof_test_only`,
  `sandbox_mode: isolated_test_only_no_os_sandbox`, and
  `environment.isolation` attestation in the manifest.
  That proves display/input behaviour only — it is not
  sandbox/S1 confinement evidence, does not close #136,
  and G-REAL stays HOLD.

## Prerequisites

- A real display for H1/H2. On non-Linux, a disposable
  isolated environment (below) with no host user files or
  credentials accessible; screenshots are full-screen
  inside that environment.
- Rust toolchain and Python 3, or the test-only CI
  artifact on Windows.
- Linux screenshot tool, one of `grim`, `scrot`, ImageMagick
  `import`, or `gnome-screenshot`. Windows uses built-in
  PowerShell + System.Drawing.
- No real account or external site is used. The fixture is
  served from `127.0.0.1` on an ephemeral port.

## Build

From the repository root:

Linux (shipped build, real OS sandbox):

```sh
cargo build --locked -p browser_shell -p tab_renderer
```

Non-Linux test-only build (never ship this artifact):

```sh
cargo build --locked -p browser_shell -p tab_renderer \
  --features browser_shell/isolated-headed-proof-test-only,tab_renderer/isolated-headed-proof-test-only
```

On a Windows proof PC without a Rust toolchain, use the
`Windows isolated headed proof test-only exe` workflow
artifact instead: download
`windows-isolated-headed-proof-test-only-exe-<git-sha>`
for the exact commit under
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
operator paths during or between attempts cannot change
what provenance describes. Drift in a staged file fails the
batch, including in non-interactive mode; an attempt with
a mismatched pre-launch check is not started. The per-run
`result.json` is written only after the available identity
checks have been incorporated. The archive verifier hashes
and reads one open handle, never reopening by path between
the digest check and reading the pair. No expected SHA is
recorded as `unverified_no_expected_sha`. When artifact evidence is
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

## Isolated environment on non-Linux (required)

The harness refuses to launch a non-Linux proof without a
complete isolation attestation, and refuses a real-display
pass claim without it. Supported kinds:

- **Windows Sandbox** (preferred on Windows Pro/Enterprise/
  Education): the harness additionally requires the
  every independent OS signal to agree (token username
  `WDAGUtilityAccount` via `GetUserNameW`, its profile dir,
  Hyper-V guest parameters, Microsoft virtual BIOS, and no
  non-sandbox user profiles). An account name alone is not
  isolation proof and never attests; any missing signal
  fails closed and the harness does not launch, so a host
  run cannot claim this kind. The manifest records each
  signal as `guest_detected` only: guest type does not
  prove the access boundary. Launch additionally requires
  a fresh host launcher challenge in the read-only bundle:
  run `scripts/windows_sandbox_launcher.py --wsb
  <config.wsb> --bundle-dir <host-bundle> --state-dir
  <host-state>` on the host; it validates the profile,
  records one-time launch state (nonce, exact config and
  canonical bundle SHA-256, expiry) in the host-owned
  state dir outside every mapped folder, writes the
  challenge `launcher-record.json` into the bundle, and
  launches a host-owned sealed read-only copy of the
  validated bytes from the state dir, never the editable
  source path (Dot R5 TOCTOU); completion re-validates
  the sealed copy against the recorded canonical
  mappings and rejects drift. The harness probes the
  bundle read-only, checks challenge freshness and bundle
  hash, and fails closed (declared-only, guest-only,
  dry-run, stale, or bundle-mismatch never launches).
  Guest evidence stays unverified
  (`host_completion_verified: false`): after the run,
  host completion
  `windows_sandbox_launcher.py --wsb <config.wsb>
  --bundle-dir <host-bundle> --state-dir <host-state>
  --verify-manifest <outbox>/manifest.json` consumes the
  nonce exactly once against host state and only then
  writes verified `host-completion.json`. Completion
  derives the evidence output scope from the stored
  canonical writable mapping of the sealed launch, never
  from the editable source profile, so editing the source
  after launch cannot reject valid evidence in the
  original outbox or widen scope to another folder
  (Dot R6). Prepared-only,
  dry-run, stale, and replayed evidence never verify. Use a `.wsb` configuration with networking
  and clipboard redirection disabled, vGPU enabled, the
  proof bundle mapped read-only, and only a dedicated
  empty evidence-outbox folder mapped writable. Do not
  map user/profile folders. Example shape (adjust the two
  host folders; keep them dedicated and empty of user
  data):

  ```xml
  <Configuration>
    <VGpu>Enable</VGpu>
    <Networking>Disable</Networking>
    <ClipboardRedirection>Disable</ClipboardRedirection>
    <MappedFolders>
      <MappedFolder>
        <HostFolder>C:\ai-browser-proof-bundle</HostFolder>
        <SandboxFolder>C:\proof-bundle</SandboxFolder>
        <ReadOnly>true</ReadOnly>
      </MappedFolder>
      <MappedFolder>
        <HostFolder>C:\ai-browser-proof-outbox</HostFolder>
        <SandboxFolder>C:\proof-outbox</SandboxFolder>
        <ReadOnly>false</ReadOnly>
      </MappedFolder>
    </MappedFolders>
  </Configuration>
  ```

  Copy the test-only exe pair, artifact `manifest.json`,
  downloaded artifact zip, and this script into the bundle
  before starting the sandbox; run the harness inside the
  sandbox with `--out-dir C:\proof-outbox\evidence`, then
  close the sandbox to dispose of it. If the Windows
  Sandbox feature is off or the edition does not support
  it, stop: enabling the feature / rebooting needs
  explicit operator approval, never do it from the
  harness.
- **Disposable VM**: a fresh VM snapshot with no host
  user files, credentials, or shared folders except a
  read-only proof bundle and a dedicated evidence outbox;
  revert/delete the snapshot after the run. This cannot be
  verified from inside the guest, so it is an operator
  attestation only: `verification_level:
  operator_launcher_record` (a launcher challenge is still
  required; declared flags alone never attest; host
  completion still decides verified evidence),
  `independent_isolation_proof: false`, distinct from
  verified Windows Sandbox isolation.

GitHub-hosted Windows runners are build-only here: they
have no real display for H1/H2 and are not an isolation
kind for a real-display claim. A separate restricted
user/AppContainer on the host is not accepted as
disposable isolation for this proof.

## Run on a real display

Linux:

```sh
python3 scripts/headed_proof.py --display-kind real --runs 2
```

Windows, inside Windows Sandbox (adjust the boundary
text; keep it generic, no user paths or secrets):

```powershell
py scripts\headed_proof.py --display-kind real --runs 2 --expected-git-sha <merged-main-sha> --trusted-run-id <actions-run-id> --trusted-artifact-digest sha256:<artifact-digest> --trusted-artifact-archive <downloaded-artifact.zip> --isolation-kind windows-sandbox --isolation-boundary "disposable Windows Sandbox; networking and clipboard disabled; read-only proof bundle; dedicated evidence outbox only" --isolation-no-user-files --isolation-no-credentials --isolation-synthetic-loopback-only --isolation-launcher-record C:\proof-bundle\launcher-record.json
```

For a disposable VM use `--isolation-kind disposable-vm`
with a boundary describing snapshot disposal and the
bundle/outbox mapping.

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
exit — and, beyond forwarded counts, the fixture-observed
effects: submitted `clicks>=1` (click handler wrote the
incremented counter into a hidden form field) and page
content visibly shifting between the `03-typed.png` and
`04-scrolled.png` checkpoints (>=1000 changed pixels in
the page region; engine scroll is paint-only, with no JS
scroll event/`scrollTop` to observe). Forwarded-but-
ignored click/wheel input leaves `clicks` at 0 and the
two screenshots pixel-identical, and fails.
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
- on non-Linux: `environment.isolation.attested: true`,
  test-only artifact (`build_kind:
  isolated_headed_proof_test_only`, `shipped: false`),
  and every run `sandbox_mode:
  isolated_test_only_no_os_sandbox` with
  `sandbox_evidence_claimed: false`
- manifest `verdict: pass_pending_visual_review`
- screenshots visually reviewed
- no `gpu_failed` or `navigation_failed` shell event

Anything else is FAIL or preparation evidence. In particular,
CI, headless PNG capture, a virtual display, and a
non-interactive launch do not close #135 or #143.

## Linux virtual-display CI proof (ADR-0124)

`.github/workflows/linux-headed-proof.yml` runs the shipped
pair (default features, real Linux OS sandbox) under Xvfb
on every PR, driven by automated xdotool X11 input
(`--input-driver xdotool`, Linux + virtual only) against
the synthetic loopback fixture, twice, and uploads the
manifest/JSONL/screenshots as an artifact. A pass is
`virtual_pass_not_real_proof`: headed window, GPU
(software GL), navigation, click/type/scroll/submit, and
clean shutdown regression evidence — not H1/H2, not
S1/G-REAL, and #135/#143 stay open until the real-display
operator run above passes.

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
