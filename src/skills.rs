//! Visual Skills（可视化桌面 SOP 技能库）存储、内置精选清单与 Ed25519 离线验签。
//!
//! - 自定义技能以 JSON 数组原子持久化至 `%LOCALAPPDATA%\landdive\skills.json`
//!   （非 Windows 为 `$XDG_STATE_HOME/landdive/skills.json`）。
//! - 内置 6 个面向 Windows 桌面常见工作流的精选 SOP 技能（`builtin = true, verified = true`）。
//! - 自定义技能支持使用与 [`crate::license`] 同标准的 Ed25519 公钥对规范化载荷
//!   `id|name|mode|prompt` 进行离线完整性与来源认证。

use std::{
    collections::HashSet,
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};
use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD_NO_PAD, URL_SAFE_NO_PAD},
};
use ring::signature::{ED25519, UnparsedPublicKey};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;
use uuid::Uuid;

use crate::{
    config::default_state_dir,
    license::DEFAULT_PUBLIC_KEY,
    llm::config::redact_secret,
};

/// 自定义技能文件默认名称。
pub const SKILLS_FILE_NAME: &str = "skills.json";

/// 进程内技能库读写锁，避免并发写入撕裂 `skills.json`。
static SKILLS_LOCK: Mutex<()> = Mutex::new(());

/// 单条可复用的桌面视觉 SOP 技能定义。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VisualSkill {
    pub id: String,
    pub name: String,
    pub description: String,
    pub prompt: String,
    pub mode: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub builtin: bool,
    #[serde(default)]
    pub verified: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    #[serde(default)]
    pub updated_at_unix: u64,
}

/// 返回自定义技能持久化路径（`default_state_dir()/skills.json`）。
pub fn skills_path() -> Option<PathBuf> {
    default_state_dir().map(|dir| dir.join(SKILLS_FILE_NAME))
}

/// 将外部传入的模式文本规范化为 `"drive"` / `"guide"` / `"dry-run"`。
pub fn normalize_skill_mode(raw: &str) -> String {
    let key = raw.trim().to_ascii_lowercase();
    match key.as_str() {
        "drive" | "auto" | "自动操控" | "自动操控 (drive)" => "drive".to_owned(),
        "guide" | "annotate" | "仅标注指导" | "仅标注指导 (guide)" => "guide".to_owned(),
        "dry-run" | "dry_run" | "dryrun" | "演练预览" | "演练预览 (dry-run)" => {
            "dry-run".to_owned()
        }
        "" => "guide".to_owned(),
        other => other.to_owned(),
    }
}

/// 构造技能签名校验用的规范化载荷：`id|name|mode|prompt`。
pub fn canonical_skill_signing_payload(skill: &VisualSkill) -> String {
    format!(
        "{}|{}|{}|{}",
        skill.id.trim(),
        skill.name.trim(),
        normalize_skill_mode(&skill.mode),
        skill.prompt.trim()
    )
}

/// 使用官方内置 Ed25519 公钥校验技能的离线数字签名（与 [`crate::license`] 同标准）。
pub fn verify_skill_signature(skill: &VisualSkill) -> bool {
    verify_skill_signature_with_key(skill, &DEFAULT_PUBLIC_KEY)
}

/// 使用指定 32 字节 Ed25519 公钥对规范化载荷 `id|name|mode|prompt` 执行离线验签。
pub fn verify_skill_signature_with_key(skill: &VisualSkill, public_key: &[u8; 32]) -> bool {
    let Some(raw_sig) = skill
        .signature
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return false;
    };
    let clean_sig = raw_sig.trim_end_matches('=');
    if clean_sig.is_empty() {
        return false;
    }
    let Ok(sig_bytes) = URL_SAFE_NO_PAD
        .decode(clean_sig)
        .or_else(|_| STANDARD_NO_PAD.decode(clean_sig))
    else {
        return false;
    };
    if sig_bytes.len() != 64 {
        return false;
    }

    let payload = canonical_skill_signing_payload(skill);
    let verifier = UnparsedPublicKey::new(&ED25519, public_key.as_slice());
    verifier.verify(payload.as_bytes(), &sig_bytes).is_ok()
}

