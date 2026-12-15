//! Per-turn file-change summary chip and desktop Change Detail / File Rewind
//! modal (V2 `_zcode_turn_summary` + `_zcode/rewind/file_changes|preview|apply`).

use std::collections::HashSet;

use gpui::prelude::FluentBuilder as _;
use gpui_kit::assets::IconName as KitIconName;
use gpui_kit::component;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::diff::DiffState;
use gpui_kit::component::{Disableable as _, Icon, IconName, Sizable as _};
use gpui_kit::*;
use protocol::chat::{TurnFileChanges, TurnRef};
use protocol::rewind::{ChangeFile, RewindPreview, RewindSafeAction};
use rust_i18n::t;

use crate::diff_view::DiffBlock;
use crate::i18n::{fill, t_count};
use crate::runtime::{
    ChangeDetailStatus, ChangeDetailView, ProtocolRuntime, RewindPreviewState, UiCommand,
};
use crate::ui_prefs::ui_text;
use crate::ui_tokens::{
    danger_text, faint, hover_bg, info_text, success_text, warning_text, wash,
};
use crate::workbench::{render_collapse_footer, sized_diff, Workbench};

/// One recorded hunk ready to render: its rows and the retained diff
/// component state (the Workbench builds and keeps these, see its
/// `change_diffs`).
pub(crate) type HunkDiffs = Vec<(DiffBlock, Entity<DiffState>)>;

/// Cap on one recorded hunk's height: past this the `Diff` list scrolls
/// itself (the bound the plain patch block it replaces had).
const HUNK_MAX_HEIGHT: f32 = 260.;

/// Returns true when a turn's file-change summary represents non-empty changes
/// worth showing a clickable chip for.
pub(crate) fn has_visible_turn_changes(fc: &TurnFileChanges) -> bool {
    fc.files.unwrap_or(0) > 0 || fc.additions.unwrap_or(0) > 0 || fc.deletions.unwrap_or(0) > 0
}

/// Compact desktop pill rendered under a user message when the turn it started
/// modified files. Clicking opens the Change Detail / File Rewind dialog.
pub(crate) fn render_turn_changes_chip(
    row_id: &str,
    session_id: String,
    fc: &TurnFileChanges,
    turn_ref: TurnRef,
    runtime: &ProtocolRuntime,
    theme: &component::Theme,
) -> AnyElement {
    let files = fc.files.unwrap_or(0);
    let additions = fc.additions.unwrap_or(0);
    let deletions = fc.deletions.unwrap_or(0);
    let reverted = fc.state.as_deref() == Some("reverted");
    let count_str = files.to_string();
    let label = fill(&t_count("chat.changedFiles", files), &[("n", &count_str)]);
    let runtime = runtime.clone();

    div()
        .id(SharedString::from(format!("turn-changes-{row_id}")))
        .test_support()
        .mt_1()
        .px_2p5()
        .py_1()
        .rounded_full()
        .border_1()
        .border_color(theme.border)
        .bg(theme.secondary.opacity(0.65))
        .hover(|s| s.bg(hover_bg()))
        .cursor_pointer()
        .flex()
        .items_center()
        .gap_1p5()
        .text_size(ui_text(12.))
        .text_color(theme.muted_foreground)
        .on_click(move |_, _, _| {
            runtime.send(UiCommand::OpenChangeDetail {
                session_id: session_id.clone(),
                turn_ref: turn_ref.clone(),
            });
        })
        .child(
            Icon::new(KitIconName::FilePen)
                .size_3()
                .text_color(info_text()),
        )
        .child(label)
        .when(additions > 0, |this| {
            this.child(
                div()
                    .text_color(success_text())
                    .font_weight(FontWeight::MEDIUM)
                    .child(format!("+{additions}")),
            )
        })
        .when(deletions > 0, |this| {
            this.child(
                div()
                    .text_color(danger_text())
                    .font_weight(FontWeight::MEDIUM)
                    .child(format!("−{deletions}")),
            )
        })
        .when(reverted, |this| {
            this.child(
                div()
                    .px_1p5()
                    .rounded_full()
                    .bg(wash(info_text()))
                    .text_color(info_text())
                    .text_size(ui_text(10.))
                    .child(t!("changes.reverted").into_owned()),
            )
        })
        .into_any_element()
}

