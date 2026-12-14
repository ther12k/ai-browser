# ADR index — A Browser

Rule (Rizky, 2026-12-11): every update creates an ADR, plus a changelog
entry. Best practice on every feature, test framework on every feature
(the standing 3-tier test standard: Tier 1 unit, Tier 2 mock-peer IPC,
Tier 3 real two-process + local HTTP; redteam_security append-only;
0-warnings gate).

## ADRs

| ADR | Title | Status |
| --- | --- | --- |
| 0001 | Process isolation: privileged browser_shell vs sandboxed tab_renderer, sharing only ipc_proto | Accepted 2026-12-11 (retrospective, from Task 01 + architecture) |
| 0002 | Typed IPC, DomEpoch optimistic concurrency, TaintedText | Accepted 2026-12-11 (retrospective, Tasks 01–02) |
| 0003 | Defense-in-depth: PolicyEngine + NonceFramer + TaintFilter | Accepted 2026-12-11 (retrospective, Tasks 01, 04–07, redteam) |
| 0004 | wgpu 24 -> 23 downgrade for egui-wgpu 0.30 | Accepted 2026-12-11 (retrospective, Task 03) |
| 0005 | Three-tier test design standard (no external URLs, no sleeps, 0 warnings) | Accepted 2026-12-11 (retrospective, Task 08, Neon design 2026-12-11 07:08 WIB) |
| 0006 | GitHub flow: pull request, one commit per task, Rizky reviews with Dot, no merge without approval | Accepted 2026-12-11 (Rizky "I approve", per Gemini recommendations) — scope updated to Tasks 13–18, two PRs (13–15 then 16–18), merge-commit rule with Gemini nuance; repo-settings change (disable squash/rebase) still to apply on GitHub, pending fine-grained token |

