//! Configurable read-only session provider for custom agent log directories.
//!
//! Decouples file discovery (configurable glob / `{sessionId}` path pattern and
//! optional JSON metadata index) from transcript parsing (`agy`, `claude`, `codex`).
//! Multiple configured sources sharing the same `app_name` aggregate under one
//! custom app tab in the Session Manager.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::codex_rollout_file;
use crate::session_manager::{SessionMessage, SessionMeta};
use crate::settings::{CustomAgentParserType, CustomAgentSource};

use super::utils::{truncate_summary, ScanStatus, TITLE_MAX_CHARS};
use super::{agy, claude, codex};

const MAX_WALK_DEPTH: usize = 16;
const PREVIEW_SAMPLE_LIMIT: usize = 8;

/// Preview result returned to Settings -> App Config when testing a custom agent source.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomAgentScanPreview {
    pub exists: bool,
    pub resolved_dir: String,
    pub effective_pattern: String,
    pub matched_files: usize,
    pub sample_paths: Vec<String>,
    pub index_found: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// One matched log file under a custom source root.
#[derive(Debug, Clone)]
pub(crate) struct MatchedLogFile {
    pub path: PathBuf,
    pub relative_path: String,
    pub captured_session_id: Option<String>,
    pub pattern_index: usize,
}

#[derive(Debug, Clone)]
enum PatternSegment {
    DoubleStar,
    Segment(String),
}

#[derive(Debug, Clone)]
struct CompiledPattern {
    segments: Vec<PatternSegment>,
}

impl CompiledPattern {
    fn parse(raw: &str) -> Option<Self> {
        let normalized = raw.trim().replace('\\', "/");
        let trimmed = normalized.trim_start_matches("./").trim_matches('/');
        if trimmed.is_empty() {
            return None;
        }
        let segments: Vec<PatternSegment> = trimmed
            .split('/')
            .filter(|part| !part.is_empty() && *part != ".")
            .map(|part| {
                if part == "**" {
                    PatternSegment::DoubleStar
                } else {
                    PatternSegment::Segment(part.to_string())
                }
            })
            .collect();
        if segments.is_empty() {
            None
        } else {
            Some(Self { segments })
        }
    }

    /// Matches normalized relative path segments and returns `Some(captured_session_id)` on hit.
    fn match_segments(&self, rel: &[&str]) -> Option<Option<String>> {
        match_segments_rec(&self.segments, rel)
    }
}

fn compile_patterns(pattern_str: &str) -> Vec<CompiledPattern> {
    pattern_str
        .split([',', ';', '\n'])
        .filter_map(CompiledPattern::parse)
        .collect()
}

fn match_segments_rec(patterns: &[PatternSegment], rel: &[&str]) -> Option<Option<String>> {
    match (patterns.first(), rel.first()) {
        (None, None) => Some(None),
        (Some(PatternSegment::DoubleStar), _) => {
            // Collapse consecutive `**`
            let rest = &patterns[1..];
            if let Some(captured) = match_segments_rec(rest, rel) {
                return Some(captured);
            }
            if !rel.is_empty() {
                return match_segments_rec(patterns, &rel[1..]);
            }
            None
        }
        (Some(PatternSegment::Segment(seg)), Some(actual)) => {
            let captured_here = match_single_segment(seg, actual)?;
            let captured_rest = match_segments_rec(&patterns[1..], &rel[1..])?;
            Some(captured_here.or(captured_rest))
        }
        _ => None,
    }
}