fn reason_label(code: &str) -> String {
    match code {
        "checkpoint_missing" => t!("changes.reason.checkpoint_missing").into_owned(),
        "checkpoint_unreadable" => t!("changes.reason.checkpoint_unreadable").into_owned(),
        "external_modified" => t!("changes.reason.external_modified").into_owned(),
        "file_read_failed" => t!("changes.reason.file_read_failed").into_owned(),
        "unsupported_checkpoint" => t!("changes.reason.unsupported_checkpoint").into_owned(),
        _ => t!("changes.reasonUnknown").into_owned(),
    }
}

/// The recorded hunks of one changed file, one gpui-component `Diff` each
/// (line numbers as in the file, syntax highlight, selection and copy come
/// from the component; TS ChangeDetailSheet's `DiffBlock` per hunk,
/// header-less). No recorded lines reads as the empty notice.
fn render_hunk_diffs(
    index: usize,
    hunks: &[(DiffBlock, Entity<DiffState>)],
    theme: &component::Theme,
) -> AnyElement {
    if hunks.is_empty() {
        return div()
            .pt_1()
            .text_size(ui_text(12.))
            .text_color(faint(theme))
            .child(t!("changes.noPatches").into_owned())
            .into_any_element();
    }
    let mut body = div().pt_1().flex().flex_col().gap_1p5();
    for (hunk, (block, state)) in hunks.iter().enumerate() {
        body = body.child(
            div()
                .id(SharedString::from(format!("change-hunk-{index}-{hunk}")))
                .test_support()
                .min_w_0()
                .rounded_md()
                .border_1()
                .border_color(theme.border.opacity(0.6))
                .overflow_hidden()
                .child(sized_diff(state, block.lines.len(), HUNK_MAX_HEIGHT, theme)),
        );
    }
    body.into_any_element()
}

fn render_file_row(
    index: usize,
    file: &ChangeFile,
    expanded: bool,
    hunks: &[(DiffBlock, Entity<DiffState>)],
    wb: &WeakEntity<Workbench>,
    theme: &component::Theme,
) -> AnyElement {
    let path = file.path.clone();
    let writes_str = file.write_count.to_string();
    let mut meta = fill(
        &t_count("changes.writes", file.write_count),
        &[("n", &writes_str)],
    );
    if !file.tool_names.is_empty() {
        meta.push_str(" · ");
        meta.push_str(&file.tool_names.join(", "));
    }

    let header = div()
        .id(SharedString::from(format!("change-file-toggle-{index}")))
        .test_support()
        .flex()
        .items_center()
        .gap_2()
        .px_3()
        .py_2()
        .cursor_pointer()
        .hover(|s| s.bg(hover_bg()))
        .on_click({
            let wb = wb.clone();
            let path = path.clone();
            move |_, _, cx| {
                if let Some(wb) = wb.upgrade() {
                    wb.update(cx, |wb, cx| wb.toggle_change_file(path.clone(), cx));
                }
            }
        })
        .child(
            Icon::new(if expanded {
                IconName::ChevronDown
            } else {
                IconName::ChevronRight
            })
            .size_3p5()
            .text_color(faint(theme)),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .font_family(theme.mono_font_family.clone())
                .text_size(ui_text(12.))
                .text_color(theme.foreground)
                .child(file.path.clone()),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap_1p5()
                .flex_none()
                .font_family(theme.mono_font_family.clone())
                .text_size(ui_text(10.))
                .child(
                    div()
                        .text_color(success_text())
                        .child(format!("+{}", file.additions)),
                )
                .child(
                    div()
                        .text_color(danger_text())
                        .child(format!("−{}", file.deletions)),
                ),
        );

    div()
        .rounded_md()
        .border_1()
        .border_color(theme.border)
        .bg(theme.secondary.opacity(0.55))
        .overflow_hidden()
        .child(header)
        .when(expanded, |this| {
            let wb_footer = wb.clone();
            let path_footer = path.clone();
            this.child(
                div()
                    .px_3()
                    .pb_2p5()
                    .border_t_1()
                    .border_color(theme.border.opacity(0.5))
                    .child(
                        div()
                            .pt_1p5()
                            .text_size(ui_text(10.))
                            .text_color(faint(theme))
                            .child(meta),
                    )
                    .child(render_hunk_diffs(index, hunks, theme)),
            )
            .child(render_collapse_footer(
                SharedString::from(format!("change-file-collapse-{index}")),
                theme,
                move |_window, cx| {
                    if let Some(wb) = wb_footer.upgrade() {
                        wb.update(cx, |wb, cx| wb.toggle_change_file(path_footer.clone(), cx));
                    }
                },
            ))
        })
        .into_any_element()
}

