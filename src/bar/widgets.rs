//! Shared Landdive UI primitives for entitlement and enterprise-policy locks.

use super::*;

/// Solid primary action tint for white text (contrast-safe fill, >= 4.5:1).
pub(crate) fn solid_primary_tint(p: &Palette) -> Tint {
    p.primary_tint()
}

/// Priority rule: when both entitlement lock and enterprise policy lock apply,
/// only the enterprise policy lock is shown (never both).
pub(crate) fn should_show_license_lock(policy_locked: bool, license_locked: bool) -> bool {
    !policy_locked && license_locked
}

/// Entitlement (license) lock badge: ★ icon + 「升级解锁」primary button.
/// Returns `true` on click so the caller can navigate to the plan/Account card.
pub(crate) fn license_lock_badge(ui: &mut egui::Ui, p: &Palette) -> bool {
    button(
        ui,
        "★ 升级解锁",
        solid_primary_tint(p),
        Lead::None,
        true,
        ButtonSpec::TINY,
    )
    .on_hover_text("当前套餐未解锁该权益，点击查看套餐与额度")
    .clicked()
}

/// Enterprise policy lock badge: grey badge only, NO button, NO click action,
/// NO navigation. Hover explains the exact `policy.toml` source field.
pub(crate) fn policy_lock_note(ui: &mut egui::Ui, p: &Palette, policy_field: &str) {
    let response = Frame::new()
        .fill(p.surface)
        .stroke(Stroke::new(1.0, p.border))
        .corner_radius(CornerRadius::same(4))
        .inner_margin(Margin::symmetric(6, 2))
        .show(ui, |ui| {
            ui.label(RichText::new("［企业策略］").size(11.0).color(p.muted));
        });
    response.response.on_hover_text(format!(
        "由企业策略文件 policy.toml 的 {policy_field} 字段锁定（只读）"
    ));
}

#[cfg(test)]
mod tests {
    use super::should_show_license_lock;

    #[test]
    fn policy_lock_takes_precedence_over_license_lock() {
        assert!(should_show_license_lock(false, true));
        assert!(!should_show_license_lock(true, true));
        assert!(!should_show_license_lock(true, false));
        assert!(!should_show_license_lock(false, false));
    }
}
