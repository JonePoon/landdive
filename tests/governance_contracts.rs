//! Mechanically enforceable documentation, release packaging, compliance & repository
//! governance contracts (replace prose claims with executable tests).

use clap::Parser;
use landdive::{
    config::ConfigFile,
    llm::{
        PROVIDER_PRESETS, STT_PRESETS,
        config::{find_preset, find_stt_preset},
    },
    options::Options,
};

fn parse_cargo_package_version(cargo_toml: &str) -> &str {
    let mut in_package = false;
    for line in cargo_toml.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_package = trimmed == "[package]";
            continue;
        }
        if in_package
            && let Some(rest) = trimmed.strip_prefix("version")
            && let Some(rhs) = rest.trim_start().strip_prefix('=')
        {
            let value = rhs.trim();
            if let Some(quoted) = value.strip_prefix('"').and_then(|v| v.strip_suffix('"')) {
                return quoted;
            }
        }
    }
    panic!("Cargo.toml is missing [package].version");
}

#[test]
fn readme_preset_table_matches_code_presets_exactly() {
    let readme = include_str!("../README.md");
    assert!(
        !readme.contains("| `skydive` |"),
        "README.md preset table should no longer promote legacy `skydive` preset"
    );
    for preset in PROVIDER_PRESETS {
        let needle = format!("| `{}` |", preset.id);
        assert!(
            readme.contains(&needle),
            "README.md is missing documented preset row for `{}`",
            preset.id
        );
        if !preset.base_url.is_empty() {
            assert!(
                readme.contains(preset.base_url),
                "README.md preset `{}` base_url drifted from code `{}`",
                preset.id,
                preset.base_url
            );
        }
        if !preset.default_model.is_empty() {
            assert!(
                readme.contains(preset.default_model),
                "README.md preset `{}` default_model drifted from code `{}`",
                preset.id,
                preset.default_model
            );
        }
        if !preset.api_key_env.is_empty() {
            assert!(
                readme.contains(preset.api_key_env),
                "README.md preset `{}` api_key_env drifted from code `{}`",
                preset.id,
                preset.api_key_env
            );
        }
        assert!(find_preset(preset.id).is_some());
    }
}

#[test]
fn readme_toml_config_example_parses_and_validates_cleanly() {
    let readme = include_str!("../README.md");
    let start = readme
        .find("```toml\n")
        .or_else(|| readme.find("```toml\r\n"))
        .expect("README.md must contain a ```toml config example");
    let after = &readme[start + "```toml".len()..];
    let body_start = after.find('\n').expect("toml fence newline") + 1;
    let body = &after[body_start..];
    let end = body.find("```").expect("closing toml fence");
    let toml_block = &body[..end];

    let parsed = ConfigFile::parse_str(toml_block, std::path::Path::new("config.toml"))
        .unwrap_or_else(|e| panic!("README.md TOML example failed to parse: {e:#}\n{toml_block}"));
    parsed
        .validate()
        .unwrap_or_else(|e| panic!("README.md TOML example failed validate(): {e:#}"));
    let llm = parsed
        .llm
        .as_ref()
        .expect("README TOML example must include [llm]");
    assert_eq!(
        llm.max_steps, 25,
        "README TOML example max_steps should match the safe default (25)"
    );
    assert!(
        parsed.stt.is_some(),
        "README TOML example must include [stt]"
    );
}

#[test]
fn documented_cli_flags_are_all_accepted_by_options_parser() {
    let cases: &[&[&str]] = &[
        &["landdive", "--provider", "openai-compatible"],
        &["landdive", "--provider", "anthropic"],
        &["landdive", "--provider", "gemini"],
        &["landdive", "--provider", "gemini-live"],
        &["landdive", "--llm-preset", "landdive-cloud"],
        &["landdive", "--llm-preset", "qwen"],
        &["landdive", "--llm-preset", "doubao"],
        &["landdive", "--llm-preset", "kimi"],
        &["landdive", "--llm-preset", "ollama"],
        &[
            "landdive",
            "--llm-base-url",
            "http://127.0.0.1:11434/v1",
            "--llm-model",
            "qwen2.5vl:7b",
            "--llm-api-key-env",
            "LANDDIVE_LLM_API_KEY",
            "--agent-mode",
            "guide",
            "--no-uia",
            "--no-instant",
            "--max-steps",
            "25",
            "--no-confirm-dangerous",
            "--grounder-base-url",
            "http://127.0.0.1:11434/v1",
            "--grounder-model",
            "qwen2.5vl:7b",
        ],
        &[
            "landdive",
            "--stt-backend",
            "windows-native",
            "--stt-preset",
            "windows-native",
        ],
        &[
            "landdive",
            "--stt-preset",
            "whisper-local",
            "--stt-base-url",
            "http://127.0.0.1:8178/v1",
            "--stt-model",
            "whisper-1",
            "--stt-language",
            "zh",
        ],
        &["landdive", "--check-update"],
        &["landdive", "--update"],
        &["landdive", "--probe"],
        &["landdive", "--doctor"],
        &["landdive", "--demo"],
    ];
    for args in cases {
        let opts = Options::try_parse_from(*args)
            .unwrap_or_else(|e| panic!("Documented CLI args {args:?} failed to parse: {e}"));
        opts.validate()
            .unwrap_or_else(|e| panic!("Documented CLI args {args:?} failed validate(): {e:#}"));
    }
}

