//! `SettingsTab::Crew` panel: desktop session live controls and multi-bot
//! engineering crew orchestration, live steering and status view.

use super::*;

use crate::crew::{
    CrewConfig, CrewOrchestrator, CrewRunState, CrewStartRequest, CrewStatus, SkillLibrary,
    TaskStatus, global_slot,
};

const POLL_INTERVAL: Duration = Duration::from_millis(500);

/// State backing the Crew settings page on `BarApp`.
pub(super) struct CrewPanelState {
    pub(super) workspace: String,
    pub(super) skill_dirs_text: String,
    pub(super) goal_draft: String,
    pub(super) steer_draft: String,
    pub(super) model_override: String,
    pub(super) local_handle: Option<CrewOrchestrator>,
    pub(super) last_error: Option<String>,
    pub(super) last_notice: Option<String>,
    pub(super) last_status: Option<CrewStatus>,
    pub(super) last_poll: Option<Instant>,
    pub(super) skill_preview: Option<String>,
    pub(super) runtime_handle: Option<Handle>,
}

impl Default for CrewPanelState {
    fn default() -> Self {
        Self {
            workspace: std::env::current_dir()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default(),
            skill_dirs_text: default_pack_dirs()
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("\n"),
            goal_draft: String::new(),
            steer_draft: String::new(),
            model_override: String::new(),
            local_handle: None,
            last_error: None,
            last_notice: None,
            last_status: None,
            last_poll: None,
            skill_preview: None,
            runtime_handle: None,
        }
    }
}

impl CrewPanelState {
    pub(super) fn set_runtime_handle(&mut self, handle: Handle) {
        self.runtime_handle = Some(handle);
    }
}

fn user_home_dir() -> Option<PathBuf> {
    // Prefer USERPROFILE on Windows so Git Bash's MSYS-style HOME (/c/Users/...)
    // is never turned into a broken Windows path.
    std::env::var_os("USERPROFILE")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
}

/// Existing user skill-pack `skills` directories (mstack, pstack).
pub(super) fn default_pack_dirs() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(home) = user_home_dir() {
        for pack in ["mstack", "pstack"] {
            let dir = home
                .join(".config")
                .join("landdive")
                .join("skill-packs")
                .join(pack)
                .join("skills");
            if dir.is_dir() {
                out.push(dir);
            }
        }
    }
    out
}

/// Split a multi-line / semicolon-separated directory list into unique paths.
pub(super) fn parse_skill_dirs(text: &str) -> Vec<PathBuf> {
    let mut seen = Vec::<String>::new();
    let mut out = Vec::new();
    for part in text.split(['\n', ';', '；']) {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        let key = trimmed.to_lowercase();
        if seen.iter().any(|k| k == &key) {
            continue;
        }
        seen.push(key);
        out.push(PathBuf::from(trimmed));
    }
    out
}

/// Solid primary button fill mandated by UI spec (#9369A1 dark / #B6ACCB light),
/// independent of `p.primary` (`#0EA5E9`, outline/icon use only).
pub(super) fn solid_primary_tint(p: &Palette) -> Tint {
    if p.dark {
        Tint::solid(Color32::from_rgb(0x93, 0x69, 0xA1), Color32::WHITE)
    } else {
        Tint::solid(
            Color32::from_rgb(0xB6, 0xAC, 0xCB),
            Color32::from_rgb(0x24, 0x1E, 0x2B),
        )
    }
}

fn action_speed_label(speed: ActionSpeed) -> &'static str {
    match speed {
        ActionSpeed::Deliberate => "慢速可追踪 (Deliberate)",
        ActionSpeed::Balanced => "均衡 (Balanced)",
        ActionSpeed::Fast => "极速 (Fast)",
    }
}

