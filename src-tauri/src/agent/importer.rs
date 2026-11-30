use super::storage::{config_dir, load_settings, save_settings};
use super::types::{McpServerConfig, McpTransport};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use url::Url;

const MAX_RULE_SCAN_BYTES: u64 = 64 * 1024;
const MAX_CONFIG_SCAN_BYTES: u64 = 128 * 1024;
const MAX_SKILL_TOTAL_BYTES: u64 = 2 * 1024 * 1024;
const MAX_SKILL_FILES: usize = 64;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ImportCandidate {
    pub id: String,
    pub source: String,
    pub kind: String,
    pub name: String,
    pub source_path: String,
    pub target_path: String,
    pub conflict: bool,
    pub redacted_secrets_count: usize,
    pub preview: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ImportScanResult {
    pub candidates: Vec<ImportCandidate>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ImportApplyReport {
    pub imported: Vec<String>,
    pub skipped: Vec<String>,
    pub errors: Vec<String>,
    pub mcp_servers_added: usize,
}

#[derive(Debug, Clone)]
struct ResolvedImport {
    candidate: ImportCandidate,
    payload: ImportPayload,
}

#[derive(Debug, Clone)]
enum ImportPayload {
    RuleFile { src: PathBuf, dst: PathBuf, root: PathBuf },
    SkillDir { src_dir: PathBuf, dst_dir: PathBuf, root: PathBuf },
    McpServer { server: McpServerConfig },
}

fn sanitize_slug(raw: &str) -> String {
    let clean: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    clean.trim_matches('-').to_string()
}

fn is_regular_non_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|m| !m.file_type().is_symlink() && m.is_file())
        .unwrap_or(false)
}

fn is_dir_non_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|m| !m.file_type().is_symlink() && m.is_dir())
        .unwrap_or(false)
}

fn path_exists_or_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

fn reject_destination_symlinks(dst: &Path, allowed_root: &Path) -> Result<(), String> {
    if std::fs::symlink_metadata(dst)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
    {
        return Err("Refusing to write through a destination symbolic link".into());
    }
    let mut cur = dst.parent();
    while let Some(dir) = cur {
        if let Ok(meta) = std::fs::symlink_metadata(dir) {
            if meta.file_type().is_symlink() {
                return Err("Refusing to write through a symlinked destination directory".into());
            }
        }
        if dir == allowed_root {
            break;
        }
        cur = dir.parent();
    }
    Ok(())
}

fn atomic_write_sync(dst: &Path, allowed_root: &Path, bytes: &[u8]) -> Result<(), String> {
    reject_destination_symlinks(dst, allowed_root)?;
    let parent = dst.parent().ok_or("Invalid destination path")?;
    std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    reject_destination_symlinks(dst, allowed_root)?;
    let tmp = parent.join(format!(".aether-tmp-{}", uuid::Uuid::new_v4()));
    {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .map_err(|e| e.to_string())?;
        f.write_all(bytes).map_err(|e| e.to_string())?;
        let _ = f.sync_all();
    }
    if let Err(e) = std::fs::rename(&tmp, dst) {
        // On Windows, rename fails if dst already exists when overwriting; remove non-symlink dst safely.
        let _ = reject_destination_symlinks(dst, allowed_root)?;
        if std::fs::remove_file(dst).is_ok() {
            if let Err(e2) = std::fs::rename(&tmp, dst) {
                let _ = std::fs::remove_file(&tmp);
                return Err(e2.to_string());
            }
        } else {
            let _ = std::fs::remove_file(&tmp);
            return Err(e.to_string());
        }
    }
    Ok(())
}

fn read_bounded_preview(path: &Path, max_bytes: u64) -> Option<String> {
    if !is_regular_non_symlink(path) {
        return None;
    }
    let meta = std::fs::metadata(path).ok()?;
    if meta.len() > max_bytes {
        return None;
    }
    let text = std::fs::read_to_string(path).ok()?;
    let preview: String = text.chars().take(280).collect();
    Some(preview)
}

