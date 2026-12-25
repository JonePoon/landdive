//! Standard `SKILL.md` skill directory loader and built-in engineering skill library.
//!
//! Built-in skills are concise original Chinese summaries inspired by:
//! - Lauren Tan / poteto pstack (MIT)
//! - xiaoming728/mstack & manjunani/mstack
//! - `poteto-engineering-governance`

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};

const MAX_SCAN_DEPTH: usize = 8;
const MAX_SKILL_FILES: usize = 500;
const MAX_SKILL_FILE_BYTES: u64 = 256 * 1024;
const SKIP_DIRS: &[&str] = &[".git", "target", "node_modules", ".worktrees"];

/// Lightweight summary of a discovered or built-in skill.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillSummary {
    pub id: String,
    pub name: String,
    pub description: String,
    pub tags: Vec<String>,
    pub paths: Vec<String>,
    pub builtin: bool,
    pub dir: Option<PathBuf>,
}

/// Full loaded skill entry.
#[derive(Clone, Debug)]
pub struct SkillEntry {
    pub summary: SkillSummary,
    pub body: String,
}

/// Parsed YAML frontmatter fields from a `SKILL.md` file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SkillFrontmatter {
    pub name: Option<String>,
    pub description: Option<String>,
    pub paths: Vec<String>,
    pub tags: Vec<String>,
}

/// Parse minimal YAML frontmatter (`---\n...\n---`) from a `SKILL.md` document.
///
/// Never panics: on malformed or missing frontmatter, degrades gracefully to
/// `(SkillFrontmatter::default(), raw)`.
pub fn parse_frontmatter(raw: &str) -> (SkillFrontmatter, &str) {
    let trimmed = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let Some(after_open) = trimmed
        .strip_prefix("---\r\n")
        .or_else(|| trimmed.strip_prefix("---\n"))
    else {
        return (SkillFrontmatter::default(), raw);
    };

    let mut fm_end = None;
    let mut body_start = None;
    let mut offset = 0usize;
    for line in after_open.split_inclusive('\n') {
        let stripped = line.trim_end_matches(['\r', '\n']);
        if stripped.trim() == "---" {
            fm_end = Some(offset);
            body_start = Some(offset + line.len());
            break;
        }
        offset += line.len();
    }

    let (Some(end), Some(bstart)) = (fm_end, body_start) else {
        return (SkillFrontmatter::default(), raw);
    };

    let fm_text = &after_open[..end];
    let body = &after_open[bstart..];
    let fm = parse_yaml_subset(fm_text);
    (fm, body)
}

fn unquote_yaml_scalar(s: &str) -> String {
    let t = s.trim();
    if t.len() >= 2
        && ((t.starts_with('"') && t.ends_with('"'))
            || (t.starts_with('\'') && t.ends_with('\'')))
    {
        return t[1..t.len() - 1].to_owned();
    }
    t.to_owned()
}

fn parse_inline_yaml_list(val: &str) -> Option<Vec<String>> {
    let t = val.trim();
    if t.starts_with('[') && t.ends_with(']') {
        let inner = &t[1..t.len() - 1];
        let items = inner
            .split(',')
            .map(unquote_yaml_scalar)
            .filter(|s| !s.is_empty())
            .collect();
        return Some(items);
    }
    None
}