/// 返回 Landdive 内置精选的 6 个实用 Windows 桌面 SOP 技能（默认 `builtin = true, verified = true`）。
pub fn builtin_skills() -> Vec<VisualSkill> {
    vec![
        VisualSkill {
            id: "builtin-find-settings".to_owned(),
            name: "界面引导：查找系统设置".to_owned(),
            description: "仅用点击穿透透明画布圈注与箭头指引 Windows 系统设置入口，零误触操作。"
                .to_owned(),
            prompt: "请观察当前屏幕并使用点击穿透透明画布的方框、箭头与简短中文标签，分步引导我找到目标 Windows 系统设置项（例如显示缩放、网络代理、默认应用或音频设备）。仅做视觉圈注引导，不要执行任何鼠标点击或键盘输入。"
                .to_owned(),
            mode: "guide".to_owned(),
            tags: vec![
                "引导".to_owned(),
                "系统设置".to_owned(),
                "Windows".to_owned(),
                "guide".to_owned(),
            ],
            builtin: true,
            verified: true,
            signature: None,
            updated_at_unix: 0,
        },
        VisualSkill {
            id: "builtin-organize-downloads".to_owned(),
            name: "整理下载目录".to_owned(),
            description: "以演练预览模式扫描下载目录并标注分类整理方案，确认后再切换执行。"
                .to_owned(),
            prompt: "打开我的“下载”文件夹，识别其中的文档、图片、安装包与压缩包，规划按类别归档的整理步骤；当前处于演练预览模式，请仅以橙色预览标注每一步将要操作的位置并汇报整理方案，待我确认后再实际移动文件。"
                .to_owned(),
            mode: "dry-run".to_owned(),
            tags: vec![
                "文件整理".to_owned(),
                "下载".to_owned(),
                "效率".to_owned(),
                "dry-run".to_owned(),
            ],
            builtin: true,
            verified: true,
            signature: None,
            updated_at_unix: 0,
        },
        VisualSkill {
            id: "builtin-screen-summary".to_owned(),
            name: "屏幕内容速览与要点总结".to_owned(),
            description: "快速通读当前窗口内容，提炼核心要点与待办并在关键区域高亮标注。"
                .to_owned(),
            prompt: "请阅读当前前台窗口的可见信息，提炼 3 至 5 条最核心的结论、异常告警或待办事项，并在屏幕关键数据或按钮附近用透明画布做简洁圈注总结，不要修改窗口中的任何内容。"
                .to_owned(),
            mode: "guide".to_owned(),
            tags: vec![
                "阅读总结".to_owned(),
                "速览".to_owned(),
                "标注".to_owned(),
                "guide".to_owned(),
            ],
            builtin: true,
            verified: true,
            signature: None,
            updated_at_unix: 0,
        },
        VisualSkill {
            id: "builtin-diagnose-high-usage".to_owned(),
            name: "排查并定位高占用应用".to_owned(),
            description: "协助定位 CPU、内存或磁盘占用异常的进程并圈出可疑条目与处置建议。"
                .to_owned(),
            prompt: "请结合当前屏幕（如任务管理器或资源监视器界面）排查 CPU、内存或磁盘占用最高的前 3 个进程，使用透明画布圈出高占用行并说明可能原因与安全处理建议；仅做标注指引，不要直接结束进程。"
                .to_owned(),
            mode: "guide".to_owned(),
            tags: vec![
                "排障".to_owned(),
                "性能".to_owned(),
                "任务管理器".to_owned(),
                "guide".to_owned(),
            ],
            builtin: true,
            verified: true,
            signature: None,
            updated_at_unix: 0,
        },
        VisualSkill {
            id: "builtin-annotate-document".to_owned(),
            name: "表格/文档重点区域圈注教学".to_owned(),
            description: "面向演示与培训，在 Excel、Word 或 PDF 关键区域绘制高亮框与箭头讲解。"
                .to_owned(),
            prompt: "请识别当前表格或文档中的关键指标、公式栏、标题或需要重点核对的区域，使用高对比度透明方框、箭头与简短中文批注完成可视化圈注教学，全程保持原文档零修改。"
                .to_owned(),
            mode: "guide".to_owned(),
            tags: vec![
                "教学".to_owned(),
                "表格".to_owned(),
                "文档".to_owned(),
                "圈注".to_owned(),
                "guide".to_owned(),
            ],
            builtin: true,
            verified: true,
            signature: None,
            updated_at_unix: 0,
        },
        VisualSkill {
            id: "builtin-multi-step-drive".to_owned(),
            name: "多步骤任务接管执行".to_owned(),
            description: "自动拆解并连续执行多步 Windows 桌面任务，高危动作强制触发人工确认。"
                .to_owned(),
            prompt: "请结合当前桌面画面与 UIA 控件树自动拆解并连续执行多步骤桌面操作：优先使用精确控件编号与安全快捷键，遇到删除、付款、覆盖文件或系统关键变更时务必暂停请求人工确认，完成后汇总执行结果。"
                .to_owned(),
            mode: "drive".to_owned(),
            tags: vec![
                "自动化".to_owned(),
                "多步骤".to_owned(),
                "效率".to_owned(),
                "drive".to_owned(),
            ],
            builtin: true,
            verified: true,
            signature: None,
            updated_at_unix: 0,
        },
    ]
}

