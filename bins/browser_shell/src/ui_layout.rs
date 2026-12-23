use crate::panel_state::{
    format_risk_reason, CardBadge, PanelPhase, PanelUiAction, TabSidePanelState,
};
use egui::{
    Color32, Context, Frame, RichText, Rounding, ScrollArea, SidePanel, TopBottomPanel, Vec2,
};
use std::time::Duration;

const SIDE_PANEL_WIDTH: f32 = 360.0;
const MODAL_ARM_DELAY: Duration = Duration::from_millis(350);

pub struct LayoutOutput {
    pub viewport_rect: egui::Rect,
    pub actions: Vec<PanelUiAction>,
}

pub fn build_shell_ui(ctx: &Context, state: &mut TabSidePanelState) -> LayoutOutput {
    let mut actions = Vec::new();

    SidePanel::right("ai_subagent_panel")
        .resizable(true)
        .default_width(SIDE_PANEL_WIDTH)
        .min_width(300.0)
        .max_width(520.0)
        .show(ctx, |ui| {
            draw_handoff_bar(ui, state, &mut actions);
            ui.separator();

            ScrollArea::vertical()
                .auto_shrink([false, false])
                .stick_to_bottom(true)
                .show(ui, |ui| {
                    if state.cards.is_empty() {
                        ui.centered_and_justified(|ui| {
                            ui.label(
                                RichText::new("No active browser subagent on this tab.")
                                    .color(Color32::from_gray(140)),
                            );
                        });
                    } else {
                        for card in &state.cards {
                            draw_progress_card(ui, card);
                            ui.add_space(6.0);
                        }
                    }
                });
        });

    if state.shows_agent_control_ring() || matches!(state.phase, PanelPhase::UserTakenOver { .. }) {
        TopBottomPanel::top("handoff_viewport_strip").show(ctx, |ui| {
            ui.horizontal(|ui| match &state.phase {
                PanelPhase::Running {
                    current_step,
                    vision_active,
                    ..
                } => {
                    let mode = if *vision_active {
                        "Vision + DOM"
                    } else {
                        "Semantic DOM"
                    };
                    ui.label(
                        RichText::new(format!(
                            "AI Subagent controlling tab • Step {current_step} ({mode})"
                        ))
                        .strong()
                        .color(Color32::from_rgb(80, 170, 255)),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("Take Over").clicked() {
                            actions.push(PanelUiAction::TakeOver);
                        }
                    });
                }
                PanelPhase::UserTakenOver { reason, .. } => {
                    ui.label(
                        RichText::new(format!("You have control ({reason})"))
                            .strong()
                            .color(Color32::from_rgb(245, 190, 65)),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("Resume Agent").clicked() {
                            actions.push(PanelUiAction::Resume);
                        }
                    });
                }
                PanelPhase::WaitingForApproval { .. } => {
                    ui.label(
                        RichText::new("Paused • Waiting for PolicyEngine approval")
                            .strong()
                            .color(Color32::from_rgb(255, 120, 90)),
                    );
                }
                _ => {}
            });
        });
    }

    if let PanelPhase::WaitingForApproval { pending_modal, .. } = &state.phase {
        draw_approval_modal(ctx, pending_modal, &mut actions);
    }

    let viewport_rect = ctx.available_rect();
    LayoutOutput {
        viewport_rect,
        actions,
    }
}

fn draw_task_prompt(
    ui: &mut egui::Ui,
    state: &mut TabSidePanelState,
    actions: &mut Vec<PanelUiAction>,
) {
    ui.add_space(6.0);
    ui.label(
        RichText::new("New task")
            .small()
            .color(Color32::from_gray(190)),
    );
    ui.text_edit_singleline(&mut state.goal_input)
        .on_hover_text("What should the subagent do on this tab?");
    ui.text_edit_singleline(&mut state.url_input)
        .on_hover_text("Optional starting URL (leave empty to use the current tab)");
    ui.add_space(4.0);
    let goal_ready = !state.goal_input.trim().is_empty();
    ui.add_enabled_ui(goal_ready, |ui| {
        if ui.button("Run Subagent").clicked() {
            let goal = state.goal_input.trim().to_string();
            let url = state.url_input.trim().to_string();
            actions.push(PanelUiAction::StartTask {
                goal,
                start_url: if url.is_empty() { None } else { Some(url) },
            });
        }
    });
}

