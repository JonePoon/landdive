//! Safety classification, dangerous-action interception, and Dry-run ink preview generation.
use serde_json::Value;

use crate::llm::prompt::{make_ink_arrow, make_ink_circle, make_ink_text};

/// Returns `true` when `cmd` mutates desktop state (pointer, keyboard, or launching apps/URLs).
/// Returns `false` for read-only annotations, waits, confirmations, stops, and releases.
pub fn is_acting_command(cmd: &Value) -> bool {
    let kind = cmd["type"].as_str().unwrap_or_default();
    if kind.starts_with("annotations.") {
        return false;
    }
    match kind {
        "computer.ink"
        | "computer.pen"
        | "computer.pen2"
        | "computer.pen3"
        | "computer.pen4"
        | "computer.pen5"
        | "computer.pen6"
        | "computer.pen7"
        | "computer.text1"
        | "computer.eraser"
        | "computer.wait"
        | "computer.sleep"
        | "computer.confirm"
        | "computer.confirm.cancel"
        | "computer.release"
        | "computer.stop"
        | "computer.hangup"
        | "computer.inspect" => false,
        "computer.click"
        | "computer.move"
        | "computer.drag"
        | "computer.scroll"
        | "computer.text"
        | "computer.press"
        | "computer.hotkey"
        | "computer.hold"
        | "computer.open" => true,
        _ => kind.starts_with("computer."),
    }
}

/// Inspect a translated Freefall command and contextual `hint` (e.g. model thought/status)
/// for high-risk Windows shortcuts, destructive shell commands, or sensitive irreversible actions.
/// Returns `Some((title, detail))` when human confirmation should be requested first.
pub fn check_dangerous(cmd: &Value, hint: &str) -> Option<(String, String)> {
    check_dangerous_with_options(cmd, hint, true)
}