/// Matches a single path segment supporting `*`, `?`, and optional `{sessionId}` capture.
fn match_single_segment(pattern: &str, text: &str) -> Option<Option<String>> {
    const TOKEN: &str = "{sessionId}";
    if let Some(idx) = pattern.find(TOKEN) {
        let prefix = &pattern[..idx];
        let suffix = &pattern[idx + TOKEN.len()..];
        if !prefix.contains(['*', '?']) && !suffix.contains(['*', '?']) {
            if !text.starts_with(prefix) || !text.ends_with(suffix) {
                return None;
            }
            if text.len() <= prefix.len() + suffix.len() {
                return None;
            }
            let captured = &text[prefix.len()..text.len() - suffix.len()];
            if captured.is_empty() {
                return None;
            }
            return Some(Some(captured.to_string()));
        }
        // Fallback when prefix/suffix also has wildcards: validate wildcard match
        // and capture the segment stem as best-effort.
        let replaced = pattern.replacen(TOKEN, "*", 1);
        if wildcard_match(&replaced, text) {
            let stem = Path::new(text)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(text);
            return Some(Some(stem.to_string()));
        }
        return None;
    }

    if wildcard_match(pattern, text) {
        Some(None)
    } else {
        None
    }
}

fn wildcard_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_idx: Option<usize> = None;
    let mut match_idx = 0usize;

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_idx = Some(pi);
            match_idx = ti;
            pi += 1;
        } else if let Some(star) = star_idx {
            pi = star + 1;
            match_idx += 1;
            ti = match_idx;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Optional metadata index entry (e.g. from `sessions.json`).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct IndexEntry {
    #[serde(alias = "sessionId", alias = "id")]
    chat_id: Option<String>,
    title: Option<String>,
    #[serde(alias = "cwd")]
    project: Option<String>,
    updated_at: Option<i64>,
}

fn normalize_ts_millis(ts: i64) -> Option<i64> {
    if ts <= 0 {
        return None;
    }
    // Unix seconds (< 10_000_000_000) -> milliseconds
    if ts < 10_000_000_000 {
        ts.checked_mul(1000)
    } else {
        Some(ts)
    }
}

fn load_optional_index(path: Option<&Path>) -> HashMap<String, IndexEntry> {
    let Some(path) = path else {
        return HashMap::new();
    };
    let Ok(raw) = fs::read_to_string(path) else {
        return HashMap::new();
    };
    let Ok(entries) = serde_json::from_str::<Vec<IndexEntry>>(&raw) else {
        return HashMap::new();
    };
    let mut map = HashMap::with_capacity(entries.len());
    for entry in entries {
        if let Some(id) = entry
            .chat_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
        {
            map.insert(id, entry);
        }
    }
    map
}

fn collect_matched_files(
    root: &Path,
    pattern_str: &str,
    status: &mut ScanStatus,
) -> Vec<MatchedLogFile> {
    if !root.exists() {
        return Vec::new();
    }
    let patterns = compile_patterns(pattern_str);
    if patterns.is_empty() {
        return Vec::new();
    }

    let mut visited_dirs = HashSet::new();
    if let Ok(canon) = root.canonicalize() {
        visited_dirs.insert(canon);
    }

    let mut matched = Vec::new();
    let mut rel_parts: Vec<String> = Vec::new();
    walk_dir_matching(
        root,
        0,
        &patterns,
        &mut visited_dirs,
        &mut rel_parts,
        &mut matched,
        status,
    );

    matched.sort_by(|a, b| {
        a.pattern_index
            .cmp(&b.pattern_index)
            .then_with(|| a.relative_path.cmp(&b.relative_path))
    });
    matched
}

#[allow(clippy::too_many_arguments)]
fn walk_dir_matching(
    dir: &Path,
    depth: usize,
    patterns: &[CompiledPattern],
    visited_dirs: &mut HashSet<PathBuf>,
    rel_parts: &mut Vec<String>,
    out: &mut Vec<MatchedLogFile>,
    status: &mut ScanStatus,
) {
    if depth > MAX_WALK_DEPTH {
        return;
    }
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => {
            status.incomplete = true;
            return;
        }
    };

    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = entry.file_name().into_string().ok() else {
            continue;
        };
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };

        if meta.is_dir() {
            if let Ok(canon) = path.canonicalize() {
                if !visited_dirs.insert(canon) {
                    continue;
                }
            }
            rel_parts.push(name);
            walk_dir_matching(
                &path,
                depth + 1,
                patterns,
                visited_dirs,
                rel_parts,
                out,
                status,
            );
            rel_parts.pop();
        } else if meta.is_file() {
            rel_parts.push(name);
            let seg_refs: Vec<&str> = rel_parts.iter().map(String::as_str).collect();
            for (pattern_index, pat) in patterns.iter().enumerate() {
                if let Some(captured_session_id) = pat.match_segments(&seg_refs) {
                    out.push(MatchedLogFile {
                        path: path.clone(),
                        relative_path: rel_parts.join("/"),
                        captured_session_id,
                        pattern_index,
                    });
                    break;
                }
            }
            rel_parts.pop();
        }
    }
}

