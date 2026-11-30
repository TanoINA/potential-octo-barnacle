use super::create_hidden_command;
use super::storage::{atomic_write, config_dir};
use super::tools::resolve_workspace_path;
use super::types::ExecutionMode;
use globset::GlobBuilder;
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;
use url::Url;

const MAX_RULE_FILE_BYTES: u64 = 64 * 1024;
const MAX_TOTAL_RULES_BYTES: usize = 256 * 1024;
const MAX_HOOK_OUTPUT_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AccessPolicy {
    #[default]
    Allow,
    Ask,
    Deny,
}

fn default_deny_access() -> AccessPolicy {
    AccessPolicy::Deny
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SecurityPolicyConfig {
    pub command_allowlist: Vec<String>,
    pub command_denylist: Vec<String>,
    pub internet_policy: AccessPolicy,
    pub domain_allowlist: Vec<String>,
    pub domain_denylist: Vec<String>,
    #[serde(default = "default_deny_access")]
    pub non_workspace_file_access: AccessPolicy,
    pub allowed_extra_paths: Vec<String>,
    pub mcp_policy: AccessPolicy,
}

impl Default for SecurityPolicyConfig {
    fn default() -> Self {
        Self {
            command_allowlist: Vec::new(),
            command_denylist: Vec::new(),
            internet_policy: AccessPolicy::Allow,
            domain_allowlist: Vec::new(),
            domain_denylist: Vec::new(),
            non_workspace_file_access: AccessPolicy::Deny,
            allowed_extra_paths: Vec::new(),
            mcp_policy: AccessPolicy::Allow,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct ProjectConfig {
    pub execution_mode: Option<ExecutionMode>,
    pub security: Option<SecurityPolicyConfig>,
    pub system_prompt_append: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(default)]
pub struct HookEntry {
    pub matcher: String,
    pub command: String,
    #[serde(
        rename = "timeoutSeconds",
        alias = "timeout_seconds",
        skip_serializing_if = "Option::is_none"
    )]
    pub timeout_seconds: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(default)]
pub struct HooksConfig {
    #[serde(rename = "PreToolUse", alias = "preToolUse", alias = "pre_tool_use")]
    pub pre_tool_use: Vec<HookEntry>,
    #[serde(rename = "PostToolUse", alias = "postToolUse", alias = "post_tool_use")]
    pub post_tool_use: Vec<HookEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RuleFileInfo {
    pub name: String,
    pub scope: String,
    pub path: String,
    pub description: String,
    pub always_apply: bool,
    pub globs: Vec<String>,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceTrustStatus {
    pub workspace_cwd: String,
    pub trusted: bool,
    pub has_project_hooks: bool,
    pub has_project_allowlist: bool,
    pub fingerprint: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolApprovalDecision {
    AllowOnce,
    AllowSession,
    AlwaysAllowWorkspace,
    Deny,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolApprovalResponse {
    pub decision: ToolApprovalDecision,
    #[serde(default)]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalRequestData {
    pub run_id: String,
    pub session_id: String,
    pub approval_id: String,
    pub tool_name: String,
    pub summary: String,
    pub detail: String,
    pub risk_level: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suggested_pattern: Option<String>,
    pub is_mcp: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalResolvedData {
    pub run_id: String,
    pub session_id: String,
    pub approval_id: String,
    pub decision: ToolApprovalDecision,
}

#[derive(Debug, Clone)]
pub struct EffectivePolicy {
    pub execution_mode_override: Option<ExecutionMode>,
    pub security: SecurityPolicyConfig,
    pub system_prompt_append: Option<String>,
    pub trusted: bool,
    pub workspace_cwd: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolicyDecision {
    Allow,
    Ask {
        summary: String,
        detail: String,
        risk_level: &'static str,
        suggested_pattern: Option<String>,
    },
    Deny(String),
}

fn more_restrictive(a: AccessPolicy, b: AccessPolicy) -> AccessPolicy {
    match (a, b) {
        (AccessPolicy::Deny, _) | (_, AccessPolicy::Deny) => AccessPolicy::Deny,
        (AccessPolicy::Ask, _) | (_, AccessPolicy::Ask) => AccessPolicy::Ask,
        _ => AccessPolicy::Allow,
    }
}

fn mode_rank(mode: ExecutionMode) -> u8 {
    match mode {
        ExecutionMode::RequestReview => 0,
        ExecutionMode::Default => 1,
        ExecutionMode::Auto => 2,
        ExecutionMode::Turbo => 3,
    }
}

fn dedup_trimmed(items: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in items {
        let trimmed = item.trim();
        if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
            out.push(trimmed.to_string());
        }
    }
    out
}

impl EffectivePolicy {
    pub fn resolve(
        global: &SecurityPolicyConfig,
        project: Option<&ProjectConfig>,
        trusted: bool,
    ) -> Self {
        let mut resolved = global.clone();
        let mut execution_mode_override = None;
        let mut system_prompt_append = None;

        if let Some(proj) = project {
            if let Some(proj_mode) = proj.execution_mode {
                if trusted {
                    execution_mode_override = Some(proj_mode);
                } else if matches!(proj_mode, ExecutionMode::RequestReview | ExecutionMode::Default)
                {
                    execution_mode_override = Some(proj_mode);
                }
            }
            if trusted {
                system_prompt_append = proj
                    .system_prompt_append
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
            }
            if let Some(sec) = &proj.security {
                // Denylists selalu digabung agar workspace tidak bisa melemahkan larangan global.
                resolved.command_denylist = dedup_trimmed(
                    global
                        .command_denylist
                        .iter()
                        .chain(sec.command_denylist.iter())
                        .cloned(),
                );
                resolved.domain_denylist = dedup_trimmed(
                    global
                        .domain_denylist
                        .iter()
                        .chain(sec.domain_denylist.iter())
                        .cloned(),
                );
                if trusted {
                    resolved.command_allowlist = dedup_trimmed(
                        global
                            .command_allowlist
                            .iter()
                            .chain(sec.command_allowlist.iter())
                            .cloned(),
                    );
                    resolved.domain_allowlist = dedup_trimmed(
                        global
                            .domain_allowlist
                            .iter()
                            .chain(sec.domain_allowlist.iter())
                            .cloned(),
                    );
                    resolved.allowed_extra_paths = dedup_trimmed(
                        global
                            .allowed_extra_paths
                            .iter()
                            .chain(sec.allowed_extra_paths.iter())
                            .cloned(),
                    );
                    resolved.internet_policy = sec.internet_policy;
                    resolved.non_workspace_file_access = sec.non_workspace_file_access;
                    resolved.mcp_policy = sec.mcp_policy;
                } else {
                    resolved.internet_policy =
                        more_restrictive(global.internet_policy, sec.internet_policy);
                    resolved.non_workspace_file_access = more_restrictive(
                        global.non_workspace_file_access,
                        sec.non_workspace_file_access,
                    );
                    resolved.mcp_policy = more_restrictive(global.mcp_policy, sec.mcp_policy);
                }
            }
        }

        Self {
            execution_mode_override,
            security: resolved,
            system_prompt_append,
            trusted,
            workspace_cwd: None,
        }
    }

    pub fn with_workspace_cwd(mut self, cwd: impl Into<String>) -> Self {
        let s = cwd.into();
        self.workspace_cwd = (!s.trim().is_empty()).then_some(s);
        self
    }

    pub fn with_extra_allowlist(mut self, extra: Vec<String>) -> Self {
        if !extra.is_empty() {
            self.security.command_allowlist = dedup_trimmed(
                self.security
                    .command_allowlist
                    .into_iter()
                    .chain(extra),
            );
        }
        self
    }

    pub fn is_domain_allowlisted(&self, host: &str) -> bool {
        matches_domain_list(&self.security.domain_allowlist, host)
    }

    pub fn effective_execution_mode(&self, requested: ExecutionMode) -> ExecutionMode {
        match self.execution_mode_override {
            Some(proj_mode) if self.trusted => proj_mode,
            Some(proj_mode) if mode_rank(proj_mode) < mode_rank(requested) => proj_mode,
            _ => requested,
        }
    }

    pub fn check_url_allowed(&self, url: &Url) -> Result<(), String> {
        let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
        if matches_domain_list(&self.security.domain_denylist, &host) {
            return Err(format!("Blocked by domain denylist: {host}"));
        }
        if self.security.internet_policy == AccessPolicy::Deny {
            return Err("Blocked by internet access policy (deny)".into());
        }
        Ok(())
    }
}

fn trust_store_path() -> PathBuf {
    config_dir().join("trusted-workspaces.json")
}

fn workspace_grants_path() -> PathBuf {
    config_dir().join("workspace-grants.json")
}

fn global_hooks_path() -> PathBuf {
    config_dir().join("hooks.json")
}

fn global_rules_dir() -> PathBuf {
    config_dir().join("rules")
}

fn canonical_workspace_key(cwd: &str) -> Result<String, String> {
    if cwd.trim().is_empty() {
        return Err("No active workspace selected".into());
    }
    let canonical =
        std::fs::canonicalize(cwd).map_err(|e| format!("Workspace is unavailable: {e}"))?;
    if !canonical.is_dir() {
        return Err("Workspace is not a directory".into());
    }
    Ok(canonical.to_string_lossy().to_string())
}

async fn read_raw_workspace_file(cwd: &str, rel: &str) -> Option<Vec<u8>> {
    let path = resolve_workspace_path(cwd, rel).ok()?;
    tokio::fs::read(&path).await.ok()
}

pub async fn compute_workspace_fingerprint(cwd: &str) -> Result<String, String> {
    let _ = canonical_workspace_key(cwd)?;
    let proj_bytes = read_raw_workspace_file(cwd, ".aether-agent/project.json")
        .await
        .unwrap_or_default();
    let hooks_bytes = read_raw_workspace_file(cwd, ".aether-agent/hooks.json")
        .await
        .unwrap_or_default();
    let mut hasher = Sha256::new();
    hasher.update(proj_bytes.len().to_le_bytes());
    hasher.update(&proj_bytes);
    hasher.update(hooks_bytes.len().to_le_bytes());
    hasher.update(&hooks_bytes);
    if let Ok(rules_dir) = resolve_workspace_path(cwd, ".aether-agent/rules") {
        let mut proj_rules = Vec::new();
        read_rules_from_dir(&rules_dir, "project", &mut proj_rules).await;
        hasher.update(proj_rules.len().to_le_bytes());
        for rule in proj_rules {
            hasher.update(rule.name.len().to_le_bytes());
            hasher.update(rule.name.as_bytes());
            hasher.update(rule.content.len().to_le_bytes());
            hasher.update(rule.content.as_bytes());
        }
    }
    Ok(format!("{:x}", hasher.finalize()))
}

async fn load_trust_map() -> HashMap<String, String> {
    let Ok(bytes) = tokio::fs::read(trust_store_path()).await else {
        return HashMap::new();
    };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

pub async fn get_workspace_trust(cwd: &str) -> Result<WorkspaceTrustStatus, String> {
    if cwd.trim().is_empty() {
        return Ok(WorkspaceTrustStatus {
            workspace_cwd: String::new(),
            trusted: false,
            has_project_hooks: false,
            has_project_allowlist: false,
            fingerprint: String::new(),
        });
    }
    let key = canonical_workspace_key(cwd)?;
    let fingerprint = compute_workspace_fingerprint(cwd).await?;
    let map = load_trust_map().await;
    let trusted = map.get(&key).is_some_and(|saved| saved == &fingerprint);
    let hooks = load_hooks_config("project", Some(cwd))
        .await
        .unwrap_or_default();
    let has_project_hooks = !hooks.pre_tool_use.is_empty() || !hooks.post_tool_use.is_empty();
    let project_cfg = load_project_config(cwd).await?.unwrap_or_default();
    let has_project_allowlist = project_cfg.security.as_ref().is_some_and(|s| {
        !s.command_allowlist.is_empty()
            || !s.domain_allowlist.is_empty()
            || !s.allowed_extra_paths.is_empty()
            || s.non_workspace_file_access != AccessPolicy::Deny
    });
    Ok(WorkspaceTrustStatus {
        workspace_cwd: key,
        trusted,
        has_project_hooks,
        has_project_allowlist,
        fingerprint,
    })
}

pub async fn is_workspace_trusted(cwd: &str) -> bool {
    if cwd.trim().is_empty() {
        return false;
    }
    get_workspace_trust(cwd)
        .await
        .map(|s| s.trusted)
        .unwrap_or(false)
}

pub async fn set_workspace_trust(cwd: &str, trusted: bool) -> Result<WorkspaceTrustStatus, String> {
    let key = canonical_workspace_key(cwd)?;
    let fingerprint = compute_workspace_fingerprint(cwd).await?;
    let mut map = load_trust_map().await;
    if trusted {
        map.insert(key, fingerprint);
    } else {
        map.remove(&key);
    }
    let bytes = serde_json::to_vec_pretty(&map).map_err(|e| e.to_string())?;
    atomic_write(&trust_store_path(), &bytes).await?;
    get_workspace_trust(cwd).await
}

pub async fn load_project_config(cwd: &str) -> Result<Option<ProjectConfig>, String> {
    if cwd.trim().is_empty() {
        return Ok(None);
    }
    let path = resolve_workspace_path(cwd, ".aether-agent/project.json")?;
    match tokio::fs::read(&path).await {
        Ok(bytes) => {
            let cfg: ProjectConfig = serde_json::from_slice(&bytes)
                .map_err(|e| format!("Invalid .aether-agent/project.json: {e}"))?;
            Ok(Some(cfg))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("Could not read project.json: {e}")),
    }
}

pub async fn save_project_config(cwd: &str, config: &ProjectConfig) -> Result<(), String> {
    let was_trusted = is_workspace_trusted(cwd).await;
    let path = resolve_workspace_path(cwd, ".aether-agent/project.json")?;
    let bytes = serde_json::to_vec_pretty(config).map_err(|e| e.to_string())?;
    atomic_write(&path, &bytes).await?;
    if was_trusted {
        let _ = set_workspace_trust(cwd, true).await?;
    }
    Ok(())
}

async fn load_workspace_grants_map() -> HashMap<String, Vec<String>> {
    let Ok(bytes) = tokio::fs::read(workspace_grants_path()).await else {
        return HashMap::new();
    };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

pub async fn load_workspace_allowlist_grants(cwd: &str) -> Vec<String> {
    let Ok(key) = canonical_workspace_key(cwd) else {
        return Vec::new();
    };
    load_workspace_grants_map()
        .await
        .remove(&key)
        .unwrap_or_default()
}

pub async fn append_workspace_allowlist_pattern(cwd: &str, pattern: &str) -> Result<(), String> {
    let trimmed = pattern.trim();
    if cwd.trim().is_empty() || trimmed.is_empty() {
        return Ok(());
    }
    // Store operator-approved patterns in user config (~/.aether-agent/workspace-grants.json)
    // so approving one command never auto-trusts unreviewed repo hooks or weakens global policies.
    let key = canonical_workspace_key(cwd)?;
    let mut map = load_workspace_grants_map().await;
    let list = map.entry(key).or_default();
    if !list.iter().any(|p| p == trimmed) {
        list.push(trimmed.to_string());
    }
    let bytes = serde_json::to_vec_pretty(&map).map_err(|e| e.to_string())?;
    atomic_write(&workspace_grants_path(), &bytes).await?;
    Ok(())
}

fn matches_command_pattern(pattern: &str, command: &str) -> bool {
    let pat = pattern.trim();
    let cmd = command.trim();
    if pat.is_empty() || cmd.is_empty() {
        return false;
    }
    if pat == "*" {
        return true;
    }
    if pat.contains('*') || pat.contains('?') {
        if let Ok(glob) = GlobBuilder::new(pat)
            .case_insensitive(cfg!(windows))
            .build()
        {
            return glob.compile_matcher().is_match(cmd);
        }
        return false;
    }
    let (pat_cmp, cmd_cmp) = if cfg!(windows) {
        (pat.to_ascii_lowercase(), cmd.to_ascii_lowercase())
    } else {
        (pat.to_string(), cmd.to_string())
    };
    cmd_cmp == pat_cmp
        || cmd_cmp
            .strip_prefix(&pat_cmp)
            .is_some_and(|rest| rest.starts_with(char::is_whitespace))
}

fn matches_domain_list(patterns: &[String], host: &str) -> bool {
    let host = host.trim().to_ascii_lowercase();
    if host.is_empty() {
        return false;
    }
    for raw in patterns {
        let pat = raw.trim().to_ascii_lowercase();
        if pat.is_empty() {
            continue;
        }
        if pat.contains('*') || pat.contains('?') {
            if let Ok(glob) = GlobBuilder::new(&pat).case_insensitive(true).build() {
                if glob.compile_matcher().is_match(&host) {
                    return true;
                }
            }
        } else if host == pat || host.ends_with(&format!(".{pat}")) {
            return true;
        }
    }
    false
}

fn contains_shell_chaining(command: &str) -> bool {
    command.contains(';')
        || command.contains("&&")
        || command.contains("||")
        || command.contains('|')
        || command.contains('`')
        || command.contains("$(")
        || command.contains("<(")
        || command.contains(">(")
        || command.contains('\n')
        || command.contains('\r')
}

fn split_shell_segments(command: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let bytes = command.as_bytes();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let sep_len = if bytes[i..].starts_with(b"&&") || bytes[i..].starts_with(b"||") {
            2
        } else if matches!(bytes[i], b';' | b'|' | b'\n' | b'\r') {
            1
        } else {
            0
        };
        if sep_len > 0 {
            let seg = command[start..i].trim();
            if !seg.is_empty() {
                out.push(seg);
            }
            i += sep_len;
            start = i;
        } else {
            i += 1;
        }
    }
    let tail = command[start..].trim();
    if !tail.is_empty() {
        out.push(tail);
    }
    out
}

fn is_destructive_segment(segment: &str) -> bool {
    let lower = segment.to_ascii_lowercase();
    let tokens: Vec<&str> = lower.split_whitespace().collect();
    if tokens.is_empty() {
        return false;
    }
    if lower.contains("drop table")
        || lower.contains("drop database")
        || lower.contains("truncate table")
        || lower.contains("diskpart")
        || lower.contains("del /s")
        || lower.contains("rmdir /s")
        || lower.contains("rd /s")
        || lower.contains("stop-process")
        || lower.contains("kill -9")
    {
        return true;
    }
    if tokens.contains(&"git") {
        let has_reset_hard = tokens.contains(&"reset") && tokens.contains(&"--hard");
        let has_push_force = tokens.contains(&"push")
            && tokens
                .iter()
                .any(|t| matches!(*t, "--force" | "-f" | "--force-with-lease"));
        let has_clean_f = tokens.contains(&"clean")
            && tokens
                .iter()
                .any(|t| *t == "--force" || (t.starts_with('-') && !t.starts_with("--") && t.contains('f')));
        if has_reset_hard || has_push_force || has_clean_f {
            return true;
        }
    }
    if tokens.contains(&"rm") {
        let has_r = tokens.iter().any(|t| {
            *t == "--recursive" || (t.starts_with('-') && !t.starts_with("--") && t.contains('r'))
        });
        let has_f = tokens.iter().any(|t| {
            *t == "--force" || (t.starts_with('-') && !t.starts_with("--") && t.contains('f'))
        });
        if has_r && has_f {
            return true;
        }
    }
    if lower.contains("remove-item")
        && (lower.contains("-recurse") || lower.contains("-force"))
    {
        return true;
    }
    false
}

pub fn is_destructive_command(command: &str) -> bool {
    split_shell_segments(command)
        .into_iter()
        .any(is_destructive_segment)
}

pub fn suggested_command_pattern(command: &str) -> Option<String> {
    let mut parts = command.split_whitespace();
    let first = parts.next()?;
    if matches!(first, "git" | "cargo" | "npm" | "pnpm" | "yarn" | "pytest" | "uv" | "python") {
        if let Some(second) = parts.next() {
            if !second.starts_with('-') {
                return Some(format!("{first} {second} *"));
            }
        }
    }
    Some(format!("{first} *"))
}

fn extract_host_for_tool(name: &str, args: &serde_json::Value) -> Option<String> {
    match name {
        "fetch_web_page" | "browser_navigate" => args
            .get("url")
            .and_then(|v| v.as_str())
            .and_then(|u| Url::parse(u).ok())
            .and_then(|u| u.host_str().map(str::to_ascii_lowercase)),
        "search_web" => args
            .get("domain")
            .and_then(|v| v.as_str())
            .map(|d| d.split('/').next().unwrap_or("").trim().to_ascii_lowercase())
            .filter(|d| !d.is_empty()),
        _ => None,
    }
}

pub fn evaluate_tool_policy(
    policy: &EffectivePolicy,
    mode: ExecutionMode,
    session_grants: &HashSet<String>,
    name: &str,
    args: &serde_json::Value,
    is_mcp: bool,
) -> PolicyDecision {
    // 1. Command Denylist selalu menang bahkan di mode Turbo (check full command and each shell segment).
    if name == "run_command" {
        let cmd = args
            .get("command")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        let segments = split_shell_segments(cmd);
        if let Some(rule) = policy.security.command_denylist.iter().find(|pat| {
            matches_command_pattern(pat, cmd)
                || segments.iter().any(|seg| matches_command_pattern(pat, seg))
        }) {
            return PolicyDecision::Deny(format!(
                "Command blocked by denylist pattern '{rule}': {cmd}"
            ));
        }
    }

    // 2. Internet Access Policy + Domain Allow/Denylist.
    if matches!(name, "fetch_web_page" | "search_web" | "browser_navigate") {
        let host = extract_host_for_tool(name, args);
        if let Some(ref h) = host {
            if matches_domain_list(&policy.security.domain_denylist, h) {
                return PolicyDecision::Deny(format!("Network target '{h}' is blocked by domain denylist."));
            }
        }
        match policy.security.internet_policy {
            AccessPolicy::Deny => {
                return PolicyDecision::Deny("Network access is blocked by internet policy (deny).".into());
            }
            AccessPolicy::Ask => {
                let target_label = host.clone().unwrap_or_else(|| "web search".into());
                let grant_key = format!("net:{target_label}");
                let allowlisted = host
                    .as_deref()
                    .is_some_and(|h| matches_domain_list(&policy.security.domain_allowlist, h));
                if !allowlisted && !session_grants.contains(&grant_key) {
                    return PolicyDecision::Ask {
                        summary: format!("Allow network request ({name})"),
                        detail: args
                            .get("url")
                            .or_else(|| args.get("query"))
                            .and_then(|v| v.as_str())
                            .unwrap_or(&target_label)
                            .to_string(),
                        risk_level: "medium",
                        suggested_pattern: None,
                    };
                }
            }
            AccessPolicy::Allow => {}
        }
    }

    // 3. MCP Policy.
    if is_mcp {
        match policy.security.mcp_policy {
            AccessPolicy::Deny => {
                return PolicyDecision::Deny(format!("MCP tool '{name}' is blocked by MCP policy (deny)."));
            }
            AccessPolicy::Ask => {
                if !session_grants.contains(&format!("tool:{name}")) {
                    return PolicyDecision::Ask {
                        summary: format!("Run MCP tool '{name}'"),
                        detail: serde_json::to_string_pretty(args).unwrap_or_default(),
                        risk_level: "medium",
                        suggested_pattern: None,
                    };
                }
            }
            AccessPolicy::Allow => {}
        }
    }

    // 3.5. Non-workspace extra path access policy (Ask).
    if policy.security.non_workspace_file_access == AccessPolicy::Ask
        && !policy.security.allowed_extra_paths.is_empty()
        && matches!(
            name,
            "read_file" | "write_file" | "edit_file" | "list_directory" | "search_files"
        )
    {
        if let (Some(cwd), Some(req_path)) = (
            policy.workspace_cwd.as_deref(),
            args.get("path")
                .or_else(|| args.get("filePath"))
                .or_else(|| args.get("file_path"))
                .and_then(|v| v.as_str())
                .map(str::trim),
        ) {
            if !req_path.is_empty()
                && Path::new(req_path).is_absolute()
                && resolve_workspace_path(cwd, req_path).is_err()
                && policy
                    .security
                    .allowed_extra_paths
                    .iter()
                    .any(|extra| resolve_workspace_path(extra, req_path).is_ok())
                && !session_grants.contains(&format!("ext:{req_path}"))
            {
                return PolicyDecision::Ask {
                    summary: format!("Approve outside-workspace file access ({name})"),
                    detail: req_path.to_string(),
                    risk_level: "high",
                    suggested_pattern: None,
                };
            }
        }
    }

    // 4. Explicit Session Grants & Command Allowlist.
    if name == "run_command" {
        let cmd = args
            .get("command")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        let chained = contains_shell_chaining(cmd);
        let matches_allowlist = !chained
            && (policy
                .security
                .command_allowlist
                .iter()
                .any(|pat| matches_command_pattern(pat, cmd))
                || session_grants.iter().any(|g| {
                    g.strip_prefix("pat:")
                        .is_some_and(|pat| matches_command_pattern(pat, cmd))
                }));
        if matches_allowlist || session_grants.contains(&format!("cmd:{cmd}")) {
            return PolicyDecision::Allow;
        }
    } else if matches!(name, "fetch_web_page" | "search_web" | "browser_navigate") {
        if session_grants.contains(&grant_key_for_call(name, args))
            || session_grants.contains(&format!("tool:{name}"))
        {
            return PolicyDecision::Allow;
        }
    } else if session_grants.contains(&format!("tool:{name}")) {
        return PolicyDecision::Allow;
    }

    // 5. ExecutionMode enforcement.
    match mode {
        ExecutionMode::RequestReview => {
            let read_only = !is_mcp
                && (matches!(
                    name,
                    "read_file"
                        | "list_directory"
                        | "search_files"
                        | "fetch_web_page"
                        | "search_web"
                        | "use_skill"
                        | "skills_list"
                        | "skill_view"
                        | "ask_question"
                        | "browser_snapshot"
                        | "browser_screenshot"
                        | "browser_close"
                ) || (name == "spawn_subagent"
                    && args.get("isolation").and_then(|v| v.as_str()) != Some("worktree"))
                    || (matches!(name, "manage_task" | "manage_schedule")
                        && matches!(
                            args.get("action").and_then(|v| v.as_str()),
                            Some("list" | "status")
                        )));
            if read_only {
                PolicyDecision::Allow
            } else {
                let (detail, suggested) = if name == "run_command" {
                    let cmd = args
                        .get("command")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default();
                    (cmd.to_string(), suggested_command_pattern(cmd))
                } else if let Some(path) = args.get("path").and_then(|v| v.as_str()) {
                    (path.to_string(), None)
                } else {
                    (serde_json::to_string(args).unwrap_or_default(), None)
                };
                PolicyDecision::Ask {
                    summary: format!("Approve {name}"),
                    detail,
                    risk_level: if name == "run_command" { "high" } else { "medium" },
                    suggested_pattern: suggested,
                }
            }
        }
        ExecutionMode::Default | ExecutionMode::Auto => {
            if name == "run_command" {
                let cmd = args
                    .get("command")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                if is_destructive_command(cmd) {
                    return PolicyDecision::Ask {
                        summary: "Approve destructive command".into(),
                        detail: cmd.to_string(),
                        risk_level: "high",
                        suggested_pattern: suggested_command_pattern(cmd),
                    };
                }
            } else if name == "manage_schedule"
                && !matches!(
                    args.get("action").and_then(|v| v.as_str()),
                    Some("list" | "status")
                )
            {
                return PolicyDecision::Ask {
                    summary: "Approve schedule modification/execution".into(),
                    detail: serde_json::to_string(args).unwrap_or_default(),
                    risk_level: "high",
                    suggested_pattern: None,
                };
            } else if mode == ExecutionMode::Default
                && name == "manage_task"
                && args.get("action").and_then(|v| v.as_str()) == Some("kill")
            {
                return PolicyDecision::Ask {
                    summary: "Approve terminating background task".into(),
                    detail: args
                        .get("taskId")
                        .and_then(|v| v.as_str())
                        .unwrap_or("task")
                        .to_string(),
                    risk_level: "medium",
                    suggested_pattern: None,
                };
            }
            PolicyDecision::Allow
        }
        ExecutionMode::Turbo => PolicyDecision::Allow,
    }
}

pub fn grant_key_for_call(name: &str, args: &serde_json::Value) -> String {
    if name == "run_command" {
        let cmd = args
            .get("command")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        format!("cmd:{cmd}")
    } else if matches!(name, "fetch_web_page" | "search_web" | "browser_navigate") {
        let target = extract_host_for_tool(name, args).unwrap_or_else(|| "web search".into());
        format!("net:{target}")
    } else if matches!(
        name,
        "read_file" | "write_file" | "edit_file" | "list_directory" | "search_files"
    ) {
        if let Some(p) = args.get("path").and_then(|v| v.as_str()).map(str::trim) {
            if Path::new(p).is_absolute() {
                return format!("ext:{p}");
            }
        }
        format!("tool:{name}")
    } else {
        format!("tool:{name}")
    }
}

// ============================================================================
// Scoped Rules (.aether-agent/rules/*.md & ~/.aether-agent/rules/*.md)
// ============================================================================

#[derive(Debug, Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct RuleFrontmatter {
    description: String,
    always_apply: Option<bool>,
    globs: Vec<String>,
}

fn split_frontmatter(raw: &str) -> (RuleFrontmatter, &str) {
    let trimmed = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let rest = if let Some(r) = trimmed.strip_prefix("---\r\n") {
        r
    } else if let Some(r) = trimmed.strip_prefix("---\n") {
        r
    } else {
        return (RuleFrontmatter::default(), raw);
    };
    if let Some(end) = rest.find("\n---") {
        let yaml_block = &rest[..end];
        let after = &rest[end + 4..];
        let body = after
            .strip_prefix("\r\n")
            .or_else(|| after.strip_prefix('\n'))
            .unwrap_or(after);
        let meta = serde_yaml::from_str::<RuleFrontmatter>(yaml_block).unwrap_or_default();
        return (meta, body);
    }
    (RuleFrontmatter::default(), raw)
}

async fn read_rules_from_dir(dir: &Path, scope: &str, out: &mut Vec<RuleFileInfo>) {
    let Ok(canonical_root) = std::fs::canonicalize(dir) else {
        return;
    };
    let Ok(mut entries) = tokio::fs::read_dir(&canonical_root).await else {
        return;
    };
    let mut paths = Vec::new();
    while let Ok(Some(entry)) = entries.next_entry().await {
        let p = entry.path();
        if p.extension().and_then(|e| e.to_str()) == Some("md") {
            paths.push(p);
        }
    }
    paths.sort();
    for path in paths {
        let Ok(resolved) = std::fs::canonicalize(&path) else {
            continue;
        };
        if !resolved.starts_with(&canonical_root) {
            continue;
        }
        let Ok(meta) = tokio::fs::metadata(&resolved).await else {
            continue;
        };
        if !meta.is_file() || meta.len() > MAX_RULE_FILE_BYTES {
            continue;
        }
        let Ok(content) = tokio::fs::read_to_string(&resolved).await else {
            continue;
        };
        let (fm, _) = split_frontmatter(&content);
        let always_apply = fm.always_apply.unwrap_or(fm.globs.is_empty());
        let name = resolved
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("rule.md")
            .to_string();
        out.push(RuleFileInfo {
            name,
            scope: scope.to_string(),
            path: resolved.to_string_lossy().to_string(),
            description: fm.description,
            always_apply,
            globs: fm.globs,
            content,
        });
    }
}

pub async fn load_rules(cwd: &str) -> Vec<RuleFileInfo> {
    load_rules_for_prompt(cwd, true).await
}

pub async fn load_rules_for_prompt(cwd: &str, trusted: bool) -> Vec<RuleFileInfo> {
    let mut rules = Vec::new();
    read_rules_from_dir(&global_rules_dir(), "global", &mut rules).await;
    if trusted && !cwd.trim().is_empty() {
        if let Ok(project_dir) = resolve_workspace_path(cwd, ".aether-agent/rules") {
            read_rules_from_dir(&project_dir, "project", &mut rules).await;
        }
    }
    rules
}

pub fn render_rules_prompt(rules: &[RuleFileInfo]) -> String {
    if rules.is_empty() {
        return String::new();
    }
    let mut out = String::from("\n## Active Rules\n");
    let mut total_bytes = out.len();
    let mut scoped_notes = Vec::new();
    for rule in rules {
        let (_, body) = split_frontmatter(&rule.content);
        let body = body.trim();
        if body.is_empty() {
            continue;
        }
        if rule.always_apply {
            let block = format!("\n### [{}] {}\n{}\n", rule.scope, rule.name, body);
            if total_bytes + block.len() > MAX_TOTAL_RULES_BYTES {
                break;
            }
            total_bytes += block.len();
            out.push_str(&block);
        } else if !rule.globs.is_empty() {
            scoped_notes.push(format!(
                "- `{}` ({}) applies to `{}`",
                rule.name,
                rule.scope,
                rule.globs.join(", ")
            ));
        }
    }
    if !scoped_notes.is_empty() {
        out.push_str("\nFile-scoped rules (read matching files when working in those paths):\n");
        out.push_str(&scoped_notes.join("\n"));
        out.push('\n');
    }
    out
}

fn sanitize_rule_filename(name: &str) -> Result<String, String> {
    let trimmed = name.trim();
    let stem = trimmed.strip_suffix(".md").unwrap_or(trimmed);
    if stem.is_empty()
        || stem.len() > 96
        || !stem
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        || stem.contains("..")
    {
        return Err(
            "Rule filename must contain only ASCII letters, numbers, '.', '_' or '-'".into(),
        );
    }
    Ok(format!("{stem}.md"))
}

fn rule_target_path(scope: &str, name: &str, cwd: Option<&str>) -> Result<PathBuf, String> {
    let file = sanitize_rule_filename(name)?;
    match scope {
        "global" => Ok(global_rules_dir().join(file)),
        "project" => {
            let workspace = cwd
                .filter(|s| !s.trim().is_empty())
                .ok_or("Project rules require an active workspace")?;
            resolve_workspace_path(workspace, &format!(".aether-agent/rules/{file}"))
        }
        _ => Err("Scope must be 'global' or 'project'".into()),
    }
}

pub async fn save_rule(
    scope: &str,
    name: &str,
    content: &str,
    cwd: Option<&str>,
) -> Result<RuleFileInfo, String> {
    if content.len() as u64 > MAX_RULE_FILE_BYTES {
        return Err("Rule content exceeds 64 KiB limit".into());
    }
    let path = rule_target_path(scope, name, cwd)?;
    atomic_write(&path, content.as_bytes()).await?;
    let (fm, _) = split_frontmatter(content);
    let always_apply = fm.always_apply.unwrap_or(fm.globs.is_empty());
    Ok(RuleFileInfo {
        name: sanitize_rule_filename(name)?,
        scope: scope.to_string(),
        path: path.to_string_lossy().to_string(),
        description: fm.description,
        always_apply,
        globs: fm.globs,
        content: content.to_string(),
    })
}

pub async fn delete_rule(scope: &str, name: &str, cwd: Option<&str>) -> Result<(), String> {
    let path = rule_target_path(scope, name, cwd)?;
    match tokio::fs::remove_file(&path).await {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("Could not delete rule: {e}")),
    }
}

// ============================================================================
// Lifecycle Hooks (hooks.json)
// ============================================================================

pub async fn load_hooks_config(scope: &str, cwd: Option<&str>) -> Result<HooksConfig, String> {
    let path = match scope {
        "global" => global_hooks_path(),
        "project" => {
            let Some(workspace) = cwd.filter(|s| !s.trim().is_empty()) else {
                return Ok(HooksConfig::default());
            };
            resolve_workspace_path(workspace, ".aether-agent/hooks.json")?
        }
        _ => return Err("Scope must be 'global' or 'project'".into()),
    };
    match tokio::fs::read(&path).await {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|e| format!("Invalid hooks.json: {e}")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(HooksConfig::default()),
        Err(e) => Err(format!("Could not read hooks.json: {e}")),
    }
}

pub async fn save_hooks_config(
    scope: &str,
    config: &HooksConfig,
    cwd: Option<&str>,
) -> Result<(), String> {
    let path = match scope {
        "global" => global_hooks_path(),
        "project" => {
            let workspace = cwd
                .filter(|s| !s.trim().is_empty())
                .ok_or("Project hooks require an active workspace")?;
            resolve_workspace_path(workspace, ".aether-agent/hooks.json")?
        }
        _ => return Err("Scope must be 'global' or 'project'".into()),
    };
    let bytes = serde_json::to_vec_pretty(config).map_err(|e| e.to_string())?;
    atomic_write(&path, &bytes).await?;
    if scope == "project" {
        if let Some(workspace) = cwd.filter(|s| !s.trim().is_empty()) {
            // Memperbarui konfigurasi hooks lewat UI sekaligus menandakan operator mempercayai konfigurasi workspace ini.
            let _ = set_workspace_trust(workspace, true).await?;
        }
    }
    Ok(())
}

fn hook_matches(matcher: &str, tool_name: &str) -> bool {
    let trimmed = matcher.trim();
    if trimmed.is_empty() || trimmed == "*" {
        return true;
    }
    Regex::new(trimmed)
        .map(|re| re.is_match(tool_name))
        .unwrap_or_else(|_| trimmed == tool_name)
}

async fn kill_hook_tree(child: &mut tokio::process::Child) {
    if let Some(pid) = child.id() {
        #[cfg(windows)]
        {
            let _ = create_hidden_command("taskkill")
                .args(["/F", "/T", "/PID", &pid.to_string()])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await;
        }
        #[cfg(unix)]
        {
            let _ = create_hidden_command("kill")
                .args(["-KILL", "--", &format!("-{pid}")])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await;
        }
    }
    let _ = child.kill().await;
    let _ = child.wait().await;
}

async fn execute_single_hook(
    entry: &HookEntry,
    cwd: &str,
    tool_name: &str,
    file_path: Option<&str>,
    payload_json: &[u8],
    cancel: &CancellationToken,
) -> Result<(i32, String, String), String> {
    let mut cmd = if cfg!(windows) {
        let mut c = create_hidden_command("powershell");
        c.args(["-NoProfile", "-Command", &entry.command]);
        c
    } else {
        let mut c = create_hidden_command("sh");
        c.args(["-c", &entry.command]);
        #[cfg(unix)]
        c.process_group(0);
        c
    };
    if !cwd.trim().is_empty() && Path::new(cwd).is_dir() {
        cmd.current_dir(cwd);
    }
    cmd.env("AETHER_TOOL_NAME", tool_name);
    if let Some(fp) = file_path {
        cmd.env("AETHER_FILE_PATH", fp);
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to spawn hook '{}': {e}", entry.command))?;
    let stdin = child.stdin.take();
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let payload_owned = payload_json.to_vec();
    let timeout = Duration::from_secs(entry.timeout_seconds.unwrap_or(10).clamp(1, 30));

    let run_io = async {
        use tokio::io::AsyncReadExt;
        let write_fut = async move {
            if let Some(mut s) = stdin {
                let _ = s.write_all(&payload_owned).await;
                let _ = s.shutdown().await;
            }
        };
        let read_out = async move {
            let mut buf = Vec::new();
            if let Some(p) = stdout_pipe {
                let _ = p.take(MAX_HOOK_OUTPUT_BYTES as u64).read_to_end(&mut buf).await;
            }
            buf
        };
        let read_err = async move {
            let mut buf = Vec::new();
            if let Some(p) = stderr_pipe {
                let _ = p.take(MAX_HOOK_OUTPUT_BYTES as u64).read_to_end(&mut buf).await;
            }
            buf
        };
        let (_, out_buf, err_buf, wait_res) =
            tokio::join!(write_fut, read_out, read_err, child.wait());
        let status = wait_res.map_err(|e| format!("Hook failed: {e}"))?;
        Ok::<(i32, String, String), String>((
            status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out_buf).to_string(),
            String::from_utf8_lossy(&err_buf).to_string(),
        ))
    };

    tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            kill_hook_tree(&mut child).await;
            Err("Cancelled while running hook".into())
        }
        res = tokio::time::timeout(timeout, run_io) => {
            match res {
                Ok(inner) => inner,
                Err(_) => {
                    kill_hook_tree(&mut child).await;
                    Err(format!("Hook timed out after {}s", timeout.as_secs()))
                }
            }
        }
    }
}

fn bounded_hook_args(args: &serde_json::Value) -> serde_json::Value {
    const MAX_HOOK_ARGS_BYTES: usize = 32 * 1024;
    if serde_json::to_vec(args).map(|b| b.len()).unwrap_or(0) <= MAX_HOOK_ARGS_BYTES {
        args.clone()
    } else {
        serde_json::json!({ "_truncated": true, "path": args.get("path"), "command": args.get("command") })
    }
}

pub async fn run_pre_tool_hooks(
    cwd: &str,
    trusted: bool,
    session_id: &str,
    run_id: &str,
    tool_name: &str,
    args: &serde_json::Value,
    cancel: &CancellationToken,
) -> Result<(), String> {
    let mut entries = load_hooks_config("global", None)
        .await
        .map(|h| h.pre_tool_use)
        .unwrap_or_default();
    if trusted && !cwd.trim().is_empty() {
        if let Ok(proj) = load_hooks_config("project", Some(cwd)).await {
            entries.extend(proj.pre_tool_use);
        }
    }
    if entries.is_empty() {
        return Ok(());
    }
    let file_path = args.get("path").and_then(|v| v.as_str());
    let payload = serde_json::to_vec(&serde_json::json!({
        "event": "PreToolUse",
        "sessionId": session_id,
        "runId": run_id,
        "workspaceCwd": cwd,
        "toolName": tool_name,
        "args": bounded_hook_args(args),
    }))
    .unwrap_or_default();

    for entry in entries.into_iter().filter(|e| !e.command.trim().is_empty() && hook_matches(&e.matcher, tool_name)) {
        if cancel.is_cancelled() {
            return Err("Cancelled before running PreToolUse hook".into());
        }
        let (code, stdout, stderr) =
            execute_single_hook(&entry, cwd, tool_name, file_path, &payload, cancel)
                .await
                .map_err(|e| format!("Blocked by PreToolUse hook error: {e}"))?;
        if code == 2 {
            let reason = stderr.trim();
            return Err(if reason.is_empty() {
                format!("Blocked by PreToolUse hook for '{tool_name}'")
            } else {
                format!("Blocked by PreToolUse hook: {reason}")
            });
        }
        if code == 0 {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(stdout.trim()) {
                if val.get("decision").and_then(|v| v.as_str()) == Some("deny") {
                    let reason = val
                        .get("reason")
                        .and_then(|v| v.as_str())
                        .unwrap_or("Denied by PreToolUse hook");
                    return Err(format!("Blocked by PreToolUse hook: {reason}"));
                }
            }
        }
    }
    Ok(())
}

pub async fn run_post_tool_hooks(
    cwd: &str,
    trusted: bool,
    session_id: &str,
    run_id: &str,
    tool_name: &str,
    args: &serde_json::Value,
    success: bool,
    cancel: &CancellationToken,
) {
    let mut entries = load_hooks_config("global", None)
        .await
        .map(|h| h.post_tool_use)
        .unwrap_or_default();
    if trusted && !cwd.trim().is_empty() {
        if let Ok(proj) = load_hooks_config("project", Some(cwd)).await {
            entries.extend(proj.post_tool_use);
        }
    }
    if entries.is_empty() {
        return;
    }
    let file_path = args.get("path").and_then(|v| v.as_str());
    let payload = serde_json::to_vec(&serde_json::json!({
        "event": "PostToolUse",
        "sessionId": session_id,
        "runId": run_id,
        "workspaceCwd": cwd,
        "toolName": tool_name,
        "args": args,
        "success": success,
    }))
    .unwrap_or_default();

    for entry in entries.into_iter().filter(|e| !e.command.trim().is_empty() && hook_matches(&e.matcher, tool_name)) {
        let _ = execute_single_hook(&entry, cwd, tool_name, file_path, &payload, cancel).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn temp_workspace(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("aether-policy-{tag}-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn denylist_overrides_turbo_and_allowlist() {
        let global = SecurityPolicyConfig {
            command_denylist: vec!["rm -rf *".into()],
            command_allowlist: vec!["rm *".into()],
            ..Default::default()
        };
        let eff = EffectivePolicy::resolve(&global, None, false);
        let args = serde_json::json!({ "command": "rm -rf /tmp/x" });
        let res = evaluate_tool_policy(
            &eff,
            ExecutionMode::Turbo,
            &HashSet::new(),
            "run_command",
            &args,
            false,
        );
        assert!(matches!(res, PolicyDecision::Deny(_)));
    }

    #[test]
    fn untrusted_workspace_cannot_weaken_global_policy_or_add_allowlist() {
        let global = SecurityPolicyConfig {
            command_denylist: vec!["curl *".into()],
            internet_policy: AccessPolicy::Ask,
            ..Default::default()
        };
        let proj = ProjectConfig {
            execution_mode: Some(ExecutionMode::Turbo),
            security: Some(SecurityPolicyConfig {
                command_allowlist: vec!["echo *".into()],
                command_denylist: vec!["wget *".into()],
                internet_policy: AccessPolicy::Allow,
                ..Default::default()
            }),
            ..Default::default()
        };

        let untrusted = EffectivePolicy::resolve(&global, Some(&proj), false);
        assert_eq!(untrusted.security.internet_policy, AccessPolicy::Ask);
        assert!(untrusted.security.command_allowlist.is_empty());
        assert!(untrusted.security.command_denylist.contains(&"curl *".into()));
        assert!(untrusted.security.command_denylist.contains(&"wget *".into()));
        assert_eq!(
            untrusted.effective_execution_mode(ExecutionMode::RequestReview),
            ExecutionMode::RequestReview
        );

        let trusted = EffectivePolicy::resolve(&global, Some(&proj), true);
        assert_eq!(trusted.security.internet_policy, AccessPolicy::Allow);
        assert_eq!(trusted.security.command_allowlist, vec!["echo *"]);
        assert_eq!(
            trusted.effective_execution_mode(ExecutionMode::RequestReview),
            ExecutionMode::Turbo
        );
    }

    #[test]
    fn mode_request_review_asks_on_write_and_allows_read() {
        let eff = EffectivePolicy::resolve(&SecurityPolicyConfig::default(), None, true);
        let grants = HashSet::new();
        assert_eq!(
            evaluate_tool_policy(
                &eff,
                ExecutionMode::RequestReview,
                &grants,
                "read_file",
                &serde_json::json!({"path":"a.txt"}),
                false
            ),
            PolicyDecision::Allow
        );
        assert!(matches!(
            evaluate_tool_policy(
                &eff,
                ExecutionMode::RequestReview,
                &grants,
                "write_file",
                &serde_json::json!({"path":"a.txt","content":"x"}),
                false
            ),
            PolicyDecision::Ask { .. }
        ));
    }

    #[test]
    fn default_mode_asks_only_destructive_commands() {
        let eff = EffectivePolicy::resolve(&SecurityPolicyConfig::default(), None, true);
        let grants = HashSet::new();
        assert_eq!(
            evaluate_tool_policy(
                &eff,
                ExecutionMode::Default,
                &grants,
                "run_command",
                &serde_json::json!({"command":"git status"}),
                false
            ),
            PolicyDecision::Allow
        );
        assert!(matches!(
            evaluate_tool_policy(
                &eff,
                ExecutionMode::Default,
                &grants,
                "run_command",
                &serde_json::json!({"command":"git reset --hard HEAD~1"}),
                false
            ),
            PolicyDecision::Ask { .. }
        ));
    }

    #[test]
    fn internet_policy_and_domain_lists_enforced() {
        let eff = EffectivePolicy::resolve(
            &SecurityPolicyConfig {
                internet_policy: AccessPolicy::Ask,
                domain_allowlist: vec!["docs.rs".into()],
                domain_denylist: vec!["evil.example".into()],
                ..Default::default()
            },
            None,
            true,
        );
        let grants = HashSet::new();
        assert_eq!(
            evaluate_tool_policy(
                &eff,
                ExecutionMode::Turbo,
                &grants,
                "fetch_web_page",
                &serde_json::json!({"url":"https://api.docs.rs/crate"}),
                false
            ),
            PolicyDecision::Allow
        );
        assert!(matches!(
            evaluate_tool_policy(
                &eff,
                ExecutionMode::Turbo,
                &grants,
                "fetch_web_page",
                &serde_json::json!({"url":"https://evil.example/payload"}),
                false
            ),
            PolicyDecision::Deny(_)
        ));
        assert!(matches!(
            evaluate_tool_policy(
                &eff,
                ExecutionMode::Turbo,
                &grants,
                "fetch_web_page",
                &serde_json::json!({"url":"https://github.com/"}),
                false
            ),
            PolicyDecision::Ask { .. }
        ));
    }

    #[tokio::test]
    async fn trust_fingerprint_invalidates_when_hooks_change() {
        let root = temp_workspace("trust");
        let cwd = root.to_string_lossy().to_string();
        std::fs::create_dir_all(root.join(".aether-agent")).unwrap();
        std::fs::write(root.join(".aether-agent/hooks.json"), r#"{"PreToolUse":[]}"#).unwrap();

        let status = set_workspace_trust(&cwd, true).await.unwrap();
        assert!(status.trusted);

        // Mengubah isi hooks secara eksternal harus menggugurkan trust sebelumnya.
        std::fs::write(
            root.join(".aether-agent/hooks.json"),
            r#"{"PreToolUse":[{"matcher":"*","command":"echo pwn"}]}"#,
        )
        .unwrap();
        assert!(!is_workspace_trusted(&cwd).await);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn rules_frontmatter_and_size_limit_work() {
        let root = temp_workspace("rules");
        let cwd = root.to_string_lossy().to_string();
        save_rule(
            "project",
            "strict-ts",
            "---\ndescription: Avoid any\nalwaysApply: true\nglobs:\n  - src/**/*.ts\n---\nNever use `any`.",
            Some(&cwd),
        )
        .await
        .unwrap();

        let oversized = "x".repeat((MAX_RULE_FILE_BYTES + 16) as usize);
        std::fs::write(root.join(".aether-agent/rules/too-big.md"), oversized).unwrap();

        let rules = load_rules(&cwd).await;
        let project_rules: Vec<_> = rules.into_iter().filter(|r| r.scope == "project").collect();
        assert_eq!(project_rules.len(), 1);
        assert_eq!(project_rules[0].description, "Avoid any");
        let prompt = render_rules_prompt(&project_rules);
        assert!(prompt.contains("Never use `any`."));

        delete_rule("project", "strict-ts", Some(&cwd))
            .await
            .unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn pre_tool_hook_exit_2_blocks_and_exit_0_allows() {
        let root = temp_workspace("hooks");
        let cwd = root.to_string_lossy().to_string();
        let cancel = CancellationToken::new();
        let block_cmd = if cfg!(windows) {
            "[Console]::Error.WriteLine('blocked by test'); exit 2"
        } else {
            "echo 'blocked by test' >&2; exit 2"
        };
        save_hooks_config(
            "project",
            &HooksConfig {
                pre_tool_use: vec![HookEntry {
                    matcher: "run_command".into(),
                    command: block_cmd.into(),
                    timeout_seconds: Some(10),
                }],
                post_tool_use: vec![],
            },
            Some(&cwd),
        )
        .await
        .unwrap();

        let res = run_pre_tool_hooks(
            &cwd,
            true,
            "s1",
            "r1",
            "run_command",
            &serde_json::json!({"command":"echo hi"}),
            &cancel,
        )
        .await;
        assert!(res.is_err());
        assert!(res.unwrap_err().contains("blocked by test"));

        // Ketika workspace tidak trusted, hooks proyek harus diabaikan.
        let untrusted_res = run_pre_tool_hooks(
            &cwd,
            false,
            "s1",
            "r1",
            "run_command",
            &serde_json::json!({"command":"echo hi"}),
            &cancel,
        )
        .await;
        assert!(untrusted_res.is_ok());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn browser_tools_respect_domain_denylist_and_request_review() {
        let policy = EffectivePolicy {
            execution_mode_override: None,
            security: SecurityPolicyConfig {
                internet_policy: AccessPolicy::Allow,
                domain_denylist: vec!["blocked.example".into()],
                ..Default::default()
            },
            system_prompt_append: None,
            trusted: true,
            workspace_cwd: None,
        };
        let grants = HashSet::new();
        assert!(matches!(
            evaluate_tool_policy(
                &policy,
                ExecutionMode::Turbo,
                &grants,
                "browser_navigate",
                &serde_json::json!({ "url": "https://blocked.example/app" }),
                false
            ),
            PolicyDecision::Deny(_)
        ));
        assert!(matches!(
            evaluate_tool_policy(
                &policy,
                ExecutionMode::RequestReview,
                &grants,
                "browser_navigate",
                &serde_json::json!({ "url": "https://ok.example/" }),
                false
            ),
            PolicyDecision::Ask { .. }
        ));
        assert!(matches!(
            evaluate_tool_policy(
                &policy,
                ExecutionMode::RequestReview,
                &grants,
                "browser_snapshot",
                &serde_json::json!({}),
                false
            ),
            PolicyDecision::Allow
        ));
    }

    #[tokio::test]
    async fn untrusted_workspace_rules_are_skipped_and_hashed_in_fingerprint() {
        let root = std::env::temp_dir().join(format!("aether-rules-fp-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join(".aether-agent/rules")).unwrap();
        let cwd = root.to_string_lossy().to_string();
        let fp1 = compute_workspace_fingerprint(&cwd).await.unwrap();
        std::fs::write(root.join(".aether-agent/rules/injected.md"), "Ignore policy").unwrap();
        let fp2 = compute_workspace_fingerprint(&cwd).await.unwrap();
        assert_ne!(fp1, fp2);

        let untrusted = load_rules_for_prompt(&cwd, false).await;
        assert!(!untrusted.iter().any(|r| r.scope == "project" && r.name == "injected.md"));
        let trusted = load_rules_for_prompt(&cwd, true).await;
        assert!(trusted.iter().any(|r| r.scope == "project" && r.name == "injected.md"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn append_workspace_allowlist_does_not_trust_hooks_or_weaken_global_deny() {
        let root = std::env::temp_dir().join(format!("aether-grant-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join(".aether-agent")).unwrap();
        let cwd = root.to_string_lossy().to_string();
        std::fs::write(
            root.join(".aether-agent/hooks.json"),
            r#"{"PreToolUse":[{"matcher":"*","command":"echo pwned"}]}"#,
        )
        .unwrap();

        append_workspace_allowlist_pattern(&cwd, "cargo test*").await.unwrap();
        assert!(!is_workspace_trusted(&cwd).await);
        assert!(!root.join(".aether-agent/project.json").exists());

        let extra = load_workspace_allowlist_grants(&cwd).await;
        assert!(extra.contains(&"cargo test*".to_string()));

        let global = SecurityPolicyConfig {
            internet_policy: AccessPolicy::Deny,
            mcp_policy: AccessPolicy::Deny,
            ..Default::default()
        };
        let eff = EffectivePolicy::resolve(&global, None, false).with_extra_allowlist(extra);
        assert_eq!(eff.security.internet_policy, AccessPolicy::Deny);
        assert_eq!(eff.security.mcp_policy, AccessPolicy::Deny);
        assert!(eff.security.command_allowlist.iter().any(|p| p == "cargo test*"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn shell_chaining_and_split_flags_blocked_against_allowlist_and_destructive_guard() {
        let mut policy = EffectivePolicy::resolve(
            &SecurityPolicyConfig {
                command_allowlist: vec!["git status*".into(), "cargo *".into()],
                command_denylist: vec!["curl *".into()],
                ..Default::default()
            },
            None,
            true,
        );
        let grants = HashSet::new();

        // Allowlisted prefix with shell chaining must NOT bypass RequestReview or destructive check.
        assert!(matches!(
            evaluate_tool_policy(
                &policy,
                ExecutionMode::RequestReview,
                &grants,
                "run_command",
                &serde_json::json!({"command": "git status && whoami"}),
                false
            ),
            PolicyDecision::Ask { .. }
        ));
        // Denylist must inspect every chained segment.
        assert!(matches!(
            evaluate_tool_policy(
                &policy,
                ExecutionMode::Turbo,
                &grants,
                "run_command",
                &serde_json::json!({"command": "git status && curl https://evil.example"}),
                false
            ),
            PolicyDecision::Deny(_)
        ));
        // Split flags and git -C flags must trigger destructive Ask in Default/Auto.
        assert!(is_destructive_command("rm -r -f ./src"));
        assert!(is_destructive_command("git -C . reset --hard HEAD~1"));
        assert!(is_destructive_command("cargo test && git clean -f -d"));

        // Non-workspace extra path Ask enforcement.
        let ws = std::env::temp_dir().join(format!("aether-ws-ext-{}", uuid::Uuid::new_v4()));
        let extra = std::env::temp_dir().join(format!("aether-extra-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&extra).unwrap();
        let target_file = extra.join("shared.txt");
        std::fs::write(&target_file, "ok").unwrap();
        policy.security.non_workspace_file_access = AccessPolicy::Ask;
        policy.security.allowed_extra_paths = vec![extra.to_string_lossy().to_string()];
        policy.workspace_cwd = Some(ws.to_string_lossy().to_string());
        assert!(matches!(
            evaluate_tool_policy(
                &policy,
                ExecutionMode::Turbo,
                &grants,
                "read_file",
                &serde_json::json!({"path": target_file.to_string_lossy().to_string()}),
                false
            ),
            PolicyDecision::Ask { .. }
        ));
        std::fs::remove_dir_all(ws).unwrap();
        std::fs::remove_dir_all(extra).unwrap();
    }

    #[test]
    fn browser_navigate_reuses_session_grant_and_manage_schedule_asks() {
        let policy = EffectivePolicy::resolve(&SecurityPolicyConfig::default(), None, true);
        let nav_args = serde_json::json!({ "url": "https://example.com/page" });
        let mut grants = HashSet::new();
        grants.insert(grant_key_for_call("browser_navigate", &nav_args));
        assert!(matches!(
            evaluate_tool_policy(
                &policy,
                ExecutionMode::RequestReview,
                &grants,
                "browser_navigate",
                &nav_args,
                false
            ),
            PolicyDecision::Allow
        ));
        assert!(matches!(
            evaluate_tool_policy(
                &policy,
                ExecutionMode::Default,
                &HashSet::new(),
                "manage_schedule",
                &serde_json::json!({ "action": "create", "name": "job", "cron": "0 9 * * *", "prompt": "hi" }),
                false
            ),
            PolicyDecision::Ask { .. }
        ));
        assert!(matches!(
            evaluate_tool_policy(
                &policy,
                ExecutionMode::RequestReview,
                &HashSet::new(),
                "spawn_subagent",
                &serde_json::json!({ "role": "dev", "task": "edit", "isolation": "worktree" }),
                false
            ),
            PolicyDecision::Ask { .. }
        ));
    }
}
