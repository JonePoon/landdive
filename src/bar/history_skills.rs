//! 模块化拆分的「任务历史」与「Visual Skills 技能库」抽屉 UI 及状态操作。

use super::widgets::{license_lock_badge, policy_lock_note, should_show_license_lock};
use super::*;

const SKILLS_HEIGHT: f32 = 260.0;

/// 「+ 新建技能」折叠表单草稿状态。
#[derive(Clone, Debug)]
pub struct SkillCreatorState {
    pub open: bool,
    pub name: String,
    pub description: String,
    pub prompt: String,
    pub mode: AgentMode,
    pub tags: String,
    pub error: Option<String>,
}

impl Default for SkillCreatorState {
    fn default() -> Self {
        Self {
            open: false,
            name: String::new(),
            description: String::new(),
            prompt: String::new(),
            mode: AgentMode::Guide,
            tags: String::new(),
            error: None,
        }
    }
}

impl SkillCreatorState {
    fn clear_draft(&mut self) {
        self.name.clear();
        self.description.clear();
        self.prompt.clear();
        self.tags.clear();
        self.error = None;
        self.open = false;
    }
}

/// 将技能定义中的模式文本映射为 [`AgentMode`]。
pub(super) fn parse_skill_mode(raw: &str) -> Option<AgentMode> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "drive" | "auto" | "自动操控" | "自动操控 (drive)" => Some(AgentMode::Drive),
        "guide" | "annotate" | "仅标注指导" | "仅标注指导 (guide)" => Some(AgentMode::Guide),
        "dry-run" | "dry_run" | "dryrun" | "演练预览" | "演练预览 (dry-run)" => {
            Some(AgentMode::DryRun)
        }
        _ => None,
    }
}

/// 将 [`AgentMode`] 转为规范技能模式键名。
pub(super) fn skill_mode_key(mode: AgentMode) -> &'static str {
    match mode {
        AgentMode::Drive => "drive",
        AgentMode::Guide => "guide",
        AgentMode::DryRun => "dry-run",
    }
}

/// 按逗号/分号拆分标签输入文本并去空白。
pub(super) fn parse_skill_tags(raw: &str) -> Vec<String> {
    let mut tags = Vec::new();
    for piece in raw.split([',', '，', ';', '；']) {
        let trimmed = piece.trim();
        if !trimmed.is_empty() && !tags.iter().any(|t: &String| t.eq_ignore_ascii_case(trimmed)) {
            tags.push(trimmed.to_owned());
        }
    }
    tags
}

/// 按空格分词对技能名称、简介、指令、模式与标签执行大小写不敏感匹配。
pub(super) fn skill_matches_query(skill: &VisualSkill, query: &str) -> bool {
    let tokens: Vec<String> = query
        .split_whitespace()
        .map(str::to_ascii_lowercase)
        .collect();
    if tokens.is_empty() {
        return true;
    }
    let name = skill.name.to_ascii_lowercase();
    let desc = skill.description.to_ascii_lowercase();
    let prompt = skill.prompt.to_ascii_lowercase();
    let mode = skill.mode.to_ascii_lowercase();
    let id = skill.id.to_ascii_lowercase();
    let tags: Vec<String> = skill.tags.iter().map(|t| t.to_ascii_lowercase()).collect();

    tokens.iter().all(|tok| {
        name.contains(tok)
            || desc.contains(tok)
            || prompt.contains(tok)
            || mode.contains(tok)
            || id.contains(tok)
            || tags.iter().any(|t| t.contains(tok))
    })
}