fn parse_yaml_subset(fm_text: &str) -> SkillFrontmatter {
    let mut fm = SkillFrontmatter::default();
    let lines: Vec<&str> = fm_text.lines().collect();
    let mut i = 0usize;

    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            i += 1;
            continue;
        }
        let indent = line.len() - line.trim_start().len();
        if indent > 0 {
            i += 1;
            continue;
        }
        let Some((raw_key, raw_val)) = line.split_once(':') else {
            i += 1;
            continue;
        };
        let key = raw_key.trim().to_ascii_lowercase();
        let val = raw_val.trim();

        match key.as_str() {
            "name" => {
                if !val.is_empty() {
                    fm.name = Some(unquote_yaml_scalar(val));
                }
                i += 1;
            }
            "description" => {
                if matches!(val, ">" | ">-" | "|" | "|-") {
                    let is_folded = val.starts_with('>');
                    let mut parts = Vec::new();
                    i += 1;
                    while i < lines.len() {
                        let sub = lines[i];
                        if sub.trim().is_empty() {
                            if !is_folded {
                                parts.push(String::new());
                            }
                            i += 1;
                            continue;
                        }
                        let sub_indent = sub.len() - sub.trim_start().len();
                        if sub_indent == 0 {
                            break;
                        }
                        parts.push(sub.trim().to_owned());
                        i += 1;
                    }
                    let joined = if is_folded {
                        parts.join(" ")
                    } else {
                        parts.join("\n")
                    };
                    if !joined.trim().is_empty() {
                        fm.description = Some(joined.trim().to_owned());
                    }
                } else {
                    let mut parts = Vec::new();
                    if !val.is_empty() {
                        parts.push(unquote_yaml_scalar(val));
                    }
                    i += 1;
                    while i < lines.len() {
                        let sub = lines[i];
                        if sub.trim().is_empty() {
                            break;
                        }
                        let sub_indent = sub.len() - sub.trim_start().len();
                        if sub_indent == 0 {
                            break;
                        }
                        parts.push(sub.trim().to_owned());
                        i += 1;
                    }
                    let joined = parts.join(" ");
                    if !joined.trim().is_empty() {
                        fm.description = Some(joined.trim().to_owned());
                    }
                }
            }
            "paths" | "tags" => {
                let target = if key == "paths" {
                    &mut fm.paths
                } else {
                    &mut fm.tags
                };
                if let Some(items) = parse_inline_yaml_list(val) {
                    target.extend(items);
                    i += 1;
                } else if !val.is_empty() {
                    target.push(unquote_yaml_scalar(val));
                    i += 1;
                } else {
                    i += 1;
                    while i < lines.len() {
                        let sub = lines[i];
                        let sub_t = sub.trim();
                        if sub_t.is_empty() {
                            i += 1;
                            continue;
                        }
                        if let Some(item) = sub_t.strip_prefix("- ") {
                            let v = unquote_yaml_scalar(item);
                            if !v.is_empty() {
                                target.push(v);
                            }
                            i += 1;
                        } else if sub.len() - sub.trim_start().len() > 0 {
                            i += 1;
                        } else {
                            break;
                        }
                    }
                }
            }
            _ => {
                i += 1;
            }
        }
    }

    fm
}

fn fallback_description(body: &str) -> String {
    for line in body.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') || t.starts_with("```") {
            continue;
        }
        let truncated: String = t.chars().take(120).collect();
        return truncated;
    }
    String::new()
}

fn normalize_skill_id(raw: &str) -> String {
    raw.trim().to_ascii_lowercase()
}

/// Repository of built-in and filesystem-discovered `SKILL.md` skills.
#[derive(Clone, Debug, Default)]
pub struct SkillLibrary {
    entries: Vec<SkillEntry>,
    index_by_id: HashMap<String, usize>,
}

impl SkillLibrary {
    /// Discover skills from built-ins, user home directories, workspace directories, and `extra_dirs`.
    ///
    /// Priority (highest wins on duplicate `id`):
    /// `extra_dirs` > workspace `.agents/.claude/.cursor/skills` > user home `.claude/.codex/.config/alma/skills` > built-ins.
    pub fn discover(workspace: &Path, extra_dirs: &[PathBuf], include_builtins: bool) -> Self {
        let mut dirs: Vec<PathBuf> = Vec::new();

        if let Some(home) = user_home_dir() {
            dirs.push(home.join(".claude").join("skills"));
            dirs.push(home.join(".codex").join("skills"));
            dirs.push(home.join(".config").join("alma").join("skills"));
            dirs.push(
                home.join(".config")
                    .join("landdive")
                    .join("skill-packs")
                    .join("mstack")
                    .join("skills"),
            );
            dirs.push(
                home.join(".config")
                    .join("landdive")
                    .join("skill-packs")
                    .join("pstack")
                    .join("skills"),
            );
        }

        dirs.push(workspace.join(".agents").join("skills"));
        dirs.push(workspace.join(".claude").join("skills"));
        dirs.push(workspace.join(".cursor").join("skills"));
        dirs.extend(extra_dirs.iter().cloned());

        Self::from_dirs(&dirs, include_builtins)
    }

