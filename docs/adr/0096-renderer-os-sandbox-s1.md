# ADR-0096: Renderer OS sandbox S1 and network placement

**Status:** Accepted
**Closes:** #136

## Context

ADR-0095 locked custody outside the renderer and set the P0 proof
matrix. Its #136 row requires OS-level evidence: required renderer
operations succeed under active confinement, prohibited filesystem /
network / key / partition access is denied, unavailable protection
prevents launch, and confinement stays compatible with owner-side
custody (#141/#146/#147). Process separation alone is not a sandbox.

Before this change `tab_renderer` ran with the owner's full
environment and unrestricted filesystem/network access; only
application-layer policy (PolicyEngine, restricted-origin fetch
guard) stood between page content and the host.

## Decision

### Supported configuration

```yaml
configuration_id: linux-x86_64-landlock4-v1
target_os: Linux
architecture: x86_64 (aarch64 code path present, not yet proof-covered)
kernel: ">= 6.7 (Landlock ABI >= 4)"
execution_environment: owner-spawned tab_renderer child process
sandbox_backend: Landlock (FS + TCP connect ports) + seccomp denylist
  + no_new_privs + capability bounding-set drop + rlimits
sandbox_required: true
custody_boundary: owner-side (ADR-0095)
custody_topology: pending #141/#146/#147 feasibility (unchanged)
enabled_capabilities: IPC to owner, frame writes to per-tab shm dir,
  non-credential http/https fetch (scoped exception below)
credential_mode: synthetic-only
unsupported_configuration_behavior: refuse-launch
proof_status: PASS for this configuration (tests below)
```

Any other configuration is unsupported and inherits nothing. In
particular a kernel without Landlock ABI 4, a non-Linux host, or a
missing sandbox requirement refuses launch — there is no unsandboxed
fallback mode in the shipped binary.

### Confinement applied before untrusted content

The renderer applies the sandbox synchronously in `main`, before
the Tokio runtime is built (Landlock restricts the calling thread
and is inherited by later threads; applying it inside
`#[tokio::main]` would leave pre-spawned workers unconfined) and
before IPC connect, fetch, or any page content:

- `PR_SET_NO_NEW_PRIVS`, capability bounding-set drop, rlimits
  (core dumps off, file-size and fd caps).
- Landlock filesystem rules: read/write/create/truncate/remove only
  inside the per-tab shm directory (no execute, no symlink/device
  creation); read-only narrow system files for DNS
  (`resolv.conf`, `hosts`, `nsswitch.conf`, `localtime`,
  `/etc/ssl/certs`, `/dev/null`, `/dev/urandom`). Deliberately not
  all of `/etc` — the renderer may run as root in the VM, where
  `/etc/shadow` would otherwise be readable. Fonts and TLS roots
  are embedded, so nothing else is required.
- Landlock network rules: TCP connect only to ports 80, 443, the
  owner IPC port, and unprivileged ports >= 1024 (non-default-port
  web origins); other privileged service ports are denied. No bind
  rule, so the renderer cannot listen.
- Seccomp denylist (EPERM, TSYNC across threads, architecture
  checked): exec, ptrace, process_vm_*, mount/umount/pivot/chroot,
  setns/unshare and clone namespace flags, io_uring, bpf,
  perf_event_open, module loading, kexec, reboot, swap, keyring,
  handle-based open, fanotify, quotactl, acct, time setting,
  syslog, personality, userfaultfd, page migration, and
  socket families AF_NETLINK/AF_PACKET/AF_ALG/AF_VSOCK.

Spawn sites (GUI shell, headless shell, corpus harness, Tier3 test
harness) scrub the environment (`env_clear`) and pass exactly the
IPC address, tab id, shm dir, optional allowed origin, and
`AI_BROWSER_SANDBOX=required`. No owner credential, token, or `HOME`
reaches the renderer.

### Network placement (scoped exception, not custody)

Owner-proxied networking remains preferred, and credential-bearing
requests remain owner-controlled and mandatory (ADR-0095). The
existing renderer-side fetch of non-credential http/https content
continues only as this explicitly scoped, reviewed exception:
TCP connect restricted to 80/443 plus the IPC port, no listening,
no credential attachment in the renderer, no reusable secrets.
The in-memory cookie jar in `crates/net` is pre-#141 baseline
behavior, not an approved custody location; #141 must move
credential attachment owner-side and prove cross-origin redirect
stripping against the #139 ledger before any credential-bearing
use. Retaining direct renderer networking beyond that proof, or
for credential-bearing traffic, fails supported-configuration
eligibility.

### Proof

- `sandbox_probe_denies_escape_and_allows_required_ops`
  (tab_renderer unit proof): a real subprocess applies the sandbox
  and attempts prohibited operations — reading a secret file
  outside the shm dir, writing outside it, connecting to a
  disallowed port, binding a listener, ptrace, unshare, execve —
  all denied, with absence of effects asserted (secret intact,
  outside file absent, disallowed listener never accepted).
  Positive controls in the same child: shm write, connect to the
  allowed IPC port (accepted), thread creation.
- `renderer_without_sandbox_requirement_refuses_launch` /
  `renderer_with_sandbox_requirement_connects_to_owner`
  (integration): the real binary refuses launch without the
  requirement and never connects; with it, it connects to the
  owner (positive control).
- Existing Tier3 process IPC and corpus suites spawn the real
  renderer through the same scrubbed contract, proving IPC,
  fetch-to-fixture-origin, snapshot, and frame capture still work
  confined.
- Env-scrub contract unit tests in `ai_bridge::sandbox`.

### Residual risks (documented, not waived)

- UDP is not covered by Landlock net rules: DNS (and any UDP) can
  still leave the process. This is a data-exfiltration channel a
  native exploit could use; page JS has no socket API. Owner-proxied
  networking (#141 lane) is the closure path.
- TCP connect is port-scoped, not host-scoped: a native exploit
  could reach arbitrary endpoints on allowed ports, including
  loopback services on unprivileged ports. Application policy and
  the restricted-origin guard remain the host-level controls until
  owner-proxying lands.
- `clone3` is allowed (glibc thread creation may require it; its
  flags struct is uninspectable by seccomp). Namespace creation via
  `clone` flags, `unshare`, and `setns` is denied; any namespace
  still inherits Landlock, seccomp, and no_new_privs.
- Seccomp is a denylist, not an allowlist; unknown future syscalls
  are permitted. Tightening to an allowlist is follow-up work once
  the syscall surface is measured.
- aarch64 has a code path but no proof coverage yet; only
  linux-x86_64 is a supported configuration.
- Resource exhaustion (CPU/memory) is bounded only by existing
  action budgets and fd/file-size rlimits; #137 owns IPC/resource
  limits.

## Consequences

- Launching the renderer outside the owner spawn contract fails;
  manual debugging must set `AI_BROWSER_SANDBOX=required` and a
  shm dir on a supported kernel.
- #137 (IPC fuzz/limits) and #138 (prompt-injection authority)
  inherit this confinement as their baseline; changes to sandbox,
  spawn env, or network placement invalidate this proof and require
  re-running the S1 tests (ADR-0095 evidence rules).
- G-REAL still requires #137/#138/#146/#147/#153 proofs on an
  identical candidate; this ADR alone authorizes no real accounts.

## Rollback

R2 disable-first: revert this change as a whole. Never ship a
configuration that silently launches the renderer unsandboxed; if
confinement regresses on a supported configuration, that
configuration stops launching until fixed.
