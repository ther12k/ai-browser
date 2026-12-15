# ADR-0105: Encrypted persistent cookie jars (owner custody)

**Status:** Accepted (Stage A approved with conditions, Astra 93/100)
**Closes:** #147 (synthetic only; G-REAL remains blocked)

## Context

#141 owner-side jar (ADR-0100), #144 issuer-bound identity
(ADR-0102), #145 tab ownership (ADR-0103), #146 partitioned
in-memory jars/storage (ADR-0104). Persistence must not weaken
any of them: renderer never sees keys or cookie values, no
plaintext fallback, no password manager, no real accounts.

## Decision summary

Per-partition 256-bit DEK, wrapped by a per-profile 256-bit KEK
held only in the OS keyring (Linux Secret Service first).
Jar file = canonical header + XChaCha20-Poly1305 ciphertext.
No keyring / unsupported platform = explicit ephemeral mode.
Unknown format/algorithm, authentication failure, missing key,
or revoked partition = refuse load, preserve existing data,
never silently overwrite an encrypted jar from ephemeral mode.

## B1 — Key lifecycle

- DEK: 32 bytes from OS CSPRNG (`rand::rngs::OsRng`), one per
  durable partition, generated at first persistent save.
  Fresh random 24-byte (192-bit) nonce for every data
  encryption and every DEK wrap; nonce reuse is prevented by
  construction (random 192-bit, new DEK per partition).
- KEK: 32 bytes from OS CSPRNG, scope = one profile (custody
  namespace). Stored only in OS keyring: service
  `ai-browser.profile-kek.v1`, account = hex(profile_id),
  binary secret (`set_secret`/`get_secret`). Never written to
  disk, logs, or Debug output.
- Wrapped DEK: stored in the jar file header (48 bytes =
  32-byte DEK + 16-byte Poly1305 tag), wrapped with
  XChaCha20-Poly1305 under the KEK, random wrap nonce in
  header, wrap AAD =
  `ai-browser/dek-wrap/v1 || profile_id || partition_id ||
  generation` — a wrapped DEK transplanted to another
  partition/profile/generation fails authentication.
- Creation: KEK created only for a fresh profile (no jar,
  tombstone, or prior KEK evidence for that profile_id in the
  store directory). If any encrypted jar exists but the KEK
  entry is missing, load/save refuse (`MissingKey`); a new KEK
  is never silently generated over existing data.
- Retrieval: KEK fetched per open, length-checked (exactly 32
  bytes; anything else = `KeyringError`, refuse), held in a
  zeroizing wrapper, dropped after use. DEK unwrapped per
  load/save, zeroized after use. Plaintext jar bytes zeroized
  after encryption/decryption.
- Replacement: no in-place DEK/KEK rotation in v1. Replacement
  = revoke the partition (B4) and register a new durable
  partition identity with a fresh DEK; KEK replacement = new
  profile. This is deliberate: rotation protocols need an A/B
  slot design and a migration ADR, not a silent rewrap.
- Deletion: partition revocation deletes the jar file (the
  only wrapped-DEK copy) after a durable tombstone (B4).
  Profile deletion (future shell wiring) deletes the KEK
  keyring entry last, after all jars/tombstones are gone;
  deleting the KEK first would orphan ciphertext.
- Orphan recovery: jar without KEK, KEK without jars, or jar
  for an unknown partition are preserved untouched and
  reported; recovery is a deliberate operator action (restore
  keyring entry, or explicitly destroy the profile), never an
  implicit merge, regeneration, or deletion by the store.
- Secrets: `Zeroizing` wrappers, redacted `Debug` (counts /
  ids only), errors carry no key, cookie, path-content, or
  header text. Cookie values keep #141 redaction.

## B2 — Durable partition identity

#144 `PartitionId { issuer, value }` is bound to a process-local
registry instance and deliberately has no `Deserialize`; it
cannot survive restart and must not be persisted as the
security identity. Resolution:

- New durable identities, owner/shell-minted only:
  `ProfileId` and `DurablePartitionId`, each 16 random bytes
  from OS CSPRNG, opaque newtypes (private fields, hex
  encode/decode for shell registry storage and filenames,
  strict `[0-9a-f]{32}` validation on decode).
