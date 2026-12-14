# ADR-0097: IPC fuzzing, admission, and resource limits

**Status:** Accepted.
**Tracking:** #137. This does not close #136, does not establish
S1/S2 endpoint confinement, and does not lift the G-REAL gate:
no real accounts until the full P0 proof matrix passes.

## Context

ADR-0095 locked custody owner-side and ADR-0096 landed partial
renderer OS hardening (#136 remains open). The IPC boundary
between the privileged shell and the sandboxed renderer had a
4 MiB frame cap (`MAX_FRAME_BYTES`) and deterministic tamper
tests (`ipc_tamper`, PR #70), but inside one frame a
compromised renderer — or a buggy shell — could still:

- name unbounded collections and strings (snapshot nodes,
  sidecars, gate origins, SoM boxes, typed text, URLs), NaN
  geometry, unbounded viewport/idle values, and a
  `max_nodes` that scales renderer extractor work;
- send an `shm_key` that is a path traversal, which the shell
  joins onto its shm directory;
- stall a partial frame forever (slow-loris), holding the
  reader loop and every pending RPC behind it;
- replay or duplicate a response so a stale snapshot was
  republished as live state, send responses with no waiter,
  pushes naming a request id, or envelopes for another tab —
  none of which were checked before state changed;
- accumulate unbounded pending-RPC bookkeeping in the shell.

Dot was asked via mailbox to implement this slice and declined
(mailbox `8a803f20`: Dot's mailbox scope is review/opinion, not
implementation), recommending instead: separate frame-size,
pending-request, and per-tab resource quotas with documented
units and enforcers; validate before allocation/admission;
clean bookkeeping on disconnect; keep epoch/nonce guards;
wire data passes the same validation as locally built data;
deterministic contract tests on synthetic fixtures for
accept/reject boundaries, cleanup, and ordinary-message
compatibility; no S2/G-REAL claim from a partial patch. This
ADR follows those recommendations; Dot reviews the PR.

## Decision

### Limits, units, and who enforces them

| Bound | Unit | Enforced by |
| --- | --- | --- |
| `MAX_FRAME_BYTES` = 4 MiB | encoded bytes per frame | `framing::read_frame*` before payload allocation; `write_frame` writes nothing when over |
| `FRAME_COMPLETION_DEADLINE` = 5 s | seconds from first byte to complete frame | both peers' read loops; idle first-byte wait is unbounded |
| Structural caps in `ipc_proto::limits` | entries / bytes / px / ms per message field | receiver, before publish/forward/queue/act |
| `MAX_PENDING_RPCS` = 64 | admitted RPCs per tab client (queued owner tasks + registered waiters) | shell `send_request` admission permit before spawn/queue, fail-closed when full |
| Push channel / page-request queue | messages (caller-sized / 4) | shell reader, `try_send` drop / capped queue (unchanged) |
| Replay guard | request ids per connection | renderer drops ids at/below the highest admitted; shell drops responses with no pending waiter |

Structural caps are derived from producer reality with
headroom and documented per constant in `limits.rs` (shell
requests `max_nodes = 512` → request cap 2048, snapshot cap
4096; taint text 512 B/node → node text cap 8192 B; history
URLs 8192 B → URL cap 16384 B; form body 64 KiB → typed-text
cap 64 KiB; capture viewport 4096 px and scale 0.25–4.0 as
already contracted). Over-cap messages are refused whole,
never truncated: a truncated origin set, snapshot, or
destination list could hide exactly what the cap exists to
expose. Error values carry field names and counts only —
never page text, URLs, or origins.

`shm_key` must be a plain identifier
(`[A-Za-z0-9_-]{1,128}`) and descriptor size fields must
agree exactly under checked arithmetic
(`byte_len == stride * height`, `stride >= width * 4`).
Wire `TaintedText` carrying bidi/zero-width/tag controls is
refused: deserialization bypasses `from_untrusted` cleaning,
so such text was not produced by a legitimate renderer.
Frame provenance is validated on receipt via the existing
`FrameProvenance::validate`.

### Admission before state change

`limits::admit_renderer_envelope` is the single pure decision
for renderer → shell envelopes: tab binding, structural
limits, then classification. A response variant resolves only
a pending waiter; a duplicate, replayed, unknown-id, or
unsolicited response is dropped whole — no snapshot
republication, no push forwarding, no page-queue entry. A
push variant naming a request id is dropped.
`NavigationCommitted` is dual-class by existing contract
(push with no id, RPC reply with an id) and follows the
matching rule for each form. A limit or tab violation is a
protocol failure: the shell disconnects and drains pending
waiters (bookkeeping cleanup), exactly like a framing error.

The renderer applies the mirror admission
(`validate_shell_envelope`: tab + limits, fail-closed channel
close) plus a monotonic request-id replay guard. Epoch
checks (`DomEpoch`/`LayoutPaintEpoch` stale rejection),
`PolicyEngine`, `NonceFramer`, and `TaintFilterConfig` are
unchanged and remain the authority layers above admission.

Framing additionally refuses empty payloads and trailing
bytes inside a payload, so one frame carries exactly one
interpretation.

### Fuzz harness and regression corpus in CI

`crates/ipc_proto/tests/fuzz_corpus.rs` is a deterministic
seeded mutation harness on the pinned stable toolchain (no
`cargo-fuzz`/libFuzzer, no new dependencies — supply-chain
gate #140): byte flips, truncations, extensions, and
length-prefix lies over encoded envelopes in both directions,
plus a seeded admission state-transition sequence
(insert/resolve/duplicate/push/wrong-tab). Properties:
decoding and validation never panic, decoded messages
re-encode/re-decode to themselves, and a response is admitted
at most once per request id and only against a pending
waiter. The committed hex corpus in
`crates/ipc_proto/tests/corpus/` (valid, wrong-tab,
truncated, trailing, huge-varint, length-lie seeds) replays
through framing + validation + admission every run. CI runs
an explicit named step, "IPC fuzz corpus + tamper (gate)",
in addition to the workspace test step. Append-only
`redteam_security` cases pin duplicate-response
republication, `shm_key` traversal, and over-cap refusal.

## Consequences

- Encoded frame size and the covered message fields are
  bounded, a compromised renderer can no longer republish
  stale state or escape the shm directory via IPC message
  shape, and a stalled partial frame disconnects within the
  deadline with pending callers failing immediately. Total
  decode/dispatch cost and any rate quota are not proven by
  this slice.
- Legitimate producers are unaffected: caps sit above every
  current producer bound, the wire format is unchanged, and
  ordinary-message compatibility is pinned by the existing
  workspace, corpus-benchmark, and oracle CI gates.
- Not proven: IPC has no MAC/authentication (integrity still
  rests on the process boundary), request flooding is bounded
  by sequential processing plus per-message validation rather
  than a rate quota, and libFuzzer-style coverage-guided
  fuzzing remains future work if a nightly lane is ever
  adopted. #136 and G-REAL remain open/blocked.

## Alternatives

- `cargo-fuzz`/libFuzzer: rejected for now — nightly
  toolchain plus new dependencies against the pinned stable
  CI and supply-chain gate; the deterministic harness covers
  the same decode/admission properties reproducibly.
- Clamping instead of refusing (e.g. `max_nodes`): rejected —
  silent clamping hides peer bugs and can truncate security
  sets; fail-closed whole-message refusal matches the
  provenance contract (ADR-0072).
- Per-message rate limiting: deferred — sequential renderer
  processing and bounded queues bound memory today; a rate
  quota needs measured human-input burst data first.