fn is_sensitive_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    [
        "key",
        "token",
        "secret",
        "password",
        "passwd",
        "auth",
        "bearer",
        "cookie",
        "credential",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn looks_like_secret_value(val: &str) -> bool {
    let trimmed = val.trim();
    trimmed.starts_with("sk-")
        || trimmed.starts_with("ghp_")
        || trimmed.starts_with("gho_")
        || trimmed.starts_with("xoxb-")
        || trimmed.starts_with("AIza")
        || trimmed.starts_with("npm_")
        || trimmed.to_ascii_lowercase().starts_with("bearer ")
}

fn redact_kv_map(raw: HashMap<String, String>) -> (HashMap<String, String>, usize) {
    let mut kept = HashMap::new();
    let mut redacted = 0usize;
    for (k, v) in raw {
        if is_sensitive_key(&k) || looks_like_secret_value(&v) {
            redacted += 1;
        } else {
            kept.insert(k, v);
        }
    }
    (kept, redacted)
}

fn redact_args(args: Vec<String>) -> (Vec<String>, usize) {
    let mut out = Vec::with_capacity(args.len());
    let mut redacted = 0usize;
    let mut skip_next_value = false;
    for arg in args {
        if skip_next_value {
            skip_next_value = false;
            redacted += 1;
            out.push("[REDACTED]".to_string());
            continue;
        }
        if let Some((k, v)) = arg.split_once('=') {
            if is_sensitive_key(k) || looks_like_secret_value(v) {
                redacted += 1;
                out.push(format!("{k}=[REDACTED]"));
                continue;
            }
        }
        if arg.starts_with('-') && is_sensitive_key(&arg) {
            skip_next_value = true;
            out.push(arg);
            continue;
        }
        if looks_like_secret_value(&arg) {
            redacted += 1;
            out.push("[REDACTED]".to_string());
            continue;
        }
        out.push(arg);
    }
    (out, redacted)
}

fn redact_url(raw: Option<String>) -> (String, usize) {
    let Some(s) = raw else {
        return (String::new(), 0);
    };
    let Ok(mut parsed) = Url::parse(&s) else {
        return (s, 0);
    };
    let mut redacted = 0usize;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        let _ = parsed.set_username("");
        let _ = parsed.set_password(None);
        redacted += 1;
    }
    let pairs: Vec<(String, String)> = parsed
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    if !pairs.is_empty() {
        let mut kept = Vec::new();
        for (k, v) in pairs {
            if is_sensitive_key(&k) || looks_like_secret_value(&v) {
                redacted += 1;
            } else {
                kept.push((k, v));
            }
        }
        if kept.is_empty() {
            parsed.set_query(None);
        } else {
            let mut ser = parsed.query_pairs_mut();
            ser.clear();
            for (k, v) in kept {
                ser.append_pair(&k, &v);
            }
        }
    }
    (parsed.to_string(), redacted)
}

fn extract_str_map(val: Option<&serde_json::Value>) -> HashMap<String, String> {
    let mut out = HashMap::new();
    if let Some(obj) = val.and_then(|v| v.as_object()) {
        for (k, v) in obj {
            if let Some(s) = v.as_str() {
                out.insert(k.clone(), s.to_string());
            }
        }
    }
    out
}

fn unique_candidate_id(base: String, seen: &mut HashSet<String>) -> String {
    if seen.insert(base.clone()) {
        return base;
    }
    for n in 2..=999 {
        let candidate = format!("{base}-{n}");
        if seen.insert(candidate.clone()) {
            return candidate;
        }
    }
    format!("{base}-{}", uuid::Uuid::new_v4().simple())
}

