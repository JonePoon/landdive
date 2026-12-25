//! Property tests & implicit-invariant checks for Landdive (LDive)
//! (derived from poteto-engineering-governance Job 2: bug-to-property-test & counterexample hardening).

use landdive::{
    backend::{
        win_hooks::DoubleEscDetector,
        win_open::{resolve_alias, validate_target},
        win_uia::{ForegroundUiSnapshot, UiElementSummary, format_for_prompt},
    },
    llm::{
        config::{GrounderConfig, LlmConfig, LlmProviderKind, redact_secret},
        instant::try_match as try_instant_match,
        prompt::{AgentAction, parse_agent_turn, resolve_uia_element_action, translate_action},
        safety::{build_dry_run_preview, check_dangerous, is_acting_command},
    },
    protocol::Screen,
};
use serde_json::json;
use std::time::{Duration, Instant};

struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn next_f64_wide(&mut self) -> f64 {
        match self.next_u64() % 12 {
            0 => f64::NAN,
            1 => f64::INFINITY,
            2 => f64::NEG_INFINITY,
            3 => -1.0e12,
            4 => 1.0e12,
            5 => 0.0,
            _ => ((self.next_u64() % 20_000) as f64) - 5_000.0,
        }
    }

    fn next_ascii_token(&mut self, len: usize) -> String {
        const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_-";
        (0..len)
            .map(|_| ALPHABET[(self.next_u64() as usize) % ALPHABET.len()] as char)
            .collect()
    }
}

/// Property 1: Counterexamples discovered during Job 2 audit in `win_open::validate_target`.
#[test]
fn property_win_open_blocks_unc_quoted_spaces_and_ntfs_ads() {
    let bypass_attempts = [
        r"\\attacker.example\share\payload.exe",
        "//192.168.1.99/c$/Windows/System32/cmd.exe",
        r#""C:\Program Files\Demo App\run.bat" --silent"#,
        r#"'C:\My Scripts\installer.ps1' -ExecutionPolicy Bypass"#,
        r"C:\Temp\evil.bat:$DATA",
        r"C:\Temp\evil.ps1:hidden_stream",
        r"C:\Temp\evil.vbs...",
        r"C:\Temp\evil.cmd   ",
        r#""file://C:/Windows/System32/cmd.exe""#,
        "JaVaScRiPt:alert(1)",
        "MS-MSDT:/id PCWDiagnostic",
        "search-ms:query=passwords",
        "shell:startup",
    ];
    for attempt in bypass_attempts {
        assert!(
            validate_target(attempt).is_err(),
            "Expected win_open::validate_target to reject `{attempt}`"
        );
    }

    // Legitimate Windows apps, folders, and HTTPS URLs remain allowed.
    for safe in [
        "记事本",
        "计算器",
        "settings",
        "notepad.exe",
        "https://github.com/JonePoon/landdive",
        "https://example.com/bundle.js",
    ] {
        validate_target(safe).unwrap_or_else(|e| panic!("Safe target `{safe}` rejected: {e:#}"));
        let resolved = resolve_alias(safe);
        validate_target(&resolved)
            .unwrap_or_else(|e| panic!("Resolved target `{resolved}` rejected: {e:#}"));
    }
}

/// Property 2: Whitespace-obfuscated dangerous shell commands must never bypass `check_dangerous`.
#[test]
fn property_safety_blocks_whitespace_obfuscated_shell_commands() {
    let payloads = [
        "rm  -rf /tmp/x",
        "rm\t\t-fr   /",
        "REG   DELETE   HKCU\\Software\\Test /f",
        "powershell   -enc   SQBFAFgA",
        "PowerShell\t-EncodedCommand   AAAA",
        "del   /f /q C:\\*",
        "cmd.exe   /c   whoami",
        "Remove-Item   -Recurse   -Force C:\\Data",
        "Format-Volume -DriveLetter D",
    ];
    for payload in payloads {
        let cmd = json!({ "type": "computer.text", "text": payload });
        assert!(
            check_dangerous(&cmd, "").is_some(),
            "Dangerous command bypassed safety gate: `{payload}`"
        );
    }
}

