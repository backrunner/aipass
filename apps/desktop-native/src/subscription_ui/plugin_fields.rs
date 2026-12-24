//! Dynamic login form controls declared by sandboxed subscription plugins.
use super::*;
use aipass_agent_protocol::SensitiveString;
use aipass_desktop_native::subscriptions::plugins::{
    plugin_values, prompt_issue, prompt_satisfied, ui_text,
};
use gpui::{div, px, svg, AnyElement, FontWeight};
use gpui_base::Button;
use std::collections::BTreeMap;

impl Subscriptions {
    fn raw_prompt_values(
        &self,
        prompts: &[model::Prompt],
        cx: &gpui::App,
    ) -> BTreeMap<String, String> {
        let mut raw = BTreeMap::new();
        for prompt in prompts {
            if matches!(prompt.kind.as_str(), "select" | "radio" | "checkbox") {
                if let Some(choice) = self.choices.get(&prompt.key) {
                    raw.insert(prompt.key.clone(), choice.clone());
                }
            } else if let Some(input) = self.inputs.get(&prompt.key) {
                raw.insert(prompt.key.clone(), input.read(cx).value().to_string());
            }
        }
        raw
    }

    pub(super) fn plugin_inputs_valid(&self, cx: &gpui::App) -> bool {
        let Some(method) = self.method() else {
            return false;
        };
        let values = plugin_values(
            &method.prompts,
            &self.raw_prompt_values(&method.prompts, cx),
        );
        for prompt in &method.prompts {
            if let Some(value) = values.get(&prompt.key) {
                if !prompt_satisfied(prompt, value) {
                    return false;
                }
            }
        }
        true
    }

    pub(super) fn collect_plugin_inputs(
        &self,
        prompts: &[model::Prompt],
        cx: &gpui::App,
    ) -> BTreeMap<String, SensitiveString> {
        plugin_values(prompts, &self.raw_prompt_values(prompts, cx))
            .into_iter()
            .map(|(k, v)| (k, SensitiveString::new(v)))
            .collect()
    }

    pub(super) fn render_plugin_prompts(
        &self,
        prompts: &[model::Prompt],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let t = self.theme;
        let busy = self.busy();
        let values = plugin_values(prompts, &self.raw_prompt_values(prompts, cx));
        prompts
            .iter()
            .filter_map(|prompt| {
                let value = values.get(&prompt.key)?.clone();
                let mut label = self.prompt_label(prompt);
                if prompt.required {
                    label.push_str(" *");
                }
                let help = prompt
                    .help
                    .as_ref()
                    .map(|h| ui_text(h, self.chinese).to_owned());
                let issue = prompt_issue(prompt, &value).map(|k| self.text(k));
                let key = prompt.key.clone();

                let control: AnyElement = match prompt.kind.as_str() {
                    "select" => self.picker(
                        key.clone(),
                        label,
                        value,
                        prompt
                            .options
                            .iter()
                            .map(|o| (o.value.clone(), self.choice_label(o)))
                            .collect(),
                        (window, cx),
                    ),
                    "checkbox" => {
                        let checked = value == "true";
                        let toggle_key = key.clone();
                        Button::new(format!("plugin-checkbox-{key}"))
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .min_h(px(26.))
                            .text_size(px(12.))
                            .text_color(t.text)
                            .cursor_pointer()
                            .disabled(busy)
                            .accessibility_label(label.clone())
                            .child(
                                div()
                                    .size(px(16.))
                                    .rounded(px(4.))
                                    .border_1()
                                    .border_color(if checked { t.accent } else { t.border_strong })
                                    .bg(if checked { t.accent } else { t.surface })
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .when(checked, |el| {
                                        el.child(
                                            svg()
                                                .path("check")
                                                .size(px(11.))
                                                .text_color(gpui::rgb(0xffffff)),
                                        )
                                    }),
                            )
                            .child(label)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.choices.insert(
                                    toggle_key.clone(),
                                    if checked { "false" } else { "true" }.into(),
                                );
                                cx.notify();
                            }))
                            .into_any_element()
                    }
                    "radio" => div()
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .child(
                            div()
                                .text_size(px(12.))
                                .line_height(px(15.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(t.secondary)
                                .child(label),
                        )
                        .child(div().flex().flex_wrap().gap(px(10.)).children(
                            prompt.options.iter().enumerate().map(|(idx, option)| {
                                let selected = value == option.value;
                                let option_value = option.value.clone();
                                let radio_key = key.clone();
                                let option_label = self.choice_label(option);
                                Button::new(format!("plugin-radio-{key}-{idx}"))
                                    .flex()
                                    .items_center()
                                    .gap(px(7.))
                                    .min_h(px(24.))
                                    .text_size(px(12.))
                                    .text_color(t.text)
                                    .cursor_pointer()
                                    .disabled(busy)
                                    .accessibility_label(option_label.clone())
                                    .child(
                                        div()
                                            .size(px(15.))
                                            .rounded_full()
                                            .border_1()
                                            .border_color(if selected {
                                                t.accent
                                            } else {
                                                t.border_strong
                                            })
                                            .bg(t.surface)
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .when(selected, |el| {
                                                el.child(
                                                    div().size(px(7.)).rounded_full().bg(t.accent),
                                                )
                                            }),
                                    )
                                    .child(option_label)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.choices
                                            .insert(radio_key.clone(), option_value.clone());
                                        cx.notify();
                                    }))
                            }),
                        ))
                        .into_any_element(),
                    _ => {
                        if let Some(input) = self.inputs.get(&key) {
                            self.field(
                                format!("subscription-input-{key}"),
                                label,
                                input,
                                window,
                                cx,
                            )
                        } else {
                            div().into_any_element()
                        }
                    }
                };

                Some(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .min_w_0()
                        .child(control)
                        .when_some(issue, |el, msg| {
                            el.child(
                                div()
                                    .text_size(px(11.))
                                    .line_height(px(14.))
                                    .text_color(t.danger)
                                    .child(msg),
                            )
                        })
                        .when_some(help, |el, hint| {
                            el.child(
                                div()
                                    .text_size(px(11.))
                                    .line_height(px(15.))
                                    .text_color(t.secondary)
                                    .child(hint),
                            )
                        })
                        .into_any_element(),
                )
            })
            .collect()
    }
}