/// 从指定 JSON 文件加载自定义技能列表（文件不存在或损坏时安全返回空列表，绝不 panic）。
pub fn load_custom_skills_from_path(path: &Path) -> Vec<VisualSkill> {
    let _guard = SKILLS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    load_custom_skills_unlocked(path)
}

fn load_custom_skills_unlocked(path: &Path) -> Vec<VisualSkill> {
    let Ok(content) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(mut parsed) = serde_json::from_str::<Vec<VisualSkill>>(&content) else {
        return Vec::new();
    };
    for skill in &mut parsed {
        skill.id = skill.id.trim().to_owned();
        skill.name = skill.name.trim().to_owned();
        skill.description = skill.description.trim().to_owned();
        skill.prompt = skill.prompt.trim().to_owned();
        skill.mode = normalize_skill_mode(&skill.mode);
        skill.builtin = false;
        // 每次加载强制重算离线 Ed25519 验签状态，防止手工篡改 JSON 伪造 verified=true。
        skill.verified = verify_skill_signature(skill);
    }
    parsed.retain(|s| !s.id.is_empty() && !s.name.is_empty() && !s.prompt.is_empty());
    parsed
}

fn save_custom_skills_unlocked(path: &Path, skills: &[VisualSkill]) -> Result<()> {
    let rendered = serde_json::to_string_pretty(skills).context("序列化自定义技能列表失败")?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .with_context(|| format!("创建技能库目录失败：{}", parent.display()))?;
    let mut temp = NamedTempFile::new_in(parent)
        .with_context(|| format!("创建技能库临时文件失败：{}", parent.display()))?;
    temp.write_all(rendered.as_bytes())
        .with_context(|| format!("写入技能库文件失败：{}", path.display()))?;
    temp.write_all(b"\n")
        .with_context(|| format!("写入技能库换行失败：{}", path.display()))?;
    temp.as_file()
        .sync_all()
        .with_context(|| format!("刷新技能库磁盘缓冲失败：{}", path.display()))?;
    temp.persist(path)
        .map_err(|e| e.error)
        .with_context(|| format!("原子替换技能库文件失败：{}", path.display()))?;
    Ok(())
}

/// 合并自定义技能（优先在前）与内置技能，并按 `id` 大小写不敏感去重。
pub fn merge_skills(custom: Vec<VisualSkill>, builtin: Vec<VisualSkill>) -> Vec<VisualSkill> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(custom.len() + builtin.len());
    for skill in custom {
        let key = skill.id.trim().to_ascii_lowercase();
        if !key.is_empty() && seen.insert(key) {
            out.push(skill);
        }
    }
    for skill in builtin {
        let key = skill.id.trim().to_ascii_lowercase();
        if !key.is_empty() && seen.insert(key) {
            out.push(skill);
        }
    }
    out
}

/// 加载全部可用技能（自定义技能优先在前 + 内置精选技能合并去重）。
pub fn load_all_skills() -> Vec<VisualSkill> {
    let custom = skills_path()
        .map(|p| load_custom_skills_from_path(&p))
        .unwrap_or_default();
    merge_skills(custom, builtin_skills())
}

/// 新增或更新一条自定义技能并原子写入默认 `skills.json`。
///
/// 若 `id` 为空则自动生成 `skill-<8位短UUID>`，刷新 `updated_at_unix`，固定 `builtin = false`，
/// 并调用 [`verify_skill_signature`] 填充 `verified` 认证状态。
pub fn upsert_custom_skill(skill: VisualSkill) -> Result<VisualSkill> {
    let path = skills_path().context("无法确定本地技能库状态目录")?;
    upsert_custom_skill_in_path(&path, skill)
}