fn parse_mcp_servers_file(
    source: &str,
    src_path: &Path,
    existing_mcp_names: &HashSet<String>,
    seen_ids: &mut HashSet<String>,
    out: &mut Vec<ResolvedImport>,
) {
    if !is_regular_non_symlink(src_path) {
        return;
    }
    let Ok(meta) = std::fs::metadata(src_path) else {
        return;
    };
    if meta.len() > MAX_CONFIG_SCAN_BYTES {
        return;
    }
    let Ok(text) = std::fs::read_to_string(src_path) else {
        return;
    };
    let json: serde_json::Value = if src_path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| matches!(e, "yaml" | "yml"))
    {
        let Ok(yaml_val) = serde_yaml::from_str::<serde_yaml::Value>(&text) else {
            return;
        };
        let Ok(v) = serde_json::to_value(yaml_val) else {
            return;
        };
        v
    } else {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
            return;
        };
        v
    };
    let Some(map) = json
        .get("mcpServers")
        .or_else(|| json.get("mcp_servers"))
        .and_then(|v| v.as_object())
    else {
        return;
    };
    for (name, entry) in map {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let slug = sanitize_slug(name);
        if slug.is_empty() {
            continue;
        }
        let command = obj
            .get("command")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let raw_args = obj
            .get("args")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let (args, red_args) = redact_args(raw_args);
        let raw_url = obj.get("url").and_then(|v| v.as_str()).map(str::to_string);
        let has_url = raw_url.as_deref().is_some_and(|u| !u.trim().is_empty());
        let (url, red_url) = redact_url(raw_url);
        let transport = match obj
            .get("transport")
            .or_else(|| obj.get("type"))
            .and_then(|v| v.as_str())
        {
            Some("http") | Some("streamable-http") => McpTransport::Http,
            Some("sse") => McpTransport::Sse,
            _ if has_url && command.is_empty() => McpTransport::Http,
            _ => McpTransport::Stdio,
        };
        let (env, red_env) = redact_kv_map(extract_str_map(obj.get("env")));
        let (headers, red_hdr) = redact_kv_map(extract_str_map(obj.get("headers")));
        let redacted = red_env + red_hdr + red_args + red_url;
        let conflict = existing_mcp_names.contains(&name.to_ascii_lowercase());
        let id = unique_candidate_id(format!("mcp:{source}:{slug}"), seen_ids);
        let display_target = if !url.is_empty() { url.as_str() } else { command.as_str() };
        let preview = format!(
            "MCP ({}): {}{}",
            match transport {
                McpTransport::Stdio => "stdio",
                McpTransport::Http => "http",
                McpTransport::Sse => "sse",
            },
            display_target,
            if redacted > 0 {
                format!(" ({redacted} secret entries stripped)")
            } else {
                String::new()
            }
        );
        out.push(ResolvedImport {
            candidate: ImportCandidate {
                id,
                source: source.to_string(),
                kind: "mcp".to_string(),
                name: name.clone(),
                source_path: src_path.to_string_lossy().into_owned(),
                target_path: "settings.json#mcpServers".to_string(),
                conflict,
                redacted_secrets_count: redacted,
                preview,
            },
            payload: ImportPayload::McpServer {
                server: McpServerConfig {
                    id: format!("imp-{source}-{slug}"),
                    name: name.clone(),
                    command,
                    args,
                    env,
                    enabled: false,
                    transport,
                    url,
                    headers,
                },
            },
        });
    }
}

fn push_rule_candidate(
    source: &str,
    label: &str,
    src: PathBuf,
    dst: PathBuf,
    root: PathBuf,
    seen_ids: &mut HashSet<String>,
    out: &mut Vec<ResolvedImport>,
) {
    let slug = sanitize_slug(label);
    if slug.is_empty() {
        return;
    }
    let Some(preview) = read_bounded_preview(&src, MAX_RULE_SCAN_BYTES) else {
        return;
    };
    let conflict = path_exists_or_symlink(&dst);
    let id = unique_candidate_id(format!("rule:{source}:{slug}"), seen_ids);
    out.push(ResolvedImport {
        candidate: ImportCandidate {
            id,
            source: source.to_string(),
            kind: "rule".to_string(),
            name: label.to_string(),
            source_path: src.to_string_lossy().into_owned(),
            target_path: dst.to_string_lossy().into_owned(),
            conflict,
            redacted_secrets_count: 0,
            preview,
        },
        payload: ImportPayload::RuleFile { src, dst, root },
    });
}

fn scan_skills_dir(
    source: &str,
    skills_root: &Path,
    aether_skills_dir: &Path,
    seen_ids: &mut HashSet<String>,
    out: &mut Vec<ResolvedImport>,
) {
    if !is_dir_non_symlink(skills_root) {
        return;
    }
    let Ok(entries) = std::fs::read_dir(skills_root) else {
        return;
    };
    for entry in entries.flatten() {
        let dir = entry.path();
        if !is_dir_non_symlink(&dir) {
            continue;
        }
        let skill_md = dir.join("SKILL.md");
        let Some(preview) = read_bounded_preview(&skill_md, MAX_CONFIG_SCAN_BYTES) else {
            continue;
        };
        let raw_name = dir
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("skill")
            .to_string();
        let slug = sanitize_slug(&raw_name);
        if slug.is_empty() {
            continue;
        }
        let dst_dir = aether_skills_dir.join(&slug);
        let conflict = path_exists_or_symlink(&dst_dir);
        let id = unique_candidate_id(format!("skill:{source}:{slug}"), seen_ids);
        out.push(ResolvedImport {
            candidate: ImportCandidate {
                id,
                source: source.to_string(),
                kind: "skill".to_string(),
                name: raw_name,
                source_path: dir.to_string_lossy().into_owned(),
                target_path: dst_dir.to_string_lossy().into_owned(),
                conflict,
                redacted_secrets_count: 0,
                preview,
            },
            payload: ImportPayload::SkillDir {
                src_dir: dir,
                dst_dir,
                root: aether_skills_dir.to_path_buf(),
            },
        });
    }
}