#[test]
fn stt_presets_all_resolve_and_validate() {
    assert!(STT_PRESETS.len() >= 5);
    for preset in STT_PRESETS {
        assert!(find_stt_preset(preset.id).is_some());
        let mut cfg = landdive::llm::SttConfig::default();
        cfg.apply_preset(preset.id);
        cfg.validate()
            .unwrap_or_else(|e| panic!("STT preset `{}` failed validate: {e:#}", preset.id));
    }
}

#[test]
fn version_metadata_matches_across_cargo_changelog_and_installer() {
    let cargo_toml = include_str!("../Cargo.toml");
    let cargo_version = parse_cargo_package_version(cargo_toml);
    assert_eq!(
        cargo_version,
        env!("CARGO_PKG_VERSION"),
        "Parsed Cargo.toml version must match CARGO_PKG_VERSION"
    );

    let changelog = include_str!("../CHANGELOG.md");
    let changelog_heading = format!("## v{cargo_version}");
    assert!(
        changelog.contains(&changelog_heading),
        "CHANGELOG.md must contain release entry `{changelog_heading}`"
    );

    let iss = include_str!("../packaging/windows/landdive.iss");
    let iss_version = format!("#define AppVersion \"{cargo_version}\"");
    assert!(
        iss.contains(&iss_version),
        "packaging/windows/landdive.iss must define `{iss_version}`"
    );
    assert!(
        !iss.contains("8F6C8B3E-4A92-4D5A-9B3C-7E6F4E8A31D2"),
        "packaging/windows/landdive.iss must not reuse upstream Freefall's AppId GUID"
    );
    assert!(
        iss.contains("com.landdive.desktop")
            && iss.contains("WAITPID")
            && iss.contains("RESTARTLANDDIVE"),
        "packaging/windows/landdive.iss must configure Landdive AUMID and /WAITPID + /RESTARTLANDDIVE hooks"
    );

    let rc = include_str!("../packaging/landdive.rc");
    let rc_version = format!("#define LANDDIVE_VERSION_STRING {cargo_version}");
    assert!(
        rc.contains(&rc_version),
        "packaging/landdive.rc default version must match `{rc_version}`"
    );
    assert!(
        rc.contains("1 24 \"landdive.manifest\""),
        "packaging/landdive.rc must embed landdive.manifest as RT_MANIFEST resource"
    );

    let readme = include_str!("../README.md");
    assert!(
        readme.contains(&format!("v{cargo_version}")),
        "README.md must reference current version v{cargo_version}"
    );
    assert!(
        !readme.contains("--bin landdive-rtc"),
        "README.md must not reference non-existent `--bin landdive-rtc`"
    );
}

#[test]
fn compliance_and_packaging_files_exist_with_required_notices() {
    let license = include_str!("../LICENSE");
    assert!(
        license.contains("MIT License"),
        "LICENSE must contain MIT License header"
    );
    assert!(
        license.contains("Ivan Malison"),
        "LICENSE must preserve upstream copyright holder Ivan Malison"
    );
    assert!(
        license.contains("Landdive Contributors"),
        "LICENSE must include Landdive Contributors copyright notice"
    );

    let notices = include_str!("../THIRD_PARTY_NOTICES.txt");
    for required in [
        "colonelpanic8/freefall",
        "ring",
        "webpki-roots",
        "tiny-skia",
        "clipboard-win",
        "eframe",
    ] {
        assert!(
            notices.contains(required),
            "THIRD_PARTY_NOTICES.txt is missing required attribution for `{required}`"
        );
    }

    let manifest = include_str!("../packaging/landdive.manifest");
    for required in [
        "level=\"asInvoker\"",
        "{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}",
        "true/pm",
        "PerMonitorV2",
        "longPathAware",
    ] {
        assert!(
            manifest.contains(required),
            "packaging/landdive.manifest is missing required element `{required}`"
        );
    }

    let render_py = include_str!("../packaging/windows/render-manifests.py");
    assert!(
        render_py.contains("Landdive-{version}-x86_64-setup.exe")
            && render_py.contains("JonePoon/landdive")
            && !render_py.contains("8F6C8B3E-4A92-4D5A-9B3C-7E6F4E8A31D2"),
        "packaging/windows/render-manifests.py must target Landdive artifacts and independent ProductCode"
    );

    let release_ci = include_str!("../.github/workflows/release-windows.yml");
    assert!(
        release_ci.contains("packaging\\windows\\landdive.iss")
            && release_ci.contains("SHA256SUMS")
            && release_ci.contains("cargo test --test governance_contracts"),
        ".github/workflows/release-windows.yml must test, compile landdive.iss, and publish SHA256SUMS"
    );
}

#[test]
fn repository_docs_contain_no_leaked_live_api_keys() {
    let docs = [
        ("README.md", include_str!("../README.md")),
        ("CHANGELOG.md", include_str!("../CHANGELOG.md")),
        ("docs/architecture.md", include_str!("../docs/architecture.md")),
        ("docs/providers.md", include_str!("../docs/providers.md")),
        ("docs/windows-guide.md", include_str!("../docs/windows-guide.md")),
    ];
    for (name, content) in docs {
        for word in content.split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))) {
            let looks_like_live_secret = (word.starts_with("nvapi-") && word.len() >= 24)
                || (word.starts_with("sk-proj-") && word.len() >= 24)
                || (word.starts_with("sk-ant-") && word.len() >= 24);
            assert!(
                !looks_like_live_secret,
                "Possible live API key leaked in {name}: prefix={}",
                &word[..word.len().min(10)]
            );
        }
    }
}
