# ADR-0099: Deterministic two-account HTTPS fixture

**Status:** Accepted
**Closes:** #139

## Context

The expensive-review plan v4.1 order is #136 (partial, open, G-REAL
blocked) → #137 (merged, PR #166) → #138 (merged, PR #167) → #139.
Later isolation work (#141 cookie/auth correctness, #146 session
partition, #151 two-agents E2E, #153 isolation corpus) needs a
server it can assert against. Real accounts are forbidden until
G-REAL, and ad-hoc per-test servers would each invent their own
login/session semantics, making cross-slice evidence incomparable.

## Decision

One versioned fixture crate, `crates/test_fixture`
(`FIXTURE_VERSION = 1`), test support only — never linked into
`browser_shell` or `tab_renderer`:

- Binds `127.0.0.1:0`, serves HTTPS only (rustls, already in the
  lockfile via reqwest; no new packages) with a committed
  fixture CA + localhost leaf certificate (CA key not committed).
  The leaf private key is synthetic and worthless outside tests;
  clients pin the fixture CA as their only root
  (built-in roots and proxies disabled in the fixture client). Plain HTTP to the port fails.
- Two fixed synthetic accounts (alice/bob `@example.test`) with
  distinct private markers. Routes: `GET /` + `/login` form,
  `POST /login` (302 → `/dashboard`, `Set-Cookie: session=…;
  HttpOnly; Secure; SameSite=Lax; Path=/; Max-Age=<ttl>`),
  `GET /dashboard` (own marker only; anonymous 302 → `/login`),
  `POST /logout` (server-side invalidation + `Max-Age=0`),
  `GET /whoami`.
- Deterministic: session ids are a counter (`sess-0001`, …),
  session expiry runs on an injected logical clock
  (`advance_time`), account data is fixed. The same sequential script yields
  the same tokens, markers, and ledger on every run (ordering
  across concurrent requests is not guaranteed).
- Server-side assertions: every request is recorded in a ledger
  (method, path, resolved account, cookie presence, and a typed
  session classification Absent/Unresolved/Valid — never token
  values) with
  `ledger_count(path, account)` helpers, so E2E can prove what the
  server saw — including that a request carried no session or the
  wrong account's session.
- Bounded I/O: 16 KiB request cap, 5 s read-idle timeout
  (not an end-to-end deadline).

## Consequences

- #141/#146/#151/#153 build on this fixture instead of inventing
  servers; fixture changes bump `FIXTURE_VERSION` and are reviewed
  like contract changes.
- This proves nothing about the browser yet: no cookie jar,
  partition, or custody claim. #136 and G-REAL remain
  open/blocked; synthetic accounts only.
- The committed fixture key must never be trusted outside tests;
  it is labelled as such in code and here.
