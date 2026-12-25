//! Desktop modal dialog for inspecting a session's background work (ACP V2):
//! - Background shells: full output tail + Copy output + Stop / Dismiss
//! - Subagents: read-only mirrored child transcript (user prompts, assistant
//!   replies, collapsible thoughts & tool cards) + Stop / Dismiss
//! - Workflow runs: run metadata + jump into the Workflows run inspector +
//!   Stop / Dismiss
//!
//! Stop and Dismiss live exclusively inside this detail view so background
//! list rows cannot be accidentally stopped or dismissed from the sidebar.

use std::collections::HashSet;

use gpui::prelude::FluentBuilder as _;
use gpui_kit::assets::IconName as KitIconName;
use gpui_kit::component;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{Icon, IconName, Sizable as _};
use gpui_kit::*;
use protocol::background::{BackgroundTask, TaskPhase, TaskStatus};
use protocol::chat::{ChatMessage, ChatPart, ChatRole, ToolCallPart};
use rust_i18n::t;

use crate::i18n::fill;
use crate::runtime::{ProtocolRuntime, UiCommand};
use crate::ui_prefs::ui_text;
use crate::ui_tokens::{danger_text, faint, hover_bg, success_text, warning_text, wash};
use crate::workbench::{render_collapse_footer, Workbench};

/// Shared presentation metadata for a background task row and its detail dialog:
/// `(kind_label, icon, title, state_label)`.
pub(crate) fn task_display_meta(
    task: &BackgroundTask,
) -> (SharedString, KitIconName, SharedString, String) {
    let (kind_label, icon, state): (SharedString, KitIconName, String) = match task {
        BackgroundTask::Terminal(t) => {
            let state = match t.status {
                TaskStatus::Running => t!("chat.activityRunning").into_owned(),
                TaskStatus::Failed => match t.exit_code {
                    Some(code) => fill(&t!("chat.backgroundExit"), &[("code", &code.to_string())]),
                    None => t!("chat.backgroundFailed").into_owned(),
                },
                TaskStatus::Cancelled => t!("chat.backgroundStopped").into_owned(),
                TaskStatus::Completed => match t.exit_code {
                    Some(0) | None => t!("chat.backgroundDone").into_owned(),
                    Some(code) => fill(&t!("chat.backgroundExit"), &[("code", &code.to_string())]),
                },
            };
            (
                t!("chat.backgroundShell").into_owned().into(),
                KitIconName::Terminal,
                state,
            )
        }
        BackgroundTask::Subagent(sub) => {
            let state = match (&sub.stop_reason, sub.state) {
                (Some(reason), _) => match reason.as_str() {
                    "error" => t!("chat.backgroundFailed").into_owned(),
                    "cancelled" => t!("chat.backgroundStopped").into_owned(),
                    _ => t!("chat.backgroundDone").into_owned(),
                },
                (None, TaskPhase::Idle) => t!("chat.subagentIdle").into_owned(),
                (None, TaskPhase::Running) => t!("chat.activityRunning").into_owned(),
            };
            (
                t!("chat.backgroundSubagent").into_owned().into(),
                KitIconName::Bot,
                state,
            )
        }
        BackgroundTask::Workflow(run) => {
            let state = match run.status {
                TaskStatus::Running => t!("chat.activityRunning").into_owned(),
                TaskStatus::Failed => t!("chat.backgroundFailed").into_owned(),
                TaskStatus::Cancelled => t!("chat.backgroundStopped").into_owned(),
                TaskStatus::Completed => t!("chat.backgroundDone").into_owned(),
            };
            (
                t!("chat.backgroundWorkflow").into_owned().into(),
                KitIconName::Workflow,
                state,
            )
        }
    };
    let title: SharedString = match task.title() {
        "" => match task {
            BackgroundTask::Terminal(t) => t.terminal_id.clone(),
            BackgroundTask::Workflow(w) => w.tool_call_id.clone(),
            BackgroundTask::Subagent(sub) => sub.session_id.clone(),
        },
        other => other.to_owned(),
    }
    .into();
    (kind_label, icon, title, state)
}