fn render_preview_section(preview: &RewindPreview, theme: &component::Theme) -> AnyElement {
    let safe_n = preview.safe_files.len() as u64;
    let safe_str = safe_n.to_string();
    let safe_title = fill(&t_count("changes.safe", safe_n), &[("n", &safe_str)]);

    let mut section = div()
        .id("change-detail-preview")
        .test_support()
        .mt_3()
        .pt_3()
        .border_t_1()
        .border_color(theme.border)
        .flex()
        .flex_col()
        .gap_1p5()
        .child(
            div()
                .text_size(ui_text(10.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(faint(theme))
                .child(safe_title),
        );

    for f in &preview.safe_files {
        let action_label = match f.action {
            RewindSafeAction::Delete => t!("changes.actionDelete").into_owned(),
            RewindSafeAction::Restore => t!("changes.actionRestore").into_owned(),
        };
        let action_color = match f.action {
            RewindSafeAction::Delete => danger_text(),
            RewindSafeAction::Restore => info_text(),
        };
        section = section.child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .text_size(ui_text(12.))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .font_family(theme.mono_font_family.clone())
                        .text_color(theme.muted_foreground)
                        .child(f.path.clone()),
                )
                .child(
                    div()
                        .flex_none()
                        .px_1p5()
                        .py_0p5()
                        .rounded_sm()
                        .bg(wash(action_color))
                        .text_size(ui_text(10.))
                        .text_color(action_color)
                        .child(action_label),
                ),
        );
    }

    if !preview.unsafe_files.is_empty() {
        let unsafe_n = preview.unsafe_files.len() as u64;
        let unsafe_str = unsafe_n.to_string();
        let unsafe_title = fill(&t_count("changes.unsafe", unsafe_n), &[("n", &unsafe_str)]);
        section = section.child(
            div()
                .mt_1p5()
                .text_size(ui_text(10.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(warning_text())
                .child(unsafe_title),
        );
        for f in &preview.unsafe_files {
            let mut detail = reason_label(&f.reason);
            if let Some(msg) = f.message.as_deref() {
                detail.push_str(" · ");
                detail.push_str(msg);
            }
            section = section.child(
                div()
                    .flex()
                    .flex_col()
                    .text_size(ui_text(12.))
                    .child(
                        div()
                            .truncate()
                            .font_family(theme.mono_font_family.clone())
                            .text_color(theme.muted_foreground)
                            .child(f.path.clone()),
                    )
                    .child(
                        div()
                            .text_size(ui_text(10.))
                            .text_color(faint(theme))
                            .child(detail),
                    ),
            );
        }
    }

    if !preview.ignored_files.is_empty() {
        let ignored_n = preview.ignored_files.len() as u64;
        let ignored_str = ignored_n.to_string();
        let ignored_title = fill(
            &t_count("changes.ignored", ignored_n),
            &[("n", &ignored_str)],
        );
        section = section.child(
            div()
                .mt_1p5()
                .text_size(ui_text(10.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(faint(theme))
                .child(ignored_title),
        );
        for f in &preview.ignored_files {
            section = section.child(
                div()
                    .truncate()
                    .font_family(theme.mono_font_family.clone())
                    .text_size(ui_text(10.))
                    .text_color(faint(theme))
                    .child(f.path.clone()),
            );
        }
    }

    section.into_any_element()
}

/// Desktop modal dialog for per-turn file-change details and safe file restore
/// (`_zcode/rewind/file_changes|preview|apply`). `diffs` holds, per file of
/// `detail.files`, the recorded hunks with their retained component states.
pub(crate) fn render_change_detail_dialog(
    detail: &ChangeDetailView,
    expanded_files: &HashSet<String>,
    diffs: &[HunkDiffs],
    runtime: &ProtocolRuntime,
    wb: &WeakEntity<Workbench>,
    theme: &component::Theme,
) -> AnyElement {
    let applying = detail.applying;

    let summary_badge = detail.summary.as_ref().map(|s| {
        let n_str = s.files.to_string();
        let add_str = s.additions.to_string();
        let del_str = s.deletions.to_string();
        let text = fill(
            &t_count("changes.summary", s.files),
            &[
                ("n", &n_str),
                ("additions", &add_str),
                ("deletions", &del_str),
            ],
        );
        let reverted = s.state.as_deref() == Some("reverted");
        div()
            .flex()
            .items_center()
            .gap_2()
            .text_size(ui_text(12.))
            .text_color(theme.muted_foreground)
            .child(text)
            .when(reverted, |this| {
                this.child(
                    div()
                        .px_2()
                        .py_0p5()
                        .rounded_full()
                        .bg(wash(info_text()))
                        .text_size(ui_text(10.))
                        .text_color(info_text())
                        .child(t!("changes.reverted").into_owned()),
                )
            })
    });

    let header = div()
        .flex()
        .items_center()
        .justify_between()
        .gap_3()
        .pb_2p5()
        .border_b_1()
        .border_color(theme.border)
        .child(
            div()
                .flex()
                .items_center()
                .gap_3()
                .min_w_0()
                .child(
                    div()
                        .text_size(ui_text(14.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                        .child(t!("changes.title").into_owned()),
                )
                .when_some(summary_badge, |this, badge| this.child(badge)),
        )
        .child(
            Button::new("change-detail-close-x")
                .ghost()
                .xsmall()
                .icon(KitIconName::X)
                .disabled(applying)
                .on_click({
                    let runtime = runtime.clone();
                    move |_, _, _| runtime.send(UiCommand::CloseChangeDetail)
                }),
        );

    let mut body = div()
        .id("change-detail-body")
        .min_h_0()
        .flex_1()
        .overflow_y_scroll()
        .py_3()
        .flex()
        .flex_col()
        .gap_2();

    match &detail.status {
        ChangeDetailStatus::Loading => {
            body = body.child(
                div()
                    .py_6()
                    .text_size(ui_text(12.))
                    .text_color(faint(theme))
                    .child(t!("changes.loading").into_owned()),
            );
        }
        ChangeDetailStatus::Error(err) => {
            let mut msg = t!("changes.failed").into_owned();
            if !err.trim().is_empty() {
                msg.push_str(" · ");
                msg.push_str(err);
            }
            body = body.child(
                div()
                    .px_3()
                    .py_2()
                    .rounded_md()
                    .border_1()
                    .border_color(warning_text().opacity(0.35))
                    .bg(wash(warning_text()))
                    .text_size(ui_text(12.))
                    .text_color(warning_text())
                    .child(msg),
            );
        }
        ChangeDetailStatus::Ready => {
            for (index, file) in detail.files.iter().enumerate() {
                let expanded = expanded_files.contains(&file.path);
                let hunks = diffs.get(index).map(Vec::as_slice).unwrap_or(&[]);
                body = body.child(render_file_row(index, file, expanded, hunks, wb, theme));
            }
            match &detail.preview {
                RewindPreviewState::Idle => {}
                RewindPreviewState::Loading => {
                    body = body.child(
                        div()
                            .mt_2()
                            .text_size(ui_text(12.))
                            .text_color(faint(theme))
                            .child(t!("changes.previewLoading").into_owned()),
                    );
                }
                RewindPreviewState::Failed(err) => {
                    let mut msg = t!("changes.previewFailed").into_owned();
                    if !err.trim().is_empty() && err != &msg {
                        msg.push_str(" · ");
                        msg.push_str(err);
                    }
                    body = body.child(
                        div()
                            .mt_2()
                            .px_3()
                            .py_2()
                            .rounded_md()
                            .border_1()
                            .border_color(warning_text().opacity(0.35))
                            .bg(wash(warning_text()))
                            .text_size(ui_text(12.))
                            .text_color(warning_text())
                            .child(msg),
                    );
                }
                RewindPreviewState::Ready(preview) => {
                    body = body.child(render_preview_section(preview, theme));
                }
            }
        }
    }

    let mut footer = div()
        .flex()
        .items_center()
        .justify_end()
        .gap_2()
        .pt_2p5()
        .border_t_1()
        .border_color(theme.border);

    footer = footer.child(
        Button::new("change-detail-close")
            .secondary()
            .small()
            .label(t!("common.close").into_owned())
            .disabled(applying)
            .on_click({
                let runtime = runtime.clone();
                move |_, _, _| runtime.send(UiCommand::CloseChangeDetail)
            }),
    );

    match (&detail.status, &detail.preview) {
        (ChangeDetailStatus::Error(_), _) => {
            let session_id = detail.session_id.clone();
            let turn_ref = detail.turn_ref.clone();
            footer = footer.child(
                Button::new("change-detail-retry-load")
                    .primary()
                    .small()
                    .label(t!("common.retry").into_owned())
                    .on_click({
                        let runtime = runtime.clone();
                        move |_, _, _| {
                            runtime.send(UiCommand::OpenChangeDetail {
                                session_id: session_id.clone(),
                                turn_ref: turn_ref.clone(),
                            });
                        }
                    }),
            );
        }
        (ChangeDetailStatus::Ready, RewindPreviewState::Idle) => {
            footer = footer.child(
                Button::new("change-detail-preview-btn")
                    .primary()
                    .small()
                    .label(t!("changes.restore").into_owned())
                    .on_click({
                        let runtime = runtime.clone();
                        move |_, _, _| runtime.send(UiCommand::PreviewFileRewind)
                    }),
            );
        }
        (ChangeDetailStatus::Ready, RewindPreviewState::Failed(_)) => {
            footer = footer.child(
                Button::new("change-detail-retry-preview")
                    .primary()
                    .small()
                    .label(t!("common.retry").into_owned())
                    .on_click({
                        let runtime = runtime.clone();
                        move |_, _, _| runtime.send(UiCommand::PreviewFileRewind)
                    }),
            );
        }
        (ChangeDetailStatus::Ready, RewindPreviewState::Ready(preview)) => {
            let safe_n = preview.safe_files.len() as u64;
            let can_apply = preview.can_apply && safe_n > 0;
            let label = if applying {
                t!("changes.applying").into_owned()
            } else if can_apply {
                let n_str = safe_n.to_string();
                fill(&t_count("changes.apply", safe_n), &[("n", &n_str)])
            } else {
                t!("changes.nothingToRestore").into_owned()
            };
            footer = footer.child(
                Button::new("change-detail-apply-btn")
                    .danger()
                    .small()
                    .label(label)
                    .disabled(!can_apply || applying)
                    .on_click({
                        let runtime = runtime.clone();
                        move |_, _, _| runtime.send(UiCommand::ApplyFileRewind)
                    }),
            );
        }
        _ => {}
    }

    let card = div()
        .id("change-detail-card")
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
        .child(body)
        .child(footer);

    div()
        .id("change-detail-dialog")
        .test_support()
        .absolute()
        .inset_0()
        .flex()
        .items_center()
        .justify_center()
        .p_6()
        .bg(theme.background.opacity(0.65))
        .occlude()
        .on_click({
            let runtime = runtime.clone();
            move |_, _, _| {
                if !applying {
                    runtime.send(UiCommand::CloseChangeDetail);
                }
            }
        })
        .child(card)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::{has_visible_turn_changes, reason_label};
    use protocol::chat::TurnFileChanges;
    use rust_i18n::t;

    #[test]
    fn has_visible_turn_changes_requires_non_zero_counts() {
        assert!(!has_visible_turn_changes(&TurnFileChanges {
            files: Some(0),
            additions: Some(0),
            deletions: Some(0),
            state: None,
        }));
        assert!(has_visible_turn_changes(&TurnFileChanges {
            files: Some(1),
            additions: Some(0),
            deletions: Some(0),
            state: None,
        }));
        assert!(has_visible_turn_changes(&TurnFileChanges {
            files: None,
            additions: Some(3),
            deletions: None,
            state: None,
        }));
    }

    #[test]
    fn reason_label_maps_known_codes_and_falls_back() {
        let _guard = crate::i18n::locale_test_lock();
        assert!(!reason_label("checkpoint_missing").is_empty());
        assert!(!reason_label("external_modified").is_empty());
        assert_eq!(
            reason_label("future_unknown_code"),
            t!("changes.reasonUnknown").into_owned()
        );
    }
}
