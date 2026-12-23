//! 企业合规治理策略（`policy.toml`）与脱敏结构化审计日志（`audit.jsonl`）。
//!
//! - Windows 默认读取 `%ProgramData%\Landdive\policy.toml`（非 Windows 为 `/etc/landdive/policy.toml`），
//!   可通过环境变量 `LANDDIVE_POLICY_PATH` 覆盖路径。
//! - 策略文件缺失或无读取权限时静默退回默认无限制策略；语法损坏时记录 `runtime.log` 告警并退回默认，绝不 panic。
//! - 审计日志写入 `%LOCALAPPDATA%\landdive\audit.jsonl`（非 Windows 为 `$XDG_STATE_HOME/landdive/audit.jsonl`），
//!   写盘前强制通过 [`crate::llm::config::redact_secret`] 脱敏，超 1 MiB 自动截断轮转且绝不 panic。

use std::{
    ffi::OsStr,
    fs::{self, OpenOptions},
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::{
    config::default_state_dir,
    llm::{AgentMode, LlmConfig, config::redact_secret},
};

/// 审计日志文件体积上限（1 MiB），超出后自动截断轮转防止磁盘膨胀。
pub const MAX_AUDIT_LOG_BYTES: u64 = 1024 * 1024;

/// 审计日志默认文件名。
pub const AUDIT_LOG_FILE_NAME: &str = "audit.jsonl";

/// 进程内审计日志写锁，避免多线程并发写盘导致 JSONL 行交错损坏。
static AUDIT_LOCK: Mutex<()> = Mutex::new(());

/// 由企业管理员下发、只读生效的组织安全治理策略。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EnterprisePolicy {
    pub allowed_base_url_hosts: Vec<String>,
    pub force_confirm_dangerous: bool,
    pub force_agent_mode: Option<AgentMode>,
    pub extra_sensitive_processes: Vec<String>,
    pub audit_log_enabled: bool,
    pub disable_mcp: bool,
}

impl EnterprisePolicy {
    /// 任一治理约束非空 / 为 `true` / 为 `Some` 时视为企业策略已激活。
    pub fn is_active(&self) -> bool {
        !self.allowed_base_url_hosts.is_empty()
            || self.force_confirm_dangerous
            || self.force_agent_mode.is_some()
            || !self.extra_sensitive_processes.is_empty()
            || self.audit_log_enabled
            || self.disable_mcp
    }

