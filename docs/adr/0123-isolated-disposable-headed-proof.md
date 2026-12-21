# ADR-0123: Isolated disposable headed proof on non-Linux

**Status:** Accepted
**Refs:** #135, #143, #136, ADR-0096, ADR-0121
**Supersedes:** ADR-0122 (rejected before merge)

## Context

The renderer OS sandbox (ADR-0096) is Linux-only
(Landlock/seccomp); on other platforms `tab_renderer`
refuses launch, fail-closed. That made the Windows
real-display headed proof (#135/#143) impossible: the
window and GPU came up, then the renderer refused launch
and the window stayed black (phase-2 proof at main
`bf93f4e`, both runs).

ADR-0122 proposed a shipped-binary `--headed-proof`
exception. Dot R1 rejected it: loopback destination is
not process isolation, and a reachable unsandboxed mode
must not ship.

## Decision

- **Shipped renderer fail-closed everywhere.** Default
  builds declare `AI_BROWSER_SANDBOX=required`; on
  non-Linux the renderer refuses launch in every mode,
  including `--headed-proof`. There is no shipped
  unsandboxed mode and no ambient/page/renderer trigger.
- **Separate test-only build.** Only binaries compiled
  with the Cargo feature
  `isolated-headed-proof-test-only` may declare/honour
  `AI_BROWSER_SANDBOX=isolated-headed-proof-test-only`,
  only in explicit `--headed-proof` mode, only for the
  exact loopback fixture origin, and only on non-Linux.
  On Linux the real OS sandbox still applies. The
  Windows proof workflow builds this feature and records
  `build_kind: isolated_headed_proof_test_only`,
  `shipped: false`, and the feature list in the artifact
  manifest; it is never a shipped/release artifact.
- **Disposable isolated environment required.** The
  harness refuses to launch a non-Linux proof without a
  complete isolation attestation: environment kind
  (`windows-sandbox` or `disposable-vm`), a generic
  boundary description, and explicit no-user-files,
  no-credentials, and synthetic-loopback-only
  attestations. Windows Sandbox additionally requires
  every independent OS signal to agree (token username,
  profile dir, Hyper-V guest parameters, virtual BIOS,
  sandbox-only profile store); an account name alone is
  not isolation proof, and any missing signal fails
  closed with no launch, so a host run cannot claim that
  kind. Guest signals prove guest type only
  (`guest_detected`); they do not prove the access
  boundary (networking, mapped folders), and declared
  flags prove nothing. Launch additionally requires a
  fresh host launcher challenge: `windows_sandbox_launcher.py`
  validates the `.wsb` profile on the host, keeps one-time
  launch state (nonce, exact config + canonical bundle
  SHA-256, expiry, consumption) in a host-owned state dir
  outside every mapped folder, writes the challenge into
  the read-only bundle, and launches a host-owned sealed
  read-only copy of the validated bytes from the state
  dir, never the editable source path, so a host edit
  between validation and Sandbox load cannot change the
  launched revision (Dot R5 TOCTOU). Host state records
  the sealed digest and canonical mappings of that exact
  launch; completion re-reads and re-validates the sealed
  copy and rejects drift.
  The guest checks freshness/bundle hash and answers in
  the outbox, but guest claims stay unverified; only host
  completion consuming the nonce once against host state
  verifies evidence. Completion derives the evidence
  output scope from the stored canonical writable mapping
  of the sealed launch, never from the editable source
  profile (Dot R6). Prepared-only, dry-run, stale, and
  replayed evidence never verify (Dot R4).
  Declared-only or guest-only runs never launch the
  test-only binary and never claim independent isolation.
  A disposable VM likewise needs its launcher challenge and
  stays operator-recorded
  (`independent_isolation_proof: false`), distinct from
  verified isolation, not independent proof.
- **Evidence separation.** Display/input evidence is
  recorded separately from sandbox evidence:
  `proof_started` carries `build_kind` and
  `sandbox_mode: isolated_test_only_no_os_sandbox`, the
  manifest carries `environment.isolation` and per-run
  `runs[].sandbox`, and `sandbox_evidence_claimed` is
  always `false` for this path. It does not close #136
  and G-REAL stays HOLD.
- **No fake proof.** If Windows Sandbox / a disposable
  VM is unavailable on the proof PC (feature off, wrong
  edition, reboot/admin required), the operator setup in
  `docs/headed-proof.md` is followed only with explicit
  approval; features are never enabled and the PC is
  never rebooted by the harness.

## Consequences

- Windows headed proof can exercise window/GPU/
  navigation/frame/input/submit against the synthetic
  loopback fixture inside a disposable boundary, without
  weakening the shipped binary.
- A real Windows sandbox/AppContainer implementation
  remains future work for #136; when it lands, the
  test-only build should be retired.
