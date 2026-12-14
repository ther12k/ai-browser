//! Human viewport-input forwarding seam for issue #56 (Dot static
//! audit of main 1c16052): during Take Over, unconsumed viewport
//! clicks, typing, and wheel input must reach the renderer over
//! the existing `HumanPointerClick` / `HumanKeyInput` /
//! `HumanScroll` IPC messages, with coordinates mapped into
//! viewport space and panel (egui-consumed) input kept isolated.
//!
//! `BrowserShellApp::window_event` builds a [`ViewportInput`]
//! from each unconsumed winit event, asks
//! [`forward_viewport_input`] whether it may reach the page, and
//! hands the resulting message to the Tokio bridge, which sends
//! it via `GatedTabClient` (`send_human_click` /
//! `send_human_key` / `send_human_scroll`). The decision logic
//! lives here, pure and unit-tested, because `browser_shell` is
//! never launched headed in tests.

use ipc_proto::messages::{MouseButton, ShellToRenderer};

pub(crate) fn pumps_page_history(msg: &ShellToRenderer) -> bool {
    // Wheel input cannot run JS, and its layout epoch advance would
    // invalidate the binding of a previously queued traversal anyway.
    matches!(
        msg,
        ShellToRenderer::HumanPointerClick { .. } | ShellToRenderer::HumanKeyInput { .. }
    )
}

/// One unconsumed human input event over the shell window, in
/// window (egui point) coordinates, built from winit
/// `WindowEvent`s in `window_event`.
#[derive(Debug, Clone, PartialEq)]
pub enum ViewportInput {
    Click {
        x: f32,
        y: f32,
        button: MouseButton,
    },
    Key {
        key: String,
        modifiers: u8,
    },
    Scroll {
        x: f32,
        y: f32,
        delta_x: f32,
        delta_y: f32,
    },
}

