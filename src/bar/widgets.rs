//! Shared Landdive UI primitives for entitlement and enterprise-policy locks.

use super::*;

/// Solid primary action tint for white text (contrast-safe fill, >= 4.5:1).
pub(crate) fn solid_primary_tint(p: &Palette) -> Tint {
    p.primary_tint()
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