    /// Load skills from an explicit ordered list of directories (later directories override earlier ones).
    pub fn from_dirs(dirs: &[PathBuf], include_builtins: bool) -> Self {
        let mut lib = Self::default();
        if include_builtins {
            for entry in builtin_skills() {
                lib.insert_or_replace(entry);
            }
        }
        for dir in dirs {
            let mut scanned = 0usize;
            if dir.is_dir() {
                scan_skill_dir(dir, 0, &mut scanned, &mut lib);
            }
        }
        lib
    }

    fn insert_or_replace(&mut self, entry: SkillEntry) {
        let key = normalize_skill_id(&entry.summary.id);
        if let Some(&idx) = self.index_by_id.get(&key) {
            self.entries[idx] = entry;
        } else {
            let idx = self.entries.len();
            self.index_by_id.insert(key, idx);
            self.entries.push(entry);
        }
    }

    pub fn list(&self) -> Vec<SkillSummary> {
        self.entries.iter().map(|e| e.summary.clone()).collect()
    }

    pub fn get(&self, id: &str) -> Option<&SkillEntry> {
        self.index_by_id
            .get(&normalize_skill_id(id))
            .map(|&idx| &self.entries[idx])
    }

    /// Case-insensitive substring search across `id`, `name`, `description`, and `tags`.
    pub fn find(&self, query: &str) -> Vec<SkillSummary> {
        let q = query.trim().to_ascii_lowercase();
        if q.is_empty() {
            return self.list();
        }
        self.entries
            .iter()
            .filter(|e| {
                e.summary.id.to_ascii_lowercase().contains(&q)
                    || e.summary.name.to_ascii_lowercase().contains(&q)
                    || e.summary.description.to_ascii_lowercase().contains(&q)
                    || e.summary
                        .tags
                        .iter()
                        .any(|t| t.to_ascii_lowercase().contains(&q))
            })
            .map(|e| e.summary.clone())
            .collect()
    }

