# ADR-0096: Partial renderer OS hardening and synthetic network placement

**Status:** Accepted for partial hardening only.
**Tracking:** #136 remains open; S1 endpoint-confinement proof is pending.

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

### Launch prerequisites and evidence scope

```yaml
configuration_id: linux-x86_64-landlock4-v1
target_os: Linux
architecture: x86_64 (aarch64 code path present, not yet proof-covered)
kernel: "Linux x86_64; Landlock ABI >= 4 is a launch prerequisite,
  not an S1 proof claim"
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
proof_status: "Partial evidence for the controls exercised on the
  recorded local VM (kernel 7.0, Landlock ABI 8, renderer as root with
  verified-zero capabilities) and x86_64 CI environments only, whose
  exact kernel/identity/Landlock ABI are recorded by the CI
  'Record sandbox proof identity' step for each run. This does not
  establish S1 or endpoint-scoped OS egress. Other kernels, ABIs,
  and architectures are not covered unless separately evidenced.
  ABI < 4 and non-Linux refuse launch (launch prerequisite, separate
  from evidence coverage)."
```

Launch prerequisites are behavior, not environment certification:
a kernel without Landlock ABI 4, a non-Linux host, or a missing
sandbox requirement refuses launch — there is no unsandboxed
fallback mode in the shipped binary. Evidence coverage extends only
to the recorded environments above.

### Confinement applied before untrusted content

The renderer applies the sandbox synchronously in `main`, before
the Tokio runtime is built (Landlock restricts the calling thread
and is inherited by later threads; applying it inside
`#[tokio::main]` would leave pre-spawned workers unconfined) and
before IPC connect, fetch, or any page content:

- `PR_SET_NO_NEW_PRIVS`, capability drop via capset
  (effective/permitted/inheritable) plus bounding-set drop, both
  VERIFIED (capget all-zero; PR_CAPBSET_READ when the launch
  identity held CAP_SETPCAP) with launch refused on residual
  effective/permitted/inheritable capability. Non-root identities
  cannot drop the bounding set; that is safe only because
  effective/permitted/inheritable are verified zero, exec is
  seccomp-denied, and no_new_privs blocks file-capability gain.
  Rlimits: core dumps off, file-size and fd caps.
- Landlock filesystem rules: read/write/create/truncate/remove only
  inside the per-tab shm directory (no execute, no symlink/device
  creation); read-only narrow system files for DNS
  (`resolv.conf`, `hosts`, `nsswitch.conf`, `localtime`,
  `/etc/ssl/certs`, `/dev/null`, `/dev/urandom`). Deliberately not
  all of `/etc` — the renderer may run as root in the VM, where
  `/etc/shadow` would otherwise be readable. Fonts and TLS roots
  are embedded, so nothing else is required.
- Landlock network rules: TCP connect only to ports 80, 443, the
  owner IPC port, and owner-declared extra ports (corpus fixture
  origin; Tier3 test fixture range, tests only). Production
  GUI/headless declare the operator origin's port when non-default;
  ports not declared by the owner are denied and fetches to them
  fail closed. No bind
  rule, so the renderer cannot listen. Seccomp allows only
  SOCK_STREAM sockets: UDP/DNS datagram egress is denied at socket
  creation (hostname resolution must use /etc/hosts or TCP DNS;
  failure is fail-closed).
- Seccomp denylist (EPERM, TSYNC across threads, architecture
  checked): exec, ptrace, process_vm_*, mount/umount/pivot/chroot,
  setns/unshare and clone namespace flags, io_uring, bpf,
  perf_event_open, module loading, kexec, reboot, swap, keyring,
  handle-based open, fanotify, quotactl, acct, time setting,
  syslog, personality, userfaultfd, page migration, and
  socket families AF_NETLINK/AF_PACKET/AF_ALG/AF_VSOCK.

Spawn sites (GUI shell, headless shell, corpus harness, Tier3 test
harness) scrub the environment (`env_clear`) and pass exactly the
IPC address, tab id, shm dir, network profile, and
`AI_BROWSER_SANDBOX=required`. No owner credential, token, or `HOME`
reaches the renderer. There is no unrestricted network fallback:
GUI requires an operator-declared `AI_BROWSER_ALLOWED_ORIGIN`,
headless restricts fetch to the operator-named URL origin, corpus
to its fixture origin, and only the Tier3 harness declares fixture
connect ports. The renderer refuses launch with no owner-declared
network profile, and the fetch client never uses environment
proxies.

### Network placement (scoped exception, not custody)

