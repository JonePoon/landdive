//! Settings drawer, full settings window (option A: temporary 920x520 resize of
//! the existing bar window with 160px left-rail navigation), and provider-agnostic
//! tab navigation.

use super::*;

pub(super) const FULL_SETTINGS_WIDTH: f32 = 920.0;
pub(super) const FULL_SETTINGS_HEIGHT: f32 = 520.0;
pub(super) const SETTINGS_RAIL_WIDTH: f32 = 160.0;
const SAVE_BAR_HEIGHT: f32 = 32.0;

/// Snapshot of bar state taken before entering the 920x520 full settings window,
/// restored verbatim on close so we never collapse a previously expanded bar.
#[derive(Clone, Copy, Debug)]
pub(super) struct FullSettingsRestore {
    pub was_expanded: bool,
    pub saved_pane: Option<BarPane>,
    pub saved_pos: Option<Pos2>,
}

#[derive(Default)]
struct SettingsUiFlags {
    save_immediate: bool,
    mark_debounced: bool,
    trigger_reload: bool,
    trigger_refresh_monitors: bool,
    refresh_audio: bool,
    trigger_llm_test: bool,
    trigger_preview_speak: bool,
    open_full: bool,
    close_full: bool,
}

/// All eight settings tabs stay reachable regardless of whether the active
/// provider is Skydive or a third-party multi-LLM provider. Entitlement locks
/// and enterprise `policy.toml` locks are surfaced inside panels, not hidden.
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

/// Left-rail 5 groups mapping 1:1 onto the existing eight `SettingsTab` tabs.
pub(super) fn settings_nav_groups() -> [(&'static str, &'static [SettingsTab]); 5] {
    [
        ("模型与规划", &[SettingsTab::Llm, SettingsTab::Planner]),
        (
            "语音与控制",
            &[SettingsTab::Audio, SettingsTab::Wake, SettingsTab::Actions],
        ),
        ("账户与权益", &[SettingsTab::Account]),
        ("通用设置", &[SettingsTab::General]),
        ("诊断", &[SettingsTab::Diagnostics]),
    ]
}

