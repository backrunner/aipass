//! Inert account metadata and quota sections rendered for subscription plugins.
use super::*;
use aipass_desktop_native::subscriptions::plugins::ui_text;
use aipass_provider_registry::plugin_ui::{Block, Section, Tone};
use gpui::{div, px, relative, AnyElement, FontWeight};

impl Subscriptions {
    fn tone_color(&self, tone: &Tone) -> gpui::Rgba {
        match tone {
            Tone::Info => self.theme.accent,
            Tone::Success => self.theme.success,
            Tone::Warning => self.theme.warning,
            Tone::Danger => self.theme.danger,
        }
    }

    pub(super) fn plugin_sections(
        &self,
        sections: &[Section],
        cx: &Context<Self>,
    ) -> Vec<AnyElement> {
        let t = self.theme;
        sections
            .iter()
            .enumerate()
            .map(|(section_idx, section)| {
                let title = ui_text(&section.title, self.chinese).to_owned();
                div()
                    .pt(px(12.))
                    .border_t_1()
                    .border_color(t.divider)
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(9.))
                    .child(
                        div()
                            .text_size(px(13.))
                            .line_height(px(16.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(t.text)
                            .child(title),
                    )
                    .children(section.blocks.iter().enumerate().map(|(block_idx, block)| {
                        self.plugin_block(section_idx, block_idx, block, cx)
                    }))
                    .into_any_element()
            })
            .collect()
    }

    fn plugin_block(
        &self,
        section_idx: usize,
        block_idx: usize,
        block: &Block,
        cx: &Context<Self>,
    ) -> AnyElement {
        let t = self.theme;
        match block {
            Block::Facts { items } => div()
                .flex()
                .flex_col()
                .gap(px(5.))
                .children(items.iter().enumerate().map(|(item_idx, item)| {
                    let label = ui_text(&item.label, self.chinese).to_owned();
                    let value = ui_text(&item.value, self.chinese).to_owned();
                    let copy_val = value.clone();
                    let copy_label = format!("{} {}", self.text("common.copy"), label);
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(12.))
                        .child(div().text_color(t.secondary).child(label))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(4.))
                                .child(
                                    div()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(t.text)
                                        .child(value),
                                )
                                .when(item.copyable == Some(true), |el| {
                                    el.child(
                                        self.icon_button(
                                            format!(
                                                "plugin-fact-copy-{section_idx}-{block_idx}-{item_idx}"
                                            ),
                                            "copy",
                                            copy_label,
                                            true,
                                            false,
                                        )
                                        .on_click(cx.listener(move |_, _, _, cx| {
                                            cx.write_to_clipboard(
                                                gpui::ClipboardItem::new_string(copy_val.clone()),
                                            );
                                        })),
                                    )
                                }),
                        )
                }))
                .into_any_element(),
            Block::Status { label, value, tone } => {
                let color = self.tone_color(tone);
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .child(
                        div()
                            .text_color(t.secondary)
                            .child(ui_text(label, self.chinese).to_owned()),
                    )
                    .child(
                        div()
                            .px(px(6.))
                            .py(px(2.))
                            .rounded(px(6.))
                            .border_1()
                            .border_color(t.divider)
                            .bg(t.surface2)
                            .flex()
                            .items_center()
                            .gap(px(5.))
                            .child(div().size(px(6.)).rounded_full().bg(color))
                            .child(
                                div()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(t.text)
                                    .child(ui_text(value, self.chinese).to_owned()),
                            ),
                    )
                    .into_any_element()
            }
            Block::Progress { label, percent } => {
                let clamped = percent.clamp(0.0, 100.0);
                let label_str = ui_text(label, self.chinese).to_owned();
                let pct_str = format!("{}%", (clamped * 10.0).round() / 10.0);
                div()
                    .flex()
                    .flex_col()
                    .gap(px(5.))
                    .child(
                        div()
                            .flex()
                            .items_baseline()
                            .justify_between()
                            .gap(px(12.))
                            .child(div().text_color(t.secondary).child(label_str.clone()))
                            .child(
                                div()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(t.text)
                                    .child(pct_str),
                            ),
                    )
                    .child(
                        gpui_base::Progress::new(format!(
                            "plugin-progress-{section_idx}-{block_idx}"
                        ))
                        .value(clamped as f32)
                        .accessibility_label(label_str)
                        .h(px(6.))
                        .rounded_full()
                        .bg(t.surface2)
                        .overflow_hidden()
                        .child(
                            div()
                                .h_full()
                                .w(relative(clamped as f32 / 100.0))
                                .rounded_full()
                                .bg(t.accent),
                        ),
                    )
                    .into_any_element()
            }
            Block::Note { text, tone } => {
                let color = self.tone_color(tone);
                div()
                    .px(px(9.))
                    .py(px(7.))
                    .rounded(px(6.))
                    .border_l_2()
                    .border_color(color)
                    .bg(t.surface2)
                    .text_color(t.secondary)
                    .line_height(px(17.))
                    .child(ui_text(text, self.chinese).to_owned())
                    .into_any_element()
            }
            Block::Table { columns, rows } => div()
                .id(format!("plugin-table-{section_idx}-{block_idx}"))
                .w_full()
                .min_w_0()
                .overflow_x_scroll()
                .rounded(px(6.))
                .border_1()
                .border_color(t.divider)
                .flex()
                .flex_col()
                .text_size(px(11.))
                .child(
                    div()
                        .bg(t.surface2)
                        .flex()
                        .children(columns.iter().map(|col| {
                            div()
                                .flex_1()
                                .min_w(px(72.))
                                .px(px(7.))
                                .py(px(5.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(t.secondary)
                                .child(ui_text(col, self.chinese).to_owned())
                        })),
                )
                .children(rows.iter().map(|row| {
                    div()
                        .border_t_1()
                        .border_color(t.divider)
                        .flex()
                        .children(row.iter().map(|cell| {
                            div()
                                .flex_1()
                                .min_w(px(72.))
                                .px(px(7.))
                                .py(px(5.))
                                .text_color(t.text)
                                .child(ui_text(cell, self.chinese).to_owned())
                        }))
                }))
                .into_any_element(),
        }
    }
}
