use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Utc};
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::sync::Mutex;
use tracing::{info, warn};

use crate::config::atomic_write_file;

/// Embedded default `MAIN.md` used as a compile-time fallback if `MAIN.md` is missing or empty.
pub const DEFAULT_MAIN_SKILL_MD: &str = include_str!("../../../core/skills/MAIN.md");

/// Maximum allowed size for a skill markdown file (256 KB).
pub const MAX_SKILL_FILE_BYTES: usize = 262_144;

/// Maximum allowed length for a skill slug.
pub const MAX_SKILL_SLUG_LEN: usize = 64;

#[derive(Debug, Error)]
pub enum SkillsError {
    #[error("invalid path: {0}")]
    InvalidPath(String),
    #[error("invalid slug: {0}")]
    InvalidSlug(String),
    #[error("forbidden: {0}")]
    Forbidden(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("already exists: {0}")]
    Conflict(String),
    #[error("payload too large: {0}")]
    PayloadTooLarge(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("internal error: {0}")]
    Other(String),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SkillLinkKind {
    MarkdownLink,
    Mention,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SkillLink {
    pub raw: String,
    pub kind: SkillLinkKind,
    pub label: String,
    pub slug: String,
    pub target_path: String,
    pub exists: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MainSkillSummary {
    pub path: String,
    pub exists: bool,
    pub using_fallback: bool,
    pub size: u64,
    pub updated_at: Option<String>,
    pub links: Vec<SkillLink>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SiblingSkillSummary {
    pub slug: String,
    pub name: String,
    pub description: String,
    pub path: String,
    pub size: u64,
    pub updated_at: Option<String>,
    pub frontmatter_valid: bool,
    pub frontmatter_warnings: Vec<String>,
    pub extra_files: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenCodeReloadStatus {
    pub fsm_state: String,
    pub is_busy: bool,
    pub realtime_active: bool,
    pub active_background_tasks: usize,
    pub last_reload_at: Option<String>,
    pub reload_recommended: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillsTreeResponse {
    pub skills_dir: String,
    pub main_skill: MainSkillSummary,
    pub skills: Vec<SiblingSkillSummary>,
    pub reload_recommended: bool,
    pub opencode_status: OpenCodeReloadStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillFileResponse {
    pub path: String,
    pub content: String,
    pub size: u64,
    pub updated_at: Option<String>,
    pub is_main: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frontmatter_valid: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frontmatter_warnings: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub links: Option<Vec<SkillLink>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WriteSkillFileRequest {
    pub path: String,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WriteSkillFileResponse {
    pub ok: bool,
    pub path: String,
    pub size: u64,
    pub updated_at: Option<String>,
    pub is_main: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frontmatter_valid: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frontmatter_warnings: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub links: Option<Vec<SkillLink>>,
    pub reload_recommended: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateSkillRequest {
    pub slug: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub content: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateSkillResponse {
    pub ok: bool,
    pub skill: SiblingSkillSummary,
    pub reload_recommended: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeleteSkillFileResponse {
    pub ok: bool,
    pub deleted: String,
    pub reload_recommended: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoadedOpenCodeSkill {
    pub name: String,
    pub description: String,
    pub path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenCodeReloadResponse {
    pub ok: bool,
    pub skills_verified: bool,
    pub duration_ms: u64,
    pub loaded_skills: Vec<LoadedOpenCodeSkill>,
    pub warnings: Vec<String>,
    pub thread_reset: bool,
    pub realtime_reset: bool,
    pub reloaded_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Manifest recording SHA-256 digests of the last bundled skill files written to `skills_dir`.
const BUNDLED_HASHES_FILE: &str = ".bundled-hashes.json";

/// Pre-migration SHA-256 digests of bundled skill files (before `playwright-cli` -> `agent-browser`)
/// so existing unmodified `./data/skills` volumes auto-upgrade even without a prior manifest.
const LEGACY_PRE_MIGRATION_SKILL_HASHES: &[(&str, &str)] = &[
    (
        "MAIN.md",
        "480012a6583760ab8afe83dcd383b25975aeaddf514c9acbde0b7a75e8e4bda6",
    ),
    (
        "browser-cast/SKILL.md",
        "903ae2c140369acd4c4105792becdd98224aa0202e6ad218bdf6a7a362fd4d75",
    ),
    (
        "browser-workflow/SKILL.md",
        "e94a6d67797190c6cdeee58a07817158f8fa2b60a4048a075b96859fad8bc2d6",
    ),
    (
        "messengers/SKILL.md",
        "4e3ec1d60e662ab28fd7734fe73188ad31a6b2d6272e45a11faad338c010cb0d",
    ),
    (
        "music-discovery/SKILL.md",
        "ecd3ec77d7d3d149af6bb20b44410ec2d9fe2f24c257baaf27c33015f96efc95",
    ),
];

/// Retired bundled skills removed only if unmodified on disk.
const REMOVED_BUNDLED_SKILL_HASHES: &[(&str, &str)] = &[(
    "playwright-cli/SKILL.md",
    "c8b6774c19bcc267daaa4f2201bf4811732692409be98f0a3fe115664bcc8360",
)];

#[derive(Debug, Default, Clone)]
pub struct SeedReport {
    pub seeded_files: Vec<String>,
    pub upgraded_files: Vec<String>,
    pub removed_legacy_files: Vec<String>,
    pub skipped_existing: usize,
}

#[derive(Debug, Clone)]
pub struct FrontmatterValidation {
    pub name: Option<String>,
    pub description: Option<String>,
    pub valid: bool,
    pub warnings: Vec<String>,
}

/// Validates a relative markdown path inside the skills directory.
/// Rejects empty paths, absolute paths, `..` / `.` traversal, backslashes, null bytes, and non-`.md` files.
pub fn validate_skill_rel_path(raw: &str) -> Result<PathBuf, SkillsError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(SkillsError::InvalidPath("path must not be empty".to_string()));
    }
    if trimmed.contains('\0') {
        return Err(SkillsError::InvalidPath(
            "path must not contain null bytes".to_string(),
        ));
    }
    if trimmed.contains('\\') {
        return Err(SkillsError::InvalidPath(
            "path must not contain backslashes".to_string(),
        ));
    }
    if trimmed.starts_with('/') {
        return Err(SkillsError::InvalidPath(
            "absolute paths are not allowed".to_string(),
        ));
    }

    let candidate = Path::new(trimmed);
    let mut clean = PathBuf::new();
    for comp in candidate.components() {
        match comp {
            Component::Normal(seg) => {
                let s = seg.to_string_lossy();
                if s.is_empty() {
                    return Err(SkillsError::InvalidPath("empty path segment".to_string()));
                }
                clean.push(seg);
            }
            Component::CurDir => {
                return Err(SkillsError::InvalidPath(
                    "'.' path segments are not allowed".to_string(),
                ));
            }
            Component::ParentDir => {
                return Err(SkillsError::InvalidPath(
                    "path traversal ('..') is not allowed".to_string(),
                ));
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(SkillsError::InvalidPath(
                    "absolute paths are not allowed".to_string(),
                ));
            }
        }
    }

    if clean.as_os_str().is_empty() {
        return Err(SkillsError::InvalidPath("path must not be empty".to_string()));
    }
    let ext_ok = clean
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("md"));
    if !ext_ok {
        return Err(SkillsError::InvalidPath(
            "only .md files are supported".to_string(),
        ));
    }

    Ok(clean)
}

/// Validates a skill slug (`^[a-z0-9][a-z0-9_-]*$`, max 64 chars).
pub fn validate_skill_slug(slug: &str) -> Result<String, SkillsError> {
    let trimmed = slug.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_SKILL_SLUG_LEN {
        return Err(SkillsError::InvalidSlug(format!(
            "slug must be 1..={MAX_SKILL_SLUG_LEN} characters"
        )));
    }
    let mut chars = trimmed.chars();
    let first = chars.next().unwrap();
    if !first.is_ascii_lowercase() && !first.is_ascii_digit() {
        return Err(SkillsError::InvalidSlug(
            "slug must start with a lowercase ASCII letter or digit".to_string(),
        ));
    }
    if !chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-') {
        return Err(SkillsError::InvalidSlug(
            "slug may only contain lowercase ASCII letters, digits, '-' and '_'".to_string(),
        ));
    }
    Ok(trimmed.to_string())
}

/// Resolves an existing path inside `skills_root`, preventing path traversal and symlink escapes.
pub fn resolve_existing_skill_path(
    skills_root: &Path,
    rel_path: &str,
) -> Result<(PathBuf, PathBuf), SkillsError> {
    let clean_rel = validate_skill_rel_path(rel_path)?;
    let canonical_root = fs::canonicalize(skills_root).map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            SkillsError::NotFound("skills directory does not exist".to_string())
        } else {
            SkillsError::Io(err)
        }
    })?;

    let joined = canonical_root.join(&clean_rel);
    let canonical_target = fs::canonicalize(&joined).map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            SkillsError::NotFound(format!("skill file not found: {}", clean_rel.display()))
        } else {
            SkillsError::Io(err)
        }
    })?;

    if !canonical_target.starts_with(&canonical_root) {
        return Err(SkillsError::InvalidPath(
            "symlink escapes skills directory".to_string(),
        ));
    }

    Ok((clean_rel, canonical_target))
}

/// Resolves a writable target path inside `skills_root` even if the file or parent directories do not exist yet.
/// Checks every existing component with `symlink_metadata` and canonicalizes the deepest existing ancestor.
pub fn resolve_writable_skill_path(
    skills_root: &Path,
    rel_path: &str,
) -> Result<(PathBuf, PathBuf), SkillsError> {
    let clean_rel = validate_skill_rel_path(rel_path)?;
    fs::create_dir_all(skills_root)?;
    let canonical_root = fs::canonicalize(skills_root)?;

    let mut cur = canonical_root.clone();
    let components: Vec<_> = clean_rel.components().collect();
    let mut deepest_existing = canonical_root.clone();

    for (idx, comp) in components.iter().enumerate() {
        let is_last = idx + 1 == components.len();
        cur.push(comp.as_os_str());
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(SkillsError::InvalidPath(
                        "symlinks are not allowed in skill target path".to_string(),
                    ));
                }
                if !is_last && !meta.is_dir() {
                    return Err(SkillsError::InvalidPath(
                        "parent component is not a directory".to_string(),
                    ));
                }
                if !is_last {
                    deepest_existing = cur.clone();
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                break;
            }
            Err(err) => return Err(SkillsError::Io(err)),
        }
    }

    let canonical_ancestor = fs::canonicalize(&deepest_existing)?;
    if !canonical_ancestor.starts_with(&canonical_root) {
        return Err(SkillsError::InvalidPath(
            "target ancestor escapes skills directory".to_string(),
        ));
    }

    let target = canonical_root.join(&clean_rel);
    Ok((clean_rel, target))
}

/// Formats `SystemTime` as RFC3339 UTC string.
fn format_mtime(meta: &fs::Metadata) -> Option<String> {
    meta.modified().ok().map(|t| {
        let dt: DateTime<Utc> = t.into();
        dt.to_rfc3339()
    })
}

fn system_time_ms(t: SystemTime) -> i64 {
    t.duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn now_unix_ms() -> i64 {
    system_time_ms(SystemTime::now())
}

/// Validates YAML frontmatter in a `SKILL.md` file (`name` and `description` non-empty strings).
pub fn parse_and_validate_frontmatter(content: &str) -> FrontmatterValidation {
    let normalized = content.replace("\r\n", "\n");
    let mut lines = normalized.lines();
    let Some(first) = lines.next() else {
        return FrontmatterValidation {
            name: None,
            description: None,
            valid: false,
            warnings: vec!["SKILL.md is empty; missing YAML frontmatter (`---`)".to_string()],
        };
    };

    if first.trim() != "---" {
        return FrontmatterValidation {
            name: None,
            description: None,
            valid: false,
            warnings: vec![
                "Missing YAML frontmatter at top of SKILL.md (expected `---` delimiter)"
                    .to_string(),
            ],
        };
    }

    let mut fm_lines = Vec::new();
    let mut closed = false;
    for line in lines {
        if line.trim() == "---" {
            closed = true;
            break;
        }
        fm_lines.push(line);
    }

    if !closed {
        return FrontmatterValidation {
            name: None,
            description: None,
            valid: false,
            warnings: vec!["Unclosed YAML frontmatter (missing closing `---`)".to_string()],
        };
    }

    let mut name: Option<String> = None;
    let mut description: Option<String> = None;
    let mut warnings = Vec::new();

    let mut idx = 0;
    while idx < fm_lines.len() {
        let line = fm_lines[idx];
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            idx += 1;
            continue;
        }
        // Only parse top-level keys (not indented)
        if line.starts_with(' ') || line.starts_with('\t') {
            idx += 1;
            continue;
        }
        let Some((raw_key, raw_val)) = line.split_once(':') else {
            warnings.push(format!("Malformed YAML frontmatter line: `{trimmed}`"));
            idx += 1;
            continue;
        };
        let key = raw_key.trim();
        let val_trimmed = raw_val.trim();

        let parsed_val = if val_trimmed == "|" || val_trimmed == ">" || val_trimmed == "|-" || val_trimmed == ">-" {
            let mut block = Vec::new();
            idx += 1;
            while idx < fm_lines.len() {
                let next_line = fm_lines[idx];
                if next_line.starts_with(' ') || next_line.starts_with('\t') || next_line.trim().is_empty() {
                    block.push(next_line.trim());
                    idx += 1;
                } else {
                    break;
                }
            }
            block.join(" ").trim().to_string()
        } else {
            idx += 1;
            unquote_yaml_scalar(val_trimmed)
        };

        match key {
            "name" => name = Some(parsed_val),
            "description" => description = Some(parsed_val),
            _ => {}
        }
    }

    if name.as_deref().map(str::trim).is_none_or(str::is_empty) {
        warnings.push("YAML frontmatter is missing a non-empty `name` field".to_string());
    }
    if description
        .as_deref()
        .map(str::trim)
        .is_none_or(str::is_empty)
    {
        warnings.push("YAML frontmatter is missing a non-empty `description` field".to_string());
    }

    let valid = warnings.is_empty();
    FrontmatterValidation {
        name: name.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()),
        description: description
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty()),
        valid,
        warnings,
    }
}

fn unquote_yaml_scalar(raw: &str) -> String {
    let s = raw.trim();
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        return s[1..s.len() - 1].to_string();
    }
    s.to_string()
}

