use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

use chrono::{DateTime, Local, Utc};
use regex::Regex;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tracing::warn;

use crate::config::atomic_write_file;

pub const PROFILE_MAX_BYTES: usize = 3072;

pub const DEFAULT_PROFILE_TEMPLATE: &str = "\
---
tags: [engram/profile]
---
# Профиль владельца

<!-- Заполняйте важные факты о владельце, семье, доме, привычках и предпочтениях. -->
";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCallSummary {
    pub name: String,
    pub summary: String,
}

#[derive(Debug, Clone)]
pub struct HistoryTurnEntry {
    pub timestamp: DateTime<Local>,
    pub user_text: String,
    pub reasoning_summaries: Vec<String>,
    pub tool_calls: Vec<ToolCallSummary>,
    pub assistant_text: String,
}

impl HistoryTurnEntry {
    pub fn now(
        user_text: impl Into<String>,
        reasoning_summaries: Vec<String>,
        tool_calls: Vec<ToolCallSummary>,
        assistant_text: impl Into<String>,
    ) -> Self {
        Self {
            timestamp: Local::now(),
            user_text: user_text.into(),
            reasoning_summaries,
            tool_calls,
            assistant_text: assistant_text.into(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VoiceThreadRecord {
    pub thread_id: String,
    #[serde(default)]
    pub created_at_epoch_sec: Option<i64>,
    #[serde(default)]
    pub turn_count: u32,
    #[serde(default)]
    pub turns_since_compact: u32,
    #[serde(default)]
    pub last_input_tokens: u64,
    #[serde(default)]
    pub compaction_count: u32,
    #[serde(default)]
    pub last_compacted_at_epoch_sec: Option<i64>,
}

impl VoiceThreadRecord {
    pub fn new(thread_id: impl Into<String>, created_at_epoch_sec: i64) -> Self {
        Self {
            thread_id: thread_id.into().trim().to_string(),
            created_at_epoch_sec: Some(created_at_epoch_sec),
            turn_count: 0,
            turns_since_compact: 0,
            last_input_tokens: 0,
            compaction_count: 0,
            last_compacted_at_epoch_sec: None,
        }
    }
}

/// Idempotently creates the starter Obsidian Vault layout without overwriting existing files.
pub fn bootstrap_obsidian_vault(vault_path: &Path, workdir: Option<&Path>) -> anyhow::Result<()> {
    let engram_dir = vault_path.join("ENGRAM");
    fs::create_dir_all(engram_dir.join("Memory"))?;
    fs::create_dir_all(engram_dir.join("History"))?;

    let profile_path = engram_dir.join("Profile.md");
    if !profile_path.exists() {
        atomic_write_file(&profile_path, DEFAULT_PROFILE_TEMPLATE.as_bytes())?;
    }

    if let Some(wd) = workdir {
        if wd != vault_path && wd.is_dir() {
            let link_path = wd.join("vault");
            if link_path.symlink_metadata().is_err() {
                #[cfg(unix)]
                if let Err(err) = std::os::unix::fs::symlink(vault_path, &link_path) {
                    warn!(
                        "Failed to create vault symlink {} -> {}: {err}",
                        link_path.display(),
                        vault_path.display()
                    );
                }
            }
        }
    }

    Ok(())
}

/// Ensures `hf_home` exists and links `$HOME/.cache/huggingface` to it so
/// `@huggingface/transformers` persists downloaded ONNX models across restarts.
pub fn ensure_hf_cache_symlink(home_dir: Option<&Path>, hf_home: &Path) {
    if let Err(err) = fs::create_dir_all(hf_home) {
        warn!("Failed to create HF_HOME {}: {err}", hf_home.display());
        return;
    }
    let Some(home) = home_dir else {
        return;
    };
    let cache_dir = home.join(".cache");
    if let Err(err) = fs::create_dir_all(&cache_dir) {
        warn!("Failed to create cache dir {}: {err}", cache_dir.display());
        return;
    }
    let hf_link = cache_dir.join("huggingface");
    if hf_link.symlink_metadata().is_err() {
        #[cfg(unix)]
        if let Err(err) = std::os::unix::fs::symlink(hf_home, &hf_link) {
            warn!(
                "Failed to symlink {} -> {}: {err}",
                hf_link.display(),
                hf_home.display()
            );
        }
    }
}

/// Reads `ENGRAM/Profile.md` up to `PROFILE_MAX_BYTES`, skipping empty or untouched template files.
pub fn load_profile_instructions(vault_path: &Path) -> Option<String> {
    let profile_path = vault_path.join("ENGRAM").join("Profile.md");
    let raw = fs::read_to_string(profile_path).ok()?;
    let normalized = raw.replace("\r\n", "\n");
    let trimmed = normalized.trim();
    if trimmed.is_empty() || trimmed == DEFAULT_PROFILE_TEMPLATE.trim() {
        return None;
    }

    if trimmed.len() <= PROFILE_MAX_BYTES {
        return Some(trimmed.to_string());
    }

    let mut end = PROFILE_MAX_BYTES;
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    let mut truncated = trimmed[..end].trim_end().to_string();
    truncated.push_str("\n...");
    Some(truncated)
}

pub fn load_voice_thread_record(path: &Path) -> Option<VoiceThreadRecord> {
    let raw = fs::read_to_string(path).ok()?;
    let mut parsed: VoiceThreadRecord = serde_json::from_str(&raw).ok()?;
    let tid = parsed.thread_id.trim().to_string();
    if tid.is_empty() {
        return None;
    }
    parsed.thread_id = tid;
    if parsed.created_at_epoch_sec.is_none() {
        // Legacy voice_thread.json only persisted `thread_id`; use file mtime as creation time
        // so long-lived threads created before this update still honor daily rotation.
        if let Ok(meta) = fs::metadata(path) {
            let ts = meta.modified().or_else(|_| meta.created()).ok();
            if let Some(sys_time) = ts {
                if let Ok(dur) = sys_time.duration_since(std::time::UNIX_EPOCH) {
                    parsed.created_at_epoch_sec = Some(dur.as_secs() as i64);
                }
            }
        }
    }
    Some(parsed)
}

pub fn save_voice_thread_record(path: &Path, record: &VoiceThreadRecord) -> anyhow::Result<()> {
    let mut clean = record.clone();
    clean.thread_id = clean.thread_id.trim().to_string();
    let payload = serde_json::to_vec_pretty(&clean)?;
    atomic_write_file(path, &payload)
}

pub fn load_voice_thread_id(path: &Path) -> Option<String> {
    load_voice_thread_record(path).map(|r| r.thread_id)
}

pub fn save_voice_thread_id(path: &Path, thread_id: &str) -> anyhow::Result<()> {
    let now = chrono::Utc::now().timestamp();
    let mut rec = load_voice_thread_record(path)
        .filter(|r| r.thread_id == thread_id.trim())
        .unwrap_or_else(|| VoiceThreadRecord::new(thread_id, now));
    if rec.created_at_epoch_sec.is_none() {
        rec.created_at_epoch_sec = Some(now);
    }
    save_voice_thread_record(path, &rec)
}

pub fn clear_voice_thread_id(path: &Path) -> anyhow::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}

const SECRET_KEY_NAMES_PATTERN: &str = concat!(
    r"[A-Za-z0-9_]+_(?:API_KEY|TOKEN|SECRET|PASSWORD)",
    r"|ENGRAM_ADMIN_TOKEN|MUSIC_ASSISTANT_TOKEN|CODEX_WS_BEARER_TOKEN",
    r"|LISTENBRAINZ_TOKEN|LASTFM_API_KEY|OPENAI_API_KEY|DASHSCOPE_API_KEY",
    r"|OPENCODE_API_KEY|OPENCODE_PASSWORD|OPENCODE_SERVER_PASSWORD",
    r"|OPENCODE_PROVIDER_API_KEY|BARK_DEVICE_KEY|STATION_ESPHOME_NOISE_PSK",
    r"|REALTIME_API_KEY|QDRANT_API_KEY|T3_BRIDGE_TOKEN",
    r"|api_key|admin_token|access_token|password"
);

fn is_secret_key(key: &str) -> bool {
    static KEY_RE: OnceLock<Regex> = OnceLock::new();
    let re = KEY_RE.get_or_init(|| {
        Regex::new(&format!("^(?i)(?:{SECRET_KEY_NAMES_PATTERN})$"))
            .expect("valid secret key regex")
    });
    re.is_match(key.trim())
}

pub fn redact_secrets(input: &str) -> String {
    static PATTERNS: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    let patterns = PATTERNS.get_or_init(|| {
        vec![
            (
                Regex::new(r"(?i)\bBearer\s+[A-Za-z0-9._\-~+/=]{8,}").expect("valid bearer regex"),
                "Bearer [REDACTED]",
            ),
            (
                Regex::new(r"\bsk-(?:proj-|ant-|live-|test-)?[A-Za-z0-9_\-]{16,}\b")
                    .expect("valid api key regex"),
                "[REDACTED_KEY]",
            ),
            (
                Regex::new(&format!(
                    r#"(?i)\b({SECRET_KEY_NAMES_PATTERN})((?:\\*["'])?\s*[=:]\s*(?:\\*["'])?)([^\s"',}}\]\\]{{4,}})"#
                ))
                .expect("valid kv secret regex"),
                "$1$2[REDACTED]",
            ),
            (
                Regex::new(r"(?i)\b(https?://)([^\s/@:]+):([^\s/@]+)@")
                    .expect("valid url credentials regex"),
                "$1[REDACTED]:[REDACTED]@",
            ),
        ]
    });

    let mut out = input.to_string();
    for (re, replacement) in patterns {
        out = re.replace_all(&out, *replacement).into_owned();
    }
    out
}

fn redact_json_value(val: &mut serde_json::Value) {
    match val {
        serde_json::Value::Object(map) => {
            for (k, v) in map.iter_mut() {
                if is_secret_key(k) {
                    if let serde_json::Value::String(s) = v {
                        if !s.trim().is_empty() {
                            *s = "[REDACTED]".to_string();
                            continue;
                        }
                    }
                }
                redact_json_value(v);
            }
        }
        serde_json::Value::Array(arr) => {
            for item in arr.iter_mut() {
                redact_json_value(item);
            }
        }
        serde_json::Value::String(s) => {
            let trimmed = s.trim();
            if (trimmed.starts_with('{') && trimmed.ends_with('}'))
                || (trimmed.starts_with('[') && trimmed.ends_with(']'))
            {
                if let Ok(mut nested) = serde_json::from_str::<serde_json::Value>(trimmed) {
                    redact_json_value(&mut nested);
                    if let Ok(reencoded) = serde_json::to_string(&nested) {
                        *s = reencoded;
                        return;
                    }
                }
            }
            *s = redact_secrets(s);
        }
        _ => {}
    }
}

/// Redact secrets inside JSON payloads by walking decoded string values and secret-named object keys,
/// avoiding JSON quote-escaping (`\"`, `\\\"`) bypasses; falls back to `redact_secrets` for non-JSON text.
pub fn redact_secrets_json(input: &str) -> String {
    if let Ok(mut val) = serde_json::from_str::<serde_json::Value>(input) {
        redact_json_value(&mut val);
        if let Ok(serialized) = serde_json::to_string(&val) {
            return serialized;
        }
    }
    redact_secrets(input)
}

fn preview_text(text: &str, max_chars: usize) -> String {
    let single_line = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let collapsed = single_line.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return "Запрос".to_string();
    }
    let count = collapsed.chars().count();
    if count <= max_chars {
        collapsed
    } else {
        let mut s: String = collapsed.chars().take(max_chars.saturating_sub(1)).collect();
        s.push('…');
        s
    }
}

fn format_callout_lines(lines: &[String]) -> String {
    lines
        .iter()
        .flat_map(|block| block.lines())
        .map(|line| {
            let trimmed = line.trim_end();
            if trimmed.is_empty() {
                ">".to_string()
            } else {
                format!("> {trimmed}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn format_history_entry(entry: &HistoryTurnEntry) -> String {
    let time_str = entry.timestamp.format("%H:%M:%S").to_string();
    let user_redacted = redact_secrets(entry.user_text.trim());
    let assistant_redacted = redact_secrets(entry.assistant_text.trim());
    let preview = preview_text(&user_redacted, 80);

    let mut out = format!("## {time_str} — {preview}\n\n**Пользователь:** {user_redacted}\n\n");

    let reasoning_clean: Vec<String> = entry
        .reasoning_summaries
        .iter()
        .map(|s| redact_secrets(s.trim()))
        .filter(|s| !s.is_empty())
        .collect();
    if !reasoning_clean.is_empty() {
        out.push_str("> [!note]- Рассуждения\n");
        out.push_str(&format_callout_lines(&reasoning_clean));
        out.push_str("\n\n");
    }

    let tools_clean: Vec<String> = entry
        .tool_calls
        .iter()
        .filter_map(|tc| {
            let name = redact_secrets(tc.name.trim());
            let summary = redact_secrets(tc.summary.trim());
            if name.is_empty() && summary.is_empty() {
                None
            } else if summary.is_empty() {
                Some(format!("- `{name}`"))
            } else {
                Some(format!("- `{name}`: {summary}"))
            }
        })
        .collect();
    if !tools_clean.is_empty() {
        out.push_str("> [!info]- Инструменты\n");
        out.push_str(&format_callout_lines(&tools_clean));
        out.push_str("\n\n");
    }

    out.push_str(&format!("**ENGRAM:** {assistant_redacted}\n\n"));
    out
}

pub fn append_history_entry_sync(vault_path: &Path, entry: &HistoryTurnEntry) -> anyhow::Result<PathBuf> {
    let history_dir = vault_path.join("ENGRAM").join("History");
    fs::create_dir_all(&history_dir)?;

    let date_str = entry.timestamp.format("%Y-%m-%d").to_string();
    let file_path = history_dir.join(format!("{date_str}.md"));
    let needs_header = match fs::metadata(&file_path) {
        Ok(meta) => meta.len() == 0,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => true,
        Err(err) => return Err(err.into()),
    };

    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&file_path)?;

    if needs_header {
        let header = format!("---\ndate: {date_str}\ntags: [engram/history]\n---\n\n");
        file.write_all(header.as_bytes())?;
    }

    let formatted = format_history_entry(entry);
    file.write_all(formatted.as_bytes())?;
    file.flush()?;
    Ok(file_path)
}

/// Non-blocking asynchronous archiver that serializes completed dialogue turns
/// into `ENGRAM/History/YYYY-MM-DD.md` on a dedicated background task.
#[derive(Clone)]
pub struct HistoryArchiver {
    tx: Option<mpsc::UnboundedSender<HistoryTurnEntry>>,
}

impl HistoryArchiver {
    pub fn new(vault_path: PathBuf) -> Self {
        let (tx, mut rx) = mpsc::unbounded_channel::<HistoryTurnEntry>();
        tokio::spawn(async move {
            while let Some(entry) = rx.recv().await {
                let vp = vault_path.clone();
                let res =
                    tokio::task::spawn_blocking(move || append_history_entry_sync(&vp, &entry))
                        .await;
                match res {
                    Ok(Ok(_)) => {}
                    Ok(Err(err)) => {
                        warn!("Failed to archive dialogue turn to Obsidian history: {err}")
                    }
                    Err(err) => warn!("History archiver task panicked: {err}"),
                }
            }
        });
        Self { tx: Some(tx) }
    }

    pub fn for_config(cfg: &crate::config::MemoryConfig) -> Self {
        if cfg.obsidian_history_enabled {
            Self::new(cfg.obsidian_vault_path.clone())
        } else {
            Self::noop()
        }
    }

    pub fn noop() -> Self {
        Self { tx: None }
    }

    pub fn is_enabled(&self) -> bool {
        self.tx.is_some()
    }

    pub fn record_turn(&self, entry: HistoryTurnEntry) {
        if entry.user_text.trim().is_empty() && entry.assistant_text.trim().is_empty() {
            return;
        }
        if let Some(tx) = &self.tx {
            let _ = tx.send(entry);
        }
    }
}

pub const MAX_VAULT_GRAPH_FILES: usize = 2000;
pub const MAX_VAULT_SCAN_FILE_BYTES: u64 = 1024 * 1024; // 1 MB
pub const MAX_VAULT_NOTE_READ_BYTES: usize = 256 * 1024; // 256 KB

fn default_node_importance() -> f32 {
    0.6
}

fn default_edge_weight() -> f32 {
    0.75
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct MemoryGraphStats {
    pub notes: usize,
    pub links: usize,
    pub tags: usize,
    pub history: usize,
    #[serde(default)]
    pub topics: usize,
    #[serde(default)]
    pub episodes: usize,
    #[serde(default)]
    pub facts: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MemoryGraphNode {
    pub id: String,
    pub path: String,
    pub title: String,
    pub group: String,
    pub tags: Vec<String>,
    pub updated_at: Option<String>,
    pub size_bytes: u64,
    pub unresolved: bool,
    pub degree: usize,
    #[serde(default = "default_node_importance")]
    pub importance: f32,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub superseded: bool,
    #[serde(default)]
    pub mention_count: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MemoryGraphEdge {
    pub source: String,
    pub target: String,
    pub kind: String,
    #[serde(default = "default_edge_weight")]
    pub weight: f32,
    #[serde(default)]
    pub relation: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MemoryGraphResponse {
    pub ok: bool,
    pub vault_path: String,
    pub stats: MemoryGraphStats,
    pub nodes: Vec<MemoryGraphNode>,
    pub edges: Vec<MemoryGraphEdge>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MemoryNoteResponse {
    pub ok: bool,
    pub path: String,
    pub title: String,
    pub group: String,
    pub tags: Vec<String>,
    pub updated_at: Option<String>,
    pub content: String,
}

#[derive(Debug)]
pub enum NoteReadError {
    InvalidPath(String),
    NotFound,
    Io(std::io::Error),
}

impl std::fmt::Display for NoteReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidPath(msg) => write!(f, "invalid path: {msg}"),
            Self::NotFound => write!(f, "note not found"),
            Self::Io(err) => write!(f, "io error: {err}"),
        }
    }
}

impl std::error::Error for NoteReadError {}

pub fn classify_note_group(rel_path: &str) -> &'static str {
    if rel_path == "ENGRAM/Profile.md" {
        "profile"
    } else if rel_path.starts_with("ENGRAM/Memory/") {
        "memory"
    } else if rel_path.starts_with("ENGRAM/History/") {
        "history"
    } else {
        "note"
    }
}

fn strip_code_segments(markdown: &str) -> String {
    let mut out = String::with_capacity(markdown.len());
    let mut in_fence = false;
    let mut fence_marker: Option<&str> = None;

    for line in markdown.lines() {
        let trimmed = line.trim_start();
        if let Some(marker) = fence_marker {
            if trimmed.starts_with(marker) {
                in_fence = false;
                fence_marker = None;
            }
            out.push('\n');
            continue;
        }
        if trimmed.starts_with("```") {
            in_fence = true;
            fence_marker = Some("```");
            out.push('\n');
            continue;
        }
        if trimmed.starts_with("~~~") {
            in_fence = true;
            fence_marker = Some("~~~");
            out.push('\n');
            continue;
        }
        if !in_fence {
            // Strip inline `...` code spans on this line.
            let mut in_inline = false;
            for ch in line.chars() {
                if ch == '`' {
                    in_inline = !in_inline;
                    out.push(' ');
                } else if in_inline {
                    out.push(' ');
                } else {
                    out.push(ch);
                }
            }
            out.push('\n');
        }
    }
    out
}

fn split_frontmatter(normalized_md: &str) -> (Option<&str>, &str) {
    let Some(rest) = normalized_md.strip_prefix("---\n") else {
        return (None, normalized_md);
    };
    if let Some(idx) = rest.find("\n---\n") {
        let fm = &rest[..idx];
        let body = &rest[idx + 5..];
        (Some(fm), body)
    } else if let Some(fm) = rest.strip_suffix("\n---") {
        (Some(fm), "")
    } else {
        (None, normalized_md)
    }
}

fn clean_yaml_scalar(raw: &str) -> String {
    let trimmed = raw.trim();
    if (trimmed.starts_with('"') && trimmed.ends_with('"') && trimmed.len() >= 2)
        || (trimmed.starts_with('\'') && trimmed.ends_with('\'') && trimmed.len() >= 2)
    {
        trimmed[1..trimmed.len() - 1].trim().to_string()
    } else {
        trimmed.to_string()
    }
}

fn push_unique_tag(tags: &mut Vec<String>, raw: &str) {
    let cleaned = clean_yaml_scalar(raw);
    let tag = cleaned.trim_start_matches('#').trim();
    if tag.is_empty() || tag.chars().all(|c| c.is_ascii_digit()) {
        return;
    }
    if !tags.iter().any(|existing| existing == tag) {
        tags.push(tag.to_string());
    }
}

fn parse_frontmatter_meta(fm: &str) -> (Option<String>, Vec<String>) {
    let mut title: Option<String> = None;
    let mut tags: Vec<String> = Vec::new();
    let mut in_tags_list = false;

    for line in fm.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }

        if in_tags_list {
            if let Some(item) = trimmed.strip_prefix('-') {
                let val = item.trim();
                if !val.is_empty() {
                    push_unique_tag(&mut tags, val);
                }
                continue;
            }
            if line.starts_with(' ') || line.starts_with('\t') {
                continue;
            }
            in_tags_list = false;
        }

        if let Some((key, val)) = line.split_once(':') {
            let key_clean = key.trim();
            let val_clean = val.trim();
            if key_clean == "title" {
                let parsed = clean_yaml_scalar(val_clean);
                if !parsed.is_empty() {
                    title = Some(parsed);
                }
            } else if key_clean == "tags" {
                if val_clean.is_empty() {
                    in_tags_list = true;
                } else if val_clean.starts_with('[') && val_clean.ends_with(']') {
                    let inner = &val_clean[1..val_clean.len() - 1];
                    for part in inner.split(',') {
                        push_unique_tag(&mut tags, part);
                    }
                } else {
                    for part in val_clean.split(',') {
                        push_unique_tag(&mut tags, part);
                    }
                }
            }
        }
    }

    (title, tags)
}

struct ParsedMarkdownMeta {
    title: String,
    tags: Vec<String>,
    wikilinks: Vec<String>,
}

fn parse_markdown_meta(raw: &str, fallback_title: &str) -> ParsedMarkdownMeta {
    static TAG_RE: OnceLock<Regex> = OnceLock::new();
    static WIKILINK_RE: OnceLock<Regex> = OnceLock::new();

    let tag_re = TAG_RE.get_or_init(|| {
        Regex::new(r"(?:^|[\s(\[])#([A-Za-zА-Яа-яЁё0-9_][A-Za-zА-Яа-яЁё0-9_/\-]*)")
            .expect("valid tag regex")
    });
    let wikilink_re = WIKILINK_RE
        .get_or_init(|| Regex::new(r"(!?)\[\[([^\[\]\n]+)\]\]").expect("valid wikilink regex"));

    let normalized = raw.replace("\r\n", "\n");
    let (fm_opt, body) = split_frontmatter(&normalized);
    let (fm_title, mut tags) = fm_opt.map(parse_frontmatter_meta).unwrap_or((None, Vec::new()));

    let stripped_body = strip_code_segments(body);

    let mut heading_title: Option<String> = None;
    for line in stripped_body.lines() {
        let trimmed = line.trim();
        if let Some(h1) = trimmed.strip_prefix("# ") {
            let h1_clean = h1.trim();
            if !h1_clean.is_empty() {
                heading_title = Some(h1_clean.to_string());
                break;
            }
        }
    }

    for cap in tag_re.captures_iter(&stripped_body) {
        if let Some(m) = cap.get(1) {
            push_unique_tag(&mut tags, m.as_str());
        }
    }

    let mut wikilinks = Vec::new();
    for cap in wikilink_re.captures_iter(&stripped_body) {
        let is_embed = cap.get(1).map(|m| m.as_str() == "!").unwrap_or(false);
        if is_embed {
            continue;
        }
        let inner = cap.get(2).map(|m| m.as_str()).unwrap_or("");
        let target_no_alias = inner.split('|').next().unwrap_or("").trim();
        let target_no_section = target_no_alias.split('#').next().unwrap_or("").trim();
        let normalized_target = target_no_section
            .replace('\\', "/")
            .trim_start_matches("./")
            .trim_start_matches('/')
            .trim()
            .to_string();
        let clean_target = normalized_target
            .strip_suffix(".md")
            .or_else(|| normalized_target.strip_suffix(".MD"))
            .unwrap_or(&normalized_target)
            .trim()
            .to_string();
        if !clean_target.is_empty() {
            wikilinks.push(clean_target);
        }
    }

    let title = fm_title
        .or(heading_title)
        .unwrap_or_else(|| fallback_title.to_string());

    ParsedMarkdownMeta {
        title,
        tags,
        wikilinks,
    }
}

fn try_push_vault_file(
    canonical_file: PathBuf,
    meta: fs::Metadata,
    canonical_vault: &Path,
    seen_files: &mut HashSet<PathBuf>,
    seen_rel_paths: &mut HashSet<String>,
    out: &mut Vec<(String, PathBuf, u64, Option<String>)>,
) {
    if meta.len() > MAX_VAULT_SCAN_FILE_BYTES {
        return;
    }
    if !canonical_file.starts_with(canonical_vault) {
        return;
    }
    let Ok(rel) = canonical_file.strip_prefix(canonical_vault) else {
        return;
    };
    let rel_str = rel.to_string_lossy().replace('\\', "/");
    if !seen_files.insert(canonical_file.clone()) || !seen_rel_paths.insert(rel_str.clone()) {
        return;
    }
    let updated_at = meta
        .modified()
        .ok()
        .map(|t| DateTime::<Utc>::from(t).to_rfc3339());
    out.push((rel_str, canonical_file, meta.len(), updated_at));
}

fn collect_vault_markdown_files(
    dir: &Path,
    canonical_vault: &Path,
    visited_dirs: &mut HashSet<PathBuf>,
    seen_files: &mut HashSet<PathBuf>,
    seen_rel_paths: &mut HashSet<String>,
    out: &mut Vec<(String, PathBuf, u64, Option<String>)>,
) {
    if out.len() >= MAX_VAULT_GRAPH_FILES {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut sorted_entries: Vec<fs::DirEntry> = entries.filter_map(Result::ok).collect();
    sorted_entries.sort_by_key(|e| e.file_name());

    for entry in sorted_entries {
        if out.len() >= MAX_VAULT_GRAPH_FILES {
            break;
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.starts_with('.') {
            continue;
        }
        let path = entry.path();
        let Ok(ft) = entry.file_type() else {
            continue;
        };

        if ft.is_symlink() {
            let Ok(canonical) = fs::canonicalize(&path) else {
                continue;
            };
            if !canonical.starts_with(canonical_vault) {
                continue;
            }
            if canonical.is_dir() {
                if visited_dirs.insert(canonical.clone()) {
                    collect_vault_markdown_files(
                        &canonical,
                        canonical_vault,
                        visited_dirs,
                        seen_files,
                        seen_rel_paths,
                        out,
                    );
                }
                continue;
            }
            if !canonical.is_file() {
                continue;
            }
            if path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.eq_ignore_ascii_case("md"))
                != Some(true)
            {
                continue;
            }
            if let Ok(meta) = fs::metadata(&canonical) {
                try_push_vault_file(
                    canonical,
                    meta,
                    canonical_vault,
                    seen_files,
                    seen_rel_paths,
                    out,
                );
            }
            continue;
        }

        if ft.is_dir() {
            let Ok(canonical_dir) = fs::canonicalize(&path) else {
                continue;
            };
            if canonical_dir.starts_with(canonical_vault) && visited_dirs.insert(canonical_dir.clone()) {
                collect_vault_markdown_files(
                    &canonical_dir,
                    canonical_vault,
                    visited_dirs,
                    seen_files,
                    seen_rel_paths,
                    out,
                );
            }
        } else if ft.is_file() {
            if path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.eq_ignore_ascii_case("md"))
                != Some(true)
            {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            let Ok(canonical_file) = fs::canonicalize(&path) else {
                continue;
            };
            try_push_vault_file(
                canonical_file,
                meta,
                canonical_vault,
                seen_files,
                seen_rel_paths,
                out,
            );
        }
    }
}

/// Scans `vault_path` recursively and builds the Obsidian knowledge graph.
pub fn build_vault_graph(vault_path: &Path) -> anyhow::Result<MemoryGraphResponse> {
    let vault_str = vault_path.to_string_lossy().to_string();
    let Ok(canonical_vault) = fs::canonicalize(vault_path) else {
        return Ok(MemoryGraphResponse {
            ok: true,
            vault_path: vault_str,
            stats: MemoryGraphStats::default(),
            nodes: Vec::new(),
            edges: Vec::new(),
        });
    };

    let mut files = Vec::new();
    let mut visited_dirs = HashSet::new();
    visited_dirs.insert(canonical_vault.clone());
    let mut seen_files = HashSet::new();
    let mut seen_rel_paths = HashSet::new();
    collect_vault_markdown_files(
        &canonical_vault,
        &canonical_vault,
        &mut visited_dirs,
        &mut seen_files,
        &mut seen_rel_paths,
        &mut files,
    );

    struct NoteRecord {
        node: MemoryGraphNode,
        wikilinks: Vec<String>,
    }

    let mut records: Vec<NoteRecord> = Vec::with_capacity(files.len());
    let mut exact_ids: HashMap<String, String> = HashMap::new();
    let mut lower_ids: HashMap<String, String> = HashMap::new();
    let mut lower_basenames: HashMap<String, String> = HashMap::new();
    let mut all_tags: BTreeSet<String> = BTreeSet::new();

    for (rel_path, abs_path, size_bytes, updated_at) in files {
        let Ok(raw) = fs::read_to_string(&abs_path) else {
            continue;
        };
        let id = rel_path
            .strip_suffix(".md")
            .or_else(|| rel_path.strip_suffix(".MD"))
            .unwrap_or(&rel_path)
            .to_string();
        let basename = id.rsplit('/').next().unwrap_or(&id);
        let parsed = parse_markdown_meta(&raw, basename);
        let group = classify_note_group(&rel_path).to_string();

        for t in &parsed.tags {
            all_tags.insert(t.clone());
        }

        exact_ids.insert(id.clone(), id.clone());
        lower_ids.entry(id.to_lowercase()).or_insert_with(|| id.clone());
        lower_basenames
            .entry(basename.to_lowercase())
            .or_insert_with(|| id.clone());

        records.push(NoteRecord {
            node: MemoryGraphNode {
                id,
                path: rel_path,
                title: parsed.title,
                group,
                tags: parsed.tags,
                updated_at,
                size_bytes,
                unresolved: false,
                degree: 0,
                importance: 0.65,
                summary: String::new(),
                superseded: false,
                mention_count: 1,
            },
            wikilinks: parsed.wikilinks,
        });
    }

    let mut edge_set: HashSet<(String, String)> = HashSet::new();
    let mut edges: Vec<MemoryGraphEdge> = Vec::new();
    let mut unresolved_nodes: BTreeMap<String, MemoryGraphNode> = BTreeMap::new();
    let mut unresolved_lower: HashMap<String, String> = HashMap::new();

    for rec in &records {
        let source_id = &rec.node.id;
        for target_raw in &rec.wikilinks {
            let target_lower = target_raw.to_lowercase();
            let resolved_id = exact_ids
                .get(target_raw)
                .or_else(|| lower_ids.get(&target_lower))
                .or_else(|| {
                    let base = target_raw.rsplit('/').next().unwrap_or(target_raw);
                    lower_basenames.get(&base.to_lowercase())
                })
                .cloned();

            let target_id = if let Some(existing_id) = resolved_id {
                existing_id
            } else if let Some(existing_unresolved) = unresolved_lower.get(&target_lower) {
                existing_unresolved.clone()
            } else {
                let unresolved_id = target_raw.clone();
                let title = unresolved_id
                    .rsplit('/')
                    .next()
                    .unwrap_or(&unresolved_id)
                    .to_string();
                unresolved_lower.insert(target_lower, unresolved_id.clone());
                unresolved_nodes.insert(
                    unresolved_id.clone(),
                    MemoryGraphNode {
                        id: unresolved_id.clone(),
                        path: format!("{unresolved_id}.md"),
                        title,
                        group: "unresolved".to_string(),
                        tags: Vec::new(),
                        updated_at: None,
                        size_bytes: 0,
                        unresolved: true,
                        degree: 0,
                        importance: 0.3,
                        summary: String::new(),
                        superseded: false,
                        mention_count: 0,
                    },
                );
                unresolved_id
            };

            if source_id == &target_id {
                continue;
            }
            if edge_set.insert((source_id.clone(), target_id.clone())) {
                edges.push(MemoryGraphEdge {
                    source: source_id.clone(),
                    target: target_id,
                    kind: "wikilink".to_string(),
                    weight: 0.75,
                    relation: String::new(),
                });
            }
        }
    }

    let mut degrees: HashMap<String, usize> = HashMap::new();
    for edge in &edges {
        *degrees.entry(edge.source.clone()).or_insert(0) += 1;
        *degrees.entry(edge.target.clone()).or_insert(0) += 1;
    }

    let notes_count = records.len();
    let history_count = records
        .iter()
        .filter(|r| r.node.group == "history")
        .count();

    let mut nodes: Vec<MemoryGraphNode> = records.into_iter().map(|r| r.node).collect();
    nodes.extend(unresolved_nodes.into_values());
    for node in &mut nodes {
        node.degree = degrees.get(&node.id).copied().unwrap_or(0);
    }

    Ok(MemoryGraphResponse {
        ok: true,
        vault_path: vault_str,
        stats: MemoryGraphStats {
            notes: notes_count,
            links: edges.len(),
            tags: all_tags.len(),
            history: history_count,
            topics: 0,
            episodes: 0,
            facts: notes_count.saturating_sub(history_count),
        },
        nodes,
        edges,
    })
}

fn validate_vault_rel_path(rel_path: &str) -> Result<PathBuf, NoteReadError> {
    if rel_path.is_empty() || rel_path.contains('\0') {
        return Err(NoteReadError::InvalidPath("empty or null byte".to_string()));
    }
    if rel_path.starts_with('/') || rel_path.starts_with('\\') || rel_path.contains('\\') {
        return Err(NoteReadError::InvalidPath(
            "absolute or backslash path is not allowed".to_string(),
        ));
    }

    let candidate = Path::new(rel_path);
    let mut clean = PathBuf::new();
    for comp in candidate.components() {
        match comp {
            Component::Normal(part) => {
                let s = part.to_string_lossy();
                if s.is_empty() || s.starts_with('.') {
                    return Err(NoteReadError::InvalidPath(
                        "hidden files and directories are not allowed".to_string(),
                    ));
                }
                clean.push(part);
            }
            Component::ParentDir | Component::RootDir | Component::Prefix(_) | Component::CurDir => {
                return Err(NoteReadError::InvalidPath(
                    "path traversal or non-relative component is not allowed".to_string(),
                ));
            }
        }
    }

    if clean.as_os_str().is_empty() {
        return Err(NoteReadError::InvalidPath("empty path".to_string()));
    }
    if clean
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("md"))
        != Some(true)
    {
        return Err(NoteReadError::InvalidPath(
            "only .md files are allowed".to_string(),
        ));
    }

    Ok(clean)
}

pub fn truncate_utf8_safe(input: &str, max_bytes: usize) -> String {
    if input.len() <= max_bytes {
        return input.to_string();
    }
    let suffix = "\n\n... [обрезано]";
    let limit = max_bytes.saturating_sub(suffix.len());
    let mut end = limit.min(input.len());
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = input[..end].to_string();
    out.push_str(suffix);
    out
}

pub const TOOL_ARGS_MAX_BYTES: usize = 8 * 1024;
pub const TOOL_RESULT_HEAD_BYTES: usize = 12 * 1024;
pub const TOOL_RESULT_TAIL_BYTES: usize = 4 * 1024;
pub const HEAD_TAIL_TRUNCATED_SEP: &str = "\n…[truncated]…\n";

/// UTF-8-safe byte cap for persisted tool arguments/errors (`output.len() <= max_bytes`).
pub fn truncate_utf8_cap(input: &str, max_bytes: usize) -> String {
    if input.len() <= max_bytes {
        return input.to_string();
    }
    const SUFFIX: &str = "…[truncated]";
    if max_bytes <= SUFFIX.len() {
        let mut end = max_bytes.min(input.len());
        while end > 0 && !input.is_char_boundary(end) {
            end -= 1;
        }
        return input[..end].to_string();
    }
    let mut end = (max_bytes - SUFFIX.len()).min(input.len());
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end + SUFFIX.len());
    out.push_str(&input[..end]);
    out.push_str(SUFFIX);
    out
}

/// UTF-8-safe head+tail truncation preserving prefix and trailing context (e.g., exit codes).
/// Guarantees `output.len() <= head_bytes + tail_bytes`.
pub fn truncate_head_tail_utf8(input: &str, head_bytes: usize, tail_bytes: usize) -> String {
    let max_total = head_bytes.saturating_add(tail_bytes);
    if input.len() <= max_total {
        return input.to_string();
    }
    if max_total <= HEAD_TAIL_TRUNCATED_SEP.len() {
        let mut end = max_total.min(input.len());
        while end > 0 && !input.is_char_boundary(end) {
            end -= 1;
        }
        return input[..end].to_string();
    }
    let usable = max_total - HEAD_TAIL_TRUNCATED_SEP.len();
    let eff_tail = tail_bytes.min(usable);
    let eff_head = usable - eff_tail;

    let mut head_end = eff_head.min(input.len());
    while head_end > 0 && !input.is_char_boundary(head_end) {
        head_end -= 1;
    }
    let mut tail_start = input.len().saturating_sub(eff_tail).max(head_end);
    while tail_start < input.len() && !input.is_char_boundary(tail_start) {
        tail_start += 1;
    }

    let mut out = String::with_capacity(
        head_end + HEAD_TAIL_TRUNCATED_SEP.len() + (input.len() - tail_start),
    );
    out.push_str(&input[..head_end]);
    out.push_str(HEAD_TAIL_TRUNCATED_SEP);
    out.push_str(&input[tail_start..]);
    out
}

/// Reads a single markdown note from `vault_path` with strict path traversal & symlink-escape protection.
pub fn read_vault_note(vault_path: &Path, rel_path: &str) -> Result<MemoryNoteResponse, NoteReadError> {
    let clean_rel = validate_vault_rel_path(rel_path)?;
    let canonical_vault = fs::canonicalize(vault_path).map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            NoteReadError::NotFound
        } else {
            NoteReadError::Io(err)
        }
    })?;

