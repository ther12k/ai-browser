//! Deterministic IPC fuzz harness + regression corpus
//! (ADR-0097, #137).
//!
//! No `cargo-fuzz`/libFuzzer and no new dependencies: the
//! pinned stable toolchain runs this in CI on every PR. A
//! seeded LCG mutates encoded envelopes in both directions
//! (byte flips, truncations, extensions, length-prefix lies)
//! and drives the admission state machine with seeded
//! envelope sequences. Properties: decoding never panics,
//! validation never panics on a decoded value, a decoded
//! message re-encodes and re-decodes to itself, and admission
//! only ever resolves a response against a pending waiter.
//!
//! The committed corpus under `tests/corpus/` holds hex
//! postcard payloads (regression seeds: valid, wrong-tab,
//! truncated, trailing, huge-varint, length lies). Every seed
//! is replayed through framing + validation + admission on
//! each run; a seed that starts panicking or admitting
//! wrongly fails CI. Add new seeds as `.hex` files there.

use std::collections::HashSet;
use std::path::PathBuf;

use ipc_proto::framing::{read_frame, write_frame, FramingError};
use ipc_proto::limits::{
    admit_renderer_envelope, validate_renderer_envelope, validate_shell_envelope, RendererAdmission,
};
use ipc_proto::messages::{
    AgentAction, IpcEnvelope, MouseButton, NavigationGate, PageNavigationKind, RendererToShell,
    ShellToRenderer,
};
use ipc_proto::types::{
    AgentNodeId, DomEpoch, LayoutPaintEpoch, NavigationId, ObservedSnapshot, Rect, RequestId,
    SemanticNode, SemanticRole, SemanticSnapshot, TabId, TaintedText, VisibilityState,
};

const TAB: TabId = TabId(3);

fn lcg(state: &mut u32) -> u32 {
    *state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
    *state
}

fn shell_seeds() -> Vec<IpcEnvelope<ShellToRenderer>> {
    vec![
        IpcEnvelope {
            tab_id: TAB,
            request_id: Some(RequestId(1)),
            payload: ShellToRenderer::PerformAction {
                expected_epoch: DomEpoch(7),
                expected_layout_epoch: LayoutPaintEpoch(9),
                action: AgentAction::Click {
                    node_id: AgentNodeId(42),
                    button: MouseButton::Left,
                },
                gate: NavigationGate::same_origin_only(),
            },
        },
        IpcEnvelope {
            tab_id: TAB,
            request_id: Some(RequestId(2)),
            payload: ShellToRenderer::Navigate {
                url: "https://example.test/path?q=1".to_string(),
                gate: NavigationGate {
                    blocked_origins: vec!["https://blocked.example".to_string()],
                    approved_origins: vec!["https://example.test".to_string()],
                    restricted_origin: None,
                    from_origin: Some("https://example.test".to_string()),
                    max_unconfirmed_query_len: 256,
                },
            },
        },
        IpcEnvelope {
            tab_id: TAB,
            request_id: None,
            payload: ShellToRenderer::HumanScroll {
                x: 10.0,
                y: 20.0,
                delta_x: 0.0,
                delta_y: -120.0,
            },
        },
        IpcEnvelope {
            tab_id: TAB,
            request_id: Some(RequestId(3)),
            payload: ShellToRenderer::GetSemanticTree {
                viewport_only: false,
                max_nodes: 512,
            },
        },
    ]
}