fn draw_handoff_bar(
    ui: &mut egui::Ui,
    state: &mut TabSidePanelState,
    actions: &mut Vec<PanelUiAction>,
) {
    Frame::none()
        .fill(Color32::from_rgb(28, 30, 36))
        .rounding(Rounding::same(8.0))
        .inner_margin(10.0)
        .show(ui, |ui| {
            if let PanelPhase::StartupFailed { reason } = &state.phase {
                ui.label(
                    RichText::new("Renderer failed to start")
                        .strong()
                        .color(Color32::from_rgb(240, 85, 85)),
                );
                ui.label(RichText::new(reason).small());
                ui.label(RichText::new("Fix the startup issue, then restart A Browser.").small());
                return;
            }
            if matches!(state.phase, PanelPhase::Idle) {
                ui.label(
                    RichText::new(format!("Tab {} • Browser Subagent • Idle", state.tab_id.0))
                        .strong(),
                );
                draw_task_prompt(ui, state, actions);
                return;
            }
            if let PanelPhase::Running {
                goal, current_step, ..
            } = &state.phase
            {
                ui.label(RichText::new(format!("Running • Step {current_step}")).strong());
                ui.label(RichText::new(goal).small().color(Color32::from_gray(190)));
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.button("Take Over Tab").clicked() {
                        actions.push(PanelUiAction::TakeOver);
                    }
                    if ui.button("Stop").clicked() {
                        actions.push(PanelUiAction::CancelTask);
                    }
                });
                return;
            }
            if let PanelPhase::UserTakenOver {
                goal,
                reason,
                since,
                ..
            } = &state.phase
            {
                ui.label(
                    RichText::new("Human Takeover Active")
                        .strong()
                        .color(Color32::from_rgb(245, 190, 65)),
                );
                ui.label(
                    RichText::new(format!(
                        "{goal} ({reason}) • {}s",
                        since.elapsed().as_secs()
                    ))
                    .small(),
                );
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.button("Resume Subagent").clicked() {
                        actions.push(PanelUiAction::Resume);
                    }
                    if ui.button("Cancel Task").clicked() {
                        actions.push(PanelUiAction::CancelTask);
                    }
                });
                return;
            }
            if matches!(state.phase, PanelPhase::WaitingForApproval { .. }) {
                let goal = match &state.phase {
                    PanelPhase::WaitingForApproval { goal, .. } => goal.clone(),
                    _ => unreachable!(),
                };
                ui.label(
                    RichText::new("Approval Required")
                        .strong()
                        .color(Color32::from_rgb(255, 120, 90)),
                );
                ui.label(RichText::new(goal).small());
                return;
            }
            if let PanelPhase::Finished { status, artifact } = &state.phase {
                let status = *status;
                let summary = artifact.as_ref().map(|a| a.summary.clone());
                ui.horizontal(|ui| {
                    ui.label(RichText::new(format!("Finished • {status:?}")).strong());
                    if ui.button("Clear").clicked() {
                        actions.push(PanelUiAction::DismissFinished);
                    }
                });
                if let Some(summary) = summary {
                    if !summary.is_empty() {
                        ui.label(
                            RichText::new(summary)
                                .small()
                                .color(Color32::from_gray(190)),
                        );
                    }
                }
                draw_task_prompt(ui, state, actions);
            }
        });
}

fn draw_progress_card(ui: &mut egui::Ui, card: &crate::panel_state::ProgressCard) {
    let accent = match card.badge {
        CardBadge::Step => Color32::from_rgb(90, 165, 255),
        CardBadge::Vision => Color32::from_rgb(175, 120, 255),
        CardBadge::Approval => Color32::from_rgb(255, 145, 70),
        CardBadge::Takeover => Color32::from_rgb(245, 195, 65),
        CardBadge::Done => Color32::from_rgb(85, 200, 130),
        CardBadge::Error => Color32::from_rgb(240, 85, 85),
    };

    Frame::none()
        .fill(Color32::from_rgb(36, 39, 46))
        .stroke(egui::Stroke::new(1.0_f32, accent.linear_multiply(0.5)))
        .rounding(Rounding::same(6.0))
        .inner_margin(8.0)
        .show(ui, |ui| {
            ui.label(RichText::new(&card.title).strong().color(accent));
            if !card.detail.is_empty() {
                ui.label(
                    RichText::new(&card.detail)
                        .small()
                        .color(Color32::from_gray(205)),
                );
            }
        });
}

fn draw_approval_modal(
    ctx: &Context,
    pending: &crate::panel_state::PendingApprovalModal,
    actions: &mut Vec<PanelUiAction>,
) {
    let screen = ctx.screen_rect();
    egui::Area::new("policy_modal_scrim".into())
        .fixed_pos(screen.min)
        .order(egui::Order::Foreground)
        .show(ctx, |ui| {
            let (rect, _) = ui.allocate_exact_size(screen.size(), egui::Sense::click());
            ui.painter()
                .rect_filled(rect, 0.0, Color32::from_rgba_unmultiplied(10, 12, 16, 185));
        });

    let armed = pending.opened_at.elapsed() >= MODAL_ARM_DELAY;
    let can_approve = armed && !pending.epoch_invalidated;

    egui::Window::new("PolicyEngine Security Check")
        .collapsible(false)
        .resizable(false)
        .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
        .fixed_size(Vec2::new(440.0, 0.0))
        .order(egui::Order::Tooltip)
        .show(ctx, |ui| {
            let req = &pending.prompt.request;
            ui.label(RichText::new(&req.summary).strong().size(15.0));
            ui.add_space(6.0);
            ui.label(
                RichText::new(format!("Bound to DOM Epoch #{}", req.approval_key.epoch.0))
                    .small()
                    .color(Color32::from_gray(150)),
            );

            ui.separator();
            ui.label(RichText::new("Triggered guardrails:").strong());
            for reason in &req.reasons {
                ui.label(format!("• {}", format_risk_reason(reason)));
            }

            if pending.epoch_invalidated {
                ui.add_space(8.0);
                ui.label(
                    RichText::new(format!(
                        "BLOCKED (TOCTOU): Page changed to DOM Epoch #{} while this dialog was open. Reject and let the agent re-read the page.",
                        pending.latest_observed_epoch.0
                    ))
                    .strong()
                    .color(Color32::from_rgb(255, 95, 95)),
                );
            }

            ui.add_space(12.0);
            ui.horizontal(|ui| {
                if ui.button("Reject Action").clicked() {
                    actions.push(PanelUiAction::RejectModal);
                }
                ui.add_enabled_ui(can_approve, |ui| {
                    let label = if pending.epoch_invalidated {
                        "Stale Epoch (Disabled)"
                    } else if !armed {
                        "Approve..."
                    } else {
                        "Approve Once"
                    };
                    if ui.button(label).clicked() {
                        actions.push(PanelUiAction::ApproveModal);
                    }
                });
            });
        });

    if !armed {
        ctx.request_repaint_after(Duration::from_millis(50));
    }
}
