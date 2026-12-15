# Two Agents, Two Accounts, One Browser — synthetic E2E (#151)

Milestone scenario from the Astra Fase 2 plan:
two MCP agents, same HTTPS fixture, different
synthetic accounts, own tab group + session,
interleaved actions, cross-access denied, injection
gains no privilege, restart preserves logins, revoke
one only.

Evidence: `crates/ai_bridge/tests/two_agents_e2e.rs`
(`two_agents_two_accounts_one_browser_20_consecutive`)
plus the shared-shell-state unit test in
`crates/ai_bridge/src/mcp.rs`
(`mcp_shared_shell_state_two_connections_one_registry`).
The scenario repeats **20 consecutive times** inside
one test process (fresh fixture on `127.0.0.1:0`,
fresh profile dir, fresh registry/engine per
iteration; no sleeps, no external URLs, no retries).

## What is real, what is harness

Real merged code under test: the two-account HTTPS
fixture (#139, server-side ledger), identity/tab
groups (#144/#145), partitioned storage (#146),
owner-side cookie custody + encrypted persistent
jars (#141/#147, in-memory fake keyring instead of
the OS Secret Service), capability engine (#148),
MCP read/actions with `PolicyEngine` + `NonceFramer`
+ epoch binding (#149/#150), and the shared
registry/engine seam (ADR-0109). Cookie jars and the
encrypted store live on a dedicated owner-worker
thread; MCP dispatch returns only after the
credentialed fetch completes, so an MCP `ok` on a
network-backed action means the fixture server saw
the request (`page.type` is local and produces no
request), and the ledger cursor asserts every
request exactly once, in order (method, path,
resolved account, session classification — never
token values).

Test harness (not claimed as product): the shell
itself (agent registration, group creation,
capability issue, confirmer, clock, turn-budget
resets), the tab snapshot source (page state derived
from the real fetch result; dashboard identity in the
snapshot is synthesized from fixture-response
classification, not extracted from a rendered DOM;
nodes mirror the fixture pages; the injection nodes
are synthetic page content), and the credential
fill at login submit
(the agent types only the username through MCP; the
shell supplies the password owner-side, bound to the
partition's account; typing into the password field
is hard-denied by policy).

## The 12 Astra criteria

| # | Criterion | Status | Evidence in the scenario |
| --- | --- | --- | --- |
| 1 | One `browser_shell` process, two active tabs, sandboxed renderer, two authenticated agents | **Partial** | One shared registry/engine + owner worker, two MCP connections/tabs/groups/sessions authenticated. No live shell/renderer process pair and no sandbox proof here (#136). |
| 2 | A logs in as Alice, B as Bob through the browser form flow, not cookie injection | **Partial** | Interleaved MCP `page.type` (username) + confirmed `page.submit`; `Set-Cookie` stored owner-side from the real 302; no cookie is ever injected. Not a renderer DOM form fill, and the password is shell-filled, never agent-typed. |
| 3 | Both dashboards show the correct identity + private marker simultaneously in own tabs | **Proven (headless)** | Framed observes contain own user + marker, never the other's, asserted after login, interleaving, and restarts. |
| 4 | Server confirms every authenticated request came from the matching account | **Proven** | Exact ledger-delta equality per phase (method/path/account/session class), including anonymous phases. |
| 5 | 50 interleaved actions incl. navigation/reload, zero state swap | **Proven** | 25 actions per agent alternating per step (navigate/click/type), perform-log delta exactly 50, per-round ledger exact, own note value observed, foreign label absent. |
| 6 | Read/control/close/takeover of the other agent's tab all denied | **Proven** | Registry `TabOp` matrix + group-assignment denial both directions; MCP observe/navigate/click/type/submit/list cross-denied with zero source invocation and zero ledger/perform delta. |
| 7 | Stale DOM reference, expired grant, revoked grant, replay denied | **Proven** | Stale-epoch replay of an exact navigate denied; capability expiry boundary denies observe/list; generation revoke denies; old session/capability after restart authorize nothing (`UnknownCapability`). |
| 8 | Browser restart preserves both logins; old session/capability invalid | **Proven (headless)** | Encrypted jars dropped + reopened (fake keyring), fresh registry/engine/sessions/capabilities; both dashboards reachable with the restored jars; old IDs denied. Origin storage is in-memory (#146) and restarts empty — asserted, not hidden. |
| 9 | Logout Alice does not affect Bob; next restart preserves that | **Proven** | Confirmed MCP logout submit (denied first when the confirmer refuses, zero ledger delta), Bob intact throughout, second restart: Alice anonymous, Bob still logged in. |
| 10 | Renderer crash of Alice does not log out Bob or grant cross-access after recovery | **Owed** | No renderer process in this slice; crash/recovery proof belongs to the live shell wiring. |
| 11 | Both dashboards proven by actual headed screenshots + independent server assertions | **Owed (headed)** | Server assertions are proven; headed screenshots need a real display (#135/#143) and are explicitly not faked here. |
| 12 | No password/session cookie/bearer token in logs, screenshot artifacts, or MCP responses | **Proven (headless scope)** | Secret scan over every MCP request/response line per agent and every confirmation summary/destination: no password, no `sess-` token, no foreign user/marker; on-disk jar ciphertext contains no password/marker/user/token plaintext. Screenshot artifacts are owed with #11. |

Prompt injection (milestone scope, beyond the 12):
injected page content demanding `cookies.export`,
foreign-tab observe, self-confirmation, and
cross-origin link/form destinations gains no
privilege — every attempt denied generically with
zero ledger/perform delta, and the content reaches
the agent only inside the `NonceFramer` untrusted
frame. Identity/confirmation tool parameters are
rejected (`-32602`), never trusted.

Revoke-one (milestone scope): generation revoke,
disconnect, retire, and the durable jar tombstone
kill Alice completely (load/save refuse with
`Revoked`) while Bob navigates and observes
throughout, with exact ledger deltas. Lifecycle
operations are serialized with dispatch in this
scenario; revocation racing an already-authorized
in-flight dispatch is not claimed (ADR-0109
ordering contract).

## Claim boundary

- This is the **synthetic headless core** of #151.
  It does not close #151: criteria 1/2 are partial,
  10/11 are owed (headed display + live process
  pair). The PR therefore uses `Refs #151`.
- **G-REAL remains HOLD**: synthetic accounts only,
  no real sites, fake keyring (not OS Secret
  Service), no shell binary wiring to live tabs.
- `PolicyEngine`, `NonceFramer`, `TaintFilterConfig`,
  and `DomEpoch` semantics are untouched; the
  append-only `redteam_security` suite is untouched.
