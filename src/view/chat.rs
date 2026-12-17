//! The chat panel (right side, toggleable): chat lines with coloured
//! names, feed notices as muted lines, input + Send. The list sticks
//! to the bottom (`stick_bottom`); display is capped to the newest
//! lines (the coordinator already caps the buffers at 200).

use rune::tok::{self, type_};
use rune::{El, ScrollSpec, col, el, row, text, text_input};

use crate::state::State;
use crate::view::party::member_color;

/// Lines rendered at most (newest kept).
const SHOW_CHAT: usize = 80;
const SHOW_NOTICES: usize = 30;

pub(crate) fn chat_panel(s: &State, t: &tok::Theme) -> El {
    let mut list = col().key("chat-list").w_full().gap(4.0);
    if let Some(side) = &s.sync {
        let members = side.coord.members();
        let lines = side.coord.chat_lines();
        let skip = lines.len().saturating_sub(SHOW_CHAT);
        for (index, line) in lines.iter().skip(skip).enumerate() {
            let color = members
                .iter()
                .find(|m| m.id == line.from_id)
                .map(member_color)
                .unwrap_or(t.text_secondary);
            let from = if line.from.is_empty() { "?" } else { &line.from };
            list = list.child(
                row()
                    .key(format!("chat-line-{index}"))
                    .gap(6.0)
                    .child(
                        text(from.to_owned())
                            .font(type_::LABEL)
                            .color(color),
                    )
                    .child(
                        text(line.text.clone())
                            .font(type_::LABEL)
                            .color(t.text),
                    ),
            );
        }
        let notices = side.coord.notices();
        let skip = notices.len().saturating_sub(SHOW_NOTICES);
        for (index, notice) in notices.iter().skip(skip).enumerate() {
            list = list.child(
                text(notice.clone())
                    .key(format!("chat-notice-{index}"))
                    .font(type_::LABEL)
                    .color(t.text_secondary),
            );
        }
    }
    let list = list.grow(1.0).min_h(0.0).scroll(ScrollSpec {
        stick_bottom: true,
    });

    col()
        .key("chat-panel")
        .w(300.0)
        .h_full()
        .padding(10.0)
        .gap(8.0)
        .fill(t.card)
        .child(
            text("Chat")
                .font(type_::BODY)
                .color(t.text),
        )
        .child(list)
        .child(
            row()
                .key("chat-input-row")
                .w_full()
                .gap(8.0)
                .items_center()
                .child(
                    text_input(&s.chat_draft, type_::BODY)
                        .key("chat-input")
                        .label("Message")
                        .placeholder("message…", t.text_secondary)
                        .color(t.text)
                        .h(34.0)
                        .py(7.0)
                        .px(10.0)
                        .grow(1.0)
                        .min_w(0.0)
                        .radius(7.0)
                        .fill(t.control_track)
                        .single_line()
                        .on_edit(|s: &mut State| &mut s.chat_draft)
                        .on_submit(|s: &mut State, _tx: &mut rune::Tx| {
                            s.send_chat_draft();
                        }),
                )
                .child(
                    el().key("chat-send")
                        .role("button")
                        .label("Send")
                        .focusable(true)
                        .px(12.0)
                        .py(8.0)
                        .radius(8.0)
                        .fill(t.control_track)
                        .cursor(rune::Cursor::Pointer)
                        .on_press(|s: &mut State| s.send_chat_draft())
                        .child(
                            text("Send".to_owned())
                                .font(type_::LABEL)
                                .color(t.text),
                        ),
                ),
        )
}