    /// 返回面向设置页与横幅展示的中文摘要条目列表。
    pub fn summary_lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        if !self.allowed_base_url_hosts.is_empty() {
            let hosts: Vec<&str> = self
                .allowed_base_url_hosts
                .iter()
                .map(|h| h.trim())
                .filter(|h| !h.is_empty())
                .collect();
            if !hosts.is_empty() {
                lines.push(format!("模型接口域名白名单：{}", hosts.join("、")));
            }
        }
        if self.force_confirm_dangerous {
            lines.push("高危操作人工确认已由组织强制开启（不可关闭）".to_owned());
        }
        if let Some(mode) = self.force_agent_mode {
            lines.push(format!("运行安全模式已由组织锁定为：{}", mode.label()));
        }
        if !self.extra_sensitive_processes.is_empty() {
            let procs: Vec<&str> = self
                .extra_sensitive_processes
                .iter()
                .map(|p| p.trim())
                .filter(|p| !p.is_empty())
                .collect();
            if !procs.is_empty() {
                lines.push(format!("额外隐私敏感进程拦截：{}", procs.join("、")));
            }
        }
        if self.audit_log_enabled {
            lines.push("已启用结构化合规审计日志（audit.jsonl）".to_owned());
        }
        if self.disable_mcp {
            lines.push("已禁用 MCP 外部桌面控制通道".to_owned());
        }
        lines
    }

    /// 校验目标模型接口 `base_url` 是否命中 `allowed_base_url_hosts` 白名单。
    ///
    /// - 当 `allowed_base_url_hosts` 为空时直接放行；
    /// - 非空时提取小写主机名（自动剥离协议、凭据、端口、路径及 IPv6 方括号 `[::1]`），
    ///   仅在匹配精确主机名或 `*.domain` 子域通配符时放行，否则 `bail!` 拦截。
    pub fn check_endpoint(&self, base_url: &str) -> Result<()> {
        if self.allowed_base_url_hosts.is_empty() {
            return Ok(());
        }
        let Some(host) = extract_url_host(base_url) else {
            bail!("组织安全策略已拦截模型请求：无法从接口地址解析有效主机名");
        };
        if self
            .allowed_base_url_hosts
            .iter()
            .any(|pattern| host_matches_pattern(&host, pattern))
        {
            return Ok(());
        }
        bail!(
            "组织安全策略已拦截未授权的模型接口主机 `{host}`（仅允许：{}）",
            self.allowed_base_url_hosts.join(", ")
        )
    }

    /// 大小写不敏感检查进程名是否命中企业追加的敏感隐私应用名单。
    pub fn is_extra_sensitive_process(&self, proc_name: &str) -> bool {
        let trimmed = proc_name.trim();
        if trimmed.is_empty() || self.extra_sensitive_processes.is_empty() {
            return false;
        }
        let base_name = trimmed.rsplit(['\\', '/']).next().unwrap_or(trimmed).trim();
        if base_name.is_empty() {
            return false;
        }
        let norm_candidate = base_name.to_ascii_lowercase();
        let candidate_stem = norm_candidate.strip_suffix(".exe").unwrap_or(&norm_candidate);

        self.extra_sensitive_processes.iter().any(|entry| {
            let norm_entry = entry.trim().to_ascii_lowercase();
            if norm_entry.is_empty() {
                return false;
            }
            let entry_stem = norm_entry.strip_suffix(".exe").unwrap_or(&norm_entry);
            norm_candidate == norm_entry || candidate_stem == entry_stem
        })
    }

    /// 将企业强制约束覆盖应用到运行时 [`LlmConfig`]。
    pub fn apply_to_llm_config(&self, cfg: &mut LlmConfig) {
        if self.force_confirm_dangerous {
            cfg.confirm_dangerous = true;
        }
        if let Some(mode) = self.force_agent_mode {
            cfg.agent_mode = mode;
        }
    }
}

/// 单条持久化 JSONL 审计日志记录。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditEntry {
    pub timestamp_unix: u64,
    pub pid: u32,
    pub source: String,
    pub action: String,
    pub target: String,
    pub approved: bool,
    pub detail: String,
}

fn resolve_policy_path_with(
    env_override: Option<&OsStr>,
    program_data: Option<&OsStr>,
) -> Option<PathBuf> {
    if let Some(raw) = env_override {
        if let Some(s) = raw.to_str() {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(PathBuf::from(trimmed));
            }
        } else if !raw.is_empty() {
            return Some(PathBuf::from(raw));
        }
    }
    #[cfg(windows)]
    {
        program_data
            .filter(|v| !v.is_empty())
            .map(|base| PathBuf::from(base).join("Landdive").join("policy.toml"))
    }
    #[cfg(not(windows))]
    {
        let _ = program_data;
        Some(PathBuf::from("/etc/landdive/policy.toml"))
    }
}

/// 返回企业策略文件路径：优先 `LANDDIVE_POLICY_PATH`，否则 Windows 为 `%ProgramData%\Landdive\policy.toml`，
/// 非 Windows 为 `/etc/landdive/policy.toml`。
pub fn policy_path() -> Option<PathBuf> {
    let env_override = std::env::var_os("LANDDIVE_POLICY_PATH");
    #[cfg(windows)]
    let program_data =
        std::env::var_os("ProgramData").or_else(|| std::env::var_os("PROGRAMDATA"));
    #[cfg(not(windows))]
    let program_data: Option<std::ffi::OsString> = None;
    resolve_policy_path_with(env_override.as_deref(), program_data.as_deref())
}