fn crew_run_state_label(state: CrewRunState) -> &'static str {
    match state {
        CrewRunState::Idle => "空闲",
        CrewRunState::Running => "运行中",
        CrewRunState::Paused => "已暂停",
        CrewRunState::Completed => "已完成（全部任务通过）",
        CrewRunState::CompletedWithIssues => "完成但有待补验/未通过项",
        CrewRunState::Stopped => "已急停/已停止",
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut iter = text.chars();
    let head: String = iter.by_ref().take(max_chars).collect();
    if iter.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

fn path_belongs_to_pack(pack: &str, skill: &crate::crew::SkillSummary) -> bool {
    let matches = |path: &Path| {
        path.components()
            .any(|c| c.as_os_str().to_string_lossy().eq_ignore_ascii_case(pack))
    };
    skill.dir.as_deref().is_some_and(matches) || skill.paths.iter().any(|p| matches(Path::new(p)))
}

/// One-shot offline skill library summary for the "扫描技能" button.
pub(super) fn scan_skill_summary(workspace: &Path, extra_dirs: &[PathBuf]) -> String {
    let lib = SkillLibrary::discover(workspace, extra_dirs, true);
    let skills = lib.list();
    let total = skills.len();
    let builtin = skills.iter().filter(|s| s.builtin).count();
    let mstack = skills
        .iter()
        .filter(|s| !s.builtin && path_belongs_to_pack("mstack", s))
        .count();
    let pstack = skills
        .iter()
        .filter(|s| !s.builtin && path_belongs_to_pack("pstack", s))
        .count();
    let poteto = skills
        .iter()
        .filter(|s| {
            s.id.contains("poteto-engineering-governance")
                || s.name.contains("poteto-engineering-governance")
                || s.dir.as_ref().is_some_and(|d| {
                    d.to_string_lossy()
                        .contains("poteto-engineering-governance")
                })
        })
        .count();
    let examples = skills
        .iter()
        .take(8)
        .map(|s| s.name.as_str())
        .collect::<Vec<_>>()
        .join("、");
    format!(
        "离线技能扫描：共 {total} 项（内置 {builtin}，外部 {external}）；\
         mstack {mstack} 项、pstack {pstack} 项、poteto-engineering-governance {poteto} 项。\
         示例：{examples}",
        external = total - builtin,
    )
}

fn crew_card(
    ui: &mut egui::Ui,
    p: &Palette,
    width: f32,
    title: &str,
    bar_app: &mut BarApp,
    add_contents: impl FnOnce(&mut egui::Ui, &mut BarApp),
) {
    Frame::new()
        .fill(p.surface)
        .stroke(Stroke::new(1.0, p.border))
        .corner_radius(CornerRadius::same(PANEL_RADIUS))
        .inner_margin(Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.set_width((width - 24.0).max(280.0));
            ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
            ui.label(RichText::new(title).size(13.0).strong().color(p.text));
            add_contents(ui, bar_app);
        });
}

impl BarApp {
    pub(super) fn settings_crew_tab(&mut self, ui: &mut egui::Ui) {
        let p = self.palette;
        let content_w = ui.available_width().max(380.0);

        // 1. Desktop session live controls (user-first, non-destructive stop).
        crew_card(
            ui,
            &p,
            content_w,
            "桌面会话实时控制（Skydive 式用户优先）",
            self,
            |ui, this| {
                let mut prio = this.state.settings.llm.physical_input_priority;
                if ui
                    .checkbox(&mut prio, "物理键鼠优先（physical_input_priority）")
                    .changed()
                {
                    this.state.settings.llm.physical_input_priority = prio;
                    this.save_settings_now(ui.ctx());
                    this.crew_panel.last_notice =
                        Some("物理键鼠优先设置已保存（新会话生效）".into());
                }
                ui.add(
                    egui::Label::new(
                        RichText::new(
                            "移动鼠标或按物理键盘时，AI 自动让出鼠标键盘；注入输入不会误触发。",
                        )
                        .size(11.0)
                        .color(p.muted),
                    )
                    .wrap(),
                );

                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("动作速度").size(12.0).color(p.text));
                    let mut selected = this.state.settings.llm.action_speed;
                    egui::ComboBox::from_id_salt("crew_action_speed_combo")
                        .selected_text(action_speed_label(selected))
                        .width(210.0)
                        .show_ui(ui, |ui| {
                            for speed in [
                                ActionSpeed::Deliberate,
                                ActionSpeed::Balanced,
                                ActionSpeed::Fast,
                            ] {
                                ui.selectable_value(
                                    &mut selected,
                                    speed,
                                    action_speed_label(speed),
                                );
                            }
                        });
                    if selected != this.state.settings.llm.action_speed {
                        this.state.settings.llm.action_speed = selected;
                        this.dispatch(BarAction::SetSessionActionSpeed(selected));
                        this.save_settings_now(ui.ctx());
                        this.crew_panel.last_notice = Some(format!(
                            "动作速度已切换为 {} 并即时下发",
                            action_speed_label(selected)
                        ));
                    }
                });

