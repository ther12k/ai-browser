# ADR-0100: Owner-side cookie jar and credentialed fetch

**Status:** Accepted
**Closes:** #141

## Context

ADR-0095 locked custody outside the renderer and mandatory
owner-mediated credential attachment; ADR-0096 removed the
renderer cookie jar (renderer neither stores `Set-Cookie` nor
attaches `Cookie`/`Authorization`). #139 delivered the synthetic
two-account HTTPS fixture with a server ledger. #141 is the
cookie/auth correctness slice between them: matching, expiry,
Secure, HttpOnly, SameSite, Set-Cookie on redirect, and logout —
prerequisite for session partition (#146) and encrypted
persistence (#147). No real accounts before G-REAL; synthetic
only. `document.cookie` stays out (separate security ADR required).

## Decision

New crate `crates/owner_net`, linked only into `browser_shell`
(the privileged owner). `tab_renderer` does not depend on it, so
the renderer binary contains no jar and no credential-attachment
code path; its fetch stays credential-free.

- **Jar:** in-memory only (persistence is #147; one instance is
  one future partition, bound in #146 — this slice claims no
  partition isolation). RFC 6265bis subset: host-only vs Domain
  (attribute must domain-match; IP hosts host-only), path-match
  and default-path, Max-Age over Expires, Secure set/send rules
  (loopback = secure context), HttpOnly (no JS surface exists;
  values are never enumerated — presence checks only, `Debug`
  redacted), SameSite Strict/Lax/None (None requires Secure),
  `__Secure-`/`__Host-` prefix hardening, caps (256 cookies,
  4 KiB pair, 8 KiB header) with oldest-first eviction.
  Rejected cookies drop silently; no server text is echoed.
- **Attachment:** owner fetch follows redirects manually and
  re-decides per hop. `Set-Cookie` is stored owner-side on every
  hop including login/logout 302s and never forwarded in the
  response handed back (status/body/final URL only).
  Stricter than browsers: once a chain leaves its initial origin
  (or downgrades https→http), neither `Cookie` nor
  `Authorization` is attached for the rest of the chain — cookie
  domain rules ignore ports, so this is what keeps a localhost
  session off a different-port origin. `Authorization` is
  owner-supplied and bound to the initial origin.
- **Subresources** are credential-free by default: no Cookie or
  Authorization attached, and `Set-Cookie` is never stored — a
  non-credentialed path cannot mutate later authenticated state.
  The same store ban applies to post-strip cross-origin hops.
  Body-preserving redirects (307/308) leaving the initial origin
  or downgrading are refused, since a form body can carry
  credentials; 301/302/303 drop the body and proceed
  credential-free. Response bodies are byte-capped (2 MiB).
- **Logout:** server `Max-Age=0` deletes owner-side;
  `clear_host`/`clear_all` are the owner teardown primitives.
- **Fixture v2:** `test_fixture` bumps `FIXTURE_VERSION` to 2 —
  ledger records `authorization_present` (never the value) and a
  synthetic `/redirect?to=` route enables cross-origin stripping
  proofs against two fixture origins.

## Evidence

Tier1 jar matrix (domain/path/Secure/expiry/SameSite/prefix/
ordering) plus Tier3 against the #139 fixture: alice/bob login →
own-marker dashboard, separate jars, logout deletion +
anonymous dashboard (ledger `Absent`), cross-origin redirect
ledger showing credentials on hop A and neither on hop B,
credential-free subresource, server-side expiry. No credential
values in semantic output, logs, or ledger.

## Consequences / not claimed

- Navigation is not yet routed through the owner client; the
  renderer fetch exception from ADR-0096 remains credential-free
  until #136 endpoint-scoped egress + #146 partition binding
  route credentialed navigation owner-side. Real accounts remain
  blocked by G-REAL (#136/#146/#147/#153).
- No public-suffix list: Domain attributes are constrained by
  domain-match + a dot requirement, which stops foreign-domain
  setting but is not full PSL enforcement. Revisit before any
  real-account surface.
- Rollback R1: revert; jar is in-memory, no stored state.