fn renderer_seeds() -> Vec<IpcEnvelope<RendererToShell>> {
    let node = SemanticNode {
        id: AgentNodeId(1),
        parent: None,
        role: SemanticRole::Button,
        name: TaintedText::from_untrusted("Pay".to_string()),
        value: None,
        href: None,
        bounds: Rect {
            x: 0.0,
            y: 0.0,
            width: 100.0,
            height: 30.0,
        },
        visibility: VisibilityState::Visible,
        interactive: true,
        disabled: false,
        focused: false,
        checked: None,
        actionable: true,
        occluded_by: None,
    };
    vec![
        IpcEnvelope {
            tab_id: TAB,
            request_id: Some(RequestId(1)),
            payload: RendererToShell::SemanticTree {
                observed: ObservedSnapshot {
                    snapshot: SemanticSnapshot {
                        epoch: DomEpoch(7),
                        url: "https://example.test/".to_string(),
                        title: TaintedText::from_untrusted("Example".to_string()),
                        viewport: Rect {
                            x: 0.0,
                            y: 0.0,
                            width: 800.0,
                            height: 600.0,
                        },
                        scroll_offset: (0.0, 0.0),
                        nodes: vec![node],
                        has_opaque_canvas_or_webgl: false,
                    },
                    layout_epoch: LayoutPaintEpoch(9),
                    content_valid: true,
                    readonly_nodes: Vec::new(),
                    form_actions: Vec::new(),
                    form_post_bodies: Vec::new(),
                    form_post_field_lens: Vec::new(),
                    link_destinations: Vec::new(),
                },
                navigation_id: NavigationId(1),
            },
        },
        IpcEnvelope {
            tab_id: TAB,
            request_id: None,
            payload: RendererToShell::NavigationCommitted {
                url: "https://example.test/".to_string(),
                title: TaintedText::from_untrusted("Example".to_string()),
                epoch: DomEpoch(8),
                layout_epoch: LayoutPaintEpoch(10),
                navigation_id: NavigationId(2),
            },
        },
        IpcEnvelope {
            tab_id: TAB,
            request_id: None,
            payload: RendererToShell::PageNavigationRequested {
                url: "https://example.test/next".to_string(),
                kind: PageNavigationKind::Assign,
                navigation_id: NavigationId(2),
                epoch: DomEpoch(8),
                layout_epoch: LayoutPaintEpoch(10),
            },
        },
        IpcEnvelope {
            tab_id: TAB,
            request_id: Some(RequestId(2)),
            payload: RendererToShell::NavigationFailed,
        },
    ]
}

async fn frame_bytes<T: serde::Serialize>(msg: &T) -> Vec<u8> {
    let mut buf = Vec::new();
    write_frame(&mut buf, msg).await.expect("seed encodes");
    buf
}

fn mutate(bytes: &[u8], state: &mut u32) -> Vec<u8> {
    let mut out = bytes.to_vec();
    match lcg(state) % 5 {
        0 => {
            // Flip one byte.
            if !out.is_empty() {
                let pos = (lcg(state) as usize) % out.len();
                out[pos] ^= (lcg(state) % 255 + 1) as u8;
            }
        }
        1 => {
            // Truncate.
            if !out.is_empty() {
                let keep = (lcg(state) as usize) % out.len();
                out.truncate(keep);
            }
        }
        2 => {
            // Extend with garbage.
            for _ in 0..(lcg(state) % 16 + 1) {
                out.push((lcg(state) >> 24) as u8);
            }
        }
        3 => {
            // Length-prefix lie.
            if out.len() >= 4 {
                let claimed = lcg(state);
                out[..4].copy_from_slice(&claimed.to_le_bytes());
            }
        }
        _ => {
            // Flip several payload bytes.
            for _ in 0..(lcg(state) % 8 + 1) {
                if out.len() > 4 {
                    let pos = 4 + (lcg(state) as usize) % (out.len() - 4);
                    out[pos] ^= (lcg(state) % 255 + 1) as u8;
                }
            }
        }
    }
    out
}

#[tokio::test]
async fn fuzz_shell_envelope_decoding_never_panics() {
    let mut state: u32 = 0x1370_0001;
    for seed in shell_seeds() {
        assert_eq!(validate_shell_envelope(&seed, TAB), Ok(()));
        let frame = frame_bytes(&seed).await;
        for _ in 0..2000 {
            let mutated = mutate(&frame, &mut state);
            let mut cursor: &[u8] = &mutated;
            let decoded: Result<IpcEnvelope<ShellToRenderer>, FramingError> =
                read_frame(&mut cursor).await;
            if let Ok(env) = decoded {
                // Validation is total: Ok or a typed refusal,
                // never a panic, whatever decoded.
                let _ = validate_shell_envelope(&env, TAB);
                // A decoded message re-encodes and re-decodes
                // to itself (no lossy second interpretation).
                let reframed = frame_bytes(&env).await;
                let mut cursor: &[u8] = &reframed;
                let again: IpcEnvelope<ShellToRenderer> =
                    read_frame(&mut cursor).await.expect("re-decode");
                assert_eq!(format!("{again:?}"), format!("{env:?}"));
            }
        }
    }
}

