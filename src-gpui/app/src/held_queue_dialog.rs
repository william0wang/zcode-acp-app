//! Held-queue choice modal (ACP V2 `InputRouting::Choice` /
//! `heldQueueDispositionRequired`): shown when the user sends a prompt while
//! upstream's server queue is paused with waiting items. Lets the user choose
//! to keep the queue and send now, clear the waiting queue and send, or cancel
//! (returning the draft to the composer).

use std::collections::HashSet;

use gpui_kit::assets::IconName as KitIconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{Icon, IconName, Sizable as _, Theme};
use gpui_kit::*;
use protocol::session::{HeldQueueDisposition, ServerQueueItem};
use rust_i18n::t;

use crate::i18n::{fill, t_count};
use crate::runtime::{HeldQueueChoiceView, ProtocolRuntime, UiCommand};
use crate::ui_prefs::ui_text;
use crate::ui_tokens::warning_text;

const MAX_PREVIEW_ITEMS: usize = 5;

/// Localized explanation for why automatic queue draining is paused.
pub(crate) fn paused_reason_label(pause_reason: Option<&str>) -> String {
    match pause_reason {
        Some("stopped") => t!("chat.queuePausedStopped").into_owned(),
        Some("error") => t!("chat.queuePausedError").into_owned(),
        _ => t!("chat.queuePausedManual").into_owned(),
    }
}

