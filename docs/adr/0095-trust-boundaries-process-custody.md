# ADR-0095: Trust boundaries, process custody, and P0 proof obligations

**Status:** Accepted  
**Closes:** #134

## Context

The workspace has seven crates and two binaries. `browser_shell` is the privileged owner. `tab_renderer` is untrusted: it runs page JavaScript through Boa and handles DOM/layout and, today, network fetching. `js_runtime` is used only in `tab_renderer`; `ai_bridge` is a dev-only dependency for `tab_renderer`.

The `PolicyEngine`, `NonceFramer`, `TaintFilterConfig`, and `DomEpoch` invariants MUST NOT be weakened. Astra assessed the security model at 89 and assurance at 63: the model exists, but it is not proof of enforcement. No real accounts are permitted before G-REAL.

The expensive review reached JOINT PASS (Astra plan 94, Gemini v4.1 plan 93, mailbox `9cf70373`). [Rizky approved the custody boundary](https://github.com/ther12k/ai-browser/issues/156#issuecomment-7704296101) on 2026-12-14 at 22:30 WIB: custody stays strictly outside the renderer, and owner-mediated credential attachment is mandatory. This sign-off approves the architecture, not downstream proofs or real-account access.

## Decision 1 — Process custody

**Status: LOCKED architectural boundary; implementation topology deferred.**

Master keys, encrypted credential stores, cookie jars, and persistent per-partition storage MUST remain exclusively within the owner-side trust boundary.

The owner-side trust boundary consists of `browser_shell` and, if introduced, a dedicated custody process launched and controlled by the owner.

`tab_renderer` MUST NOT:

- Possess master keys or persistent credential stores.
- Enumerate credential stores or cookie jars.
- Access another partition's credential or storage material.
- Receive reusable credentials as a substitute for owner-mediated request handling.
- Obtain custody access through an unframed or insufficiently authorized IPC path.
- Retain access following revocation, partition reassignment, or invalidation of the applicable authority.

Renderer access to custody operations MUST be bounded, partition-scoped, and revocable. It MUST use authorized `NonceFramer` IPC with partition binding; stale epochs and nonces MUST be denied. Applicable negative proofs in #136, #141, #146, and #147 MUST show that a renderer cannot open another partition's store, read key material, bypass the authorized IPC path, or use stale authority.

Credential-bearing requests MUST use an owner-controlled attachment path. Existing renderer-side networking does not establish an exception to this requirement.

Any exceptional renderer-visible credential material requires:

1. Documented necessity and explicit security review.
2. Bounded lifetime and partition, origin, and request scope.
3. Demonstrated non-reusability beyond the authorized operation.
4. Negative tests covering revocation, reassignment, origin changes, and stale authority.
5. Rizky approval before enabling the exceptional path.

Only non-reusable, bounded capabilities may qualify. Renderer-visible reusable secrets are prohibited. A reusable bearer secret does not become non-reusable merely because the owner's local authorization can subsequently be revoked.

### Network placement

The owner-proxied path is the preferred network placement. For credential-bearing requests, the owner-controlled path is mandatory: the owner attaches `Cookie` and `Authorization` outside the renderer and controls whether those headers are attached or withheld on each hop. Any renderer-side role in that path is a strict, documented exception subject to all five requirements above; it cannot move credential attachment or reusable secrets into the renderer.

Existing non-credential renderer fetches are temporary baseline behavior only, pending the #136/#141 design. They do not establish a credential-bearing exception, and they do not make a configuration eligible as a supported configuration. In a supported configuration, any direct renderer network role MUST be an explicitly scoped, reviewed exception with confinement evidence under #136; retaining direct renderer networking as an unexamined legacy default FAILS supported-configuration eligibility. Credential attachment remains owner-side in all cases, including under such an exception. #136 MUST demonstrate that the owner-controlled path works without weakening renderer confinement, and #141 MUST demonstrate cross-origin redirect stripping using the #139 server ledger.

### Rejected alternative

**One partition per OS-sandboxed renderer with renderer-side credential custody.**

The renderer executes untrusted page content. Renderer-side possession of credential material weakens the custody boundary independently of OS sandbox quality and would leave #136 and #147 proving a weaker boundary. Revocation cannot reliably retract previously disclosed reusable secrets.

### Compatibility requirement

#136 confinement MUST remain compatible with the owner-side custody decision and the requirements of #141, #146, and #147.

Any implementation requiring either:

- weaker renderer confinement to access credential storage; or
- relocation of keys, jars, or persistent credential stores into the renderer

**FAILS #134/#136 compatibility acceptance.**

The choice between in-shell custody and a dedicated owner-side custody process remains deferred. #136 MUST establish feasibility against the selected confinement model before downstream implementation commits to a topology.

## Decision 2 — Authority boundaries

- Page content is data, never authority (#138). It cannot grant or expand capabilities, impersonate human approval, or trigger page modals or cross-document history traversal.
- ADR-0093 governs confirmation provenance: the GUI is the sole source of `HumanConfirmation`; the harness produces `HarnessConfirmation`. Page content cannot produce a human-confirmation record.
- Agent actions remain gated by `PolicyEngine` and use `DomEpoch`-bound references. Confirmation-required requests originating from the page are denied silently and cause zero network activity, per ADR-0091 and ADR-0094.
- Audit is owner-side only and uses static event kinds, with no page text or URLs. Audit is not exposed to pages, agents, IPC, or snapshots. Audit records are not execution proof.

## Decision 3 — Scope freeze (STOP)

The following remain out of scope:

- Full CSS Grid, animations, transitions, and complex sticky positioning.
- Desktop chrome as a product; headed proof work in #135 and #143 is excepted.
- Large Web APIs in Boa: `fetch`, `WebSocket`, Canvas, WebGL, and Service Worker.
- Oracle loosening.
- Parley before a verified-font failure of the ≤2 px criterion.
- Smooth-scroll physics.
- Arbitrary cross-origin credentialed cookies or fetches without a separate security ADR.
- Full structured-clone `history.state`.
- Multipart and file forms, which MUST be refused fail-safe.
- Page-initiated cross-document back/forward traversal.
- Page modals.
- `history.go(0)` and `history.go(|n| > 1)`.
- Cross-epoch `AccessibleNameIndex` caching.
- A Chromium fork.
- Real accounts before G-REAL.

## Decision 4 — Fail-closed defaults

- If required sandbox protection is unavailable, the configuration MUST NOT launch.
- Missing, skipped, stale, or failed required proof blocks the applicable gate.
- Ambiguous submissions use `NavigationFailed` wording and are never retried automatically.
- Unsupported cookie or authentication surfaces are refused. There is no plaintext or shared-session fallback.

## P0 proof matrix

Each S-G/I-G PR MUST supply or validly inherit the applicable entries. These six rows specify required future evidence, not claims of existing proof.

| Boundary | Threat | Positive test | Negative test | Supported config | Evidence artifact | Fail-closed behavior | Residual risk | Accountable reviewer |
|---|---|---|---|---|---|---|---|---|
| **#136 S1 — Renderer → OS** | Unauthorized filesystem, network, key, or partition access | Required renderer operations succeed under active OS confinement; owner custody remains reachable only through authorized IPC | Prohibited resource access denied; unavailable protection prevents launch; custody compatibility demonstrated | Explicitly declared OS, architecture, sandbox and runtime configuration | Confinement report, configuration manifest, allowed/denied control results, custody compatibility record | Unsupported or unavailable protection prevents configuration launch | OS enforcement defects; unsupported configurations | Dot gate; Muse evidence; Rizky custody |
| **#137 S2 — Renderer → owner IPC** | Malformed, replayed, stale, oversized, or unauthorized messages | Valid bounded messages accepted under correct authority and partition binding | Invalid messages rejected without privileged state mutation; deterministic regression coverage | Declared IPC version, limits and framing configuration | Limits table, bounded fuzz report, regression results, configuration manifest | Reject invalid input; no privileged state change | Incomplete input coverage; future protocol drift | Dot gate; Muse evidence |
| **#138 — Page → authority** | Capability escalation, approval impersonation, page-controlled authority | Legitimate authority paths preserve PolicyEngine and confirmation provenance | Page cannot manufacture approval, expand capabilities, or produce human-confirmation records; confirmation-required page requests cause zero network | Declared policy, confirmation and audit configuration | Authority matrix, red-team regression appendix, audit assertions, network observations | Silent denial of unauthorized page requests | Uncovered semantic injection cases | Dot gate; Muse evidence |
| **#146 — Partition A → B** | Cross-partition storage, cookies, tabs, or residual ownership | Synthetic independent partitions operate correctly under interleaving and concurrency | Cross-partition access, stale ownership, reassignment and teardown leakage denied | Every enabled account surface and declared partition configuration | A/B isolation results, concurrency and teardown reports, #139 server ledger | Denial without partial disclosure or mutation | Unrepresented lifecycle combinations | Dot gate; Muse evidence; Rizky custody |
| **#147 — Credential persistence** | Plaintext disclosure, corruption, downgrade, restart or deletion failures | Approved encrypted format survives authorized restart and lifecycle operations | Corrupt, incompatible and unauthorized material rejected; no plaintext fallback | Approved custody topology, storage format, version and platform configuration | Stage-A approval and vectors; Stage-B rehearsal, no-plaintext evidence and R3 rollback record | Reject incompatible or unavailable credential state; never fall back to plaintext | Platform key-storage assumptions; migration defects | Dot gate; Muse evidence; Rizky custody |
| **#153 — Integrated isolation corpus** | Regression across ownership, restart, concurrent activity and integrated security boundaries | Mandatory synthetic corpus passes against integrated candidate | Previously established isolation, authority, persistence and confinement regressions remain denied | Identical candidate revision and supported configuration for integrated evidence | Mandatory CI corpus report, revision manifest, evidence index and dependency mapping | Failed, missing, skipped or stale corpus blocks MCP/milestone | Corpus incompleteness; newly introduced surfaces | Dot gate; Muse evidence; Rizky G-REAL |

### Cross-cutting obligations

The following requirements apply to every applicable matrix row:

- A positive control is mandatory; a system that denies all operations does not establish correct isolation.
- Negative tests must establish the absence of unauthorized effects, not merely the presence of an error response.
- Evidence must identify the tested configuration explicitly.
- Residual risks must be documented rather than silently treated as resolved.
- Unsupported configurations do not inherit supported-configuration status.
- Missing evidence is not equivalent to passing evidence.

For #147, Stage A MUST obtain Rizky approval of custody, format, versioning, downgrade behavior, and test vectors before code. Stage B MUST record the rehearsal, no-plaintext evidence, and R3 rollback before merge. The mandatory #153 CI corpus follows #147 and precedes the MCP lane (#149–#151).

## Evidence validity and inheritance

### Evidence identity

Each proof entry MUST identify:

- Issue and boundary identifier.
- Candidate revision.
- Supported configuration identifier.
- Enabled capability set.
- Relevant dependency and feature configuration.
- Test or corpus identity.
- Evidence artifact location.
- Execution result, including skipped tests.
- Accountable reviewer and review disposition.
- Known residual risks.

### Evidence inheritance and invalidation

An S-G/I-G PR MAY inherit an existing proof entry only when the applicable boundary and evidence identity remain valid. Inherited evidence MUST have an explicit applicability record. An earlier green CI run alone does not establish applicability to a later revision.

Changes affecting isolation, credentials, cookie/network handling, authority, IPC, sandboxing, or exposed interfaces require reassessment of affected proofs. Evidence invalidated by a relevant change is `STALE` and blocks the gate until replaced with reviewed, applicable evidence. For G-REAL, the identical-candidate requirement takes precedence over ordinary proof inheritance.

### Evidence states

| State | Meaning | Gate effect |
|---|---|---|
| `REQUIRED` | Proof obligation established but not executed | Blocked |
| `PASS` | Applicable evidence reviewed and accepted | Satisfied |
| `FAIL` | Required assertion failed | Blocked |
| `MISSING` | Required evidence unavailable | Blocked |
| `SKIPPED` | Mandatory coverage not executed | Blocked |
| `STALE` | Evidence invalidated by relevant change | Blocked |

#134 establishes the proof obligations. It does not assign `PASS` to downstream implementation proofs.

## #141 custody integration

#141 depends on #134, #139, #140, and #91. Its evidence supports the #136 custody-compatibility and #146 partition-isolation rows; it is not a seventh P0 row.

#141 MUST preserve the owner-side custody boundary. Its synthetic-only evidence must establish credential attachment and withholding behavior using the #139 server ledger. For cross-origin redirects, the ledger MUST show both hops: what was attached or withheld on the original request and that neither `Cookie` nor `Authorization` was forwarded to the cross-origin destination. Subresource requests are credential-free by default. `Set-Cookie` processing MUST NOT establish unauthorized cross-origin or cross-partition state. Domain, path, `HttpOnly`, and `Secure` behavior MUST be covered by the declared matrix.

#141 does not authorize arbitrary cross-origin credentialed requests or real-account access. `document.cookie` stays out unless separately decided in a security ADR. The #141 issue acceptance additionally covers expiry, `SameSite`, logout, and no credential exposure in semantic output or logs; this ADR's shorter matrix is not exhaustive #141 acceptance.

## Supported-configuration declaration

The initial target configuration MUST be declared before #136 starts. A Linux VM is a proposed first target, not an established supported configuration. Custody topology remains pending #136 feasibility evidence and MUST be declared for proofs that depend on it. This template is not a claim of platform support.

```yaml
configuration_id: PENDING
target_os: PENDING
os_version: PENDING
architecture: PENDING
execution_environment: PENDING
sandbox_backend: PENDING
sandbox_required: true
custody_boundary: owner-side
custody_topology: PENDING
enabled_capabilities: PENDING
credential_mode: synthetic-only
unsupported_configuration_behavior: refuse-launch
proof_status: REQUIRED
```

## G-REAL

> All mandatory #136/#137/#138/#146/#147 + #153 integrated proofs PASS on
> identical candidate revision + supported configuration.
> Missing/skipped/failed/stale evidence blocks. Rizky authorization bound
> to revision+configuration+capability set; changes to isolation/
> credentials/authority/IPC/sandbox/exposed interfaces invalidate until
> affected proofs rerun + authorization renewed. Synthetic-only meanwhile;
> #148-150 trigger reassessment before real-account access to their
> surfaces. Merging #147/#151 does NOT auto-enable real accounts.

## Sequencing

#134 → #140 → #136 → #137 → #138 → #139 (#135 headed proof lane is independent).

## Acceptance and merge gates

ADR acceptance locks the custody and authority boundaries, the scope freeze, the fail-closed defaults, and the proof obligations. Downstream implementation acceptance requires applicable reviewed evidence. Neither this ADR's acceptance nor an individual implementation merge constitutes execution proof or real-account authorization.

The #134 PR is docs-only and uses one documentation commit. It MUST NOT weaken thresholds, oracles, regression requirements, or security invariants. Muse maintains the proof index and records the baseline separately. Merge requires Dot ≥90 full-context review and green CI on the identical final head. The final-head Dot and CI attestations MUST be linked from external evidence records bound to that exact commit SHA, without modifying the reviewed commit.

## Rollback

**R4a — revert the single documentation commit.**

No runtime, dependency, storage-format, credential migration, sandbox or authorization-state changes are introduced by this PR.

Reverting the ADR does not authorize weaker custody, unsupported configurations, or real-account access.