fn collect_imports(
    home_dir: &Path,
    aether_dir: &Path,
    workspace_dir: Option<&Path>,
    existing_mcp_names: &HashSet<String>,
) -> (Vec<ResolvedImport>, Vec<String>) {
    let mut out = Vec::new();
    let mut seen_ids = HashSet::new();
    let warnings = Vec::new();
    let global_rules = aether_dir.join("rules");
    let ws_rules = workspace_dir.map(|w| w.join(".aether-agent").join("rules"));
    let aether_skills = aether_dir.join("skills");

    // 1. Hermes Agent (~/.hermes/)
    let hermes_root = home_dir.join(".hermes");
    push_rule_candidate(
        "hermes",
        "SOUL.md",
        hermes_root.join("SOUL.md"),
        global_rules.join("hermes-soul.md"),
        global_rules.clone(),
        &mut seen_ids,
        &mut out,
    );
    push_rule_candidate(
        "hermes",
        "MEMORY.md",
        hermes_root.join("MEMORY.md"),
        global_rules.join("hermes-memory.md"),
        global_rules.clone(),
        &mut seen_ids,
        &mut out,
    );
    scan_skills_dir(
        "hermes",
        &hermes_root.join("skills"),
        &aether_skills,
        &mut seen_ids,
        &mut out,
    );
    parse_mcp_servers_file(
        "hermes",
        &hermes_root.join("mcp.json"),
        existing_mcp_names,
        &mut seen_ids,
        &mut out,
    );
    parse_mcp_servers_file(
        "hermes",
        &hermes_root.join("config.yaml"),
        existing_mcp_names,
        &mut seen_ids,
        &mut out,
    );

    // 2. Claude Code (~/.claude/ and <workspace>/CLAUDE.md)
    let claude_root = home_dir.join(".claude");
    if let (Some(ws), Some(target_rules)) = (workspace_dir, ws_rules.as_ref()) {
        push_rule_candidate(
            "claude",
            "CLAUDE.md",
            ws.join("CLAUDE.md"),
            target_rules.join("claude-md.md"),
            target_rules.clone(),
            &mut seen_ids,
            &mut out,
        );
    }
    scan_skills_dir(
        "claude",
        &claude_root.join("skills"),
        &aether_skills,
        &mut seen_ids,
        &mut out,
    );
    parse_mcp_servers_file(
        "claude",
        &claude_root.join("settings.json"),
        existing_mcp_names,
        &mut seen_ids,
        &mut out,
    );
    parse_mcp_servers_file(
        "claude",
        &home_dir.join(".claude.json"),
        existing_mcp_names,
        &mut seen_ids,
        &mut out,
    );

    // 3. Cursor (<workspace>/.cursorrules, <workspace>/.cursor/rules/*.mdc, ~/.cursor/mcp.json)
    if let (Some(ws), Some(target_rules)) = (workspace_dir, ws_rules.as_ref()) {
        push_rule_candidate(
            "cursor",
            ".cursorrules",
            ws.join(".cursorrules"),
            target_rules.join("cursorrules.md"),
            target_rules.clone(),
            &mut seen_ids,
            &mut out,
        );
        let cursor_rules_dir = ws.join(".cursor").join("rules");
        if is_dir_non_symlink(&cursor_rules_dir) {
            if let Ok(entries) = std::fs::read_dir(&cursor_rules_dir) {
                for entry in entries.flatten() {
                    let p = entry.path();
                    if p.extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| matches!(e, "mdc" | "md"))
                    {
                        let stem = p
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .unwrap_or("cursor-rule");
                        let slug = sanitize_slug(stem);
                        if slug.is_empty() {
                            continue;
                        }
                        push_rule_candidate(
                            "cursor",
                            stem,
                            p.clone(),
                            target_rules.join(format!("cursor-{slug}.md")),
                            target_rules.clone(),
                            &mut seen_ids,
                            &mut out,
                        );
                    }
                }
            }
        }
    }
    parse_mcp_servers_file(
        "cursor",
        &home_dir.join(".cursor").join("mcp.json"),
        existing_mcp_names,
        &mut seen_ids,
        &mut out,
    );

    // 4. Codex CLI (~/.codex/)
    let codex_root = home_dir.join(".codex");
    push_rule_candidate(
        "codex",
        "AGENTS.md",
        codex_root.join("AGENTS.md"),
        global_rules.join("codex-agents.md"),
        global_rules.clone(),
        &mut seen_ids,
        &mut out,
    );
    scan_skills_dir(
        "codex",
        &codex_root.join("skills"),
        &aether_skills,
        &mut seen_ids,
        &mut out,
    );

    // 5. Antigravity (~/.gemini/config/)
    let agy_root = home_dir.join(".gemini").join("config");
    scan_skills_dir(
        "antigravity",
        &agy_root.join("skills"),
        &aether_skills,
        &mut seen_ids,
        &mut out,
    );
    let agy_rules = agy_root.join("rules");
    if is_dir_non_symlink(&agy_rules) {
        if let Ok(entries) = std::fs::read_dir(&agy_rules) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.extension().and_then(|e| e.to_str()) == Some("md") {
                    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("rule");
                    let slug = sanitize_slug(stem);
                    if slug.is_empty() {
                        continue;
                    }
                    push_rule_candidate(
                        "antigravity",
                        stem,
                        p.clone(),
                        global_rules.join(format!("antigravity-{slug}.md")),
                        global_rules.clone(),
                        &mut seen_ids,
                        &mut out,
                    );
                }
            }
        }
    }

    (out, warnings)
}

