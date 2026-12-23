use super::*;

fn review_timing(
    ui: &mut egui::Ui,
    p: &Palette,
    interval: &mut u64,
    reports: &mut bool,
    save_immediate: &mut bool,
    mark_debounced: &mut bool,
) {
    ui.horizontal(|ui| {
        ui.label(RichText::new("复查间隔").size(12.0).color(p.muted));
        *mark_debounced |= ui
            .add(
                egui::DragValue::new(interval)
                    .range(PLANNER_INTERVAL)
                    .update_while_editing(false)
                    .suffix(" 秒"),
            )
            .on_hover_text("拖动或输入 5–3600 秒，修改实时生效。")
            .changed();
        for (secs, label) in [
            (5, "5 秒"),
            (15, "15 秒"),
            (30, "30 秒"),
            (60, "1 分钟"),
            (300, "5 分钟"),
        ] {
            if ui.selectable_value(interval, secs, label).changed() {
                *save_immediate = true;
            }
        }
    });
    *save_immediate |= ui
        .checkbox(
            reports,
            "在 Skydive 汇报进展时提前复查（最短间隔 5 秒）",
        )
        .changed();
    ui.label(
        RichText::new("时间调整实时生效。如需固定间隔，请关闭提前复查；手动输入的纠正指令仍会立即生效。")
            .size(12.0)
            .color(p.muted),
    );
}