fn infer_agy_session_id(file: &MatchedLogFile) -> String {
    if let Some(id) = file
        .captured_session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return id.to_string();
    }
    let parts: Vec<&str> = file.relative_path.split('/').collect();
    if parts.len() >= 2 && !parts[0].is_empty() {
        return parts[0].to_string();
    }
    file.path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("unknown")
        .to_string()
}

/// Collects deduplicated `(session_id, path)` files for an AGY custom source.
pub(crate) fn collect_agy_files_for_source(
    source: &CustomAgentSource,
    status: &mut ScanStatus,
) -> Vec<(String, PathBuf)> {
    let Some(root) = source.resolved_log_dir() else {
        return Vec::new();
    };
    let matched = collect_matched_files(&root, source.effective_file_pattern(), status);
    let mut seen = HashSet::new();
    let mut files = Vec::new();
    for item in matched {
        let session_id = infer_agy_session_id(&item);
        if seen.insert(session_id.clone()) {
            files.push((session_id, item.path));
        }
    }
    files
}

/// Collects matched files for a Claude custom source.
pub(crate) fn collect_claude_files_for_source(
    source: &CustomAgentSource,
    status: &mut ScanStatus,
) -> Vec<PathBuf> {
    let Some(root) = source.resolved_log_dir() else {
        return Vec::new();
    };
    let matched = collect_matched_files(&root, source.effective_file_pattern(), status);
    let mut seen = HashSet::new();
    let mut files = Vec::new();
    for item in matched {
        let key = item.path.canonicalize().unwrap_or_else(|_| item.path.clone());
        if seen.insert(key) {
            files.push(item.path);
        }
    }
    files
}

/// Collects matched rollout files for a Codex custom source (deduplicating `.jsonl` / `.jsonl.zst` siblings).
pub(crate) fn collect_codex_files_for_source(
    source: &CustomAgentSource,
    status: &mut ScanStatus,
) -> Vec<PathBuf> {
    let Some(root) = source.resolved_log_dir() else {
        return Vec::new();
    };
    let matched = collect_matched_files(&root, source.effective_file_pattern(), status);
    let mut raw_paths: Vec<PathBuf> = matched.into_iter().map(|m| m.path).collect();
    raw_paths.sort();
    raw_paths.dedup();
    codex_rollout_file::dedupe_siblings(raw_paths)
}

