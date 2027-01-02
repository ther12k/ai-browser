# Changelog — A Browser

Format: Keep a Changelog. Every task adds an entry under Unreleased; entries
move to a release section when merged via PR.

## Unreleased

### Added

- ADR-0125 slice 5: shell-only durable default-profile registry stores an opaque restore-partition handle and revision with strict versioned/checksummed records and atomic updates. This is not startup wiring and does not claim session restore; custody provisioning and multi-tab/startup integration remain.

- ADR-0125 slice 4 functional foundation: browser_shell now mints its
  initial renderer tab through a shell-owned `IdentityRegistry` and routes
  renderer events/startup-commit capture using that allocated ID instead
  of hard-coded `TabId(1)`. This is still one renderer/client: durable
  identity/profile registry, keyring custody provisioning, and real
  `startup_restore` apply remain unimplemented; no restore claim.

- Session-restore durable store + startup seam (ADR-0125
  slice 3 wiring core): `RestoreEnvelopeStore` persists
  sealed envelopes atomically (temp/fsync/rename/dir-sync,
  `0700` dir, `0600` owner-checked non-symlink files,
  exclusive flock) with idempotent delete and permanent
  per-handle revoke tombstones; `startup_restore` chains
  load, custody-key lookup, identity rebinding, exact-
  revision live rechecks, and policy-gated navigate-now
  apply preparation, failing closed on corrupt/revoked/
  wrong-key/stale/policy-denied input. Not yet called at
  real startup: the shell is still single-tab with no
  identity registry or custody provisioning, so no
  restored-session claim.

- Session-restore encrypted envelope (ADR-0125 slice 2 core):
  snapshots seal into an XChaCha20-Poly1305 envelope under a
  shell/owner custody key, bound to an opaque partition
  lookup handle as associated data; opening authenticates
  first, then rebinds identity by shell lookup (never
  deserialized IDs), with tamper/truncation/wrong-key/
  rebind-miss failing closed. No file storage, respawn, or
  startup navigation yet.

- Visual benchmark page + harness (`benchmarks/`): auto-run
  fixture rendering BENCH p50/p95 lines for JS loop/string/
  array-object, DOM mutation 1k/10k, style mutation, and onclick
  dispatch using proven APIs only; local harness serves the
  fixture on 127.0.0.1 and aggregates repeated runs. No
  Canvas/WebGL/animation/fetch or real-site claims.

- Session-restore apply core (ADR-0125 slice 3 core):
  `RestorePlan::prepare_apply` binds fresh nonzero tab IDs
  fail-closed (no source-ID resurrection, duplicates, or
  partial plans), policy-gates only the active tab's current
  entry as navigate-now, and leaves inactive/lazy history
  behind per-entry traversal gating. No persistence, respawn,
  or startup navigation yet.

### Fixed

- Neon final #242 HOLD 68 fixes: inline `onclick` and
  the IDL property are now one handler slot (last write
  wins, reassignment preserves listener position,
  `return false` cancels the default action);
  `background: <colour> !important` canonicalizes with
  priority preserved; style declaration splitting
  respects parentheses/quotes so data-URI values no
  longer corrupt neighbouring declarations; readonly
  field UA seed matches the painted READONLY_FILL for
  contrast; `parse_color` rejects multibyte hex instead
  of panicking on a byte slice.

### Security

- Triaged RUSTSEC-2026-0752 and RUSTSEC-2026-0740 (`zbus` 4.4.0)
  and RUSTSEC-2026-0741 (`zvariant` 4.2.0): lockfile-only via keyring's
  weak secret-service dependency (#147, tracking #250); the async
  stack is not selected, compiled, or linked. Patched versions are not reachable without a
  keyring/secret-service major upgrade. Time-boxed exceptions in both
  audit configs expire 2027-02-12; recheck on keyring upgrades.

- Triaged RUSTSEC-2026-0724 (`zbus` 4.4.0, unknown D-Bus
  header field cutoff, medium, published 2026-12-26):
  lockfile-only via keyring weak secret-service feature
  dependency (#147), async stack not selected/compiled/
  linked. Time-boxed ignore in `.cargo/audit.toml` +
  `deny.toml` expiring 2027-02-12, recheck on keyring
  upgrades. Removes the RustSec CI blocker for branches
  that include this exception.

### Restored

- Restored #240 (headed text paint + onclick property
  dispatch) by cherry-pick `c146db3e` + `5ef260c5` onto
  post-revert main `e450c941` (revert #241 merged
  2026-12-27). Merge gate (Rizky, updated 2026-12-28):
  Neon High final >=95 at the restore PR exact head, Dot
  verdict considered, and exact-head CI green; no verdict
  or CI result is claimed here for any later head.
  G-REAL/H1/H2/S1/release/deploy remain HOLD.

### Reverted

- Reverted #240 (headed text paint + onclick property dispatch,
  head `5ef260c5`, merge `6aba5d2b`) on process principle
  (Rizky direct decision 2026-12-27): it was merged
  2026-12-26 before the mandatory Gemini final review at the
  exact head arrived. Restore plan: cherry-pick
  `c146db3e` + `5ef260c5` onto post-revert main as a new PR,
  merged only after the then-current final-review gate
  passed at the restore PR exact head + exact-head CI green
  (gate since updated; see Restored entry above). No behaviour
  claim changes; G-REAL/H1/H2/S1/release/deploy remain HOLD.

### Fixed

- Headed viewport now paints text (2026-12-25 laptop
  real-display test on main `0fc15b1b`): the frame presented
  to the shell was painted by a box-only rasterizer
  (background fills + interactive borders, no glyphs), so a
  real page showed coloured bands with every label invisible
  and the body background stopped at the content band. The
  headed frame now goes through the same display-list + CPU
  backend as deterministic capture (pinned bundled DejaVu
  Sans, visual-honesty taint gate on text, root/body
  background propagated to the whole canvas); the box painter
  remains only as an explicit fallback when the display list
  exceeds raster caps. Agent-facing capture keeps the
  redacted variant. Regression test paints the exact laptop
  fixture and asserts white body glyphs, dark button-label
  glyphs, and background at the far viewport corner.
- `element.onclick = function () {…}` now dispatches: the
  event-handler IDL property registers into the same listener
  registry as `addEventListener` (reassignment replaces,
  `null`/non-callable clears, getter returns the handler);
  previously the assignment was a plain JS property a real
  click never invoked. Minimal live `element.style` added
  (`background` / `backgroundColor` / `color` / `cssText`,
  backed by the `style` attribute, invalid colours dropped
  per CSSOM), so handlers like
  `document.body.style.background = '#0a0'` take effect.
- Form controls no longer inherit page text colour/background
  in the cascade: the UA tier seeds buttontext/buttonface
  (white field for text inputs) below author declarations,
  matching the fills the display list already painted, so
  visual-honesty contrast is judged against the real fill
  instead of passing white-on-dark then painting
  white-on-light. Invalid `color`/`background` declarations
  now keep the cascade winner instead of clobbering it.
  Explicit `background: transparent` on a control paints no
  default fill. G-REAL/H1/H2/S1/release/deploy remain HOLD;
  this is not real-display qualification.
- Normal headed launch now honours a positional startup URL
  (`browser_shell http://127.0.0.1:8765/`): previously the
  argument matched neither the headless nor the headed-proof
  parser and was silently ignored, opening an empty viewport
  that never fetched the named page (2026-12-25 real-display
  laptop test). The URL origin must exactly match the
  operator-declared `AI_BROWSER_ALLOWED_ORIGIN` or the launch
  is refused before any window/renderer exists (fail-closed,
  ADR-0096 unchanged); unknown arguments are now refused with
  usage text and `--help` prints it. Navigation runs through
  the same gated `navigate` path as headed proof once the
  renderer connects. G-REAL/H1/H2/S1/release/deploy/macOS
  remain HOLD; this is not real-display qualification.
- Lumen trusted-fixture teardown now fails closed after a panic: if a
  fixture realm drops during panic unwind, its thread is poisoned and
  later Lumen fixture construction on that thread returns
  `LumenThreadPoisoned` instead of reusing possibly inconsistent
  thread-local GC/Symbol registry state. Clean drop still frees the
  thread for the next realm. Fixture-only; not renderer teardown, S1,
  or Lumen page-use evidence. Boa remains the only page backend,
  Lumen opt-in trusted-fixture only. G-REAL/H1/H2/S1/release/deploy/
  macOS remain HOLD.

### Added

- The dense accessible-name benchmark receipt is now schema version 2: it
  retains the tested checkout SHA and the PR base SHA alongside the exact
  PR head commit, each validated independently (`unknown` when missing or
  malformed). CI also runs the example's helper tests explicitly
  (`cargo test --locked -p dom_css --example accessible_name_dense_bench`).
  Receipt-only; timing still never gates and no production behavior
  changes. G-REAL/H1/H2/S1/release/deploy/macOS remain HOLD.

- The dense accessible-name release benchmark emits a JSON measurement receipt
  with fixture, result, timing, and runner details. CI logs the receipt for a
  future budget decision; no latency threshold or production behavior change.

- The JS-backends workflow now runs a `rss_plateau` example for both
  trusted-fixture backends: 50 realm create/eval/drop cycles after
  warmup, printing a sampled RSS receipt (baseline, sampled alive
  peak, final post-drop, second-half plateau range, kernel `VmHWM`)
  with gross-growth tripwires. Sampled evidence only; not leak/RSS
  qualification, renderer navigation evidence, or a peak-RSS budget.
  G-REAL/H1/H2/S1/release/deploy/macOS remain HOLD. Boa remains the
  only page backend, Lumen opt-in trusted-fixture only.

### Fixed

- The CI-only Linux release-pair marker gate now compares complete ring
  license marker lines exactly (whole-line match) instead of substrings,
  so a marker embedded in a longer altered line fails the gate. CI-only;
  not a release or clean-machine evidence. G-REAL/H1/H2/S1/release/deploy
  remain HOLD. Boa remains the only page backend.

- Viewport pointer input now routes by the latest winit position instead
  of stale egui hover state from the previous UI pass, and egui repaint
  requests are honored on static pages. Panel, resize-edge, overlay, and
  keyboard consumption remain guarded. This fixes a shell routing defect
  consistent with recurring virtual Xvfb headed-proof first-click loss;
  the historical input-loss cause is not confirmed. Failed headed-proof
  runs now print a bounded reason in CI logs, and proof logs record
  bounded click-drop reason codes. Virtual-display evidence only;
  G-REAL/H1/H2/S1/release/deploy remain HOLD. Boa remains the only page
  backend, Lumen opt-in trusted-fixture only.

### Added

- Shell startup-failure delivery is now unit-tested at the wake-event
  seam: the IPC bridge constructs the `RendererStartupFailed` event
  with the exact reason, suppresses it while the shell is exiting,
  and delivery moves the side panel to `StartupFailed` with the task
  draft preserved and viewport input blocked. Behavior-preserving
  extraction only; not headed or real-display proof.
  G-REAL/H1/H2/S1/release/deploy/macOS remain HOLD. Boa remains the
  only page backend, Lumen opt-in trusted-fixture only.

- Renderer navigation tests now verify that a fetch failure leaves the
  displayed page, history, and generation unchanged, that a subsequent
  navigation commits, and that cancellation clears the in-flight count
  before the fixture can respond. A mid-history fetch failure also keeps
  the forward branch replayable, while a successful mid-history push
  truncates it. Test-only; no production behavior change.

- The Boa and opt-in Lumen fixture contract now exercises 25 realm
  lifecycles, hostile synthetic scripts and recovery, and Lumen's
  single-active-runtime slot. Linux children log before/after RSS and
  bound gross growth; this is a smoke test, not leak/RSS qualification.
  These fixtures do not establish an untrusted-code sandbox. Boa remains
  the only page backend.

