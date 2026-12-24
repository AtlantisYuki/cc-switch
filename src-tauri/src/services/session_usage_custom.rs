//! Incremental token and cost usage sync for user-configured custom agent log sources.
//!
//! Each enabled `CustomAgentSource` writes rows into `proxy_request_logs` under:
//! - `app_type`: `source.app_name` (aggregates multiple sources with the same app tag)
//! - `provider_id`: `source.effective_provider_name()` (defaults to `{app_name}-{parser_type}`,
//!   so provider breakdown & request logs distinguish e.g. `my-agent-agy` vs `my-agent-claude`)
//! - `model` / `request_model`: the actual model ID recorded by each step/message,
//!   priced via the shared `model_pricing` table
//! - `data_source`: `"custom_session"`

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::Path;
use std::time::SystemTime;

use rusqlite::{params, OptionalExtension};
use rust_decimal::Decimal;
use serde_json::Value;

use crate::database::{lock_conn, Database};
use crate::error::AppError;
use crate::proxy::usage::calculator::{CostCalculator, ModelPricing};
use crate::proxy::usage::parser::TokenUsage;
use crate::session_manager::providers::agy::{self, model_from_settings_change};
use crate::session_manager::providers::custom_agent;
use crate::session_manager::providers::utils::ScanStatus;
use crate::settings::{CustomAgentParserType, CustomAgentSource};

use super::session_usage::{metadata_modified_nanos, SessionSyncResult, SyncCursors};
use super::session_usage_codex::{sync_codex_files_with_target, CodexSyncTarget};
use super::sql_helpers::INPUT_TOKEN_SEMANTICS_FRESH;
use super::usage_stats::find_model_pricing;

pub(crate) const CUSTOM_SESSION_DATA_SOURCE: &str = "custom_session";

/// Entrypoint called by `session_usage::sync_all_unlocked`.
pub(crate) fn sync_custom_agent_usage_with_cursors(
    db: &Database,
    cursors: &SyncCursors,
) -> Result<SessionSyncResult, AppError> {
    let sources: Vec<CustomAgentSource> = crate::settings::get_custom_agent_sources()
        .into_iter()
        .filter(|s| s.enabled && s.is_valid())
        .collect();
    sync_custom_sources_with_cursors(db, cursors, &sources)
}

pub(crate) fn sync_custom_sources_with_cursors(
    db: &Database,
    cursors: &SyncCursors,
    sources: &[CustomAgentSource],
) -> Result<SessionSyncResult, AppError> {
    let mut total = SessionSyncResult::default();
    for source in sources {
        if !source.enabled || !source.is_valid() {
            continue;
        }
        let Some(app_name) = source.normalized_app_name() else {
            continue;
        };
        let provider_name = source.effective_provider_name();
        let source_id = source.id.trim();

        match source.parser_type {
            CustomAgentParserType::Agy => {
                let mut status = ScanStatus::default();
                let files = custom_agent::collect_agy_files_for_source(source, &mut status);
                for (session_id, path) in files {
                    total.files_scanned = total.files_scanned.saturating_add(1);
                    match sync_agy_file(
                        db,
                        cursors,
                        source_id,
                        app_name,
                        &provider_name,
                        &session_id,
                        &path,
                    ) {
                        Ok((imported, skipped)) => {
                            total.imported = total.imported.saturating_add(imported);
                            total.skipped = total.skipped.saturating_add(skipped);
                        }
                        Err(err) => {
                            total.errors.push(format!(
                                "Custom AGY ({provider_name}) {}: {err}",
                                path.display()
                            ));
                        }
                    }
                }
            }
            CustomAgentParserType::Claude => {
                let mut status = ScanStatus::default();
                let files = custom_agent::collect_claude_files_for_source(source, &mut status);
                for path in files {
                    total.files_scanned = total.files_scanned.saturating_add(1);
                    match sync_claude_file(
                        db,
                        cursors,
                        source_id,
                        app_name,
                        &provider_name,
                        &path,
                    ) {
                        Ok((imported, skipped)) => {
                            total.imported = total.imported.saturating_add(imported);
                            total.skipped = total.skipped.saturating_add(skipped);
                        }
                        Err(err) => {
                            total.errors.push(format!(
                                "Custom Claude ({provider_name}) {}: {err}",
                                path.display()
                            ));
                        }
                    }
                }
            }
            CustomAgentParserType::Codex => {
                let mut status = ScanStatus::default();
                let files = custom_agent::collect_codex_files_for_source(source, &mut status);
                if files.is_empty() {
                    continue;
                }
                let req_prefix = format!("custom:{source_id}:codex");
                let cur_prefix = format!("custom:{source_id}:");
                let target = CodexSyncTarget {
                    app_type: app_name,
                    provider_id: &provider_name,
                    data_source: CUSTOM_SESSION_DATA_SOURCE,
                    request_id_prefix: &req_prefix,
                    cursor_prefix: Some(&cur_prefix),
                };
                match sync_codex_files_with_target(db, cursors, &files, target) {
                    Ok(part) => total.merge(part),
                    Err(err) => {
                        total
                            .errors
                            .push(format!("Custom Codex ({provider_name}): {err}"));
                    }
                }
            }
        }
    }
    Ok(total)
}

fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn parse_timestamp_secs(value: Option<&Value>) -> i64 {
    if let Some(raw) = value {
        if let Some(s) = raw.as_str() {
            if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
                return dt.timestamp();
            }
        }
        if let Some(n) = raw.as_i64() {
            if n > 10_000_000_000 {
                return n / 1000;
            }
            if n > 0 {
                return n;
            }
        }
    }
    now_unix_secs()
}

fn agy_model_id_of(display: &str) -> String {
    let trimmed = display.trim();
    if !trimmed.contains(' ') {
        return trimmed.to_string();
    }
    trimmed
        .to_ascii_lowercase()
        .replace(" (", "-")
        .replace(['(', ')'], "")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("-")
}

fn calculate_fresh_costs(
    conn: &rusqlite::Connection,
    pricing_cache: &mut HashMap<String, Option<ModelPricing>>,
    model: &str,
    tokens: [u32; 4],
) -> [String; 5] {
    let [input, output, cache_read, cache_creation] = tokens;
    let usage = TokenUsage {
        input_tokens: input,
        output_tokens: output,
        cache_read_tokens: cache_read,
        cache_creation_tokens: cache_creation,
        cache_creation_1h_tokens: 0,
        model: Some(model.to_string()),
        message_id: None,
    };
    let pricing = pricing_cache
        .entry(model.to_string())
        .or_insert_with(|| find_model_pricing(conn, model));
    let Some(pricing) = pricing.as_ref() else {
        return std::array::from_fn(|_| "0".to_string());
    };
    let cost = CostCalculator::calculate_with_cache_semantics(&usage, pricing, Decimal::ONE, false);
    [
        cost.input_cost,
        cost.output_cost,
        cost.cache_read_cost,
        cost.cache_creation_cost,
        cost.total_cost,
    ]
    .map(|v| v.to_string())
}

fn is_deduped_or_existing(
    conn: &rusqlite::Connection,
    request_id: &str,
) -> Result<bool, AppError> {
    let tombstone: Option<i64> = conn
        .prepare_cached(
            "SELECT 1 FROM session_usage_dedup WHERE data_source = ?1 AND request_id = ?2 LIMIT 1",
        )?
        .query_row(params![CUSTOM_SESSION_DATA_SOURCE, request_id], |row| {
            row.get(0)
        })
        .optional()?;
    if tombstone.is_some() {
        return Ok(true);
    }
    let existing: Option<i64> = conn
        .prepare_cached("SELECT 1 FROM proxy_request_logs WHERE request_id = ?1 LIMIT 1")?
        .query_row([request_id], |row| row.get(0))
        .optional()?;
    Ok(existing.is_some())
}

fn record_tombstone(
    conn: &rusqlite::Connection,
    request_id: &str,
) -> Result<(), AppError> {
    conn.prepare_cached(
        "INSERT OR IGNORE INTO session_usage_dedup (data_source, request_id, semantic_id, has_entry_id) VALUES (?1, ?2, ?2, 1)",
    )?
    .execute(params![CUSTOM_SESSION_DATA_SOURCE, request_id])?;
    Ok(())
}