/// Variant of [`check_dangerous`] that allows suppressing semantic keyword confirmation popups
/// (e.g. "买/支付" false positives inside video games) while still hard-blocking dangerous OS
/// hotkeys, destructive shell commands, and privileged system tools.
pub fn check_dangerous_with_options(
    cmd: &Value,
    hint: &str,
    check_semantic_keywords: bool,
) -> Option<(String, String)> {
    if !is_acting_command(cmd) {
        return None;
    }
    let kind = cmd["type"].as_str().unwrap_or_default();

    // 1. High-risk Windows hotkeys.
    if kind == "computer.hotkey" {
        if let Some(name) = cmd["name"].as_str() {
            let lower = name.trim().to_ascii_lowercase();
            if lower == "run_dialog" {
                return Some((
                    "打开 Windows 运行对话框 (Win+R)".to_owned(),
                    "该快捷键可能用于执行系统命令，请确认是否允许。".to_owned(),
                ));
            }
        }
        if let Some(arr) = cmd["keys"].as_array() {
            let keys: Vec<String> = arr
                .iter()
                .filter_map(Value::as_str)
                .map(normalize_key_name)
                .collect();
            let has = |k: &str| keys.iter().any(|x| x == k);

            if has("alt") && has("f4") {
                return Some((
                    "高危快捷键：Alt+F4 关闭当前窗口".to_owned(),
                    "可能丢失未保存的工作或关闭系统窗口，请确认。".to_owned(),
                ));
            }
            if has("shift") && has("delete") {
                return Some((
                    "高危快捷键：Shift+Delete 永久删除".to_owned(),
                    "该操作会绕过回收站直接永久删除选中内容，请确认。".to_owned(),
                ));
            }
            if has("ctrl") && has("alt") && has("delete") {
                return Some((
                    "高危快捷键：Ctrl+Alt+Delete".to_owned(),
                    "将触发 Windows 系统安全选项界面，请确认。".to_owned(),
                ));
            }
            if has("win") && has("r") {
                return Some((
                    "高危快捷键：Win+R 打开运行对话框".to_owned(),
                    "可能用于执行任意系统命令或脚本，请确认。".to_owned(),
                ));
            }
            if has("win") && has("x") {
                return Some((
                    "系统管理快捷键：Win+X".to_owned(),
                    "将打开 Windows 系统管理菜单（含终端/关机/磁盘管理），请确认。".to_owned(),
                ));
            }
            if has("win") && has("l") {
                return Some((
                    "系统快捷键：Win+L 锁定屏幕".to_owned(),
                    "将锁定当前 Windows 会话，请确认。".to_owned(),
                ));
            }
        }
    }

    // 2. Destructive shell / system commands in typed text.
    if kind == "computer.text"
        && let Some(text) = cmd["text"].as_str()
    {
        // Collapse repeated spaces/tabs so `rm  -rf` or `reg   delete` cannot bypass matching.
        let normalized: String = text
            .to_ascii_lowercase()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        const DANGEROUS_SHELL_PATTERNS: &[(&str, &str)] = &[
            ("rm -rf", "递归强制删除文件 (rm -rf)"),
            ("rm -fr", "递归强制删除文件 (rm -fr)"),
            ("del /", "Windows 命令行强制删除文件 (del /)"),
            ("rmdir /s", "Windows 命令行递归删除目录 (rmdir /s)"),
            ("rd /s", "Windows 命令行递归删除目录 (rd /s)"),
            ("erase /", "Windows 命令行删除文件 (erase /)"),
            ("remove-item -recurse", "PowerShell 递归删除文件 (Remove-Item -Recurse)"),
            ("format ", "格式化磁盘命令 (format)"),
            ("format-volume", "PowerShell 格式化磁盘卷 (Format-Volume)"),
            ("shutdown", "系统关机或重启命令 (shutdown)"),
            ("restart-computer", "PowerShell 重启计算机"),
            ("stop-computer", "PowerShell 关闭计算机"),
            ("reg delete", "删除 Windows 注册表项 (reg delete)"),
            ("powershell -enc", "执行编码的 PowerShell 命令"),
            ("powershell -encodedcommand", "执行编码的 PowerShell 命令"),
            ("powershell -e ", "执行编码的 PowerShell 命令"),
            ("cmd /c", "通过 cmd 执行系统命令"),
            ("cmd.exe /c", "通过 cmd.exe 执行系统命令"),
            ("invoke-expression", "执行动态 PowerShell 表达式 (IEX)"),
            ("diskpart", "磁盘分区管理工具 (diskpart)"),
            ("bcdedit", "修改 Windows 启动配置 (bcdedit)"),
            ("vssadmin delete", "删除卷影副本 (vssadmin delete)"),
            ("cipher /w", "擦除磁盘可用空间 (cipher /w)"),
            ("net user ", "修改 Windows 系统用户账户 (net user)"),
            ("takeown ", "修改系统文件所有权 (takeown)"),
            ("icacls ", "修改文件系统权限 (icacls)"),
        ];
        for (pat, desc) in DANGEROUS_SHELL_PATTERNS {
            if normalized.contains(pat) {
                let preview: String = text.trim().chars().take(120).collect();
                return Some((
                    format!("高危命令输入：{desc}"),
                    format!("准备输入内容：{preview}"),
                ));
            }
        }
    }

    // 3. Launching privileged shells / system configuration tools.
    if kind == "computer.open"
        && let Some(target) = cmd["target"].as_str()
    {
        let lower = target.trim().to_ascii_lowercase();
        let base = lower
            .rsplit(['\\', '/'])
            .next()
            .unwrap_or(&lower);
        const SENSITIVE_TARGETS: &[&str] = &[
            "cmd",
            "cmd.exe",
            "powershell",
            "powershell.exe",
            "pwsh",
            "pwsh.exe",
            "regedit",
            "regedit.exe",
            "diskpart",
            "diskpart.exe",
            "bcdedit",
            "bcdedit.exe",
            "gpedit.msc",
            "secpol.msc",
        ];
        if SENSITIVE_TARGETS.contains(&base) {
            return Some((
                format!("打开高权限/系统工具：{target}"),
                "该程序可执行系统级变更，请确认是否允许打开。".to_owned(),
            ));
        }
    }

    // 4. Sensitive semantic operations (payments, deletion, sending email, placing orders)
    // checked on trigger commands using the model's hint/thought/status text.
    let is_trigger = match kind {
        "computer.click" => true,
        "computer.press" => {
            let k = cmd["key"]
                .as_str()
                .or_else(|| cmd["character"].as_str())
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase();
            matches!(k.as_str(), "enter" | "return" | "space" | "delete" | "del")
        }
        "computer.text" => cmd["text"]
            .as_str()
            .is_some_and(|t| t.contains('\n') || t.contains('\r')),
        "computer.hotkey" => cmd["keys"].as_array().is_some_and(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .any(|k| matches!(k.to_ascii_lowercase().as_str(), "enter" | "return"))
        }),
        _ => false,
    };

    if check_semantic_keywords && is_trigger && !hint.trim().is_empty() {
        let lower_hint = hint.to_ascii_lowercase();
        const SENSITIVE_KEYWORDS: &[(&str, &str)] = &[
            ("永久删除", "永久删除操作"),
            ("删除文件", "删除文件操作"),
            ("清空回收站", "清空回收站操作"),
            ("格式化", "磁盘格式化操作"),
            ("确认付款", "确认付款操作"),
            ("立即支付", "立即支付操作"),
            ("支付", "支付相关操作"),
            ("付款", "付款相关操作"),
            ("转账", "资金转账操作"),
            ("汇款", "资金汇款操作"),
            ("发送邮件", "对外发送邮件"),
            ("提交订单", "提交订单操作"),
            ("确认下单", "确认下单操作"),
            ("删除账号", "删除账号操作"),
            ("注销账号", "注销账号操作"),
            ("卸载", "卸载软件操作"),
            ("delete permanently", "Permanent deletion"),
            ("empty recycle", "Empty recycle bin"),
            ("format disk", "Format disk"),
            ("confirm payment", "Confirm payment"),
            ("pay now", "Payment execution"),
            ("wire transfer", "Money transfer"),
            ("place order", "Place order"),
            ("send email", "Send email"),
            ("delete account", "Delete account"),
            ("uninstall", "Uninstall application"),
        ];
        for (kw, desc) in SENSITIVE_KEYWORDS {
            if lower_hint.contains(kw) {
                let snippet: String = hint.trim().chars().take(120).collect();
                return Some((
                    format!("敏感操作确认：{desc}"),
                    format!("上下文说明：{snippet}"),
                ));
            }
        }
    }

    None
}