- Linux renderer sandbox probe now checks host baselines for three
  seccomp syscall denials and for Landlock's outside-shm rename,
  truncate, and remove denials. Adds an in-shm rename control and
  observed-only AF_ALG/AF_VSOCK checks. Test-only; OS TCP policy is
  still port-scoped. Endpoint egress is unproven; S1 (#136) and
  G-REAL remain on HOLD.

- CI-only Linux artifact for the locked, default-feature
  release-profile `browser_shell` and `tab_renderer` pair, with a
  provenance manifest, SHA-256 checksums, and `THIRD_PARTY_NOTICES`.
  This is not a release or clean-machine install, launch, or removal
  evidence; packaging, release, deploy, H1/H2, S1, and G-REAL remain on
  HOLD.

- Deterministic async navigation ordering tests (Blood slice A):
  fake loopback HTTP fixture proves A1 -> B -> A2 -> A3 commits
  in request order with a fresh navigation generation per commit
  (same URL is not identity, including consecutive same-URL
  replacement), and dropping a pending navigation leaves commit
  state unchanged even as the fixture attempts a late response
  before serving the next navigation. Test-only; no production
  behavior change.

### Changed

- Production readiness checklist reconciled through [PR #222](https://github.com/ther12k/ai-browser/pull/222)
  (`216afb26`). Docs only: the docs and evidence index estimate rises from
  80% to 85%; technical estimates and all HOLDs are unchanged.

- Production readiness checklist refreshed to the #215 baseline
  (`89e220f`): Lumen is now an opt-in trusted-fixture backend
  behind the shared VM boundary with Boa still the only page
  backend; G-REAL/H1/H2/S1/release HOLDs unchanged. Docs only.

### Fixed

- The Linux virtual headed-proof harness verifies where the pointer lands
  after synchronized moves, including at screen edges and across monitors.
  Every click, including scroll and submit, requires a distinct jiggle
  and a verified target. Moves are time-bounded and allowed to settle.
  Forwarding attempts refresh focus and geometry; exhausted retries still
  fail with pointer, focus, and geometry diagnostics and a debug screenshot
  attempt. Virtual-display evidence only.

- Renderer sandbox startup now honors explicit ports in declared
  HTTP(S) origins with paths, queries, or fragments, and rejects
  malformed origin or connect-port declarations before launch
  (empty comma entries no longer count as a declared network
  profile). The GUI bridge stops waiting for IPC when renderer startup
  fails; the side panel shows the failure and disables task submission.
  Tier3 fixture port ranges remain supported. Partial hardening only;
  #136 remains open and S1 stays HOLD.

### Added

- `js_runtime` now has a shared VM boundary and an opt-in Lumen backend
  for trusted fixtures. Boa remains the only browser page backend.
  See [JavaScript backend boundary](docs/js-backends.md). Boa trusted
  fixtures explicitly disable filesystem module loading
  (`IdleModuleLoader`); the page backend is unchanged.

- Isolated disposable headed proof (ADR-0123, superseding
  ADR-0122 before merge; Refs #135/#143/#136): the shipped
  renderer is fail-closed on non-Linux in every mode,
  including `--headed-proof`. Non-Linux proof uses a
  separate test-only build
  (`isolated-headed-proof-test-only` feature, never
  shipped) inside Windows Sandbox or a disposable VM,
  with harness isolation attestation (kind, boundary,
  no user files/credentials, synthetic loopback only;
  Windows Sandbox account probe) recorded in the manifest.
  Host launch binding: one-time nonce challenge in the
  read-only bundle, guest response in the outbox, host
  completion consuming the nonce against host-owned state
  outside mapped folders; prepared/dry-run/stale/replayed
  evidence never verifies. Sandbox is launched from a
  host-owned sealed read-only copy of the validated
  profile in the state dir, never the editable source
  path, and completion re-validates that sealed copy
  against the recorded canonical mappings and derives
  the evidence output scope from the stored canonical
  writable mapping of the sealed launch, never from the
  editable source profile.
  Display/input proof only, not
  sandbox/S1 evidence; G-REAL HOLD.

### Fixed

- Demo harness exit status now follows the combined
  verdict: failure takes precedence over skip, so an
  oracle skip (exit 3) can no longer mask a failed
  two-agent stage; exit 0 requires both stages to pass
  (Refs #202/#155). Stub-cargo wrapper regression in CI.

- Headed proof archive rewind and manifest path probes now
  run inside the I/O catch (stored fail reason, never a
  traceback), and a manifest appearing in the stage dir
  after staging recorded none (absent -> present) is a
  staged-identity mismatch with presence + digest recorded
  (Refs #135/#143, preparation only).

- Headed proof hashing I/O errors (missing/locked exe,
  manifest, or archive mid-hash) now normalize into stored
  fail manifest reasons instead of a traceback that loses
  blocker evidence; an unreadable file never matches its
  staged hash. The self-test also drives the entry point
  end-to-end with a synthetic fake shell
  (argument → run → manifest), so wiring regressions fail
  in CI, not on the proof PC (Refs #135/#143,
  preparation only).
- Headed proof stages and verifies the exe pair in a
  private run directory before launch; both attempts run
  the same staged copies with per-attempt identity
  records, and the trusted archive verifier hashes and
  reads one stable open handle (Refs #135/#143,
  preparation only).
- Headed proof trusted provenance now binds the actual
  downloaded artifact archive: `--trusted-artifact-archive`
  is hashed against `--trusted-artifact-digest` and the
  executed pair plus manifest are read back from inside
  the zip before `confirmed_artifact`. Metadata alone is
  `pending_provenance_verification`; an archive that does
  not contain the executed pair fails closed (Refs
  #135/#143, preparation only).
- Headed proof `validate_run` now requires exactly one
  clean `renderer_exited` and one `proof_finished`
  terminal event; duplicate or conflicting terminal
  events fail closed in either order instead of trusting
  the first (Refs #135/#143, preparation only).

### Added

- Windows headed proof exe workflow
  (`.github/workflows/windows-headed-proof-exe.yml`,
  Refs #135/#143): `windows-latest` debug build of
  `browser_shell.exe` + `tab_renderer.exe` (`--locked`,
  `-D warnings`), uploaded as an artifact with `SHA256SUMS`
  and a `manifest.json` binding the pair to the exact git
  SHA, so a proof PC without a Rust toolchain can run the
  headed proof. Build-only; CI is not real-display proof and
  #135/#143 stay open, G-REAL HOLD. Also fixes the first
  Windows-only `-D warnings` failure it exposed:
  `owner_net` jar directory builder is `mut` only on unix,
  where its mode is set. The headed harness environment
  probe no longer requires Git: a missing git binary records
  `git_status: unavailable` instead of crashing manifest
  formation. Artifact metadata beside the exe pair only
  proves `bytes_match`; provenance is `confirmed_artifact`
  only against an independently supplied
  `--expected-git-sha` (mismatch fails the run), and
  malformed artifact metadata is invalid evidence, never a
  crash (self-test covers all three). Artifact evidence
  beside the exe pair is authoritative for the pair: a
  matching checkout HEAD never overrides a stale or
  discordant artifact manifest. A functional real-display
  pass without confirmed executable identity is
  `incomplete_identity_unconfirmed`, never
  `pass_pending_visual_review`; virtual runs stay labeled
  preparation evidence. A bare matching checkout is
  `source_only_checkout` preparation, not confirmed
  identity: stale `target/debug` binaries are not linked
  to the checkout by HEAD alone. Local manifest
  self-agreement (including a rewritten manifest around
  repackaged old exes) is only
  `self_consistent_artifact_unprovenanced`; confirmation
  additionally requires trusted GitHub provenance
  (`--trusted-run-id` matching the manifest
  `workflow_run_id`, now recorded by the workflow, plus
  `--trusted-artifact-digest` for reviewer verification).
  A supplied identity mismatch fails even virtual runs.

- Headed proof preparation (ADR-0121, Refs #135/#143):
  loopback-only `browser_shell --headed-proof` mode with
  sanitized JSONL evidence, plus
  `scripts/headed_proof.py` synthetic fixture, OS-level
  screenshots, operator mouse/keyboard/scroll/submit
  checkpoints, repeat runs, and hashed manifest. Virtual
  or non-interactive runs are preparation evidence only;
  #135/#143 stay open until real-display proof passes.

- Crash respawn test now asserts disconnect
  classification, not any snapshot error (Refs #151).

- Epic #156 evidence manifest
  (`docs/epic-156-evidence-manifest.md`): proven
  synthetic/headless vs partial vs blocked, after
  PR #199. Does not close #156; G-REAL HOLD.

- Renderer manual respawn proof (Refs #151): Tier3
  kill tab A renderer, disconnected+fail-fast, fresh
  renderer same tab id + explicit re-navigation loads
  page again, tab B distinct document/epoch intact.
  Owner-side automatic recovery not proven; headed
  screenshots still owed; #151 open, G-REAL HOLD.

- Sandbox negative proof extended (Refs #136):
  symlink-in-shm, bpf, io_uring, `/etc/shadow`,
  AF_NETLINK/AF_PACKET, mount, keyctl all
  observed-denied only (host policy could deny too;
  no attributed enforcement claimed). Endpoint-scoped
  egress still unproven; #136 stays open, G-REAL HOLD.

- Demo harness composition (ADR-0120, Refs #155):
  `scripts/reliability_demo.sh [runs]` one command —
  oracle repeat (default 10, classified, no retry) +
  two-agent synthetic E2E, sanitized
  `target/demo-report.json`, headed reported blocked
  #135/#143, never claimed.

- Differential oracle C3 security, absolute
  (ADR-0118, Closes #154): five security cases join
  the pinned oracle case set (now exactly eleven).
  Synthetic URL userinfo credentials are refused by
  our client before any socket opens, on the initial
  URL (new fix in `TabNetworkClient`, every client)
  and on redirect hops, while Chromium strips userinfo
  and loads without `Authorization` — both pinned as exact expected
  divergences. Foreign-`Domain` and out-of-`Path`
  cookies are echoed by neither side. Credential
  presence only, never values. With visual
  (ADR-0071), semantic (ADR-0116), and network
  (ADR-0117), the #154 differential DoD is complete;
  thresholds unchanged, G-REAL HOLD.

- Reliability harness core (ADR-0119, Refs #155):
  `agent_visual_verify --reliability-runs N` repeats
  the full Chromium oracle exactly N times with no
  hidden retry or early exit, records every run
  classified pass/mismatch/skipped/error, flags mixed
  outcomes flaky (fail), and writes a sanitized
  `target/reliability-report.json` (counts/classes/
  metrics only). CI gate runs 3 repeats; 10 for
  local/demo. Headed/two-agent demo composition stays
  open on #155 (#135/#143).

- Differential oracle C3 network ledger
  (ADR-0117, Refs #154): every completed Chromium
  oracle run now also navigates synthetic loopback
  cases (plain document, redirect chain, 404,
  query-plus-fragment) with our network client and
  Chromium against a recording server, and compares
  the exact request ledgers (method, target, status,
  credential-header presence only, never values) and
  final body text. Cookie custody (our client never
  echoes `Set-Cookie`; Chromium does) and
  cross-origin redirect (our gate refuses before the
  second origin is contacted; Chromium follows) are
  pinned as exact expected divergences that fail if
  they stop diverging. GET document navigation only;
  subresources, form POST wire behaviour, and full
  security differential are not claimed and #154
  stays open. Geometry threshold, empty allowlist,
  and fail-closed SKIPPED behavior are unchanged.

- Differential oracle C3 semantic projection
  (ADR-0116, Refs #154): the Chromium oracle probe
  now also compares, per `data-oracle` element and
  exactly, normalized role class, accessible name
  (nameable classes or `aria-label`/`aria-labelledby`
  only, flags equality-checked), value (password by
  presence only, suppression keyed on the native
  control type, never the value), and
  checked/disabled (incl. fieldset-inherited)/
  readonly/interactive state
  against our layout tree; any mismatch fails the
  fixture and is reported in the scorecard without
  raw page text. Geometry threshold, empty
  allowlist, and fail-closed SKIPPED behavior are
  unchanged; network/security differential is not
  claimed and #154 stays open.

- Workflow corpus C1 nav-failure fixture
  (ADR-0115, Refs #152): manifest version 6 adds
  WF-17 `nav-failure` — a typed draft survives a
  dead-destination link navigation and form POST,
  both `navigation_failed` with do-not-retry /
  completion-unknown warnings and the draft value
  asserted unchanged, then a recovery link lands
  on the done page; committed fixture count 22
  under the pinned cap of 24; baseline promoted
  from the CI scorecard with evidence.
  Loopback failure boundary only; no real server
  processing claimed.

- Workflow corpus C1 spa-handoff fixture
  (ADR-0114, Refs #152): manifest version 5 adds
  WF-16 `spa-handoff` — an empty draft shows
  the in-page error with the URL label unchanged,
  a typed draft is handed
  to a `pushState` route through history state
  and rendered exactly there with the input
  cleared (actual value asserted), history back
  restores the exact draft from the draft entry
  state (value asserted), forward re-renders the
  handoff from state, and an edited draft hands
  off the distinct updated value, traversed back
  and forward again with values asserted and the
  old handoff absent; readonly typing
  is policy-refused and the rendered reference
  proves no mutation; committed fixture count 21
  under the pinned cap of 24; baseline promoted
  from the CI scorecard with evidence.
  Same-document page script plus history state
  only; no server-side session, cross-document
  state transfer, or storage persistence claimed.
  Synthetic only, G-REAL HOLD; #152 stays open.

- Snapshot known-empty value contract (Refs #152):
  value-bearing controls (text input, textarea,
  select) with an absent/empty raw value now
  surface `Some("")` when the visual-honesty gate
  passes, distinct from unavailable/withheld
  (`None`: password, camouflaged/hidden,
  whitespace-only). Corpus `value_equals` stays
  strict, so a missing value never satisfies an
  empty-value assertion.

- Workflow corpus C1 form-review fixture
  (ADR-0113, Refs #152): manifest version 4 adds
  WF-15 `form-review` — confirming before review
  and after a post-review edit both stay in-page
  with exact statuses, the review panel shows the
  exact entered values and re-review replaces them
  with distinct updated values, and the final
  confirmation is rejected once (`human_refusal`)
  before approval submits; committed fixture
  count 20 under the pinned cap of 24; baseline
  promoted from the CI scorecard with evidence.
  Page-script review gate only; no server-side or
  multi-page review session claimed. Synthetic
  only, G-REAL HOLD; #152 stays open.

- Workflow corpus C1 form-validation fixture
  (ADR-0112, Refs #152): manifest version 3 adds
  WF-14 `form-validation` — page-script validation
  where each invalid submit (empty required name,
  too-short invite code, unchecked agree) stays
  in-page with an exact status and no navigation,
  readonly typing is policy-refused, and only the
  fully valid form submits; committed fixture
  count 19 under the pinned cap of 24; baseline
  promoted from the CI scorecard with evidence.
  Native HTML constraint validation is not
  claimed. Synthetic only, G-REAL HOLD; #152
  stays open.

- Workflow corpus C1 login-post fixture
  (ADR-0111, Refs #152): manifest version 2 adds
  WF-13 `login-post` — a login-shaped POST where
  password typing is refused and the exact echo
  body `account=fictional-user&remember=on`
  proves the credential field never reached the
  wire; runner cap raised deliberately 17 -> 24
  with committed count (18) and cap both pinned;
  sanitizer tightened to refuse a prefilled
  password value (`prefilled_password_value`);
  baseline promoted from the CI scorecard with
  evidence. Synthetic only, G-REAL HOLD; #152
  stays open.

- Workflow corpus C1 first slice (ADR-0110,
  Refs #152): version 1 manifest
  (`docs/workflow-corpus.md`, WF-01..WF-12) over the
  merged fictional login/navigation/forms/injection
  corpus fixtures with exact step/outcome counts and
  failure classification for every refusal class
  (policy/human/renderer/navigation/target-absent),
  pinned by `crates/ai_bridge/tests/workflow_corpus.rs`
  together with a baseline fixture/step-total check, the sanitization
  gate clean on the committed corpus at exactly the
  17-fixture cap, each sanitizer violation class
  refused on synthetic temp corpora, task-parser
  expected refusals, and the #139 fixture version
  pin. No new fixture/baseline (promotion remains
  explicit with evidence), synthetic only, G-REAL
  HOLD; #152 stays open.

- Two Agents, Two Accounts, One Browser — synthetic
  headless E2E (ADR-0109, Refs #151): two MCP
  agents on one shared registry/engine
  (`McpServer::new_shared`; locks scoped to the
  decision, poison fails closed) log in to the
  two-account HTTPS fixture as alice/bob (MCP type
  username + owner-side password fill + confirmed
  submit; password-field typing hard-denied), run
  50 interleaved actions with exact server-ledger
  assertions, and prove cross-agent denial,
  injection-no-privilege, stale/expiry/replay
  denial, encrypted-jar restart preserving both
  logins, logout-one and revoke-one with the other
  agent intact, and a secret scan over all MCP
  lines/confirmations — repeated 20 consecutive
  times. Headed screenshots and the live
  shell/renderer pair remain owed (#135/#143);
  #151 stays open, G-REAL HOLD. Criteria mapping in
  `docs/two-agents-e2e.md`. Oracles: the dispatch
  oracle counts every shell-source `perform()` entry
  (not only successes), the server ledger is compared
  through a monotonic cursor so every request is
  asserted exactly once, and the secret scan covers a
  shell-lifetime transcript preserved across restarts.
- `McpServer` shell accessors: `registry_mut()` and
  `engine_mut()` return `Option<MutexGuard<'_, ..>>`
  (`None` = poisoned lock, fail closed); `policy_mut()`
  and `source_mut()` borrow `&mut self`. A guard lives
  only as long as that borrow: never hold it across
  `handle_line` or connection teardown (`disconnect` /
  drop), which acquire the same mutexes.

- MCP actions capability-scoped (ADR-0108, #150):
  `page.navigate`/`page.click`/`page.type`/
  `page.submit` join the read-only MCP tools on the
  renamed `McpServer` (shell-bound session +
  capability + PolicyEngine; identity/confirmation
  parameters rejected). Every action is bound to the
  observed DOM+layout epoch pair and passes tab
  ownership + capability preflight before any shell
  source is invoked, epoch/content freshness,
  effect-based capability authorization (form-control
  click also needs `Submit`, link click also needs
  `Navigate`), and PolicyEngine evaluation; denied
  actions are generic, indistinguishable, and zero
  side-effect. Confirmation-required operations
  (human-confirmation grants, submit always,
  high-impact/cross-origin/sensitive risk) run only
  after shell confirmer approval of the exact
  operation (deny-all default, single-use, hard-deny
  never confirmable; every material destination shown
  with its kind and complete origin), with
  identical-snapshot and fresh-clock expiry
  revalidation immediately before dispatch (no
  trusted clock = fail closed). Session
  create/destroy remain shell-only explicit grant (no
  MCP tool); disconnect is guaranteed on stdio
  EOF/error/drop. Synthetic source only; G-REAL HOLD.

- MCP read-only (ADR-0107, #149): local stdio
  JSON-RPC server bound by the shell to one live
  session + capability (identity never from tool
  parameters; identity-shaped arguments rejected).
  Exactly two read-only tools — `tabs.list`
  (owned tabs restricted to grant tab scope,
  capability-live gated, no cross-agent
  enumeration) and `page.observe`
  (ownership + capability preflight before the
  snapshot source is asked,
  capability `Read` against the snapshot origin,
  stale content denied, output only NonceFramer-
  framed with password values redacted and URL
  userinfo stripped). `cookies.export`,
  `credentials.read`, `javascript.eval`, and unknown
  tools deny generically; foreign/missing tab and
  revoked/expired/out-of-origin capability are
  indistinguishable. Shell-supplied time,
  human-confirmation grants never allow read-only,
  disconnect revokes session grants (teardown).
  Synthetic source only; actions #150, G-REAL HOLD.

- Capability engine (ADR-0106, #148): shell-issued
  scoped grants {agent, session, tab scope, canonical
  origins, actions, expiry (≤24h, exclusive), approval
  mode, revocation generation} validated default-deny
  with live session/tab-ownership rechecks, immutable
  scope (page content cannot expand), single/session/
  generation revocation with stale-replay denial,
  human-confirmation mode that is never an allow,
  redirect-hop re-authorization, and a bounded redacted
  audit trail. Engine only; MCP dispatch wiring is
  #149/#150, G-REAL remains HOLD.

- Session/isolation corpus C2 (#153): 14 scenario-level
  regression fixtures (ISO-01..ISO-14, manifest in
  `docs/isolation-corpus.md`) combining identity, tab
  ownership/groups, partitioned jars/storage, and
  encrypted persistent jars — two partitions same origin
  zero leakage, encrypted restart per partition,
  cross-partition file swap and cross-profile copy
  rejected, revoke/offline-revoke durable across restart
  with the other partition intact, ephemeral restart
  persists nothing and refuses existing jars, cross-agent
  tab/group ops denied, disconnect/reconnect/retire
  authority lifecycle, foreign-registry IDs carry no
  authority, and Set-Cookie/origin/label injection
  fixtures gain no privilege. Synthetic only; no
  shell/dispatch/MCP or real-account claim (#148-#151,
  G-REAL still blocked).

- Encrypted persistent cookie jars (ADR-0105, #147):
  owner-side `EncryptedJarStore` — per-partition DEK wrapped
  by a per-profile KEK held only in the OS keyring (Linux
  Secret Service; explicit ephemeral mode otherwise, never
  overwriting an existing jar), canonical header +
  XChaCha20-Poly1305 format v1 with header/wrap AAD binding
  profile/partition/generation, fail-closed load (tamper,
  unknown format, missing key, revoked), crash-safe tombstone
  revocation incl. keyring-down offline logout, 0700/0600 +
  O_NOFOLLOW + flock + atomic rename filesystem discipline
  (existing jar/tombstone destination owner/type/mode checked
  before replacement; startup sweep deletes orphan ciphertext
  only next to a tombstone validated as evidence (metadata +
  exact 40-byte record naming this profile/partition), an
  unsafe or malformed tombstone preserves both files and
  fails load/save closed;
  post-rename directory-sync failure
  reported as `DurabilityUncertain`, distinct from pre-rename
  `WriteFailed`).
  Synthetic only; shell wiring deferred (#148/#151), G-REAL
  remains blocked.

- Session/storage partition (ADR-0104, #146): partitioned
  owner-side cookie jars (mandatory partition key, no global
  fallback), session-scoped origin storage + cache keyed by
  partition, two logins same origin with zero leakage in tests.

- Tab ownership registry + groups (ADR-0103, #145): every tab op
  (read/control/close/takeover) validates owner + live session,
  cross-agent always denied, no transfer path; issuer-bound
  `TabGroupId`, groups are UI-only and grant no access,
  deterministic session-scoped group listing. Registry
  provides the checks; existing dispatch paths do not enforce
  them yet (#148-#150 wiring).

- Agent identity primitives (ADR-0102, #144): shell-issued opaque
  `AgentId`/`SessionId`/`PartitionId` (private fields, no
  `Deserialize`, monotonic checked, issuer-bound), persistent partition vs
  ephemeral session, reconnect mints a new session with no
  authority carried over, tab binding, retire revokes sessions
  and tabs.

- Failure-recovery proofs (ADR-0101, #142): Tier3 two real tabs —
  killing tab A during a pending navigation fails it fast and
  leaves tab B document/epoch intact with stale actions still
  rejected; Tier2 malformed IPC disconnects only that tab.
- Owner-side cookie jar and credentialed fetch (ADR-0100, #141):
  new `owner_net` crate linked only into `browser_shell` —
  RFC 6265bis-subset jar (domain/path/Secure/HttpOnly/SameSite/
  expiry/prefix hardening, redacted Debug, no value enumeration),
  per-hop attachment with cross-origin/downgrade stripping of
  Cookie+Authorization, credential-free subresources, logout
  deletion. Fixture v2 ledger records authorization presence and
  a synthetic redirect route. Synthetic only; renderer stays
  credential-free, #136/G-REAL remain open/blocked.

### Fixed

- `flex` shorthand now accepts the basis before the
  grow/shrink group (`flex: 120px 2 0`, `flex: 120px 2`),
  matching the factor-first forms; invalid declarations
  still preserve the cascade winner (#80).
- Visual verification CLI can open `media_query_narrow`:
  golden case source/viewport now come from shared
  `GOLDEN_CASES` metadata (source `media_query.html`,
  480×720) with an explicit oracle exclusion (480px is
  below headless Chromium's 500px minimum window), and
  a CLI smoke test asserts PNG dimensions (#81).
- GET/POST form serialization no longer drops named fields
  marked only `aria-disabled="true"` (#91): entry-list
  construction now uses HTML-disabled (own `disabled` /
  `fieldset[disabled]`) while interaction refusal keeps
  treating `aria-disabled` as disabled. Password exclusion
  unchanged.
- Enter/Space on a `<select>` with duplicate option values
  no longer gets stuck cycling the duplicates (#109): the
  selected option is tracked by node identity, so
  `a, a, b` reaches `b` and the painted label follows the
  chosen duplicate. Value-addressed selection and
  programmatic value writes select the first matching
  enabled option.
- Overflow container scroll offset no longer jumps back
  to a stale value after content shrinks and regrows
  (#85): the clamped offset persisted on commit (Dot #89
  loop 2) is now covered by an exact shrink-then-regrow
  regression proving the clamped position is retained
  in both the stored map and the painted box.

### Added

- Deterministic two-account HTTPS fixture (ADR-0099, #139): new
  test-support crate `test_fixture` serving synthetic alice/bob
  accounts over localhost HTTPS (login redirect, own-marker
  dashboard, logout invalidation, logical-clock session expiry)
  with a server-side request ledger for later isolation E2E
  assertions. Synthetic only; #136 and G-REAL remain open/blocked.
- Prompt-injection authority separation (ADR-0098, #138): page
  content is data, never authority — tool calls refuse smuggled
  approval/capability fields whole, delegation input can only
  narrow the operator policy (operator-record allowed-origin ceiling, budget
  clamp, shared-session downgrade), approval grants are mintable
  only by the dispatch modal flow, embedded-credential
  destinations hard-deny on Navigate/link paths, the modal
  summary labels page text untrusted and redacts query/fragment,
  and the observation frame redacts password values and URL
  userinfo. Append-only redteam fixtures with positive controls.
  #136 and G-REAL remain open/blocked.
- IPC fuzzing, admission, and resource limits (ADR-0097, #137):
  structural per-message caps in `ipc_proto::limits` enforced
  fail-closed on both receive paths (whole-message refusal,
  never truncation), tab binding, duplicate/replay/unknown-id
  response dropping before any state change, a partial-frame
  completion deadline, a bounded pending-RPC queue, plain-
  identifier `shm_key` validation, empty/trailing payload
  refusal, a deterministic seeded fuzz harness with a
  committed regression corpus gated explicitly in CI, and
  append-only redteam cases. Wire format unchanged; #136 and
  G-REAL remain open/blocked.
- Partial renderer OS hardening (ADR-0096; #136 remains open):
  required sandbox at launch, owner-side credential custody, and a
  restricted synthetic fetch profile. Landlock filesystem and
  TCP-connect confinement plus seccomp denylist, applied before the
  Tokio runtime and fail-closed when launch prerequisites are unmet.
  Spawn sites scrub the renderer environment; direct non-credential
  fetch is a scoped exception pending owner-proxied credential
  handling in #141. This does not establish endpoint-scoped OS
  egress or S1 PASS.
- Enforce Rust dependency policy in CI with cargo-deny and RustSec audit,
  including weekly scans, expiring advisory exceptions, and documented
  dependency and lockfile review (#140). Disable unused postcard default
  features to remove `heapless` and `atomic-polyfill` without changing the
  IPC wire format.
- Trust boundaries and process custody locked (ADR-0095, closes #134):
  keys, cookie jars and per-partition storage stay owner-side outside the
  renderer, owner-mediated credential attachment is mandatory, and the
  P0 proof matrix + G-REAL gate govern real-account access.
- Measurement-only dense accessible-name p95 benchmark and parity test (#133),
  with no CI latency gate. `history.go(±1)` is deferred to a separate task.
- Demand-gated page `location.assign()` and `location.href`: asynchronous
  first-wins requests, no page-triggered confirmation, and zero-fetch fragment
  commits. Cross-origin destinations require policy auto-allow and redirects
  are gated at each hop (ADR-0094, closes #132).
- Owner-side approval audit with explicit GUI human, takeover, harness, and
  policy attribution. The bounded in-memory log carries no page content and
  is not exposed to agents or IPC (ADR-0093, closes #131).
- GUI human clicks and keys pump policy-gated page history, and
  fragment navigation instantly scrolls to its target in the same
  renderer commit. Same-document Back/Forward restore saved viewport and
  container scroll instead of re-aligning to the fragment (ADR-0092, closes #130).
- Minimal `hashchange` + JS `history.back()` /
  `forward()` (ADR-0091, closes #128): page JS queues
  a direction only (single pending slot, no `go()`, no
  synchronous cursor move); the renderer emits
  `PageHistoryTraversalRequested{direction,
  navigation_id, epoch, layout_epoch}` after the
  commit and the shell owner (corpus step loop,
  subagent action loop, headless navigate) pumps it
  through the existing PeekHistory gate — honoured
  only for a same-document peeked entry, cross-
  document/cross-origin/`about:blank` silently
  dropped, `RequireConfirmation` denies for page JS
  (distinct `page_go_back` / `page_go_forward`
  kinds, no modal), chain cap 4 consecutive page
  traversals, stale bindings dropped, state stays
  owner-origin isolated. `hashchange` fires on
  same-document traversal fragment change (popstate
  THEN hashchange, shared one-mutation history-event
  budget) and on fragment-only navigation (new
  `location.hash` setter, fragment anchor clicks
  intercepted instead of fetching; form GET still
  fetches), never on push/replaceState; fragment
  entries preserve state + state_origin, same-value
  hash set is a no-op, settle loop caps handler hash
  sets at 4 rounds; corpus `spa-history` extended
  to 22 steps, baseline explicitly promoted. GUI
  shell does not pump page traversals yet (no
  standing policy owner; residual in ADR-0091), no
  scroll-to-fragment.

### Added
- Accessible-name parity + Space activation
  (ADR-0090, closes #125): one shared
  `Document::accessible_name` (aria-labelledby >
  aria-label > label > alt/value > content >
  placeholder > title) feeds both the semantic
  snapshot and the renderer activation identity;
  `KeyboardKey::Space` activates button/checkbox/
  radio and advances a focused select through the
  same policy gates and identity/link rechecks as
  Enter, never inserts text, never activates links,
  password hard-deny unchanged; corpus
  `accessible-space` fixture (17 fixtures).

### Added
- SPA history pushState/replaceState + popstate
  (ADR-0088, closes #119): `NavHistory` entries carry
  `{url, state JSON <=64KiB, same_document, scroll}`
  (100-entry cap, oldest non-current evicts); JS
  `history.pushState/replaceState/state/length` plus
  read-only `location`/`window` popstate listeners, no
  `location.assign`, no `hashchange` (residual);
  push/replace URLs must be same-origin http/https
  without userinfo, validated in JS and again in the
  renderer before commit, state JSON-subset only and
  never in snapshots/IPC/logs; committed pushes advance
  DomEpoch (URL identity) but not NavigationId;
  same-document traversal fetches nothing, restores
  scroll, and dispatches `popstate` through the
  existing PeekHistory/expected_target gate with
  `same_document` bound into the traversal message
  (fail-closed, gate identical, userinfo history
  targets now hard-deny); corpus `spa-history` fixture
  (15 fixtures), baseline explicitly promoted.
  State is owner-origin isolated (Dot #120 loop1):
  a traversal/reload redirect landing cross-origin
  reads `history.state` null and clears the stored
  state; mutation budget/queue are rechecked after
  page callbacks.

### Security
- Link href handler-rewrite recheck (ADR-0086,
  closes #116): the `link_destinations` sidecar
  names the link-activation destination (nearest
  ancestor-or-self `<a href>`) for every node, so
  policy gates descendant-in-link click/Enter
  destinations (PressKey Enter now gates it for
  button/checkbox/radio too); the renderer captures
  the exact policy-evaluated destination before any
  handler stage and refuses agent Click/Enter
  navigation when the final link destination differs
  at all — same-origin, cross-origin, blocked,
  `javascript:`/`data:`, or a handler-added href —
  with zero network to the rewritten href, document
  and history preserved, mutation committed; form
  submissions keep the ADR-0085 recheck by
  provenance; human takeover (the approver) still
  honours rewritten hrefs; corpus `link-href-recheck`
  fixture (14 fixtures).

### Fixed
- Assigning an encoded-equivalent `location.hash` no longer adds a duplicate
  history entry, fires `hashchange`, or spends the history-event budget (#157).
- Explicit navigation-failure outcome (ADR-0089,
  closes #122): `ActionOutcome.triggered_navigation:
  bool` becomes tri-state `navigation:
  NotTriggered | Committed | Failed`. A click, Enter
  activation, or form submission whose destination
  fetch fails (or a redirect hop / gate refuses, or
  the over-cap POST backstop refuses) now reports
  `Failed` instead of a silent success snapshot of
  the old document; document/history unchanged,
  action side effects committed, no URL/error text
  in the reply. The shell surfaces `navigation
  failed: ...` stating completion is unknown (a
  submission may already have succeeded server-side)
  and forbidding automatic retry; the agent verifies
  the outcome and re-observes before any retry.
  Corpus gains the `navigation_failed` expected
  outcome; `redirect-gate` escape click
  now expects it instead of `ok`.
- Hit-test p95 audit + CI release p95 budget
  (ADR-0087, closes #115): the ~41ms release-CI
  hit-test p95 was not hit-testing — `write_frame`
  wrote the 4-byte IPC length header and payload as
  two writes over the TCP loopback channel without
  `TCP_NODELAY`, so Nagle + delayed ACK stalled every
  snapshot round trip ~40ms regardless of DOM size
  (fixtures hold 10-24 tags; split-write ping-pong
  reproduced at median 101ms vs 0.02ms single-write
  locally). Frames are now one write, wire format
  unchanged, pinned by a counting-writer test; no
  occlusion/focus semantics change. Corpus benchmark
  gains opt-in `--capture-p95-budget-ms` /
  `--hit-test-p95-budget-ms` (validated, summary-echoed,
  breach blocks baseline promotion, never in
  `baseline.json`); release CI gates at capture 400ms
  (~2.7x worst observed 147.4ms) and hit-test 25ms
  (>2.5x worst pre-stall 9.42ms, below the 40.6ms
  stall floor) with 20 latency samples so p95 is not
  the max; debug corpus stays report-only.

### Added
- Controlled form POST + submit-handler recheck
  (ADR-0085, closes #113): `method=POST` submits a
  real `application/x-www-form-urlencoded` body
  from the shared `form_data_entries` collector
  (other enctypes and submitter overrides refused
  fail-safe); POST destination + exact body length
  sidecars pass the full destination gate with
  `FormSubmission` confirmation, cross-origin body
  exfiltration reason, userinfo and 64 KiB body-cap
  hard denies; renderer re-verifies the exact
  policy-evaluated form identity after handlers
  before sending; redirect semantics explicit
  (303/301/302 convert to bodyless GET, 307/308
  preserve through the ADR-0084 gate); corpus
  `form-post` fixture (13 fixtures) with POST echo
  server.

### Added
- Redirect-hop re-gating (ADR-0084, closes #111):
  shell-issued `NavigationGate` on Navigate /
  PerformAction / GoBack / GoForward / Reload IPC;
  renderer follows redirects manually (max 5 hops)
  validating every hop before connecting
  (http/https, no userinfo, blocked hard-deny,
  restricted exact-origin, hop origin = initial
  destination or approved, long-query exfiltration
  deny); refused hop = `NavigationFailed` with
  document/history/epoch preserved; corpus
  `redirect-gate` fixture (12 fixtures) via
  `*.redirect` 302 files.

### Added
- Aligned scroll-into-view, release p95, final-frame
  verification (ADR-0083, closes #108):
  `ScrollIntoView` agent action + `scroll_into_view`
  subagent tool (block/inline start|center|end|nearest,
  default nearest; policy parity with `ScrollToNode` —
  password hard-deny, occluded allowed, epoch-bound;
  renderer aligns innermost-first through nested scroll
  containers then the document, fixed no-op, hidden/
  password refused, no focus change; `scroll` tool
  unchanged); corpus `scroll_into_view` step +
  `expect_node visible` + `scroll-into-view` fixture
  (11 fixtures); scorecard/report `build_profile`
  (debug/release) + `latency_sample_count`, CI release
  corpus gate with p95 reported (not threshold-gated),
  debug gate retained; gated scorecard
  `final_frame_verified` (provenance present, epoch pair
  and viewport matching the final snapshot, sampled
  recapture hash equal, baseline sha equal).

### Added
- Policy-gated multi-document navigation & history
  (ADR-0082, closes #106): one shared destination
  gate (scheme/blocked/restricted/cross-origin/
  exfiltration, on whole hrefs and final encoded
  GET submission URLs) for Navigate, link click,
  Enter-on-link, form submission, and history
  traversal; `form_actions` sidecar for GET submit
  controls/text inputs (submit click now confirms);
  `PeekHistory` + `expected_target`-bound
  GoBack/GoForward and URL/navigation-bound gated
  Reload returning
  ObservationEnvelope; `navigate_history` subagent
  tool; `NavigationFailed` RPC reply for failed
  Navigate fetches; corpus `history` step kind +
  `navigation-history` fixture (10/10 fixtures,
  93/93 steps, score 100).

### Added
- Form + keyboard completeness (ADR-0081, Gemini Neon
  93 slice, closes #104): `PressKey` agent action +
  `press_key` tool (Tab/Shift+Tab/Enter/Escape bound to
  the focused node; password hard-deny in policy and
  renderer; Enter-on-text-input confirmation;
  keydown `key`/`shiftKey` + `preventDefault`;
  sequential focus order with radio-group stop and
  offscreen reveal; Escape closes dialog/blurs; Enter
  clicks/submits/newlines/advances select past disabled
  options); select value/label derived from options
  (selected/first-enabled, disabled optgroup refused,
  option text no longer double-paints, JS `value`
  agrees, intrinsic 16x16 checkbox/radio and
  label-sized select); checkbox/radio/select fire
  `input`+`change`; form GET includes select and
  excludes unchecked checkbox/radio; checked marker
  and select arrow inside the content box (raster
  asserted); corpus `form-keyboard` fixture (9/9
  fixtures, 75/75 steps, score 100). Tests 611 -> 614.

### Changed
- Unified line-wrapping + verified-font oracle
  (ADR-0080, closes #102): one shared line breaker for
  layout height and raster paint (incl. long-word char
  break, paragraphs, min-content = widest char);
  Chromium oracle probe verifies the pinned @font-face
  actually loaded and fail-closes on fallback
  (`font_verified` in scorecard); new `text_multiline`
  mixed-size wrap fixture in golden + oracle (16
  fixtures, worst delta 1.11px ≤ 2px, multiline 0.0px),
  Parley stays deferred. Tests 608 -> 611.

### Changed
- Security/subprocess/diff P1 cleanup (ADR-0079,
  Gemini Neon 93 residual, closes #100): deserialized
  inbound frame origins must be canonical
  `FrameOrigin::of_url` round-trips (numeric-IP and
  other non-canonical spellings hard-deny at policy,
  redteam append-only); `VerifiedProvenancedCapture`
  token makes the just-verified frame path
  unforgeable; Chromium oracle cleanup signals the
  process group via `libc::kill` with errno-based
  ESRCH classification under one unified 5s cleanup
  deadline (no external `kill`, no stderr parsing);
  form raster clipping asserted at the content box
  (padding ring included); real-pipeline proof that
  layout-only and readonly-only changes surface in
  `diff_since_observed`. Tests 605 -> 608.

### Changed
- Fontdue pair kerning + shared text measure
  (ADR-0078, Gemini sequence slice 4): compositor
  `text_width` and paint pen apply pair kerning
  (kern table; GPOS kern values identical for pinned
  DejaVu), layout text leaves measure with the same
  kerned pinned-font width instead of the 0.55em
  estimate, and a text-heavy `text_kerning` fixture
  joins the Chromium structural oracle (15 fixtures,
  pinned `@font-face`, probe measures after
  `document.fonts.ready`): max delta 1.11px ≤ 2px,
  so Parley stays deferred. Golden/corpus baselines
  re-promoted explicitly (corpus 8/8, score 100).
  Tests 603 -> 605.

### Changed
- VerifiedFrame redaction policy + dedup (ADR-0077,
  Gemini sequence slice 3): coarse mask quantization
  (64px origin grid, 256px width buckets, 64px height
  rows, viewport-edge clip exception) is now a shared
  `ipc_proto` contract enforced receive-side in
  `FrameProvenance::validate`
  (`ProvenanceError::RegionNotCoarse`); merged unions
  re-quantize outward so renderer output always
  conforms. PNG verification runs once per capture
  (no second sha256 + decode in
  `from_provenanced_capture` /
  `capture_verified_frame_png`). One origin
  normalization path, `FrameOrigin::of_url`, replaces
  the renderer/policy/headless parsers (headless no
  longer keeps userinfo/default-port/host-case
  spellings). Tests 599 -> 603.

### Changed
- Oracle/raster/subprocess integrity (ADR-0076, Gemini
  sequence step 2): corpus `png_diff_percent` renamed
  `initial_to_final_png_change_percent` — it measures
  task-visible initial-to-final frame change (hence
  17.6563% at score 100 on search-results), gated by
  exact baseline value and a 0..=100 range check, old
  name still readable. Form-control clipping now proven
  in rasterized pixels. Chromium oracle process-group
  cleanup + reader-thread confirmation run on every
  path, success included, fail-closed. `/proc` probe
  guarded to Linux (`kill -0` elsewhere). Oracle mean
  fields renamed `mean_per_side_delta_px` /
  `mean_of_fixture_mean_per_side_delta_px`. Tests
  594 -> 597. Fix loop 1 (Dot 89): oracle cleanup
  verifies the process group is actually gone after
  kill + reap (no false success), `kill -0` failure
  other than ESRCH is not proof of death, and the
  raster form-clip test proves all four sides
  (input, submit label, textarea). Tests 597 -> 599.
### Changed
- Epoch/diff identity binding + focus-lifecycle
  revalidation (ADR-0075, Gemini sequence step #91):
  `NavigationId` per committed navigation rides beside
  the pinned snapshot shapes in IPC; the diff ring
  stores layout epoch, navigation, and readonly ids per
  commit, so layout-only advances diff against the exact
  base pair, readonly-only mutations surface as updated
  nodes, and a diff base from a previous navigation
  (including same-URL reload) is refused with
  `DiffError::NavigationChanged`. The subagent frames a
  diff only when pair + navigation match the presented
  observation. A blur handler that invalidates the next
  focus target now stops the focus event itself via
  intermediate revalidation. Tests 587 -> 594. Fix loop 1 (Dot 88): one
  `ObservationEnvelope` per observation (no navigation
  re-read), base-entry navigation guard in the diff
  ring, `NavigationId(0)` fails closed.

### Added
- Sanitized offline corpus + scripted headless
  benchmark (step 5, ADR-0074): eight fictional
  fixtures under `tests/corpus/` (login-form,
  search-results, confirm-dialog, scroll-list,
  occluded-overlay, hidden-injection, textarea-note,
  cross-origin-link), each proving at least one
  expected refusal (password, disabled, rejected
  confirmation, below-fold absent, occluded, hidden
  absent, readonly, cross-origin). A sanitization gate
  in the new `ai_bridge::corpus` module refuses
  external URLs, subresource references, credential /
  email / phone / card patterns, oversized files, and
  unlabeled pages before any renderer spawns, reporting
  file + rule only. `browser_shell --headless
  --benchmark --corpus tests/corpus` serves each
  fixture from a loopback-only, traversal-proof,
  GET-`.html`-only server and runs observe-verify-act-
  verify steps through the real `GatedTabClient`,
  gated dispatch, `PolicyEngine`, and `VerifiedFrame`
  provenance — no LLM, no benchmark bypass, explicit
  per-step confirmation approval only. The JSON
  scorecard (steps, actions, epochs, frame hashes, PNG
  diff percent, layout-box accuracy vs baseline boxes
  at the 2px oracle tolerance, taint flags, redactions,
  capture/hit-test latency p95 reported but not gated)
  must match each committed `baseline.json` in both
  directions; promotion is an explicit local flag CI
  never passes. Baseline: 8/8 fixtures, 52/52 steps,
  score 100, layout-box accuracy 100% everywhere. CI
  gains a corpus benchmark gate step after the
  Chromium oracle. 16 new tests (12 corpus unit, 1
  headless parser, 3 real-renderer E2E incl.
  determinism and corrupted-expectation failure);
  workspace 558 -> 574 tests.
- Corpus benchmark edge honesty (Dot #90 loop 2,
  ADR-0074 amendment): duplicate role+name layout boxes
  are preserved into `layout_box_accuracy` (extra-box
  penalty actually fires; promotion refuses duplicates),
  sanitizer percent-decoding is byte-safe (no panic on
  `100%` followed by a multi-byte UTF-8 character),
  capped corpus reads refuse non-regular files before
  open and on the opened handle, a declared
  confirmation decision is one-shot (consumed by the
  first prompt, later prompts reject), and diagnostics
  plus scorecard failures carry static labels/outcome
  words only, never raw errors. ADR-0074 PNG diff range
  corrected to the committed baselines (0.3729% to
  17.6563%). 4 new corpus unit tests; workspace
  583 -> 587 tests.
- Corpus benchmark hardening (Dot #90 loop 1, ADR-0074
  amendment): offline isolation is now runtime-enforced
  — `SessionPolicy::restricted_origin` hard-denies
  navigate/link-click off the fixture origin (no
  confirmation override; cross-origin fixture now expects
  `policy_denied`), the renderer spawns with
  `AI_BROWSER_ALLOWED_ORIGIN` restricting its network
  client (fetch + redirect hops, proxies off, userinfo
  refused, invalid origin fails startup), and the
  sanitizer decodes entity/percent/JS-escape/concat URL
  spellings and refuses dynamic network APIs. Baseline
  honesty: `layout_box_max_delta_px` gated vs tolerance
  and baseline, extra/duplicate boxes lower accuracy,
  empty expected boxes score 0 and fail, >64 boxes is an
  explicit failure instead of silent truncation, promote
  is atomic. Resource caps bind during enumeration
  (entry budget, 32 files/fixture, symlink refusal) and
  before reads (`take`-capped task/baseline/server/
  sanitizer reads); timeout cleanup of the shm directory
  and confirmation responder is RAII. The task viewport
  is bound in the renderer before navigating and verified
  on every snapshot and capture provenance. Two baselines
  promoted after review (occluded-overlay, scroll-list:
  one box width 848 -> 728px, the true 800px-viewport
  geometry; frames/steps unchanged). 9 new tests
  (net restricted-client, policy restricted-origin, 6
  corpus unit, timeout-cleanup E2E); workspace 574 ->
  583 tests.
- Form controls end-to-end (step 4, ADR-0073):
  `button`, text-like `input`, `textarea`, and `a[href]`
  get a narrow UA style tier below author cascade,
  deterministic intrinsic sizing from the 0.55em text
  estimator (`size`/`cols`/`rows` capped, author size and
  min/max still win), stateful paint (disabled dimming,
  readonly fill, content-box clipping, multiline
  textarea, focus ring, non-password caret), autofocus,
  and fixed blur -> focus -> click/input -> change ->
  submit/navigation dispatch through Boa with
  `preventDefault` honored for submit buttons and links.
  `fieldset[disabled]` propagates with the first-legend
  exception; readonly typing is hard-denied in policy
  via `ObservedSnapshot.readonly_nodes` and repeated in
  the renderer as `NodeReadOnly`, while click/focus stay
  allowed. Actions advance `DomEpoch` exactly once,
  preserve and clamp document/container scroll, reveal a
  focused target pushed out by mutation, and verify
  through the post-action snapshot and `VerifiedFrame`
  provenance. Disabled/hidden/clipped/occluded refusals
  are covered by a four-control renderer matrix; the
  headless process test loads a form, clicks, types,
  submits, and verifies mutation, epoch, focus, value,
  provenance, and changed pixels. New
  `form_controls_states` golden fixture; reviewed raster
  baseline updates for `form_controls` and `occlusion`
  only. 24 new tests (incl. 2 append-only redteam);
  workspace 528 -> 558 tests. Fix loop 1 (Dot 84):
  handler-stage precondition revalidation, content-box
  raster clip for control text/caret, cleared textarea
  never repaints initial text (explicit placeholder).
  Fix loop 2 (Dot 89): lifecycle error paths commit the
  mutation epoch; human takeover shares handler-stage
  revalidation with a typing role guard; diff framing
  carries readonly metadata; persisted container scroll
  offsets clamp on commit; submit/button input labels
  paint directly under the content-box clip.
- VerifiedFrame provenance + deterministic tainted-region
  redaction (step 3, ADR-0072): captures carry
  `FrameProvenance` (DomEpoch + LayoutPaintEpoch, primary
  origin + sorted/capped origin set, taint flags,
  redacted regions) beside the PNG in `ProvenancedCapture`
  (IPC shape change, renderer+shell together;
  `CapturedFramePng` shape pinned by the append-only
  redteam suite). The renderer computes tainted regions
  from the capture's own layout tree (honesty-rejected
  text, password fields, aria-hidden geometry; scroll/
  clip-aware, grid-quantized (mask geometry does not
  trace the tainted element), overlap-merged, canonically
  sorted) and paints an opaque fill over each as the last
  display ops, outside the page clip stack; clean-page
  PNG and golden baselines unchanged. Over-cap provenance
  (16 origins / 256 regions) refuses the capture whole.
  Receive-side policy hard-denies stale-epoch,
  inconsistent, foreign/blocked-origin, and >50%-redacted
  frames before any agent consumer; `VerifiedFrame`
  carries provenance read-only and the diff report shows
  both sides. Rects/origins stay host-only — LLM metadata
  is flag names + counts + epochs. No subresource loader
  exists yet, so the origin set holds exactly the primary
  origin and the cross-origin flag is contract-only.
  Receive-side binding ties the reply to the exact
  request (viewport, raw epoch, PNG dimensions vs
  raster scale). Loop 2: shared actual-PNG
  verification for all capture consumers (headless
  included), coarse mask buckets (64px origin / 256px
  width / 64px rows, secret-swap identical), merge
  work budget + stale-ID cleanup, explicit
  default-port origins refused. 31 new tests (incl. 3
  append-only redteam: secret swap changes neither PNG
  nor provenance, tainted overlay redacted + target
  non-actionable, forged origin hard-denied);
  workspace 497 -> 528 tests.
- Box-sizing bridge locked + structural layout-box
  oracle vs Chromium (step 2, ADR-0071):
  `to_taffy_style` is the only element-style path
  (initial `content-box` pinned by tests); the
  anonymous line container's `BorderBox` is proven
  inert (no size/padding/border/margin, pinned by
  tests); the
  empty-leaf `120x36` override is a CSS width/height
  value, so `content-box` adds authored padding/border
  and `border-box` does not. Fixtures mark elements
  with sanitized `data-oracle` ids (new narrow
  `LayoutBox.oracle_id`, never in snapshot/IPC/LLM
  surfaces); `diff_harness::oracle` compares our border
  boxes against a Chromium `getBoundingClientRect`
  probe (dump-dom on a temporary copy, no new
  dependency) across 14 fixtures — including new
  `box_sizing_minmax`, `box_sizing_percent` (negative
  margin), and `box_sizing_flex_basis` — with a ≤2px
  per-side gate, explicit-only allowlist exceptions
  (currently none; stale entries fail), numeric JSON
  scorecards in the CI log plus
  `target/oracle-scorecard.json`, and viewport
  calibration for `--headless=new` window-vs-viewport
  inset. CI requires the oracle over all 14 fixtures
  (`AI_BROWSER_REQUIRE_CHROMIUM_ORACLE=1`, fail-closed);
  locally a missing Chromium is verdict `SKIPPED`
  (exit 3, never a final PASS). Oracle determinism
  edits live in separate copies under
  `tests/golden/fixtures/oracle/`; golden fixtures keep
  their original scenarios/baselines, registry
  completeness is enforced, Chromium output caps are
  enforced while reading with one deadline covering
  exit/drain/join and process-group cleanup.
  First real run: 14/14 pass, worst-case delta 0.75px,
  mean 0.0034px, 0 exceptions. 29 new tests;
  workspace 468 -> 497 tests.
- ScrollClip-aware hit-testing + `LayoutPaintEpoch`
  (PR6, ADR-0070): layout/paint epoch advances on every
  scroll/resize/reflow commit while `DomEpoch` advances
  only on DOM mutation; observations carry the pair
  (`ObservedSnapshot`/`SnapshotEpochs`), policy hard-denies
  a stale layout epoch before IPC (re-checked after modal
  confirmation, approval key binds both halves), and the
  renderer re-checks both at dispatch, so a scroll without
  a DOM mutation invalidates a stale action snapshot
  fail-safe. Captures name the pair too. Clip-stack
  actionability pinned by tests: clipped-away targets
  refuse as `Clipped`, partially clipped targets click
  inside the clip, fixed/clip-escaped children outside a
  scroll container stay actionable, a clipped-away
  occluder does not block, and `pointer-events: none`
  with explicit `auto` descendants follows spec. CI
  format gate no longer formats-then-restores the
  append-only redteam file: `scripts/fmt_check.sh`
  rustfmt-checks every tracked `.rs` except that file
  (stable rustfmt `ignore` is nightly-only), locally and
  in CI, redteam bytes unchanged. 11 new tests;
  workspace 452 -> 463 tests.
- Overflow/scroll clipping + verified visual-diff hook
  (PR5, ADR-0069): `overflow` parses per axis in
  `dom_css` (shorthand one/two values, independent
  longhands, invalid values keep the cascade winner,
  CSS computed-value adjustment `visible`->`auto` /
  `clip`->`hidden` beside a scrolling axis). Paint
  carries a per-owner clip/scroll/sticky effect stack:
  descendants clip to the padding box, an absolute box
  escapes clippers that are not ancestors-or-self of
  its containing block, and fixed/top-layer subtrees
  escape all ancestor clips. Display list emits
  `PushClip`/`PopClip` (stack-diffed against layered
  paint order) and the rasterizer clips fill, stroke,
  and text per pixel with balance/depth validation, so
  clipped text no longer paints outside its container
  (SPEC G15/G16); pointer hit-testing, the actionability
  index, and occlusion sampling check every clip's
  rounded shape, so a clipped-away corner takes no
  click. Scroll containers own clamped offsets
  in the renderer, surface in the snapshot as
  `GenericInteractive` (aria-label name only), and are
  driven by the new `ScrollContainer` action (scroll
  tool `container_node_id`; policy like ScrollToNode,
  password/unknown/disabled/fully-occluded still
  hard-denied, epoch advances); `ScrollToNode` reveals
  through containers, and human wheel chains per axis
  from the container under the pointer outward — a
  horizontal-only scroller takes no vertical delta and
  an edge reached mid-event passes the remainder to the
  next ancestor, then the document. Visual diff is a
  thin hook over the gated capture path only:
  `VerifiedFrame` is constructible solely from a
  `CapturedFramePng` with re-verified SHA-256/caps/
  dimensions, reports are metadata-only, no new LLM
  tool, and `compositor`'s GPU surface moved behind a
  `gpu` feature so the bridge pulls no wgpu. Golden
  fixtures `overflow_clip`/`scroll_container` added;
  existing baselines unchanged. 43 new tests;
  workspace 409 -> 452 tests.

- Occlusion-aware hit-testing bound to DomEpoch (PR4,
  ADR-0068): `pointer-events` parses in `dom_css`
  (inherited, explicit `auto` re-enables); opaque
  surfaces (background alpha × effective opacity ≥
  0.95, default-filled controls, img/canvas/video,
  top-layer) are separated from pointer blocking (every
  painted box not `pointer-events: none` /
  `visibility: hidden`, transparent and `opacity: 0`
  overlays included), so a plain overlay div now
  occludes and blocks agent actions as it blocks a
  human. New `layout::actionability` check bound to
  `LayoutTree.epoch` fails closed (stale epoch, missing/
  NaN/no-hit) and picks a deterministic click point;
  `SemanticNode` carries `actionable` + id-only
  `occluded_by`, policy hard-denies non-actionable
  Click/TypeText/SelectOption/Focus before IPC
  (ScrollToNode exempt, partial occlusion still
  confirms), and the renderer re-checks at dispatch
  with new `NodeHidden`/`NodeDisabled`/`NodeClipped`
  errors. Human clicks resolve through the topmost box
  to the nearest interactive ancestor. Golden fixture
  `occlusion` added; existing baselines promoted only
  for the snapshot text gaining `actionable`/
  `occluded_by` (geometry/raster unchanged). 36 new
  tests; workspace 373 -> 409 tests.

### Fixed
- Agent clicks no longer pass through overlay divs, and
  TypeText/SelectOption/Focus get the same occlusion
  check as Click (SPEC G12/G13). ScrollToNode refuses
  display-none/hidden targets instead of scrolling to a
  stale box.
- Snapshot actionability work is now bounded by the
  snapshot's `max_nodes` output limit (ADR-0068): a
  256-unit-per-node work budget (one unit per check,
  ancestor edge, or paint item examined) plus a shared
  spatial hit-test index replace the per-interactive-node
  paint-list scan that ran before truncation. Visible
  targets verify first; entries the budget cannot reach
  stay non-actionable with no claimed blocker instead
  of being optimistically actionable. The renderer's
  single-target dispatch re-check stays exact and
  unbudgeted.

### Added
- Positioning + stacking + deterministic paint order
  (PR3, ADR-0067): `inset` longhands/shorthand and
  `isolation` parse in `dom_css`; relative offsets shift
  without moving siblings, absolute boxes anchor to the
  nearest positioned ancestor's padding box (or the
  initial containing block), fixed boxes and their whole
  subtree anchor to the viewport under scroll, and
  `position: sticky; top: N` clamps at paint time within
  its parent. Stacking contexts now also come from
  fixed/sticky, flex-item z-index, and `isolation`;
  paint order is layered (negative-z, in-flow block,
  in-flow inline, positioned z-auto/0 pseudo-units,
  positive-z) with explicit document-order tie-breaks,
  and nested top-layer boxes paint inside their parent
  instead of being dropped. `LayoutTree` carries its
  layout epoch for PR4 actionability. Golden fixtures
  `positioning` and `stacking` added; existing baselines
  unchanged. 35 new tests; workspace 338 -> 373 tests.

### Fixed
- `visibility: hidden` is now inherited: text under a
  hidden ancestor no longer reaches the semantic
  snapshot or the capture display list as its own visible
  box. An explicit `visibility: visible` descendant
  still shows, per CSS, because it genuinely paints;
  taint thresholds are unchanged.

### Added
- Taffy layout bridge + CSS box model (PR2, ADR-0066):
  flexbox longhands/shorthands (`flex-wrap`, `flex-flow`,
  `justify-content`, `align-items/self/content`,
  `flex-grow/shrink/basis`, `flex`, row/column `gap`),
  `box-sizing`, border widths/color + `border` shorthand
  (painted, per-side when non-uniform), `min/max-height`,
  and negative margins now parse in `dom_css` and map
  explicitly onto taffy in `layout`. Minimal UA display
  defaults (inline `a/span/label`, inline-block
  `button/input/img`, none `head/title/style/script`);
  `display:grid/table/contents/list-item` are honest
  Unsupported diagnostics instead of silent block.
  Inline-level content flows via anonymous line
  containers (text + link on one line, inline-block
  siblings wrap), with origins accumulated through the
  taffy tree. `LayoutBox` exposes
  padding/content boxes, border widths, and document
  order. Golden fixtures `flex_core`, `inline_block`,
  `box_sizing` added; existing baselines promoted for
  the content-box correction (width/max-width no longer
  swallow padding/border). 36 new tests; workspace
  291 -> 327 tests.

### Changed
- Main hygiene + oracle hardening (Gemini Neon review
  86/100 follow-up): combined main verified at 286 tests
  (actual count, not summed estimate; one process_ipc
  flake under full parallel compile load, green on rerun);
  `cargo fmt --all` mechanical commit (461 diffs, isolated)
  and zero clippy warnings workspace-wide, both now CI
  gates (`fmt --check`, `clippy -D warnings`). Chromium
  oracle PNG decode is color-type aware (RGB stride 3 vs
  RGBA 4; alpha-only diff is blank) with regression tests,
  and CI runs the oracle as a required gate
  (`AI_BROWSER_REQUIRE_CHROMIUM_ORACLE=1`) instead of
  silently skipping. 5 new oracle tests; 286 -> 291 tests.

### Fixed
- Medium CSS bug bundle (#73 #74 #75, found by Dot's static
  review of `main` after PR #72; each reproduced with a
  failing test first, one commit per bug, all in
  `dom_css::style_parser`): `z-index: auto` now resets an
  earlier numeric winner instead of being dropped (#73);
  the `@media` conjunction keyword is ASCII case-insensitive
  (`AnD`/`aNd` work like `and`/`AND`; standalone-token,
  paren-depth-zero split, so idents containing `and` and
  leading/trailing/doubled `and` stay unknown/never-match)
  (#74); `opacity` percentages apply (`50%` -> `0.5`,
  clamped) via one shared `parse_opacity` for validation and
  application, which also rejects non-finite `NaN`/`inf`
  spellings so they cannot reach `effective_opacity` and
  slip past the low-opacity taint check (#75). Invalid
  values still keep the earlier cascade winner in all three
  cases. 3 new tests; workspace 262 -> 265 tests.

### Added
- Headless PNG (ADR-0065): deterministic CPU raster
  backend trait in `compositor` (fontdue + pinned
  vendored DejaVu Sans, SHA-256 asserted; no GPU, system
  fonts, clock, or randomness), metadata-free PNG encoder
  (no tIME/tEXt/zTXt/iTXt, byte-identical across runs),
  policy-gated `CaptureFramePng` IPC (current DomEpoch
  required, viewport/scale caps, taint-gated display list
  so hidden/camouflaged text and password values cannot
  leak into a frame), and `browser_shell --headless`
  capture CLI. Golden suite: 8 fixtures + semantic
  snapshot baselines; 3-gate differential harness
  (profile/geometry/raster) with bidirectional failure
  and forced-drift negative test; Chromium oracle
  non-blocking when a binary is available. Redteam
  append: stale-epoch and oversized captures hard-denied
  before IPC, tainted hidden text absent from display
  list. Known limits in
  `docs/FINDINGS-headless-raster.md`; Skia deferred.
### Added
- PR #72 (ADR-0064): Servo `cssparser` 0.38 (MPL-2.0,
  `dom_css` only, `THIRD_PARTY_NOTICES` added) replaces the
  ad-hoc CSS scanner — spec tokenization, qualified/at-rule
  and declaration parsing with CSS Syntax L3 error recovery;
  values still validated by the existing parsers, cascade
  stays ours (no Stylo). Selector grammar unified and
  extended: compounds (`tag.class`, `tag#id`, `.a.b`),
  escape decoding, tuple specificity `(ids, classes, tags)`
  replacing 1/10/100, `!important` four-tier cascade,
  selector-list invalid siblings skipped (deliberate L3
  deviation, ADR-0064); `:link` matches `<a href>`,
  `:visited` recognised but never matches. Bounded `CssDiagnostics` per
  `DomEpoch` (256 unique entries, 64-byte keys, dropped
  counter; non-fatal local telemetry, never IPC/snapshot;
  `assert_no_diagnostics` strict gate for fixtures) wired
  through layout + tab_renderer. `@media` width queries
  evaluated against an explicit viewport-width parameter,
  `margin: … auto` + per-side spacing, `max/min-width`,
  `em`/`rem` resolution, `border-radius` parse/cascade.
  Hostile caps: sheet 2 MiB rejected whole, aggregate
  8 MiB, 10k rules, 512 declarations/rule, `@media` depth
  8. 27 new tests; workspace 235 -> 262 tests, 0 warnings.
  One layout test updated from "@media skipped whole" to
  the new evaluated semantics.
### Added
- PR #71 (ADR-0063): html5ever 0.40 TreeSink parser into the
  arena `Document` (spec tree construction: implicit
  html/head/body, void elements, full character references,
  foster parenting, adoption agency; script/style/title
  diversion and trimmed-text semantics preserved; hostile-
  input caps MAX_HTML_DEPTH 512 / attached 200k / arena
  250k with chunked-feed truncation past caps) and CSS
  ownership unified in `dom_css` (`style_parser` + `Rgba`
  moved from `layout`, which re-exports and keeps only the
  taffy adapter; duplicate selector parsers unified into
  `dom_css::selector::CssSelector`; `dom_css` lib.rs split
  into arena/traversal/element/html_parser/selector/
  semantic modules). 11 new Tier 1 HTML5 quirk/DoS tests;
  workspace 223 -> 234 tests, 0 warnings. Two tests that
  encoded hand-parser structure adapted (implicit-head
  element count 7 -> 8; moved-text lookup by arena id).
- PR #70 amendment (Gemini Neon High adoption, 87/100): host-owned
  boundary codified in `js_runtime` module docs (host sole authority
  for PolicyEngine / TaintFilterConfig / DomEpoch / AgentNodeId ref
  tables; engine receives only `&mut Document` and returns a
  mutation/navigation report) and Boa placed behind a `JsEngine`
  trait (`tab_renderer` holds `Box<dyn JsEngine>`; `JsRuntime`
  inherent API unchanged). Deterministic resource caps at the JS
  boundary: `MAX_SCRIPT_BYTES` 1 MiB, microtask queue 1024 tasks /
  1 MiB, `MAX_LISTENERS` 8192, pinned Boa stack size — Boa 0.20
  `RuntimeLimits` has no heap limit, documented honestly rather
  than claimed. Deterministic IPC tamper tests
  (`crates/ai_bridge/tests/ipc_tamper.rs`): exhaustive payload
  byte-flips, truncated/oversized/zero length prefixes, seeded
  garbage, trailing garbage, replayed stale epoch, NonceFramer
  forged/embedded tags, newline injection, truncated-frame
  closure. Workspace 222 tests (203 + 19 new), 0 warnings.

### Changed
- PR #70 structural refactor (zero behavior change): split
  `crates/js_runtime/src/lib.rs` (8,406 lines) into `bridge.rs`
  (HostBridge + DocBindingGuard RAII; audit found all three
  non-null document-pointer binds already guard-protected, now
  routed through `DocBindingGuard::bind` so the pointer is never
  set without a live guard), `document.rs`, `element.rs`,
  `events.rs`, and `dataset.rs`, with unit tests in `tests.rs`;
  `lib.rs` keeps the JsRuntime core and public API. Extracted
  the `process_ipc` integration-test harness (spawn/shutdown,
  loopback HTTP servers, MockProvider) into
  `bins/tab_renderer/tests/common/mod.rs`. Every test keeps its
  name and body. Workspace 203 tests, 0 warnings.

### Fixed
- Issues #60/#61/#62/#63 (Dot audit, medium round C):
  SelectOption validates against the dropdown's options
  (unknown values rejected, selection unchanged);
  right/middle clicks are rejected instead of running the
  primary-click path (agent and human Take Over); radio
  inputs select exclusively within their form/name group;
  network in-flight tracking covers the full response body
  via an RAII guard. Workspace 203 tests, 0 warnings.
- Issues #52/#55/#54/#48 (Dot audit, medium round B): GET
  form fields serialize depth-first in document order and
  land in the query before any URL fragment; new
  navigations start unscrolled while history traversal
  restores each entry's saved scroll offset (reload keeps
  place); removing a focused element or its ancestor
  clears focus so reinsertion does not restore it.
  Workspace 199 tests, 0 warnings.
- Issues #50/#64/#51/#53 (Dot audit, medium/low round A):
  start-tag scanning now finds `>` outside quoted attribute
  values; HTML character references (named/decimal/hex)
  decode in text, title, and attributes but not raw
  script/style; all class readers/writers share the ASCII
  class tokenizer (NBSP tokens stay whole); scoped
  `querySelector` stops at the first match instead of
  materializing the subtree. Workspace 195 tests,
  0 warnings.
- Issue #58 (Dot audit): non-navigating agent actions
  (scroll, type, click) now present a fresh frame to the
  desktop shell after the epoch push, instead of leaving
  stale pixels; navigating actions keep their single
  navigation frame. Workspace 191 tests, 0 warnings.
- Issue #59 (Dot audit): absolute layout origins are now
  accumulated in connected-tree parent-first order, so an
  older node reparented under a later-created container
  renders inside its new parent instead of at the parent's
  uncomputed zero origin. Workspace 190 tests, 0 warnings.
- Issue #56 (Dot audit): Take Over now forwards unconsumed
  viewport clicks, typing, and wheel input to the renderer
  (`HumanPointerClick` / `HumanKeyInput` / `HumanScroll` via
  new `send_human_scroll`); panel-consumed input stays
  isolated and the Take Over-triggering click never reaches
  the page. PR #65 review: human scroll now also presents a
  new frame to the shell. Workspace 189 tests, 0 warnings.
- Issue #47 (Dot audit): `ScrollToNode` now scrolls the
  target's layout box into view with a minimal offset change
  instead of dispatching focus; focus is left untouched.
  Workspace 182 tests, 0 warnings.
- Issue #49 (Dot audit): assigning `textContent` now replaces
  ALL children (nested elements included) and clears removed
  children's parent links, so saved references report
  `isConnected === false`; same-text assignment still
  replaces nested elements. Workspace 181 tests, 0 warnings.
- PR #57 review P2: `dataset` `ownKeys` now appends the
  target's own symbol keys after the live data-property
  names, so symbol properties stored through a held proxy
  appear in `Reflect.ownKeys` and spread like a plain
  object's (`Object.keys` still excludes them).
  Workspace 179 tests, 0 warnings.
- PR #45 review P2: editing the active `<title>` element's
  text node through `nodeValue` now refreshes the cached
  document title, so `document.title` and
  `document.getTitle()` agree after the edit; detached or
  unrelated text nodes never touch the cache.
  Workspace 174 tests, 0 warnings.
- PR #44 review P2: classList tokens now split on ASCII
  whitespace only, matching token validation — a token
  containing a nonbreaking space round-trips through
  `add` / `contains` / `remove` instead of being added but
  unfindable. Workspace 164 tests, 0 warnings.
- PR #43 review P2: moving a connected node into a detached
  subtree through `before` / `after` / `prepend` /
  `replaceWith` / `append` / `replaceChildren` now marks the
  DOM dirty — the bindings capture connectivity of both the
  destination and the incoming node before the move and dirty
  on a real change when either side affects the live tree.
  Detached-to-detached moves stay clean. Workspace 151 tests,
  0 warnings.
- PR #33 follow-up review 2 P2: the parsed `<title>` can now be
  cleared directly through its `textContent` setter — the
  setter's no-op check compares against the effective title
  (`document_title()`) for the current title element instead of
  its empty `inner_text`. Workspace 138 tests, 0 warnings.
- PR #33 follow-up review P2: editing a detached `<title>`
  element no longer changes the active document's title state —
  `set_text_content` syncs title metadata only for the document's
  current title element. Workspace 137 tests, 0 warnings.
- PR #33 review P2: clearing the live `<title>` element's text no
  longer resurrects the cached `Document::title` value —
  `document_title` falls back to the parsed-title field only until
  a DOM edit materializes the title into the element
  (`title_materialized` flag; `set_document_title` and
  `set_text_content` on the title element keep the field in sync;
  legacy `document.setTitle` routes through `set_document_title`).
  Workspace 136 tests, 0 warnings.

### Added
- Task 48: element dataset — `element.dataset` live Proxy
  (get/set/has/deleteProperty/ownKeys/
  getOwnPropertyDescriptor) over the element's `data-*`
  attributes, spec-exact camelCase <-> kebab-case conversion,
  invalid set name throws `SyntaxError`, constructed through
  the captured intrinsic `Proxy` so page script cannot hijack
  it. Workspace 179 tests, 0 warnings.
- Task 47: node value accessor — `nodeValue` live read/write
  accessor in js_runtime over new dom_css helpers
  (`text_node_value`, `set_text_node_value`); a string for
  text nodes, `null` for elements / the document, writes
  dirty only on real change to a connected node.
  Workspace 173 tests, 0 warnings.
- Task 46: text node creation — `document.createTextNode(text)`
  in js_runtime over the new dom_css `create_text_node`
  helper; strict string argument (non-string is a safe
  no-op returning `null`), detached node with no semantic
  role. Workspace 170 tests, 0 warnings.
- Task 45: child/sibling node accessors —
  `element.firstChild` / `lastChild` / `nextSibling` /
  `previousSibling` live read-only accessors in js_runtime
  over new dom_css helpers (`first_child`, `last_child`,
  `next_sibling`, `previous_sibling`); raw children list, so
  text nodes are included; detached receivers read `null`.
  Workspace 167 tests, 0 warnings.
- Task 44: class list API — `element.classList`
  (`add` / `remove` / `toggle` / `contains`) in js_runtime over
  new dom_css helpers (`valid_class_token`, `class_list_*`);
  invalid tokens are safe no-ops, dirty marking only on real
  change to a connected element. Workspace 163 tests,
  0 warnings.
- Task 43: focus management — `element.focus()` /
  `element.blur()` / `document.activeElement` in js_runtime
  over new dom_css helpers (`focus_element`, `blur_element`,
  `active_element`); focus requires a connected element,
  activeElement falls back to body. Workspace 160 tests,
  0 warnings.
- Task 42: node identity accessors — `element.isConnected` /
  `nodeType` / `nodeName` live read-only accessors in
  js_runtime over the new dom_css `node_type` helper; never
  mark the DOM dirty. Workspace 157 tests, 0 warnings.
- Task 41: adjacent insertion & attribute presence —
  `element.insertAdjacentElement(position, element)` /
  `element.hasAttributes()` in js_runtime over new dom_css
  helpers (`insert_adjacent_element`, `has_attributes`)
  delegating to the Tasks 38-40 insertion guards; dirty
  marking only when the move affects the live tree.
  Workspace 154 tests, 0 warnings.
- Task 40: container mutation ergonomics —
  `element.append(node)` / `element.replaceChildren(node?)` in
  js_runtime over new dom_css helpers (`append_child_node`,
  `replace_children`, private `detach_all_children`); last-child
  and only-child writes are safe no-ops, `replaceChildren`
  validates before mutating, dirty marking only on real change
  to a connected element. Workspace 150 tests, 0 warnings.
- Task 39: modern parent/child mutation ergonomics —
  `element.prepend(node)` / `element.replaceWith(node)` in
  js_runtime over new dom_css helpers (`prepend_child`,
  `replace_with_node`) delegating to `insert_before` /
  `replace_child` guards; first-child prepend and self
  replacement are safe no-ops. Workspace 147 tests, 0 warnings.
- Task 38: sibling insertion ergonomics — `element.before(node)`
  / `element.after(node)` in js_runtime over new dom_css helpers
  (`insert_before_sibling`, `insert_after_sibling`) delegating
  to `insert_before` guards and move semantics; detached target
  and self insertion are safe no-ops. Workspace 144 tests,
  0 warnings.
- Task 37: attribute toggle & inspection —
  `element.toggleAttribute(name, force?)` /
  `element.getAttributeNames()` in js_runtime over new dom_css
  helpers (`toggle_attribute`, `attribute_names`); attribute
  names returned lexicographically sorted, dirty marking only
  when a connected element actually gains or loses the
  attribute. Workspace 141 tests, 0 warnings.
- Task 36: tag & class collection queries —
  `document.getElementsByTagName(name)` /
  `document.getElementsByClassName(names)` plus subtree-scoped
  element versions in js_runtime over new dom_css helpers
  (`get_elements_by_tag_name`, `get_elements_by_class_name`,
  bounded `collect_within_bounded`); static `JsArray` snapshots,
  strict string arguments. Workspace 135 tests, 0 warnings.
- Task 35: document metadata accessors — live read-only
  `document.head` and live read/write `document.title` in
  js_runtime over new dom_css helpers (`head_element`,
  `document_title`, `set_document_title`); title setter creates a
  missing `<title>` element, dirty marking only on real change.
  Workspace 132 tests, 0 warnings.
- Task 34: document root accessors & child count — live read-only
  `document.documentElement` / `document.body` and
  `element.childElementCount` in js_runtime over new dom_css
  helpers (`document_element`, `body_element`,
  `child_element_count`). Workspace 129 tests, 0 warnings.
- Task 33: form control property accessors — live read/write
  `element.value` / `element.checked` in js_runtime over new
  range-checked dom_css helpers (`node_value`, `set_node_value`,
  `node_checked`, `set_node_checked`); same-value writes never
  mark the DOM dirty. Workspace 126 tests, 0 warnings.
- Task 32: standard element property accessors — live read/write
  `element.id` / `element.className` / `element.textContent` in
  js_runtime; strict string arguments, same-value writes are
  no-ops, dirty marking only for connected elements. Workspace
  123 tests, 0 warnings.
- Task 31: DOM containment & boundary traversal —
  `element.contains(other)` plus live read-only
  `firstElementChild` / `lastElementChild` accessors in js_runtime
  over new dom_css helpers (`contains`, `first_element_child`,
  `last_element_child`, all `is_connected`-gated, index
  range-checked). Workspace 118 tests, 0 warnings.
- Task 30: DOM attribute & identity ergonomics —
  `element.hasAttribute(name)`, `element.removeAttribute(name)`,
  and the live read-only `tagName` accessor (ASCII uppercase) in
  js_runtime over new dom_css helpers (`has_attribute`,
  `remove_attribute`, `tag_name`); strict string arguments,
  dirty marking only when a connected element actually loses an
  attribute. Workspace 115 tests, 0 warnings.
- Task 29: DOM cloning & replacement —
  `element.cloneNode(deep)` (detached copy, fresh AgentNodeIds,
  listeners not copied, no dirty marking) and
  `element.replaceChild(newChild, oldChild)` in js_runtime over
  new dom_css helpers (`clone_single`, `clone_node`,
  `replace_child`, cycle-guarded). Workspace 112 tests,
  0 warnings.
- Task 28: DOM mutation ergonomics —
  `element.insertBefore(newNode, referenceNode)` (cycle guard,
  reference must be a direct child, move-not-copy, reference index
  computed after detach) and `element.remove()` dirty gating
  (epoch advances only when a connected node is detached) in
  js_runtime over dom_css `insert_before` and `remove_node` now
  returning `bool`. Workspace 109 tests, 0 warnings.
- Task 27: DOM element traversal — live read-only `parentElement`,
  `children`, `nextElementSibling`, `previousElementSibling` accessors
  in js_runtime (getters built before the `ObjectInitializer`, each
  reading the live DOM at access time) over new dom_css helpers
  (`parent_element`, `element_children`, `next_element_sibling`,
  `previous_element_sibling`, all `is_connected`-gated). Workspace
  106 tests, 0 warnings.
- Task 26: event delegation helpers — `element.matches(selector)` &
  `element.closest(selector)` in js_runtime over new dom_css
  `matches_selector` / `closest` (shared `SimpleSelector` grammar,
  `is_connected` gate first). Workspace 103 tests, 0 warnings.
- Task 25: `document.querySelectorAll()` + subtree-scoped
  `element.querySelector()` / `element.querySelectorAll()` — shared
  `SimpleSelector` parser/matcher in dom_css (`query_selector`
  refactored onto it, behavior unchanged, `tag.class` still
  rejected), `query_selector_all` / `query_selector_within` /
  `query_selector_all_within` / `is_connected`; js_runtime returns a
  real `JsArray` snapshot, strict string arguments (no `ToString`
  coercion). Workspace 100 tests, 0 warnings.
- Task 24: `this` bound to the currentTarget element handle in
  `addEventListener` callbacks (the same handle object exposed as
  `event.currentTarget`, so `this === e.currentTarget` inside a regular
  function listener) + Click resolves the default `<a href>` navigation
  from the bubble path (nearest `<a>` with an href starting at the clicked
  node). Workspace 91 tests, 0 warnings.
- Task 23: click event bubbling — the Click arm pre-computes the bubble
  path (target → parent → … → root, capped at the node count) and invokes
  each node's "click" listeners in order, breaking on `stopPropagation`;
  the event object gains read-only `target` (original node) and
  `currentTarget` (node whose listeners are running) element handles.
  Workspace 88 tests, 0 warnings.
- Task 22: `stopPropagation()` / `stopImmediatePropagation()` + a live
  read-only `defaultPrevented` getter on the event object; the Submit arm
  skips the enclosing form's listeners when propagation is stopped;
  `invoke_listeners` breaks out of the same-target loop on immediate stop.
  Workspace 85 tests, 0 warnings.
- Task 21: `event.preventDefault()` (cancelling `<a href>` navigation and
  `<form>` GET submission) + `el.removeEventListener(eventType, callback)`
  in js_runtime — lightweight event object (type + preventDefault) passed
  as argument 0 to addEventListener callbacks; `removeEventListener`
  matches by JS object identity via `JsObject::equals` (Boa 0.20,
  verified). Also applies the Task 20 Tier 3 option (a) fix (onclick
  appends `this.setText('Clicks: ' + c)`, asserts "Clicks: 2"). Workspace
  82 tests, 0 warnings.
- Task 20: `getInnerText()` (direct alias of `getText()`) + `this`-binding
  for inline onclick/onsubmit handlers in js_runtime, so `this.getAttribute`
  / `this.setAttribute` resolve to the clicked element / owning form;
  shared error classification between eval paths. Workspace 79 tests,
  0 warnings. Gemini approved 2026-12-11 09:43 WIB; the Tier 3 "Clicks: 2"
  mismatch was resolved as option (a) — the onclick fix is folded into
  Task 21.
- Task 19: `addEventListener` (click, input, submit) with real JS callbacks
  in js_runtime — HashMap registry on HostBridge, registration-order
  dispatch (submit: target first, then form, deduplicated), listeners
  cleared on navigation; 4 new tests (brief asked 3; extra submit-order
  test required by test standard §4). Workspace 76 tests, 0 warnings.
- Task 18: connected-tree `getElementById` (depth-first from root only) +
  `querySelector` (#id, .class, tag) + dynamic class helpers `addClass` /
  `removeClass` / `toggleClass` in dom_css + js_runtime; class toggling
  hides/shows elements through the `<style>` cascade and taint filter in a
  real two-process test. Workspace 56 tests, 0 warnings.
- Task 17: dynamic DOM — `document.createElement`, `appendChild`,
  `remove()` in dom_css + js_runtime, monotonic AgentNodeId, SemanticDiff
  added/removed verified in a real two-process test. Workspace 52 tests,
  0 warnings.
- Task 16: `<style>` stylesheet collection + CSS specificity cascade
  (tag < .class < #id < inline) driving taffy layout and taint_filter.
  Workspace 48 tests, 0 warnings.
- Task 15: token-efficient `DiffSemanticTree` / `frame_diff` with fallback
  to full snapshot. Workspace 44 tests, 0 warnings.
- Task 14: session navigation history (GoBack, GoForward, Reload).
  Workspace 41 tests, 0 warnings.
- Task 13: interactive form typing and `<form>` submission; password
  inputs never in GET queries. Workspace 38 tests, 0 warnings.

### Fixed
- PR #8 review (Dot, no score, merge held): deep clones now
  preserve sibling order — `clone_node` attaches child clones in
  document order and arranges the DFS stack separately, instead of
  appending while iterating in reverse. Structural no-ops
  (`insertBefore(node, node)`, `replaceChild(node, node)`) no
  longer mark the DOM dirty, so they do not advance the DomEpoch.
  Regression tests cover clone child order with nested content and
  both no-ops. Workspace 120 tests, 0 warnings.
- PR #6 review 2/3 (89/100, merge held): a callback removed and then
  re-registered during dispatch no longer runs in that dispatch — each
  `addEventListener` registration now carries a distinct ID and
  `invoke_listeners` checks liveness by ID; the re-registered copy runs
  on later dispatches. Regression test covers remove-then-re-add across
  two dispatches.
- PR #6 review 1/3 (82/100, merge held): a canceled checkbox click no
  longer flips `checked` — the toggle is a default action cancelled by
  `preventDefault()`; an uncanceled click still toggles both ways.
  Regression tests cover canceled and uncanceled checkbox clicks.
- PR #6 review 1/3: a listener removed by an earlier listener in the
  same dispatch no longer runs — `invoke_listeners` checks the live
  registry (by JS object identity) before invoking each snapshotted
  callback; listeners added mid-dispatch still do not run in that
  dispatch.
- PR #6 review 1/3: the default `<a href>` navigation now resolves the
  link's current href at apply time instead of the pre-dispatch value,
  so a listener that updates href during dispatch is honoured; no
  navigation if the href is gone by then. The activation target stays
  the nearest `<a>` with an href on the pre-dispatch bubble path.
- PR #5 review 1/3 (78/100, merge held): styles are now resolved in
  connected-tree parent-first order, so a node reparented under a
  later-allocated parent inherits from its new parent instead of falling
  back to defaults; regression test covers reparenting under a
  later-created parent.
- PR #5 review 1/3: unsupported statement-form CSS at-rules (`@charset`,
  `@import`) are consumed separately, so a valid rule following one is no
  longer discarded with it; a quoted `;` inside an at-rule prelude is
  honoured, and block-form at-rules (`@media { ... }`) are still skipped
  whole.
- PR #4 review 1/3 (78/100, merge held): POST forms no longer submit as
  GET — a form asking for POST does not submit at all (POST unsupported),
  so field values cannot leak into the URL or history; `method` is read
  case-insensitively, absent/invalid values still default to GET.
- PR #4 review 1/3: GoBack/GoForward move the history cursor only after
  the re-fetch succeeds, so a failed traversal can no longer leave
  Reload targeting a URL the displayed page never reached; GoBack onto
  the seeded about:blank now restores the blank page (closes the Task 14
  deferred edge).
- PR #4 review 1/3: the subagent sends a full snapshot when its
  reference snapshot was trimmed from the 12-message history window or
  the previous observation was truncated by the token budget, instead of
  sending a dangling diff.
- PR #4 review 2/3 (87/100, merge held): the subagent now predicts
  whether this step's own push+trim would remove the diff's reference
  snapshot and sends a full snapshot in the same turn instead of a
  diff whose base is about to disappear — the fallback no longer
  arrives one turn late.
- Task 17: documented that `getElementById` still scans the full arena
  after `remove()`; fixed by Task 18 (connected-tree lookup).

### Security
- Redteam security suite green throughout Tasks 13–18; PolicyEngine,
  NonceFramer, TaintFilterConfig, DomEpoch never weakened; js_runtime only
  in tab_renderer, ai_bridge dev-only in tab_renderer.

## 0.1.0 — 2026-12-11 (commit 8bd1b98, Tasks 01–12, pushed to GitHub)

- Workspace extraction, Rust 1.100.1 toolchain, end-to-end IPC correlation
  + GatedTabClient, live tab_renderer spawning + wgpu/egui wiring
  (wgpu 23), real PNG encoding, CSS parsing + taffy layout, sandboxed
  boa_engine JS runtime, raw-text `<script>` parsing + live-HTTP E2E,
  crash-resilience + RPC timeouts, persistent per-document JS context,
  headless browser_shell state machine + take-over/resume, paint-order
  rasterizer + vision-escalation circuit-breaker, human click passthrough
  + link navigation.
- Workspace 34 tests, 0 warnings. CI: GitHub Actions (check, test, build,
  `--locked`, `RUSTFLAGS: "-D warnings"`).
