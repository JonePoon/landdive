//! Profile controls share the existing Account tab, OAuth prompts and status.
use super::*;
use auth::AccountEdit;

#[derive(Debug, Default)]
pub(super) struct Editor {
    name: Option<String>,
    confirming: bool,
    error: Option<String>,
    pub pending: bool,
}

impl Editor {
    pub fn editing(&self) -> bool {
        self.pending || self.confirming || self.name.is_some()
    }
}

impl BarState {
    pub(super) fn accounts_changed(&mut self, result: Result<auth::Accounts, String>) {
        self.account_editor.pending = false;
        match result {
            Ok(accounts) => {
                if accounts.current != self.base_opts.accounts.current {
                    self.diagnostics = DiagnosticsState::default();
                    self.sign_in = SignInUiState::Idle;
                    self.status_line.clear();
                    self.status_tone = Tone::Info;
                }
                self.base_opts.accounts = accounts;
                self.account_editor = Editor::default();
                self.auth_status = AuthStatus::Unknown;
            }
            Err(error) => {
                self.account_editor.error = Some(error);
                self.account_editor.confirming = false;
            }
        }
    }
}

impl BarApp {
    pub(super) fn account_selector(&mut self, ui: &mut egui::Ui, p: &Palette) {
        let idle = !self.state.is_active()
            && !self.state.sign_in.is_in_progress()
            && !self.state.diagnostics.running
            && !self.state.account_editor.pending;
        let accounts = &self.state.base_opts.accounts;
        let editor = &mut self.state.account_editor;
        let mut action = None;
        let mut focus_name = false;
        ui.add_enabled_ui(idle, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Profile").size(12.).color(p.muted));
                let mut selected = accounts.current.clone();
                egui::ComboBox::from_id_salt("account_profile")
                    .width(190.)
                    .height(150.)
                    .truncate()
                    .selected_text(accounts.label())
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut selected, None, "Default");
                        for profile in &accounts.profiles {
                            ui.selectable_value(
                                &mut selected,
                                Some(profile.clone()),
                                &profile.name,
                            );
                        }
                    })
                    .response
                    .on_hover_text("Use this profile for future connections and wake starts");
                if selected != accounts.current {
                    action = Some(AccountEdit::Select(selected));
                }
                if editor.name.is_none() && !editor.confirming {
                    if action_button(
                        ui,
                        p,
                        "+ Add account",
                        p.secondary_tint(),
                        true,
                        ButtonSpec::CHIP,
                    )
                    .clicked()
                    {
                        focus_name = true;
                        editor.name = Some(String::new());
                        editor.error = None;
                    }
                    if accounts.current.is_some()
                        && button(
                            ui,
                            "Remove",
                            p.ghost_tint(),
                            Lead::None,
                            true,
                            ButtonSpec::CHIP,
                        )
                        .clicked()
                    {
                        editor.confirming = true;
                        editor.error = None;
                    }
                }
            });

            if editor.confirming {
                ui.label(
                    RichText::new(format!(
                        "Remove “{}” and its saved sign-in from this device?",
                        accounts.label()
                    ))
                    .color(p.amber)
                    .size(12.),
                );
            }
            if editor.name.is_some() || editor.confirming {
                ui.horizontal_wrapped(|ui| {
                    if let Some(name) = &mut editor.name {
                        let input = ui.add(
                            TextEdit::singleline(name)
                                .hint_text("Profile name, e.g. Work")
                                .char_limit(40)
                                .desired_width(210.),
                        );
                        if focus_name {
                            input.request_focus();
                        }
                        let submitted =
                            input.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                        let create = action_button(
                            ui,
                            p,
                            "Create",
                            p.primary_tint(),
                            !name.trim().is_empty(),
                            ButtonSpec::CHIP,
                        );
                        if (submitted || create.clicked()) && !name.trim().is_empty() {
                            action = Some(AccountEdit::Add(name.clone()));
                        }
                    } else if button(
                        ui,
                        "Remove and use Default",
                        p.warning_tint(),
                        Lead::None,
                        true,
                        ButtonSpec::CHIP,
                    )
                    .clicked()
                    {
                        action = Some(AccountEdit::RemoveCurrent);
                    }
                    if button(
                        ui,
                        "Cancel",
                        p.ghost_tint(),
                        Lead::None,
                        true,
                        ButtonSpec::CHIP,
                    )
                    .clicked()
                    {
                        *editor = Editor::default();
                    }
                });
            }
        });
        if let Some(error) = &editor.error {
            ui.label(RichText::new(error).size(12.).color(p.red_text));
        }
        if let Some(edit) = action {
            editor.pending = true;
            self.dispatch(BarAction::EditAccount(edit));
        }
        ui.add_space(4.0);
    }
}