fn render_child_tool_card(
    msg_id: &str,
    part_index: usize,
    tc: &ToolCallPart,
    expanded: bool,
    wb: &WeakEntity<Workbench>,
    theme: &component::Theme,
) -> AnyElement {
    let is_running = matches!(tc.status.as_str(), "in_progress" | "pending" | "running");
    let is_failed = matches!(tc.status.as_str(), "failed" | "error" | "cancelled");
    let body_text: Option<&str> = if !tc.detail.trim().is_empty() {
        Some(tc.detail.as_str())
    } else if let Some(raw) = tc.raw_input.as_deref().filter(|s| !s.trim().is_empty()) {
        Some(raw)
    } else if is_running {
        tc.partial_input.as_deref().filter(|s| !s.trim().is_empty())
    } else {
        None
    };
    let expandable = body_text.is_some();

    let status_icon: AnyElement = if is_running {
        Spinner::new().xsmall().into_any_element()
    } else if is_failed {
        Icon::new(IconName::CircleX)
            .xsmall()
            .text_color(danger_text())
            .into_any_element()
    } else {
        Icon::new(IconName::CircleCheck)
            .xsmall()
            .text_color(success_text())
            .into_any_element()
    };

    let mut header = div()
        .id(SharedString::from(format!(
            "bg-tool-{msg_id}-{part_index}"
        )))
        .test_support()
        .flex()
        .items_center()
        .gap_2()
        .px_2p5()
        .py_1p5()
        .min_w_0()
        .when(expandable, |this| {
            let wb = wb.clone();
            let key = (msg_id.to_owned(), part_index);
            this.cursor_pointer()
                .hover(|s| s.bg(hover_bg()))
                .on_click(move |_, _, cx| {
                    let _ = wb.update(cx, |this, cx| {
                        this.toggle_background_detail_part(key.clone(), cx);
                    });
                })
        })
        .child(div().flex_none().child(status_icon))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_size(ui_text(12.))
                .font_family(theme.mono_font_family.clone())
                .text_color(theme.foreground)
                .child(tc.tool_name.clone()),
        );
    if expandable {
        header = header.child(
            Icon::new(if expanded {
                IconName::ChevronDown
            } else {
                IconName::ChevronRight
            })
            .xsmall()
            .flex_none()
            .text_color(faint(theme)),
        );
    }

    let mut card = div()
        .flex()
        .flex_col()
        .min_w_0()
        .rounded_md()
        .border_1()
        .border_color(theme.border)
        .bg(theme.secondary)
        .overflow_hidden()
        .child(header);
    if expanded {
        if let Some(text) = body_text {
            let wb_footer = wb.clone();
            let key_footer = (msg_id.to_owned(), part_index);
            card = card
                .child(
                    div()
                        .border_t_1()
                        .border_color(theme.border)
                        .max_h(px(220.))
                        // A scroll state per card: the wrapper keys its handle
                        // on its id, and the default id is this call site —
                        // without one every card body shares a scroll position.
                        .overflow_y_scrollbar()
                        .id(SharedString::from(format!(
                            "bg-tool-body-scroll-{msg_id}-{part_index}"
                        )))
                        .child(
                            div()
                                .id(SharedString::from(format!(
                                    "bg-tool-body-{msg_id}-{part_index}"
                                )))
                                .test_support()
                                .px_2p5()
                                .py_2()
                                .font_family(theme.mono_font_family.clone())
                                .text_size(ui_text(12.))
                                .line_height(relative(1.4))
                                .text_color(theme.muted_foreground)
                                .child(text.to_owned()),
                        ),
                )
                .child(render_collapse_footer(
                    SharedString::from(format!("bg-tool-collapse-{msg_id}-{part_index}")),
                    theme,
                    move |_window, cx| {
                        let _ = wb_footer.update(cx, |this, cx| {
                            this.toggle_background_detail_part(key_footer.clone(), cx);
                        });
                    },
                ));
        }
    }
    card.into_any_element()
}

