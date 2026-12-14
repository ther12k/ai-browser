# ADR-0087: Single-write IPC frames + release p95 budget gate

Status: accepted (closes #115)
Date: 2026-12-14

## Context

Release CI corpus p95 (ADR-0083) reported capture
131.6-147.4ms and hit-test 40.6-41.2ms (PR #110 era),
while older debug hit-test numbers were 1.29-9.42ms.
The corpus fixtures hold 10-24 tags each, so DOM size
cannot explain a release hit-test p95 above the debug
one, and the tight 40.6-41.2ms clustering across all
fixtures pointed at a fixed transport quantum, not at
per-node work. The "hit-test" sample is a full
`snapshot(false)` round trip (snapshot actionability
extraction over an already-indexed paint list,
ADR-0068), so it includes the IPC round trip.

Audit findings:

- The shell/renderer IPC channel is a TCP loopback
  socket; nothing sets `TCP_NODELAY`.
- `ipc_proto::framing::write_frame` wrote the 4-byte
  length header and the payload as two `write_all`
  calls. The header is a small segment; Nagle then
  holds the payload until the peer ACKs, and the peer's
  delayed ACK fires after ~40ms on Linux. Every
  request/response round trip paid that stall.
- Reproduced locally with a socket ping-pong mimicking
  the frame shape: split header/payload writes median
  101ms per round trip vs 0.02ms for a single write
  (exact quantum varies by kernel; CI showed ~41ms).
- Local release corpus before the fix (loaded shared
  VM, so capture is inflated): hit-test p95 62-93ms on
  11 of 13 fixtures regardless of fixture size, the
  stall quantizing at multiples of the delayed-ACK
  timer.
- Capture p95 was less affected proportionally: the PNG
  payload is many segments, so ACK clocking keeps it
  moving after the first stall.

Latency was also reported but never gated (ADR-0074 /
ADR-0083), so this regression class passed silently.

## Decision

1. **Single-write frames.** `write_frame` assembles
   header + payload into one buffer and issues one
   `write_all`. The wire format is unchanged
   (little-endian u32 length + postcard payload), so no
   peer, protocol, occlusion, or focus semantics change.
   A unit test pins the single write with a counting
   writer and the unchanged bytes; oversized payloads
   still refuse before writing anything. Setting
   `TCP_NODELAY` at every accept/connect site was
   rejected as the primary fix: it is easy to miss a
   site, and the split write is wrong on any transport
   with small-segment coalescing. The one extra payload
   copy is bounded by `MAX_FRAME_BYTES` and negligible
   next to rasterization.
2. **Opt-in p95 budgets.** `BenchmarkOptions` gains
   `capture_p95_budget_ms` / `hit_test_p95_budget_ms`
   (`Option<f64>`, default `None` = report only), CLI
   flags `--capture-p95-budget-ms` /
   `--hit-test-p95-budget-ms`, validated finite and in
   (0, 60000]. A set budget fails any fixture whose p95
   exceeds it, naming fixture, actual, and budget; the
   failure is recorded before baseline compare/promote,
   so a breached budget also blocks baseline promotion.
   Budgets never enter `baseline.json`; the summary
   echoes the budgets a run gated on.
3. **Release CI gates, debug does not.** The release
   corpus step runs `--latency-samples 20
   --capture-p95-budget-ms 400 --hit-test-p95-budget-ms
   25`. Derivation: capture 400ms is ~2.7x the worst
   observed release-CI p95 (147.4ms) and far below a
   debug-profile ~900ms capture, so both a >2.7x
   regression and a profile mix-up fail. Hit-test 25ms
   is >2.5x the worst pre-stall debug p95 (9.42ms) yet
   below the 40.6ms stall floor, so reintroducing the
   transport stall fails while normal variance passes.
   20 samples make nearest-rank p95 the 19th of 20, so
   one outlier sample per fixture cannot flake the
   gate (at the default 10, p95 is the max). The debug
   corpus step stays ungated.

## Consequences

- Snapshot/actionability round trips lose the ~40ms
  transport stall everywhere, not only in the
  benchmark: every agent observation and action reply
  benefits.
- Recalibrate budgets only from a run of observed CI
  p95 values, keeping the same loose-tripwire ratio;
  never tighten to the latest number, and never gate
  the debug profile.
- If a future transport replaces TCP loopback, the
  single-write frame stays correct; the counting-writer
  test remains the regression pin.