fn yaml_quote_if_needed(val: &str) -> String {
    let trimmed = val.trim();
    if trimmed.is_empty()
        || trimmed.contains(':')
        || trimmed.contains('#')
        || trimmed.contains('"')
        || trimmed.contains('\'')
        || trimmed.contains('\n')
        || trimmed.starts_with(['-', '[', '{', '*', '&', '!', '%', '@', '`', '>', '|'])
    {
        let escaped = trimmed.replace('\\', "\\\\").replace('"', "\\\"");
        format!("\"{escaped}\"")
    } else {
        trimmed.to_string()
    }
}

/// Parses relative Markdown links (`[label](./slug/SKILL.md)`) and `$slug` mentions from `MAIN.md`
/// and validates whether their target exists on disk inside `skills_dir`.
/// Returns `true` if `rel` refers to `MAIN.md` (case-insensitive for APFS/HFS+ safety).
pub fn is_main_skill_path(rel: &str) -> bool {
    rel.trim().eq_ignore_ascii_case("MAIN.md")
}

/// Strips Markdown fenced code blocks (```` ``` ```` / `~~~`) and inline code spans (`` `...` ``)
/// so example variables or links inside code are not treated as skill mentions or links.
fn strip_markdown_code(content: &str) -> String {
    let mut without_fences = String::with_capacity(content.len());
    let mut active_fence: Option<(char, usize)> = None;

    for line in content.split_inclusive('\n') {
        let trimmed = line.trim_start();
        if let Some((fence_char, fence_len)) = active_fence {
            let count = trimmed.chars().take_while(|&c| c == fence_char).count();
            let rest = trimmed[count * fence_char.len_utf8()..].trim();
            if count >= fence_len && rest.is_empty() {
                active_fence = None;
            }
            without_fences.push('\n');
            continue;
        }

        let first = trimmed.chars().next();
        if let Some(fc) = first.filter(|&c| c == '`' || c == '~') {
            let count = trimmed.chars().take_while(|&c| c == fc).count();
            if count >= 3 {
                let rest = &trimmed[count * fc.len_utf8()..];
                if fc == '~' || !rest.contains('`') {
                    active_fence = Some((fc, count));
                    without_fences.push('\n');
                    continue;
                }
            }
        }

        without_fences.push_str(line);
    }

    let bytes = without_fences.as_bytes();
    let mut out = String::with_capacity(without_fences.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let mut ticks = 0;
            while i + ticks < bytes.len() && bytes[i + ticks] == b'`' {
                ticks += 1;
            }
            let search_start = i + ticks;
            let mut j = search_start;
            let mut found_end = None;
            while j < bytes.len() {
                if bytes[j] == b'`' {
                    let mut end_ticks = 0;
                    while j + end_ticks < bytes.len() && bytes[j + end_ticks] == b'`' {
                        end_ticks += 1;
                    }
                    if end_ticks == ticks {
                        found_end = Some(j + end_ticks);
                        break;
                    }
                    j += end_ticks;
                } else {
                    j += 1;
                }
            }
            if let Some(end_idx) = found_end {
                out.push(' ');
                i = end_idx;
                continue;
            } else {
                for _ in 0..ticks {
                    out.push('`');
                }
                i += ticks;
                continue;
            }
        }
        let ch = without_fences[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

pub fn parse_main_links(content: &str, skills_dir: &Path) -> Vec<SkillLink> {
    static MD_LINK_RE: OnceLock<Regex> = OnceLock::new();
    static MENTION_RE: OnceLock<Regex> = OnceLock::new();

    let md_re = MD_LINK_RE
        .get_or_init(|| Regex::new(r"\[([^\]]+)\]\(([^)\s]+)\)").expect("valid md link regex"));
    let mention_re = MENTION_RE.get_or_init(|| {
        Regex::new(r"(?:^|[^A-Za-z0-9_$/])\$([a-z][a-z0-9_-]*)").expect("valid mention regex")
    });

    let stripped = strip_markdown_code(content);
    let mut links = Vec::new();
    let mut seen: HashSet<(u8, String)> = HashSet::new();

    for cap in md_re.captures_iter(&stripped) {
        let raw = cap.get(0).map(|m| m.as_str()).unwrap_or("");
        let label = cap.get(1).map(|m| m.as_str()).unwrap_or("").trim();
        let target_raw = cap.get(2).map(|m| m.as_str()).unwrap_or("").trim();

        if target_raw.is_empty()
            || target_raw.starts_with('#')
            || target_raw.contains("://")
            || target_raw.starts_with("mailto:")
        {
            continue;
        }

        let normalized = target_raw.strip_prefix("./").unwrap_or(target_raw);
        let slug = normalized
            .split('/')
            .next()
            .unwrap_or("")
            .trim()
            .to_string();
        if slug.is_empty() {
            continue;
        }

        let exists = resolve_existing_skill_path(skills_dir, normalized)
            .map(|(_, p)| p.is_file())
            .unwrap_or(false);

        if seen.insert((0, raw.to_string())) {
            links.push(SkillLink {
                raw: raw.to_string(),
                kind: SkillLinkKind::MarkdownLink,
                label: label.to_string(),
                slug,
                target_path: normalized.to_string(),
                exists,
            });
        }
    }

    for cap in mention_re.captures_iter(&stripped) {
        let Some(slug_match) = cap.get(1) else {
            continue;
        };
        let slug = slug_match.as_str().to_string();
        let raw = format!("${slug}");
        let target_path = format!("{slug}/SKILL.md");
        let exists = resolve_existing_skill_path(skills_dir, &target_path)
            .map(|(_, p)| p.is_file())
            .unwrap_or(false);

        if seen.insert((1, raw.clone())) {
            links.push(SkillLink {
                raw,
                kind: SkillLinkKind::Mention,
                label: slug.clone(),
                slug,
                target_path,
                exists,
            });
        }
    }

    links
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn normalize_rel_key(rel: &Path) -> String {
    rel.components()
        .filter_map(|c| match c {
            Component::Normal(seg) => Some(seg.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn is_unmodified_bundled(
    rel_key: &str,
    disk_hash: &str,
    prev_hashes: &BTreeMap<String, String>,
    legacy_hashes: &[(&str, &str)],
) -> bool {
    if prev_hashes.get(rel_key).is_some_and(|h| h == disk_hash) {
        return true;
    }
    legacy_hashes
        .iter()
        .any(|(path, hash)| *path == rel_key && *hash == disk_hash)
}

fn cleanup_empty_parent_dirs(root: &Path, start_dir: Option<&Path>) {
    let mut cur = start_dir.map(Path::to_path_buf);
    while let Some(dir) = cur {
        if dir == root || !dir.starts_with(root) {
            break;
        }
        let is_empty = fs::read_dir(&dir)
            .map(|mut it| it.next().is_none())
            .unwrap_or(false);
        if is_empty {
            let _ = fs::remove_dir(&dir);
            cur = dir.parent().map(Path::to_path_buf);
        } else {
            break;
        }
    }
}

fn load_bundled_hashes(target_dir: &Path) -> BTreeMap<String, String> {
    let manifest_path = target_dir.join(BUNDLED_HASHES_FILE);
    let raw = match fs::read_to_string(&manifest_path) {
        Ok(s) => s,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return BTreeMap::new(),
        Err(err) => {
            warn!(
                "Failed to read {}: {err}; treating bundled hashes as empty",
                manifest_path.display()
            );
            return BTreeMap::new();
        }
    };
    match serde_json::from_str::<BTreeMap<String, String>>(&raw) {
        Ok(map) => map,
        Err(err) => {
            warn!(
                "Invalid {}: {err}; treating bundled hashes as empty",
                manifest_path.display()
            );
            BTreeMap::new()
        }
    }
}

/// Seeds `target_dir` from the first existing source in `seed_sources` and auto-upgrades
/// unmodified bundled files tracked via `.bundled-hashes.json` (plus pre-migration hashes).
/// User-customized files (hash mismatch) are always preserved untouched.
/// Unmodified retired bundled files (e.g. legacy `playwright-cli/SKILL.md`) are removed.
pub fn seed_skills_dir(seed_sources: &[&Path], target_dir: &Path) -> anyhow::Result<SeedReport> {
    seed_skills_dir_with_legacy(
        seed_sources,
        target_dir,
        LEGACY_PRE_MIGRATION_SKILL_HASHES,
        REMOVED_BUNDLED_SKILL_HASHES,
    )
}

fn seed_skills_dir_with_legacy(
    seed_sources: &[&Path],
    target_dir: &Path,
    legacy_hashes: &[(&str, &str)],
    removed_hashes: &[(&str, &str)],
) -> anyhow::Result<SeedReport> {
    fs::create_dir_all(target_dir)?;
    let mut report = SeedReport::default();
    let prev_hashes = load_bundled_hashes(target_dir);
    let mut next_hashes = BTreeMap::new();
    let mut bundled_keys = HashSet::new();

    let src_root = seed_sources.iter().copied().find(|p| p.is_dir());
    if let Some(src_root) = src_root {
        seed_bundled_dir_recursive(
            src_root,
            src_root,
            target_dir,
            &prev_hashes,
            legacy_hashes,
            &mut next_hashes,
            &mut bundled_keys,
            &mut report,
        )?;
    }

    if !bundled_keys.contains("MAIN.md") {
        let main_bytes = DEFAULT_MAIN_SKILL_MD.as_bytes();
        let main_hash = sha256_hex(main_bytes);
        next_hashes.insert("MAIN.md".to_string(), main_hash.clone());
        bundled_keys.insert("MAIN.md".to_string());
        let main_dst = target_dir.join("MAIN.md");
        match fs::symlink_metadata(&main_dst) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                atomic_write_file(&main_dst, main_bytes)?;
                report.seeded_files.push("MAIN.md".to_string());
            }
            Ok(meta) if meta.is_file() => {
                let dst_hash = sha256_hex(&fs::read(&main_dst)?);
                if dst_hash != main_hash
                    && is_unmodified_bundled("MAIN.md", &dst_hash, &prev_hashes, legacy_hashes)
                {
                    atomic_write_file(&main_dst, main_bytes)?;
                    report.upgraded_files.push("MAIN.md".to_string());
                }
            }
            Ok(_) => {}
            Err(err) => return Err(err.into()),
        }
    }

    let mut handled_removed = HashSet::new();
    for &(rel_key, known_hash) in removed_hashes {
        if bundled_keys.contains(rel_key) {
            continue;
        }
        handled_removed.insert(rel_key.to_string());
        let dst_path = target_dir.join(rel_key);
        if let Ok(meta) = fs::symlink_metadata(&dst_path) {
            if meta.is_file() {
                let dst_hash = sha256_hex(&fs::read(&dst_path)?);
                if dst_hash == known_hash
                    || prev_hashes.get(rel_key).is_some_and(|h| h == &dst_hash)
                {
                    fs::remove_file(&dst_path)?;
                    cleanup_empty_parent_dirs(target_dir, dst_path.parent());
                    report.removed_legacy_files.push(rel_key.to_string());
                }
            }
        }
    }

    if src_root.is_some() {
        for (rel_key, prev_hash) in &prev_hashes {
            if bundled_keys.contains(rel_key)
                || handled_removed.contains(rel_key)
                || is_main_skill_path(rel_key)
            {
                continue;
            }
            let Ok(clean_rel) = validate_skill_rel_path(rel_key) else {
                continue;
            };
            let dst_path = target_dir.join(&clean_rel);
            if let Ok(meta) = fs::symlink_metadata(&dst_path) {
                if meta.is_file() {
                    let dst_hash = sha256_hex(&fs::read(&dst_path)?);
                    if dst_hash == *prev_hash {
                        fs::remove_file(&dst_path)?;
                        cleanup_empty_parent_dirs(target_dir, dst_path.parent());
                        report.removed_legacy_files.push(rel_key.clone());
                    }
                }
            }
        }
    } else {
        for (k, v) in &prev_hashes {
            if !handled_removed.contains(k) {
                next_hashes.entry(k.clone()).or_insert_with(|| v.clone());
            }
        }
    }

    let manifest_path = target_dir.join(BUNDLED_HASHES_FILE);
    if !next_hashes.is_empty() && (next_hashes != prev_hashes || !manifest_path.is_file()) {
        let mut rendered = serde_json::to_string_pretty(&next_hashes)?;
        rendered.push('\n');
        atomic_write_file(&manifest_path, rendered.as_bytes())?;
    }

    Ok(report)
}

#[allow(clippy::too_many_arguments)]
fn seed_bundled_dir_recursive(
    src_root: &Path,
    cur_src: &Path,
    target_root: &Path,
    prev_hashes: &BTreeMap<String, String>,
    legacy_hashes: &[(&str, &str)],
    next_hashes: &mut BTreeMap<String, String>,
    bundled_keys: &mut HashSet<String>,
    report: &mut SeedReport,
) -> anyhow::Result<()> {
    for entry in fs::read_dir(cur_src)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            continue;
        }
        let name = entry.file_name();
        if name.to_string_lossy().starts_with('.') {
            continue;
        }
        let src_path = entry.path();
        let rel = src_path
            .strip_prefix(src_root)
            .map_err(|e| anyhow::anyhow!("strip_prefix failed: {e}"))?;
        let dst_path = target_root.join(rel);

        if file_type.is_dir() {
            fs::create_dir_all(&dst_path)?;
            seed_bundled_dir_recursive(
                src_root,
                &src_path,
                target_root,
                prev_hashes,
                legacy_hashes,
                next_hashes,
                bundled_keys,
                report,
            )?;
        } else if file_type.is_file() {
            let rel_key = normalize_rel_key(rel);
            let src_bytes = fs::read(&src_path)?;
            let src_hash = sha256_hex(&src_bytes);
            bundled_keys.insert(rel_key.clone());
            next_hashes.insert(rel_key.clone(), src_hash.clone());

            match fs::symlink_metadata(&dst_path) {
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    atomic_write_file(&dst_path, &src_bytes)?;
                    report.seeded_files.push(rel_key);
                }
                Ok(meta) if meta.is_file() => {
                    let dst_hash = sha256_hex(&fs::read(&dst_path)?);
                    if dst_hash == src_hash {
                        report.skipped_existing += 1;
                    } else if is_unmodified_bundled(&rel_key, &dst_hash, prev_hashes, legacy_hashes)
                    {
                        atomic_write_file(&dst_path, &src_bytes)?;
                        report.upgraded_files.push(rel_key);
                    } else {
                        report.skipped_existing += 1;
                    }
                }
                Ok(_) => {
                    report.skipped_existing += 1;
                }
                Err(err) => return Err(err.into()),
            }
        }
    }
    Ok(())
}

fn seed_dir_recursive(
    src_root: &Path,
    cur_src: &Path,
    target_root: &Path,
    report: &mut SeedReport,
) -> anyhow::Result<()> {
    for entry in fs::read_dir(cur_src)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            continue;
        }
        let src_path = entry.path();
        let rel = src_path
            .strip_prefix(src_root)
            .map_err(|e| anyhow::anyhow!("strip_prefix failed: {e}"))?;
        let dst_path = target_root.join(rel);

        if file_type.is_dir() {
            fs::create_dir_all(&dst_path)?;
            seed_dir_recursive(src_root, &src_path, target_root, report)?;
        } else if file_type.is_file() {
            if dst_path.exists() {
                report.skipped_existing += 1;
            } else {
                let bytes = fs::read(&src_path)?;
                atomic_write_file(&dst_path, &bytes)?;
                report.seeded_files.push(rel.to_string_lossy().to_string());
            }
        }
    }
    Ok(())
}

