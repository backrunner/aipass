//! Native Subscription Plugin Manager view and trust workflow.
use super::*;
use aipass_agent_protocol::SubscriptionPluginAction;
use aipass_desktop_native::subscriptions::plugins::{plugin_issue, PluginSummary};
use gpui::{div, px, svg, AnyElement, Focusable, FontWeight};
use gpui_base::{input::Input, Button};

pub(super) struct PluginManagerState {
    pub repository: Entity<InputState>,
    pub plugins: Vec<PluginSummary>,
    pub candidate: Option<PluginSummary>,
    pub removing: Option<PluginSummary>,
    pub expected_id: String,
    pub standalone: bool,
    pub return_to_connect: bool,
    pub loading: bool,
    pub list_failed: bool,
    pub pending_source: Option<&'static str>,
    pub error_key: String,
}

impl Subscriptions {
    pub fn show_plugins(
        &mut self,
        expected_id: String,
        standalone: bool,
        return_to_connect: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.open {
            self.restore = window.focused(cx);
        }
        self.abandon(window, cx);
        self.open = true;
        self.screen = Screen::Plugins;
        self.plugin_manager.expected_id = expected_id;
        self.plugin_manager.standalone = standalone;
        self.plugin_manager.return_to_connect = return_to_connect;
        self.plugin_manager.candidate = None;
        self.plugin_manager.removing = None;
        self.plugin_manager.error_key.clear();
        self.plugin_manager.list_failed = false;
        self.plugin_manager.loading = true;
        self.plugin_manager.pending_source = None;
        self.plugin_manager
            .repository
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.focus.focus(window, cx);
        self.queue(Operation::Plugin(SubscriptionPluginAction::List), cx);
    }

    pub(super) fn load_plugins(&mut self, cx: &mut Context<Self>) {
        self.plugin_manager.loading = true;
        self.plugin_manager.error_key.clear();
        self.queue(Operation::Plugin(SubscriptionPluginAction::List), cx);
    }

    pub(super) fn inspect_github_plugin(&mut self, native: bool, cx: &mut Context<Self>) {
        if self.pending.is_some() || self.plugin_manager.loading {
            return;
        }
        let repo = self
            .plugin_manager
            .repository
            .read(cx)
            .value()
            .trim()
            .to_string();
        if repo.is_empty() {
            return;
        }
        self.plugin_manager.error_key.clear();
        self.plugin_manager.pending_source = Some("github");
        self.queue(
            Operation::Plugin(SubscriptionPluginAction::InspectGithub {
                repository: repo,
                native,
            }),
            cx,
        );
    }