#[tokio::test]
async fn fuzz_renderer_envelope_decoding_and_admission_never_panics() {
    let mut state: u32 = 0x1370_0002;
    for seed in renderer_seeds() {
        assert_eq!(validate_renderer_envelope(&seed, TAB), Ok(()));
        let frame = frame_bytes(&seed).await;
        for _ in 0..2000 {
            let mutated = mutate(&frame, &mut state);
            let mut cursor: &[u8] = &mutated;
            let decoded: Result<IpcEnvelope<RendererToShell>, FramingError> =
                read_frame(&mut cursor).await;
            if let Ok(env) = decoded {
                let _ = validate_renderer_envelope(&env, TAB);
                for pending in [false, true] {
                    if let Ok(admission) = admit_renderer_envelope(&env, TAB, pending) {
                        if admission == RendererAdmission::Response {
                            assert!(pending, "response admitted without a waiter");
                            assert!(env.request_id.is_some());
                        }
                    }
                }
                let reframed = frame_bytes(&env).await;
                let mut cursor: &[u8] = &reframed;
                let again: IpcEnvelope<RendererToShell> =
                    read_frame(&mut cursor).await.expect("re-decode");
                assert_eq!(format!("{again:?}"), format!("{env:?}"));
            }
        }
    }
}

#[test]
fn fuzz_admission_state_transitions() {
    // Seeded sequence over the admission state machine:
    // pending waiters are inserted by the shell and removed
    // exactly when a response is admitted; duplicates and
    // replays after removal must drop, pushes must never
    // resolve a waiter, and a response is admitted at most
    // once per request id.
    let mut state: u32 = 0x1370_0003;
    let mut pending: HashSet<u64> = HashSet::new();
    let mut admitted: HashSet<u64> = HashSet::new();
    let mut next_id: u64 = 1;
    for _ in 0..5000 {
        match lcg(&mut state) % 4 {
            0 => {
                pending.insert(next_id);
                next_id += 1;
            }
            1 => {
                // Response naming a random id (pending, stale,
                // duplicate, or never issued).
                let id = u64::from(lcg(&mut state) % (next_id as u32 + 2));
                let env = IpcEnvelope {
                    tab_id: TAB,
                    request_id: Some(RequestId(id)),
                    payload: RendererToShell::NavigationFailed,
                };
                let was_pending = pending.contains(&id);
                let admission =
                    admit_renderer_envelope(&env, TAB, was_pending).expect("valid envelope");
                if was_pending {
                    assert_eq!(admission, RendererAdmission::Response);
                    assert!(admitted.insert(id), "request {id} admitted twice");
                    pending.remove(&id);
                } else {
                    assert_eq!(admission, RendererAdmission::Drop);
                }
            }
            2 => {
                // Push, sometimes misclassified with an id.
                let with_id = lcg(&mut state).is_multiple_of(2);
                let env = IpcEnvelope {
                    tab_id: TAB,
                    request_id: with_id.then_some(RequestId(next_id)),
                    payload: RendererToShell::DomEpochAdvanced {
                        new_epoch: DomEpoch(9),
                        layout_epoch: LayoutPaintEpoch(11),
                        interactive_nodes_changed: true,
                    },
                };
                let admission = admit_renderer_envelope(&env, TAB, true).expect("valid envelope");
                assert_eq!(
                    admission,
                    if with_id {
                        RendererAdmission::Drop
                    } else {
                        RendererAdmission::Push
                    }
                );
            }
            _ => {
                // Wrong tab always refuses, whatever the payload.
                let env = IpcEnvelope {
                    tab_id: TabId(99),
                    request_id: None,
                    payload: RendererToShell::NavigationFailed,
                };
                assert!(admit_renderer_envelope(&env, TAB, true).is_err());
            }
        }
    }
}