/// Property 3: Exhaustive coordinate-clamping & finite-number invariant across 2,000 random actions.
#[test]
fn property_translate_action_always_clamps_within_screen_and_emits_finite_numbers() {
    let screen = Screen {
        width: 1920,
        height: 1080,
        ink: true,
    };
    let mut rng = Rng(0x5EED_C0DE_1234_5678);
    for _ in 0..500 {
        let sx = rng.next_f64_wide();
        let sy = rng.next_f64_wide();
        let actions = [
            AgentAction::Click {
                x: rng.next_f64_wide(),
                y: rng.next_f64_wide(),
                button: "left".into(),
                count: (rng.next_u64() % 10) as u8,
            },
            AgentAction::Move {
                x: rng.next_f64_wide(),
                y: rng.next_f64_wide(),
            },
            AgentAction::Drag {
                from_x: rng.next_f64_wide(),
                from_y: rng.next_f64_wide(),
                to_x: rng.next_f64_wide(),
                to_y: rng.next_f64_wide(),
                button: "left".into(),
            },
            AgentAction::Scroll {
                x: Some(rng.next_f64_wide()),
                y: Some(rng.next_f64_wide()),
                dx: rng.next_f64_wide(),
                dy: rng.next_f64_wide(),
            },
            AgentAction::InkBox {
                x: rng.next_f64_wide(),
                y: rng.next_f64_wide(),
                w: rng.next_f64_wide(),
                h: rng.next_f64_wide(),
                color: "yellow".into(),
                label: Some("测试标注".into()),
            },
        ];

        for action in &actions {
            let cmds = translate_action(action, screen, sx, sy);
            for cmd in cmds {
                if let Some(x) = cmd.get("x").and_then(|v| v.as_i64()) {
                    assert!((0..i64::from(screen.width)).contains(&x), "x out of bounds: {x}");
                }
                if let Some(y) = cmd.get("y").and_then(|v| v.as_i64()) {
                    assert!((0..i64::from(screen.height)).contains(&y), "y out of bounds: {y}");
                }
                if cmd["type"] == "computer.scroll" {
                    assert!(
                        cmd["delta_x"].is_number() && cmd["delta_y"].is_number(),
                        "Scroll emitted non-finite JSON null: {cmd}"
                    );
                }
            }
        }
    }
}

/// Property 4: Dry-run preview must NEVER emit any acting command across all action kinds.
#[test]
fn property_dry_run_preview_is_strictly_side_effect_free() {
    let screen = Screen {
        width: 1280,
        height: 720,
        ink: true,
    };
    let all_acting = [
        AgentAction::Click {
            x: 100.0,
            y: 200.0,
            button: "left".into(),
            count: 2,
        },
        AgentAction::Move { x: 300.0, y: 400.0 },
        AgentAction::Drag {
            from_x: 10.0,
            from_y: 20.0,
            to_x: 500.0,
            to_y: 400.0,
            button: "left".into(),
        },
        AgentAction::Scroll {
            x: Some(200.0),
            y: Some(200.0),
            dx: 0.0,
            dy: -120.0,
        },
        AgentAction::Text {
            text: "hello 世界".into(),
        },
        AgentAction::Press {
            key: "enter".into(),
        },
        AgentAction::Hotkey {
            keys: vec!["ctrl".into(), "s".into()],
            name: None,
        },
        AgentAction::Open {
            target: "notepad.exe".into(),
        },
    ];
    for (idx, action) in all_acting.iter().enumerate() {
        for cmd in translate_action(action, screen, 1.0, 1.0) {
            assert!(is_acting_command(&cmd), "Expected acting command: {cmd}");
            let preview = build_dry_run_preview(&cmd, idx + 1);
            assert!(!preview.is_empty(), "Expected non-empty preview for {cmd}");
            for p_cmd in preview {
                assert!(
                    !is_acting_command(&p_cmd),
                    "Dry-run preview leaked acting command: {p_cmd}"
                );
            }
        }
    }
}

/// Property 5: `redact_secret` never leaks explicit secrets or known vendor prefixes across 300 random cases.
#[test]
fn property_redact_secret_eliminates_all_vendor_tokens() {
    let mut rng = Rng(0xABCD_EF01_9876_5432);
    let prefixes = ["sk-", "nvapi-", "AIza", "gsk_", "xai-", "hf_", "ghp_"];
    for _ in 0..300 {
        let p = prefixes[(rng.next_u64() as usize) % prefixes.len()];
        let body = rng.next_ascii_token(24);
        let token = format!("{p}{body}");
        let explicit = rng.next_ascii_token(20);
        let msg = format!(
            "HTTP 401 failed: Authorization: Bearer {token}, body={{\"err\":\"bad {explicit} and {token}\"}}"
        );
        let clean = redact_secret(&msg, Some(&explicit));
        assert!(!clean.contains(&token), "Leaked vendor token `{token}` in `{clean}`");
        assert!(
            !clean.contains(&explicit),
            "Leaked explicit secret `{explicit}` in `{clean}`"
        );
    }
}