fn normalize_key_name(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "control" | "lctrl" | "rctrl" | "right_ctrl" => "ctrl".to_owned(),
        "option" | "lalt" | "ralt" | "right_alt" => "alt".to_owned(),
        "cmd" | "command" | "super" | "meta" | "windows" | "lwin" | "rwin" | "logo" => {
            "win".to_owned()
        }
        "del" => "delete".to_owned(),
        "rshift" | "lshift" | "right_shift" => "shift".to_owned(),
        other => other.to_owned(),
    }
}

/// Convert an acting Freefall command into orange `computer.ink` preview annotations
/// (circles, arrows, and `text1` callout labels) for `AgentMode::DryRun`.
pub fn build_dry_run_preview(cmd: &Value, step_index: usize) -> Vec<Value> {
    if !is_acting_command(cmd) {
        return Vec::new();
    }
    let kind = cmd["type"].as_str().unwrap_or_default();
    let tag = format!("[Dry-run #{step_index}]");
    let default_y = 80 + ((step_index.saturating_sub(1) % 6) as i64) * 56;

    match kind {
        "computer.click" => {
            let x = cmd["x"].as_f64().unwrap_or(120.0);
            let y = cmd["y"].as_f64().unwrap_or(default_y as f64);
            let button = cmd["button"].as_str().unwrap_or("left");
            let count = cmd["count"].as_u64().unwrap_or(1);
            let label = format!("{tag} click({button}x{count}) ({}, {})", x.round() as i64, y.round() as i64);
            let lx = (x - 24.0).max(8.0) as i64;
            let ly = (y - 52.0).max(8.0) as i64;
            vec![
                make_ink_circle(x, y, 22.0, 22.0, "orange", 4.0, None),
                make_ink_text(lx, ly, &label, "orange", 18.0),
            ]
        }
        "computer.move" => {
            let x = cmd["x"].as_f64().unwrap_or(120.0);
            let y = cmd["y"].as_f64().unwrap_or(default_y as f64);
            let label = format!("{tag} move ({}, {})", x.round() as i64, y.round() as i64);
            let lx = (x - 20.0).max(8.0) as i64;
            let ly = (y - 46.0).max(8.0) as i64;
            vec![
                make_ink_circle(x, y, 16.0, 16.0, "orange", 3.5, None),
                make_ink_text(lx, ly, &label, "orange", 18.0),
            ]
        }
        "computer.drag" => {
            let fx = cmd["from"]["x"].as_f64().unwrap_or(100.0);
            let fy = cmd["from"]["y"].as_f64().unwrap_or(default_y as f64);
            let tx = cmd["to"]["x"]
                .as_f64()
                .or_else(|| cmd["x"].as_f64())
                .unwrap_or(fx + 100.0);
            let ty = cmd["to"]["y"]
                .as_f64()
                .or_else(|| cmd["y"].as_f64())
                .unwrap_or(fy);
            let mut cmds = make_ink_arrow(fx, fy, tx, ty, "orange", 4.0, None);
            let label = format!(
                "{tag} drag ({},{})->({},{})",
                fx.round() as i64,
                fy.round() as i64,
                tx.round() as i64,
                ty.round() as i64
            );
            cmds.push(make_ink_text(
                fx.round().max(8.0) as i64,
                (fy - 34.0).max(8.0) as i64,
                &label,
                "orange",
                18.0,
            ));
            cmds
        }
        "computer.scroll" => {
            let dx = cmd["delta_x"]
                .as_f64()
                .or_else(|| cmd["dx"].as_f64())
                .unwrap_or(0.0);
            let dy = cmd["delta_y"]
                .as_f64()
                .or_else(|| cmd["dy"].as_f64())
                .unwrap_or(0.0);
            let label = format!("{tag} scroll (dx={:.0}, dy={:.0})", dx, dy);
            vec![make_ink_text(40, default_y, &label, "orange", 18.0)]
        }
        "computer.text" => {
            let raw = cmd["text"].as_str().unwrap_or_default();
            let preview: String = raw.chars().take(48).collect();
            let label = format!("{tag} type: {preview}");
            vec![make_ink_text(40, default_y, &label, "orange", 18.0)]
        }
        "computer.press" => {
            let key = cmd["key"]
                .as_str()
                .or_else(|| cmd["character"].as_str())
                .unwrap_or("?");
            let label = format!("{tag} press: {key}");
            vec![make_ink_text(40, default_y, &label, "orange", 18.0)]
        }
        "computer.hotkey" => {
            let combo = if let Some(name) = cmd["name"].as_str() {
                name.to_owned()
            } else if let Some(arr) = cmd["keys"].as_array() {
                arr.iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join("+")
            } else {
                "?".to_owned()
            };
            let label = format!("{tag} hotkey: {combo}");
            vec![make_ink_text(40, default_y, &label, "orange", 18.0)]
        }
        "computer.open" => {
            let target = cmd["target"].as_str().unwrap_or("?");
            let label = format!("{tag} open: {target}");
            vec![make_ink_text(40, default_y, &label, "orange", 18.0)]
        }
        _ => {
            let label = format!("{tag} {kind}");
            vec![make_ink_text(40, default_y, &label, "orange", 18.0)]
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ink::Ink;
    use serde_json::json;

    #[test]
    fn acting_classification_separates_input_from_annotations() {
        assert!(is_acting_command(&json!({"type": "computer.click", "x": 10, "y": 10})));
        assert!(is_acting_command(&json!({"type": "computer.text", "text": "hi"})));
        assert!(is_acting_command(&json!({"type": "computer.open", "target": "notepad"})));
        assert!(!is_acting_command(&json!({"type": "computer.ink", "tool": "pen"})));
        assert!(!is_acting_command(&json!({"type": "annotations.clear"})));
        assert!(!is_acting_command(&json!({"type": "computer.wait", "ms": 200})));
        assert!(!is_acting_command(&json!({"type": "computer.confirm", "title": "?"})));
        assert!(!is_acting_command(&json!({"type": "computer.release"})));
    }

    #[test]
    fn dangerous_hotkeys_commands_and_semantic_hints_are_caught() {
        for keys in [
            vec!["alt", "f4"],
            vec!["shift", "delete"],
            vec!["ctrl", "alt", "delete"],
            vec!["win", "r"],
            vec!["super", "x"],
        ] {
            let cmd = json!({"type": "computer.hotkey", "keys": keys});
            assert!(check_dangerous(&cmd, "").is_some(), "missed {cmd}");
        }

        for bad_text in [
            "rm -rf /tmp/data",
            "del /f /q C:\\temp\\*",
            "format D: /q",
            "shutdown /s /t 0",
            "reg delete HKCU\\Software\\Test",
            "powershell -enc AAA",
            "diskpart",
            "bcdedit /set",
        ] {
            let cmd = json!({"type": "computer.text", "text": bad_text});
            assert!(check_dangerous(&cmd, "").is_some(), "missed {bad_text}");
        }

        // Sensitive semantic hint on click
        let click = json!({"type": "computer.click", "x": 500, "y": 500});
        assert!(check_dangerous(&click, "点击立即支付按钮完成付款").is_some());
        assert!(check_dangerous(&click, "点击提交订单").is_some());
        assert!(check_dangerous(&click, "Click Send Email button").is_some());

        // Benign actions must NOT false-positive
        assert!(check_dangerous(&click, "Click the search box").is_none());
        assert!(
            check_dangerous(&json!({"type": "computer.text", "text": "hello world"}), "typing greeting")
                .is_none()
        );
        assert!(
            check_dangerous(&json!({"type": "computer.hotkey", "keys": ["ctrl", "c"]}), "copy")
                .is_none()
        );
        assert!(
            check_dangerous(&json!({"type": "computer.open", "target": "notepad"}), "open editor")
                .is_none()
        );
    }

    #[test]
    fn dry_run_preview_emits_valid_orange_ink_and_never_acts() {
        let mut ink = Ink::new(1280, 720);
        let inputs = [
            json!({"type": "computer.click", "x": 300, "y": 240, "button": "left", "count": 1}),
            json!({"type": "computer.move", "x": 400, "y": 300}),
            json!({"type": "computer.drag", "from": {"x": 100, "y": 100}, "to": {"x": 350, "y": 250}}),
            json!({"type": "computer.scroll", "delta_x": 0, "delta_y": -120}),
            json!({"type": "computer.text", "text": "hello"}),
            json!({"type": "computer.press", "key": "enter"}),
            json!({"type": "computer.hotkey", "keys": ["ctrl", "s"]}),
            json!({"type": "computer.open", "target": "notepad"}),
        ];
        for (i, cmd) in inputs.iter().enumerate() {
            let previews = build_dry_run_preview(cmd, i + 1);
            assert!(!previews.is_empty(), "empty preview for {cmd}");
            for preview in &previews {
                assert!(!is_acting_command(preview), "preview must not act: {preview}");
                assert_eq!(preview["type"], "computer.ink");
                assert_eq!(preview["color"], "orange");
                ink.apply(preview)
                    .unwrap_or_else(|e| panic!("Ink::apply failed on preview {preview}: {e:#}"));
            }
        }
    }
}