/// Preview helper called from Settings -> App Config "Test Scan".
pub fn preview_source(source: &CustomAgentSource) -> CustomAgentScanPreview {
    let effective_pattern = source.effective_file_pattern().to_string();
    if source.normalized_app_name().is_none() {
        return CustomAgentScanPreview {
            exists: false,
            resolved_dir: source.log_dir.trim().to_string(),
            effective_pattern,
            matched_files: 0,
            sample_paths: Vec::new(),
            index_found: false,
            error: Some(
                "Invalid app name: must be non-empty and different from built-in app IDs"
                    .to_string(),
            ),
        };
    }

    let Some(root) = source.resolved_log_dir() else {
        return CustomAgentScanPreview {
            exists: false,
            resolved_dir: String::new(),
            effective_pattern,
            matched_files: 0,
            sample_paths: Vec::new(),
            index_found: false,
            error: Some("Log directory is empty".to_string()),
        };
    };

    let resolved_dir = root.to_string_lossy().into_owned();
    if !root.exists() {
        return CustomAgentScanPreview {
            exists: false,
            resolved_dir,
            effective_pattern,
            matched_files: 0,
            sample_paths: Vec::new(),
            index_found: false,
            error: Some("Directory does not exist".to_string()),
        };
    }
    if !root.is_dir() {
        return CustomAgentScanPreview {
            exists: false,
            resolved_dir,
            effective_pattern,
            matched_files: 0,
            sample_paths: Vec::new(),
            index_found: false,
            error: Some("Path is not a directory".to_string()),
        };
    }

    let index_found = source
        .resolved_index_file()
        .is_some_and(|path| path.is_file());

    let mut status = ScanStatus::default();
    let (matched_files, sample_paths) = match source.parser_type {
        CustomAgentParserType::Agy => {
            let files = collect_agy_files_for_source(source, &mut status);
            let total = files.len();
            let samples = files
                .into_iter()
                .take(PREVIEW_SAMPLE_LIMIT)
                .map(|(_, path)| rel_display(&root, &path))
                .collect();
            (total, samples)
        }
        CustomAgentParserType::Claude => {
            let files = collect_claude_files_for_source(source, &mut status);
            let total = files.len();
            let samples = files
                .into_iter()
                .take(PREVIEW_SAMPLE_LIMIT)
                .map(|path| rel_display(&root, &path))
                .collect();
            (total, samples)
        }
        CustomAgentParserType::Codex => {
            let files = collect_codex_files_for_source(source, &mut status);
            let total = files.len();
            let samples = files
                .into_iter()
                .take(PREVIEW_SAMPLE_LIMIT)
                .map(|path| rel_display(&root, &path))
                .collect();
            (total, samples)
        }
    };
    CustomAgentScanPreview {
        exists: true,
        resolved_dir,
        effective_pattern,
        matched_files,
        sample_paths,
        index_found,
        error: status
            .incomplete
            .then(|| "Some subdirectories could not be read".to_string()),
    }
}

fn rel_display(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

fn file_mtime_millis(path: &Path) -> Option<i64> {
    fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .and_then(|d| i64::try_from(d.as_millis()).ok())
}

fn parse_row_timestamp_millis(row: &Value) -> Option<i64> {
    let raw = row
        .get("created_at")
        .or_else(|| row.get("timestamp"))
        .or_else(|| row.get("createdAt"))?;
    if let Some(s) = raw.as_str() {
        return chrono::DateTime::parse_from_rfc3339(s)
            .ok()
            .map(|dt| dt.timestamp_millis());
    }
    raw.as_i64().and_then(normalize_ts_millis)
}

fn apply_index_enrichment(meta: &mut SessionMeta, index: &HashMap<String, IndexEntry>, path: &Path) {
    let entry = index.get(&meta.session_id).or_else(|| {
        path.file_stem()
            .and_then(|s| s.to_str())
            .and_then(|stem| index.get(stem))
    });
    let Some(entry) = entry else {
        return;
    };
    if let Some(title) = entry
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        meta.title = Some(truncate_summary(title, TITLE_MAX_CHARS));
    }
    if meta.project_dir.is_none() {
        if let Some(project) = entry
            .project
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            meta.project_dir = Some(project.to_string());
        }
    }
    if let Some(updated_ms) = entry.updated_at.and_then(normalize_ts_millis) {
        meta.last_active_at = Some(meta.last_active_at.map_or(updated_ms, |prev| prev.max(updated_ms)));
    }
}