/// Decide whether one human input event is forwarded to the
/// renderer, and map it to the IPC message.
///
/// Contract:
/// - `allows_human_input == false` (agent running / waiting for
///   approval): never forward — the click only triggers Take
///   Over, it must not also reach the page.
/// - `egui_consumed == true` (panel input): never forward; panel
///   input stays isolated from the page.
/// - Clicks outside `viewport_rect` (min_x, min_y, width, height,
///   in window points): never forward.
/// - Clicks inside: `HumanPointerClick` with coordinates mapped
///   to viewport space (`x - min_x`, `y - min_y`).
/// - Keys during Take Over: forwarded as `HumanKeyInput`
///   unchanged (the renderer applies keys to its focused
///   node). Scroll inside the viewport forwards as
///   `HumanScroll` with the pointer mapped to viewport
///   space (PR5: the renderer scrolls the container under
///   the pointer first); scroll outside never forwards.
pub fn forward_viewport_input(
    allows_human_input: bool,
    egui_consumed: bool,
    viewport_rect: (f32, f32, f32, f32),
    input: ViewportInput,
) -> Option<ShellToRenderer> {
    if !allows_human_input || egui_consumed {
        return None;
    }
    let (min_x, min_y, width, height) = viewport_rect;
    match input {
        ViewportInput::Click { x, y, button } => {
            if x < min_x || y < min_y || x >= min_x + width || y >= min_y + height {
                return None;
            }
            Some(ShellToRenderer::HumanPointerClick {
                x: x - min_x,
                y: y - min_y,
                button,
            })
        }
        ViewportInput::Key { key, modifiers } => {
            Some(ShellToRenderer::HumanKeyInput { key, modifiers })
        }
        ViewportInput::Scroll {
            x,
            y,
            delta_x,
            delta_y,
        } => {
            if x < min_x || y < min_y || x >= min_x + width || y >= min_y + height {
                return None;
            }
            Some(ShellToRenderer::HumanScroll {
                x: x - min_x,
                y: y - min_y,
                delta_x,
                delta_y,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Viewport occupying the left 920x760 points of the window,
    // panel to its right — mirroring the shell layout.
    const VIEWPORT: (f32, f32, f32, f32) = (0.0, 40.0, 920.0, 760.0);

    #[test]
    fn only_click_and_key_pump_page_history() {
        assert!(pumps_page_history(&ShellToRenderer::HumanPointerClick {
            x: 0.0,
            y: 0.0,
            button: MouseButton::Left,
        }));
        assert!(pumps_page_history(&ShellToRenderer::HumanKeyInput {
            key: "Enter".into(),
            modifiers: 0,
        }));
        assert!(!pumps_page_history(&ShellToRenderer::HumanScroll {
            x: 0.0,
            y: 0.0,
            delta_x: 0.0,
            delta_y: 1.0,
        }));
        assert!(!pumps_page_history(&ShellToRenderer::Shutdown));
    }

    #[test]
    fn takeover_click_inside_viewport_forwards_mapped_coordinates() {
        let msg = forward_viewport_input(
            true,
            false,
            VIEWPORT,
            ViewportInput::Click {
                x: 120.0,
                y: 140.0,
                button: MouseButton::Left,
            },
        );
        match msg {
            Some(ShellToRenderer::HumanPointerClick { x, y, button }) => {
                assert_eq!((x, y), (120.0, 100.0), "coords must map to viewport space");
                assert_eq!(button, MouseButton::Left);
            }
            other => panic!(
                "Take Over click inside viewport must forward as HumanPointerClick, got {other:?}"
            ),
        }
    }

    #[test]
    fn takeover_key_input_forwards_to_renderer() {
        let msg = forward_viewport_input(
            true,
            false,
            VIEWPORT,
            ViewportInput::Key {
                key: "a".to_string(),
                modifiers: 0,
            },
        );
        match msg {
            Some(ShellToRenderer::HumanKeyInput { key, modifiers }) => {
                assert_eq!(key, "a");
                assert_eq!(modifiers, 0);
            }
            other => panic!("Take Over typing must forward as HumanKeyInput, got {other:?}"),
        }
    }

    #[test]
    fn takeover_wheel_input_forwards_scroll() {
        let msg = forward_viewport_input(
            true,
            false,
            VIEWPORT,
            ViewportInput::Scroll {
                x: 120.0,
                y: 140.0,
                delta_x: 0.0,
                delta_y: 120.0,
            },
        );
        match msg {
            Some(ShellToRenderer::HumanScroll {
                x,
                y,
                delta_x,
                delta_y,
            }) => {
                assert_eq!((x, y, delta_x, delta_y), (120.0, 100.0, 0.0, 120.0));
            }
            other => panic!("Take Over wheel must forward as HumanScroll, got {other:?}"),
        }
    }

    #[test]
    fn panel_consumed_input_never_forwards() {
        // Panel isolation: egui-consumed input (typing in the goal
        // box, clicking panel buttons) must not reach the page
        // even during Take Over.
        for input in [
            ViewportInput::Click {
                x: 120.0,
                y: 140.0,
                button: MouseButton::Left,
            },
            ViewportInput::Key {
                key: "a".to_string(),
                modifiers: 0,
            },
            ViewportInput::Scroll {
                x: 120.0,
                y: 140.0,
                delta_x: 0.0,
                delta_y: 120.0,
            },
        ] {
            assert!(
                forward_viewport_input(true, true, VIEWPORT, input).is_none(),
                "egui-consumed panel input must stay isolated"
            );
        }
    }

    #[test]
    fn agent_controlled_input_never_forwards() {
        // While the agent runs, a viewport click only triggers
        // Take Over; the click itself must not reach the page.
        assert!(
            forward_viewport_input(
                false,
                false,
                VIEWPORT,
                ViewportInput::Click {
                    x: 120.0,
                    y: 140.0,
                    button: MouseButton::Left,
                },
            )
            .is_none(),
            "click during agent control must not forward"
        );
    }

    #[test]
    fn click_outside_viewport_never_forwards() {
        assert!(
            forward_viewport_input(
                true,
                false,
                VIEWPORT,
                ViewportInput::Click {
                    x: 1000.0,
                    y: 140.0,
                    button: MouseButton::Left,
                },
            )
            .is_none(),
            "click in the panel area must not forward"
        );
    }
}
