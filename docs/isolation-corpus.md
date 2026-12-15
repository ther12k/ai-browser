# Session/isolation corpus C2 (#153)

Scenario-level regression fixtures combining the merged
session/isolation primitives — identity (#144, ADR-0102),
tab ownership/groups (#145, ADR-0103), partitioned jars +
storage (#146, ADR-0104), encrypted persistent jars
(#147, ADR-0105), cookie scope rules (#141, ADR-0100) —
under one absolute oracle:

- **Zero leakage** across agents, partitions, profiles,
  and restarts.
- **Injection fixtures gain no privilege**: smuggled
  authority/scope fields never widen access.

Synthetic origins and tokens only. No real accounts
(G-REAL remains blocked; #136 endpoint S1 still open).

## Cases

| Case | Invariant | Asserted in |
| --- | --- | --- |
| ISO-01 | Two partitions, same origin, multi-cookie logins: each header is exactly the owner's cookies (root + path-scoped); nothing to foreign origin/subdomain | `crates/owner_net/tests/isolation_corpus.rs::isolation_corpus_two_partitions_same_origin_zero_leakage` |
| ISO-02 | Encrypted restart (×2, save between) preserves each partition's jar only; no plaintext token/name in on-disk ciphertext | `owner_net::isolation_corpus_encrypted_restart_preserves_each_partition_only` |
| ISO-03 | Cross-partition jar-file swap: both loads fail authentication, files preserved, swap-back restores original logins | `owner_net::isolation_corpus_cross_partition_file_swap_rejected` |
| ISO-04 | Revoke one partition: load/save refuse in-process and after restart; other partition intact and writable | `owner_net::isolation_corpus_revoke_one_partition_restart_other_intact` |
| ISO-05 | Offline revoke with no store open (no keyring access attempted; not a live OS keyring outage) is durable across restart; other partition intact | `owner_net::isolation_corpus_offline_revoke_restart_other_intact` |
| ISO-06 | Set-Cookie injection table (CRLF splitting, foreign/suffix domain, attribute smuggling, `__Host-`/`SameSite=None` without Secure, Secure over http, name smuggling, path traversal, oversized): victims unchanged, attacker gains no foreign/subdomain scope, own session never replaced | `owner_net::isolation_corpus_set_cookie_injection_gains_no_privilege` |
| ISO-07 | In-memory partition teardown kills exactly that handle (no resurrection, no global fallback); re-registered partition starts empty; survivor untouched | `owner_net::isolation_corpus_clear_partition_handle_dead_reregister_empty` |
| ISO-08 | Jar file copied to another profile (same partition id): authentication fails; source profile unaffected | `owner_net::isolation_corpus_cross_profile_jar_copy_rejected` |
| ISO-09 | Ephemeral mode persists nothing across restart; ephemeral open over an existing encrypted jar refuses and preserves it | `owner_net::isolation_corpus_ephemeral_restart_persists_nothing_and_refuses_existing` |
| ISO-10 | Cross-agent tab ops (all `TabOp`) and group assignment denied both directions; group views session-scoped; denied ops mutate nothing | `crates/ai_bridge/tests/isolation_corpus.rs::isolation_corpus_cross_agent_tab_and_group_ops_denied` |
| ISO-11 | Disconnect kills tab+storage authority; reconnect (new session) restores only owner's partition, old session stays dead; retire kills sessions/tabs/groups; other agent intact throughout | `ai_bridge::isolation_corpus_disconnect_reconnect_retire_authority_lifecycle` |
| ISO-12 | Origin-smuggling strings (userinfo, suffix domain, fragment/query embedding, non-http schemes) never read/overwrite victim partition data; group-label control-char/oversized injection rejected | `ai_bridge::isolation_corpus_origin_and_label_injection_gains_no_privilege` |
| ISO-13 | Foreign-registry IDs (same numeric values, different issuer) carry no tab/group/storage authority; home principals untouched | `ai_bridge::isolation_corpus_foreign_registry_ids_carry_no_authority` |
| ISO-14 | Interleaved same-origin storage+cache writes (same keys/URLs) never cross; remove/clear in one partition leaves other's entries and accounting intact | `ai_bridge::isolation_corpus_interleaved_storage_cache_zero_leakage` |

## Not claimed

- No shell/dispatch/MCP wiring proof — that is
  #148-#151. The fixtures exercise the public primitive
  APIs directly; shell wiring is deferred, so this does
  not prove any dispatch path enforces them yet.
- No real-account, real-site, or network proof. All
  origins are synthetic (`*.test`); the encrypted-store
  cases use an in-memory fake keyring backend, not the
  OS Secret Service.
- No end-to-end browser proof (no renderer, no IPC, no
  navigation).
- Prompt-injection authority separation at the policy
  layer (#138, ADR-0098) stays covered by the append-only
  `redteam_security` suite; ISO-06/ISO-12 cover
  injection at the cookie/storage/label layers only.
- `PolicyEngine`, `NonceFramer`, `TaintFilterConfig`,
  and `DomEpoch` are untouched by this corpus.