- The shell persists the agent -> durable partition mapping in
  its profile registry (wiring deferred with #148/#151, like
  #146 dispatch wiring); the store API takes the expected
  `ProfileId` + `DurablePartitionId` from the shell. The jar
  file's self-declared ids are never trusted: header ids must
  equal the expected ids before unwrap, and both ids plus the
  generation are inside the data AAD (the whole canonical
  header) and the wrap AAD.
- Issuer binding: AAD domain `ai-browser/owner-jar/v1` +
  profile namespace is the durable issuer; the in-memory
  #144 partition remains the per-process authority and is
  bound to the durable id only by shell registration. A tab
  id, registry handle, numeric value, or filesystem path is
  never a security identity; the filename is derived from the
  validated hex id and carries no authority.
- Canonical header, fixed layout, little-endian, no optional
  fields, reserved bytes must be zero:
  magic `AIBJAR1\0` (8) | version u8 = 1 | aead_id u8 = 1
  (XChaCha20-Poly1305) | wrap_aead_id u8 = 1 | reserved u8 = 0
  | profile_id (16) | partition_id (16) | generation u64
  | wrap_nonce (24) | wrapped_dek (48) | data_nonce (24)
  | ciphertext_len u32 | ciphertext || tag (16).
  Data AAD = all header bytes before the ciphertext.
- Plaintext encoding is canonical manual binary (no serde):
  next_seq u64, count u16 (<= `MAX_COOKIES` = 256), then per
  cookie in creation order: length-prefixed name/value/domain/
  path, flags byte (host_only/secure/http_only), same_site
  byte, expiry presence byte + u64, creation_seq u64.
  Decoder bounds-checks every length against remaining input
  and the #141 caps before allocating.

## B3 — Fail-closed persistence states

| Condition | Behavior |
|---|---|
| Keyring available, jar valid | Encrypted persistence |
| Keyring unavailable/locked, no jar exists | Explicit `Ephemeral` mode; saves are no-ops reported as ephemeral, nothing written |
| Keyring unavailable/locked, jar exists | Refuse load (`KeyringUnavailable`); ephemeral session must not overwrite the jar — save refuses while a jar file exists that this store did not successfully load/create |
| Unsupported platform (non-Linux in v1) | Explicit `Ephemeral`; keyring crate not even linked (B5) |
| Authentication failure (header/ciphertext/nonce/tag/AAD/wrap) | Refuse load, preserve file byte-for-byte |
| Unknown version / aead_id / wrap_aead_id / magic / reserved != 0 | Refuse load, preserve file, no best-effort parse |
| Jar exists, KEK missing | Refuse (`MissingKey`), no regeneration |
| Tombstone exists for partition | Refuse load/save (`Revoked`), even if jar file still present |
| Write failure before the rename (incl. oversized plaintext) | Report `WriteFailed`; destination unchanged, last valid file preserved, temp removed (temp+rename, B5); cached generation retained for the retry |
| Directory-sync failure after the rename/unlink landed | Report `DurabilityUncertain`, distinct from `WriteFailed`: the new state is already visible in the live filesystem, only crash durability is in doubt (a crash may revert to the previous file). Cached state is reconciled to the landed generation/revocation before reporting, so a retry is safe, never reuses the landed generation, and its directory sync also covers the earlier rename |
| Profile lock held by another process | Refuse persistent open (`Locked`); no concurrent writers |
| Unsafe directory/file (symlink, wrong mode/owner, non-regular) | Refuse persistent mode; preserve data. On the write side the existing destination (jar on save, tombstone on revoke) is checked for owner/type/mode before replacement — before the temp is created and again immediately before the rename — and a lookup error other than not-found propagates (`UnsafePath`) instead of reading as absent |

Recovery is deliberate: a refused jar is never merged with
ephemeral state, and ephemeral cookies are never promoted
into a jar that appeared or became readable later in the
same session — reopening is required.

## B4 — Crash-safe revocation

Order, under the exclusive profile lock:

1. In-memory invalidation first: jar cleared, partition marked
   revoked in the store; any later save from this store (or a
   stale handle) fails. Generation is bumped in memory.
2. Durable tombstone: `<partition_hex>.revoked` written
   same-directory temp + fsync + rename + directory fsync.
   Tombstone content is exactly profile_id || partition_id ||
   generation (40 bytes, generation >= 1, no secrets), so it
   can be written even when the keyring is unavailable during
   logout. A damaged or unrelated marker can only deny service
   (fail-closed), never resurrect, read, or destroy data;
   durable ids are never reused, so tombstones are permanent
   for that id. (A well-formed record forged by a writer with
   the same OS identity is indistinguishable from a real
   revocation; that is outside this check's claim.)
3. Jar file deleted + directory fsync. Failure here leaves an
   orphan ciphertext that load still refuses via the
   tombstone; it is swept on a later revoke/open attempt only
   after the tombstone validates as evidence: metadata
   (non-symlink regular file, owner == effective UID, mode
   0600) and the exact record shape naming this profile and
   the partition in its filename. A matching `.revoked` name
   or ordinary metadata alone never deletes ciphertext: an
   unsafe, malformed, or mismatched tombstone (symlink,
   non-regular, wrong mode/owner, wrong length, another
   profile/partition, zero generation) refuses the sweep and
   load/save with `UnsafePath`, preserving both the tombstone
   and the jar for deliberate recovery.
4. Success is reported only after step 2 is durable. If step
   2 fails, revocation is reported failed (in-memory state is
   still cleared) and must be retried — never reported as
   successful durable revocation.

Interruption between steps: before 2, the jar may still load
after restart (revocation honestly not durable); after 2, it
never loads again. Stale/concurrent writes cannot resurrect:
exclusive profile `flock` for the store lifetime, save checks
tombstone + revoked set + generation immediately before
rename, and rename happens under the same lock.
Not claimed: protection against whole-system snapshot
rollback restoring jar + deleting tombstone + restoring
keyring state; that needs a monotonic counter outside the
snapshot and is out of scope for v1.

## B5 — Dependencies and filesystem

New dependencies, owner crate only (`owner_net`, linked only
into `browser_shell`, never `tab_renderer`):

| Crate | Version | Features | License |
|---|---|---|---|
| `chacha20poly1305` | 0.10 | default-features off, `alloc`, `getrandom` | MIT OR Apache-2.0 |
| `keyring` | 3 | `sync-secret-service`, `crypto-rust`; **Linux target only** via cfg dependency | MIT OR Apache-2.0 |
| `zeroize` | 1 | default | MIT OR Apache-2.0 |
| `rand` | 0.9 (already workspace) | `OsRng` only | MIT OR Apache-2.0 |
| `libc` | 0.2 (already workspace) | flock / O_NOFOLLOW | MIT OR Apache-2.0 |

- `keyring` falls back to its mock store on platforms with no
  enabled store feature; therefore it is a
  `cfg(target_os = "linux")` dependency with
  `sync-secret-service` (Secret Service is then the default
  store, mock never selected), and non-Linux builds do not
  link it at all and report `Ephemeral`. No production mock
  backend, no keyutils, no async secret service, no vendored
  dbus/openssl. Test backend is our own injectable
  `KeyringBackend` trait (in-memory fake in tests only,
  clearly separated from the production `SecretServiceBackend`).
- Supply chain (#140): `cargo audit` + `cargo deny check`
  must be green in CI at the exact head before merge; new
  transitive deps are listed in the PR body. Licenses above
  are already in `deny.toml` allowlist.
- Filesystem: profile directory created `0700`; existing
  directory must be a non-symlink directory with mode `0700`
  (tighten-or-refuse: refuse, never silently chmod a foreign
  directory). Files `0600`, opened `O_NOFOLLOW`, must be
  regular files. Filenames are `<32-hex>.jar` /
  `<32-hex>.revoked` / `.lock` / temp `<32-hex>.tmp-<random>`
  — derived only from validated hex ids, no caller-supplied
  path components, no traversal.
- Atomic write: same-directory temp (`O_CREAT|O_EXCL`, 0600),
  write all, fsync file, rename over target, fsync directory.
  An existing destination must first pass the same
  owner/type/mode check as the read path (non-symlink regular
  file, owner == effective UID, mode `0600`), checked before
  the temp is created and again immediately before the rename;
  a wrong-owner/wrong-mode/symlinked/non-regular destination
  is refused (`UnsafePath`) and preserved, never renamed over,
  and destination/tombstone/jar lookup errors other than
  not-found propagate rather than reading as absent.
  Interrupted writes leave either the old valid jar or a
  stray temp (swept on open), never a torn jar. Plaintext is
  never written to any temp file. Failure phase is reported
  distinctly: pre-rename `WriteFailed` (destination unchanged)
  vs post-rename directory-sync `DurabilityUncertain`
  (destination already replaced, crash durability in doubt;
  cached state reconciled before reporting, B3).
- Bounds: file size cap 4 MiB checked from metadata before
  reading and again on bytes read; ciphertext_len must equal
  remaining bytes exactly; plaintext cap 4 MiB; cookie count
  and field caps from #141 (`MAX_COOKIES` 256, pair 4096,
  field 8192) enforced on decode before allocation. This is
  the cookie-jar budget; #146 origin-storage budgets
  (64 KiB/entry, 1 MiB/partition) are a different store and
  unchanged.

## Acceptance (merge gates, synthetic only)

Known-answer format v1 vector (fixed KEK/DEK/nonces, test-only
injection points), tamper rejection for header/ciphertext/
nonce/tag/AAD/wrap, cross-partition/cross-profile swaps,
keyring missing/locked/unavailable/backend-error, unknown
version/algorithm without destructive writes, truncated/
malformed/oversized inputs, revocation (logout, restart,
interrupted deletion, stale write, keyring-down logout),
interrupted-write preservation, ephemeral-never-overwrites,
no plaintext/temp-plaintext/secret logs, #141-#146 regression
green, #140 audit/deny green, CI build/test/fmt/clippy green
(no local Rust build on the Muse VM; CI is the proof).

## Not claimed

No real accounts (G-REAL blocked on #136/#153 clearance), no
shell/dispatch wiring yet (#148/#151), no password manager,
no renderer access, no macOS/Windows keyring yet, no
snapshot-rollback protection, no DEK/KEK rotation in v1.
Rollback: revert (new module + deps + docs).

## Implementation notes (#147)

- Module: `owner_net::encrypted_jar` (`EncryptedJarStore`,
  injectable `KeyringBackend`; production `SecretServiceBackend`
  on Linux, explicit ephemeral elsewhere). Shell/dispatch
  wiring deferred (#148/#151) as decided above.
- Data AAD is exactly `ai-browser/owner-jar/v1 || header`
  (152-byte canonical header including `ciphertext_len`); wrap
  AAD is exactly as in B1 with generation as u64 little-endian.
  Generation starts at 1 on first persistent save and
  increments on every save; the DEK is generated at first
  persistent save, retained zeroizing by the store, and
  re-wrapped with a fresh wrap nonce on each save. Fresh random
  24-byte nonces for every data encryption and DEK wrap.
- The KEK is created at store open for a fresh profile only
  (no jar, tombstone, or prior KEK evidence); keyring
  unavailable/locked at that point yields explicit ephemeral
  mode, a backend error refuses the open. The KEK is fetched
  per load/save, length-checked, and dropped after use.
- Saving over a jar this store did not successfully load or
  create refuses (`ExistingJarNotLoaded`), in addition to the
  ephemeral-overwrite refusal: no silent destruction of an
  unloaded jar. Ephemeral cookies are never promoted; reopening
  is required.
- Keyring-down logout: `EncryptedJarStore::revoke_offline`
  takes the profile lock and performs B4 steps 2-3 without any
  keyring access (the store itself refuses to open when a jar
  exists and the keyring is down). `delete_profile_key`
  enforces KEK-deleted-last.
- `keyring` 3.6 `sync-secret-service` is backed by
  `dbus-secret-service` over the system libdbus (not vendored);
  CI installs `libdbus-1-dev`. No async secret service, no
  keyutils, no production mock backend.
- Known-answer vector: format v1 bytes for fixed test-only
  KEK/DEK/nonces are pinned in the module tests, computed
  independently of this crate. Tamper, cross-partition/profile
  swap, keyring missing/locked/unavailable/backend-error,
  unknown version/algorithm, truncated/malformed/oversized,
  revocation (restart, interrupted deletion, stale write,
  keyring-down), interrupted-write sweep, ephemeral-never-
  overwrites, unsafe path, profile lock, and no-plaintext
  rehearsals are unit tests in the same module (fake keyring
  backend, synthetic cookies only).