#[derive(Debug, Default, Clone)]
pub struct LegacyMigrationReport {
    pub migrated_files: Vec<String>,
    pub skipped_existing: usize,
    pub removed_entries: Vec<String>,
}

/// Migrates non-dot legacy skill entries from `<legacy_home>/skills/*` and `$HOME/.codex/skills/*`
/// into `skills_dir` (seed-only, never overwriting existing files) and removes the legacy copies
/// so they do not shadow `/var/lib/engram/skills`.
/// Preserves `.system` and all dot-entries, and skips any legacy directory that resolves to `skills_dir`.
pub fn migrate_legacy_skills_dirs(
    legacy_home: &Path,
    home_dir: Option<&Path>,
    skills_dir: &Path,
) -> anyhow::Result<LegacyMigrationReport> {
    fs::create_dir_all(skills_dir)?;
    let canonical_skills_dir = fs::canonicalize(skills_dir)?;

    let mut candidates = vec![legacy_home.join("skills")];
    if let Some(home) = home_dir {
        candidates.push(home.join(".codex/skills"));
    }

    let mut visited = HashSet::new();
    let mut report = LegacyMigrationReport::default();

    for candidate in candidates {
        if !candidate.exists() {
            continue;
        }
        let Ok(canonical_legacy) = fs::canonicalize(&candidate) else {
            continue;
        };
        if canonical_legacy == canonical_skills_dir {
            continue;
        }
        if !visited.insert(canonical_legacy.clone()) {
            continue;
        }

        for entry in fs::read_dir(&canonical_legacy)? {
            let entry = entry?;
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str.starts_with('.') {
                continue;
            }
            let entry_path = entry.path();
            let ft = entry.file_type()?;

            if ft.is_dir() {
                let mut seed_report = SeedReport::default();
                seed_dir_recursive(
                    &canonical_legacy,
                    &entry_path,
                    &canonical_skills_dir,
                    &mut seed_report,
                )?;
                report.migrated_files.extend(seed_report.seeded_files);
                report.skipped_existing += seed_report.skipped_existing;
                fs::remove_dir_all(&entry_path)?;
                report.removed_entries.push(entry_path.to_string_lossy().to_string());
            } else if ft.is_file() {
                let dst = canonical_skills_dir.join(&name);
                if dst.exists() {
                    report.skipped_existing += 1;
                } else {
                    let bytes = fs::read(&entry_path)?;
                    atomic_write_file(&dst, &bytes)?;
                    report.migrated_files.push(name_str.to_string());
                }
                fs::remove_file(&entry_path)?;
                report.removed_entries.push(entry_path.to_string_lossy().to_string());
            } else if ft.is_symlink() {
                fs::remove_file(&entry_path)?;
                report.removed_entries.push(entry_path.to_string_lossy().to_string());
            }
        }
    }

    Ok(report)
}