    let target = canonical_vault.join(&clean_rel);
    let canonical_target = fs::canonicalize(&target).map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            NoteReadError::NotFound
        } else {
            NoteReadError::Io(err)
        }
    })?;

    if !canonical_target.starts_with(&canonical_vault) {
        return Err(NoteReadError::InvalidPath(
            "symlink escapes vault directory".to_string(),
        ));
    }

    let meta = fs::metadata(&canonical_target).map_err(NoteReadError::Io)?;
    if !meta.is_file() {
        return Err(NoteReadError::NotFound);
    }

    let file = fs::File::open(&canonical_target).map_err(NoteReadError::Io)?;
    let mut buf = Vec::new();
    file.take((MAX_VAULT_NOTE_READ_BYTES + 64) as u64)
        .read_to_end(&mut buf)
        .map_err(NoteReadError::Io)?;

    let raw = String::from_utf8_lossy(&buf).into_owned();
    let redacted = redact_secrets(&raw);
    let content = truncate_utf8_safe(&redacted, MAX_VAULT_NOTE_READ_BYTES);

    let norm_rel = clean_rel.to_string_lossy().replace('\\', "/");
    let fallback_title = norm_rel
        .rsplit('/')
        .next()
        .unwrap_or(&norm_rel)
        .strip_suffix(".md")
        .unwrap_or(&norm_rel);
    let parsed = parse_markdown_meta(&content, fallback_title);
    let updated_at = meta
        .modified()
        .ok()
        .map(|t| DateTime::<Utc>::from(t).to_rfc3339());

    Ok(MemoryNoteResponse {
        ok: true,
        path: norm_rel.clone(),
        title: parsed.title,
        group: classify_note_group(&norm_rel).to_string(),
        tags: parsed.tags,
        updated_at,
        content,
    })
}