fn preview_prompt(prompt: &str, max_chars: usize) -> String {
    let collapsed = prompt.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = collapsed.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

fn badge_pill(ui: &mut egui::Ui, text: &str, tint: Tint) {
    Frame::new()
        .fill(tint.fill)
        .stroke(Stroke::new(1.0, tint.stroke))
        .corner_radius(CornerRadius::same(4))
        .inner_margin(Margin::symmetric(5, 1))
        .show(ui, |ui| {
            ui.label(RichText::new(text).size(10.5).strong().color(tint.text));
        });
}

impl BarState {
    pub fn open_skills_pane(&mut self) {
        self.pane = Some(BarPane::Skills);
        self.refresh_skills();
    }

    pub fn refresh_skills(&mut self) {
        self.skills_records = crate::skills::load_all_skills();
        self.skills_loaded = true;
    }

    pub fn save_task_as_skill(&mut self, goal: &str, mode: &str) -> Result<VisualSkill> {
        match crate::skills::create_skill_from_task(goal, mode) {
            Ok(skill) => {
                self.refresh_skills();
                let msg = format!("已存为自定义技能「{}」", skill.name);
                self.status_line = msg.clone();
                self.status_tone = Tone::Info;
                self.push_log(LogKind::Status, msg);
                Ok(skill)
            }
            Err(err) => {
                let msg = format!("存为技能失败：{err:#}");
                self.status_line = msg.clone();
                self.status_tone = Tone::Warning;
                self.push_log(LogKind::Warning, msg);
                Err(err)
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn save_task_as_skill_in_path(
        &mut self,
        path: &Path,
        goal: &str,
        mode: &str,
    ) -> Result<VisualSkill> {
        match crate::skills::create_skill_from_task_in_path(path, goal, mode) {
            Ok(skill) => {
                let custom = crate::skills::load_custom_skills_from_path(path);
                self.skills_records =
                    crate::skills::merge_skills(custom, crate::skills::builtin_skills());
                self.skills_loaded = true;
                let msg = format!("已存为自定义技能「{}」", skill.name);
                self.status_line = msg.clone();
                self.status_tone = Tone::Info;
                self.push_log(LogKind::Status, msg);
                Ok(skill)
            }
            Err(err) => {
                let msg = format!("存为技能失败：{err:#}");
                self.status_line = msg.clone();
                self.status_tone = Tone::Warning;
                self.push_log(LogKind::Warning, msg);
                Err(err)
            }
        }
    }

    pub fn create_skill_from_draft(&mut self) -> Result<VisualSkill> {
        let skill = VisualSkill {
            id: String::new(),
            name: self.skill_creator.name.trim().to_owned(),
            description: self.skill_creator.description.trim().to_owned(),
            prompt: self.skill_creator.prompt.trim().to_owned(),
            mode: skill_mode_key(self.skill_creator.mode).to_owned(),
            tags: parse_skill_tags(&self.skill_creator.tags),
            builtin: false,
            verified: false,
            signature: None,
            updated_at_unix: 0,
        };
        match crate::skills::upsert_custom_skill(skill) {
            Ok(saved) => {
                self.skill_creator.clear_draft();
                self.refresh_skills();
                let msg = format!("已新建自定义技能「{}」", saved.name);
                self.status_line = msg.clone();
                self.status_tone = Tone::Info;
                self.push_log(LogKind::Status, msg);
                Ok(saved)
            }
            Err(err) => {
                let msg = format!("{err:#}");
                self.skill_creator.error = Some(msg.clone());
                self.status_line = format!("保存技能失败：{msg}");
                self.status_tone = Tone::Warning;
                Err(err)
            }
        }
    }

    pub fn delete_skill_by_id(&mut self, id: &str, name: &str) {
        match crate::skills::delete_custom_skill(id) {
            Ok(true) => {
                self.refresh_skills();
                let msg = format!("已删除自定义技能「{name}」");
                self.status_line = msg.clone();
                self.status_tone = Tone::Info;
                self.push_log(LogKind::Status, msg);
            }
            Ok(false) => {
                let msg = format!("技能「{name}」为内置只读技能或已不存在，无法删除");
                self.status_line = msg.clone();
                self.status_tone = Tone::Warning;
                self.push_log(LogKind::Warning, msg);
            }
            Err(err) => {
                let msg = format!("删除技能失败：{err:#}");
                self.status_line = msg.clone();
                self.status_tone = Tone::Error;
                self.push_log(LogKind::Error, msg);
            }
        }
    }

    /// 一键执行技能：若技能指定模式且未被企业策略锁定则先同步切换模式，再填入指令并启动/发送会话。
    pub fn execute_skill(&mut self, skill: &VisualSkill) -> Vec<BarAction> {
        let mut actions = Vec::new();
        let trimmed_prompt = skill.prompt.trim();
        if trimmed_prompt.is_empty() {
            return actions;
        }

        if let Some(target_mode) = parse_skill_mode(&skill.mode) {
            if let Some(locked_mode) = self.enterprise_policy.force_agent_mode {
                if locked_mode != target_mode {
                    let msg = format!(
                        "技能「{}」推荐 {} 模式，已按组织安全策略保持 {} 模式",
                        skill.name,
                        target_mode.short_label(),
                        locked_mode.short_label()
                    );
                    self.push_log(LogKind::Warning, msg);
                }
            } else if self.settings.llm.agent_mode != target_mode
                && let Some(cfg_action) = self.set_agent_mode(target_mode)
            {
                actions.push(cfg_action);
            }
        }

        self.prompt_draft = trimmed_prompt.to_owned();
        self.reset_prompt_history_navigation();
        if !self.is_active() && !self.ensure_llm_ready() {
            return actions;
        }
        if let Some(run_action) = self.submit_prompt() {
            actions.push(run_action);
        }
        actions
    }
}

impl BarApp {
    pub(super) fn history_drawer_ui(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        if !self.state.history_loaded {
            self.state.refresh_history();
        }
        let p = self.palette;
        let has_records = !self.state.history_records.is_empty();
        let mut refresh_clicked = false;
        let mut clear_clicked = false;
        let mut rerun_goal: Option<String> = None;
        let mut copy_goal: Option<String> = None;
        let mut save_as_skill: Option<(String, String)> = None;

        Frame::new()
            .fill(p.log_bg)
            .stroke(Stroke::new(1.0, p.border))
            .corner_radius(CornerRadius::same(8))
            .inner_margin(Margin::symmetric(10, 8))
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 6.0;

                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!(
                            "任务历史（最近 {} 条）",
                            self.state.history_records.len()
                        ))
                        .size(11.5)
                        .color(p.muted),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        let clear_tint = if has_records {
                            p.danger_tint()
                        } else {
                            p.disabled(p.ghost_tint())
                        };
                        if button(
                            ui,
                            "清空历史",
                            clear_tint,
                            Lead::None,
                            has_records,
                            ButtonSpec::TINY,
                        )
                        .on_hover_text("清空本地持久化的全部任务历史记录")
                        .clicked()
                        {
                            clear_clicked = true;
                        }
                        if button(
                            ui,
                            "刷新",
                            p.ghost_tint(),
                            Lead::None,
                            true,
                            ButtonSpec::TINY,
                        )
                        .on_hover_text("重新从本地历史文件加载最新 50 条记录")
                        .clicked()
                        {
                            refresh_clicked = true;
                        }
                    });
                });

                let (sep, _) =
                    ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), Sense::hover());
                ui.painter().rect_filled(sep, 0.0, p.border);

                ScrollArea::vertical()
                    .id_salt("history_scroll")
                    .max_height(HISTORY_HEIGHT)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 6.0;
                        if self.state.history_records.is_empty() {
                            ui.label(
                                RichText::new("暂无任务历史记录，完成任务后会自动保存到本地。")
                                    .size(12.0)
                                    .color(p.muted),
                            );
                        }
                        for (idx, record) in self.state.history_records.iter().enumerate() {
                            let (badge_label, badge_tint) = match record.outcome {
                                TaskOutcome::Completed => ("已完成", p.ok_tint()),
                                TaskOutcome::Stopped => ("已停止", p.warning_tint()),
                                TaskOutcome::Failed => ("失败", p.error_tint()),
                            };
                            let total_tokens =
                                record.input_tokens.saturating_add(record.output_tokens);
                            let duration_text = format_duration_ms(record.duration_ms);
                            let cost_text = format_cost_usd(record.estimated_cost_usd);
                            let model_label = if record.model.trim().is_empty() {
                                "未知模型"
                            } else {
                                record.model.as_str()
                            };
                            let mode_label = if record.mode.trim().is_empty() {
                                "Drive"
                            } else {
                                record.mode.as_str()
                            };

                            Frame::new()
                                .fill(p.surface)
                                .stroke(Stroke::new(1.0, p.border))
                                .corner_radius(CornerRadius::same(7))
                                .inner_margin(Margin::symmetric(8, 6))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);

                                    ui.horizontal(|ui| {
                                        badge_pill(ui, badge_label, badge_tint);
                                        ui.label(
                                            RichText::new(format!("{model_label} · {mode_label}"))
                                                .size(11.0)
                                                .color(p.muted),
                                        );
                                        ui.with_layout(
                                            Layout::right_to_left(Align::Center),
                                            |ui| {
                                                ui.spacing_mut().item_spacing.x = 4.0;
                                                let can_rerun = !record.goal.trim().is_empty();
                                                if ui
                                                    .push_id(("history_copy", idx), |ui| {
                                                        button(
                                                            ui,
                                                            "复制",
                                                            p.ghost_tint(),
                                                            Lead::None,
                                                            can_rerun,
                                                            ButtonSpec::TINY,
                                                        )
                                                        .on_hover_text("复制该任务指令到剪贴板")
                                                    })
                                                    .inner
                                                    .clicked()
                                                {
                                                    copy_goal = Some(record.goal.clone());
                                                }
                                                let save_tint = if can_rerun {
                                                    p.secondary_tint()
                                                } else {
                                                    p.disabled(p.ghost_tint())
                                                };
                                                if ui
                                                    .push_id(("history_save_skill", idx), |ui| {
                                                        button(
                                                            ui,
                                                            "存为技能",
                                                            save_tint,
                                                            Lead::None,
                                                            can_rerun,
                                                            ButtonSpec::TINY,
                                                        )
                                                        .on_hover_text(
                                                            "将该历史任务一键沉淀为可复用的自定义 SOP 技能",
                                                        )
                                                    })
                                                    .inner
                                                    .clicked()
                                                {
                                                    save_as_skill = Some((
                                                        record.goal.clone(),
                                                        record.mode.clone(),
                                                    ));
                                                }
                                                let rerun_tint = if can_rerun {
                                                    p.accent_tint()
                                                } else {
                                                    p.disabled(p.ghost_tint())
                                                };
                                                if ui
                                                    .push_id(("history_rerun", idx), |ui| {
                                                        button(
                                                            ui,
                                                            "再次执行",
                                                            rerun_tint,
                                                            Lead::None,
                                                            can_rerun,
                                                            ButtonSpec::TINY,
                                                        )
                                                        .on_hover_text(
                                                            "填入输入框并立即启动/发送该任务指令",
                                                        )
                                                    })
                                                    .inner
                                                    .clicked()
                                                {
                                                    rerun_goal = Some(record.goal.clone());
                                                }
                                            },
                                        );
                                    });

                                    let goal_display = if record.goal.trim().is_empty() {
                                        "（无任务指令）"
                                    } else {
                                        record.goal.as_str()
                                    };
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(goal_display)
                                                .size(12.5)
                                                .strong()
                                                .color(p.text),
                                        )
                                        .selectable(true)
                                        .wrap(),
                                    );

                                    ui.label(
                                        RichText::new(format!(
                                            "{} 步 · {} tokens（入 {} / 出 {}）· {} · 耗时 {}",
                                            record.steps,
                                            total_tokens,
                                            record.input_tokens,
                                            record.output_tokens,
                                            cost_text,
                                            duration_text,
                                        ))
                                        .size(11.0)
                                        .color(p.faint),
                                    );

                                    if !record.summary.trim().is_empty() {
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(&record.summary)
                                                    .size(11.5)
                                                    .color(p.muted),
                                            )
                                            .selectable(true)
                                            .wrap(),
                                        );
                                    }
                                });
                        }
                    });
            });

        if clear_clicked {
            self.state.clear_task_history();
        } else if refresh_clicked {
            self.state.refresh_history();
        }
        if let Some(goal) = copy_goal {
            ctx.copy_text(goal);
            self.state.status_line = "已复制任务指令".into();
            self.state.status_tone = Tone::Info;
        }
        if let Some((goal, mode)) = save_as_skill {
            let _ = self.state.save_task_as_skill(&goal, &mode);
            ctx.request_repaint();
        }
        if let Some(goal) = rerun_goal {
            if let Some(action) = self.state.rerun_history_goal(&goal) {
                self.dispatch(action);
            }
            ctx.request_repaint();
        }
    }

    pub(super) fn skills_drawer_ui(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        if !self.state.skills_loaded {
            self.state.refresh_skills();
        }
        let p = self.palette;
        let locked_mode = self.state.enterprise_policy.force_agent_mode;
        let skills_locked = !evaluate_license(Some(&self.state.settings.license_key))
            .entitlements
            .visual_skills;
        let policy_locked = self.state.enterprise_policy.force_agent_mode.is_some();
        let mut upgrade_clicked = false;
        let mut refresh_clicked = false;
        let mut save_draft_clicked = false;
        let mut run_skill: Option<VisualSkill> = None;
        let mut delete_skill: Option<(String, String)> = None;

        Frame::new()
            .fill(p.log_bg)
            .stroke(Stroke::new(1.0, p.border))
            .corner_radius(CornerRadius::same(8))
            .inner_margin(Margin::symmetric(10, 8))
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 6.0;

                let total_count = self.state.skills_records.len();
                let filtered_indices: Vec<usize> = self
                    .state
                    .skills_records
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| skill_matches_query(s, &self.state.skill_filter))
                    .map(|(i, _)| i)
                    .collect();

                ui.horizontal(|ui| {
                    let count_text = if self.state.skill_filter.trim().is_empty() {
                        format!("技能库（共 {total_count} 项）")
                    } else {
                        format!("技能库（匹配 {} / {total_count} 项）", filtered_indices.len())
                    };
                    ui.label(RichText::new(count_text).size(11.5).color(p.muted));
                    if policy_locked {
                        policy_lock_note(ui, &p, "force_agent_mode");
                    } else if should_show_license_lock(policy_locked, skills_locked)
                        && license_lock_badge(ui, &p)
                    {
                        upgrade_clicked = true;
                    }

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        if button(
                            ui,
                            "刷新",
                            p.ghost_tint(),
                            Lead::None,
                            true,
                            ButtonSpec::TINY,
                        )
                        .on_hover_text("重新加载内置与本地自定义技能库")
                        .clicked()
                        {
                            refresh_clicked = true;
                        }
                        let creator_open = self.state.skill_creator.open;
                        let new_label = if creator_open {
                            "收起新建"
                        } else {
                            "+ 新建技能"
                        };
                        let new_tint = if creator_open {
                            p.secondary_tint()
                        } else {
                            p.accent_tint()
                        };
                        if button(ui, new_label, new_tint, Lead::None, true, ButtonSpec::TINY)
                            .on_hover_text("创建并保存自定义可视化桌面 SOP 技能")
                            .clicked()
                        {
                            self.state.skill_creator.open = !creator_open;
                            self.state.skill_creator.error = None;
                        }
                    });
                });

                // 关键词筛选条
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let has_filter = !self.state.skill_filter.trim().is_empty();
                    let clear_w = if has_filter { 46.0 } else { 0.0 };
                    let search_w = (ui.available_width() - clear_w).max(120.0);
                    ui.add_sized(
                        Vec2::new(search_w, 24.0),
                        TextEdit::singleline(&mut self.state.skill_filter)
                            .font(FontId::proportional(12.0))
                            .hint_text(
                                RichText::new("按名称、标签、模式或指令关键词筛选技能…")
                                    .color(p.faint),
                            ),
                    );
                    if has_filter
                        && button(
                            ui,
                            "清除",
                            p.ghost_tint(),
                            Lead::None,
                            true,
                            ButtonSpec::TINY,
                        )
                        .clicked()
                    {
                        self.state.skill_filter.clear();
                    }
                });

                // 「+ 新建技能」折叠表单
                if self.state.skill_creator.open {
                    Frame::new()
                        .fill(p.surface)
                        .stroke(Stroke::new(1.0, p.accent))
                        .corner_radius(CornerRadius::same(7))
                        .inner_margin(Margin::symmetric(8, 7))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.spacing_mut().item_spacing = Vec2::new(6.0, 5.0);

                            ui.horizontal(|ui| {
                                ui.label(RichText::new("名称").size(11.5).color(p.muted));
                                ui.add_sized(
                                    Vec2::new((ui.available_width() - 4.0).max(120.0), 22.0),
                                    TextEdit::singleline(&mut self.state.skill_creator.name)
                                        .font(FontId::proportional(12.0))
                                        .hint_text(
                                            RichText::new("例如：周报汇总 / 自动填报表格")
                                                .color(p.faint),
                                        ),
                                );
                            });

                            ui.horizontal(|ui| {
                                ui.label(RichText::new("简介").size(11.5).color(p.muted));
                                ui.add_sized(
                                    Vec2::new((ui.available_width() - 4.0).max(120.0), 22.0),
                                    TextEdit::singleline(&mut self.state.skill_creator.description)
                                        .font(FontId::proportional(12.0))
                                        .hint_text(
                                            RichText::new("可选简介，留空自动按模式生成")
                                                .color(p.faint),
                                        ),
                                );
                            });

                            ui.horizontal_wrapped(|ui| {
                                ui.label(RichText::new("推荐模式").size(11.5).color(p.muted));
                                for mode in [AgentMode::Guide, AgentMode::Drive, AgentMode::DryRun]
                                {
                                    let selected = self.state.skill_creator.mode == mode;
                                    let tint = if selected {
                                        p.accent_tint()
                                    } else {
                                        p.off_tint()
                                    };
                                    if button(
                                        ui,
                                        mode.short_label(),
                                        tint,
                                        Lead::None,
                                        true,
                                        ButtonSpec::TINY,
                                    )
                                    .on_hover_text(mode.label())
                                    .clicked()
                                    {
                                        self.state.skill_creator.mode = mode;
                                    }
                                }
                                ui.add_space(6.0);
                                ui.label(RichText::new("标签").size(11.5).color(p.muted));
                                ui.add_sized(
                                    Vec2::new(150.0, 22.0),
                                    TextEdit::singleline(&mut self.state.skill_creator.tags)
                                        .font(FontId::proportional(12.0))
                                        .hint_text(RichText::new("逗号分隔").color(p.faint)),
                                );
                            });

                            ui.add_sized(
                                Vec2::new(ui.available_width(), 52.0),
                                TextEdit::multiline(&mut self.state.skill_creator.prompt)
                                    .desired_rows(2)
                                    .font(FontId::proportional(12.0))
                                    .hint_text(
                                        RichText::new("输入该 SOP 技能的完整执行指令 Prompt…")
                                            .color(p.faint),
                                    ),
                            );

                            if let Some(err) = &self.state.skill_creator.error {
                                ui.label(RichText::new(err).size(11.0).color(p.red_text));
                            }

                            ui.horizontal(|ui| {
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    let can_save = !self.state.skill_creator.name.trim().is_empty()
                                        && !self.state.skill_creator.prompt.trim().is_empty();
                                    let save_tint = if can_save {
                                        p.primary_tint()
                                    } else {
                                        p.disabled(p.ghost_tint())
                                    };
                                    if button(
                                        ui,
                                        "保存技能",
                                        save_tint,
                                        Lead::None,
                                        can_save,
                                        ButtonSpec::TINY,
                                    )
                                    .clicked()
                                    {
                                        save_draft_clicked = true;
                                    }
                                    if button(
                                        ui,
                                        "取消",
                                        p.ghost_tint(),
                                        Lead::None,
                                        true,
                                        ButtonSpec::TINY,
                                    )
                                    .clicked()
                                    {
                                        self.state.skill_creator.open = false;
                                        self.state.skill_creator.error = None;
                                    }
                                });
                            });
                        });
                }

                let (sep, _) =
                    ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), Sense::hover());
                ui.painter().rect_filled(sep, 0.0, p.border);

                ScrollArea::vertical()
                    .id_salt("skills_scroll")
                    .max_height(SKILLS_HEIGHT)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 6.0;
                        if filtered_indices.is_empty() {
                            let empty_msg = if self.state.skill_filter.trim().is_empty() {
                                "暂无可用技能，点击上方「+ 新建技能」创建自定义 SOP。"
                            } else {
                                "未找到匹配该关键词的技能，请尝试更换或清除筛选词。"
                            };
                            ui.label(RichText::new(empty_msg).size(12.0).color(p.muted));
                        }

                        for idx in filtered_indices {
                            let skill = &self.state.skills_records[idx];
                            let parsed_mode = parse_skill_mode(&skill.mode);
                            let (mode_label, mode_tint) = match parsed_mode {
                                Some(AgentMode::Drive) => ("Drive", p.accent_tint()),
                                Some(AgentMode::Guide) => ("Guide", p.ok_tint()),
                                Some(AgentMode::DryRun) => ("Dry-run", p.warning_tint()),
                                None => (skill.mode.as_str(), p.off_tint()),
                            };

                            Frame::new()
                                .fill(p.surface)
                                .stroke(Stroke::new(1.0, p.border))
                                .corner_radius(CornerRadius::same(7))
                                .inner_margin(Margin::symmetric(8, 6))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);

                                    ui.horizontal(|ui| {
                                        ui.label(
                                            RichText::new(&skill.name)
                                                .size(12.5)
                                                .strong()
                                                .color(p.text),
                                        );
                                        badge_pill(ui, mode_label, mode_tint);
                                        if skill.builtin {
                                            badge_pill(ui, "内置", p.secondary_tint());
                                        } else {
                                            badge_pill(ui, "自定义", p.off_tint());
                                        }
                                        if skill.verified {
                                            badge_pill(ui, "已认证", p.ok_tint());
                                        }

                                        ui.with_layout(
                                            Layout::right_to_left(Align::Center),
                                            |ui| {
                                                ui.spacing_mut().item_spacing.x = 4.0;
                                                if !skill.builtin
                                                    && ui
                                                        .push_id(("skill_del", idx), |ui| {
                                                            button(
                                                                ui,
                                                                "删除",
                                                                p.error_tint(),
                                                                Lead::None,
                                                                true,
                                                                ButtonSpec::TINY,
                                                            )
                                                            .on_hover_text("删除此自定义技能")
                                                        })
                                                        .inner
                                                        .clicked()
                                                {
                                                    delete_skill = Some((
                                                        skill.id.clone(),
                                                        skill.name.clone(),
                                                    ));
                                                }
                                                let run_hint = match (parsed_mode, locked_mode) {
                                                    (Some(m), Some(locked)) if m != locked => {
                                                        format!(
                                                            "填入技能指令并立即启动（当前运行模式受组织策略锁定为 {}）",
                                                            locked.short_label()
                                                        )
                                                    }
                                                    (Some(m), _) => format!(
                                                        "自动切换至 {} 模式、填入指令并立即执行",
                                                        m.short_label()
                                                    ),
                                                    (None, _) => {
                                                        "填入技能指令并立即启动/发送会话".to_owned()
                                                    }
                                                };
                                                if ui
                                                    .push_id(("skill_run", idx), |ui| {
                                                        button(
                                                            ui,
                                                            "一键执行",
                                                            p.primary_tint(),
                                                            Lead::None,
                                                            true,
                                                            ButtonSpec::TINY,
                                                        )
                                                        .on_hover_text(run_hint)
                                                    })
                                                    .inner
                                                    .clicked()
                                                {
                                                    run_skill = Some(skill.clone());
                                                }
                                            },
                                        );
                                    });

                                    if !skill.description.trim().is_empty() {
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(&skill.description)
                                                    .size(11.5)
                                                    .color(p.muted),
                                            )
                                            .wrap(),
                                        );
                                    }

                                    let prompt_preview = preview_prompt(&skill.prompt, 110);
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(format!("指令：{prompt_preview}"))
                                                .size(11.0)
                                                .color(p.faint),
                                        )
                                        .wrap(),
                                    )
                                    .on_hover_text(&skill.prompt);

                                    if !skill.tags.is_empty() {
                                        ui.horizontal_wrapped(|ui| {
                                            ui.spacing_mut().item_spacing = Vec2::new(4.0, 2.0);
                                            for tag in &skill.tags {
                                                ui.label(
                                                    RichText::new(format!("#{tag}"))
                                                        .size(10.5)
                                                        .color(p.accent),
                                                );
                                            }
                                        });
                                    }
                                });
                        }
                    });
            });

        if refresh_clicked {
            self.state.refresh_skills();
        }
        if upgrade_clicked {
            self.state.settings.tab = SettingsTab::Account;
            self.open_full_settings(ctx);
        }
        if save_draft_clicked {
            let _ = self.state.create_skill_from_draft();
            ctx.request_repaint();
        }
        if let Some((id, name)) = delete_skill {
            self.state.delete_skill_by_id(&id, &name);
            ctx.request_repaint();
        }
        if let Some(skill) = run_skill {
            let actions = self.state.execute_skill(&skill);
            for action in actions {
                self.dispatch(action);
            }
            ctx.request_repaint();
        }
    }
}