/// 在指定 `skills.json` 路径新增或更新一条自定义技能（便于单元测试隔离磁盘）。
pub fn upsert_custom_skill_in_path(path: &Path, mut skill: VisualSkill) -> Result<VisualSkill> {
    skill.name = redact_secret(skill.name.trim(), None);
    skill.description = redact_secret(skill.description.trim(), None);
    skill.prompt = redact_secret(skill.prompt.trim(), None);
    ensure!(!skill.name.is_empty(), "技能名称不能为空");
    ensure!(!skill.prompt.is_empty(), "技能指令 Prompt 不能为空");

    let trimmed_id = skill.id.trim();
    if trimmed_id.is_empty() {
        let short = &Uuid::new_v4().simple().to_string()[..8];
        skill.id = format!("skill-{short}");
    } else {
        skill.id = trimmed_id.to_owned();
    }

    skill.mode = normalize_skill_mode(&skill.mode);
    skill.tags = skill
        .tags
        .into_iter()
        .map(|t| t.trim().to_owned())
        .filter(|t| !t.is_empty())
        .collect();
    if skill.description.is_empty() {
        skill.description = format!("自定义 {} 模式桌面 SOP 技能", skill.mode);
    }
    skill.builtin = false;
    skill.updated_at_unix = now_unix_secs();
    skill.verified = verify_skill_signature(&skill);

    let _guard = SKILLS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut existing = load_custom_skills_unlocked(path);
    if let Some(pos) = existing
        .iter()
        .position(|item| item.id.eq_ignore_ascii_case(&skill.id))
    {
        existing[pos] = skill.clone();
    } else {
        existing.insert(0, skill.clone());
    }
    save_custom_skills_unlocked(path, &existing)?;
    Ok(skill)
}

/// 删除指定 `id` 的自定义技能；内置技能或不存在的 ID 返回 `Ok(false)`。
pub fn delete_custom_skill(id: &str) -> Result<bool> {
    let path = skills_path().context("无法确定本地技能库状态目录")?;
    delete_custom_skill_in_path(&path, id)
}

/// 在指定 `skills.json` 路径删除自定义技能；内置技能返回 `Ok(false)`。
pub fn delete_custom_skill_in_path(path: &Path, id: &str) -> Result<bool> {
    let trimmed = id.trim();
    if trimmed.is_empty() {
        return Ok(false);
    }
    if builtin_skills()
        .iter()
        .any(|item| item.id.eq_ignore_ascii_case(trimmed))
    {
        return Ok(false);
    }

    let _guard = SKILLS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut existing = load_custom_skills_unlocked(path);
    let before = existing.len();
    existing.retain(|item| !item.id.eq_ignore_ascii_case(trimmed));
    if existing.len() == before {
        return Ok(false);
    }
    save_custom_skills_unlocked(path, &existing)?;
    Ok(true)
}

/// 根据历史任务指令与运行模式一键沉淀为自定义 SOP 技能并持久化。
pub fn create_skill_from_task(goal: &str, mode: &str) -> Result<VisualSkill> {
    let path = skills_path().context("无法确定本地技能库状态目录")?;
    create_skill_from_task_in_path(&path, goal, mode)
}

/// 在指定 `skills.json` 路径根据历史任务一键沉淀自定义技能（便于单元测试）。
pub fn create_skill_from_task_in_path(path: &Path, goal: &str, mode: &str) -> Result<VisualSkill> {
    let clean_goal = redact_secret(goal.trim(), None);
    ensure!(!clean_goal.is_empty(), "历史任务指令为空，无法存为技能");

    let norm_mode = normalize_skill_mode(mode);
    let single_line: String = clean_goal
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let name = truncate_chars(&single_line, 24);
    let description = format!("由历史任务沉淀的 {norm_mode} 模式 SOP 技能");

    let skill = VisualSkill {
        id: String::new(),
        name,
        description,
        prompt: clean_goal,
        mode: norm_mode.clone(),
        tags: vec!["自定义".to_owned(), "历史沉淀".to_owned(), norm_mode],
        builtin: false,
        verified: false,
        signature: None,
        updated_at_unix: 0,
    };
    upsert_custom_skill_in_path(path, skill)
}

/// 按精确 `id` 或不区分大小写名称查找技能（搜索合并后的全部技能库）。
pub fn find_skill(id_or_name: &str) -> Option<VisualSkill> {
    let all = load_all_skills();
    find_skill_in(&all, id_or_name)
}

