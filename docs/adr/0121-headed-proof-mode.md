# ADR-0121: Headed proof mode is loopback-only and externally screenshotted

**Status:** Accepted
**Refs:** #135, #143, #155, epic #156

## Context

The headed shell already had winit + egui + wgpu rendering and
human viewport input, but reaching a deterministic page required
the side-panel subagent flow. That made H1/H2 proof depend on a
model task instead of the operator, and there was no structured
evidence for window creation, GPU initialization, navigation,
surface presentation, input forwarding, or clean shutdown.

An internal frame dump would not prove the headed claim. H1
requires an actual presented frame on a real display, and H2
requires real mouse/keyboard/focus/scroll/submit interaction.

## Decision

Add `browser_shell --headed-proof --url <loopback-url>
--evidence-log <path.jsonl>`:

- Only `http://127.0.0.1:<port>`, `http://localhost:<port>`,
  or `http://[::1]:<port>` is accepted. Userinfo, query, and
  fragment are rejected.
- The operator-declared fixture origin is derived from the CLI
  URL and used for the renderer allow-list. Normal headed mode
  still requires `AI_BROWSER_ALLOWED_ORIGIN`.
- The shell navigates through the existing gated client without
  a model/subagent. Human input remains the existing Idle /
  Take Over viewport path.
- Evidence is append-only JSONL created with `create_new`, so
  stale evidence cannot be reused silently. Typed characters
  are not logged; only key class and counts are evidence.
- Screenshots are captured by `scripts/headed_proof.py` from
  outside the shell process. The harness serves a synthetic
  fixture, guides operator checkpoints, repeats runs, validates
  shell/server/screenshot evidence, and writes a hashed
  manifest.
- Display kind is an explicit operator declaration. Virtual
  and non-interactive runs are preparation evidence only and
  cannot close #135/#143.

## Consequences

- Real-display proof becomes one build command plus one harness
  command, with exact operator checkpoints and return artifacts.
- The proof path cannot be used for arbitrary browsing or real
  accounts: it is loopback HTTP only, synthetic fixture only,
  and G-REAL remains HOLD.
- Full-screen screenshots can contain unrelated desktop
  content, so the runbook requires hiding private windows.
- The harness cannot cryptographically prove a display is real;
  reviewer visual inspection of screenshots plus the recorded
  environment probe remains part of the gate.