    pub(super) fn inspect_local_plugin(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.pending.is_some() || self.plugin_manager.loading {
            return;
        }
        let generation = self.generation;
        self.plugin_manager.error_key.clear();
        self.plugin_manager.pending_source = Some("local");
        cx.notify();
        let paths = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(self.text("subscriptionPlugin.select").into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = paths.await;
            let _ = this.update_in(cx, |this, _, cx| {
                if this.generation != generation || !this.open || this.screen != Screen::Plugins {
                    return;
                }
                match result {
                    Ok(Ok(Some(paths))) => {
                        if let Some(path) = paths.into_iter().next() {
                            this.queue(
                                Operation::Plugin(SubscriptionPluginAction::Inspect { path }),
                                cx,
                            );
                        } else {
                            this.plugin_manager.pending_source = None;
                            cx.notify();
                        }
                    }
                    Ok(Ok(None)) => {
                        this.plugin_manager.pending_source = None;
                        cx.notify();
                    }
                    _ => {
                        this.plugin_manager.pending_source = None;
                        this.plugin_manager.error_key = "subscriptionPlugin.inspectFailed".into();
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    pub(super) fn enable_plugin(&mut self, plugin: PluginSummary, cx: &mut Context<Self>) {
        if self.pending.is_some() {
            return;
        }
        self.plugin_manager.error_key.clear();
        self.plugin_manager.pending_source = Some("verify");
        let action = if let Some(review) = plugin.review {
            SubscriptionPluginAction::EnableGithub {
                review,
                digest: plugin.digest,
            }
        } else {
            SubscriptionPluginAction::Enable {
                path: std::path::PathBuf::from(plugin.path.unwrap_or_default()),
                digest: plugin.digest,
            }
        };
        self.queue(Operation::Plugin(action), cx);
    }

    pub(super) fn disable_plugin(&mut self, id: String, cx: &mut Context<Self>) {
        if self.pending.is_some() {
            return;
        }
        self.plugin_manager.error_key.clear();
        self.plugin_manager.pending_source = Some("disable");
        self.queue(
            Operation::Plugin(SubscriptionPluginAction::Disable { id }),
            cx,
        );
    }

    pub(super) fn connect_from_plugins(
        &mut self,
        id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.plugin_manager.candidate = None;
        self.plugin_manager.removing = None;
        self.plugin_manager.error_key.clear();
        self.provider = id;
        self.loaded = false;
        self.screen = Screen::Connect;
        self.queue(Operation::Catalog, cx);
        let _ = window;
    }

    pub(super) fn leave_plugins(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.plugin_manager.standalone {
            self.close(window, cx);
            return;
        }
        let target = if self.plugin_manager.return_to_connect && !self.provider.is_empty() {
            Some(self.provider.clone())
        } else if !self.plugin_manager.expected_id.is_empty() {
            Some(self.plugin_manager.expected_id.clone())
        } else {
            None
        };
        self.plugin_manager.candidate = None;
        self.plugin_manager.removing = None;
        self.plugin_manager.error_key.clear();
        self.loaded = false;
        if let Some(id) = target {
            self.provider = id;
            self.screen = Screen::Connect;
        } else {
            self.provider.clear();
            self.screen = Screen::Directory;
        }
        self.queue(Operation::Catalog, cx);
    }

    pub(super) fn complete_plugin(
        &mut self,
        kind: Kind,
        result: Result<Outcome, aipass_agent::AgentCommandError>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let source = self.plugin_manager.pending_source.take();
        if kind == Kind::PluginList {
            self.plugin_manager.loading = false;
        }
        match result {
            Err(error) => {
                let fallback = match (kind, source) {
                    (Kind::PluginList, _) => {
                        self.plugin_manager.list_failed = true;
                        "subscriptionPlugin.listFailed"
                    }
                    (Kind::PluginInspect, Some("github")) => "subscriptionPlugin.githubFailed",
                    (Kind::PluginInspect, _) => "subscriptionPlugin.inspectFailed",
                    (Kind::PluginMutate, Some("disable")) => "subscriptionPlugin.disableFailed",
                    _ => "subscriptionPlugin.enableFailed",
                };
                self.plugin_manager.error_key =
                    plugin_issue(&error.message).unwrap_or(fallback).into();
            }
            Ok(Outcome::Plugins(plugins)) => {
                self.plugin_manager.plugins = plugins;
                self.plugin_manager.list_failed = false;
            }
            Ok(Outcome::PluginPreview(preview)) => {
                if !self.plugin_manager.expected_id.is_empty()
                    && preview.id != self.plugin_manager.expected_id
                {
                    self.plugin_manager.error_key = "subscriptionPlugin.wrongProvider".into();
                } else {
                    self.plugin_manager.candidate = Some(*preview);
                }
            }
            Ok(Outcome::Done) => {
                if source == Some("disable") {
                    let removed_id = self
                        .plugin_manager
                        .removing
                        .take()
                        .map(|p| p.id)
                        .or_else(|| self.plugin_manager.candidate.as_ref().map(|c| c.id.clone()));
                    if let Some(id) = removed_id {
                        self.plugin_manager.plugins.retain(|p| p.id != id);
                    }
                } else if let Some(candidate) = self.plugin_manager.candidate.take() {
                    if !self.plugin_manager.standalone {
                        self.connect_from_plugins(candidate.id, window, cx);
                        return;
                    }
                    self.plugin_manager
                        .repository
                        .update(cx, |input, cx| input.set_value("", window, cx));
                    self.load_plugins(cx);
                }
            }
            _ => {}
        }
        cx.notify();
    }

    fn plugin_text(&self, key: &str) -> String {
        self.text(key)
            .replace("{id}", &self.plugin_manager.expected_id)
    }

    pub(super) fn plugins_body(&self, window: &Window, cx: &Context<Self>) -> AnyElement {
        let t = self.theme;
        let state = &self.plugin_manager;
        let busy = self.pending.is_some() || state.loading;
        let installed = state
            .candidate
            .as_ref()
            .and_then(|c| state.plugins.iter().find(|p| p.id == c.id));
        let replacement = state
            .candidate
            .as_ref()
            .zip(installed)
            .is_some_and(|(c, i)| {
                c.digest != i.digest
                    || if let Some(origin) = &c.origin {
                        Some(&origin.repository) != i.origin.as_ref().map(|o| &o.repository)
                    } else {
                        c.path != i.path
                    }
            });
        let matching: Vec<&PluginSummary> = state
            .plugins
            .iter()
            .filter(|p| state.expected_id.is_empty() || p.id == state.expected_id)
            .collect();

        let body = div()
            .id("subscription-plugins-body")
            .min_h_0()
            .max_h(px(440.))
            .overflow_y_scroll()
            .px(px(20.))
            .py(px(16.))
            .flex()
            .flex_col()
            .gap(px(14.))
            .when(!state.error_key.is_empty(), |el| {
                el.child(self.banner(self.plugin_text(&state.error_key), false))
            });

        if let Some(item) = state.candidate.as_ref().or(state.removing.as_ref()) {
            let candidate = state.candidate.clone();
            let removing = state.removing.clone();
            let installed_clone = installed.cloned();
            let item_id = item.id.clone();
            return body
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(10.))
                        .child(
                            div()
                                .size(px(32.))
                                .rounded(px(8.))
                                .bg(t.surface2)
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(svg().path("puzzle").size(px(18.)).text_color(t.secondary)),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap(px(2.))
                                .child(
                                    div()
                                        .flex()
                                        .items_baseline()
                                        .gap(px(6.))
                                        .child(
                                            div()
                                                .text_size(px(15.))
                                                .line_height(px(18.))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .child(item.name.clone()),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(11.))
                                                .text_color(t.secondary)
                                                .child(item.version.clone()),
                                        ),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.))
                                        .text_color(t.secondary)
                                        .child(item.id.clone()),
                                ),
                        ),
                )
                .when_some(state.candidate.as_ref(), |el, c| {
                    let mut rows: Vec<(String, String)> = Vec::new();
                    if let Some(origin) = &c.origin {
                        rows.push((
                            "GitHub".into(),
                            format!("{} ({})", origin.repository, origin.tag),
                        ));
                        rows.push(("SHA-256".into(), origin.sha256.clone()));
                    } else if let Some(path) = &c.path {
                        rows.push((self.text("subscriptionPlugin.manifest"), path.clone()));
                    }
                    if let Some(runtime) = &c.runtime {
                        let label = if runtime == "wasi" {
                            "WASI".to_string()
                        } else {
                            self.text("subscriptionPlugin.native")
                        };
                        let value = match &c.target {
                            Some(target) if !target.is_empty() => format!("{label} {target}"),
                            _ => label,
                        };
                        rows.push((self.text("subscriptionPlugin.isolation"), value));
                        let network = if c.origins.is_empty() {
                            self.text("subscriptionPlugin.offline")
                        } else {
                            c.origins.join(", ")
                        };
                        rows.push((self.text("subscriptionPlugin.network"), network));
                    }
                    rows.push((self.text("subscriptionPlugin.entry"), c.entry.clone()));
                    if let Some(interpreter) = &c.interpreter {
                        rows.push((
                            self.text("subscriptionPlugin.interpreter"),
                            interpreter.clone(),
                        ));
                    }
                    let alternate = c.alternate.clone();
                    el.child(
                        div()
                            .p(px(12.))
                            .rounded(px(8.))
                            .bg(t.surface2)
                            .flex()
                            .flex_col()
                            .gap(px(6.))
                            .children(rows.into_iter().map(|(k, v)| {
                                div()
                                    .flex()
                                    .items_baseline()
                                    .gap(px(12.))
                                    .text_size(px(12.))
                                    .line_height(px(16.))
                                    .child(
                                        div()
                                            .w(px(84.))
                                            .flex_shrink_0()
                                            .text_size(px(11.))
                                            .text_color(t.secondary)
                                            .child(k),
                                    )
                                    .child(div().flex_1().min_w_0().child(v))
                            }))
                            .when_some(alternate, |el, alt| {
                                let use_native = alt == "native-sandbox";
                                let switch_label = self.text(if alt == "wasi" {
                                    "subscriptionPlugin.viewWasi"
                                } else {
                                    "subscriptionPlugin.viewNative"
                                });
                                el.child(
                                    div().pt(px(4.)).child(
                                        self.button(
                                            "plugin-switch-runtime",
                                            switch_label,
                                            "",
                                            false,
                                        )
                                        .disabled(busy)
                                        .on_click(
                                            cx.listener(move |this, _, _, cx| {
                                                this.inspect_github_plugin(use_native, cx)
                                            }),
                                        ),
                                    ),
                                )
                            }),
                    )
                })
                .child(if state.removing.is_some() || replacement {
                    self.banner(
                        self.text(if state.removing.is_some() {
                            "subscriptionPlugin.disableHint"
                        } else {
                            "subscriptionPlugin.replaceHint"
                        }),
                        true,
                    )
                } else if installed.is_some() {
                    self.banner(self.text("subscriptionPlugin.alreadyEnabled"), true)
                } else {
                    self.banner(
                        self.text(if item.runtime.is_some() {
                            "subscriptionPlugin.sandboxTrust"
                        } else {
                            "subscriptionPlugin.trust"
                        }),
                        true,
                    )
                })
                .child(
                    div()
                        .pt(px(12.))
                        .border_t_1()
                        .border_color(t.divider)
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(10.))
                        .child(
                            self.button("plugin-cancel", self.text("common.cancel"), "", false)
                                .disabled(busy)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.plugin_manager.candidate = None;
                                    this.plugin_manager.removing = None;
                                    this.plugin_manager.error_key.clear();
                                    cx.notify();
                                })),
                        )
                        .child(
                            if let Some(target) = removing
                                .or_else(|| replacement.then_some(installed_clone).flatten())
                            {
                                let label = self.text(if state.removing.is_some() {
                                    "subscriptionPlugin.disable"
                                } else {
                                    "subscriptionPlugin.disablePrevious"
                                });
                                let id = target.id.clone();
                                self.button("plugin-disable-confirm", label, "", true)
                                    .bg(t.danger)
                                    .disabled(busy)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.disable_plugin(id.clone(), cx)
                                    }))
                            } else if installed.is_some() {
                                self.button(
                                    "plugin-connect-installed",
                                    self.text("subscriptionPlugin.connect"),
                                    "arrow-right",
                                    true,
                                )
                                .disabled(busy)
                                .on_click(cx.listener(
                                    move |this, _, window, cx| {
                                        this.connect_from_plugins(item_id.clone(), window, cx)
                                    },
                                ))
                            } else if let Some(candidate) = candidate {
                                let verifying = state.pending_source == Some("verify");
                                self.button(
                                    "plugin-enable",
                                    self.text(if verifying {
                                        "subscriptionPlugin.verifying"
                                    } else {
                                        "subscriptionPlugin.enable"
                                    }),
                                    "",
                                    true,
                                )
                                .disabled(busy)
                                .on_click(cx.listener(
                                    move |this, _, _, cx| this.enable_plugin(candidate.clone(), cx),
                                ))
                            } else {
                                self.button("plugin-noop", self.text("common.cancel"), "", false)
                            },
                        ),
                )
                .into_any_element();
        }

        let repo_focused = state
            .repository
            .read(cx)
            .focus_handle(cx)
            .is_focused(window);
        let repo_empty = state.repository.read(cx).value().trim().is_empty();
        body.when(!state.list_failed, |el| {
            el.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .child(
                        div()
                            .text_size(px(12.))
                            .line_height(px(15.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(self.text("subscriptionPlugin.repository")),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .pl(px(10.))
                            .pr(px(5.))
                            .py(px(4.))
                            .rounded(px(8.))
                            .border_1()
                            .border_color(if repo_focused { t.accent } else { t.border })
                            .bg(t.surface)
                            .child(svg().path("globe").size(px(15.)).text_color(t.secondary))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(px(13.))
                                    .child(Input::new(&state.repository)),
                            )
                            .child(
                                self.usage_button(
                                    "plugin-review-github",
                                    self.text("subscriptionPlugin.review"),
                                    "",
                                    true,
                                )
                                .disabled(busy || repo_empty)
                                .on_click(cx.listener(
                                    |this, _, _, cx| this.inspect_github_plugin(false, cx),
                                )),
                            ),
                    ),
            )
        })
        .child(if state.loading {
            div()
                .py(px(18.))
                .flex()
                .justify_center()
                .child(self.paragraph(self.text("common.loading"), 13.))
                .into_any_element()
        } else if !state.list_failed && matching.is_empty() {
            div()
                .py(px(18.))
                .flex()
                .flex_col()
                .items_center()
                .gap(px(8.))
                .child(
                    div()
                        .size(px(36.))
                        .rounded(px(8.))
                        .bg(t.surface2)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(svg().path("puzzle").size(px(18.)).text_color(t.secondary)),
                )
                .child(self.paragraph(
                    if state.expected_id.is_empty() {
                        self.text("subscriptionPlugin.empty")
                    } else {
                        self.plugin_text("subscriptionPlugin.missing")
                    },
                    13.,
                ))
                .into_any_element()
        } else {
            div()
                .flex()
                .flex_col()
                .children(matching.into_iter().enumerate().map(|(index, plugin)| {
                    let inspect_item = plugin.clone();
                    let remove_item = plugin.clone();
                    let connect_id = plugin.id.clone();
                    let subtitle = plugin
                        .origin
                        .as_ref()
                        .map(|o| o.repository.clone())
                        .unwrap_or_else(|| plugin.id.clone());
                    div()
                        .py(px(8.))
                        .when(index > 0, |el| el.border_t_1().border_color(t.divider))
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            Button::new(format!("plugin-row-{}", plugin.id))
                                .flex_1()
                                .min_w_0()
                                .p(px(4.))
                                .rounded(px(8.))
                                .flex()
                                .items_center()
                                .gap(px(10.))
                                .cursor_pointer()
                                .disabled(busy)
                                .hover(move |s| s.bg(t.surface2))
                                .child(
                                    div()
                                        .size(px(32.))
                                        .rounded(px(8.))
                                        .bg(t.surface2)
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .flex_shrink_0()
                                        .child(
                                            svg()
                                                .path("puzzle")
                                                .size(px(16.))
                                                .text_color(t.secondary),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .flex()
                                        .flex_col()
                                        .items_start()
                                        .gap(px(2.))
                                        .child(
                                            div()
                                                .flex()
                                                .items_baseline()
                                                .gap(px(6.))
                                                .child(
                                                    div()
                                                        .text_size(px(13.))
                                                        .font_weight(FontWeight::SEMIBOLD)
                                                        .text_color(t.text)
                                                        .child(plugin.name.clone()),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(px(11.))
                                                        .text_color(t.secondary)
                                                        .child(plugin.version.clone()),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(11.))
                                                .text_color(t.secondary)
                                                .text_ellipsis()
                                                .overflow_hidden()
                                                .whitespace_nowrap()
                                                .child(subtitle),
                                        ),
                                )
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.plugin_manager.candidate = Some(inspect_item.clone());
                                    this.plugin_manager.error_key.clear();
                                    cx.notify();
                                })),
                        )
                        .child(
                            self.usage_button(
                                format!("plugin-disable-{}", plugin.id),
                                self.text("subscriptionPlugin.disable"),
                                "",
                                false,
                            )
                            .disabled(busy)
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    this.plugin_manager.removing = Some(remove_item.clone());
                                    this.plugin_manager.error_key.clear();
                                    cx.notify();
                                },
                            )),
                        )
                        .child(
                            self.usage_button(
                                format!("plugin-connect-{}", plugin.id),
                                self.text("subscriptionPlugin.connect"),
                                "arrow-right",
                                true,
                            )
                            .disabled(busy)
                            .on_click(cx.listener(
                                move |this, _, window, cx| {
                                    this.connect_from_plugins(connect_id.clone(), window, cx)
                                },
                            )),
                        )
                }))
                .into_any_element()
        })
        .child(
            div()
                .pt(px(12.))
                .border_t_1()
                .border_color(t.divider)
                .flex()
                .items_center()
                .justify_between()
                .gap(px(10.))
                .child(
                    self.button(
                        "plugin-back",
                        self.text("auth.setup.back"),
                        "arrow-left",
                        false,
                    )
                    .disabled(busy)
                    .on_click(cx.listener(|this, _, window, cx| this.leave_plugins(window, cx))),
                )
                .child(if state.list_failed {
                    self.button(
                        "plugin-retry-list",
                        self.text("providerRuntime.retry"),
                        "refresh-cw",
                        false,
                    )
                    .disabled(busy)
                    .on_click(cx.listener(|this, _, _, cx| this.load_plugins(cx)))
                } else {
                    self.button(
                        "plugin-select-local",
                        self.text("subscriptionPlugin.select"),
                        "folder-open",
                        false,
                    )
                    .disabled(busy)
                    .on_click(
                        cx.listener(|this, _, window, cx| this.inspect_local_plugin(window, cx)),
                    )
                }),
        )
        .into_any_element()
    }
}