fn upsert_byte_cursor(
    conn: &rusqlite::Connection,
    cursor_key: &str,
    last_modified: i64,
    byte_offset: i64,
) -> Result<(), AppError> {
    let now = now_unix_secs();
    conn.prepare_cached(
        "INSERT OR REPLACE INTO session_log_sync
             (file_path, last_modified, last_line_offset, last_synced_at, last_byte_offset, reasoning_effort_synced)
         VALUES (?1, ?2, 0, ?3, ?4, 1)",
    )?
    .execute(params![cursor_key, last_modified, now, byte_offset])?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn sync_agy_file(
    db: &Database,
    cursors: &SyncCursors,
    source_id: &str,
    app_name: &str,
    provider_name: &str,
    session_id: &str,
    path: &Path,
) -> Result<(u32, u32), AppError> {
    let metadata = fs::metadata(path)
        .map_err(|e| AppError::Config(format!("Cannot stat AGY transcript: {e}")))?;
    let file_modified = metadata_modified_nanos(&metadata);
    let file_size = i64::try_from(metadata.len()).unwrap_or(i64::MAX);
    let cursor_key = format!("custom:{source_id}:{}", path.to_string_lossy());

    if let Some(cursor) = cursors.get(&cursor_key) {
        if cursor.last_modified == file_modified && cursor.last_byte_offset == Some(file_size) {
            return Ok((0, 0));
        }
    }

    let rows = agy::records(path).map_err(AppError::Config)?;
    let conn = lock_conn!(db.conn);
    let tx = conn.unchecked_transaction()?;
    let mut pricing_cache: HashMap<String, Option<ModelPricing>> = HashMap::new();
    let mut active_model: Option<String> = None;
    let mut imported = 0u32;
    let mut skipped = 0u32;

    for (row_idx, row) in rows.iter().enumerate() {
        if row["type"] == "USER_INPUT" {
            if let Some(changed) = row["content"]
                .as_str()
                .and_then(model_from_settings_change)
            {
                active_model = Some(changed);
            }
        }
        if row["type"] != "PLANNER_RESPONSE" || row["status"] != "DONE" {
            continue;
        }
        let tokens = [
            "input_tokens",
            "output_tokens",
            "cache_read_tokens",
            "cache_write_tokens",
        ]
        .map(|k| {
            row[k]
                .as_u64()
                .and_then(|v| u32::try_from(v).ok())
                .unwrap_or(0)
        });
        if tokens.iter().all(|&v| v == 0) {
            continue;
        }

        let step_key = row["step_index"]
            .as_u64()
            .map(|n| n.to_string())
            .unwrap_or_else(|| row_idx.to_string());
        let request_id = format!("custom:{source_id}:agy:{session_id}:{step_key}");
        if is_deduped_or_existing(&tx, &request_id)? {
            skipped = skipped.saturating_add(1);
            continue;
        }

        let raw_display = row["model"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| active_model.clone())
            .unwrap_or_else(|| "unknown".to_string());
        let raw_id = agy_model_id_of(&raw_display);
        let (model_id, effort_from_model) =
            match crate::live::project::agy::split_effort_marker(&raw_id) {
                Some((base, effort)) => (base.to_string(), Some(effort.to_string())),
                None => (raw_id, None),
            };
        let reasoning_effort = row
            .get("reasoning_effort")
            .or_else(|| row.get("effort"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or(effort_from_model);

        let created_at = parse_timestamp_secs(row.get("timestamp"));
        let [input_cost, output_cost, cache_read_cost, cache_creation_cost, total_cost] =
            calculate_fresh_costs(&tx, &mut pricing_cache, &model_id, tokens);

        let inserted = tx
            .prepare_cached(
                "INSERT OR IGNORE INTO proxy_request_logs (
                    request_id, provider_id, app_type, model, request_model,
                    input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens,
                    input_cost_usd, output_cost_usd, cache_read_cost_usd, cache_creation_cost_usd, total_cost_usd,
                    latency_ms, status_code, error_message, session_id,
                    provider_type, is_streaming, cost_multiplier, created_at, data_source,
                    input_token_semantics, reasoning_effort
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, 0, 200, NULL, ?15, ?16, 1, '1', ?17, ?18, ?19, ?20)",
            )?
            .execute(params![
                request_id,
                provider_name,
                app_name,
                model_id,
                raw_display,
                tokens[0],
                tokens[1],
                tokens[2],
                tokens[3],
                input_cost,
                output_cost,
                cache_read_cost,
                cache_creation_cost,
                total_cost,
                session_id,
                CUSTOM_SESSION_DATA_SOURCE,
                created_at,
                CUSTOM_SESSION_DATA_SOURCE,
                INPUT_TOKEN_SEMANTICS_FRESH,
                reasoning_effort,
            ])?;
        if inserted > 0 {
            record_tombstone(&tx, &request_id)?;
            imported = imported.saturating_add(1);
        } else {
            skipped = skipped.saturating_add(1);
        }
    }

    upsert_byte_cursor(&tx, &cursor_key, file_modified, file_size)?;
    tx.commit()?;
    Ok((imported, skipped))
}

struct ClaudeParsedEntry {
    request_id: String,
    model: String,
    tokens: [u32; 4],
    created_at: i64,
    session_id: Option<String>,
    reasoning_effort: Option<String>,
}

fn sync_claude_file(
    db: &Database,
    cursors: &SyncCursors,
    source_id: &str,
    app_name: &str,
    provider_name: &str,
    path: &Path,
) -> Result<(u32, u32), AppError> {
    let metadata = fs::metadata(path)
        .map_err(|e| AppError::Config(format!("Cannot stat Claude JSONL: {e}")))?;
    let file_modified = metadata_modified_nanos(&metadata);
    let file_size = i64::try_from(metadata.len()).unwrap_or(i64::MAX);
    let cursor_key = format!("custom:{source_id}:{}", path.to_string_lossy());

    let start_offset: u64 = match cursors.get(&cursor_key) {
        Some(cursor)
            if cursor.last_modified == file_modified
                && cursor.last_byte_offset == Some(file_size) =>
        {
            return Ok((0, 0));
        }
        Some(cursor) => {
            let prev = cursor.last_byte_offset.unwrap_or(0).max(0) as u64;
            if prev <= metadata.len() {
                prev
            } else {
                0
            }
        }
        None => 0,
    };

    let mut file = File::open(path)
        .map_err(|e| AppError::Config(format!("Cannot open Claude JSONL: {e}")))?;
    if start_offset > 0 {
        file.seek(SeekFrom::Start(start_offset))
            .map_err(|e| AppError::Config(format!("Cannot seek Claude JSONL: {e}")))?;
    }
    let mut reader = BufReader::new(file);
    let mut buf = Vec::new();
    let mut offset = start_offset;
    let mut committed_offset = start_offset;
    let mut order: Vec<String> = Vec::new();
    let mut entries: HashMap<String, ClaudeParsedEntry> = HashMap::new();
    let fallback_session_id = path
        .file_stem()
        .and_then(|s| s.to_str())
        .map(str::to_string);

    loop {
        buf.clear();
        let line_start = offset;
        let read = reader
            .read_until(b'\n', &mut buf)
            .map_err(|e| AppError::Config(format!("Cannot read Claude JSONL: {e}")))?;
        if read == 0 {
            break;
        }
        let ends_newline = buf.last() == Some(&b'\n');
        let parsed_val: Result<Value, _> = serde_json::from_slice(&buf);
        if !ends_newline && parsed_val.is_err() {
            // Live writer may still be flushing the final line; leave cursor before it.
            break;
        }
        offset = offset.saturating_add(read as u64);
        committed_offset = offset;

        let Ok(value) = parsed_val else {
            continue;
        };
        if value.get("type").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let Some(message) = value.get("message") else {
            continue;
        };
        let Some(usage) = message.get("usage") else {
            continue;
        };
        let model = message
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|m| !m.is_empty() && *m != "<synthetic>")
            .map(str::to_string);
        let Some(model) = model else {
            continue;
        };

        let tokens = [
            "input_tokens",
            "output_tokens",
            "cache_read_input_tokens",
            "cache_creation_input_tokens",
        ]
        .map(|k| {
            usage
                .get(k)
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
                .unwrap_or(0)
        });
        if tokens.iter().all(|&v| v == 0) {
            continue;
        }

        let msg_key = message
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("off:{line_start}"));
        let request_id = format!("custom:{source_id}:claude:{msg_key}");
        let created_at = parse_timestamp_secs(value.get("timestamp"));
        let session_id = value
            .get("sessionId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| fallback_session_id.clone());
        let reasoning_effort = ["perTurnEffort", "effort"]
            .iter()
            .filter_map(|k| value.get(*k).and_then(Value::as_str))
            .map(str::trim)
            .find(|s| !s.is_empty())
            .map(str::to_string);

        if !entries.contains_key(&request_id) {
            order.push(request_id.clone());
        }
        entries.insert(
            request_id.clone(),
            ClaudeParsedEntry {
                request_id,
                model,
                tokens,
                created_at,
                session_id,
                reasoning_effort,
            },
        );
    }

    let conn = lock_conn!(db.conn);
    let tx = conn.unchecked_transaction()?;
    let mut pricing_cache: HashMap<String, Option<ModelPricing>> = HashMap::new();
    let mut imported = 0u32;
    let mut skipped = 0u32;

    for key in order {
        let Some(entry) = entries.remove(&key) else {
            continue;
        };
        if is_deduped_or_existing(&tx, &entry.request_id)? {
            skipped = skipped.saturating_add(1);
            continue;
        }
        let [input_cost, output_cost, cache_read_cost, cache_creation_cost, total_cost] =
            calculate_fresh_costs(&tx, &mut pricing_cache, &entry.model, entry.tokens);

        let inserted = tx
            .prepare_cached(
                "INSERT OR IGNORE INTO proxy_request_logs (
                    request_id, provider_id, app_type, model, request_model,
                    input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens,
                    input_cost_usd, output_cost_usd, cache_read_cost_usd, cache_creation_cost_usd, total_cost_usd,
                    latency_ms, status_code, error_message, session_id,
                    provider_type, is_streaming, cost_multiplier, created_at, data_source,
                    input_token_semantics, reasoning_effort
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, 0, 200, NULL, ?15, ?16, 1, '1', ?17, ?18, ?19, ?20)",
            )?
            .execute(params![
                entry.request_id,
                provider_name,
                app_name,
                entry.model,
                entry.model,
                entry.tokens[0],
                entry.tokens[1],
                entry.tokens[2],
                entry.tokens[3],
                input_cost,
                output_cost,
                cache_read_cost,
                cache_creation_cost,
                total_cost,
                entry.session_id,
                CUSTOM_SESSION_DATA_SOURCE,
                entry.created_at,
                CUSTOM_SESSION_DATA_SOURCE,
                INPUT_TOKEN_SEMANTICS_FRESH,
                entry.reasoning_effort,
            ])?;
        if inserted > 0 {
            record_tombstone(&tx, &entry.request_id)?;
            imported = imported.saturating_add(1);
        } else {
            skipped = skipped.saturating_add(1);
        }
    }

    upsert_byte_cursor(
        &tx,
        &cursor_key,
        file_modified,
        i64::try_from(committed_offset).unwrap_or(i64::MAX),
    )?;
    tx.commit()?;
    Ok((imported, skipped))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::session_usage::load_sync_cursors;
    use tempfile::tempdir;

    #[test]
    fn syncs_agy_claude_and_codex_under_one_app_with_separate_providers_and_models() {
        let db = Database::memory().expect("memory db");
        let dir = tempdir().expect("tempdir");

        // 1. AGY source (direct logs/ without .system_generated)
        let agy_root = dir.path().join("agy");
        let agy_logs = agy_root.join("sess-agy-1").join("logs");
        fs::create_dir_all(&agy_logs).unwrap();
        fs::write(
            agy_logs.join("transcript_full.jsonl"),
            "{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"model\":\"Gemini 3.8 Flash (High)\",\"timestamp\":\"2026-12-24T01:00:00Z\",\"input_tokens\":1000,\"output_tokens\":200,\"cache_read_tokens\":500,\"cache_write_tokens\":100}\n",
        )
        .unwrap();

        // 2. Claude source (flat *.jsonl)
        let claude_root = dir.path().join("claude");
        fs::create_dir_all(&claude_root).unwrap();
        fs::write(
            claude_root.join("sess-claude-1.jsonl"),
            "{\"type\":\"assistant\",\"sessionId\":\"sess-claude-1\",\"timestamp\":\"2026-12-24T01:05:00Z\",\"message\":{\"id\":\"msg_01\",\"model\":\"claude-opus-4-6\",\"usage\":{\"input_tokens\":800,\"output_tokens\":300,\"cache_read_input_tokens\":200,\"cache_creation_input_tokens\":50}}}\n",
        )
        .unwrap();

        // 3. Codex source (date dirs YYYY/MM/DD/*.jsonl without sessions/)
        let codex_root = dir.path().join("codex");
        let codex_day = codex_root.join("2026").join("12").join("24");
        fs::create_dir_all(&codex_day).unwrap();
        fs::write(
            codex_day.join("rollout-2026-12-24T01-10-00-019d0000-0000-7000-8000-000000000099.jsonl"),
            "{\"timestamp\":\"2026-12-24T01:10:00Z\",\"type\":\"session_meta\",\"payload\":{\"id\":\"019d0000-0000-7000-8000-000000000099\",\"cwd\":\"/tmp\"}}\n\
             {\"timestamp\":\"2026-12-24T01:10:01Z\",\"type\":\"turn_context\",\"payload\":{\"model\":\"gpt-5.4\"}}\n\
             {\"timestamp\":\"2026-12-24T01:10:02Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"info\":{\"total_token_usage\":{\"input_tokens\":1200,\"cached_input_tokens\":400,\"output_tokens\":250,\"total_tokens\":1450},\"last_token_usage\":{\"input_tokens\":1200,\"cached_input_tokens\":400,\"output_tokens\":250,\"total_tokens\":1450}}}}\n",
        )
        .unwrap();

        let sources = vec![
            CustomAgentSource {
                id: "src-agy".into(),
                app_name: "my-agent".into(),
                provider_name: None,
                parser_type: CustomAgentParserType::Agy,
                log_dir: agy_root.to_string_lossy().into_owned(),
                file_pattern: Some("{sessionId}/logs/transcript_full.jsonl".into()),
                index_file: None,
                enabled: true,
            },
            CustomAgentSource {
                id: "src-claude".into(),
                app_name: "my-agent".into(),
                provider_name: None,
                parser_type: CustomAgentParserType::Claude,
                log_dir: claude_root.to_string_lossy().into_owned(),
                file_pattern: Some("*.jsonl".into()),
                index_file: None,
                enabled: true,
            },
            CustomAgentSource {
                id: "src-codex".into(),
                app_name: "my-agent".into(),
                provider_name: None,
                parser_type: CustomAgentParserType::Codex,
                log_dir: codex_root.to_string_lossy().into_owned(),
                file_pattern: Some("*/*/*/*.jsonl".into()),
                index_file: None,
                enabled: true,
            },
        ];

        let cursors1 = load_sync_cursors(&db).unwrap();
        let res1 = sync_custom_sources_with_cursors(&db, &cursors1, &sources).unwrap();
        assert_eq!(res1.imported, 3, "errors: {:?}", res1.errors);
        assert!(res1.errors.is_empty());

        // Second sync with updated cursors is idempotent
        let cursors2 = load_sync_cursors(&db).unwrap();
        let res2 = sync_custom_sources_with_cursors(&db, &cursors2, &sources).unwrap();
        assert_eq!(res2.imported, 0);

        // Verify stored rows: single app_type, distinct provider_id per parser, exact model IDs
        let conn = db.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT app_type, provider_id, model, data_source FROM proxy_request_logs ORDER BY provider_id",
            )
            .unwrap();
        let rows: Vec<(String, String, String, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();

        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0], ("my-agent".into(), "my-agent-agy".into(), "gemini-3.8-flash-high".into(), "custom_session".into()));
        assert_eq!(rows[1], ("my-agent".into(), "my-agent-claude".into(), "claude-opus-4-6".into(), "custom_session".into()));
        assert_eq!(rows[2], ("my-agent".into(), "my-agent-codex".into(), "gpt-5.4".into(), "custom_session".into()));
    }
}