fn copy_skill_dir_bounded(src_dir: &Path, dst_dir: &Path, allowed_root: &Path) -> Result<(), String> {
    reject_destination_symlinks(dst_dir, allowed_root)?;
    let existed_before = dst_dir.exists();
    let res = (|| -> Result<(), String> {
        std::fs::create_dir_all(dst_dir).map_err(|e| format!("Failed creating skill dir: {e}"))?;
        let mut stack = vec![(src_dir.to_path_buf(), dst_dir.to_path_buf())];
        let mut file_count = 0usize;
        let mut byte_count = 0u64;
        while let Some((src, dst)) = stack.pop() {
            let entries = std::fs::read_dir(&src).map_err(|e| e.to_string())?;
            for entry in entries.flatten() {
                let p = entry.path();
                let meta = std::fs::symlink_metadata(&p).map_err(|e| e.to_string())?;
                if meta.file_type().is_symlink() {
                    continue;
                }
                let target = dst.join(entry.file_name());
                reject_destination_symlinks(&target, allowed_root)?;
                if meta.is_dir() {
                    std::fs::create_dir_all(&target).map_err(|e| e.to_string())?;
                    stack.push((p, target));
                } else if meta.is_file() {
                    file_count += 1;
                    byte_count += meta.len();
                    if file_count > MAX_SKILL_FILES || byte_count > MAX_SKILL_TOTAL_BYTES {
                        return Err(
                            "Imported skill exceeds size or file count cap (2 MiB / 64 files)"
                                .into(),
                        );
                    }
                    let bytes = std::fs::read(&p).map_err(|e| e.to_string())?;
                    atomic_write_sync(&target, allowed_root, &bytes)?;
                }
            }
        }
        Ok(())
    })();
    if res.is_err() && !existed_before && dst_dir.exists() {
        let _ = std::fs::remove_dir_all(dst_dir);
    }
    res
}

pub fn scan_from_roots(
    home_dir: &Path,
    aether_dir: &Path,
    workspace_dir: Option<&Path>,
    existing_mcp: &[McpServerConfig],
) -> ImportScanResult {
    let existing_names: HashSet<String> = existing_mcp
        .iter()
        .map(|s| s.name.to_ascii_lowercase())
        .collect();
    let (items, warnings) = collect_imports(home_dir, aether_dir, workspace_dir, &existing_names);
    ImportScanResult {
        candidates: items.into_iter().map(|i| i.candidate).collect(),
        warnings,
    }
}

