# ADR-0052: Take Over forwards viewport input (issue #56)

- Status: Accepted (implementation complete, 2026-12-12)
- Date: 2026-12-12
- Deciders: Rizky, Muse (Dot static audit of main `1c16052`)
- Related: issue #56

## Context

`BrowserShellApp::window_event` switched the panel into Take
Over on an unconsumed mouse event but forwarded nothing
afterwards: no CursorMoved/MouseWheel/KeyboardInput handling,
and `send_human_click`/`send_human_key` had zero callers in
browser_shell. A human could take over but not interact.

## Decision

- Pure decision seam `human_input::forward_viewport_input`
  (unit-tested; browser_shell never launches headed in
  tests): agent-controlled input never forwards (the Take
  Over-triggering click must not reach the page),
  egui-consumed panel input stays isolated, clicks outside
  the viewport are dropped, clicks inside map to viewport
  space, keys/scroll forward unchanged.
- `window_event` tracks cursor position (physical px / scale
  factor = egui points), modifiers, and the last viewport
  rect; unconsumed MouseInput/KeyboardInput/MouseWheel build
  a `ViewportInput`. Clicks are scaled from the stretched
  egui viewport rect back into the renderer's 920x760 space.
  Wheel deltas are negated to renderer scroll-offset sign
  (positive = down); line deltas convert at 40px/line.
- Approved messages go through an mpsc channel to the Tokio
  bridge, which sends `HumanPointerClick` / `HumanKeyInput` /
  `HumanScroll` via `GatedTabClient` (new `send_human_scroll`
  mirroring the existing fire-and-forget senders). Renderer
  handlers already existed and are Tier-3 tested.

## Tests

- 6 `human_input` unit tests: 3 forwarding (click mapped
  coords, key, wheel) fail pre-fix; 3 isolation guards pass
  before and after. Workspace 182 → 188 tests, 0 warnings;
  redteam suite unchanged. Headed shell interaction remains
  unverified (no display in tests).
- PR #65 review P2: `HumanScroll` in the renderer moved the
  offset but presented no frame; it now pushes
  DomEpochAdvanced + FramePresented like human click/key.
  Tier 3 `human_scroll_presents_new_frame_to_shell` fails
  pre-fix. Workspace 189 tests.
