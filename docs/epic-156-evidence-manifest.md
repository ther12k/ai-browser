# Epic #156 evidence manifest

Status snapshot after PR #199. This manifest records what is
proven, what is partial, and what remains blocked. It does not
close #156 and does not authorize real accounts (G-REAL HOLD).

## Proven synthetic/headless

- Fase 0: trust boundaries #134, IPC fuzz/limits #137,
  prompt-injection separation #138, two-account HTTPS fixture
  #139, supply chain #140.
- Fase 1: cookie/auth #141, failure recovery #142 (crash
  isolation + manual respawn, PR #199).
- Fase 2: identity #144, tab ownership #145, partition
  primitive/harness isolation #146 (ADR-0104 synthetic
  map/jar isolation only), encrypted jars with fake keyring
  #147, capability #148, MCP read #149, MCP actions #150,
  two-agent synthetic harness #151 core (20 repeats,
  fixture-derived observations, not full-browser rendered
  DOM evidence; PR #184/#186, manual respawn PR #199).
- Fase 3: workflow corpus #152 closed (WF-01..17), isolation
  corpus #153, differential oracle #154 closed (ADR-0116
  semantic, ADR-0117 network, ADR-0118 security; historical
  PR #195 CI 49708824489: 16 fixtures, worst delta
  1.109375px, network/security 11 cases, 0 mismatch),
  reliability/demo headless #155 (ADR-0119/0120, PR #196
  CI 49715135473 reliability 3/3, demo default 10).

## Partial

- Sandbox #136: Landlock/seccomp partial hardening plus
  observed-denied negative probe (PR #198). Endpoint-scoped
  OS egress is unproven; no S1 PASS.
- #151: headed screenshots, owner automatic recovery, and
  session restoration unverified.
- #155: headed demo composition blocked on #135/#143.
- Live shell MCP dispatch wiring, live fetch/storage
  partition selection (#146 integration), and live OS
  keyring are unproven (fake keyring only).

## Blocked / owed

- #135 headed smoke and #143 headed interaction need a real
  display.
- #136 endpoint confinement needs owner-proxy design proof.
- #185 DevTools agent-context comments is backlog.
- G-REAL: no real accounts until every proof passes on the
  identical candidate/config and Rizky explicitly authorizes.