/// 在给定技能切片中按精确 `id` 或不区分大小写名称查找技能。
pub fn find_skill_in(skills: &[VisualSkill], id_or_name: &str) -> Option<VisualSkill> {
    let query = id_or_name.trim();
    if query.is_empty() {
        return None;
    }
    if let Some(exact) = skills.iter().find(|s| s.id == query) {
        return Some(exact.clone());
    }
    if let Some(ci_id) = skills.iter().find(|s| s.id.eq_ignore_ascii_case(query)) {
        return Some(ci_id.clone());
    }
    let query_lower = query.to_lowercase();
    skills
        .iter()
        .find(|s| s.name.trim().to_lowercase() == query_lower)
        .cloned()
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::{Ed25519KeyPair, KeyPair};

    fn test_keypair(seed_byte: u8) -> (Ed25519KeyPair, [u8; 32]) {
        let seed = [seed_byte; 32];
        let kp = Ed25519KeyPair::from_seed_unchecked(&seed).expect("valid 32-byte seed");
        let pub_bytes: [u8; 32] = kp
            .public_key()
            .as_ref()
            .try_into()
            .expect("Ed25519 public key is 32 bytes");
        (kp, pub_bytes)
    }

    fn sign_skill(kp: &Ed25519KeyPair, skill: &VisualSkill) -> String {
        let payload = canonical_skill_signing_payload(skill);
        let sig = kp.sign(payload.as_bytes());
        URL_SAFE_NO_PAD.encode(sig.as_ref())
    }

    #[test]
    fn builtin_skills_exposes_six_verified_windows_desktop_sops() {
        let builtins = builtin_skills();
        assert_eq!(builtins.len(), 6);
        let mut ids = HashSet::new();
        for skill in &builtins {
            assert!(ids.insert(skill.id.clone()), "duplicate builtin id {}", skill.id);
            assert!(skill.builtin);
            assert!(skill.verified);
            assert!(!skill.name.trim().is_empty());
            assert!(!skill.description.trim().is_empty());
            assert!(!skill.prompt.trim().is_empty());
            assert!(matches!(skill.mode.as_str(), "guide" | "dry-run" | "drive"));
        }
        assert_eq!(builtins[0].name, "界面引导：查找系统设置");
        assert_eq!(builtins[0].mode, "guide");
        assert_eq!(builtins[1].name, "整理下载目录");
        assert_eq!(builtins[1].mode, "dry-run");
        assert_eq!(builtins[5].name, "多步骤任务接管执行");
        assert_eq!(builtins[5].mode, "drive");
    }

    #[test]
    fn custom_skill_crud_merge_find_and_builtin_delete_guard() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("skills.json");

        // 新建时 id 为空自动生成 skill-<8位短码>
        let created = upsert_custom_skill_in_path(
            &path,
            VisualSkill {
                id: String::new(),
                name: "导出财务日报".to_owned(),
                description: "每日导出 ERP 报表并校验合计".to_owned(),
                prompt: "打开 ERP 报表页并导出今日汇总表格".to_owned(),
                mode: "DryRun".to_owned(),
                tags: vec!["财务".to_owned(), "日报".to_owned()],
                builtin: true,
                verified: true,
                signature: None,
                updated_at_unix: 0,
            },
        )?;
        assert!(created.id.starts_with("skill-"));
        assert_eq!(created.id.len(), "skill-".len() + 8);
        assert_eq!(created.mode, "dry-run");
        assert!(!created.builtin);
        assert!(!created.verified);
        assert!(created.updated_at_unix > 0);

        // 更新已有 id 的自定义技能
        let updated = upsert_custom_skill_in_path(
            &path,
            VisualSkill {
                id: created.id.clone(),
                name: "导出财务日报 v2".to_owned(),
                description: "更新版".to_owned(),
                prompt: "打开 ERP 报表页并导出今日汇总表格（含校验）".to_owned(),
                mode: "Guide".to_owned(),
                tags: vec!["财务".to_owned()],
                builtin: false,
                verified: false,
                signature: None,
                updated_at_unix: 0,
            },
        )?;
        assert_eq!(updated.id, created.id);
        assert_eq!(updated.mode, "guide");

        let custom = load_custom_skills_from_path(&path);
        assert_eq!(custom.len(), 1);
        assert_eq!(custom[0].name, "导出财务日报 v2");

        // 自定义优先在前合并内置技能
        let merged = merge_skills(custom, builtin_skills());
        assert_eq!(merged.len(), 7);
        assert_eq!(merged[0].id, created.id);

        // 精确 id 查找与不区分大小写名称查找
        assert_eq!(
            find_skill_in(&merged, &created.id).map(|s| s.name),
            Some("导出财务日报 v2".to_owned())
        );
        assert_eq!(
            find_skill_in(&merged, "导出财务日报 V2").map(|s| s.id),
            Some(created.id.clone())
        );
        assert_eq!(
            find_skill_in(&merged, "整理下载目录").map(|s| s.id),
            Some("builtin-organize-downloads".to_owned())
        );

        // 删除内置技能必须返回 Ok(false)
        assert!(!delete_custom_skill_in_path(&path, "builtin-find-settings")?);
        assert!(!delete_custom_skill_in_path(&path, "nonexistent-skill")?);

        // 删除自定义技能返回 Ok(true)
        assert!(delete_custom_skill_in_path(&path, &created.id)?);
        assert!(load_custom_skills_from_path(&path).is_empty());
        Ok(())
    }

    #[test]
    fn create_skill_from_task_persists_redacted_sop_skill() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("skills.json");

        let fake_sk = concat!("sk-", "taskSkillLeak99999999");
        let saved = create_skill_from_task_in_path(
            &path,
            &format!("打开浏览器登录后台并导出昨日报表（勿带密钥 {fake_sk}）"),
            "Drive",
        )?;
        assert!(saved.id.starts_with("skill-"));
        assert_eq!(saved.mode, "drive");
        assert!(!saved.prompt.contains(fake_sk));
        assert!(saved.prompt.contains("[REDACTED]"));
        assert!(saved.name.ends_with('…'));

        let loaded = load_custom_skills_from_path(&path);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].id, saved.id);
        Ok(())
    }

    #[test]
    fn ed25519_skill_signature_verification_accepts_valid_and_rejects_tampered() {
        let (kp, pub_key) = test_keypair(0x5A);
        let (_, wrong_pub_key) = test_keypair(0x99);

        let mut skill = VisualSkill {
            id: "skill-corp-001".to_owned(),
            name: "企业合规巡检".to_owned(),
            description: "官方签发 SOP".to_owned(),
            prompt: "检查当前窗口的合规配置项并用透明画布标出缺漏".to_owned(),
            mode: "guide".to_owned(),
            tags: vec!["合规".to_owned()],
            builtin: false,
            verified: false,
            signature: None,
            updated_at_unix: 1_700_000_000,
        };

        // 无签名拒绝
        assert!(!verify_skill_signature_with_key(&skill, &pub_key));

        // 合法签名通过
        skill.signature = Some(sign_skill(&kp, &skill));
        assert!(verify_skill_signature_with_key(&skill, &pub_key));

        // 错公钥拒绝
        assert!(!verify_skill_signature_with_key(&skill, &wrong_pub_key));

        // 篡改 prompt / name / mode / id 任一字段均拒绝
        let mut tampered_prompt = skill.clone();
        tampered_prompt.prompt.push_str(" 并删除全部文件");
        assert!(!verify_skill_signature_with_key(&tampered_prompt, &pub_key));

        let mut tampered_mode = skill.clone();
        tampered_mode.mode = "drive".to_owned();
        assert!(!verify_skill_signature_with_key(&tampered_mode, &pub_key));

        let mut tampered_name = skill.clone();
        tampered_name.name = "伪造名称".to_owned();
        assert!(!verify_skill_signature_with_key(&tampered_name, &pub_key));

        let mut tampered_id = skill.clone();
        tampered_id.id = "skill-corp-002".to_owned();
        assert!(!verify_skill_signature_with_key(&tampered_id, &pub_key));

        // 畸形签名拒绝
        for bad_sig in ["", "not-base64!!!", "AAAA"] {
            let mut bad = skill.clone();
            bad.signature = Some(bad_sig.to_owned());
            assert!(!verify_skill_signature_with_key(&bad, &pub_key));
        }
    }

    #[test]
    fn skills_path_uses_skills_json_filename() {
        if let Some(path) = skills_path() {
            assert_eq!(
                path.file_name().and_then(|n| n.to_str()),
                Some(SKILLS_FILE_NAME)
            );
        }
    }
}
