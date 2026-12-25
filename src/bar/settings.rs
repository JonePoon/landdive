//! Settings drawer UI and provider-independent tab navigation.
//!
//! Extracted from `bar.rs` so navigation visibility and save-status chrome can
//! be tested and maintained without growing the floating-bar monolith.

use super::*;

/// All eight settings tabs stay reachable regardless of whether the active
/// provider is Skydive or a third-party multi-LLM provider. Entitlement locks
/// and enterprise `policy.toml` locks belong inside the panels, not by hiding
/// navigation entries.
pub(super) fn visible_settings_tabs() -> Vec<SettingsTab> {
    vec![
        SettingsTab::Llm,
        SettingsTab::Account,
        SettingsTab::Audio,
        SettingsTab::General,
        SettingsTab::Wake,
        SettingsTab::Actions,
        SettingsTab::Planner,
        SettingsTab::Diagnostics,
    ]
}

/// Keep the selected tab valid using the single shared visibility list so
/// external navigation is not clobbered back to Llm on the next frame.
pub(super) fn normalize_settings_tab(tab: &mut SettingsTab) {
    let visible = visible_settings_tabs();
    if !visible.contains(tab) {
        *tab = SettingsTab::Llm;
    }
}

impl BarApp {
    pub(super) fn settings_ui(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, now: Instant) {
        let p = self.palette;
        let mut save_immediate = false;
        let mut mark_debounced = false;
        let mut trigger_reload = false;
        let mut trigger_refresh_monitors = false;
        let mut refresh_audio = false;
        let mut trigger_llm_test = false;
        let mut trigger_preview_speak = false;

        Frame::new()
            .fill(p.log_bg)
            .stroke(Stroke::new(1.0, p.border))
            .corner_radius(CornerRadius::same(8))
            .inner_margin(Margin::symmetric(10, 8))
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);

