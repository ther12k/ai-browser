# AI-Native Multi-Process Rust Desktop Browser

A clean-room, multi-process Rust desktop browser workspace designed around a **dual-output rendering pipeline** (GPU pixels for the human user + pruned `SemanticSnapshot` / `SemanticDiff` tree for an isolated `BrowserSubagent`) with defense-in-depth prompt-injection and action guardrails.

See the [production readiness checklist](docs/prod-ready-checklist.md) for release gates and outstanding evidence, and the [JavaScript backend guide](docs/js-backends.md) for trusted fixture testing. Page execution stays on Boa.

## Architecture Overview

```text
ai-browser/
├── Cargo.toml
├── crates/
│   ├── ipc_proto/     # Shared typed IPC schema, DomEpoch, TaintedText, postcard framing
│   ├── net/           # Isolated profile fetcher, cookie jar, JSON/API tap, idle tracker
│   ├── dom_css/       # Arena DOM, HTML tokenizer/builder, CSS cascade, AgentNodeId tagging
│   ├── layout/        # Visual-honesty taint filter, CSS paint-order hit testing, SemanticSnapshot & Diff ring
│   ├── js_runtime/    # Sandboxed event loop & fuel-metered script execution bridge
│   ├── compositor/    # Shared-memory RGBA texture uploader + WGSL viewport & Set-of-Mark overlays
│   └── ai_bridge/     # Provider-agnostic LlmProvider, ModelRouter, NonceFramer, PolicyEngine, BrowserSubagent
└── bins/
    ├── tab_renderer/  # Sandboxed per-site worker process (zero LLM keys / host disk access)
    └── browser_shell/ # Privileged desktop shell (winit/wgpu/egui side panel, Take Over bar, approval modal)
```

## Security Invariants

1. **Compile-Time Isolation:** `tab_renderer` never links `ai_bridge` or LLM API keys; `browser_shell` never parses untrusted HTML or runs page JavaScript.
2. **Visual-Truth Taint Filter (`crates/layout/src/taint_filter.rs`):** Drops `display: none`, low-opacity, micro-font, zero-area clipped, `FullyOccluded`, and white-on-white / low-contrast text before it crosses IPC. Strips Unicode Tag smuggling (`U+E0000..=U+E007F`), zero-width characters, and bidi overrides.
3. **Randomized Nonce Framing (`crates/ai_bridge/src/framing.rs`):** Wraps all untrusted page data in per-turn cryptographic tags and scrubs delimiter collisions.
4. **Capability-Gated PolicyEngine (`crates/ai_bridge/src/policy.rs`):** Validates every action against the renderer's verified `SemanticSnapshot` and `DomEpoch`. Hard-denies password fields, forbidden URL schemes (`javascript:`, `file:`), and blocked origins; pauses for a native 350ms-armed modal on high-impact labels, cross-origin navigations, suspected URL exfiltration, or secret payloads.
5. **Zero-TOCTOU Dispatch (`crates/ai_bridge/src/dispatch.rs`):** Re-checks live `watch::Receiver<SemanticSnapshot>` after modal approval; any DOM mutation invalidates the `ApprovalKey` and disables the modal Approve button.
6. **Hardware Scissored Viewport (`bins/browser_shell/src/compositor_pass.rs`):** Untrusted tab textures are strictly scissored to the left viewport rectangle so web content cannot spoof the side panel or security modal.

## Quick Verification Commands

```bash
# Check shared IPC protocol
cargo check -p ipc_proto

# Run layout visual-honesty, occlusion, and SemanticDiff unit tests
cargo test -p layout

# Run red-team prompt-injection, exfiltration, and TOCTOU integration tests
cargo test -p ai_bridge --test redteam_security -- --nocapture

# Run all workspace tests
cargo test --workspace

# Build all binaries
cargo build --workspace
```