pub fn demo_memory_graph() -> MemoryGraphResponse {
    crate::qdrant_memory::demo_semantic_memory_graph()
}

pub fn demo_memory_note(rel_path: &str) -> Result<MemoryNoteResponse, NoteReadError> {
    crate::qdrant_memory::demo_semantic_memory_note(rel_path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_secrets_masks_dashscope_and_opencode_keys() {
        let sample = "DASHSCOPE_API_KEY=ds-secret123 OPENCODE_API_KEY=oc-secret456 \
            OPENCODE_PASSWORD=pw7890 OPENCODE_SERVER_PASSWORD=spw9999 \
            OPENCODE_PROVIDER_API_KEY=provkey1234 BARK_DEVICE_KEY=bark9876 \
            STATION_ESPHOME_NOISE_PSK=pskBase64== REALTIME_API_KEY=rt-key555 \
            QDRANT_API_KEY=qdrant-secret-99 T3_BRIDGE_TOKEN=t3-bridge-77 \
            CUSTOM_SERVICE_API_KEY=cust-key-11 WEBHOOK_SECRET=hook-sec-22 \
            max_tokens=100 \
            https://alice:hunter2@proxy.local:8443/api http://bot:s3cr3t@10.0.0.5/hook \
            https://safe.example:8080/path/user@domain";
        let redacted = redact_secrets(sample);
        for leaked in [
            "ds-secret123",
            "oc-secret456",
            "pw7890",
            "spw9999",
            "provkey1234",
            "bark9876",
            "pskBase64==",
            "rt-key555",
            "qdrant-secret-99",
            "t3-bridge-77",
            "cust-key-11",
            "hook-sec-22",
            "alice",
            "hunter2",
            "bot",
            "s3cr3t",
        ] {
            assert!(!redacted.contains(leaked), "secret leaked in {redacted}");
        }
        assert!(
            redacted.contains("max_tokens=100"),
            "non-secret max_tokens should remain intact: {redacted}"
        );
        assert!(
            redacted.contains("https://[REDACTED]:[REDACTED]@proxy.local:8443/api"),
            "got: {redacted}"
        );
        assert!(
            redacted.contains("https://safe.example:8080/path/user@domain"),
            "non-credential URL should remain intact: {redacted}"
        );
    }

    #[test]
    fn truncate_head_tail_and_cap_preserve_utf8_and_bounds() {
        let short = "Привет, мир!";
        assert_eq!(truncate_head_tail_utf8(short, 12 * 1024, 4 * 1024), short);
        assert_eq!(truncate_utf8_cap(short, 8 * 1024), short);

        let cyrillic = format!("НАЧАЛО-{}КОНЕЦ: exit=1", "Ж".repeat(20_000));
        let clipped = truncate_head_tail_utf8(&cyrillic, TOOL_RESULT_HEAD_BYTES, TOOL_RESULT_TAIL_BYTES);
        assert!(clipped.len() <= TOOL_RESULT_HEAD_BYTES + TOOL_RESULT_TAIL_BYTES);
        assert!(clipped.starts_with("НАЧАЛО-"));
        assert!(clipped.contains(HEAD_TAIL_TRUNCATED_SEP));
        assert!(clipped.ends_with("КОНЕЦ: exit=1"));

        let args = format!("{{\"q\":\"{}\"}}", "я".repeat(10_000));
        let capped = truncate_utf8_cap(&args, TOOL_ARGS_MAX_BYTES);
        assert!(capped.len() <= TOOL_ARGS_MAX_BYTES);
        assert!(capped.ends_with("…[truncated]"));
    }
}