/// 返回默认结构化审计日志路径（`default_state_dir()/audit.jsonl`）。
pub fn audit_log_path() -> Option<PathBuf> {
    default_state_dir().map(|dir| dir.join(AUDIT_LOG_FILE_NAME))
}

/// 从指定路径读取并解析企业策略 TOML 文件。
pub fn load_policy_from_path(path: &Path) -> Result<EnterprisePolicy> {
    let content = fs::read_to_string(path)
        .with_context(|| format!("读取企业策略文件失败：{}", path.display()))?;
    toml::from_str::<EnterprisePolicy>(&content)
        .with_context(|| format!("解析企业策略 TOML 失败：{}", path.display()))
}

fn load_policy_or_default_with<F>(path: Option<&Path>, mut on_error: F) -> EnterprisePolicy
where
    F: FnMut(&Path, &str),
{
    let Some(path) = path else {
        return EnterprisePolicy::default();
    };
    let content = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(err)
            if matches!(
                err.kind(),
                ErrorKind::NotFound | ErrorKind::PermissionDenied
            ) =>
        {
            return EnterprisePolicy::default();
        }
        Err(err) => {
            on_error(path, &format!("读取企业策略失败：{err}"));
            return EnterprisePolicy::default();
        }
    };
    match toml::from_str::<EnterprisePolicy>(&content) {
        Ok(policy) => policy,
        Err(err) => {
            on_error(path, &format!("解析企业策略 TOML 失败：{err}"));
            EnterprisePolicy::default()
        }
    }
}

/// 读取当前生效的企业策略；文件不存在或无权限时返回默认空策略，解析失败写入 `runtime.log` 告警且绝不 panic。
pub fn load_active_policy() -> EnterprisePolicy {
    let path = policy_path();
    load_policy_or_default_with(path.as_deref(), |p, msg| {
        crate::output::append_runtime_log("POLICY", &format!("{} ({msg})", p.display()));
    })
}

/// 按当前生效的企业策略校验 `base_url` 主机名是否在白名单内。
pub fn check_endpoint_allowed(base_url: &str) -> Result<()> {
    load_active_policy().check_endpoint(base_url)
}

/// 按当前生效的企业策略判断进程名是否命中额外敏感隐私进程名单。
pub fn is_extra_sensitive_process(proc_name: &str) -> bool {
    load_active_policy().is_extra_sensitive_process(proc_name)
}

/// 按当前生效的企业策略将强制安全锁应用到 [`LlmConfig`]。
pub fn apply_policy_to_llm_config(cfg: &mut LlmConfig) {
    load_active_policy().apply_to_llm_config(cfg);
}

/// 记录一条脱敏结构化合规审计日志到 `audit.jsonl`。
///
/// 仅在非测试构建（`#[cfg(not(test))]`）且企业策略 `audit_log_enabled = true` 时写盘，
/// 避免单元测试污染本机状态目录；任何 I/O 错误均安全忽略，绝不 panic。
pub fn record_audit(source: &str, action: &str, target: &str, approved: bool, detail: &str) {
    #[cfg(test)]
    {
        let _ = (source, action, target, approved, detail);
    }
    #[cfg(not(test))]
    {
        if !load_active_policy().audit_log_enabled {
            return;
        }
        let Some(path) = audit_log_path() else {
            return;
        };
        record_audit_to_path(&path, source, action, target, approved, detail);
    }
}

/// 将一条脱敏后的结构化审计记录写入指定 `audit.jsonl` 路径；超过 1 MiB 自动截断轮转，绝不 panic。
pub fn record_audit_to_path(
    path: &Path,
    source: &str,
    action: &str,
    target: &str,
    approved: bool,
    detail: &str,
) {
    let entry = AuditEntry {
        timestamp_unix: now_unix_secs(),
        pid: std::process::id(),
        source: redact_secret(source, None),
        action: redact_secret(action, None),
        target: redact_secret(target, None),
        approved,
        detail: redact_secret(detail, None),
    };
    append_audit_entry(path, &entry, MAX_AUDIT_LOG_BYTES);
}