fn render_child_message(
    msg: &ChatMessage,
    expanded_parts: &HashSet<(String, usize)>,
    wb: &WeakEntity<Workbench>,
    theme: &component::Theme,
) -> Option<AnyElement> {
    if msg.role == ChatRole::User {
        let text: String = msg
            .parts
            .iter()
            .filter_map(|p| match p {
                ChatPart::Text { text } if !text.is_empty() => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        if text.is_empty() {
            return None;
        }
        return Some(
            div()
                .flex()
                .justify_end()
                .min_w_0()
                .child(
                    div()
                        .max_w(px(540.))
                        .px_3()
                        .py_2()
                        .rounded_lg()
                        .bg(theme.secondary)
                        .border_1()
                        .border_color(theme.border)
                        .text_size(ui_text(13.))
                        .line_height(relative(1.45))
                        .text_color(theme.foreground)
                        .child(text),
                )
                .into_any_element(),
        );
    }

    let mut column = div().flex().flex_col().gap_2().min_w_0();
    let mut any = false;
    for (part_index, part) in msg.parts.iter().enumerate() {
        match part {
            ChatPart::Text { text } if !text.is_empty() => {
                any = true;
                column = column.child(
                    div()
                        .min_w_0()
                        .text_size(ui_text(13.))
                        .line_height(relative(1.5))
                        .text_color(theme.foreground)
                        .child(text.clone()),
                );
            }
            ChatPart::Thought { text } if !text.is_empty() => {
                any = true;
                let key = (msg.id.clone(), part_index);
                let open = expanded_parts.contains(&key);
                let wb_toggle = wb.clone();
                let mut card = div()
                    .flex()
                    .flex_col()
                    .min_w_0()
                    .rounded_md()
                    .bg(theme.secondary)
                    .overflow_hidden()
                    .child(
                        div()
                            .id(SharedString::from(format!(
                                "bg-thought-{}-{part_index}",
                                msg.id
                            )))
                            .test_support()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .px_2p5()
                            .py_1p5()
                            .cursor_pointer()
                            .hover(|s| s.bg(hover_bg()))
                            .on_click(move |_, _, cx| {
                                let _ = wb_toggle.update(cx, |this, cx| {
                                    this.toggle_background_detail_part(key.clone(), cx);
                                });
                            })
                            .child(
                                div()
                                    .flex_1()
                                    .text_size(ui_text(12.))
                                    .text_color(theme.muted_foreground)
                                    .child(t!("chat.thought").into_owned()),
                            )
                            .child(
                                Icon::new(if open {
                                    IconName::ChevronDown
                                } else {
                                    IconName::ChevronRight
                                })
                                .xsmall()
                                .flex_none()
                                .text_color(faint(theme)),
                            ),
                    );
                if open {
                    let wb_footer = wb.clone();
                    let key_footer = (msg.id.clone(), part_index);
                    card = card
                        .child(
                            div()
                                .id(SharedString::from(format!(
                                    "bg-thought-body-{}-{part_index}",
                                    msg.id
                                )))
                                .test_support()
                                .px_2p5()
                                .pb_2()
                                .text_size(ui_text(12.))
                                .line_height(relative(1.45))
                                .text_color(theme.muted_foreground)
                                .child(text.clone()),
                        )
                        .child(render_collapse_footer(
                            SharedString::from(format!(
                                "bg-thought-collapse-{}-{part_index}",
                                msg.id
                            )),
                            theme,
                            move |_window, cx| {
                                let _ = wb_footer.update(cx, |this, cx| {
                                    this.toggle_background_detail_part(key_footer.clone(), cx);
                                });
                            },
                        ));
                }
                column = column.child(card);
            }
            ChatPart::ToolCall(tc) => {
                any = true;
                let expanded = expanded_parts.contains(&(msg.id.clone(), part_index));
                column = column.child(render_child_tool_card(
                    &msg.id,
                    part_index,
                    tc,
                    expanded,
                    wb,
                    theme,
                ));
            }
            ChatPart::Compaction(c) => {
                any = true;
                let mut label = c.status.clone();
                if let Some(err) = c.error.as_deref().filter(|s| !s.trim().is_empty()) {
                    label.push_str(" · ");
                    label.push_str(err);
                }
                column = column.child(
                    div()
                        .px_2p5()
                        .py_1()
                        .rounded_md()
                        .bg(theme.secondary)
                        .text_size(ui_text(10.))
                        .text_color(theme.muted_foreground)
                        .child(label),
                );
            }
            _ => {}
        }
    }
    any.then(|| column.into_any_element())
}

/// How close to the bottom counts as "at the bottom" — absorbs sub-pixel
/// rounding between the clamped offset and the reported max offset.
const FOLLOW_MARGIN: Pixels = px(2.);

/// Whether `handle` currently sits at (or within `FOLLOW_MARGIN` of) its
/// bottom. GPUI offsets are negative below the origin (`-max_offset` at the
/// end), so compare magnitudes.
pub(crate) fn is_at_bottom(handle: &gpui::ScrollHandle) -> bool {
    let max = handle.max_offset().y;
    if max <= Pixels::ZERO {
        return true;
    }
    (-handle.offset().y) >= max - FOLLOW_MARGIN
}

/// Centered modal dialog showing full details and Stop/Dismiss controls for a
/// single background task.
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_background_detail_dialog(
    task: &BackgroundTask,
    child_messages: &[ChatMessage],
    instance_id: Option<&str>,
    session_id: Option<&str>,
    expanded_parts: &HashSet<(String, usize)>,
    scroll: &gpui::ScrollHandle,
    runtime: &ProtocolRuntime,
    wb: &WeakEntity<Workbench>,
    theme: &component::Theme,
) -> AnyElement {
    let live = task.is_live();
    let (kind_label, icon, title, state) = task_display_meta(task);

    // Follow the tail while the live task's body sits at the bottom. The
    // offset and max offset read here are the last layout's consistent pair:
    // scrolling up — wheel, scrollbar drag or a track click — moves off the
    // bottom and stops the pin, and reaching the bottom again resumes it.
    // `scroll_to_bottom` is a one-shot flag consumed by the next layout, so
    // asking for it every frame keeps the newest output in view as it grows.
    if live && is_at_bottom(scroll) {
        scroll.scroll_to_bottom();
    }

    let wb_backdrop = wb.clone();
    let wb_close_x = wb.clone();
    let wb_close_btn = wb.clone();

    let header = div()
        .flex()
        .items_center()
        .gap_2()
        .pb_2p5()
        .border_b_1()
        .border_color(theme.border)
        .min_w_0()
        .child(
            Icon::new(icon)
                .small()
                .flex_none()
                .text_color(if live {
                    theme.accent
                } else {
                    theme.muted_foreground
                }),
        )
        .child(
            div()
                .flex_none()
                .px_1p5()
                .py_0p5()
                .rounded_sm()
                .bg(theme.secondary)
                .text_size(ui_text(10.))
                .text_color(theme.muted_foreground)
                .child(kind_label),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_size(ui_text(14.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.foreground)
                .child(title.clone()),
        )
        .child(
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap_1p5()
                .when(live, |this| this.child(Spinner::new().xsmall()))
                .child(
                    div()
                        .text_size(ui_text(10.))
                        .text_color(theme.muted_foreground)
                        .child(state.clone()),
                ),
        )
        .child(
            Button::new("background-detail-close-x")
                .ghost()
                .xsmall()
                .icon(KitIconName::X)
                .tooltip(t!("common.close"))
                .on_click(move |_, _, cx| {
                    let _ = wb_close_x.update(cx, |this, cx| this.close_background_detail(cx));
                }),
        );

    let mut body = div()
        .id("background-detail-body")
        .test_support()
        .flex_1()
        .min_h_0()
        .track_scroll(scroll)
        .overflow_y_scroll()
        .py_3()
        .flex()
        .flex_col()
        .gap_2p5();

    match task {
        BackgroundTask::Terminal(terminal) => {
            if terminal.output.is_empty() {
                body = body.child(
                    div()
                        .id("background-detail-empty")
                        .test_support()
                        .py_6()
                        .text_size(ui_text(12.))
                        .text_color(theme.muted_foreground)
                        .child(t!("chat.backgroundNoOutput").into_owned()),
                );
            } else {
                body = body.child(
                    div()
                        .id("background-detail-output")
                        .test_support()
                        .w_full()
                        .p_3()
                        .rounded_md()
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.secondary)
                        .font_family(theme.mono_font_family.clone())
                        .text_size(ui_text(12.))
                        .line_height(relative(1.45))
                        .text_color(theme.foreground)
                        .child(terminal.output.clone()),
                );
            }
        }
        BackgroundTask::Subagent(sub) => {
            if let Some(err) = sub.error.as_deref().filter(|e| !e.trim().is_empty()) {
                body = body.child(
                    div()
                        .id("background-detail-error")
                        .test_support()
                        .px_3()
                        .py_2()
                        .rounded_md()
                        .border_1()
                        .border_color(warning_text().opacity(0.35))
                        .bg(wash(warning_text()))
                        .text_size(ui_text(12.))
                        .text_color(warning_text())
                        .child(err.to_owned()),
                );
            }
            let rendered: Vec<AnyElement> = child_messages
                .iter()
                .filter_map(|m| render_child_message(m, expanded_parts, wb, theme))
                .collect();
            if rendered.is_empty() {
                body = body.child(
                    div()
                        .id("background-detail-empty")
                        .test_support()
                        .py_6()
                        .text_size(ui_text(12.))
                        .text_color(theme.muted_foreground)
                        .child(t!("chat.subagentEmpty").into_owned()),
                );
            } else {
                let mut transcript = div()
                    .id("background-detail-transcript")
                    .test_support()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .min_w_0();
                for row in rendered {
                    transcript = transcript.child(row);
                }
                body = body.child(transcript);
            }
        }
        BackgroundTask::Workflow(wf) => {
            let mut info = div()
                .id("background-detail-workflow")
                .test_support()
                .flex()
                .flex_col()
                .gap_2()
                .p_3()
                .rounded_md()
                .border_1()
                .border_color(theme.border)
                .bg(theme.secondary);
            if let Some(run_id) = wf.task_id.as_deref() {
                info = info.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .text_size(ui_text(12.))
                        .child(
                            div()
                                .text_color(theme.muted_foreground)
                                .child("Run ID"),
                        )
                        .child(
                            div()
                                .font_family(theme.mono_font_family.clone())
                                .text_color(theme.foreground)
                                .child(run_id.to_owned()),
                        ),
                );
            }
            info = info.child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_size(ui_text(12.))
                    .child(
                        div()
                            .text_color(theme.muted_foreground)
                            .child("Tool Call"),
                    )
                    .child(
                        div()
                            .font_family(theme.mono_font_family.clone())
                            .text_color(theme.foreground)
                            .child(wf.tool_call_id.clone()),
                    ),
            );
            body = body.child(info);
        }
    }

    let mut left_actions = div().flex().items_center().gap_2();
    match task {
        BackgroundTask::Terminal(terminal) if !terminal.output.is_empty() => {
            let output = terminal.output.clone();
            left_actions = left_actions.child(
                Button::new("background-detail-copy-output")
                    .ghost()
                    .small()
                    .icon(KitIconName::Copy)
                    .label(t!("chat.copyOutput").into_owned())
                    .on_click(move |_, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(output.clone()));
                    }),
            );
        }
        BackgroundTask::Workflow(wf) => {
            if let (Some(run_id), Some(inst), Some(sid)) =
                (wf.task_id.clone(), instance_id, session_id)
            {
                let inst = inst.to_owned();
                let sid = sid.to_owned();
                let run_name = title.to_string();
                let wb_open = wb.clone();
                left_actions = left_actions.child(
                    Button::new("background-detail-open-workflow")
                        .secondary()
                        .small()
                        .icon(KitIconName::ExternalLink)
                        .label(t!("zconfig.workflowRunDetail").into_owned())
                        .on_click(move |_, _, cx| {
                            let _ = wb_open.update(cx, |this, cx| {
                                this.open_workflow_run_from_background(
                                    inst.clone(),
                                    sid.clone(),
                                    run_id.clone(),
                                    run_name.clone(),
                                    cx,
                                );
                            });
                        }),
                );
            }
        }
        _ => {}
    }

    let mut right_actions = div().flex().items_center().gap_2();
    right_actions = right_actions.child(
        Button::new("background-detail-close")
            .secondary()
            .small()
            .label(t!("common.close").into_owned())
            .on_click(move |_, _, cx| {
                let _ = wb_close_btn.update(cx, |this, cx| this.close_background_detail(cx));
            }),
    );

    if task.cancellable() {
        let stop_task = task.clone();
        let runtime = runtime.clone();
        right_actions = right_actions.child(
            Button::new("background-detail-stop")
                .danger()
                .small()
                .label(t!("chat.backgroundStop").into_owned())
                .on_click(move |_, _, _| {
                    runtime.send(UiCommand::CancelBackground {
                        task: stop_task.clone(),
                    });
                }),
        );
    } else if !live {
        let dismiss_task = task.clone();
        let runtime = runtime.clone();
        let wb_dismiss = wb.clone();
        right_actions = right_actions.child(
            Button::new("background-detail-dismiss")
                .secondary()
                .small()
                .label(t!("chat.backgroundDismiss").into_owned())
                .on_click(move |_, _, cx| {
                    runtime.send(UiCommand::DismissBackground {
                        task: dismiss_task.clone(),
                    });
                    let _ = wb_dismiss.update(cx, |this, cx| this.close_background_detail(cx));
                }),
        );
    }

    let footer = div()
        .flex()
        .items_center()
        .justify_between()
        .gap_2()
        .pt_2p5()
        .border_t_1()
        .border_color(theme.border)
        .child(left_actions)
        .child(right_actions);

    let card = div()
        .id("background-detail-card")
        .test_support()
        .flex()
        .flex_col()
        .w_full()
        .max_w(px(720.))
        .max_h(px(640.))
        .p_4()
        .rounded_lg()
        .border_1()
        .border_color(theme.border)
        .bg(theme.title_bar)
        .on_click(|_, _, cx| cx.stop_propagation())
        .child(header)
        .child(
            div()
                .relative()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .child(body)
                .vertical_scrollbar(scroll),
        )
        .child(footer);

    div()
        .id("background-detail-dialog")
        .test_support()
        .absolute()
        .inset_0()
        .flex()
        .items_center()
        .justify_center()
        .p_6()
        .bg(theme.background.opacity(0.65))
        .occlude()
        .on_click(move |_, _, cx| {
            let _ = wb_backdrop.update(cx, |this, cx| this.close_background_detail(cx));
        })
        .child(card)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::is_at_bottom;
    use gpui_kit::ScrollHandle;

    #[test]
    fn at_bottom_treats_an_unmeasured_body_as_bottom() {
        // A fresh handle reads offset 0 and max 0: nothing overflows yet, so
        // a live task starts pinned to the tail and a finished one stays at
        // the top.
        assert!(is_at_bottom(&ScrollHandle::new()));
    }

    /// Drives the same predicate the dialog uses against a real layout, so
    /// `max_offset` is the measured extent rather than the unmeasured zero.
    #[gpui_kit::test]
    fn at_bottom_tracks_the_layout_extent(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::{
            div, point, px, AppContext as _, InteractiveElement as _, ParentElement as _,
            ScrollHandle, StatefulInteractiveElement as _, Styled as _, Window,
        };

        struct Probe {
            handle: ScrollHandle,
        }
        impl gpui_kit::Render for Probe {
            fn render(
                &mut self,
                _: &mut Window,
                _: &mut gpui_kit::Context<Self>,
            ) -> impl gpui_kit::IntoElement {
                div().size(px(100.)).child(
                    div()
                        .id("probe-body")
                        .size_full()
                        .track_scroll(&self.handle)
                        .overflow_y_scroll()
                        .child(div().h(px(400.))),
                )
            }
        }

        cx.update(gpui_kit::init);
        let handle = ScrollHandle::new();
        let handle_for_view = handle.clone();
        let built = std::rc::Rc::new(std::cell::RefCell::new(None));
        let built_for_window = built.clone();
        let opened = cx.open_window(
            gpui_kit::Size {
                width: px(200.),
                height: px(200.),
            },
            move |window, cx| {
                let view = cx.new(|_| Probe {
                    handle: handle_for_view,
                });
                *built_for_window.borrow_mut() = Some(view.clone());
                gpui_kit::base::Root::new(view, window, cx)
            },
        );
        let _view = built.borrow_mut().take().expect("open probe window");

        cx.update_window(opened.into(), |_, window, cx| {
            window.draw(cx).clear(cx);
            let max = handle.max_offset().y;
            assert!(max > px(0.), "the probe body must overflow");
            assert!(
                !is_at_bottom(&handle),
                "a laid-out body at offset 0 sits at the top, not the bottom"
            );
            handle.set_offset(point(px(0.), -(max * 0.5)));
            assert!(!is_at_bottom(&handle), "a midpoint is not the bottom");
            handle.set_offset(point(px(0.), -max));
            assert!(is_at_bottom(&handle), "-max is the bottom");
            handle.set_offset(point(px(0.), -max + px(1.)));
            assert!(is_at_bottom(&handle), "within the margin still counts");
        })
        .unwrap();
    }
}