    /// Assemble a prompt bundle containing explicit skills plus up to 3 task-relevant skills,
    /// bounded by `max_chars`.
    pub fn skill_prompt_bundle(
        &self,
        explicit_ids: &[String],
        task_text: &str,
        max_chars: usize,
    ) -> String {
        let mut selected: Vec<(&SkillEntry, bool)> = Vec::new();
        let mut seen = HashMap::<String, ()>::new();

        for id in explicit_ids {
            if let Some(entry) = self.get(id) {
                let key = normalize_skill_id(&entry.summary.id);
                if seen.insert(key, ()).is_none() {
                    selected.push((entry, true));
                }
            }
        }

        let tokens = tokenize_keywords(task_text);
        if !tokens.is_empty() {
            let mut scored: Vec<(usize, &SkillEntry)> = self
                .entries
                .iter()
                .filter(|e| !seen.contains_key(&normalize_skill_id(&e.summary.id)))
                .filter_map(|e| {
                    let hay = format!(
                        "{} {} {} {}",
                        e.summary.id,
                        e.summary.name,
                        e.summary.description,
                        e.summary.tags.join(" ")
                    )
                    .to_ascii_lowercase();
                    let score = tokens.iter().filter(|t| hay.contains(t.as_str())).count();
                    (score > 0).then_some((score, e))
                })
                .collect();
            scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.summary.id.cmp(&b.1.summary.id)));
            for (_, entry) in scored.into_iter().take(3) {
                selected.push((entry, false));
            }
        }

        if selected.is_empty() {
            return String::new();
        }

        let mut footer = String::from("\n### 已挂载技能目录\n");
        for (entry, _) in &selected {
            let dir_str = entry
                .summary
                .dir
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "<builtin>".to_owned());
            footer.push_str(&format!("- `{}`: {}\n", entry.summary.id, dir_str));
        }
        footer.push_str("如需 playbook/references/脚本详情，调用 `read_skill` 工具。\n");
        footer.push_str(
            "引用同包其它技能时直接用其 skill_id 调用 read_skill（如 principle-laziness-protocol），不要用 `../` 路径。\n",
        );

        let mut out = String::from("## 已激活工程技能（SKILL.md）\n");
        let budget = max_chars.saturating_sub(footer.chars().count());

        for (entry, is_explicit) in &selected {
            let section = format!(
                "\n### 技能：{} (`{}`)\n{}\n{}\n",
                entry.summary.name,
                entry.summary.id,
                entry.summary.description,
                entry.body.trim()
            );
            let current_len = out.chars().count();
            if current_len >= budget {
                break;
            }
            let remaining = budget - current_len;
            if section.chars().count() <= remaining {
                out.push_str(&section);
            } else if *is_explicit || remaining > 120 {
                let truncated: String = section.chars().take(remaining.saturating_sub(16)).collect();
                out.push_str(&truncated);
                out.push_str("\n...[已截断]\n");
                break;
            } else {
                break;
            }
        }

        out.push_str(&footer);
        if out.chars().count() > max_chars {
            out.chars().take(max_chars).collect()
        } else {
            out
        }
    }

    /// Read `SKILL.md` (when `rel_path` is `None`, `""`, or `"SKILL.md"`) or a resource file
    /// inside the skill's own directory. Rejects `..` and symlink escapes outside the skill dir.
    pub fn read_skill_resource(&self, skill_id: &str, rel_path: Option<&str>) -> Result<String> {
        let entry = self
            .get(skill_id)
            .ok_or_else(|| anyhow!("未找到技能 `{skill_id}`"))?;
        let rel = rel_path.unwrap_or("").trim();
        if rel.is_empty() || rel.eq_ignore_ascii_case("SKILL.md") {
            return Ok(entry.body.clone());
        }
        let Some(skill_dir) = &entry.summary.dir else {
            bail!("内置技能 `{skill_id}` 没有外部资源文件 `{rel}`");
        };
        if Path::new(rel).is_absolute() {
            bail!("技能资源路径不允许绝对路径：`{rel}`");
        }
        let canonical_dir = fs::canonicalize(skill_dir)
            .with_context(|| format!("无法解析技能目录：{}", skill_dir.display()))?;
        let candidate = skill_dir.join(rel);
        let canonical_target = fs::canonicalize(&candidate)
            .with_context(|| format!("技能资源不存在或无法访问：`{rel}`"))?;
        if !canonical_target.starts_with(&canonical_dir) {
            bail!("拒绝读取技能目录之外的路径：`{rel}`");
        }
        let meta = fs::metadata(&canonical_target)
            .with_context(|| format!("读取技能资源元数据失败：`{rel}`"))?;
        if !meta.is_file() {
            bail!("目标不是普通文件：`{rel}`");
        }
        if meta.len() > MAX_SKILL_FILE_BYTES {
            bail!(
                "技能资源超过上限（{} > {} 字节）：`{rel}`",
                meta.len(),
                MAX_SKILL_FILE_BYTES
            );
        }
        fs::read_to_string(&canonical_target)
            .with_context(|| format!("读取技能资源失败：`{rel}`"))
    }
}

