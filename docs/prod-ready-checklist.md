# Production readiness checklist

**Baseline:** `main` at [`89e220f`](https://github.com/ther12k/ai-browser/commit/89e220fc1aa3aa1e077f8db93266a92976d1ea2e), with [PR #215](https://github.com/ther12k/ai-browser/pull/215) merged (head `2ca5690`, exact-head CI green incl. Linux headed proof). **Production sign-off: HOLD. G-REAL: HOLD (synthetic accounts and fixtures only).** This snapshot does not close issues or authorize shipping.

Weakest first. Each percentage is a rough **estimate** of readiness for that area, not measured coverage, an aggregate score, or a PASS. The order ranks gaps, not implementation dependencies. A gate needs reviewed evidence tied to the candidate SHA and declared configuration; missing, skipped, failed, or stale required evidence blocks it. A merged PR, a test definition, or an older green run is not candidate proof on its own.

## Gates, weakest first

### 1. G-REAL — 10% estimate · HOLD

The [epic #156 evidence manifest](epic-156-evidence-manifest.md) records synthetic work, not real-account clearance. [ADR-0095](adr/0095-trust-boundaries-process-custody.md#g-real) defines the gate.

- [ ] All mandatory proofs ([#136](https://github.com/ther12k/ai-browser/issues/136), [#137](https://github.com/ther12k/ai-browser/issues/137), [#138](https://github.com/ther12k/ai-browser/issues/138), [#146](https://github.com/ther12k/ai-browser/issues/146), [#147](https://github.com/ther12k/ai-browser/issues/147), and the [#153](https://github.com/ther12k/ai-browser/issues/153) integrated corpus) pass on the **same candidate revision and supported configuration**. Record Rizky's explicit authorization for that revision, configuration, and capability set. After relevant boundary changes, rerun affected proofs, require them to pass, and renew authorization before restoring access. Neither headed proof nor the two-agent demo substitutes for this gate.

### 2. Release packaging — 20% estimate · HOLD

The [Linux CI-only release pair workflow](../.github/workflows/linux-release-pair.yml) stages a locked, default-feature release pair with candidate provenance, SHA-256 checksums, and [third-party notices](../THIRD_PARTY_NOTICES), without isolated headed-proof features. GitHub Actions artifact extraction drops executable bits; after extraction, run `chmod +x browser_shell tab_renderer` in the extracted directory. The [Windows workflow](../.github/workflows/windows-headed-proof-exe.yml) builds a **test-only** debug pair, not a release package or a Windows support claim. Neither artifact is a release package or evidence of clean-machine install, launch, or removal, and there is no sign-off on a declared supported configuration.

- [ ] Declare supported OS/architecture and sandbox requirements. Produce the locked, default-feature release pair for each claimed target with candidate provenance, checksums, and [third-party notices](../THIRD_PARTY_NOTICES); exclude isolated headed-proof features. Pass [supply-chain gates](supply-chain.md) and record clean-machine install, launch, and removal/rollback checks for the actual package. Do not list Windows as a shipping target while the shipped renderer fails closed there.

### 3. Security: endpoint confinement / S1 — 35% estimate · HOLD

[#136](https://github.com/ther12k/ai-browser/issues/136) has partial Linux Landlock + seccomp hardening, with [subprocess probes](../bins/tab_renderer/src/sandbox.rs) and [launch contract tests](../bins/tab_renderer/tests/sandbox_launch.rs). Extended negative probe results are observed denials, not necessarily attributable to the sandbox. [ADR-0096](adr/0096-renderer-os-sandbox-s1.md) documents the port-scoped TCP policy, not endpoint-scoped OS egress. The shipped renderer fails closed on non-Linux; the isolated Windows proof build is not S1 evidence.

- [ ] On a declared supported configuration, show required renderer operations succeed under active confinement, prohibited endpoint and resource access is denied at the OS boundary, owner-mediated traffic and custody work only through the authorized path, and unavailable protection prevents launch. Record controls and reviewed evidence against the [S1 matrix](adr/0095-trust-boundaries-process-custody.md) before marking S1 PASS.

### 4. Real headed Linux / Windows (H1/H2) — 45% estimate · HOLD

[#135 H1](https://github.com/ther12k/ai-browser/issues/135) smoke and [#143 H2](https://github.com/ther12k/ai-browser/issues/143) interaction still lack reviewed real-display evidence in this snapshot. [Linux Xvfb CI](../.github/workflows/linux-headed-proof.yml) exercises the default-feature pair with automated input; `virtual_pass_not_real_proof` is preparation only. [PR #214](https://github.com/ther12k/ai-browser/pull/214) verifies batch binary attribution across runs, and [PR #215](https://github.com/ther12k/ai-browser/pull/215) fixed a stale rust-cache `target/linux-headed-proof` directory breaking the proof before it ran (workflow now clears it after cache restore; local anti-overwrite behavior retained) — CI hygiene, not H1/H2 evidence. Windows has [test-only build preparation](../.github/workflows/windows-headed-proof-exe.yml); the real H2 run is **pending proof PC / HOLD**.

- [ ] **Linux:** Use the real OS sandbox on a real display. Provide a trusted candidate archive for the actual pair; Xvfb CI uploads run evidence, not that archive. A matching local checkout alone does not confirm executable identity.
- [ ] **Windows:** On the proof PC, use a provenance-confirmed **test-only** pair inside attested disposable isolation and return the required host completion record per the [runbook](headed-proof.md). This can prove display/input only, not Windows shipping support or S1.
- [ ] **Both:** Follow the [H1/H2 runbook](headed-proof.md#pass--fail): two successful human-operated runs of the same verified pair with rendered fixture navigation, observed click/type/scroll/submit effects and clean shutdown. Return the manifest, run results, shell/fixture evidence, and screenshots; record visual review before claiming PASS. A virtual run, headless image, or build artifact alone does not count.

### 5. Lumen engine decision — 60% estimate · HOLD for Lumen page use

[PR #215](https://github.com/ther12k/ai-browser/pull/215) landed a shared VM boundary with an **opt-in Lumen backend for trusted fixtures only** ([backend boundary](js-backends.md)): Boa and Lumen run the same fixture contract (semantics, host call, persistent bindings, input cap, fuel abort/reuse, drop/recreate, rollback), Boa fixtures explicitly disable filesystem module loading (`IdleModuleLoader`), and requesting Lumen without the `backend-lumen` feature fails closed (`LumenNotBuilt`). **Boa remains the only page backend**; the shell, renderer config, IPC, DOM bindings and sandbox do not select Lumen, and the default renderer graph does not compile it. [PR #209](https://github.com/ther12k/ai-browser/pull/209) and [PR #210](https://github.com/ther12k/ai-browser/pull/210) remain open spike PRs, not a production engine decision. The fixture contract adds repeated teardown/recreation, hostile-script recovery, and a Linux before/after RSS smoke test for gross growth. This is not Test262, renderer parity, leak/RSS qualification, or an untrusted-code sandbox. At the pinned Lumen revision the `Symbol.for` registry is thread-local, not realm-isolated; the contract checks lookup usability, not isolation of the registry. Fixture fuel is not a time/heap equivalence between engines.

- [ ] Record an explicit candidate decision: retain Boa and defer Lumen, or require a separate reviewed engine-change gate. Before any Lumen page use, that gate must pass with candidate-bound evidence: a complete Lumen `JsEngine` implementation (DOM incl. accessors/proxies, event callbacks, history/navigation reports), the same browser contract suite and process regressions as Boa, measured termination across entry points, resource-limit evidence (peak heap/RSS and fuel/time behavior vs the Boa baseline), and teardown/isolation evidence in the renderer sandbox — then host-owned startup selection with Boa default, no live engine swap, and no failed-script replay on another VM. Shipping with Boa does not require landing the spike or enabling Lumen.

### 6. Navigation, tabs, and history — 65% estimate · partial

[Navigation/history policy](adr/0082-navigation-history-policy.md), [SPA history](adr/0088-spa-history-pushstate-popstate.md), [tab ownership](adr/0103-tab-ownership-groups.md), and [renderer IPC tests](../bins/tab_renderer/tests/process_ipc.rs) establish component and process-level behavior. They do not prove the shipped desktop tab workflow.

- [ ] On the headed candidate, demonstrate address/link navigation, open/switch/close across two tabs, per-tab back/forward/reload and same-document history, and failure/retry without losing the displayed page or corrupting history. Confirm tab ownership and navigation policy remain enforced across switches and denied transitions. Record any unsupported desktop behavior rather than inferring it from IPC tests.

### 7. Two agents — 70% estimate · synthetic core only

[#151](https://github.com/ther12k/ai-browser/issues/151) has a [synthetic headless two-agent E2E](two-agents-e2e.md) and [Tier 3 manual renderer respawn evidence](https://github.com/ther12k/ai-browser/pull/199). The [evidence manifest](epic-156-evidence-manifest.md) lists live shell integration, headed screenshots, automatic owner recovery, and session restoration as unproven.

- [ ] Demonstrate two synthetic accounts and agents in one live headed shell with isolated tabs, independent server assertions and reviewed screenshots for both dashboards. Require all [12 #151 acceptance criteria](two-agents-e2e.md#the-12-astra-criteria) to pass and record 20 consecutive end-to-end passes on the same candidate. Verify live shell/renderer wiring, recovery, and session restoration; manual respawn is not automatic recovery.

### 8. Reliability demo — 75% estimate · headed composition pending

[#155](https://github.com/ther12k/ai-browser/issues/155) has a [repeat oracle](adr/0119-reliability-harness.md) and a [one-command headless demo](adr/0120-demo-harness-composition.md). The [wrapper](../scripts/reliability_demo.sh) still reports headed proof blocked on #135/#143. PR #212 fixes the exit verdict bug; it does not add headed coverage.

- [ ] Compose the headed stage with the fixture, two-agent checks and artifact reporting on the declared candidate. Record consecutive results with no hidden retries, preserve classified failures and fresh, sanitized artifacts, and do not report a pass if a required stage is skipped.

### 9. Docs and evidence index — 80% estimate · partial

The [headed runbook](headed-proof.md), [epic evidence manifest](epic-156-evidence-manifest.md), [supply-chain guide](supply-chain.md), and [changelog](../CHANGELOG.md) are starting points. [#185](https://github.com/ther12k/ai-browser/issues/185) (DevTools agent-context annotations/comments) remains backlog, not release evidence or a blocker unless added to release scope.

- [ ] Document the supported targets, verified install steps, known limitations, and recovery/rollback steps. Link candidate-specific review and gate results from the evidence index and keep virtual, synthetic, and real-run claims separate.

## Implemented follow-ups

| Issue | Status | Evidence in the baseline |
| --- | --- | --- |
| [#204](https://github.com/ther12k/ai-browser/issues/204) | **Closed** (2026-12-23, via [#214](https://github.com/ther12k/ai-browser/pull/214) merge) | [PR #206](https://github.com/ther12k/ai-browser/pull/206) landed the [staged-pair implementation](../scripts/headed_proof.py): copy shell/renderer into a private run directory, check identity before launch, and recheck the same copies before and after each attempt. The archive verifier hashes and reads one open handle. The display-free self-test covers source replacement and staged-copy drift; neither implementation nor self-test is H1/H2 proof. |
| [#202](https://github.com/ther12k/ai-browser/issues/202) | **Fixed by #212, pending close** | [PR #212](https://github.com/ther12k/ai-browser/pull/212) and the [wrapper regression](../scripts/test_reliability_demo_exit.sh) establish failure-over-skip exit precedence for the headless demo stages. |
