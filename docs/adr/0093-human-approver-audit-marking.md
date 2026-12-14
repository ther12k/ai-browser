# ADR-0093: Human approver audit marking

Status: accepted (closes #131)
Date: 2026-12-14

## Context

GUI confirmations and harness responses use the same boolean modal
channel. The response alone cannot distinguish a human decision from
an automated one, and page text is never evidence of approval.

## Decision

- The modal channel owner configures attribution. The GUI is the sole
  production owner that opts into `HumanConfirmation`; unconfigured
  owners, including corpus and headless, fail safe to non-human
  `HarnessConfirmation`. Both record `Approved` or `Rejected` on receipt
  of the response, before policy re-evaluation. No answer at all
  (`UiUnavailable`, including the GUI dropping a stale-epoch approval
  without a vote) records `ChannelUnavailable/Denied` — never a human
  or harness voice (Dot #159 loop1 P2-01).
- Initial policy auto-allow records `AgentAutoAllow/AutoAllowed`. A
  policy denial records `PolicyHardDeny/Denied`, including a denial
  during re-evaluation after approval. A successful recheck does not
  create an additional auto-allow record. Confirmation-required page
  history denies silently as `PolicyHardDeny/Denied`, with no modal or
  human/harness record.
- Successful human click/key writes record the shell phase captured
  at input receipt: `HumanTakeover/HumanInput` only while a handoff
  is in effect, `HumanGuiInput/HumanInput` for ordinary Idle/Finished
  GUI browsing (Dot #159 loop1 P2-02). Scroll is not an approval and
  is not recorded. A successful write is not proof of renderer
  execution.
- The owner-side in-memory ring retains the newest 256 records with
  monotonic per-log sequence numbers starting at 1. Records and
  structured trace events carry only sequence, source, outcome and a
  static action kind: no page text, URL, element name or approval-key
  payload. Attribution and audit records are not reachable through
  page APIs, agent tools or IPC and never enter snapshots or LLM context.

## Consequences

- The audit describes dispatch decisions and successful takeover writes,
  not final renderer or navigation outcomes. Existing policy and epoch
  checks remain unchanged.
- The ring is in-memory only and evicts the oldest record at capacity.
  There is no durable or signed audit yet; persistence and signing are
  deferred to later Astra P0 session work.