pub(crate) fn scan_source_with_status(
    source: &CustomAgentSource,
    status: &mut ScanStatus,
) -> Vec<SessionMeta> {
    let Some(app_name) = source.normalized_app_name() else {
        return Vec::new();
    };
    let index_path = source.resolved_index_file();
    let index = load_optional_index(index_path.as_deref());
    let mut sessions = Vec::new();

    match source.parser_type {
        CustomAgentParserType::Agy => {
            for (session_id, path) in collect_agy_files_for_source(source, status) {
                let Ok(rows) = agy::records(&path) else {
                    continue;
                };
                if rows.is_empty() {
                    continue;
                }
                let prompt = agy::first_prompt(&rows).map(str::to_string);
                let first_ts = rows.iter().find_map(parse_row_timestamp_millis);
                let last_ts = rows.iter().rev().find_map(parse_row_timestamp_millis);
                let mtime = file_mtime_millis(&path);
                let created_at = first_ts.or(mtime);
                let last_active_at = last_ts.or(mtime).or(created_at);

                let mut meta = SessionMeta {
                    provider_id: app_name.to_string(),
                    session_id,
                    title: prompt.as_deref().map(|s| truncate_summary(s, TITLE_MAX_CHARS)),
                    summary: prompt.as_deref().map(|s| truncate_summary(s, 160)),
                    project_dir: None,
                    created_at,
                    last_active_at,
                    source_path: Some(path.to_string_lossy().into_owned()),
                    resume_command: None,
                };
                apply_index_enrichment(&mut meta, &index, &path);
                sessions.push(meta);
            }
        }
        CustomAgentParserType::Claude => {
            for path in collect_claude_files_for_source(source, status) {
                let Ok(Some(mut meta)) = claude::scan_session_file(&path) else {
                    continue;
                };
                meta.provider_id = app_name.to_string();
                meta.source_path = Some(path.to_string_lossy().into_owned());
                meta.resume_command = None;
                apply_index_enrichment(&mut meta, &index, &path);
                sessions.push(meta);
            }
        }
        CustomAgentParserType::Codex => {
            for path in collect_codex_files_for_source(source, status) {
                let Ok(Some(mut meta)) = codex::scan_session_file(&path) else {
                    continue;
                };
                meta.provider_id = app_name.to_string();
                meta.source_path = Some(path.to_string_lossy().into_owned());
                meta.resume_command = None;
                apply_index_enrichment(&mut meta, &index, &path);
                sessions.push(meta);
            }
        }
    }

    sessions
}

fn enabled_valid_sources() -> Vec<CustomAgentSource> {
    crate::settings::get_custom_agent_sources()
        .into_iter()
        .filter(|s| s.enabled && s.is_valid())
        .collect()
}

/// Scans all enabled custom agent sources; returns `(sessions, complete_provider_ids)`.
pub(crate) fn scan_all_custom_sessions() -> (Vec<SessionMeta>, HashSet<String>) {
    scan_custom_sources(&enabled_valid_sources())
}

pub(crate) fn scan_custom_sources(
    sources: &[CustomAgentSource],
) -> (Vec<SessionMeta>, HashSet<String>) {
    let mut sessions = Vec::new();
    let mut seen_keys: HashSet<(String, String)> = HashSet::new();
    let mut provider_complete: HashMap<String, bool> = HashMap::new();

    for source in sources {
        let Some(app_name) = source.normalized_app_name() else {
            continue;
        };
        let mut status = ScanStatus::default();
        let found = scan_source_with_status(source, &mut status);
        let entry = provider_complete.entry(app_name.to_string()).or_insert(true);
        if status.incomplete {
            *entry = false;
        }
        for meta in found {
            let dedup_path = meta
                .source_path
                .clone()
                .unwrap_or_else(|| meta.session_id.clone());
            if seen_keys.insert((meta.provider_id.clone(), dedup_path)) {
                sessions.push(meta);
            }
        }
    }

    let complete = provider_complete
        .into_iter()
        .filter_map(|(provider, ok)| ok.then_some(provider))
        .collect();
    (sessions, complete)
}

pub fn scan_sessions_for_provider(provider_id: &str) -> Vec<SessionMeta> {
    let sources: Vec<CustomAgentSource> = enabled_valid_sources()
        .into_iter()
        .filter(|s| s.normalized_app_name() == Some(provider_id))
        .collect();
    scan_custom_sources(&sources).0
}

pub fn is_custom_provider(provider_id: &str) -> bool {
    enabled_valid_sources()
        .iter()
        .any(|s| s.normalized_app_name() == Some(provider_id))
}