| 0007 | Dynamic DOM (createElement/appendChild/remove) + SemanticDiff added/removed | Accepted 2026-12-11 (Task 17) |
| 0008 | Connected-tree getElementById + querySelector + class toggling | Accepted 2026-12-11 (Task 18, Gemini approved 09:15 WIB) |
| 0009 | addEventListener (click, input, submit) with real JS callbacks | Accepted 2026-12-11 (Task 19, Gemini approved 09:31 WIB; workspace 76 tests, 0 warnings) |
| 0010 | getInnerText alias + this-binding for inline handlers | Accepted 2026-12-11 (Task 20, Gemini approved 09:43 WIB; workspace 79 tests, 0 warnings; Tier 3 "Clicks: 2" mismatch resolved as option (a), fix folded into Task 21) |
| 0011 | event.preventDefault() & removeEventListener | Accepted 2026-12-11 (Task 21, Gemini approved 09:54 WIB; workspace 82 tests, 0 warnings; includes Task 20 Tier 3 option (a) fix) |
| 0012 | event propagation control (stopPropagation/stopImmediatePropagation + live defaultPrevented) | Accepted 2026-12-11 (Task 22, Gemini approved 10:26 WIB; workspace 85 tests, 0 warnings; same-target semantics only, no bubbling) |
| 0013 | click event bubbling + event.target & event.currentTarget | Accepted 2026-12-11 (Task 23, Gemini approved 10:32 WIB; workspace 88 tests, 0 warnings; snapshot bubble path, node-count cap) |
| 0014 | this-binding in addEventListener callbacks + ancestor <a href> resolution | Accepted 2026-12-11 (Task 24, Gemini approved 10:45 WIB; workspace 91 tests, 0 warnings; shared currentTarget handle for this === e.currentTarget, bubble-path-first navigation) |
| 0015 | document.querySelectorAll() + subtree-scoped element.querySelector()/querySelectorAll() | Accepted 2026-12-11 (Task 25, Gemini approved 10:54 WIB; workspace 100 tests, 0 warnings; shared SimpleSelector grammar, tag.class still rejected) |
| 0016 | element.matches(selector) & element.closest(selector) for event delegation | Accepted 2026-12-11 (Task 26, Gemini approved 11:23 WIB; workspace 103 tests, 0 warnings; is_connected gate first) |
| 0017 | DOM element traversal (parentElement, children, next/previousElementSibling) | Accepted 2026-12-11 (Task 27, Gemini approved 11:32 WIB; workspace 106 tests, 0 warnings; live read-only accessors, detached subtrees leak nothing) |
| 0018 | element.insertBefore() & element.remove() dirty gating | Accepted 2026-12-11 (Task 28, Gemini approved 11:40 WIB; workspace 109 tests, 0 warnings; cycle guard, move-not-copy) |
| 0019 | element.cloneNode(deep) & element.replaceChild() | Accepted 2026-12-11 (Task 29, Gemini approved 11:55 WIB; workspace 112 tests, 0 warnings; detached clones, Option (b) children-gate decision) |
| 0020 | element.hasAttribute() / removeAttribute() / tagName | Accepted 2026-12-11 (Task 30, Gemini approved 12:02 WIB; workspace 115 tests, 0 warnings; strict args, connected-only dirty marking) |
| 0021 | element.contains() & firstElementChild / lastElementChild | Accepted 2026-12-11 (Task 31, Gemini approved 12:11 WIB; workspace 118 tests, 0 warnings; is_connected gate, live read-only accessors) |
| 0022 | element.id / className / textContent live read/write accessors | Accepted 2026-12-11 (Task 32, Gemini approved 12:37 WIB; workspace 123 tests, 0 warnings; strict args, same-value write is a no-op) |
| 0023 | element.value / checked live read/write accessors | Accepted 2026-12-11 (Task 33, Gemini approved 12:44 WIB; workspace 126 tests, 0 warnings; range-checked dom_css helpers) |
| 0024 | document.documentElement / body & element.childElementCount | Accepted 2026-12-11 (Task 34, Gemini approved 12:58 WIB; workspace 129 tests, 0 warnings; live read-only accessors) |
| 0025 | document.head / document.title live accessors | Accepted 2026-12-11 (Task 35, Gemini approved 13:06 WIB; workspace 132 tests, 0 warnings; title creates missing element) |
| 0026 | getElementsByTagName / getElementsByClassName collection queries | Accepted 2026-12-11 (Task 36, Gemini approved 13:14 WIB; workspace 135 tests, 0 warnings; document + subtree-scoped snapshots) |
| 0027 | element.toggleAttribute / getAttributeNames | Accepted 2026-12-11 (Task 37, Gemini approved ~14:06 WIB; workspace 141 tests, 0 warnings; sorted attribute names, dirty only on real change) |
| 0028 | element.before / after sibling insertion | Accepted 2026-12-11 (Task 38, Gemini approved ~14:12 WIB; workspace 144 tests, 0 warnings; delegates to insert_before guards) |
| 0029 | element.prepend / replaceWith | Accepted 2026-12-11 (Task 39, Gemini approved ~14:25 WIB; workspace 147 tests, 0 warnings; first-child no-op guard) |
| 0030 | element.append / replaceChildren | Accepted 2026-12-11 (Task 40, Gemini approved ~14:35 WIB; workspace 150 tests, 0 warnings; validate-before-mutate) |
| 0031 | element.insertAdjacentElement / hasAttributes | Accepted 2026-12-11 (Task 41, Gemini approved ~14:45 WIB; workspace 154 tests, 0 warnings; delegates to Tasks 38-40 guards) |
| 0032 | element.isConnected / nodeType / nodeName | Accepted 2026-12-11 (Task 42, Gemini approved ~14:54 WIB; workspace 157 tests, 0 warnings; read-only identity accessors) |
| 0033 | element.focus / blur, document.activeElement | Accepted 2026-12-11 (Task 43, Muse self-review; workspace 160 tests, 0 warnings; connected-only focus) |
| 0034 | element.classList | Accepted 2026-12-11 (Task 44, Muse self-review; workspace 163 tests, 0 warnings; live token list, dirty only on real change) |
| 0035 | element.firstChild / lastChild / nextSibling / previousSibling | Accepted 2026-12-11 (Task 45, Muse self-review; workspace 167 tests, 0 warnings; text-node-inclusive traversal) |
| 0036 | document.createTextNode | Accepted 2026-12-11 (Task 46, Muse self-review; workspace 170 tests, 0 warnings; detached text node, strict string arg) |
| 0037 | nodeValue accessor | Accepted 2026-12-11 (Task 47, Muse self-review; workspace 173 tests, 0 warnings; read/write text-node value, null for elements) |
| 0038 | Parent-first style resolution + statement-form at-rule handling (PR #5 review 1/3) | Accepted 2026-12-11 (Dot review 1/3, 78/100) |
| 0039 | Canceled default actions, removal during dispatch, late href resolution (PR #6 review 1/3) | Accepted 2026-12-11 (Dot review 1/3, 82/100) |
| 0040 | Per-registration listener IDs for remove-then-re-register during dispatch (PR #6 review 2/3) | Accepted 2026-12-12 (Dot review 2/3, 89/100) |

| 0041 | Deep-clone sibling order + structural no-ops do not mark the DOM dirty (PR #8 review) | Accepted 2026-12-12 (Dot review of PR #8, no score; P2 clone order, P3 no-op dirty) |

| 0042 | Cleared document title does not resurrect the cached value (PR #33 review) | Accepted 2026-12-12 (Dot review of PR #33, no score; P2 title cache) |

| 0043 | Detached title edit does not change document title state (PR #33 follow-up review) | Accepted 2026-12-12 (Dot follow-up review of PR #33, no score; P2 detached title) |

| 0044 | Parsed title can be cleared directly via textContent (PR #33 follow-up review 2) | Accepted 2026-12-12 (Dot follow-up review 2 of PR #33, no score; P2 parsed title clear) |

| 0045 | Connected-to-detached move marks the DOM dirty (PR #43 review) | Accepted 2026-12-12 (Dot review of PR #43, 84/100; P2 source connectivity) |

| 0046 | classList tokens split on ASCII whitespace only (PR #44 review) | Accepted 2026-12-12 (Dot review of PR #44, 88/100; P2 NBSP token) |
| 0047 | nodeValue edit on active title text syncs cached title (PR #45 review) | Accepted 2026-12-12 (Dot review of PR #45, 87/100; P2 stale title cache) |
| 0048 | element.dataset as a live Proxy over data-* attributes (Task 48) | Accepted 2026-12-12 (Gemini Neon design review) |
| 0049 | dataset ownKeys includes target symbol keys (PR #57 review) | Accepted 2026-12-12 (Dot review of PR #57, 89/100; P2 symbol enumeration) |
| 0050 | textContent assignment replaces all children (issue #49) | Accepted 2026-12-12 (Dot static audit) |
| 0051 | ScrollToNode scrolls into view without focus (issue #47) | Accepted 2026-12-12 (Dot static audit) |
| 0052 | Take Over forwards viewport input (issue #56) | Accepted 2026-12-12 (Dot static audit) |

ADRs 0009–0014 landed in PR 3 (Tasks 19–24). ADRs 0015–0017 landed
in PR 4 (Tasks 25–27). ADRs 0018–0021 landed in PR 5 (Tasks 28–31). ADRs 0022–0026
landed in PR 6 (Tasks 32–36). ADRs 0027–0030 landed in PR 7
(Tasks 37–40). ADRs 0031–0034 landed in PR 8
(Tasks 41–44). ADRs 0035–0037 landed in PR 9
(Tasks 45–47); 0038 was
taken by the PR #5 review fix, 0039–0040 by the PR #6 review fixes,
0041 by the PR #8 review fix, 0042–0044 by the PR #33 review fixes, 0045 by
the PR #43 review fix, 0046 by the PR #44 review fix, 0047 by
the PR #45 review fix, 0048 by Task 48 (element.dataset),
0049 by the PR #57 review fix, 0050-0052 by the high-bug
fixes (#49/#47/#56), 0053-0054 by the round-2 high-bug
fixes (#59/#58), 0055-0058 by the medium/low round A
fixes (#50/#64/#51/#53), 0059-0062 by the medium
round B fixes (#52/#55/#54/#48), 0063 by PR #71
(html5ever TreeSink + CSS ownership in dom_css), 0064 by
PR #72 (cssparser), 0065 by the headless raster sequence,
0066 by PR2 (taffy layout bridge + box model), 0067 by
PR3 (positioning/stacking/paint order), 0068 by PR4
(occlusion-aware hit-testing), 0069 by PR5
(overflow/scroll clipping + verified visual diff), 0070
by PR6 (LayoutPaintEpoch + scroll-clip actionability), 0071
by step 2 (box-sizing bridge + structural layout-box
oracle vs Chromium), 0072 by step 3 (VerifiedFrame
provenance + deterministic tainted-region redaction),
0073 by step 4 (form controls end-to-end), 0074 by
step 5 (sanitized offline corpus + scripted
observe-verify-act-verify benchmark),
0075 by Gemini sequence step #91 (epoch/diff identity
binding + focus-lifecycle revalidation), 0076 by
Gemini sequence step 2 (oracle/raster/subprocess
integrity), 0077 by Gemini sequence slice 3
(VerifiedFrame redaction policy + dedup), 0078 by
Gemini sequence slice 4 (fontdue pair kerning +
shared text measure), 0079 by the Gemini 93 P1
cleanup (security/subprocess/diff), 0080 by the
unified line-wrapping + verified-font oracle slice,
0081 by the form + keyboard completeness slice,
0082 by the policy-gated navigation & history slice,
0083 by the aligned scroll-into-view / release-p95 /
final-frame-verification slice, 0084 by the
redirect-hop re-gating slice, 0085 by the controlled
form POST + submit-handler recheck slice, 0086 by
the link href handler-rewrite recheck slice, 0087 by
the single-write IPC frames + release p95 budget
slice, 0088 by the SPA history pushState/popstate
slice, 0089 by the explicit navigation-failure
outcome slice, 0090 by the accessible-name parity +
Space activation slice, 0091 by the hashchange +
JS history.back/forward slice,
[0092](0092-gui-pump-scroll-to-fragment.md) by the GUI history pump +
instant scroll-to-fragment slice, and
[0093](0093-human-approver-audit-marking.md) by the human approver audit
slice, and [0094](0094-demand-gated-location-assign-href.md) by demand-gated
page location navigation, and
[0095](0095-trust-boundaries-process-custody.md) by the trust-boundary /
owner-side custody / P0 proof-matrix slice, and
[0096](0096-renderer-os-sandbox-s1.md) — partial renderer OS hardening
and synthetic network placement (#136 remains open), and
[0097](0097-ipc-fuzzing-resource-limits.md) — IPC fuzzing, admission,
and resource limits (#137), and
[0098](0098-prompt-injection-authority-separation.md) —
prompt-injection authority separation (#138). The next free
number is 0099.
(Medium round C bugfixes carry CHANGELOG only,
per Gemini Neon High review 2026-12-12: no ADR per bugfix.)

## How it works going forward

- One ADR per architecturally significant update, in `docs/adr/NNNN-title.md`,
  using the ADR template (Context → Decision → Consequences, with Deciders /
  Alternatives / References).
- Every task also gets a `CHANGELOG.md` entry under Unreleased, moved to a
  version/release entry when merged.
- ADR + changelog for a task go in their own docs commit (`docs: ADR-XXXX ...`),
  never bundled into the task's code commit — per the one-commit-per-task rule.
- ADRs are append-only history: never rewrite a decision, supersede it with
  a new ADR.
