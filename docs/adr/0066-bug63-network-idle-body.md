# ADR-0066: Network in-flight tracking covers the response body (issue #63)

- Status: Accepted (implementation complete, 2026-12-12)
- Date: 2026-12-12
- Deciders: Rizky, Muse (Dot static audit of main `46af1c7`)
- Related: issue #63

## Context
The network client decremented in-flight and stamped the
quiet timer when response headers arrived; the body was
awaited afterwards, so network-idle could report idle
mid-download.

## Decision
- `InFlightGuard` RAII: increment + stamp on creation,
  decrement + stamp on drop, held across send and body
  read. Error and cancellation (future drop) clean up too.
  `last_activity` becomes a std Mutex so Drop can stamp.

## Tests
- Tier 1/local-HTTP `in_flight_tracking_covers_delayed_response_body`
  (headers + 500ms delayed body; mid-body idle wait times
  out, after body + quiet it reports idle; fails pre-fix).
  Workspace 202 → 203 tests, 0 warnings.