impl BarApp {
    pub(super) fn planner_controls(&mut self, ui: &mut egui::Ui) {
        let Some(status) = &self.state.planner_status else {
            return;
        };
        let p = self.palette;
        let mut edit = false;
        ui.horizontal(|ui| {
            edit = ui
                .link(RichText::new("规划器").size(12.0).strong().color(p.accent))
                .on_hover_text("打开规划器面板")
                .clicked();
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                self.planner_pause_button(ui, status.paused);
                let interval = format!("{} 秒", status.interval_seconds);
                let hint = if status.review_on_report {
                    "收到进展汇报时可提前触发复查。"
                } else {
                    "进展汇报将等待下一次定时复查。"
                };
                edit |= action_button(ui, &p, &interval, p.ghost_tint(), true, ButtonSpec::CHIP)
                    .on_hover_text(format!("每 {interval} 复查一次。{hint} 点击修改。"))
                    .clicked();
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    let latest = status.activity.as_ref().and_then(|activity| {
                        activity.message.as_ref().or(activity.directive.as_ref())
                    });
                    let summary = latest.map_or(&status.text, |message| &message.text);
                    let text = RichText::new(summary).size(12.5).color(p.text);
                    if status.awaiting_reply {
                        ui.add(egui::Label::new(text).wrap());
                    } else {
                        ui.add(egui::Label::new(text).truncate())
                            .on_hover_text(summary);
                    }
                });
            });
        });
        if edit {
            self.state.expanded = true;
            self.set_pane(ui.ctx(), Some(BarPane::Planner));
        }
    }

    pub(super) fn settings_planner_tab(
        &mut self,
        ui: &mut egui::Ui,
        p: &Palette,
        save_immediate: &mut bool,
        mark_debounced: &mut bool,
    ) {
        let planner = &mut self.state.settings.planner;
        ui.label(
            RichText::new("上层 Codex 规划模型会接收你的文字指令、定期审阅共享画面并指导 Skydive 执行。每轮复查会消耗额外的账号额度。")
                .size(12.5)
                .color(p.text),
        );
        ui.horizontal(|ui| {
            if toggle_chip(ui, p, &mut planner.enabled, "启用规划器指导", true, false).clicked() {
                *save_immediate = true;
            }
            ui.label(
                RichText::new("模式、模型、加速与提示词将在下次连接时生效。")
                    .size(12.0)
                    .color(p.muted),
            );
        });
        *save_immediate |= ui
            .checkbox(
                &mut planner.use_audio_settings,
                "规划器模式下沿用常规麦克风、系统音频与唤醒词设置",
            )
            .on_hover_text("保持关闭则以纯文字模式启动，连接前仍可手动开启；音频仅发送给 Skydive。")
            .changed();
        ui.horizontal(|ui| {
            ui.label(RichText::new("模型").size(12.0).color(p.muted));
            *mark_debounced |= ui
                .add(TextEdit::singleline(&mut planner.model).desired_width(175.0))
                .changed();
        });
        ui.horizontal(|ui| {
            ui.label(RichText::new("推理强度").size(12.0).color(p.muted));
            *mark_debounced |= ui
                .add(
                    TextEdit::singleline(&mut planner.reasoning_effort)
                        .desired_width(70.0)
                        .hint_text("low"),
                )
                .on_hover_text(
                    "支持的取值取决于所选模型，例如 low、medium、high 或 xhigh。",
                )
                .changed();
            let mut fast = planner.fast_mode();
            if toggle_chip(ui, p, &mut fast, "极速加速 (Fast)", true, false)
                .on_hover_text(
                    "为规划器轮次启用优先处理通道：响应更快，但会消耗更多 Codex 额度。",
                )
                .clicked()
            {
                planner.set_fast_mode(fast);
                *save_immediate = true;
            }
        });
        review_timing(
            ui,
            p,
            &mut planner.interval_seconds,
            &mut planner.review_on_report,
            save_immediate,
            mark_debounced,
        );
        ui.label(
            RichText::new("规划器持久化元提示词")
                .size(12.0)
                .color(p.muted),
        );
        *mark_debounced |= ui
            .add(
                TextEdit::multiline(&mut planner.instructions)
                    .font(FontId::proportional(12.5))
                    .desired_rows(3)
                    .desired_width(f32::INFINITY)
                    .hint_text("填写优先级、阶段目标或此前尝试的经验教训…"),
            )
            .changed();
        ui.label(
            RichText::new("会话期间可打开「规划器」面板实时查看指令与进展汇报。")
                .size(12.0)
                .color(p.muted),
        );
    }

    pub(super) fn planner_pane_ui(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, now: Instant) {
        let p = self.palette;
        let mut save = false;
        let mut debounce = false;
        let mut defaults = false;
        Frame::new()
            .fill(p.log_bg)
            .stroke(Stroke::new(1.0, p.border))
            .corner_radius(CornerRadius::same(8))
            .inner_margin(Margin::symmetric(12, 10))
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new("规划器").size(14.0).strong().color(p.text));
                    if let Some(status) = &self.state.planner_status {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            self.planner_pause_button(ui, status.paused);
                            defaults = action_button(
                                ui,
                                &p,
                                "默认设置",
                                p.ghost_tint(),
                                true,
                                ButtonSpec::CHIP,
                            )
                            .on_hover_text("配置下次连接使用的模型、元提示词与音频选项")
                            .clicked();
                            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&status.model).size(12.0).color(p.muted),
                                    )
                                    .truncate(),
                                )
                                .on_hover_text(&status.model);
                            });
                        });
                    } else {
                        let label = if self.state.live_planner == Some(true) {
                            "正在连接…"
                        } else {
                            "将在下次连接生效"
                        };
                        ui.label(RichText::new(label).size(12.0).color(p.muted));
                    }
                });
                if let Some(status) = &self.state.planner_status {
                    if status
                        .activity
                        .as_ref()
                        .is_none_or(|activity| activity.directive.is_none())
                    {
                        let color = if status.paused || status.awaiting_reply {
                            p.amber
                        } else {
                            p.accent
                        };
                        ui.add(
                            egui::Label::new(
                                RichText::new(&status.text).strong().size(13.0).color(color),
                            )
                            .wrap(),
                        );
                    }
                    if let Some(activity) = &status.activity {
                        activity_ui(ui, &p, activity);
                    }
                    ui.separator();
                    let settings = &self.state.settings;
                    let saved = settings.base_config.planner.as_ref().map_or_else(
                        || PlannerConfig::default().interval_seconds,
                        |p| p.interval_seconds,
                    );
                    let previous = if settings.dirty_since.is_some()
                        && settings.planner.interval_seconds != saved
                    {
                        settings.planner.interval_seconds
                    } else {
                        status.interval_seconds
                    };
                    let earlier = status.review_on_report;
                    let mut seconds = previous;
                    let mut reports = earlier;
                    review_timing(ui, &p, &mut seconds, &mut reports, &mut save, &mut debounce);
                    if previous != seconds || earlier != reports {
                        let change = if previous != seconds {
                            ReviewChange::IntervalSeconds(seconds)
                        } else {
                            ReviewChange::ReviewOnReport(reports)
                        };
                        self.edit_review_timing(change);
                    }
                } else {
                    ScrollArea::vertical()
                        .id_salt("planner_defaults")
                        .max_height(SETTINGS_HEIGHT)
                        .show(ui, |ui| {
                            self.settings_planner_tab(ui, &p, &mut save, &mut debounce)
                        });
                }
                if let SaveStatus::Error(error) = &self.state.settings.status {
                    ui.label(RichText::new(error).size(11.5).color(p.red_text));
                }
            });
        if save {
            self.save_settings_now(ctx);
        } else if debounce {
            self.state.settings.mark_dirty(now);
            ctx.request_repaint_after(SETTINGS_DEBOUNCE);
        }
        if defaults {
            self.state.settings.tab = SettingsTab::Planner;
            self.set_pane(ctx, Some(BarPane::Settings));
        }
    }

    fn planner_pause_button(&self, ui: &mut egui::Ui, paused: bool) {
        let (label, command) = if paused {
            ("继续", "/planner resume")
        } else {
            ("暂停", "/planner pause")
        };
        if action_button(
            ui,
            &self.palette,
            label,
            self.palette.secondary_tint(),
            true,
            ButtonSpec::CHIP,
        )
        .clicked()
        {
            self.dispatch(BarAction::SendText(command.into()));
        }
    }

    fn edit_review_timing(&mut self, change: ReviewChange) {
        let settings = &mut self.state.settings;
        settings
            .planner
            .apply_review_change(change)
            .expect("UI constrains review timing");
        let defaults = PlannerConfig::default();
        let planner = settings.base_config.planner.as_ref().unwrap_or(&defaults);
        // Picking the saved value can still replace a CLI or session override.
        let saved = match change {
            ReviewChange::IntervalSeconds(seconds) => planner.interval_seconds == seconds,
            ReviewChange::ReviewOnReport(enabled) => planner.review_on_report == enabled,
        };
        if saved {
            self.dispatch(BarAction::PlannerReview(change));
        }
    }
}