pub fn session_roots_for(provider_id: &str) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for source in enabled_valid_sources() {
        if source.normalized_app_name() == Some(provider_id) {
            if let Some(dir) = source.resolved_log_dir() {
                if !roots.contains(&dir) {
                    roots.push(dir);
                }
            }
        }
    }
    roots
}

fn find_source_for_path<'a>(
    sources: &'a [CustomAgentSource],
    provider_id: &str,
    path: &Path,
) -> Option<&'a CustomAgentSource> {
    let canonical_target = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let mut best: Option<(usize, &'a CustomAgentSource)> = None;

    for source in sources {
        if source.normalized_app_name() != Some(provider_id) {
            continue;
        }
        let Some(root) = source.resolved_log_dir() else {
            continue;
        };
        let canonical_root = root.canonicalize().unwrap_or(root);
        if canonical_target.starts_with(&canonical_root) {
            let depth_score = canonical_root.components().count();
            if best.is_none_or(|(best_score, _)| depth_score > best_score) {
                best = Some((depth_score, source));
            }
        }
    }

    best.map(|(_, source)| source)
}

pub fn load_messages(provider_id: &str, path: &Path) -> Result<Vec<SessionMessage>, String> {
    let sources = enabled_valid_sources();
    load_messages_with_sources(&sources, provider_id, path)
}