Owner-proxied networking remains preferred, and credential-bearing
requests remain owner-controlled and mandatory (ADR-0095). The
existing renderer-side fetch of non-credential http/https content
continues only as this explicitly scoped, reviewed exception:
TCP connect restricted to 80/443 plus the IPC port, no listening,
no credential attachment in the renderer, no reusable secrets.
Renderer-side cookie storage/attachment is removed in this change
(Dot #165 P1): `Set-Cookie` is dropped, no `Cookie`/`Authorization`
is attached, proven by a server-ledger test. #141 must implement
owner-mediated attachment and prove cross-origin redirect
stripping against the #139 ledger before any credential-bearing
use. Retaining direct renderer networking beyond that proof, or
for credential-bearing traffic, fails supported-configuration
eligibility.

### Proof

- `sandbox_probe_denies_escape_and_allows_required_ops`
  (tab_renderer unit proof): a real subprocess applies the sandbox
  and checks denial of outside-shm reads/writes, TCP connect to a
  disallowed port, bind, ptrace, unshare, execve, and UDP socket use.
  Positive controls in the same child: shm write and in-shm rename,
  connect to the allowed IPC port (accepted), and thread creation.
  - **Attributed seccomp denials:** invalid `process_vm_readv`,
    `perf_event_open`, and `fanotify_init` calls must return `EINVAL`
    before renderer sandbox installation in the same child and a
    permission error afterward. A host that blocks the baseline
    calls provides no attribution and fails this proof.
  - **Attributed Landlock denials:** the owner verifies that it can
    rename a shm frame outside, truncate an outside secret, and
    remove that secret on the same filesystem before restoring the
    fixture. The sandboxed child must get permission errors for
    those operations; the owner checks the secret and renamed shm
    frame are intact and both outside targets are absent.
  - **Observed only:** symlink creation in shm, `/etc/shadow` read,
    AF_NETLINK/AF_PACKET/AF_ALG/AF_VSOCK socket probes, mount,
    invalid-argument bpf/io_uring, and keyctl have no differential
    host baseline. Their permission errors are not attributed to
    the renderer policy.
  Unexpected non-permission failures in the attributed and observed
  calls are inconclusive and fail the probe. Endpoint-scoped egress
  remains unproven and #136 stays open.
- `renderer_without_sandbox_requirement_refuses_launch` /
  `renderer_with_sandbox_requirement_connects_to_owner`
  (integration): the real binary refuses launch without the
  requirement and never connects; with it, it connects to the
  owner (positive control).
- Existing Tier3 process IPC and corpus suites spawn the real
  renderer through the same scrubbed contract. Tier3 confirms IPC
  and fixture operation under its test-only port policy; corpus
  confirms the restricted fixture-origin path. Neither establishes
  endpoint-scoped OS confinement for the normal renderer.
- Env-scrub contract unit tests in `ai_bridge::sandbox`.

### Residual risks (documented, not waived)

- The OS TCP policy is port-scoped, not destination-scoped: a
  native exploit could reach arbitrary hosts on ports 80/443 (and
  owner-declared ports where declared). The restricted-origin
  client is an application-layer control, not an OS endpoint
  boundary, until owner-proxying lands (#141 lane). This is a
  bounded synthetic-only profile, not general web egress proof.
- `clone3` is allowed (glibc thread creation may require it; its
  flags struct is uninspectable by seccomp). Namespace creation via
  `clone` flags, `unshare`, and `setns` is denied; any namespace
  still inherits Landlock, seccomp, and no_new_privs.
- Seccomp is a denylist, not an allowlist; unknown future syscalls
  are permitted. Tightening to an allowlist is follow-up work once
  the syscall surface is measured.
- aarch64 and Landlock ABI 4-7 have code paths but no proof
  coverage yet; evidence covers only the recorded environments above.
- Resource exhaustion (CPU/memory) is bounded only by existing
  action budgets and fd/file-size rlimits; #137 owns IPC/resource
  limits.

## Consequences

- Launching the renderer outside the owner spawn contract fails;
  manual debugging must set `AI_BROWSER_SANDBOX=required` and a
  shm dir on a supported kernel.
- #137 (IPC fuzz/limits) and #138 (prompt-injection authority)
  inherit this confinement as their baseline; changes to sandbox,
  spawn env, or network placement invalidate this evidence and
  require re-running the partial-hardening tests (ADR-0095 rules).
- This establishes a partial synthetic-only baseline. #136 remains
  open for independent endpoint-confinement evidence; track
  owner-mediated traffic separately under #141. G-REAL remains
  blocked pending #136 and the remaining ADR-0095 prerequisites
  (#137/#138/#146/#147/#153) on the same candidate. No real
  accounts or credentials are authorized.

## Rollback

R2 disable-first: revert this change as a whole. Never ship a
configuration that silently launches the renderer unsandboxed; if
confinement regresses on a launch-prerequisite configuration,
that configuration stops launching until fixed.