/// Property 6: Protocol switching from Skydive never leaves inconsistent preset/URL/readiness state.
#[test]
fn property_protocol_switch_from_skydive_always_restores_valid_config() {
    for target in [
        LlmProviderKind::OpenAiCompatible,
        LlmProviderKind::Anthropic,
        LlmProviderKind::Gemini,
    ] {
        let mut cfg = LlmConfig::default();
        cfg.apply_preset("skydive");
        assert!(cfg.is_skydive());
        assert!(cfg.base_url.is_empty());

        cfg.set_provider(target);
        assert_eq!(cfg.provider, target);
        assert_ne!(cfg.preset, "skydive");
        assert!(cfg.base_url.starts_with("https://"), "base_url={}", cfg.base_url);
        assert!(!cfg.model.is_empty());
        assert!(cfg.requires_api_key());
        cfg.validate()
            .unwrap_or_else(|e| panic!("set_provider({target:?}) left invalid config: {e:#}"));
    }
}

/// Property 7: `win_uia::format_for_prompt` never panics on multibyte CJK/Emoji and always stays <= 4000 bytes.
#[test]
fn property_uia_format_for_prompt_utf8_safe_and_bounded() {
    let elements = (1..=200)
        .map(|i| UiElementSummary { focused: false, multiline: false, 
            index: i,
            control_type: "Button".into(),
            name: format!("超长中文按钮名称🚀✨测试数据_{i}_重复内容重复内容重复内容"),
            x: i as i32,
            y: (i * 2) as i32,
            w: 120,
            h: 36,
            center_x: i as i32 + 60,
            center_y: (i * 2) as i32 + 18,
            enabled: true,
        })
        .collect();
    let snap = ForegroundUiSnapshot {
        window_title: "测试窗口 🚀 中文标题".repeat(20),
        process_name: "notepad.exe".into(),
        elements,
        sensitive_rects: Vec::new(),
        is_sensitive_app: false,
    };
    let formatted = format_for_prompt(&snap);
    assert!(
        formatted.len() <= 4000,
        "UIA prompt exceeded 4000-byte budget: {} bytes",
        formatted.len()
    );
}

/// Property 8: `parse_agent_turn` tolerates reasoning tags, fenced blocks, partial garbage, and plain text without panic.
#[test]
fn property_parse_agent_turn_never_panics_on_adversarial_llm_outputs() {
    let samples = [
        "<think>分析截图... {broken json</think>\n```json\n{\"done\":true,\"summary\":\"完成\"}\n```",
        "直接用中文回复，没有 JSON 格式！",
        "```json\n{\"actions\":[{\"type\":\"click\",\"x\":120,\"y\":240}],\"done\":false}\n```",
        "{ \"thought\": \"broken",
        "   ",
    ];
    for sample in samples {
        let _ = parse_agent_turn(sample);
    }
    let valid = parse_agent_turn(samples[0]).expect("should strip <think> and parse fenced JSON");
    assert!(valid.done);
    assert_eq!(valid.summary.as_deref(), Some("完成"));
}

/// Property 9: `DoubleEscDetector` ignores injected keys and triggers iff two real Esc presses fall within 750ms.
#[test]
fn property_double_esc_detector_timing_and_injection_invariant() {
    let t0 = Instant::now();
    let mut det = DoubleEscDetector::default();
    assert!(!det.record_key(0x1B, true, t0)); // injected must be ignored
    assert!(!det.record_key(0x1B, false, t0));
    assert!(!det.record_key(0x1B, true, t0 + Duration::from_millis(100))); // injected second must not trigger
    assert!(!det.record_key(0x1B, false, t0 + Duration::from_millis(900))); // outside 750ms window
    assert!(det.record_key(0x1B, false, t0 + Duration::from_millis(1200))); // 300ms after 900ms -> trigger!
}

/// Property 10: Instant command router handles unambiguous single-intent commands in 1ms
/// and NEVER hijacks multi-step or natural-language reasoning tasks.
#[test]
fn property_instant_router_matches_simple_and_defers_complex_goals() {
    for simple in ["打开记事本", "向下滚", "复制", "清空画布", "open calc", "scroll up"] {
        let matched = try_instant_match(simple)
            .unwrap_or_else(|| panic!("Expected instant match for `{simple}`"));
        assert!(!matched.commands.is_empty());
    }
    for complex in [
        "打开记事本然后帮我写一份周报并保存",
        "复制这段文字并且翻译成英文",
        "先向下滚再点击右上角的设置按钮",
        "帮我检查屏幕里为什么脚本报错",
    ] {
        assert!(
            try_instant_match(complex).is_none(),
            "Instant router must NOT hijack complex goal: `{complex}`"
        );
    }
}