pub fn apply_from_roots(
    home_dir: &Path,
    aether_dir: &Path,
    workspace_dir: Option<&Path>,
    selected_ids: &[String],
    overwrite_conflicts: bool,
    existing_mcp: &mut Vec<McpServerConfig>,
) -> ImportApplyReport {
    let existing_names: HashSet<String> = existing_mcp
        .iter()
        .map(|s| s.name.to_ascii_lowercase())
        .collect();
    let (items, _) = collect_imports(home_dir, aether_dir, workspace_dir, &existing_names);
    let wanted: HashSet<&str> = selected_ids.iter().map(String::as_str).collect();
    let mut report = ImportApplyReport::default();

    for item in items {
        if !wanted.contains(item.candidate.id.as_str()) {
            continue;
        }
        if item.candidate.conflict && !overwrite_conflicts {
            report
                .skipped
                .push(format!("{} (conflict)", item.candidate.name));
            continue;
        }
        match item.payload {
            ImportPayload::RuleFile { src, dst, root } => {
                let res = std::fs::read(&src)
                    .map_err(|e| e.to_string())
                    .and_then(|bytes| {
                        if bytes.len() as u64 > MAX_RULE_SCAN_BYTES {
                            return Err("Rule exceeds 64 KiB limit".into());
                        }
                        atomic_write_sync(&dst, &root, &bytes)
                    });
                match res {
                    Ok(()) => report.imported.push(item.candidate.name),
                    Err(e) => report.errors.push(format!("{}: {e}", item.candidate.name)),
                }
            }
            ImportPayload::SkillDir {
                src_dir,
                dst_dir,
                root,
            } => match copy_skill_dir_bounded(&src_dir, &dst_dir, &root) {
                Ok(()) => report.imported.push(item.candidate.name),
                Err(e) => report.errors.push(format!("{}: {e}", item.candidate.name)),
            },
            ImportPayload::McpServer { server } => {
                if let Some(pos) = existing_mcp
                    .iter()
                    .position(|m| m.name.eq_ignore_ascii_case(&server.name))
                {
                    if !overwrite_conflicts {
                        report
                            .skipped
                            .push(format!("{} (conflict)", item.candidate.name));
                        continue;
                    }
                    existing_mcp[pos] = server;
                } else {
                    existing_mcp.push(server);
                }
                report.mcp_servers_added += 1;
                report.imported.push(item.candidate.name);
            }
        }
    }
    report
}

pub async fn scan_external_agent_configs(
    workspace_cwd: Option<&str>,
) -> Result<ImportScanResult, String> {
    let home = dirs::home_dir().ok_or("Could not resolve home directory")?;
    let aether = config_dir();
    let settings = load_settings().await.unwrap_or_default();
    let ws = workspace_cwd
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_dir());
    Ok(scan_from_roots(
        &home,
        &aether,
        ws.as_deref(),
        &settings.mcp_servers,
    ))
}