/// A message's text as ONE line: line breaks fold into single spaces, so a
/// `truncate()` row clips it. `truncate` cuts a long line but keeps hard
/// newlines — a queued message pasted with line breaks painted every line
/// and grew the composer past the window (observed 2026-12-09).
pub(crate) fn one_line(text: &str) -> String {
    text.split(|c| c == '\n' || c == '\r')
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Display text for a server queue item: a queued `/compact` maintenance
/// intent shows a localized label instead of raw command text.
pub(crate) fn queue_item_label(item: &ServerQueueItem) -> String {
    if item.kind.as_deref() == Some("compact") {
        t!("chat.queueCompactItem").into_owned()
    } else {
        one_line(item.text.as_deref().unwrap_or_default())
    }
}

/// Centered modal overlay asking how to proceed against a paused server queue.
pub(crate) fn render_held_queue_dialog(
    choice: &HeldQueueChoiceView,
    queue_items: &[ServerQueueItem],
    runtime: &ProtocolRuntime,
    theme: &Theme,
) -> AnyElement {
    let id_set: HashSet<&str> = choice.queue_item_ids.iter().map(String::as_str).collect();
    let matched: Vec<&ServerQueueItem> = queue_items
        .iter()
        .filter(|item| id_set.contains(item.queue_item_id.as_str()))
        .collect();
    let count = if matched.is_empty() {
        choice.queue_item_ids.len()
    } else {
        matched.len()
    };
    let count_str = count.to_string();

    let rt_backdrop = runtime.clone();
    let rt_close_x = runtime.clone();
    let rt_keep = runtime.clone();
    let rt_clear = runtime.clone();
    let rt_cancel = runtime.clone();

    let header = div()
        .flex()
        .items_center()
        .gap_2()
        .px_4()
        .py_3()
        .border_b_1()
        .border_color(theme.border)
        .child(
            Icon::new(IconName::Square)
                .size_3p5()
                .text_color(warning_text()),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(ui_text(14.))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(theme.foreground)
                .child(t!("heldQueue.title").into_owned()),
        )
        .child(
            Button::new("held-queue-close-x")
                .ghost()
                .xsmall()
                .icon(KitIconName::X)
                .tooltip(t!("common.cancel"))
                .on_click(move |_, _, _| {
                    rt_close_x.send(UiCommand::AnswerHeldQueueChoice { disposition: None });
                }),
        );

    let mut body = div()
        .id("held-queue-body")
        .flex()
        .flex_col()
        .gap_2()
        .px_4()
        .py_3()
        .min_w_0()
        .child(
            div()
                .text_size(ui_text(12.))
                .text_color(theme.muted_foreground)
                .child(fill(
                    &t_count("heldQueue.body", count as u64),
                    &[("count", &count_str)],
                )),
        );

    if !matched.is_empty() {
        let mut list = div().flex().flex_col().gap_1p5().min_w_0();
        for (index, item) in matched.iter().take(MAX_PREVIEW_ITEMS).enumerate() {
            list = list.child(
                div()
                    .id(SharedString::from(format!("held-queue-item-{index}")))
                    .test_support()
                    .px_2p5()
                    .py_1p5()
                    .rounded_md()
                    .bg(theme.secondary)
                    .text_size(ui_text(12.))
                    .text_color(theme.foreground)
                    .truncate()
                    .child(queue_item_label(item)),
            );
        }
        if matched.len() > MAX_PREVIEW_ITEMS {
            let overflow = (matched.len() - MAX_PREVIEW_ITEMS) as u64;
            let overflow_str = overflow.to_string();
            list = list.child(
                div()
                    .px_2()
                    .text_size(ui_text(10.))
                    .text_color(theme.muted_foreground)
                    .child(fill(
                        &t_count("heldQueue.more", overflow),
                        &[("count", &overflow_str)],
                    )),
            );
        }
        body = body.child(list);
    }

    let footer = div()
        .flex()
        .flex_col()
        .gap_2()
        .px_4()
        .py_3()
        .border_t_1()
        .border_color(theme.border)
        .child(
            Button::new("held-queue-keep-btn")
                .primary()
                .small()
                .w_full()
                .label(t!("heldQueue.keep").into_owned())
                .on_click(move |_, _, _| {
                    rt_keep.send(UiCommand::AnswerHeldQueueChoice {
                        disposition: Some(HeldQueueDisposition::KeepQueueAndSend),
                    });
                }),
        )
        .child(
            Button::new("held-queue-clear-btn")
                .danger()
                .small()
                .w_full()
                .label(fill(
                    &t_count("heldQueue.clear", count as u64),
                    &[("count", &count_str)],
                ))
                .on_click(move |_, _, _| {
                    rt_clear.send(UiCommand::AnswerHeldQueueChoice {
                        disposition: Some(HeldQueueDisposition::ClearQueueAndSend),
                    });
                }),
        )
        .child(
            Button::new("held-queue-cancel-btn")
                .outline()
                .small()
                .w_full()
                .label(t!("common.cancel").into_owned())
                .on_click(move |_, _, _| {
                    rt_cancel.send(UiCommand::AnswerHeldQueueChoice { disposition: None });
                }),
        );

    let card = div()
        .id("held-queue-card")
        .test_support()
        .w(px(440.))
        .max_w(px(480.))
        .flex()
        .flex_col()
        .rounded_lg()
        .border_1()
        .border_color(theme.border)
        .bg(theme.popover)
        .shadow_lg()
        .overflow_hidden()
        .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .child(header)
        .child(body)
        .child(footer);

    div()
        .id("held-queue-dialog")
        .test_support()
        .occlude()
        .absolute()
        .inset_0()
        .flex()
        .items_center()
        .justify_center()
        .p_6()
        .bg(theme.background.opacity(0.65))
        .on_mouse_down(gpui::MouseButton::Left, move |_, _, cx| {
            cx.stop_propagation();
            rt_backdrop.send(UiCommand::AnswerHeldQueueChoice { disposition: None });
        })
        .child(card)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::{one_line, paused_reason_label, queue_item_label};
    use protocol::session::ServerQueueItem;
    use rust_i18n::t;

    #[test]
    fn paused_reason_label_maps_known_reasons_and_defaults_to_manual() {
        let _lock = crate::i18n::locale_test_lock();
        rust_i18n::set_locale("en");
        assert_eq!(
            paused_reason_label(Some("stopped")),
            t!("chat.queuePausedStopped").into_owned()
        );
        assert_eq!(
            paused_reason_label(Some("error")),
            t!("chat.queuePausedError").into_owned()
        );
        assert_eq!(
            paused_reason_label(Some("manual")),
            t!("chat.queuePausedManual").into_owned()
        );
        assert_eq!(
            paused_reason_label(None),
            t!("chat.queuePausedManual").into_owned()
        );
    }

    #[test]
    fn queue_item_label_handles_compact_and_plain_text() {
        let _lock = crate::i18n::locale_test_lock();
        rust_i18n::set_locale("en");
        let compact = ServerQueueItem {
            queue_item_id: "q_c".to_owned(),
            kind: Some("compact".to_owned()),
            text: Some("/compact".to_owned()),
            dispatch_state: None,
            edit_locked: false,
            edit_lock_editor_id: None,
            attachments_count: 0,
        };
        assert_eq!(
            queue_item_label(&compact),
            t!("chat.queueCompactItem").into_owned()
        );
        let text = ServerQueueItem {
            queue_item_id: "q_1".to_owned(),
            kind: Some("sendText".to_owned()),
            text: Some("hello".to_owned()),
            dispatch_state: None,
            edit_locked: false,
            edit_lock_editor_id: None,
            attachments_count: 0,
        };
        assert_eq!(queue_item_label(&text), "hello");
    }

    /// A message pasted with line breaks reads as one line: breaks and blank
    /// lines fold into single spaces, and every other character is kept.
    #[test]
    fn one_line_folds_line_breaks() {
        assert_eq!(
            one_line("第 0 行\n第 1 行\r\n\r\n  第 3 行  \n"),
            "第 0 行 第 1 行 第 3 行"
        );
        assert_eq!(one_line("a  b\tc\u{3000}d"), "a  b\tc\u{3000}d");
        assert_eq!(one_line(""), "");
    }
}
