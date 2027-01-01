# ADR-0125: Session-restore snapshot/plan seam

**Status:** Accepted
**Refs:** ADR-0082, ADR-0101, ADR-0103, ADR-0104, ADR-0105

## Context

ADR-0101 proves crash isolation and fail-fast behavior, but a
crashed tab's document and history are lost. There is no
capture, persistence, respawn, or replay path. Adding those
together would cross identity, storage-partition, credential
custody, renderer lifecycle, and navigation-policy boundaries
in one slice.

Identity values are deliberately not deserializable authority:
`AgentId`/`PartitionId` are shell-issued opaque values and a
`SessionId` is ephemeral. A numeric ID read from disk must
never authorize restore. Likewise ADR-0082 requires every
navigation and history traversal to pass the destination
policy gate; restore must not become a policy bypass or a
non-idempotent request replay mechanism.

## Decision

Add a pure `ai_bridge::session_restore` seam only:

- A validated metadata snapshot binds one shell-issued
  `AgentId` + `PartitionId`, a nonzero revision, at most 32
  tabs, at most 50 history entries per tab, bounded URL/title
  sizes, exactly one active tab, unique nonzero source tabs,
  and an in-bounds history cursor.
- Only `http`, `https`, and exact `about:blank` history
  entries are restorable. Userinfo URLs are rejected.
  Fragments are stripped because they are not sent to an
  origin and can carry bearer material. Query strings remain
  part of the destination and therefore require encrypted,
  authenticated persistence in any future storage slice.
- The snapshot has no field for cookies, passwords, form
  values, POST bodies or methods, DOM, JS heap, scroll state,
  epochs, nonces, or approvals. Restore is fresh idempotent
  GET navigation only.
- Planning rechecks the exact revision, a live session for
  the bound agent, and the agent's exact partition. Foreign,
  disconnected, retired, stale, or wrong-partition plans fail
  closed with no partial plan.
- A plan explicitly discards each source `TabId`, requires
  fresh tab allocation, and marks every history entry
  `PolicyGateRequired` + `IdempotentGetOnly`. A plan is not
  navigation approval; the applying shell must repeat live
  ownership, capability, budget, and destination-policy
  checks at navigation time.

This slice does not capture shell history, persist or load a
snapshot, respawn a renderer, allocate a tab, navigate, or
claim crash/restart recovery.

## Consequences / next slices

1. Shell authoritative capture of committed history metadata,
   with revision advancement on every mutation and deletion
   on close/retire/revoke. **Done (in-memory only):**
   `CommittedHistoryCapture` records shell-observed
   `NavigationCommitted` metadata in `browser_shell`, rejects
   unsafe commits without mutating, caps tabs/history/total
   URL bytes, deletes on tab close/clear/window close, and
   freezes into a snapshot only when a live binding is
   presented. Back/forward traversal commits still append
   until IPC carries a traversal kind. No persistence yet.
2. Authenticated encrypted envelope in owner custody, bound
   to the persistent partition by shell lookup rather than
   deserialized identity values; retention, delete, logout,
   and revoke semantics plus tamper tests. **Envelope core
   done:** `seal_envelope`/`open_envelope` use
   XChaCha20-Poly1305 under a shell/owner custody key
   (zeroized, redacted, unreachable from the renderer), the
   header binds an opaque partition lookup handle, schema,
   and revision as associated data, and opening rebinds by
   shell lookup to a live binding only after authentication
   (lookup miss = revoked/logged out; deleting envelope,
   handle mapping, or key each independently prevents
   restore). Decrypted metadata is revalidated as a full
   snapshot. **Durable store done (seam only):**
   `RestoreEnvelopeStore` persists sealed envelopes
   atomically (temp file, fsync, rename, directory sync) in
   a `0700` profile directory under an exclusive flock, with
   `0600` non-symlink owner-checked files, idempotent delete,
   and permanent per-handle revoke tombstones written before
   envelope deletion. Nothing in the shell calls it yet.
3. Respawn with a fresh `TabId`/renderer, restore the current
   entry through the normal destination gate, and lazily gate
   back/forward traversal. A denied or failed entry must not
   silently substitute another destination. **Apply core done:**
   `RestorePlan::prepare_apply` binds fresh nonzero tab IDs
   (source-ID reuse, duplicates, and allocator failure fail
   closed with no partial plan), policy-checks exactly the
   active tab's current entry as the only navigate-now entry,
   and leaves inactive tabs plus non-current history lazy
   behind `gate_traversal` at activation/traversal time.
   **Startup seam done:** `startup_restore` chains durable
   load, custody-key lookup (missing key over existing data
   fails closed, never regenerated), identity rebinding,
   live-registry rechecks at the exact expected revision,
   and `prepare_apply`; a missing envelope is the only
   fresh-start outcome. **Blocker for real startup wiring:**
   `browser_shell` still runs a single `TabId(1)` with no
   `IdentityRegistry`, no durable profile/partition registry
   (expected handle/revision source), and no custody-key
   provisioning, so the seam is not called at startup and no
   restored-session claim is made until the multi-tab shell
   slice supplies those.
4. Crash/restart end-to-end and redteam proofs for foreign,
   stale, tampered, oversized, and policy-denied snapshots.

**Slice 4 disposition (issue #248):** Real startup wiring is
still intentionally not claimed. The current shell has one
`GatedTabClient` and hard-coded `TabId(1)` event routing; it
has no multi-renderer lifecycle or policy object available at
the startup boundary to apply a `RestoreApplyPlan`. Persisting
only an envelope without durable shell-owned handle/revision
and identity rebinding would be unsafe, and the current capture
is in-memory only. The owner keyring backend is private to
`owner_net::encrypted_jar` and does not currently expose restore
custody provisioning. Therefore this slice does not provision a
key, create a fake registry, or call `startup_restore` with
fabricated inputs. Remaining work: real multi-tab renderer
ownership/allocation, durable identity and partition registry
with atomic updates, owner-custody provision/load/delete API,
and startup policy-gating/apply path, followed by restart and
corrupt-state integration proofs. Startup remains the existing
clean single-tab path; no restored-session claim is made. No
policy, nonce, taint, or epoch behavior is changed.

Rollback is revert of the pure module and this ADR; no stored
data or production behavior changes in this slice. G-REAL,
H1/H2, S1, release, deploy, and macOS remain HOLD. Boa remains
the only page backend.