                let has_session = this.state.is_active();
                let ctrl_tint = if has_session {
                    p.secondary_tint()
                } else {
                    p.off_tint()
                };
                ui.horizontal_wrapped(|ui| {
                    if button(
                        ui,
                        "暂停",
                        ctrl_tint,
                        Lead::None,
                        has_session,
                        ButtonSpec::ACTION,
                    )
                    .clicked()
                    {
                        this.dispatch(BarAction::PauseSession);
                        this.crew_panel.last_notice = Some("已向桌面会话发送暂停命令".into());
                    }
                    if button(
                        ui,
                        "继续",
                        ctrl_tint,
                        Lead::None,
                        has_session,
                        ButtonSpec::ACTION,
                    )
                    .clicked()
                    {
                        this.dispatch(BarAction::ResumeSession);
                        this.crew_panel.last_notice = Some("已向桌面会话发送继续命令".into());
                    }
                    if button(
                        ui,
                        "停止当前任务（保持连接）",
                        ctrl_tint,
                        Lead::None,
                        has_session,
                        ButtonSpec::ACTION,
                    )
                    .clicked()
                    {
                        this.dispatch(BarAction::StopCurrentGoal);
                        this.crew_panel.last_notice =
                            Some("已请求非破坏停止当前任务，会话保持连接".into());
                    }
                });
                if !has_session {
                    ui.label(
                        RichText::new("当前没有运行中的桌面会话，连接桌面后上述按钮可用。")
                            .size(11.0)
                            .color(p.muted),
                    );
                }
                ui.label(
                    RichText::new("提示：双按 Esc 仍是全局急停（单击 Esc 不拦截）。")
                        .size(11.0)
                        .color(p.muted),
                );
            },
        );

        // 2. Multi-bot engineering crew configuration and lifecycle.
        crew_card(
            ui,
            &p,
            content_w,
            "多机器人工程团队",
            self,
            |ui, this| {
                ui.label(
                    RichText::new("工作目录 (workspace)")
                        .size(12.0)
                        .color(p.text),
                );
                ui.add(
                    TextEdit::singleline(&mut this.crew_panel.workspace)
                        .desired_width(ui.available_width()),
                );

                ui.label(
                    RichText::new(
                        "额外技能目录（每行一个或分号分隔，指向 SKILL.md 所在的 skills 目录）",
                    )
                    .size(12.0)
                    .color(p.text),
                );
                ui.add(
                    TextEdit::multiline(&mut this.crew_panel.skill_dirs_text)
                        .desired_rows(3)
                        .desired_width(ui.available_width())
                        .hint_text("例如 …/skill-packs/mstack/skills"),
                );
                ui.horizontal_wrapped(|ui| {
                    if button(
                        ui,
                        "恢复默认技能包目录",
                        p.secondary_tint(),
                        Lead::None,
                        true,
                        ButtonSpec::GHOST,
                    )
                    .clicked()
                    {
                        this.crew_panel.skill_dirs_text = default_pack_dirs()
                            .iter()
                            .map(|p| p.to_string_lossy().into_owned())
                            .collect::<Vec<_>>()
                            .join("\n");
                        this.crew_panel.last_notice =
                            Some("已恢复默认 mstack/pstack 技能包目录".into());
                    }
                    if button(
                        ui,
                        "扫描技能",
                        solid_primary_tint(&p),
                        Lead::None,
                        true,
                        ButtonSpec::GHOST,
                    )
                    .clicked()
                    {
                        // Scan once per button click only — never per frame.
                        let workspace = this.panel_workspace_path();
                        let extra = parse_skill_dirs(&this.crew_panel.skill_dirs_text);
                        this.crew_panel.skill_preview =
                            Some(scan_skill_summary(&workspace, &extra));
                    }
                });
                if let Some(preview) = &this.crew_panel.skill_preview {
                    ui.add(
                        egui::Label::new(RichText::new(preview).size(11.0).color(p.ok_text()))
                            .wrap(),
                    );
                }

                ui.label(
                    RichText::new("模型覆盖（可选，留空使用当前模型配置）")
                        .size(12.0)
                        .color(p.text),
                );
                ui.add(
                    TextEdit::singleline(&mut this.crew_panel.model_override)
                        .desired_width(ui.available_width())
                        .hint_text("留空使用当前模型配置"),
                );

                ui.label(RichText::new("工程目标").size(12.0).color(p.text));
                ui.add(
                    TextEdit::multiline(&mut this.crew_panel.goal_draft)
                        .desired_rows(3)
                        .desired_width(ui.available_width())
                        .hint_text("描述要完成的工程目标，例如：修复登录校验并补充单元测试"),
                );

                if button(
                    ui,
                    "启动工程团队",
                    solid_primary_tint(&p),
                    Lead::None,
                    true,
                    ButtonSpec::ACTION,
                )
                .clicked()
                {
                    this.start_crew_from_panel();
                }

                let handle = this.crew_handle();
                let has_handle = handle.is_some();
                ui.horizontal_wrapped(|ui| {
                    if button(
                        ui,
                        "暂停",
                        p.secondary_tint(),
                        Lead::None,
                        has_handle,
                        ButtonSpec::ACTION,
                    )
                    .clicked()
                        && let Some(orch) = &handle
                    {
                        orch.pause();
                        this.crew_panel.last_status = Some(orch.status());
                        this.crew_panel.last_notice = Some("Crew 已暂停".into());
                    }
                    if button(
                        ui,
                        "继续",
                        p.secondary_tint(),
                        Lead::None,
                        has_handle,
                        ButtonSpec::ACTION,
                    )
                    .clicked()
                        && let Some(orch) = &handle
                    {
                        orch.resume();
                        this.crew_panel.last_status = Some(orch.status());
                        this.crew_panel.last_notice = Some("Crew 已继续".into());
                    }
                    if button(
                        ui,
                        "急停 Crew",
                        if has_handle {
                            p.danger_tint()
                        } else {
                            p.off_tint()
                        },
                        Lead::None,
                        has_handle,
                        ButtonSpec::ACTION,
                    )
                    .clicked()
                        && let Some(orch) = &handle
                    {
                        orch.stop();
                        this.crew_panel.last_status = Some(orch.status());
                        this.crew_panel.last_notice = Some("Crew 已急停，文件锁已释放".into());
                    }
                    if button(
                        ui,
                        "刷新状态",
                        p.secondary_tint(),
                        Lead::None,
                        has_handle,
                        ButtonSpec::ACTION,
                    )
                    .clicked()
                        && let Some(orch) = &handle
                    {
                        this.crew_panel.last_status = Some(orch.status());
                        this.crew_panel.last_poll = Some(Instant::now());
                    }
                });
            },
        );

        // 3. Live steering and progress (also surfaces MCP-started runs).
        let handle_for_poll = self.crew_handle();
        if let Some(orch) = &handle_for_poll {
            if self
                .crew_panel
                .last_poll
                .is_none_or(|at| at.elapsed() >= POLL_INTERVAL)
            {
                self.crew_panel.last_status = Some(orch.status());
                self.crew_panel.last_poll = Some(Instant::now());
            }
            ui.ctx().request_repaint_after(POLL_INTERVAL);
        }

        crew_card(
            ui,
            &p,
            content_w,
            "实时对话与进度",
            self,
            |ui, this| {
                ui.horizontal_wrapped(|ui| {
                    let resp = ui.add(
                        TextEdit::singleline(&mut this.crew_panel.steer_draft)
                            .desired_width((ui.available_width() - 80.0).max(180.0))
                            .hint_text("输入纠偏、@builder 定向指令、暂停 / 继续 / 汇报进度"),
                    );
                    let enter_submit = resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                    let send_clicked = button(
                        ui,
                        "发送",
                        solid_primary_tint(&p),
                        Lead::None,
                        true,
                        ButtonSpec::ACTION,
                    )
                    .clicked();
                    if enter_submit || send_clicked {
                        let text = this.crew_panel.steer_draft.clone();
                        if this.send_crew_steer(&text) {
                            this.crew_panel.steer_draft.clear();
                        }
                    }
                });
                ui.horizontal_wrapped(|ui| {
                    if button(
                        ui,
                        "转向：先只读分析",
                        p.secondary_tint(),
                        Lead::None,
                        true,
                        ButtonSpec::CHIP,
                    )
                    .clicked()
                    {
                        this.send_crew_steer("转向：先只读分析当前问题与影响面，暂不修改文件");
                    }
                    if button(
                        ui,
                        "暂停",
                        p.secondary_tint(),
                        Lead::None,
                        true,
                        ButtonSpec::CHIP,
                    )
                    .clicked()
                    {
                        this.send_crew_steer("暂停");
                    }
                    if button(
                        ui,
                        "汇报进度",
                        p.secondary_tint(),
                        Lead::None,
                        true,
                        ButtonSpec::CHIP,
                    )
                    .clicked()
                    {
                        this.send_crew_steer("汇报进度");
                    }
                });
                ui.add(
                egui::Label::new(
                    RichText::new(
                        "支持直接输入中文/英文纠偏、`@builder ...` 或 `@审查 ...` 定向指定机器人、`暂停`/`继续`/`停止`。",
                    )
                    .size(11.0)
                    .color(p.muted),
                )
                .wrap(),
            );

                if let Some(err) = &this.crew_panel.last_error {
                    ui.add(
                        egui::Label::new(RichText::new(err).size(11.5).color(p.red_text)).wrap(),
                    );
                }
                if let Some(notice) = &this.crew_panel.last_notice {
                    ui.add(
                        egui::Label::new(RichText::new(notice).size(11.0).color(p.ok_text()))
                            .wrap(),
                    );
                }

                match this.crew_panel.last_status.clone() {
                    Some(status) => render_crew_status(ui, &p, &status),
                    None => {
                        ui.label(
                            RichText::new(
                                "暂无运行状态。启动工程团队或通过 MCP 启动后可在此查看实时进度。",
                            )
                            .size(11.5)
                            .color(p.muted),
                        );
                    }
                }
            },
        );
    }

    fn panel_workspace_path(&self) -> PathBuf {
        let trimmed = self.crew_panel.workspace.trim();
        if trimmed.is_empty() {
            std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
        } else {
            PathBuf::from(trimmed)
        }
    }

    /// Prefer the panel's own handle, falling back to the process-wide shared
    /// slot (e.g. a Crew started via MCP) and caching a cloned handle.
    fn crew_handle(&mut self) -> Option<CrewOrchestrator> {
        if let Some(orch) = &self.crew_panel.local_handle {
            return Some(orch.clone());
        }
        let shared = global_slot()
            .lock()
            .ok()
            .and_then(|guard| guard.as_ref().cloned());
        if let Some(orch) = &shared {
            self.crew_panel.local_handle = Some(orch.clone());
        }
        shared
    }

    fn send_crew_steer(&mut self, text: &str) -> bool {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            self.crew_panel.last_error = Some("插话内容不能为空".into());
            return false;
        }
        let Some(orch) = self.crew_handle() else {
            self.crew_panel.last_error =
                Some("当前没有可用的工程团队实例，请先点击「启动工程团队」".into());
            return false;
        };
        match orch.steer(trimmed) {
            Ok(()) => {
                self.crew_panel.last_error = None;
                self.crew_panel.last_notice = Some(format!("已发送实时指令：{trimmed}"));
                self.crew_panel.last_status = Some(orch.status());
                true
            }
            Err(e) => {
                self.crew_panel.last_error = Some(format!("实时指令发送失败：{e}"));
                false
            }
        }
    }

    fn start_crew_from_panel(&mut self) {
        let goal = self.crew_panel.goal_draft.trim().to_owned();
        if goal.is_empty() {
            self.crew_panel.last_error = Some("请先填写非空的工程目标".into());
            return;
        }
        let workspace = self.panel_workspace_path();
        if !workspace.is_dir() {
            self.crew_panel.last_error =
                Some(format!("工作目录不存在或不是目录：{}", workspace.display()));
            return;
        }
        let Some(rt) = self
            .crew_panel
            .runtime_handle
            .clone()
            .or_else(|| Handle::try_current().ok())
        else {
            self.crew_panel.last_error = Some("未找到 Tokio 运行时句柄，无法启动工程团队".into());
            return;
        };

        let mut base_llm = self.state.active_llm_config();
        let model_override = self.crew_panel.model_override.trim().to_owned();
        if !model_override.is_empty() {
            base_llm.model = model_override;
        }
        let cfg = CrewConfig {
            workspace,
            extra_skill_dirs: parse_skill_dirs(&self.crew_panel.skill_dirs_text),
            mode: base_llm.agent_mode,
            ..Default::default()
        };
        let orch = match CrewOrchestrator::new(base_llm, cfg) {
            Ok(orch) => orch,
            Err(e) => {
                self.crew_panel.last_error = Some(format!("创建工程团队失败：{e:#}"));
                return;
            }
        };
        // `CrewOrchestrator::start` calls `tokio::spawn` internally and is
        // non-blocking; run it under an explicit runtime context guard.
        let started = {
            let _guard = rt.enter();
            orch.start(CrewStartRequest {
                goal,
                tasks: Vec::new(),
            })
        };
        match started {
            Ok(()) => {
                if let Ok(mut slot) = global_slot().lock() {
                    *slot = Some(orch.clone());
                }
                self.crew_panel.local_handle = Some(orch);
                self.crew_panel.last_status = None;
                self.crew_panel.last_poll = None;
                self.crew_panel.last_error = None;
                self.crew_panel.last_notice =
                    Some("工程团队已启动，正在由 planner 拆解目标…".into());
            }
            Err(e) => {
                self.crew_panel.last_error = Some(format!("启动工程团队失败：{e}"));
            }
        }
    }
}