/// Property 11: UIA `#N` element resolution maps directly to exact physical centers and fails cleanly on missing indices.
#[test]
fn property_uia_element_action_resolves_exact_center_or_errors_cleanly() {
    let screen = Screen {
        width: 1920,
        height: 1080,
        ink: true,
    };
    let snap = ForegroundUiSnapshot {
        window_title: "记事本".into(),
        process_name: "notepad.exe".into(),
        elements: vec![UiElementSummary { focused: false, multiline: false, 
            index: 3,
            control_type: "Button".into(),
            name: "保存".into(),
            x: 200,
            y: 100,
            w: 80,
            h: 32,
            center_x: 240,
            center_y: 116,
            enabled: true,
        }],
        sensitive_rects: Vec::new(),
        is_sensitive_app: false,
    };
    let act = AgentAction::ClickElement {
        index: 3,
        button: "left".into(),
        count: 1,
    };
    let cmds = resolve_uia_element_action(&act, Some(&snap), screen)
        .expect("index 3 should resolve")
        .expect("ClickElement should produce commands");
    assert_eq!(cmds.len(), 1);
    assert_eq!(cmds[0]["type"], "computer.click");
    assert_eq!(cmds[0]["x"], 240);
    assert_eq!(cmds[0]["y"], 116);

    let missing = AgentAction::ClickElement {
        index: 99,
        button: "left".into(),
        count: 1,
    };
    assert!(resolve_uia_element_action(&missing, Some(&snap), screen).is_err());

    let grounder = GrounderConfig {
        enabled: true,
        ..Default::default()
    };
    grounder.validate().expect("default local Ollama grounder must validate");
    assert!(grounder.is_ready());
}

/// Property 12 (v0.9.1 bug regression): Windows Start Menu shortcut discovery finds real apps
/// like QQ / 微信 / Steam while strictly excluding uninstallers (`卸载微信.lnk`, `Uninstall Steam.lnk`).
#[test]
fn property_win_open_discovers_installed_shortcuts_and_excludes_uninstallers() {
    use landdive::backend::win_open::search_shortcuts_in;
    let tmp = tempfile::tempdir().unwrap();
    let tencent_dir = tmp.path().join("腾讯软件").join("QQ");
    let wechat_dir = tmp.path().join("微信");
    std::fs::create_dir_all(&tencent_dir).unwrap();
    std::fs::create_dir_all(&wechat_dir).unwrap();
    let qq_lnk = tencent_dir.join("QQ.lnk");
    let wechat_lnk = wechat_dir.join("微信.lnk");
    let uninstall_wechat = wechat_dir.join("卸载微信.lnk");
    std::fs::write(&qq_lnk, b"").unwrap();
    std::fs::write(&wechat_lnk, b"").unwrap();
    std::fs::write(&uninstall_wechat, b"").unwrap();

    let dirs = vec![tmp.path().to_path_buf()];
    assert_eq!(search_shortcuts_in(&dirs, "QQ"), Some(qq_lnk.clone()));
    assert_eq!(search_shortcuts_in(&dirs, "腾讯QQ"), Some(qq_lnk));
    assert_eq!(search_shortcuts_in(&dirs, "微信"), Some(wechat_lnk.clone()));
    assert_eq!(search_shortcuts_in(&dirs, "WeChat"), Some(wechat_lnk));
    assert_eq!(search_shortcuts_in(&dirs, "卸载微信"), None);
}

/// Property 13 (v0.9.1 bug regression): Custom LLM sessions must NEVER activate the legacy
/// Skydive Codex parent planner even when `[planner].enabled = true` is persisted in config.toml.
#[test]
fn property_custom_llm_never_activates_skydive_planner() {
    use clap::Parser;
    use landdive::{
        backend::{Backend, Capture},
        options::Options,
        protocol::Trace,
        session,
    };

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let opts = Options::parse_from(["landdive", "--bar", "--planner"]);
        assert!(opts.uses_custom_llm());
        let backend = Backend::open(&opts).await.unwrap();
        let trace = Trace::default();
        let capture: Capture = backend.capture.clone();
        let (sess, _events, _peer) = session::pair_for_custom_llm(&opts, &trace, &capture);
        assert!(
            !sess.has_planner(),
            "Skydive Codex planner must be disabled for custom LLM sessions"
        );
        // Ensure legacy Skydive pair() still allows planner activation when requested.
        let (skydive_sess, _e2, _p2) = session::pair(&opts, &trace, &capture);
        assert!(skydive_sess.has_planner());
    });
}