pub async fn apply_external_agent_imports(
    workspace_cwd: Option<&str>,
    selected_ids: &[String],
    overwrite_conflicts: bool,
) -> Result<ImportApplyReport, String> {
    let home = dirs::home_dir().ok_or("Could not resolve home directory")?;
    let aether = config_dir();
    let mut settings = load_settings().await?;
    let ws = workspace_cwd
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_dir());
    let report = apply_from_roots(
        &home,
        &aether,
        ws.as_deref(),
        selected_ids,
        overwrite_conflicts,
        &mut settings.mcp_servers,
    );
    if report.mcp_servers_added > 0 {
        save_settings(&settings).await?;
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scans_redacts_secrets_respects_conflicts_and_imports_across_sources() {
        let root = std::env::temp_dir().join(format!("aether-import-{}", uuid::Uuid::new_v4()));
        let home = root.join("home");
        let aether = home.join(".aether-agent");
        let ws = root.join("ws");

        std::fs::create_dir_all(home.join(".hermes/skills/auditor")).unwrap();
        std::fs::create_dir_all(ws.join(".cursor/rules")).unwrap();
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        std::fs::create_dir_all(home.join(".codex/skills/refactor")).unwrap();
        std::fs::create_dir_all(home.join(".gemini/config/rules")).unwrap();

        std::fs::write(home.join(".hermes/SOUL.md"), "Be concise.").unwrap();
        std::fs::write(
            home.join(".hermes/skills/auditor/SKILL.md"),
            "---\nname: auditor\n---\nAudit steps",
        )
        .unwrap();
        std::fs::write(ws.join("CLAUDE.md"), "Use strict TS.").unwrap();
        std::fs::write(ws.join(".cursor/rules/ts.mdc"), "No any.").unwrap();
        std::fs::write(
            home.join(".codex/skills/refactor/SKILL.md"),
            "---\nname: refactor\n---\nRefactor",
        )
        .unwrap();
        std::fs::write(home.join(".gemini/config/rules/ui.md"), "Clean UI.").unwrap();
        std::fs::write(
            home.join(".claude/settings.json"),
            serde_json::json!({
                "mcpServers": {
                    "github": {
                        "command": "npx",
                        "args": ["-y", "--api-key", "sk-secret", "server-github"],
                        "url": "https://mcp.example.com/sse?token=secret123&mode=read",
                        "env": {
                            "GITHUB_TOKEN": "ghp_secret123",
                            "PUBLIC_FLAG": "1"
                        }
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        let scan = scan_from_roots(&home, &aether, Some(&ws), &[]);
        assert!(scan.candidates.len() >= 7);
        let mcp = scan.candidates.iter().find(|c| c.kind == "mcp").unwrap();
        assert_eq!(mcp.redacted_secrets_count, 3);

        let all_ids: Vec<String> = scan.candidates.iter().map(|c| c.id.clone()).collect();
        let mut mcp_list = Vec::new();
        let report = apply_from_roots(&home, &aether, Some(&ws), &all_ids, false, &mut mcp_list);
        assert!(report.errors.is_empty());
        assert_eq!(report.mcp_servers_added, 1);
        assert!(!mcp_list[0].enabled);
        assert!(!mcp_list[0].env.contains_key("GITHUB_TOKEN"));
        assert!(!mcp_list[0].args.iter().any(|a| a.contains("sk-secret")));
        assert!(!mcp_list[0].url.contains("secret123"));
        assert_eq!(mcp_list[0].env.get("PUBLIC_FLAG").map(String::as_str), Some("1"));
        assert!(aether.join("rules/hermes-soul.md").is_file());
        assert!(aether.join("skills/auditor/SKILL.md").is_file());
        assert!(ws.join(".aether-agent/rules/claude-md.md").is_file());
        assert!(ws.join(".aether-agent/rules/cursor-ts.md").is_file());

        let scan2 = scan_from_roots(&home, &aether, Some(&ws), &mcp_list);
        assert!(scan2.candidates.iter().all(|c| c.conflict));
        let skip_report = apply_from_roots(&home, &aether, Some(&ws), &all_ids, false, &mut mcp_list);
        assert!(skip_report.imported.is_empty());
        assert_eq!(skip_report.skipped.len(), all_ids.len());

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn importer_disambiguates_duplicate_mcp_ids_and_caps_rules_at_64kib() {
        let root = std::env::temp_dir().join(format!("aether-import-dup-{}", uuid::Uuid::new_v4()));
        let home = root.join("home");
        let aether = root.join("aether");
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        std::fs::create_dir_all(home.join(".hermes")).unwrap();

        let mcp_json = serde_json::json!({
            "mcpServers": { "shared": { "command": "npx", "args": ["-y", "srv"] } }
        })
        .to_string();
        std::fs::write(home.join(".claude/settings.json"), &mcp_json).unwrap();
        std::fs::write(home.join(".claude.json"), &mcp_json).unwrap();
        std::fs::write(home.join(".hermes/SOUL.md"), "x".repeat(70 * 1024)).unwrap();

        let scan = scan_from_roots(&home, &aether, None, &[]);
        let mcp_ids: Vec<&str> = scan
            .candidates
            .iter()
            .filter(|c| c.kind == "mcp")
            .map(|c| c.id.as_str())
            .collect();
        assert_eq!(mcp_ids.len(), 2);
        assert_ne!(mcp_ids[0], mcp_ids[1]);
        // Rule > 64 KiB must be skipped (matches policy.rs 64 KiB cap).
        assert!(!scan.candidates.iter().any(|c| c.name == "SOUL.md"));

        let mut list = Vec::new();
        let report = apply_from_roots(
            &home,
            &aether,
            None,
            &mcp_ids.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            false,
            &mut list,
        );
        // Second identical MCP name in the same batch must be skipped when overwrite_conflicts=false.
        assert_eq!(report.mcp_servers_added, 1);
        assert_eq!(report.skipped.len(), 1);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