                // Tab bar + Reload + Save status (simplified 4-tab layout for custom LLM mode)
                ui.horizontal_wrapped(|ui| {
                    normalize_settings_tab(&mut self.state.settings.tab);
                    let actions_label = format!("快捷动作 ({})", self.state.settings.actions.len());
                    let tabs: Vec<(SettingsTab, &str)> = visible_settings_tabs()
                        .into_iter()
                        .map(|tab| {
                            let label = match tab {
                                SettingsTab::Llm => "模型配置",
                                SettingsTab::Account => "账号",
                                SettingsTab::Audio => "语音与播报",
                                SettingsTab::General => "常规设置",
                                SettingsTab::Wake => "唤醒词",
                                SettingsTab::Actions => actions_label.as_str(),
                                SettingsTab::Planner => "规划器",
                                SettingsTab::Diagnostics => "诊断",
                            };
                            (tab, label)
                        })
                        .collect();
                    for (tab, label) in tabs {
                        let active = self.state.settings.tab == tab;
                        let tint = if active {
                            p.accent_tint()
                        } else {
                            p.ghost_tint()
                        };
                        if button(ui, label, tint, Lead::None, true, ButtonSpec::GHOST).clicked() {
                            self.state.settings.tab = tab;
                        }
                    }

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if self.state.settings.tab == SettingsTab::Diagnostics {
                            if self.state.diagnostics.running {
                                ui.label(RichText::new("检测中…").size(11.0).color(p.amber));
                            } else if let Some(report) = &self.state.diagnostics.report {
                                let counts = report.counts();
                                let (summary, color) = if counts.error > 0 {
                                    (format!("{} 项错误", counts.error), p.red_text)
                                } else if counts.warn > 0 {
                                    (format!("{} 项警告", counts.warn), p.amber)
                                } else {
                                    ("全部通过".into(), p.ok)
                                };
                                ui.label(RichText::new(summary).size(11.0).color(color));
                            }
                        }
                    });
                });

                // Config file path & inline error banner (shown for config tabs)
                if self.state.settings.tab != SettingsTab::Diagnostics {
                    if let Some(path) = &self.state.settings.path {
                        let short = display_path(path);
                        let note = match &self.state.settings.loaded_from {
                            Some(loaded) if loaded != path => {
                                format!("已加载 {} — 修改将保存至 {short}", display_path(loaded))
                            }
                            _ => short,
                        };
                        ui.label(RichText::new(note).size(11.0).color(p.muted))
                            .on_hover_text(path.display().to_string());
                    }
                    let cli_overrides = self.state.base_opts.cli_config_override_flags();
                    if !cli_overrides.is_empty() {
                        let list = cli_overrides.join(", ");
                        ui.label(
                            RichText::new(format!("本次启动包含命令行临时覆盖参数（{list}）。"))
                                .size(11.0)
                                .color(p.amber),
                        );
                    }
                    if let SaveStatus::Error(err) = &self.state.settings.status {
                        ui.label(RichText::new(err).size(11.5).color(p.red_text));
                    }
                }

                if self.state.enterprise_policy.is_active() {
                    let summary_lines = self.state.enterprise_policy.summary_lines();
                    Frame::new()
                        .fill(p.warn_bg)
                        .stroke(Stroke::new(1.5, p.amber))
                        .corner_radius(CornerRadius::same(7))
                        .inner_margin(Margin::symmetric(9, 7))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.spacing_mut().item_spacing.y = 3.0;
                            ui.label(
                                RichText::new("组织安全策略已生效（管理员只读锁定）")
                                    .size(12.0)
                                    .strong()
                                    .color(p.amber),
                            );
                            for line in summary_lines {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(format!("• {line}")).size(11.0).color(p.text),
                                    )
                                    .wrap(),
                                );
                            }
                        });
                }

                let (sep, _) =
                    ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), Sense::hover());
                ui.painter().rect_filled(sep, 0.0, p.border);

                ScrollArea::vertical()
                    .id_salt("settings_scroll")
                    .max_height(SETTINGS_HEIGHT)
                    .min_scrolled_height(SETTINGS_HEIGHT)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(6.0, 7.0);
                        match self.state.settings.tab {
                            SettingsTab::Llm => {
                                self.settings_llm_tab(
                                    ui,
                                    &p,
                                    &mut save_immediate,
                                    &mut mark_debounced,
                                    &mut trigger_llm_test,
                                );
                            }
                            SettingsTab::General => {
                                #[cfg(target_os = "linux")]
                                if self.state.compositor == Compositor::X11 {
                                    self.reply_settings(ui);
                                }
                                self.settings_general_tab(
                                    ui,
                                    &p,
                                    &mut save_immediate,
                                    &mut mark_debounced,
                                    &mut trigger_refresh_monitors,
                                );
                            }
                            SettingsTab::Account => {
                                self.settings_account_tab(ui, &p);
                            }
                            SettingsTab::Audio => {
                                self.settings_audio_tab(
                                    ui,
                                    &p,
                                    &mut save_immediate,
                                    &mut mark_debounced,
                                    &mut refresh_audio,
                                    &mut trigger_preview_speak,
                                );
                            }
                            SettingsTab::Wake => {
                                self.settings_wake_tab(
                                    ui,
                                    &p,
                                    &mut save_immediate,
                                    &mut mark_debounced,
                                );
                            }
                            SettingsTab::Actions => {
                                self.settings_actions_tab(ui, &p, &mut save_immediate);
                            }
                            SettingsTab::Planner => {
                                self.settings_planner_tab(
                                    ui,
                                    &p,
                                    &mut save_immediate,
                                    &mut mark_debounced,
                                );
                            }
                            SettingsTab::Diagnostics => {
                                self.settings_diagnostics_tab(ui, ctx, &p, now);
                            }
                        }
                    });

                // Fixed bottom save-status bar so debounced/immediate saves are
                // always visible instead of only a transient header label.
                ui.separator();
                ui.horizontal(|ui| {
                    let (status_text, status_color) = match &self.state.settings.status {
                        SaveStatus::Clean => ("自动保存", p.muted),
                        SaveStatus::Pending => ("保存中…", p.amber),
                        SaveStatus::Saved => ("已保存", p.ok),
                        SaveStatus::Error(_) => ("保存失败", p.red_text),
                    };
                    ui.label(
                        RichText::new(status_text)
                            .size(11.5)
                            .strong()
                            .color(status_color),
                    );
                    if let SaveStatus::Error(err) = &self.state.settings.status {
                        ui.add(
                            egui::Label::new(
                                RichText::new(err.as_str()).size(11.0).color(p.red_text),
                            )
                            .truncate(),
                        )
                        .on_hover_text(err.as_str());
                    } else {
                        ui.label(
                            RichText::new("更改会自动保存到配置文件")
                                .size(11.0)
                                .color(p.faint),
                        );
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let reload = button(
                            ui,
                            "重新加载",
                            p.ghost_tint(),
                            Lead::None,
                            true,
                            ButtonSpec::GHOST,
                        )
                        .on_hover_text("从磁盘重新读取配置文件");
                        if reload.clicked() {
                            trigger_reload = true;
                        }
                    });
                });
            });

        if trigger_refresh_monitors {
            self.dispatch(BarAction::RefreshMonitors);
        }
        if refresh_audio {
            self.state.audio_devices_loading = true;
            self.dispatch(BarAction::RefreshAudioDevices);
        }
        if trigger_reload {
            let reload_path = self.state.base_opts.resolve_reload_path();
            if let Some(cfg) = self.state.settings.reload_from_path(reload_path) {
                self.apply_saved_config(ctx, &cfg);
            }
        } else if save_immediate {
            self.save_settings_now(ctx);
        } else if mark_debounced {
            self.state.settings.mark_dirty(now);
            ctx.request_repaint_after(SETTINGS_DEBOUNCE);
        }
        if trigger_llm_test {
            if self.state.settings.dirty_since.is_some() {
                self.save_settings_now(ctx);
            }
            let action = self.state.request_llm_test();
            self.dispatch(action);
        }
        if trigger_preview_speak {
            let action = self.state.request_preview_speak();
            self.dispatch(action);
        }
    }
}