fn load_messages_with_sources(
    sources: &[CustomAgentSource],
    provider_id: &str,
    path: &Path,
) -> Result<Vec<SessionMessage>, String> {
    let source = find_source_for_path(sources, provider_id, path)
        .ok_or_else(|| format!("Unsupported provider or path outside custom root: {provider_id}"))?;
    match source.parser_type {
        CustomAgentParserType::Agy => agy::load_messages(path),
        CustomAgentParserType::Claude => claude::load_messages(path),
        CustomAgentParserType::Codex => codex::load_messages(path),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn pattern_matcher_handles_agy_claude_and_codex_layouts() {
        let dir = tempdir().expect("tempdir");

        // 1. AGY without .system_generated (direct logs/)
        let agy_root = dir.path().join("agy_direct");
        let agy_session_dir = agy_root.join("10f8428d-330a-4509-af5a-4886f16ebaff").join("logs");
        fs::create_dir_all(&agy_session_dir).unwrap();
        fs::write(
            agy_session_dir.join("transcript_full.jsonl"),
            "{\"type\":\"USER_INPUT\",\"created_at\":\"2026-12-21T06:35:59Z\",\"content\":\"hello agy\"}\n",
        )
        .unwrap();
        fs::write(
            agy_session_dir.join("transcript.jsonl"),
            "{\"type\":\"USER_INPUT\",\"timestamp\":\"2026-12-24T01:00:00Z\",\"content\":\"compact\"}\n",
        )
        .unwrap();
        fs::write(
            agy_root.join("sessions.json"),
            "[{\"chatId\":\"10f8428d-330a-4509-af5a-4886f16ebaff\",\"title\":\"Custom Title\",\"project\":\"/work/app\",\"updatedAt\":1798074000}]",
        )
        .unwrap();

        let agy_source = CustomAgentSource {
            id: "s-agy".into(),
            app_name: "my-agent".into(),
            provider_name: None,
            parser_type: CustomAgentParserType::Agy,
            log_dir: agy_root.to_string_lossy().into_owned(),
            file_pattern: Some("{sessionId}/logs/transcript_full.jsonl, {sessionId}/logs/transcript.jsonl".into()),
            index_file: Some("sessions.json".into()),
            enabled: true,
        };
        assert_eq!(agy_source.effective_provider_name(), "my-agent-agy");

        let preview = preview_source(&agy_source);
        assert!(preview.exists);
        assert!(preview.index_found);
        assert_eq!(preview.matched_files, 1);
        assert!(preview.sample_paths[0].ends_with("transcript_full.jsonl"));

        let mut status = ScanStatus::default();
        let agy_sessions = scan_source_with_status(&agy_source, &mut status);
        assert_eq!(agy_sessions.len(), 1);
        assert_eq!(agy_sessions[0].provider_id, "my-agent");
        assert_eq!(agy_sessions[0].title.as_deref(), Some("Custom Title"));
        assert_eq!(agy_sessions[0].project_dir.as_deref(), Some("/work/app"));
        assert_eq!(
            agy_sessions[0].created_at,
            Some(
                chrono::DateTime::parse_from_rfc3339("2026-12-21T06:35:59Z")
                    .unwrap()
                    .timestamp_millis()
            )
        );

        // 2. Claude flat layout (no projects/<project>/ layer)
        let claude_root = dir.path().join("claude_flat");
        fs::create_dir_all(&claude_root).unwrap();
        fs::write(
            claude_root.join("sess-claude-1.jsonl"),
            "{\"type\":\"user\",\"sessionId\":\"sess-claude-1\",\"cwd\":\"/work/cl\",\"timestamp\":\"2026-12-24T01:05:00Z\",\"message\":{\"role\":\"user\",\"content\":\"hello claude\"}}\n",
        )
        .unwrap();

        let claude_source = CustomAgentSource {
            id: "s-claude".into(),
            app_name: "my-agent".into(),
            provider_name: None,
            parser_type: CustomAgentParserType::Claude,
            log_dir: claude_root.to_string_lossy().into_owned(),
            file_pattern: Some("*.jsonl".into()),
            index_file: None,
            enabled: true,
        };
        assert_eq!(claude_source.effective_provider_name(), "my-agent-claude");

        // 3. Codex date-dir layout without `sessions/` layer (YYYY/MM/DD/*.jsonl)
        let codex_root = dir.path().join("codex_dates");
        let codex_day = codex_root.join("2026").join("12").join("24");
        fs::create_dir_all(&codex_day).unwrap();
        fs::write(
            codex_day.join("rollout-2026-12-24T01-10-00-019d0000-0000-7000-8000-000000000001.jsonl"),
            "{\"timestamp\":\"2026-12-24T01:10:00Z\",\"type\":\"session_meta\",\"payload\":{\"id\":\"019d0000-0000-7000-8000-000000000001\",\"cwd\":\"/work/cx\"}}\n{\"timestamp\":\"2026-12-24T01:10:01Z\",\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":\"hello codex\"}}\n",
        )
        .unwrap();

        let codex_source = CustomAgentSource {
            id: "s-codex".into(),
            app_name: "my-agent".into(),
            provider_name: None,
            parser_type: CustomAgentParserType::Codex,
            log_dir: codex_root.to_string_lossy().into_owned(),
            file_pattern: Some("*/*/*/*.jsonl, */*/*/*.jsonl.zst".into()),
            index_file: None,
            enabled: true,
        };
        assert_eq!(codex_source.effective_provider_name(), "my-agent-codex");

        // Aggregate all three under one app_name ("my-agent")
        let all_sources = vec![agy_source, claude_source, codex_source];
        let (sessions, complete) = scan_custom_sources(&all_sources);
        assert_eq!(sessions.len(), 3);
        assert!(sessions.iter().all(|s| s.provider_id == "my-agent"));
        assert!(complete.contains("my-agent"));

        // Verify load_messages dispatches to each underlying parser cleanly
        for meta in &sessions {
            let path = Path::new(meta.source_path.as_deref().unwrap());
            let messages = load_messages_with_sources(&all_sources, "my-agent", path)
                .expect("load messages");
            assert!(!messages.is_empty());
        }
    }

    #[test]
    fn rejects_builtin_app_name_collisions() {
        let bad = CustomAgentSource {
            id: "bad-1".into(),
            app_name: "Claude".into(),
            provider_name: None,
            parser_type: CustomAgentParserType::Claude,
            log_dir: "/tmp/does-not-matter".into(),
            file_pattern: None,
            index_file: None,
            enabled: true,
        };
        assert!(!bad.is_valid());
        let preview = preview_source(&bad);
        assert!(preview.error.is_some());
    }
}
