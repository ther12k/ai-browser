# ADR-0098: Prompt-injection authority separation

**Status:** Accepted
**Closes:** #138

## Context

ADR-0095 Decision 2 locks the rule: page content is data, never
authority. It cannot grant or expand capabilities, impersonate human
approval, or trigger page modals. ADR-0093 governs confirmation
provenance (GUI is the sole `HumanConfirmation` source; harness is
non-human). The expensive-review plan v4.1 order is
#136 (partial, open, G-REAL blocked) → #137 (merged, PR #166) →
#138 → #139. `PolicyEngine`, `NonceFramer`, `TaintFilterConfig`, and
`DomEpoch` invariants are not weakened by this slice.

An audit of the authority surfaces found four places where steered
input could still gain privilege or spoof the approver, even though
the core policy gates (form submission, cross-origin, blocked
origins, password fields, epoch binding) already held:

1. **Tool arguments** were parsed leniently: unknown fields were
   silently ignored and malformed values silently defaulted, so an
   injected instruction could attach approval/capability spellings
   to a real action without any refusal signal.
2. **Delegation input** (`BrowserSubagentTask`) was trusted:
   `allowed_domains` were inserted into the session allow-list,
   `max_steps` replaced the operator budget, and
   `SharedUserSession` was carried unexamined. In the orchestrator
   wiring that input is model output, which page content can steer.
3. **Approval grants** were mintable by any code linking
   `ai_bridge`: `PolicyEngine::record_user_approval` was public.
4. **Approver/observation surfaces** carried raw page text: the
   modal summary embedded the page label and full destination URL
   (query tokens included), the framed observation carried URL/href
   userinfo and — from a forged snapshot — a password value, and
   embedded-credential destinations auto-allowed on the agent
   Navigate and page-link paths (form/history/page-navigation
   already hard-denied them).

## Decision — authority matrix

| Surface | Authority source | Page/model-steered input may | Enforcement |
|---|---|---|---|
| Confirmation grant | Shell owner's modal channel only (ADR-0093) | Nothing: no argument, label, or delegation field spells a grant | `record_user_approval` is crate-private; only dispatch records it, after the modal answers; grant is single-use, bound to epoch pair + target + action kind |
| Tool call | Operator-defined tool schemas | Name exactly the schema fields with schema types | `parse_agent_action` / `parse_history_direction` refuse unknown fields and malformed values whole; no silent defaults |
| Delegation | Operator `SessionPolicy` record only | Only narrow: add denied domains, lower steps, name operator-record origins | `spawn_new` attenuation: allowed ⊆ operator-allowed ∪ task origin (no task field, `start_url` included, widens the ceiling — Dot #167 P1), blocked wins, `max_steps` clamped to operator budget, `SharedUserSession` downgraded to `IsolatedEphemeral`; a trusted start origin is granted separately by the shell owner via `allow_operator_start_origin` (GUI panel input in production) |
| Navigation destination | `PolicyEngine` destination gate | Propose a destination | Embedded credentials (userinfo) hard-deny on agent Navigate and page-link paths too, same-origin included; existing blocked/restricted/cross-origin/long-query gates unchanged |
| Modal wording | Shell | Supply a label, shown as data | Summary labels page text `(page label, untrusted: …)`, sanitized (control/bidi/zero-width/tag stripped, whitespace collapsed, ≤80 chars); destination shown as origin + path with query/fragment redacted |
| Observation frame | `NonceFramer` (invariant unchanged) | Supply page data inside nonce tags | Password values redacted even from forged snapshots; URL/href userinfo stripped; invisible-instruction alphabet stripped at framing as well as extraction |
| Audit | Owner-side only (ADR-0093) | Nothing | Unchanged: static kinds, no page text/URLs, not exposed to page/agent/IPC |

Sensitive actions (submit/upload/account-change shapes) keep their
existing explicit capability + risk-approval path: form submission
always confirms, high-impact labels confirm, cross-origin and
exfiltration-shaped destinations confirm, multipart/file forms stay
refused fail-safe (ADR-0095 STOP list). This slice adds no new
capability and removes no confirmation.

## Evidence

- Append-only `redteam_security` additions: injected tool arguments
  cannot smuggle approval; steered delegation cannot expand
  capability (positive control: shell-owner base-policy grant is
  honoured, task fields alone pre-approve nothing); embedded
  credentials never auto-allow navigation; modal summary cannot
  be spoofed or leak the query; observation frame redacts
  password/userinfo/invisibles. Each carries a positive control
  (schema-exact calls parse, plain same-origin navigation
  auto-allows, ordinary page data still frames).
- Screenshot/log scope (Dot #167 P2), tested vs target separated:
  tested — screenshot redaction on the ADR-0072 provenanced-capture
  path (tainted/password regions redacted before raster; PNG
  independence, provenance and LLM metadata carry no secret;
  inherited fixtures `redteam_redacted_secret_change_does_not_change_png_or_provenance`,
  `redteam_tainted_overlay_redacted_and_button_not_actionable`,
  plus this slice's `redteam_screenshot_and_log_surfaces_carry_no_page_secret`);
  log surface = owner-side audit records (seq/source/outcome/static
  kind only, ADR-0093) and the modal summary spelling, both proven
  free of page claim/query token. Not claimed: tracing-subscriber
  output capture, GUI-window screenshots, or a durable/signed log
  (deferred in ADR-0093).
- Unit tests in `tools.rs` (strict parsing) and `subagent.rs`
  (attenuation incl. budget clamp behaviour).
- CI is the compile/test proof at the exact head (local Rust
  compile minimized per Rizky; `/tmp` target attempt failed on
  space, not code).

## Consequences / residual risk

- A delegation that legitimately needs a new cross-origin
  destination now prompts the human instead of pre-approving it,
  unless the shell owner granted that origin in the base policy
  (production: the GUI-typed start origin); that is the intended
  authority split.
- Semantic injection remains possible in principle: a benignly
  labelled plain button whose JS handler performs a sensitive
  action is indistinguishable from a benign button at the policy
  layer. Mitigations stay label/form/destination/occlusion gates
  plus the action budget; this residual is named in ADR-0095's
  #138 row and is not claimed solved.
- #136 remains open and G-REAL remains blocked; no real accounts.
  Merging this slice does not enable real-account access.