fn append_audit_entry(path: &Path, entry: &AuditEntry, max_bytes: u64) {
    let Ok(serialized) = serde_json::to_string(entry) else {
        return;
    };
    let _guard = AUDIT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        let _ = fs::create_dir_all(parent);
    }

    let existing_len = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let line_len = serialized.len() as u64 + 1;
    let should_truncate = max_bytes > 0
        && existing_len > 0
        && (existing_len >= max_bytes || existing_len.saturating_add(line_len) > max_bytes);

    let mut opts = OpenOptions::new();
    opts.create(true).write(true);
    if should_truncate {
        opts.truncate(true);
    } else {
        opts.append(true);
    }
    let Ok(mut file) = opts.open(path) else {
        return;
    };
    let _ = file.write_all(serialized.as_bytes());
    let _ = file.write_all(b"\n");
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// 从 URL 中提取小写规范化主机名（去协议、凭据、端口、路径、末尾点及 IPv6 方括号）。
fn extract_url_host(base_url: &str) -> Option<String> {
    let trimmed = base_url.trim();
    if trimmed.is_empty() {
        return None;
    }
    let after_scheme = match trimmed.split_once("://") {
        Some((scheme, rest)) => {
            if scheme.is_empty()
                || !scheme
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
            {
                return None;
            }
            rest
        }
        None => trimmed,
    };
    let authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, hp)| hp);
    if host_port.is_empty() {
        return None;
    }

    let raw_host = if let Some(rest) = host_port.strip_prefix('[') {
        let (ipv6, after_bracket) = rest.split_once(']')?;
        if let Some(port) = after_bracket.strip_prefix(':') {
            if port.is_empty() || !port.chars().all(|c| c.is_ascii_digit()) {
                return None;
            }
        } else if !after_bracket.is_empty() {
            return None;
        }
        ipv6
    } else if host_port.matches(':').count() == 1 {
        let (host, port) = host_port.split_once(':')?;
        if !port.is_empty() && !port.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        host
    } else {
        host_port
    };

    let normalized = raw_host.trim().trim_end_matches('.').to_ascii_lowercase();
    if normalized.is_empty()
        || normalized
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
    {
        return None;
    }
    Some(normalized)
}

fn normalize_host_pattern(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let inner = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    let normalized = inner.trim().trim_end_matches('.').to_ascii_lowercase();
    if normalized.is_empty() {
        None
    } else {
        Some(normalized)
    }
}