fn activity_ui(ui: &mut egui::Ui, p: &Palette, activity: &crate::session::PlannerActivity) {
    let row = |ui: &mut egui::Ui, label: &str, text: &str, color| {
        let mut line = egui::text::LayoutJob::default();
        line.append(
            label,
            0.0,
            egui::TextFormat::simple(FontId::proportional(12.0), color),
        );
        line.append(
            text,
            9.0,
            egui::TextFormat::simple(FontId::proportional(13.0), p.text),
        );
        ui.add(egui::Label::new(line).wrap());
    };
    ScrollArea::vertical()
        .id_salt("planner_activity")
        .max_height(180.0)
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            row(ui, "目标", &activity.goal, p.muted);
            if let Some(update) = &activity.latest_update {
                row(ui, "最新输入", update, p.muted);
            }
            let mut dispatch = |label: &str, msg: &crate::session::PlannerMessage| {
                let (receipt, color) = if msg.accepted {
                    ("已接收", p.ok)
                } else {
                    ("等待回执", p.amber)
                };
                row(ui, &format!("{label} · {receipt}"), &msg.text, color);
            };
            if let Some(directive) = &activity.directive {
                dispatch(
                    &format!("指令 #{}", activity.directive_number),
                    directive,
                );
            }
            if let Some(message) = &activity.message {
                dispatch("消息", message);
            }
            for report in &activity.reports {
                row(
                    ui,
                    &format!("Skydive · #{}", report.directive_number),
                    &report.text,
                    p.accent,
                );
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    fn draw(app: &mut BarApp, ctx: &egui::Context, events: Vec<egui::Event>) -> egui::FullOutput {
        let width = expanded_bar_width(app.state.base_opts.mode) - 34.0;
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                Pos2::ZERO,
                Vec2::new(width, 900.0),
            )),
            events,
            ..Default::default()
        };
        let mut frame = ctx.run_ui(input, |ui| {
            ui.spacing_mut().item_spacing = Vec2::splat(8.0);
            app.expanded_ui(ui, ctx, Instant::now());
        });
        frame.textures_delta.clear();
        frame
    }

    fn click(app: &mut BarApp, ctx: &egui::Context, label: &str) {
        let pos = draw(app, ctx, vec![])
            .shapes
            .iter()
            .find_map(|shape| {
                if let egui::Shape::Text(text) = &shape.shape
                    && text.galley.text() == label
                {
                    let rect = text.visual_bounding_rect();
                    assert!(shape.clip_rect.contains(rect.center()), "Clipped {label}");
                    Some(rect.center())
                } else {
                    None
                }
            })
            .unwrap_or_else(|| panic!("Missing {label}"));
        for pressed in [true, false] {
            draw(
                app,
                ctx,
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: Default::default(),
                    },
                ],
            );
        }
    }

    #[test]
    fn planner_pane_edits_defaults_and_controls_the_active_session() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut opts = Options::parse_from(["freefall", "--bar", "--planner-interval", "42"]);
        opts.load_session_config_in(Some(dir.path()))?;
        let path = opts.save_config_path()?;
        let ctx = egui::Context::default();
        let logo = ctx.load_texture(
            "wordmark",
            load_wordmark(BarTheme::Dark)?,
            Default::default(),
        );
        let (tx, mut actions) = mpsc::unbounded_channel();
        let mut app = BarApp::new(
            opts,
            logo.clone(),
            logo.clone(),
            logo,
            tx,
            mpsc::unbounded_channel().1,
            Arc::default(),
            None,
            None,
            TrayHandle::disabled(),
        );
        configure_visuals(&ctx, &app.palette);
        app.state.expanded = true;
        click(&mut app, &ctx, "规划器");
        assert_eq!(app.state.pane, Some(BarPane::Planner));
        click(&mut app, &ctx, "启用规划器指导");
        assert!(app.state.base_opts.planner_enabled());
        assert!(!app.state.session_options(None).mic());
        click(&mut app, &ctx, "极速加速 (Fast)");
        let saved_fast = ConfigFile::load_from_path(&path)?;
        let saved_planner = saved_fast.planner.as_ref().unwrap();
        assert!(saved_planner.fast_mode());
        assert_eq!(saved_planner.request_service_tier(), Some("priority"));
        app.state
            .apply_event(SessionEvent::State(ConnectionState::Connected));
        app.state.apply_event(SessionEvent::Planner(PlannerStatus {
            model: "a".repeat(128),
            activity: None,
            text: "Waiting for a typed goal.".into(),
            paused: false,
            awaiting_reply: false,
            interval_seconds: 42,
            review_on_report: true,
        }));
        app.state
            .apply_event(SessionEvent::PlannerActivity(Box::new(
                crate::session::PlannerActivity {
                    goal: "Check the queue".into(),
                    latest_update: None,
                    directive_number: 2,
                    directive: Some(crate::session::PlannerMessage {
                        text: "Read the first row".into(),
                        accepted: true,
                    }),
                    message: None,
                    reports: vec![crate::session::PlannerReport {
                        directive_number: 1,
                        text: "Two queues".into(),
                    }],
                },
            )));
        let frame = draw(&mut app, &ctx, vec![]);
        for label in ["指令 #2 · 已接收", "Skydive · #1"] {
            assert!(
                frame.shapes.iter().any(|shape| matches!(&shape.shape,
                    egui::Shape::Text(text) if text.galley.text().contains(label)
                        && shape.clip_rect.contains(text.visual_bounding_rect().center())
                )),
                "Missing {label}"
            );
        }
        while actions.try_recv().is_ok() {}
        click(&mut app, &ctx, "15 秒");
        assert!(matches!(
            actions.try_recv(),
            Ok(BarAction::PlannerReview(ReviewChange::IntervalSeconds(15)))
        ));
        app.state
            .apply_event(SessionEvent::PlannerReview(ReviewChange::IntervalSeconds(
                15,
            )));
        click(&mut app, &ctx, "1 分钟");
        let saved = ConfigFile::load_from_path(&path)?;
        assert_eq!(saved.planner.unwrap().interval_seconds, 60);
        while actions.try_recv().is_ok() {}
        click(&mut app, &ctx, "暂停");
        assert!(
            matches!(actions.try_recv(), Ok(BarAction::SendText(cmd)) if cmd == "/planner pause")
        );
        click(&mut app, &ctx, "默认设置");
        assert_eq!(app.state.pane, Some(BarPane::Settings));
        assert_eq!(app.state.settings.tab, SettingsTab::Planner);
        Ok(())
    }
}