fn settings_tab_label(tab: SettingsTab, actions_count: usize) -> String {
    match tab {
        SettingsTab::Llm => "模型配置".into(),
        SettingsTab::Account => "账号".into(),
        SettingsTab::Audio => "语音与播报".into(),
        SettingsTab::General => "常规设置".into(),
        SettingsTab::Wake => "唤醒词".into(),
        SettingsTab::Actions => format!("快捷动作 ({actions_count})"),
        SettingsTab::Planner => "规划器".into(),
        SettingsTab::Diagnostics => "诊断".into(),
    }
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
    pub(super) fn open_full_settings(&mut self, ctx: &egui::Context) {
        if self.full_settings.is_some() {
            return;
        }
        let saved_pos = ctx.input(|i| i.viewport().outer_rect.map(|rect| rect.min));
        self.full_settings = Some(FullSettingsRestore {
            was_expanded: self.state.expanded,
            saved_pane: self.state.pane,
            saved_pos,
        });
        // Hide inline settings drawer so two settings views never show together.
        self.state.pane = None;
        self.requested_size = Vec2::ZERO;
        ctx.send_viewport_cmd(ViewportCommand::Focus);
        ctx.request_repaint();
    }

    pub(super) fn close_full_settings(&mut self, ctx: &egui::Context) {
        let Some(saved) = self.full_settings.take() else {
            return;
        };
        // Flush pending debounced edits so closing never silently drops them.
        self.flush_settings(ctx);
        self.state.expanded = saved.was_expanded;
        self.state.pane = saved.saved_pane;
        self.requested_size = Vec2::ZERO;
        if let Some(pos) = saved.saved_pos {
            ctx.send_viewport_cmd(ViewportCommand::OuterPosition(pos));
        }
        ctx.request_repaint();
    }

    pub(super) fn settings_ui(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, now: Instant) {
        let p = self.palette;
        let mut flags = SettingsUiFlags::default();

        Frame::new()
            .fill(p.log_bg)
            .stroke(Stroke::new(1.0, p.border))
            .corner_radius(CornerRadius::same(8))
            .inner_margin(Margin::symmetric(10, 8))
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);

                ui.horizontal_wrapped(|ui| {
                    normalize_settings_tab(&mut self.state.settings.tab);
                    for tab in visible_settings_tabs() {
                        let label = settings_tab_label(tab, self.state.settings.actions.len());
                        let active = self.state.settings.tab == tab;
                        let tint = if active {
                            p.accent_tint()
                        } else {
                            p.ghost_tint()
                        };
                        if button(ui, &label, tint, Lead::None, true, ButtonSpec::GHOST).clicked() {
                            self.state.settings.tab = tab;
                        }
                    }

                    if self.state.settings.tab == SettingsTab::Diagnostics {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            self.settings_diagnostics_header_hint(ui, &p);
                        });
                    }
                });

                self.settings_info_banner(ui, &p, &mut flags);

                let (sep, _) =
                    ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), Sense::hover());
                ui.painter().rect_filled(sep, 0.0, p.border);

                self.render_settings_scroll(
                    ui,
                    ctx,
                    now,
                    &mut flags,
                    SETTINGS_HEIGHT,
                    "settings_scroll",
                );

                self.render_settings_bottom_bar(ui, &p, &mut flags, true);
            });

        self.handle_settings_flags(ctx, now, flags);
    }

    /// Option A full settings window: 160px left rail (5 groups / 8 tabs), right
    /// scrolling content area, fixed bottom SaveStatus bar, and close/restore.
    pub(super) fn full_settings_ui(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        now: Instant,
    ) {
        let p = self.palette;
        let mut flags = SettingsUiFlags::default();
        ui.set_width(ui.available_width());
        ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);

        // High-risk confirmation must remain visible even from full settings.
        if self.state.pending_confirm.is_some() {
            self.confirm_banner_ui(ui, now);
        }

        normalize_settings_tab(&mut self.state.settings.tab);

        // Top title bar with explicit close/restore button.
        ui.horizontal(|ui| {
            ui.label(RichText::new("完整设置").size(14.0).strong().color(p.text));
            ui.label(
                RichText::new("关闭后自动还原悬浮条尺寸与位置")
                    .size(11.5)
                    .color(p.muted),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if button(
                    ui,
                    "完成",
                    p.primary_tint(),
                    Lead::None,
                    true,
                    ButtonSpec::GHOST,
                )
                .on_hover_text("保存待写入更改并关闭完整设置")
                .clicked()
                {
                    flags.close_full = true;
                }
            });
        });

        // Body row: 160px left rail + divider + right content area.
        let body_h = (ui.available_height() - SAVE_BAR_HEIGHT - 18.0).max(120.0);
        ui.horizontal(|ui| {
            ui.allocate_ui_with_layout(
                Vec2::new(SETTINGS_RAIL_WIDTH, body_h),
                Layout::top_down(Align::Min),
                |ui| {
                    Frame::new()
                        .fill(p.surface)
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(Margin::symmetric(8, 8))
                        .show(ui, |ui| {
                            ui.set_width(SETTINGS_RAIL_WIDTH - 16.0);
                            ui.set_min_height(body_h - 16.0);
                            ui.spacing_mut().item_spacing = Vec2::new(4.0, 4.0);
                            let visible = visible_settings_tabs();
                            for (group, items) in settings_nav_groups() {
                                ui.label(RichText::new(group).size(11.0).strong().color(p.muted));
                                for &tab in items {
                                    if !visible.contains(&tab) {
                                        continue;
                                    }
                                    let label =
                                        settings_tab_label(tab, self.state.settings.actions.len());
                                    let active = self.state.settings.tab == tab;
                                    let tint = if active {
                                        p.accent_tint()
                                    } else {
                                        p.ghost_tint()
                                    };
                                    if button(ui, &label, tint, Lead::None, true, ButtonSpec::GHOST)
                                        .clicked()
                                    {
                                        self.state.settings.tab = tab;
                                    }
                                }
                            }
                        });
                },
            );

            let (vline, _) = ui.allocate_exact_size(Vec2::new(1.0, body_h), Sense::hover());
            ui.painter().rect_filled(vline, 0.0, p.border);

            let right_w = ui.available_width().max(240.0);
            ui.allocate_ui_with_layout(
                Vec2::new(right_w, body_h),
                Layout::top_down(Align::Min),
                |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new(settings_tab_label(
                                self.state.settings.tab,
                                self.state.settings.actions.len(),
                            ))
                            .size(13.0)
                            .strong()
                            .color(p.text),
                        );
                        if self.state.settings.tab != SettingsTab::Diagnostics {
                            ui.label(
                                RichText::new("更改自动保存 · API Key 经 DPAPI 加密")
                                    .size(11.0)
                                    .color(p.muted),
                            );
                        } else {
                            self.settings_diagnostics_header_hint(ui, &p);
                        }
                    });

                    if self.state.enterprise_policy.is_active() {
                        self.settings_policy_card(ui, &p);
                    }

                    let scroll_h = (ui.available_height() - 6.0).max(80.0);
                    self.render_settings_scroll(
                        ui,
                        ctx,
                        now,
                        &mut flags,
                        scroll_h,
                        "full_settings_scroll",
                    );
                },
            );
        });

        // Fixed bottom SaveStatus bar (never scrolls away).
        self.render_settings_bottom_bar(ui, &p, &mut flags, false);

        self.handle_settings_flags(ctx, now, flags);
    }

    fn settings_diagnostics_header_hint(&self, ui: &mut egui::Ui, p: &Palette) {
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

    fn settings_policy_card(&self, ui: &mut egui::Ui, p: &Palette) {
        let summary_lines = self.state.enterprise_policy.summary_lines();
        Frame::new()
            .fill(p.warn_bg)
            .stroke(Stroke::new(1.5, p.amber))
            .corner_radius(CornerRadius::same(7))
            .inner_margin(Margin::symmetric(9, 7))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 3.0;
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("组织安全策略已生效（管理员只读锁定）")
                            .size(12.0)
                            .strong()
                            .color(p.amber),
                    );
                    crate::bar::widgets::policy_lock_note(ui, p, "locked_fields");
                });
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

    fn settings_info_banner(&self, ui: &mut egui::Ui, p: &Palette, _flags: &mut SettingsUiFlags) {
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
            self.settings_policy_card(ui, p);
        }
    }

    fn render_settings_scroll(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        now: Instant,
        flags: &mut SettingsUiFlags,
        scroll_height: f32,
        id_salt: &str,
    ) {
        let p = self.palette;
        ScrollArea::vertical()
            .id_salt(id_salt)
            .max_height(scroll_height)
            .min_scrolled_height(scroll_height)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing = Vec2::new(6.0, 7.0);
                match self.state.settings.tab {
                    SettingsTab::Llm => {
                        self.settings_llm_tab(
                            ui,
                            &p,
                            &mut flags.save_immediate,
                            &mut flags.mark_debounced,
                            &mut flags.trigger_llm_test,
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
                            &mut flags.save_immediate,
                            &mut flags.mark_debounced,
                            &mut flags.trigger_refresh_monitors,
                        );
                    }
                    SettingsTab::Account => {
                        self.settings_account_tab(ui, &p);
                    }
                    SettingsTab::Audio => {
                        self.settings_audio_tab(
                            ui,
                            &p,
                            &mut flags.save_immediate,
                            &mut flags.mark_debounced,
                            &mut flags.refresh_audio,
                            &mut flags.trigger_preview_speak,
                        );
                    }
                    SettingsTab::Wake => {
                        self.settings_wake_tab(
                            ui,
                            &p,
                            &mut flags.save_immediate,
                            &mut flags.mark_debounced,
                        );
                    }
                    SettingsTab::Actions => {
                        self.settings_actions_tab(ui, &p, &mut flags.save_immediate);
                    }
                    SettingsTab::Planner => {
                        self.settings_planner_tab(
                            ui,
                            &p,
                            &mut flags.save_immediate,
                            &mut flags.mark_debounced,
                        );
                    }
                    SettingsTab::Diagnostics => {
                        self.settings_diagnostics_tab(ui, ctx, &p, now);
                    }
                }
            });
    }

    fn render_settings_bottom_bar(
        &self,
        ui: &mut egui::Ui,
        p: &Palette,
        flags: &mut SettingsUiFlags,
        show_open_full: bool,
    ) {
        ui.separator();
        ui.horizontal(|ui| {
            ui.set_min_height(SAVE_BAR_HEIGHT - 8.0);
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
                    egui::Label::new(RichText::new(err.as_str()).size(11.0).color(p.red_text))
                        .truncate(),
                )
                .on_hover_text(err.as_str());
            } else {
                ui.label(
                    RichText::new("更改会自动保存到配置文件")
                        .size(11.0)
                        .color(p.muted),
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
                    flags.trigger_reload = true;
                }
                if show_open_full {
                    let open_full = button(
                        ui,
                        "打开完整设置 →",
                        p.primary_tint(),
                        Lead::None,
                        true,
                        ButtonSpec::GHOST,
                    )
                    .on_hover_text("在完整设置窗口中查看全部 8 项配置");
                    if open_full.clicked() {
                        flags.open_full = true;
                    }
                }
            });
        });
    }

    fn handle_settings_flags(&mut self, ctx: &egui::Context, now: Instant, flags: SettingsUiFlags) {
        if flags.trigger_refresh_monitors {
            self.dispatch(BarAction::RefreshMonitors);
        }
        if flags.refresh_audio {
            self.state.audio_devices_loading = true;
            self.dispatch(BarAction::RefreshAudioDevices);
        }
        if flags.trigger_reload {
            let reload_path = self.state.base_opts.resolve_reload_path();
            if let Some(cfg) = self.state.settings.reload_from_path(reload_path) {
                self.apply_saved_config(ctx, &cfg);
            }
        } else if flags.save_immediate {
            self.save_settings_now(ctx);
        } else if flags.mark_debounced {
            self.state.settings.mark_dirty(now);
            ctx.request_repaint_after(SETTINGS_DEBOUNCE);
        }
        if flags.trigger_llm_test {
            if self.state.settings.dirty_since.is_some() {
                self.save_settings_now(ctx);
            }
            let action = self.state.request_llm_test();
            self.dispatch(action);
        }
        if flags.trigger_preview_speak {
            let action = self.state.request_preview_speak();
            self.dispatch(action);
        }
        if flags.open_full {
            self.open_full_settings(ctx);
        }
        if flags.close_full {
            self.close_full_settings(ctx);
        }
    }
}

#[cfg(test)]
mod nav_tests {
    use super::*;

    #[test]
    fn settings_nav_groups_cover_all_eight_tabs_once() {
        let visible = visible_settings_tabs();
        assert_eq!(visible.len(), 8);
        let flattened: Vec<SettingsTab> = settings_nav_groups()
            .into_iter()
            .flat_map(|(_, items)| items.iter().copied())
            .collect();
        assert_eq!(flattened.len(), 8);
        for tab in visible {
            assert_eq!(
                flattened.iter().filter(|&&t| t == tab).count(),
                1,
                "{tab:?} must appear exactly once in left rail"
            );
        }
    }

    #[test]
    fn normalize_settings_tab_preserves_all_valid_tabs() {
        for tab in visible_settings_tabs() {
            let mut current = tab;
            normalize_settings_tab(&mut current);
            assert_eq!(current, tab);
        }
    }
}