/// Ensures a symlink at `link_path -> canonical_skills_dir`, migrating any pre-existing
/// directory entries non-destructively before backing up the old path.
fn ensure_dir_symlink_to_skills(
    link_path: &Path,
    canonical_skills_dir: &Path,
) -> anyhow::Result<()> {
    let parent = link_path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("symlink path has no parent: {}", link_path.display()))?;
    fs::create_dir_all(parent)?;

    match fs::symlink_metadata(link_path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            if let Ok(current_target) = fs::read_link(link_path) {
                if current_target == canonical_skills_dir {
                    return Ok(());
                }
            }
            fs::remove_file(link_path)?;
            create_dir_symlink(canonical_skills_dir, link_path)?;
        }
        Ok(meta) if meta.is_dir() => {
            let is_empty = fs::read_dir(link_path)?.next().is_none();
            if is_empty {
                fs::remove_dir(link_path)?;
            } else {
                let mut report = SeedReport::default();
                if let Err(err) = seed_dir_recursive(
                    link_path,
                    link_path,
                    canonical_skills_dir,
                    &mut report,
                ) {
                    warn!(
                        "Failed to migrate entries from {} to {}: {err}",
                        link_path.display(),
                        canonical_skills_dir.display()
                    );
                }
                let backup_path = parent.join(format!(
                    "skills.backup.{}",
                    uuid::Uuid::new_v4().simple()
                ));
                fs::rename(link_path, &backup_path)?;
                warn!(
                    "Moved pre-existing non-empty {} directory to {} before creating skills symlink",
                    link_path.display(),
                    backup_path.display()
                );
            }
            create_dir_symlink(canonical_skills_dir, link_path)?;
        }
        Ok(_) => {
            let backup_path = parent.join(format!(
                "skills.backup.{}",
                uuid::Uuid::new_v4().simple()
            ));
            fs::rename(link_path, &backup_path)?;
            warn!(
                "Moved pre-existing file {} to {} before creating skills symlink",
                link_path.display(),
                backup_path.display()
            );
            create_dir_symlink(canonical_skills_dir, link_path)?;
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            create_dir_symlink(canonical_skills_dir, link_path)?;
        }
        Err(err) => return Err(err.into()),
    }

    info!(
        "Linked {} -> {}",
        link_path.display(),
        canonical_skills_dir.display()
    );
    Ok(())
}

/// Configures `$HOME/.agents/skills -> <canonical skills_dir>` symlink cleanly on startup without losing data.
pub fn ensure_skills_symlink(home_dir: Option<&Path>, skills_dir: &Path) -> anyhow::Result<()> {
    fs::create_dir_all(skills_dir)?;
    let canonical_skills_dir = fs::canonicalize(skills_dir)?;
    let Some(home) = home_dir else {
        return Ok(());
    };
    let link_path = home.join(".agents").join("skills");
    ensure_dir_symlink_to_skills(&link_path, &canonical_skills_dir)
}

/// Links `<opencode_home>/skills` and `<opencode_home>/config/opencode/skills` (the XDG config path
/// used by managed `opencode serve`) to `<canonical skills_dir>` without losing existing files.
pub fn sync_to_opencode_home(opencode_home: &Path, skills_dir: &Path) -> anyhow::Result<()> {
    fs::create_dir_all(skills_dir)?;
    let canonical_skills_dir = fs::canonicalize(skills_dir)?;
    fs::create_dir_all(opencode_home)?;

    let direct_link = opencode_home.join("skills");
    if fs::canonicalize(&direct_link).ok().as_deref() != Some(canonical_skills_dir.as_path()) {
        ensure_dir_symlink_to_skills(&direct_link, &canonical_skills_dir)?;
    }
    let xdg_link = opencode_home.join("config").join("opencode").join("skills");
    if fs::canonicalize(&xdg_link).ok().as_deref() != Some(canonical_skills_dir.as_path()) {
        ensure_dir_symlink_to_skills(&xdg_link, &canonical_skills_dir)?;
    }
    Ok(())
}

