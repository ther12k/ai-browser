# ADR-0122: Headed-proof-only sandbox exception on non-Linux

**Status:** Superseded by ADR-0123 before merge
**Refs:** #135, #143, #136, ADR-0096, ADR-0121, ADR-0123

This decision was rejected in Dot review R1 of PR #207:
a shipped renderer that can launch without OS confinement
in `--headed-proof` mode is still a reachable unsandboxed
mode in the shipped binary, even when bound to a loopback
fixture. Loopback destination is not process isolation.

ADR-0123 replaces it: the shipped renderer is fail-closed
on non-Linux in every mode, and headed proof there uses a
separate test-only build inside a disposable isolated
environment with explicit attestation. Do not reintroduce
a shipped-binary sandbox exception.