fn scan_skill_dir(dir: &Path, depth: usize, scanned: &mut usize, lib: &mut SkillLibrary) {
    if depth > MAX_SCAN_DEPTH || *scanned >= MAX_SKILL_FILES {
        return;
    }
    let Ok(read_dir) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<PathBuf> = read_dir.flatten().map(|e| e.path()).collect();
    entries.sort();

    for path in entries {
        if *scanned >= MAX_SKILL_FILES {
            break;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if path.is_dir() {
            if SKIP_DIRS.contains(&name) {
                continue;
            }
            scan_skill_dir(&path, depth + 1, scanned, lib);
        } else if name.eq_ignore_ascii_case("SKILL.md") {
            *scanned += 1;
            if let Ok(entry) = load_skill_file(&path) {
                lib.insert_or_replace(entry);
            }
        }
    }
}

fn load_skill_file(path: &Path) -> Result<SkillEntry> {
    let meta = fs::metadata(path)?;
    if meta.len() > MAX_SKILL_FILE_BYTES {
        bail!("SKILL.md exceeds 256KB limit");
    }
    let raw = fs::read_to_string(path)?;
    let (fm, body) = parse_frontmatter(&raw);
    let parent_dir = path.parent().map(Path::to_path_buf);
    let folder_name = parent_dir
        .as_ref()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .unwrap_or("unnamed-skill")
        .to_owned();

    let name = fm.name.filter(|s| !s.trim().is_empty()).unwrap_or_else(|| folder_name.clone());
    let id = normalize_skill_id(&name);
    let description = fm
        .description
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| fallback_description(body));

    Ok(SkillEntry {
        summary: SkillSummary {
            id,
            name,
            description,
            tags: fm.tags,
            paths: fm.paths,
            builtin: false,
            dir: parent_dir,
        },
        body: body.trim().to_owned(),
    })
}

fn user_home_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn tokenize_keywords(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric() && c != '-' && c != '_')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| s.chars().count() >= 2)
        .collect()
}