fn corpus_payloads() -> Vec<(String, Vec<u8>)> {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/corpus");
    let mut entries: Vec<_> = std::fs::read_dir(&dir)
        .expect("corpus dir exists")
        .map(|e| e.expect("corpus entry").path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "hex"))
        .collect();
    entries.sort();
    assert!(
        entries.len() >= 8,
        "regression corpus must hold at least 8 seeds, got {}",
        entries.len()
    );
    entries
        .into_iter()
        .map(|path| {
            let hex = std::fs::read_to_string(&path).expect("corpus seed readable");
            let hex = hex.trim();
            assert!(hex.len() % 2 == 0, "corpus seed {path:?} odd hex");
            let bytes = (0..hex.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).expect("corpus seed hex"))
                .collect();
            (path.display().to_string(), bytes)
        })
        .collect()
}

#[tokio::test]
async fn regression_corpus_replays_without_panic_or_wrong_admission() {
    for (name, payload) in corpus_payloads() {
        // Corpus seeds are postcard payloads; wrap each in a
        // frame and replay both directions.
        let mut frame = (payload.len() as u32).to_le_bytes().to_vec();
        frame.extend_from_slice(&payload);

        let mut cursor: &[u8] = &frame;
        if let Ok(env) = read_frame::<_, IpcEnvelope<ShellToRenderer>>(&mut cursor).await {
            let _ = validate_shell_envelope(&env, TAB);
        }
        let mut cursor: &[u8] = &frame;
        if let Ok(env) = read_frame::<_, IpcEnvelope<RendererToShell>>(&mut cursor).await {
            if let Ok(admission) = admit_renderer_envelope(&env, TAB, false) {
                assert_ne!(
                    admission,
                    RendererAdmission::Response,
                    "corpus seed {name} admitted a response with no waiter"
                );
            }
        }
        // Raw seed bytes as a frame (length-prefix lies etc.)
        // must also fail or decode without panicking.
        let mut cursor: &[u8] = &payload;
        let _: Result<IpcEnvelope<RendererToShell>, FramingError> = read_frame(&mut cursor).await;
    }
}

#[tokio::test]
async fn corpus_valid_seeds_decode_and_validate() {
    // Pin the known-good seeds by name so a wire-format drift
    // is caught here, not silently absorbed by the property
    // replay above.
    let payloads: std::collections::HashMap<String, Vec<u8>> = corpus_payloads()
        .into_iter()
        .map(|(name, bytes)| {
            (
                PathBuf::from(&name)
                    .file_name()
                    .expect("seed name")
                    .to_string_lossy()
                    .into_owned(),
                bytes,
            )
        })
        .collect();
    let frame = |payload: &[u8]| {
        let mut frame = (payload.len() as u32).to_le_bytes().to_vec();
        frame.extend_from_slice(payload);
        frame
    };
    let shell = frame(&payloads["shell-shutdown.hex"]);
    let mut cursor: &[u8] = &shell;
    let env: IpcEnvelope<ShellToRenderer> = read_frame(&mut cursor).await.expect("shutdown seed");
    assert_eq!(validate_shell_envelope(&env, TAB), Ok(()));

    let wrong_tab = frame(&payloads["shell-shutdown-wrong-tab.hex"]);
    let mut cursor: &[u8] = &wrong_tab;
    let env: IpcEnvelope<ShellToRenderer> = read_frame(&mut cursor)
        .await
        .expect("wrong-tab seed decodes");
    assert!(validate_shell_envelope(&env, TAB).is_err());

    let renderer = frame(&payloads["renderer-dom-epoch-advanced.hex"]);
    let mut cursor: &[u8] = &renderer;
    let env: IpcEnvelope<RendererToShell> = read_frame(&mut cursor).await.expect("epoch push seed");
    assert_eq!(
        admit_renderer_envelope(&env, TAB, false),
        Ok(RendererAdmission::Push)
    );
}