#[cfg(unix)]
fn create_dir_symlink(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[cfg(not(unix))]
fn create_dir_symlink(_target: &Path, _link: &Path) -> std::io::Result<()> {
    Ok(())
}

/// Loads `MAIN.md` from `skills_dir` at runtime, falling back to `DEFAULT_MAIN_SKILL_MD`
/// if the file is missing, unreadable, or empty/whitespace-only.
/// Returns `(content, using_fallback)`.
pub fn load_main_skill_or_default(skills_dir: &Path) -> (String, bool) {
    let (mut content, using_fallback) = match resolve_existing_skill_path(skills_dir, "MAIN.md") {
        Ok((_, path)) => match fs::read_to_string(&path) {
            Ok(raw) if !raw.trim().is_empty() => (raw, false),
            Ok(_) => {
                warn!(
                    "Skills MAIN.md at {} is empty; falling back to embedded default",
                    path.display()
                );
                (DEFAULT_MAIN_SKILL_MD.to_string(), true)
            }
            Err(err) => {
                warn!(
                    "Failed to read MAIN.md at {}: {err}; falling back to embedded default",
                    path.display()
                );
                (DEFAULT_MAIN_SKILL_MD.to_string(), true)
            }
        },
        Err(err) => {
            warn!(
                "MAIN.md not available in {}: {err}; falling back to embedded default",
                skills_dir.display()
            );
            (DEFAULT_MAIN_SKILL_MD.to_string(), true)
        }
    };

    // Append optional gitignored local prompt additions (`MAIN.local.md`) if present
    let local_main = skills_dir.join("MAIN.local.md");
    if local_main.is_file() {
        if let Ok(extra) = fs::read_to_string(&local_main) {
            let trimmed = extra.trim();
            if !trimmed.is_empty() {
                if !content.ends_with('\n') {
                    content.push('\n');
                }
                content.push('\n');
                content.push_str(trimmed);
                content.push('\n');
            }
        }
    }

    (content, using_fallback)
}

/// Parses OpenCode `/api/skill(s)` response into normalized items.
pub fn parse_opencode_skills_list_response(val: &serde_json::Value) -> Vec<LoadedOpenCodeSkill> {
    let mut out = Vec::new();
    let mut push_skill_obj = |obj: &serde_json::Map<String, serde_json::Value>| {
        let name = obj
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if name.is_empty() {
            return;
        }
        let description = obj
            .get("description")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let path = obj
            .get("path")
            .or_else(|| obj.get("location"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        out.push(LoadedOpenCodeSkill {
            name,
            description,
            path,
        });
    };

    if let Some(arr) = val.as_array() {
        for sk in arr {
            if let Some(obj) = sk.as_object() {
                push_skill_obj(obj);
            }
        }
    } else if let Some(data) = val.get("data").and_then(|v| v.as_array()) {
        for entry in data {
            if let Some(skills) = entry.get("skills").and_then(|v| v.as_array()) {
                for sk in skills {
                    if let Some(obj) = sk.as_object() {
                        push_skill_obj(obj);
                    }
                }
            } else if let Some(obj) = entry.as_object() {
                push_skill_obj(obj);
            }
        }
    } else if let Some(skills) = val.get("skills").and_then(|v| v.as_array()) {
        for sk in skills {
            if let Some(obj) = sk.as_object() {
                push_skill_obj(obj);
            }
        }
    }

    out
}

pub struct SkillsManager {
    skills_dir: PathBuf,
    io_lock: Mutex<()>,
    reload_lock: Mutex<()>,
    dirty: AtomicBool,
    startup_ms: i64,
    last_reload_ms: std::sync::Mutex<Option<i64>>,
    last_reload_at: std::sync::Mutex<Option<String>>,
}

impl SkillsManager {
    pub fn new(skills_dir: PathBuf) -> Self {
        Self {
            skills_dir,
            io_lock: Mutex::new(()),
            reload_lock: Mutex::new(()),
            dirty: AtomicBool::new(false),
            startup_ms: now_unix_ms(),
            last_reload_ms: std::sync::Mutex::new(None),
            last_reload_at: std::sync::Mutex::new(None),
        }
    }

    pub fn skills_dir(&self) -> &Path {
        &self.skills_dir
    }

    pub fn reload_lock(&self) -> &Mutex<()> {
        &self.reload_lock
    }

    pub fn mark_dirty(&self) {
        self.dirty.store(true, Ordering::SeqCst);
    }

    pub fn mark_reloaded(&self) -> String {
        let now = Utc::now();
        let ts_ms = now.timestamp_millis();
        let ts_rfc = now.to_rfc3339();
        *self.last_reload_ms.lock().unwrap() = Some(ts_ms);
        *self.last_reload_at.lock().unwrap() = Some(ts_rfc.clone());
        self.dirty.store(false, Ordering::SeqCst);
        ts_rfc
    }

    pub fn last_reload_at(&self) -> Option<String> {
        self.last_reload_at.lock().unwrap().clone()
    }

    pub fn is_reload_recommended(&self) -> bool {
        if self.dirty.load(Ordering::SeqCst) {
            return true;
        }
        let watermark_ms = self
            .last_reload_ms
            .lock()
            .unwrap()
            .unwrap_or(self.startup_ms);
        latest_tree_mtime_ms(&self.skills_dir)
            .is_some_and(|mtime| mtime > watermark_ms)
    }

    /// Reads `MAIN.md` summary and all sibling skills under `skills_dir`.
    pub fn list_skills_tree(&self, opencode_status: OpenCodeReloadStatus) -> SkillsTreeResponse {
        let (main_content, using_fallback) = load_main_skill_or_default(&self.skills_dir);
        let main_disk_meta = resolve_existing_skill_path(&self.skills_dir, "MAIN.md")
            .ok()
            .and_then(|(_, p)| fs::metadata(p).ok().filter(|m| m.is_file()));

        let main_skill = MainSkillSummary {
            path: "MAIN.md".to_string(),
            exists: main_disk_meta.is_some(),
            using_fallback,
            size: main_disk_meta
                .as_ref()
                .map(|m| m.len())
                .unwrap_or_else(|| main_content.len() as u64),
            updated_at: main_disk_meta.as_ref().and_then(format_mtime),
            links: parse_main_links(&main_content, &self.skills_dir),
        };

        let mut skills = Vec::new();
        if let Ok(entries) = fs::read_dir(&self.skills_dir) {
            for entry in entries.flatten() {
                let Ok(ft) = entry.file_type() else {
                    continue;
                };
                if !ft.is_dir() {
                    continue;
                }
                let slug = entry.file_name().to_string_lossy().to_string();
                if slug.starts_with('.') {
                    continue;
                }
                let skill_rel = format!("{slug}/SKILL.md");
                let Ok((_, skill_path)) = resolve_existing_skill_path(&self.skills_dir, &skill_rel)
                else {
                    continue;
                };
                let Ok(meta) = fs::metadata(&skill_path) else {
                    continue;
                };
                if !meta.is_file() {
                    continue;
                }

                let content = fs::read_to_string(&skill_path).unwrap_or_default();
                let fm = parse_and_validate_frontmatter(&content);
                let extra_files = collect_extra_markdown_files(&self.skills_dir, &slug);

                skills.push(SiblingSkillSummary {
                    slug: slug.clone(),
                    name: fm.name.unwrap_or_else(|| slug.clone()),
                    description: fm.description.unwrap_or_default(),
                    path: skill_rel,
                    size: meta.len(),
                    updated_at: format_mtime(&meta),
                    frontmatter_valid: fm.valid,
                    frontmatter_warnings: fm.warnings,
                    extra_files,
                });
            }
        }
        skills.sort_by(|a, b| a.slug.cmp(&b.slug));

        SkillsTreeResponse {
            skills_dir: self.skills_dir.to_string_lossy().to_string(),
            main_skill,
            skills,
            reload_recommended: opencode_status.reload_recommended,
            opencode_status,
        }
    }

    pub async fn read_skill_file(&self, rel_path: &str) -> Result<SkillFileResponse, SkillsError> {
        let _guard = self.io_lock.lock().await;
        let (clean_rel, target) = resolve_existing_skill_path(&self.skills_dir, rel_path)?;
        let meta = fs::metadata(&target)?;
        if !meta.is_file() {
            return Err(SkillsError::NotFound(format!(
                "skill file not found: {}",
                clean_rel.display()
            )));
        }
        if meta.len() > MAX_SKILL_FILE_BYTES as u64 {
            return Err(SkillsError::PayloadTooLarge(format!(
                "file exceeds {} bytes limit",
                MAX_SKILL_FILE_BYTES
            )));
        }
        let content = fs::read_to_string(&target)?;
        let rel_str = clean_rel.to_string_lossy().to_string();
        let is_main = is_main_skill_path(&rel_str);
        let is_skill_md = clean_rel
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n == "SKILL.md");

        let (frontmatter_valid, frontmatter_warnings) = if is_skill_md {
            let fm = parse_and_validate_frontmatter(&content);
            (Some(fm.valid), Some(fm.warnings))
        } else {
            (None, None)
        };

        let links = if is_main {
            Some(parse_main_links(&content, &self.skills_dir))
        } else {
            None
        };

        Ok(SkillFileResponse {
            path: rel_str,
            content,
            size: meta.len(),
            updated_at: format_mtime(&meta),
            is_main,
            frontmatter_valid,
            frontmatter_warnings,
            links,
        })
    }

    pub async fn write_skill_file(
        &self,
        rel_path: &str,
        content: &str,
    ) -> Result<WriteSkillFileResponse, SkillsError> {
        if content.len() > MAX_SKILL_FILE_BYTES {
            return Err(SkillsError::PayloadTooLarge(format!(
                "content exceeds {} bytes limit",
                MAX_SKILL_FILE_BYTES
            )));
        }

        let _guard = self.io_lock.lock().await;
        let (clean_rel, target) = resolve_writable_skill_path(&self.skills_dir, rel_path)?;
        atomic_write_file(&target, content.as_bytes())
            .map_err(|e| SkillsError::Other(e.to_string()))?;

        let meta = fs::metadata(&target)?;
        let rel_str = clean_rel.to_string_lossy().to_string();
        let is_main = is_main_skill_path(&rel_str);
        let is_skill_md = clean_rel
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n == "SKILL.md");

        let (frontmatter_valid, frontmatter_warnings) = if is_skill_md {
            let fm = parse_and_validate_frontmatter(content);
            (Some(fm.valid), Some(fm.warnings))
        } else {
            (None, None)
        };

        let links = if is_main {
            Some(parse_main_links(content, &self.skills_dir))
        } else {
            None
        };

        self.mark_dirty();

        Ok(WriteSkillFileResponse {
            ok: true,
            path: rel_str,
            size: meta.len(),
            updated_at: format_mtime(&meta),
            is_main,
            frontmatter_valid,
            frontmatter_warnings,
            links,
            reload_recommended: true,
        })
    }

    pub async fn create_skill(
        &self,
        req: CreateSkillRequest,
    ) -> Result<CreateSkillResponse, SkillsError> {
        let slug = validate_skill_slug(&req.slug)?;
        let rel_str = format!("{slug}/SKILL.md");

        let _guard = self.io_lock.lock().await;
        fs::create_dir_all(&self.skills_dir)?;
        let canonical_root = fs::canonicalize(&self.skills_dir)?;
        let slug_dir = canonical_root.join(&slug);
        if slug_dir.exists() {
            return Err(SkillsError::Conflict(format!(
                "skill '{slug}' already exists"
            )));
        }

        let content = match req.content {
            Some(c) => {
                if c.len() > MAX_SKILL_FILE_BYTES {
                    return Err(SkillsError::PayloadTooLarge(format!(
                        "content exceeds {} bytes limit",
                        MAX_SKILL_FILE_BYTES
                    )));
                }
                c
            }
            None => {
                let display_name = req
                    .name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&slug);
                let desc = req
                    .description
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("Describe when OpenCode should use this skill.");
                format!(
                    "---\nname: {}\ndescription: {}\n---\n\n# {}\n\nInstructions for OpenCode.\n",
                    yaml_quote_if_needed(display_name),
                    yaml_quote_if_needed(desc),
                    display_name
                )
            }
        };

        let (_, target) = resolve_writable_skill_path(&self.skills_dir, &rel_str)?;
        atomic_write_file(&target, content.as_bytes())
            .map_err(|e| SkillsError::Other(e.to_string()))?;

        let meta = fs::metadata(&target)?;
        let fm = parse_and_validate_frontmatter(&content);
        self.mark_dirty();

        Ok(CreateSkillResponse {
            ok: true,
            skill: SiblingSkillSummary {
                slug: slug.clone(),
                name: fm.name.unwrap_or(slug),
                description: fm.description.unwrap_or_default(),
                path: rel_str,
                size: meta.len(),
                updated_at: format_mtime(&meta),
                frontmatter_valid: fm.valid,
                frontmatter_warnings: fm.warnings,
                extra_files: Vec::new(),
            },
            reload_recommended: true,
        })
    }

    pub async fn delete_skill_file(
        &self,
        rel_path: &str,
    ) -> Result<DeleteSkillFileResponse, SkillsError> {
        let _guard = self.io_lock.lock().await;
        let (clean_rel, target) = resolve_existing_skill_path(&self.skills_dir, rel_path)?;
        let rel_str = clean_rel.to_string_lossy().to_string();

        if is_main_skill_path(&rel_str) {
            return Err(SkillsError::Forbidden(
                "Deleting MAIN.md is forbidden".to_string(),
            ));
        }

        let meta = fs::metadata(&target)?;
        if !meta.is_file() {
            return Err(SkillsError::NotFound(format!(
                "skill file not found: {rel_str}"
            )));
        }

        fs::remove_file(&target)?;

        // Clean up empty parent directories inside skills_dir (never skills_dir itself).
        if let Ok(canonical_root) = fs::canonicalize(&self.skills_dir) {
            let mut cur = target.parent().map(Path::to_path_buf);
            while let Some(dir) = cur {
                if dir == canonical_root || !dir.starts_with(&canonical_root) {
                    break;
                }
                let is_empty = fs::read_dir(&dir)
                    .map(|mut it| it.next().is_none())
                    .unwrap_or(false);
                if is_empty {
                    let _ = fs::remove_dir(&dir);
                    cur = dir.parent().map(Path::to_path_buf);
                } else {
                    break;
                }
            }
        }

        self.mark_dirty();

        Ok(DeleteSkillFileResponse {
            ok: true,
            deleted: rel_str,
            reload_recommended: true,
        })
    }

    /// Re-reads `MAIN.md` and validates the skills tree, returning any warnings.
    pub fn validate_all_for_reload(&self) -> Vec<String> {
        let mut warnings = Vec::new();
        let (main_content, using_fallback) = load_main_skill_or_default(&self.skills_dir);
        if using_fallback {
            warnings.push(
                "MAIN.md is missing or empty on disk; using embedded fallback instructions."
                    .to_string(),
            );
        }
        for link in parse_main_links(&main_content, &self.skills_dir) {
            if !link.exists {
                warnings.push(format!(
                    "Broken skill link in MAIN.md: {} -> {}",
                    link.raw, link.target_path
                ));
            }
        }

        if let Ok(entries) = fs::read_dir(&self.skills_dir) {
            for entry in entries.flatten() {
                let Ok(ft) = entry.file_type() else {
                    continue;
                };
                if !ft.is_dir() {
                    continue;
                }
                let slug = entry.file_name().to_string_lossy().to_string();
                if slug.starts_with('.') {
                    continue;
                }
                let skill_rel = format!("{slug}/SKILL.md");
                if let Ok((_, path)) = resolve_existing_skill_path(&self.skills_dir, &skill_rel) {
                    if let Ok(content) = fs::read_to_string(&path) {
                        let fm = parse_and_validate_frontmatter(&content);
                        for w in fm.warnings {
                            warnings.push(format!("{skill_rel}: {w}"));
                        }
                    }
                }
            }
        }

        warnings
    }
}