fn host_matches_pattern(host: &str, raw_pattern: &str) -> bool {
    let Some(pattern) = normalize_host_pattern(raw_pattern) else {
        return false;
    };
    if let Some(suffix) = pattern.strip_prefix("*.") {
        if suffix.is_empty() || suffix.starts_with('.') {
            return false;
        }
        host.strip_suffix(suffix)
            .is_some_and(|prefix| prefix.ends_with('.') && prefix.len() > 1)
    } else {
        host == pattern
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_policy_is_inactive_and_allows_all_endpoints() {
        let policy = EnterprisePolicy::default();
        assert!(!policy.is_active());
        assert!(policy.summary_lines().is_empty());
        assert!(policy.check_endpoint("https://api.openai.com/v1").is_ok());
        assert!(policy.check_endpoint("http://[::1]:11434/v1").is_ok());
        assert!(!policy.is_extra_sensitive_process("keepass.exe"));
    }

    #[test]
    fn endpoint_allowlist_supports_exact_hosts_wildcards_ports_and_ipv6() {
        let policy = EnterprisePolicy {
            allowed_base_url_hosts: vec![
                "api.openai.com".to_owned(),
                "*.corp.internal".to_owned(),
                "127.0.0.1".to_owned(),
                "[::1]".to_owned(),
            ],
            ..Default::default()
        };
        assert!(policy.is_active());

        // 放行精确主机名、大写主机名、自定义端口、路径、IPv6 与多级子域通配符
        assert!(policy.check_endpoint("https://API.OPENAI.COM/v1/chat").is_ok());
        assert!(policy.check_endpoint("https://api.openai.com:443/v1").is_ok());
        assert!(policy.check_endpoint("https://llm.corp.internal:8443/v1").is_ok());
        assert!(policy.check_endpoint("https://a.b.corp.internal/v1").is_ok());
        assert!(policy.check_endpoint("http://127.0.0.1:11434/v1").is_ok());
        assert!(policy.check_endpoint("http://[::1]:11434/v1").is_ok());
        assert!(policy.check_endpoint("http://[::1]/v1").is_ok());

        // 拦截未授权域名、通配符裸域、后缀伪装与畸形地址
        assert!(policy.check_endpoint("https://api.anthropic.com/v1").is_err());
        assert!(policy.check_endpoint("https://corp.internal/v1").is_err());
        assert!(policy.check_endpoint("https://evilcorp.internal/v1").is_err());
        assert!(policy.check_endpoint("https://api.openai.com.evil.test/v1").is_err());
        assert!(policy.check_endpoint("https:///v1").is_err());
        assert!(policy.check_endpoint("").is_err());
    }

    #[test]
    fn extra_sensitive_process_matching_is_case_insensitive_and_handles_exe_suffix() {
        let policy = EnterprisePolicy {
            extra_sensitive_processes: vec!["SapLogon.exe".to_owned(), "CorpVault".to_owned()],
            ..Default::default()
        };
        assert!(policy.is_extra_sensitive_process("saplogon.exe"));
        assert!(policy.is_extra_sensitive_process("SAPLOGON.EXE"));
        assert!(policy.is_extra_sensitive_process("saplogon"));
        assert!(policy.is_extra_sensitive_process(r"C:\Program Files\Vault\CorpVault.exe"));
        assert!(!policy.is_extra_sensitive_process("notepad.exe"));
        assert!(!policy.is_extra_sensitive_process("sap"));
        assert!(!policy.is_extra_sensitive_process(""));
    }

    #[test]
    fn apply_to_llm_config_enforces_dangerous_confirm_and_agent_mode_locks() {
        let policy = EnterprisePolicy {
            force_confirm_dangerous: true,
            force_agent_mode: Some(AgentMode::Guide),
            ..Default::default()
        };
        let mut cfg = LlmConfig {
            confirm_dangerous: false,
            agent_mode: AgentMode::Drive,
            ..Default::default()
        };
        policy.apply_to_llm_config(&mut cfg);
        assert!(cfg.confirm_dangerous);
        assert_eq!(cfg.agent_mode, AgentMode::Guide);

        let lines = policy.summary_lines();
        assert_eq!(lines.len(), 2);
        assert!(lines.iter().any(|l| l.contains("高危操作人工确认")));
        assert!(lines.iter().any(|l| l.contains("Guide")));
    }

    #[test]
    fn load_policy_from_toml_parses_all_fields_and_falls_back_on_missing_or_corrupt() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let valid_path = dir.path().join("policy.toml");
        fs::write(
            &valid_path,
            r#"
allowed_base_url_hosts = ["llm.acme.internal", "*.openai.com"]
force_confirm_dangerous = true
force_agent_mode = "dry-run"
extra_sensitive_processes = ["vault.exe", "finance-app"]
audit_log_enabled = true
disable_mcp = true
"#,
        )?;

        let loaded = load_policy_from_path(&valid_path)?;
        assert!(loaded.is_active());
        assert_eq!(
            loaded.allowed_base_url_hosts,
            vec!["llm.acme.internal", "*.openai.com"]
        );
        assert!(loaded.force_confirm_dangerous);
        assert_eq!(loaded.force_agent_mode, Some(AgentMode::DryRun));
        assert_eq!(
            loaded.extra_sensitive_processes,
            vec!["vault.exe", "finance-app"]
        );
        assert!(loaded.audit_log_enabled);
        assert!(loaded.disable_mcp);
        assert_eq!(loaded.summary_lines().len(), 6);

        // 文件不存在时静默返回默认且不触发告警回调
        let missing = dir.path().join("nonexistent.toml");
        let mut errors = Vec::new();
        let fallback_missing =
            load_policy_or_default_with(Some(&missing), |_, msg| errors.push(msg.to_owned()));
        assert_eq!(fallback_missing, EnterprisePolicy::default());
        assert!(errors.is_empty());

        // TOML 语法损坏时触发告警回调并返回默认策略（绝不 panic）
        let corrupt = dir.path().join("corrupt.toml");
        fs::write(&corrupt, "force_confirm_dangerous = [invalid\n")?;
        let fallback_corrupt =
            load_policy_or_default_with(Some(&corrupt), |_, msg| errors.push(msg.to_owned()));
        assert_eq!(fallback_corrupt, EnterprisePolicy::default());
        assert_eq!(errors.len(), 1);
        Ok(())
    }

    #[test]
    fn resolve_policy_path_prefers_env_override_over_platform_default() {
        let override_path = resolve_policy_path_with(
            Some(OsStr::new(r"C:\Corp\custom-policy.toml")),
            Some(OsStr::new(r"C:\ProgramData")),
        );
        assert_eq!(
            override_path,
            Some(PathBuf::from(r"C:\Corp\custom-policy.toml"))
        );

        let default_path = resolve_policy_path_with(
            Some(OsStr::new("   ")),
            Some(OsStr::new(r"C:\ProgramData")),
        );
        #[cfg(windows)]
        assert_eq!(
            default_path,
            Some(PathBuf::from(r"C:\ProgramData").join("Landdive").join("policy.toml"))
        );
        #[cfg(not(windows))]
        assert_eq!(default_path, Some(PathBuf::from("/etc/landdive/policy.toml")));
    }

    #[test]
    fn record_audit_redacts_secrets_and_rotates_when_exceeding_limit() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let audit_path = dir.path().join("audit.jsonl");

        let fake_sk = concat!("sk-", "auditSecretKey1234567890");
        let fake_bearer = "Bearer tok_supersecret_987654321";
        record_audit_to_path(
            &audit_path,
            "mcp",
            "desktop_type",
            &format!("token={fake_sk}"),
            false,
            &format!("blocked header {fake_bearer}"),
        );

        let raw = fs::read_to_string(&audit_path)?;
        assert!(!raw.contains(fake_sk), "audit leaked sk- secret: {raw}");
        assert!(
            !raw.contains("tok_supersecret_987654321"),
            "audit leaked Bearer token: {raw}"
        );
        assert!(raw.contains("[REDACTED]"));

        let parsed: AuditEntry = serde_json::from_str(raw.trim())?;
        assert_eq!(parsed.source, "mcp");
        assert_eq!(parsed.action, "desktop_type");
        assert!(!parsed.approved);

        // 验证超限自动截断轮转
        let rotate_path = dir.path().join("audit-rotate.jsonl");
        let filler = "x".repeat(200);
        for idx in 0..8 {
            let entry = AuditEntry {
                timestamp_unix: 1_700_000_000 + idx,
                pid: 42,
                source: "gui".to_owned(),
                action: format!("step-{idx}"),
                target: "desktop".to_owned(),
                approved: true,
                detail: filler.clone(),
            };
            append_audit_entry(&rotate_path, &entry, 512);
        }
        let meta = fs::metadata(&rotate_path)?;
        assert!(
            meta.len() <= 512,
            "rotated audit log must stay within cap, got {} bytes",
            meta.len()
        );
        let final_content = fs::read_to_string(&rotate_path)?;
        assert!(final_content.contains("step-7"));
        Ok(())
    }

    #[test]
    fn audit_log_path_uses_audit_jsonl_filename() {
        if let Some(path) = audit_log_path() {
            assert_eq!(
                path.file_name().and_then(|n| n.to_str()),
                Some(AUDIT_LOG_FILE_NAME)
            );
        }
    }
}