fn builtin_skills() -> Vec<SkillEntry> {
    vec![
        SkillEntry {
            summary: SkillSummary {
                id: "poteto-mode-core".to_owned(),
                name: "Poteto 工程核心模式".to_owned(),
                description: "首句复述用户目标与最小改动、先说数据形状、渐进披露按需读技能、结论必须验证。".to_owned(),
                tags: vec!["poteto".to_owned(), "planning".to_owned()],
                paths: Vec::new(),
                builtin: true,
                dir: None,
            },
            body: "1. 首句先用自己的话复述用户目标与本次最小改动边界。\n\
                   2. 先明确数据结构与状态形状，再写控制流与实现细节。\n\
                   3. 按需渐进披露读取子技能/参考文档，不一次性塞满上下文。\n\
                   4. 任何“已完成/已修复”结论必须附真实命令或测试输出证据。"
                .to_owned(),
        },
        SkillEntry {
            summary: SkillSummary {
                id: "poteto-principles".to_owned(),
                name: "Poteto 工程八项原则".to_owned(),
                description: "最小改动、数据形状先行、先减后加、边界纪律、先隔离再串行、操作幂等、质疑前提、构建杠杆。".to_owned(),
                tags: vec!["poteto".to_owned(), "principles".to_owned()],
                paths: Vec::new(),
                builtin: true,
                dir: None,
            },
            body: "- Laziness（最小改动）：只改解决问题必需的代码，不顺手重构无关模块。\n\
                   - Foundational（数据形状先行）：先定好类型与不变量。\n\
                   - Subtract Before You Add：先删冗余再加新抽象。\n\
                   - Boundary Discipline：严格遵守模块与文件可写范围边界。\n\
                   - Separate Before Serializing Shared State：先隔离再同步共享状态。\n\
                   - Make Operations Idempotent：重复执行不产生脏状态。\n\
                   - Attack the Premise：需求有矛盾时先暴露前提问题。\n\
                   - Build the Lever：优先用可复用的确定性脚本与测试替代人工核对。"
                .to_owned(),
        },
        SkillEntry {
            summary: SkillSummary {
                id: "poteto-governance".to_owned(),
                name: "Poteto 工程治理（R1/R2/R3）".to_owned(),
                description: "R1 文档转代码/lint/测试，R2 历史 bug 转属性测试与不变量证明，R3 先建安全网再做激进优化，严禁删测试凑通过。".to_owned(),
                tags: vec!["poteto".to_owned(), "governance".to_owned()],
                paths: Vec::new(),
                builtin: true,
                dir: None,
            },
            body: "- R1 规则代码化：把容易遗忘的文档约束下沉为类型、lint 或自动化测试。\n\
                   - R2 不变量与属性测试：把历史 bug 固化为回归/属性测试，用反例检验隐式假设。\n\
                   - R3 串行安全网：先补齐不变量与回归测试，再做性能优化或重构；严禁删除或放宽断言来凑通过。"
                .to_owned(),
        },
        SkillEntry {
            summary: SkillSummary {
                id: "mstack-think-spec".to_owned(),
                name: "Mstack 规划与任务卡规范".to_owned(),
                description: "先消歧与决策表，再输出含可写范围与真实可执行验收命令的五字段任务卡；小改动可直接执行。".to_owned(),
                tags: vec!["mstack".to_owned(), "spec".to_owned()],
                paths: Vec::new(),
                builtin: true,
                dir: None,
            },
            body: "1. 先消歧关键需求与边界，列出清晰决策点。\n\
                   2. 每张任务卡必须包含五字段：目标、可写范围（write_scope）、要求、真实可执行的验收命令（acceptance）、边界。\n\
                   3. 拆解任务时尽量让并发任务的 write_scope 互不重叠。"
                .to_owned(),
        },
        SkillEntry {
            summary: SkillSummary {
                id: "mstack-build-tdd".to_owned(),
                name: "Mstack 开发与 TDD 纪律".to_owned(),
                description: "基线测试先行、只改可写范围、优先 TDD、验收命令跑过且用例数>0、不靠放宽断言过关。".to_owned(),
                tags: vec!["mstack".to_owned(), "build".to_owned(), "tdd".to_owned()],
                paths: Vec::new(),
                builtin: true,
                dir: None,
            },
            body: "1. 改动前先确认基线状态与已有测试。\n\
                   2. 严格只修改任务卡允许的 write_scope 内文件。\n\
                   3. 优先编写失败用例再实现修复（TDD），确保验收用例数 > 0。\n\
                   4. 禁止通过删除测试或放宽断言来让验收通过。"
                .to_owned(),
        },
        SkillEntry {
            summary: SkillSummary {
                id: "mstack-verify-review".to_owned(),
                name: "Mstack 独立审查与验收规范".to_owned(),
                description: "review 与 verify 分离，独立会话审查，四态裁决（通过/不通过/待补验/阻塞），0 用例不算过，未跑真实路径只能判待补验。".to_owned(),
                tags: vec!["mstack".to_owned(), "verify".to_owned(), "review".to_owned()],
                paths: Vec::new(),
                builtin: true,
                dir: None,
            },
            body: "1. 审查（review）与验收（verify）必须独立于开发会话，不盲信 builder 自述。\n\
                   2. 四态裁决：pass（通过）/ fail（不通过）/ not_verified（待补验）/ blocked（阻塞）。\n\
                   3. 测试命令跑出 0 passed 一律判 not_verified，绝不视作通过。\n\
                   4. 未执行真实脚本验收的任务最高只能标为待补验（Unverified）。"
                .to_owned(),
        },
        SkillEntry {
            summary: SkillSummary {
                id: "mstack-scope-lock".to_owned(),
                name: "Mstack 范围锁与安全删除规范".to_owned(),
                description: "严格遵守 scope-lock 与安全删除，git push/merge/release 等外发或不可逆操作必须由用户亲自发起。".to_owned(),
                tags: vec!["mstack".to_owned(), "safety".to_owned()],
                paths: Vec::new(),
                builtin: true,
                dir: None,
            },
            body: "1. 严禁修改任务 write_scope 以外的文件，发现越界立即回退或上报。\n\
                   2. 严禁执行 git push、git reset --hard、删除工作区外文件等不可逆操作。\n\
                   3. 任何外发、合并或发布动作必须交由用户亲自确认和执行。"
                .to_owned(),
        },
    ]
}