fn collect_extra_markdown_files(skills_root: &Path, slug: &str) -> Vec<String> {
    let mut out = Vec::new();
    let slug_dir = skills_root.join(slug);
    collect_extra_recursive(skills_root, &slug_dir, &mut out);
    out.sort();
    out
}

fn collect_extra_recursive(skills_root: &Path, dir: &Path, out: &mut Vec<String>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() || entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        let path = entry.path();
        if ft.is_dir() {
            collect_extra_recursive(skills_root, &path, out);
        } else if ft.is_file() {
            let is_md = path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("md"));
            if !is_md {
                continue;
            }
            if let Ok(rel) = path.strip_prefix(skills_root) {
                let rel_str = rel.to_string_lossy().to_string();
                if rel_str.ends_with("/SKILL.md") && rel_str.matches('/').count() == 1 {
                    continue;
                }
                out.push(rel_str);
            }
        }
    }
}

fn latest_tree_mtime_ms(dir: &Path) -> Option<i64> {
    let mut max_ms = fs::metadata(dir)
        .ok()
        .and_then(|m| m.modified().ok())
        .map(system_time_ms);

    let Ok(entries) = fs::read_dir(dir) else {
        return max_ms;
    };
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() || entry.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        let path = entry.path();
        let entry_ms = if ft.is_dir() {
            latest_tree_mtime_ms(&path)
        } else {
            fs::metadata(&path)
                .ok()
                .and_then(|m| m.modified().ok())
                .map(system_time_ms)
        };
        if let Some(ms) = entry_ms {
            max_ms = Some(max_ms.map_or(ms, |cur| cur.max(ms)));
        }
    }
    max_ms
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_path_traversal_and_symlink_escape_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let skills_dir = tmp.path().join("skills");
        fs::create_dir_all(&skills_dir).unwrap();
        let outside = tmp.path().join("secret.md");
        fs::write(&outside, "top-secret").unwrap();

        let mgr = SkillsManager::new(skills_dir.clone());

        for bad in [
            "",
            "../secret.md",
            "foo/../../secret.md",
            "/etc/passwd",
            "a\\b.md",
            "foo\0bar.md",
            "not_markdown.txt",
        ] {
            assert!(
                matches!(mgr.read_skill_file(bad).await, Err(SkillsError::InvalidPath(_))),
                "read should reject {bad:?}"
            );
            assert!(
                matches!(
                    mgr.write_skill_file(bad, "x").await,
                    Err(SkillsError::InvalidPath(_))
                ),
                "write should reject {bad:?}"
            );
            assert!(
                matches!(
                    mgr.delete_skill_file(bad).await,
                    Err(SkillsError::InvalidPath(_))
                ),
                "delete should reject {bad:?}"
            );
        }

        #[cfg(unix)]
        {
            let link = skills_dir.join("escape.md");
            std::os::unix::fs::symlink(&outside, &link).unwrap();
            assert!(matches!(
                mgr.read_skill_file("escape.md").await,
                Err(SkillsError::InvalidPath(_))
            ));
            assert!(matches!(
                mgr.write_skill_file("escape.md", "overwrite").await,
                Err(SkillsError::InvalidPath(_))
            ));
            assert!(matches!(
                mgr.delete_skill_file("escape.md").await,
                Err(SkillsError::InvalidPath(_))
            ));
            assert_eq!(fs::read_to_string(&outside).unwrap(), "top-secret");

            let outside_dir = tmp.path().join("outside_dir");
            fs::create_dir_all(&outside_dir).unwrap();
            let dir_link = skills_dir.join("linked_dir");
            std::os::unix::fs::symlink(&outside_dir, &dir_link).unwrap();
            assert!(matches!(
                mgr.write_skill_file("linked_dir/SKILL.md", "x").await,
                Err(SkillsError::InvalidPath(_))
            ));
        }
    }

    #[test]
    fn test_seed_only_init_and_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let seed_src = tmp.path().join("seed");
        fs::create_dir_all(seed_src.join("demo-skill")).unwrap();
        fs::write(seed_src.join("MAIN.md"), "Seeded MAIN").unwrap();
        fs::write(
            seed_src.join("demo-skill/SKILL.md"),
            "---\nname: demo-skill\ndescription: seeded\n---\n",
        )
        .unwrap();

        let target = tmp.path().join("target_skills");
        fs::create_dir_all(target.join("demo-skill")).unwrap();
        fs::write(target.join("demo-skill/SKILL.md"), "USER EDITED").unwrap();

        let report = seed_skills_dir(&[seed_src.as_path()], &target).unwrap();
        assert!(report.seeded_files.iter().any(|f| f == "MAIN.md"));
        assert_eq!(report.skipped_existing, 1);
        assert_eq!(fs::read_to_string(target.join("MAIN.md")).unwrap(), "Seeded MAIN");
        assert_eq!(
            fs::read_to_string(target.join("demo-skill/SKILL.md")).unwrap(),
            "USER EDITED"
        );

        let home = tmp.path().join("home");
        fs::create_dir_all(home.join(".agents/skills/extra")).unwrap();
        fs::write(home.join(".agents/skills/extra/SKILL.md"), "preserved").unwrap();
        ensure_skills_symlink(Some(&home), &target).unwrap();
        let link_meta = fs::symlink_metadata(home.join(".agents/skills")).unwrap();
        assert!(link_meta.file_type().is_symlink());
        assert_eq!(
            fs::read_link(home.join(".agents/skills")).unwrap(),
            fs::canonicalize(&target).unwrap()
        );
        assert_eq!(
            fs::read_to_string(target.join("extra/SKILL.md")).unwrap(),
            "preserved"
        );
    }

    #[test]
    fn test_parse_main_links_and_mentions() {
        let tmp = tempfile::tempdir().unwrap();
        let skills_dir = tmp.path().join("skills");
        fs::create_dir_all(skills_dir.join("obsidian-memory")).unwrap();
        fs::write(skills_dir.join("obsidian-memory/SKILL.md"), "---\nname: obsidian-memory\ndescription: x\n---\n").unwrap();

        let main_md = r#"
Use [obsidian-memory](./obsidian-memory/SKILL.md) and [missing](./missing-skill/SKILL.md).
Also try $obsidian-memory and $broken-skill, but ignore $HOME, $CODEX_HOME, and $100.
"#;
        let links = parse_main_links(main_md, &skills_dir);
        assert_eq!(links.len(), 4);

        let valid_md = links
            .iter()
            .find(|l| l.kind == SkillLinkKind::MarkdownLink && l.slug == "obsidian-memory")
            .unwrap();
        assert!(valid_md.exists);
        assert_eq!(valid_md.target_path, "obsidian-memory/SKILL.md");

        let broken_md = links
            .iter()
            .find(|l| l.kind == SkillLinkKind::MarkdownLink && l.slug == "missing-skill")
            .unwrap();
        assert!(!broken_md.exists);

        let valid_mention = links
            .iter()
            .find(|l| l.kind == SkillLinkKind::Mention && l.slug == "obsidian-memory")
            .unwrap();
        assert!(valid_mention.exists);

        let broken_mention = links
            .iter()
            .find(|l| l.kind == SkillLinkKind::Mention && l.slug == "broken-skill")
            .unwrap();
        assert!(!broken_mention.exists);
    }

    #[test]
    fn test_frontmatter_validation_cases() {
        let valid = "---\nname: my-skill\ndescription: Helpful skill\n---\n# Body\n";
        let res = parse_and_validate_frontmatter(valid);
        assert!(res.valid);
        assert_eq!(res.name.as_deref(), Some("my-skill"));
        assert_eq!(res.description.as_deref(), Some("Helpful skill"));
        assert!(res.warnings.is_empty());

        let missing_fm = "# Just markdown\n";
        let res_no_fm = parse_and_validate_frontmatter(missing_fm);
        assert!(!res_no_fm.valid);
        assert!(!res_no_fm.warnings.is_empty());

        let missing_desc = "---\nname: only-name\n---\n";
        let res_missing = parse_and_validate_frontmatter(missing_desc);
        assert!(!res_missing.valid);
        assert!(res_missing
            .warnings
            .iter()
            .any(|w| w.contains("description")));

        let malformed = "---\nname: ok\nbad_line_without_colon\ndescription: yes\n---\n";
        let res_bad = parse_and_validate_frontmatter(malformed);
        assert!(!res_bad.valid);
        assert!(res_bad.warnings.iter().any(|w| w.contains("Malformed")));
    }

    #[test]
    fn test_load_main_skill_or_default_fallback() {
        let tmp = tempfile::tempdir().unwrap();
        let skills_dir = tmp.path().join("skills");
        fs::create_dir_all(&skills_dir).unwrap();

        // Missing -> fallback
        let (content, fallback) = load_main_skill_or_default(&skills_dir);
        assert!(fallback);
        assert_eq!(content, DEFAULT_MAIN_SKILL_MD);

        // Empty/whitespace -> fallback
        fs::write(skills_dir.join("MAIN.md"), "   \n\t ").unwrap();
        let (_, fallback_empty) = load_main_skill_or_default(&skills_dir);
        assert!(fallback_empty);

        // Valid on disk -> no fallback
        fs::write(skills_dir.join("MAIN.md"), "Custom MAIN instructions").unwrap();
        let (custom, fallback_custom) = load_main_skill_or_default(&skills_dir);
        assert!(!fallback_custom);
        assert_eq!(custom, "Custom MAIN instructions");
    }

    #[test]
    fn test_migrate_legacy_skills_dirs_preserves_dot_entries_and_user_edits() {
        let tmp = tempfile::tempdir().unwrap();
        let codex_home = tmp.path().join("codex_home");
        let home_dir = tmp.path().join("home");
        let skills_dir = tmp.path().join("skills");

        // Existing user-edited skill in skills_dir must NOT be overwritten
        fs::create_dir_all(skills_dir.join("obsidian-memory")).unwrap();
        fs::write(skills_dir.join("obsidian-memory/SKILL.md"), "USER EDITED").unwrap();

        // Legacy copies in $CODEX_HOME/skills (with .system and .DS_Store)
        let codex_skills = codex_home.join("skills");
        fs::create_dir_all(codex_skills.join(".system/plan")).unwrap();
        fs::write(codex_skills.join(".system/plan/SKILL.md"), "system").unwrap();
        fs::write(codex_skills.join(".DS_Store"), "mac").unwrap();
        fs::create_dir_all(codex_skills.join("obsidian-memory")).unwrap();
        fs::write(codex_skills.join("obsidian-memory/SKILL.md"), "STALE COPY").unwrap();
        fs::create_dir_all(codex_skills.join("legacy-only")).unwrap();
        fs::write(codex_skills.join("legacy-only/SKILL.md"), "FROM CODEX HOME").unwrap();

        // Legacy copy in $HOME/.codex/skills
        let home_codex_skills = home_dir.join(".codex/skills");
        fs::create_dir_all(home_codex_skills.join("home-codex-only")).unwrap();
        fs::write(
            home_codex_skills.join("home-codex-only/SKILL.md"),
            "FROM HOME CODEX",
        )
        .unwrap();

        let report =
            migrate_legacy_skills_dirs(&codex_home, Some(&home_dir), &skills_dir).unwrap();
        assert!(report.skipped_existing >= 1);
        assert!(report
            .migrated_files
            .iter()
            .any(|p| p == "legacy-only/SKILL.md"));
        assert!(report
            .migrated_files
            .iter()
            .any(|p| p == "home-codex-only/SKILL.md"));

        // User edit preserved, missing skills migrated
        assert_eq!(
            fs::read_to_string(skills_dir.join("obsidian-memory/SKILL.md")).unwrap(),
            "USER EDITED"
        );
        assert_eq!(
            fs::read_to_string(skills_dir.join("legacy-only/SKILL.md")).unwrap(),
            "FROM CODEX HOME"
        );
        assert_eq!(
            fs::read_to_string(skills_dir.join("home-codex-only/SKILL.md")).unwrap(),
            "FROM HOME CODEX"
        );

        // .system and dot-entries untouched; non-dot legacy copies removed
        assert!(codex_skills.join(".system/plan/SKILL.md").is_file());
        assert!(codex_skills.join(".DS_Store").is_file());
        assert!(!codex_skills.join("obsidian-memory").exists());
        assert!(!codex_skills.join("legacy-only").exists());
        assert!(!home_codex_skills.join("home-codex-only").exists());

        // Guard: if legacy dir resolves to skills_dir itself, skills_dir is untouched
        let guard_report =
            migrate_legacy_skills_dirs(&tmp.path().join("unused"), None, &skills_dir).unwrap();
        assert!(guard_report.removed_entries.is_empty());
        let same_dir_codex_home = tmp.path().join("same_codex");
        fs::create_dir_all(&same_dir_codex_home).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&skills_dir, same_dir_codex_home.join("skills")).unwrap();
        let same_report =
            migrate_legacy_skills_dirs(&same_dir_codex_home, None, &skills_dir).unwrap();
        assert!(same_report.removed_entries.is_empty());
        assert!(skills_dir.join("obsidian-memory/SKILL.md").is_file());
    }

    #[tokio::test]
    async fn test_case_insensitive_main_md_deletion_forbidden() {
        let tmp = tempfile::tempdir().unwrap();
        let skills_dir = tmp.path().join("skills");
        fs::create_dir_all(&skills_dir).unwrap();
        fs::write(skills_dir.join("MAIN.md"), "Keep me").unwrap();

        let mgr = SkillsManager::new(skills_dir.clone());
        for variant in ["MAIN.md", "main.md", "Main.MD"] {
            let res = mgr.delete_skill_file(variant).await;
            assert!(
                matches!(res, Err(SkillsError::Forbidden(_)) | Err(SkillsError::NotFound(_))),
                "unexpected result for {variant}: {res:?}"
            );
            // Must never be Ok(_) and on case-insensitive FS must specifically be Forbidden
            assert!(res.is_err());
        }
        assert!(matches!(
            mgr.delete_skill_file("MAIN.md").await,
            Err(SkillsError::Forbidden(_))
        ));
        assert_eq!(fs::read_to_string(skills_dir.join("MAIN.md")).unwrap(), "Keep me");
    }

    #[test]
    fn test_parse_main_links_ignores_fenced_and_inline_code() {
        let tmp = tempfile::tempdir().unwrap();
        let skills_dir = tmp.path().join("skills");
        fs::create_dir_all(skills_dir.join("obsidian-memory")).unwrap();
        fs::write(
            skills_dir.join("obsidian-memory/SKILL.md"),
            "---\nname: obsidian-memory\ndescription: x\n---\n",
        )
        .unwrap();

        let main_md = r#"
Use $obsidian-memory outside code.
Inline examples like `$var`, `` `$fake_multi` ``, and `[ignored](./fake/SKILL.md)` must be ignored.

```bash
echo "$shell_var"
# [ignored-fence](./fake2/SKILL.md)
```

~~~sh
$another_var
~~~
"#;
        let links = parse_main_links(main_md, &skills_dir);
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].slug, "obsidian-memory");
        assert_eq!(links[0].kind, SkillLinkKind::Mention);
        assert!(links[0].exists);
    }

    #[test]
    fn test_ensure_skills_symlink_canonicalizes_relative_skills_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let target_abs = tmp.path().join("rel_skills");
        fs::create_dir_all(&target_abs).unwrap();
        fs::write(target_abs.join("MAIN.md"), "Relative target").unwrap();

        // Build a relative path with `..` (e.g. `<tmp>/home/../rel_skills`)
        fs::create_dir_all(&home).unwrap();
        let rel_path = home.join("../rel_skills");
        ensure_skills_symlink(Some(&home), &rel_path).unwrap();

        let link_path = home.join(".agents/skills");
        let target = fs::read_link(&link_path).unwrap();
        assert!(target.is_absolute(), "symlink target must be absolute: {target:?}");
        assert_eq!(target, fs::canonicalize(&target_abs).unwrap());
        assert_eq!(
            fs::read_to_string(link_path.join("MAIN.md")).unwrap(),
            "Relative target"
        );
    }

    #[test]
    fn test_load_main_skill_appends_local_override() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("MAIN.md"), "Base prompt").unwrap();
        fs::write(tmp.path().join("MAIN.local.md"), "## Private\nLocal instructions").unwrap();

        let (combined, fallback) = load_main_skill_or_default(tmp.path());
        assert!(!fallback);
        assert!(combined.starts_with("Base prompt"));
        assert!(combined.contains("## Private\nLocal instructions"));
    }

    #[test]
    fn test_sync_to_opencode_home_links_direct_and_xdg_skills_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let opencode_home = tmp.path().join("opencode_home");
        let skills_dir = tmp.path().join("skills");
        fs::create_dir_all(skills_dir.join("demo")).unwrap();
        fs::write(skills_dir.join("demo/SKILL.md"), "---\nname: demo\ndescription: x\n---\n")
            .unwrap();

        sync_to_opencode_home(&opencode_home, &skills_dir).unwrap();
        let canon = fs::canonicalize(&skills_dir).unwrap();
        assert_eq!(fs::read_link(opencode_home.join("skills")).unwrap(), canon);
        assert_eq!(
            fs::read_link(opencode_home.join("config/opencode/skills")).unwrap(),
            canon
        );
        assert!(opencode_home.join("config/opencode/skills/demo/SKILL.md").is_file());
    }

    #[test]
    fn test_seed_skills_dir_upgrades_pre_migration_and_preserves_user_edits() {
        let tmp = tempfile::tempdir().unwrap();
        let src_v2 = tmp.path().join("src_v2");
        fs::create_dir_all(src_v2.join("agent-browser")).unwrap();
        fs::create_dir_all(src_v2.join("browser-workflow")).unwrap();
        fs::write(src_v2.join("MAIN.md"), "MAIN v2 agent-browser").unwrap();
        fs::write(
            src_v2.join("agent-browser/SKILL.md"),
            "---\nname: agent-browser\ndescription: v2\n---\n",
        )
        .unwrap();
        fs::write(
            src_v2.join("browser-workflow/SKILL.md"),
            "---\nname: browser-workflow\ndescription: v2\n---\n",
        )
        .unwrap();

        let target = tmp.path().join("data_skills");
        fs::create_dir_all(target.join("browser-workflow")).unwrap();
        fs::create_dir_all(target.join("playwright-cli")).unwrap();

        let old_main = b"MAIN v1 playwright-cli";
        let old_pw = b"OLD PLAYWRIGHT SKILL";
        fs::write(target.join("MAIN.md"), old_main).unwrap();
        fs::write(target.join("playwright-cli/SKILL.md"), old_pw).unwrap();
        fs::write(target.join("browser-workflow/SKILL.md"), "USER CUSTOM WORKFLOW").unwrap();

        let old_main_hash = sha256_hex(old_main);
        let old_pw_hash = sha256_hex(old_pw);
        let legacy = [("MAIN.md", old_main_hash.as_str())];
        let removed = [("playwright-cli/SKILL.md", old_pw_hash.as_str())];

        // No .bundled-hashes.json exists yet (simulates pre-migration volume)
        let rep = seed_skills_dir_with_legacy(&[src_v2.as_path()], &target, &legacy, &removed)
            .unwrap();
        assert!(rep.upgraded_files.iter().any(|f| f == "MAIN.md"));
        assert!(rep.seeded_files.iter().any(|f| f == "agent-browser/SKILL.md"));
        assert!(rep
            .removed_legacy_files
            .iter()
            .any(|f| f == "playwright-cli/SKILL.md"));
        assert_eq!(
            fs::read_to_string(target.join("MAIN.md")).unwrap(),
            "MAIN v2 agent-browser"
        );
        assert_eq!(
            fs::read_to_string(target.join("browser-workflow/SKILL.md")).unwrap(),
            "USER CUSTOM WORKFLOW"
        );
        assert!(!target.join("playwright-cli/SKILL.md").exists());
        assert!(!target.join("playwright-cli").exists());
        assert!(target.join(BUNDLED_HASHES_FILE).is_file());

        // Verify all built-in pre-migration hash constants are valid 64-char hex strings
        for (rel, hash) in LEGACY_PRE_MIGRATION_SKILL_HASHES
            .iter()
            .chain(REMOVED_BUNDLED_SKILL_HASHES.iter())
        {
            assert_eq!(hash.len(), 64, "bad sha256 len for {rel}");
            assert!(
                hash.chars().all(|c| c.is_ascii_hexdigit()),
                "non-hex sha256 for {rel}"
            );
        }
    }
}