fn render_crew_status(ui: &mut egui::Ui, p: &Palette, status: &CrewStatus) {
    let (color, bg) = match status.state {
        CrewRunState::Completed => (p.ok_text(), p.ok_bg),
        CrewRunState::CompletedWithIssues => (p.amber_text(), p.warn_bg),
        CrewRunState::Running => (p.accent, p.accent_bg),
        CrewRunState::Paused => (p.amber_text(), p.warn_bg),
        CrewRunState::Stopped => (p.red_text, p.err_bg),
        CrewRunState::Idle => (p.muted, p.surface),
    };
    Frame::new()
        .fill(bg)
        .stroke(Stroke::new(1.0, color))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::symmetric(10, 5))
        .show(ui, |ui| {
            ui.label(
                RichText::new(crew_run_state_label(status.state))
                    .size(12.5)
                    .strong()
                    .color(color),
            );
        });

    let active_bots = if status.active_bots.is_empty() {
        "无".to_owned()
    } else {
        status.active_bots.join("、")
    };
    ui.add(
        egui::Label::new(
            RichText::new(format!(
                "目标：{}\nLLM 调用次数：{} · 活跃机器人：{}",
                status.goal, status.llm_calls, active_bots
            ))
            .size(11.5)
            .color(p.text),
        )
        .wrap(),
    );
    if let Some(restatement) = &status.restatement
        && !restatement.trim().is_empty()
    {
        ui.add(
            egui::Label::new(
                RichText::new(format!("目标复述：{restatement}"))
                    .size(11.0)
                    .color(p.muted),
            )
            .wrap(),
        );
    }

    ui.label(
        RichText::new(format!("任务列表（{} 项）", status.tasks.len()))
            .size(12.0)
            .strong()
            .color(p.text),
    );
    if status.tasks.is_empty() {
        ui.label(
            RichText::new("等待 planner 拆解任务卡…")
                .size(11.0)
                .color(p.muted),
        );
    }
    for task in &status.tasks {
        let status_color = match task.status {
            TaskStatus::Done => p.ok_text(),
            TaskStatus::Unverified | TaskStatus::Blocked | TaskStatus::Pending => p.amber_text(),
            TaskStatus::Failed => p.red_text,
            _ => p.text,
        };
        let verdict = task.last_verdict.map_or_else(
            || "尚无裁决".to_owned(),
            |v| format!("裁决：{}", v.label_zh()),
        );
        let row = format!(
            "[{}] {} · 负责 {} · {}（第 {} 次尝试，{}）",
            task.id,
            truncate_chars(&task.title, 40),
            task.owner,
            task.status.label_zh(),
            task.attempt,
            verdict,
        );
        ui.add(egui::Label::new(RichText::new(row).size(11.0).color(status_color)).wrap())
            .on_hover_text(&task.title);
    }

    ui.label(RichText::new("最近事件").size(11.5).strong().color(p.muted));
    ScrollArea::vertical()
        .id_salt("crew_recent_events")
        .max_height(140.0)
        .auto_shrink([false, false])
        .stick_to_bottom(true)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            if status.recent_events.is_empty() {
                ui.label(RichText::new("暂无事件").size(11.0).color(p.muted));
            }
            for ev in &status.recent_events {
                let mut prefix = ev.kind.clone();
                if let Some(bot) = &ev.bot_id {
                    prefix.push_str(&format!(" @{bot}"));
                }
                if let Some(task_id) = &ev.task_id {
                    prefix.push_str(&format!(" [{task_id}]"));
                }
                ui.add(
                    egui::Label::new(
                        RichText::new(format!("• {prefix}：{}", ev.message))
                            .size(10.5)
                            .color(p.text),
                    )
                    .wrap(),
                );
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_skill_dirs_handles_semicolons_blanks_and_case_insensitive_dupes() {
        let text = "  C:\\Skills\\Alpha \n\nC:\\skills\\alpha;\nD:\\beta；c:\\SKILLS\\ALPHA； ; \n  E:\\gamma  ";
        let dirs = parse_skill_dirs(text);
        assert_eq!(
            dirs,
            vec![
                PathBuf::from("C:\\Skills\\Alpha"),
                PathBuf::from("D:\\beta"),
                PathBuf::from("E:\\gamma"),
            ]
        );
        assert!(parse_skill_dirs(" \n ； ; \n ").is_empty());
    }

    #[test]
    fn default_pack_dirs_only_returns_existing_pack_skills_dirs() {
        for dir in default_pack_dirs() {
            assert!(dir.is_dir());
            let s = dir.to_string_lossy();
            assert!(s.ends_with("skills"));
            assert!(s.contains("mstack") || s.contains("pstack"));
        }
    }

    #[test]
    fn solid_primary_tint_uses_spec_hex_not_primary_cyan() {
        assert_eq!(
            solid_primary_tint(&Palette::DARK).fill,
            Color32::from_rgb(0x93, 0x69, 0xA1)
        );
        assert_eq!(
            solid_primary_tint(&Palette::LIGHT).fill,
            Color32::from_rgb(0xB6, 0xAC, 0xCB)
        );
        assert_ne!(
            solid_primary_tint(&Palette::DARK).fill,
            Palette::DARK.primary
        );
    }

    #[test]
    fn scan_skill_summary_counts_temp_workspace_offline() {
        let dir = tempfile::tempdir().expect("tempdir");
        let skill_dir = dir.path().join("skills").join("demo-skill");
        std::fs::create_dir_all(&skill_dir).expect("create skill dir");
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: demo-skill\ndescription: 离线测试技能\n---\n正文\n",
        )
        .expect("write SKILL.md");
        let summary = scan_skill_summary(dir.path(), &[]);
        assert!(summary.contains("离线技能扫描"), "{summary}");
        assert!(summary.contains("内置"), "{summary}");
    }

    #[test]
    fn completed_with_issues_label_is_honest_and_distinct() {
        assert_ne!(
            crew_run_state_label(CrewRunState::Completed),
            crew_run_state_label(CrewRunState::CompletedWithIssues)
        );
        assert!(crew_run_state_label(CrewRunState::CompletedWithIssues).contains("待补验"));
        assert_eq!(truncate_chars(&"字".repeat(45), 40).chars().count(), 41);
    }
}
