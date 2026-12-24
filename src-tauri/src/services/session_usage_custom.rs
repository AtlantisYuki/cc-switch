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
use std::io::{BufRead, BufReader};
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

use super::session_usage::{
    assistant_message_id, estimated_first_token_ms, estimated_latency_ms, metadata_modified_nanos,
    read_chain_seed, record_api_request, record_block_timing, record_chain_node,
    resolve_request_start_ms, ApiRequests, ChainNodes, MessageTiming, SessionSyncResult,
    SyncCursors, CHAIN_SEED_BYTES, MAX_CHAIN_SEED_BYTES,
};
use super::session_usage_codex::{sync_codex_files_with_target, CodexSyncTarget};
use super::sql_helpers::INPUT_TOKEN_SEMANTICS_FRESH;
use super::usage_stats::find_model_pricing;

pub(crate) const CUSTOM_SESSION_DATA_SOURCE: &str = "custom_session";
const CUSTOM_AGY_PARSER_STATE: &str = "custom_agy_v2";
const CUSTOM_CLAUDE_PARSER_STATE: &str = "custom_claude_v2";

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
    let mut repaired_any = false;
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
                        Ok((imported, skipped, repaired)) => {
                            total.imported = total.imported.saturating_add(imported);
                            total.skipped = total.skipped.saturating_add(skipped);
                            if repaired > 0 {
                                repaired_any = true;
                            }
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
                        Ok((imported, skipped, repaired)) => {
                            total.imported = total.imported.saturating_add(imported);
                            total.skipped = total.skipped.saturating_add(skipped);
                            if repaired > 0 {
                                repaired_any = true;
                            }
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
    if repaired_any && total.imported == 0 {
        crate::usage_events::notify_log_recorded();
    }
    Ok(total)
}

fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn metadata_mtime_secs(metadata: &fs::Metadata) -> Option<i64> {
    metadata
        .modified()
        .ok()
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .and_then(|d| i64::try_from(d.as_secs()).ok())
        .filter(|&secs| secs > 0)
}

fn parse_timestamp_millis_opt(value: &Value) -> Option<i64> {
    if let Some(s) = value.as_str() {
        let trimmed = s.trim();
        if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(trimmed) {
            return Some(dt.timestamp_millis());
        }
        if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M:%S%.f") {
            return Some(naive.and_utc().timestamp_millis());
        }
        if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M:%S") {
            return Some(naive.and_utc().timestamp_millis());
        }
    }
    if let Some(n) = value.as_i64() {
        if n > 10_000_000_000 {
            return Some(n);
        }
        if n > 0 {
            return n.checked_mul(1000);
        }
    }
    None
}

fn extract_row_timestamp_millis(row: &Value) -> Option<i64> {
    row.get("created_at")
        .or_else(|| row.get("timestamp"))
        .or_else(|| row.get("createdAt"))
        .and_then(parse_timestamp_millis_opt)
}

fn extract_row_timestamp_secs(row: &Value) -> Option<i64> {
    extract_row_timestamp_millis(row).map(|ms| ms / 1000)
}

/// Estimate an AGY planner step's duration from the timestamp of the immediately following
/// non-user step (e.g. tool call `GENERIC` or `SYSTEM_MESSAGE`). When followed by `USER_INPUT`
/// or EOF, human think time would skew the duration, so return 0 (no timing).
fn estimate_agy_step_latency_ms(rows: &[Value], row_idx: usize, start_ms: Option<i64>) -> i64 {
    let Some(start_ms) = start_ms else {
        return 0;
    };
    let Some(next) = rows.get(row_idx + 1) else {
        return 0;
    };
    if next.get("type").and_then(Value::as_str) == Some("USER_INPUT") {
        return 0;
    }
    let Some(end_ms) = extract_row_timestamp_millis(next) else {
        return 0;
    };
    estimated_latency_ms(start_ms, end_ms).unwrap_or(0)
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
    cache_creation_1h_tokens: u32,
) -> [String; 5] {
    let [input, output, cache_read, cache_creation] = tokens;
    let usage = TokenUsage {
        input_tokens: input,
        output_tokens: output,
        cache_read_tokens: cache_read,
        cache_creation_tokens: cache_creation,
        cache_creation_1h_tokens: cache_creation_1h_tokens.min(cache_creation),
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
    parser_state: &str,
) -> Result<(), AppError> {
    let now = now_unix_secs();
    conn.prepare_cached(
        "INSERT OR REPLACE INTO session_log_sync
             (file_path, last_modified, last_line_offset, last_synced_at, last_byte_offset, parser_state, reasoning_effort_synced)
         VALUES (?1, ?2, 0, ?3, ?4, ?5, 1)",
    )?
    .execute(params![
        cursor_key,
        last_modified,
        now,
        byte_offset,
        parser_state
    ])?;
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
) -> Result<(u32, u32, u32), AppError> {
    let metadata = fs::metadata(path)
        .map_err(|e| AppError::Config(format!("Cannot stat AGY transcript: {e}")))?;
    let file_modified = metadata_modified_nanos(&metadata);
    let file_mtime_secs = metadata_mtime_secs(&metadata);
    let file_size = i64::try_from(metadata.len()).unwrap_or(i64::MAX);
    let cursor_key = format!("custom:{source_id}:{}", path.to_string_lossy());

    let existing_cursor = cursors.get(&cursor_key);
    let needs_repair = existing_cursor
        .is_some_and(|c| c.parser_state.as_deref() != Some(CUSTOM_AGY_PARSER_STATE));

    if let Some(cursor) = existing_cursor {
        if !needs_repair
            && cursor.last_modified == file_modified
            && cursor.last_byte_offset == Some(file_size)
        {
            return Ok((0, 0, 0));
        }
    }

    let rows = agy::records(path).map_err(AppError::Config)?;
    let conn = lock_conn!(db.conn);
    let tx = conn.unchecked_transaction()?;
    let mut pricing_cache: HashMap<String, Option<ModelPricing>> = HashMap::new();
    let mut active_model: Option<String> = None;
    let mut last_seen_ts: Option<i64> = None;
    let mut imported = 0u32;
    let mut skipped = 0u32;
    let mut repaired = 0u32;

    for (row_idx, row) in rows.iter().enumerate() {
        let row_ts_ms = extract_row_timestamp_millis(row);
        let row_ts = row_ts_ms.map(|ms| ms / 1000);
        if let Some(ts) = row_ts {
            last_seen_ts = Some(ts);
        }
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

        let created_at = row_ts
            .or(last_seen_ts)
            .or(file_mtime_secs)
            .unwrap_or_else(now_unix_secs);
        let latency_ms = estimate_agy_step_latency_ms(&rows, row_idx, row_ts_ms);

        let step_key = row["step_index"]
            .as_u64()
            .map(|n| n.to_string())
            .unwrap_or_else(|| row_idx.to_string());
        let request_id = format!("custom:{source_id}:agy:{session_id}:{step_key}");

        if is_deduped_or_existing(&tx, &request_id)? {
            if needs_repair {
                let updated = tx
                    .prepare_cached(
                        "UPDATE proxy_request_logs
                         SET created_at = ?1,
                             latency_ms = CASE WHEN ?2 > 0 THEN ?2 ELSE latency_ms END
                         WHERE request_id = ?3
                           AND data_source = ?4
                           AND (created_at != ?1 OR (?2 > 0 AND latency_ms != ?2))",
                    )?
                    .execute(params![
                        created_at,
                        latency_ms,
                        request_id,
                        CUSTOM_SESSION_DATA_SOURCE
                    ])?;
                repaired = repaired.saturating_add(updated as u32);
            } else if latency_ms > 0 {
                let updated = tx
                    .prepare_cached(
                        "UPDATE proxy_request_logs
                         SET latency_ms = ?1
                         WHERE request_id = ?2
                           AND data_source = ?3
                           AND latency_ms <= 0",
                    )?
                    .execute(params![latency_ms, request_id, CUSTOM_SESSION_DATA_SOURCE])?;
                repaired = repaired.saturating_add(updated as u32);
            }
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

        let [input_cost, output_cost, cache_read_cost, cache_creation_cost, total_cost] =
            calculate_fresh_costs(&tx, &mut pricing_cache, &model_id, tokens, 0);

        let inserted = tx
            .prepare_cached(
                "INSERT OR IGNORE INTO proxy_request_logs (
                    request_id, provider_id, app_type, model, request_model,
                    input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens,
                    input_cost_usd, output_cost_usd, cache_read_cost_usd, cache_creation_cost_usd, total_cost_usd,
                    latency_ms, status_code, error_message, session_id,
                    provider_type, is_streaming, cost_multiplier, created_at, data_source,
                    input_token_semantics, reasoning_effort
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, 200, NULL, ?16, ?17, 1, '1', ?18, ?19, ?20, ?21)",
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
                latency_ms,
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

    upsert_byte_cursor(
        &tx,
        &cursor_key,
        file_modified,
        file_size,
        CUSTOM_AGY_PARSER_STATE,
    )?;
    tx.commit()?;
    Ok((imported, skipped, repaired))
}

struct ClaudeParsedEntry {
    request_id: String,
    message_id: Option<String>,
    stop_reason: Option<String>,
    model: String,
    tokens: [u32; 4],
    cache_creation_1h_tokens: u32,
    created_at: i64,
    latency_ms: i64,
    first_token_ms: Option<i64>,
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
) -> Result<(u32, u32, u32), AppError> {
    let metadata = fs::metadata(path)
        .map_err(|e| AppError::Config(format!("Cannot stat Claude JSONL: {e}")))?;
    let file_modified = metadata_modified_nanos(&metadata);
    let file_mtime_secs = metadata_mtime_secs(&metadata);
    let file_size = i64::try_from(metadata.len()).unwrap_or(i64::MAX);
    let cursor_key = format!("custom:{source_id}:{}", path.to_string_lossy());

    let existing_cursor = cursors.get(&cursor_key);
    let needs_repair = existing_cursor
        .is_some_and(|c| c.parser_state.as_deref() != Some(CUSTOM_CLAUDE_PARSER_STATE));

    let start_offset: u64 = match existing_cursor {
        Some(cursor)
            if !needs_repair
                && cursor.last_modified == file_modified
                && cursor.last_byte_offset == Some(file_size) =>
        {
            return Ok((0, 0, 0));
        }
        Some(_) if needs_repair => 0,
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
    let mut chain = ChainNodes::new();
    let mut api_requests = ApiRequests::new();
    let mut timings: HashMap<String, MessageTiming> = HashMap::new();
    let start_byte = i64::try_from(start_offset).unwrap_or(i64::MAX);
    if start_byte > 0 {
        read_chain_seed(&mut file, start_byte, CHAIN_SEED_BYTES, |value| {
            record_chain_node(&mut chain, value);
            record_api_request(&mut api_requests, value);
            if let Some(msg_id) = assistant_message_id(value) {
                record_block_timing(&mut timings, value, msg_id);
            }
        })?;
    }
    let mut reader = BufReader::new(file);
    let mut buf = Vec::new();
    let mut offset = start_offset;
    let mut committed_offset = start_offset;
    let mut order: Vec<String> = Vec::new();
    let mut entries: HashMap<String, ClaudeParsedEntry> = HashMap::new();
    let mut last_seen_ts: Option<i64> = None;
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
        let row_ts = extract_row_timestamp_secs(&value);
        if let Some(ts) = row_ts {
            last_seen_ts = Some(ts);
        }
        record_chain_node(&mut chain, &value);
        record_api_request(&mut api_requests, &value);
        if let Some(msg_id) = assistant_message_id(&value) {
            record_block_timing(&mut timings, &value, msg_id);
        }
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
        let cache_creation_1h_tokens = usage
            .pointer("/cache_creation/ephemeral_1h_input_tokens")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(0);

        let message_id = message
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let msg_key = message_id
            .clone()
            .unwrap_or_else(|| format!("off:{line_start}"));
        let request_id = format!("custom:{source_id}:claude:{msg_key}");
        let stop_reason = message
            .get("stop_reason")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let created_at = row_ts
            .or(last_seen_ts)
            .or(file_mtime_secs)
            .unwrap_or_else(now_unix_secs);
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

        let should_replace = match entries.get(&request_id) {
            None => {
                order.push(request_id.clone());
                true
            }
            Some(existing) => {
                if stop_reason.is_some() {
                    existing.stop_reason.is_none() || tokens[1] >= existing.tokens[1]
                } else {
                    existing.stop_reason.is_none() && tokens[1] >= existing.tokens[1]
                }
            }
        };
        if should_replace {
            entries.insert(
                request_id.clone(),
                ClaudeParsedEntry {
                    request_id,
                    message_id,
                    stop_reason,
                    model,
                    tokens,
                    cache_creation_1h_tokens,
                    created_at,
                    latency_ms: 0,
                    first_token_ms: None,
                    session_id,
                    reasoning_effort,
                },
            );
        }
    }

    // Estimate latency and TTFT using the same conversation-chain rules as native Claude sync.
    let mut wider_seed: Option<(ChainNodes, ApiRequests)> = None;
    for entry in entries.values_mut() {
        let Some(msg_id) = entry.message_id.as_deref() else {
            continue;
        };
        let timing_est = timings
            .get(msg_id)
            .filter(|timing| entry.stop_reason.is_some() && timing.starts_at_first_block)
            .and_then(|timing| {
                let end_ms = timing.end_ms?;
                let start_ms =
                    resolve_request_start_ms(|id| chain.get(id), &api_requests, timing).or_else(
                        || {
                            if start_byte <= CHAIN_SEED_BYTES
                                || (timing.first_parent.is_none() && timing.request_ref.is_none())
                            {
                                return None;
                            }
                            let (wider_chain, wider_requests) =
                                wider_seed.get_or_insert_with(|| {
                                    let mut wider_chain = ChainNodes::new();
                                    let mut wider_requests = ApiRequests::new();
                                    let _ = read_chain_seed(
                                        reader.get_mut(),
                                        start_byte,
                                        MAX_CHAIN_SEED_BYTES,
                                        |value| {
                                            record_chain_node(&mut wider_chain, value);
                                            record_api_request(&mut wider_requests, value);
                                        },
                                    );
                                    (wider_chain, wider_requests)
                                });
                            resolve_request_start_ms(
                                |id| chain.get(id).or_else(|| wider_chain.get(id)),
                                wider_requests,
                                timing,
                            )
                        },
                    )?;
                let latency_ms = estimated_latency_ms(start_ms, end_ms)?;
                let first_token_ms = timing.first_output_ms.and_then(|first_output_ms| {
                    estimated_first_token_ms(start_ms, first_output_ms, latency_ms)
                });
                Some((latency_ms, first_token_ms))
            });
        if let Some((latency_ms, first_token_ms)) = timing_est {
            entry.latency_ms = latency_ms;
            entry.first_token_ms = first_token_ms;
        }
    }

    let conn = lock_conn!(db.conn);
    let tx = conn.unchecked_transaction()?;
    let mut pricing_cache: HashMap<String, Option<ModelPricing>> = HashMap::new();
    let mut imported = 0u32;
    let mut skipped = 0u32;
    let mut repaired = 0u32;

    for key in order {
        let Some(entry) = entries.remove(&key) else {
            continue;
        };
        let [input_cost, output_cost, cache_read_cost, cache_creation_cost, total_cost] =
            calculate_fresh_costs(
                &tx,
                &mut pricing_cache,
                &entry.model,
                entry.tokens,
                entry.cache_creation_1h_tokens,
            );

        if is_deduped_or_existing(&tx, &entry.request_id)? {
            if needs_repair {
                let updated = tx
                    .prepare_cached(
                        "UPDATE proxy_request_logs
                         SET created_at = ?1,
                             cache_creation_cost_usd = ?2,
                             total_cost_usd = ?3,
                             latency_ms = CASE WHEN ?4 > 0 THEN ?4 ELSE latency_ms END,
                             first_token_ms = COALESCE(?5, first_token_ms)
                         WHERE request_id = ?6
                           AND data_source = ?7
                           AND (created_at != ?1
                             OR cache_creation_cost_usd != ?2
                             OR total_cost_usd != ?3
                             OR (?4 > 0 AND latency_ms != ?4)
                             OR (?5 IS NOT NULL AND first_token_ms IS NOT ?5))",
                    )?
                    .execute(params![
                        entry.created_at,
                        cache_creation_cost,
                        total_cost,
                        entry.latency_ms,
                        entry.first_token_ms,
                        entry.request_id,
                        CUSTOM_SESSION_DATA_SOURCE
                    ])?;
                repaired = repaired.saturating_add(updated as u32);
            } else if entry.latency_ms > 0 || entry.first_token_ms.is_some() {
                let updated = tx
                    .prepare_cached(
                        "UPDATE proxy_request_logs
                         SET latency_ms = CASE WHEN ?1 > latency_ms THEN ?1 ELSE latency_ms END,
                             first_token_ms = COALESCE(first_token_ms, ?2)
                         WHERE request_id = ?3
                           AND data_source = ?4
                           AND ((?1 > latency_ms) OR (first_token_ms IS NULL AND ?2 IS NOT NULL))",
                    )?
                    .execute(params![
                        entry.latency_ms,
                        entry.first_token_ms,
                        entry.request_id,
                        CUSTOM_SESSION_DATA_SOURCE
                    ])?;
                repaired = repaired.saturating_add(updated as u32);
            }
            skipped = skipped.saturating_add(1);
            continue;
        }

        let inserted = tx
            .prepare_cached(
                "INSERT OR IGNORE INTO proxy_request_logs (
                    request_id, provider_id, app_type, model, request_model,
                    input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens,
                    input_cost_usd, output_cost_usd, cache_read_cost_usd, cache_creation_cost_usd, total_cost_usd,
                    latency_ms, first_token_ms, status_code, error_message, session_id,
                    provider_type, is_streaming, cost_multiplier, created_at, data_source,
                    input_token_semantics, reasoning_effort
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, 200, NULL, ?17, ?18, 1, '1', ?19, ?20, ?21, ?22)",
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
                entry.latency_ms,
                entry.first_token_ms,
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
        CUSTOM_CLAUDE_PARSER_STATE,
    )?;
    tx.commit()?;
    Ok((imported, skipped, repaired))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::session_usage::load_sync_cursors;
    use tempfile::tempdir;

    #[test]
    fn syncs_agy_claude_and_codex_under_one_app_with_separate_providers_and_real_timestamps() {
        let db = Database::memory().expect("memory db");
        let dir = tempdir().expect("tempdir");

        // 1. AGY source using real AGY `created_at` field (direct logs/ without .system_generated)
        let agy_root = dir.path().join("agy");
        let agy_logs = agy_root.join("sess-agy-1").join("logs");
        fs::create_dir_all(&agy_logs).unwrap();
        fs::write(
            agy_logs.join("transcript_full.jsonl"),
            "{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"model\":\"Gemini 3.8 Flash (High)\",\"created_at\":\"2026-12-21T06:35:59Z\",\"input_tokens\":1000,\"output_tokens\":200,\"cache_read_tokens\":500,\"cache_write_tokens\":100}\n\
             {\"step_index\":2,\"type\":\"GENERIC\",\"status\":\"DONE\",\"created_at\":\"2026-12-21T06:36:05Z\"}\n",
        )
        .unwrap();

        // 2. Claude source (flat *.jsonl) with 1h cache creation tokens + parent chain + thinkingDurationMs
        let claude_root = dir.path().join("claude");
        fs::create_dir_all(&claude_root).unwrap();
        fs::write(
            claude_root.join("sess-claude-1.jsonl"),
            "{\"type\":\"user\",\"uuid\":\"11111111-1111-4111-8111-111111111111\",\"sessionId\":\"sess-claude-1\",\"timestamp\":\"2026-12-22T07:31:30.000Z\",\"message\":{\"role\":\"user\",\"content\":\"hi\"}}\n\
             {\"type\":\"assistant\",\"uuid\":\"22222222-2222-4222-8222-222222222222\",\"parentUuid\":\"11111111-1111-4111-8111-111111111111\",\"apiBlockIndex\":0,\"thinkingDurationMs\":6500,\"sessionId\":\"sess-claude-1\",\"timestamp\":\"2026-12-22T07:31:37.635Z\",\"message\":{\"id\":\"msg_01\",\"model\":\"claude-opus-4-6\",\"stop_reason\":\"end_turn\",\"content\":[{\"type\":\"thinking\",\"thinking\":\"plan\"}],\"usage\":{\"input_tokens\":800,\"output_tokens\":300,\"cache_read_input_tokens\":200,\"cache_creation_input_tokens\":50,\"cache_creation\":{\"ephemeral_1h_input_tokens\":50,\"ephemeral_5m_input_tokens\":0}}}}\n",
        )
        .unwrap();

        // 3. Codex source (date dirs YYYY/MM/DD/*.jsonl without sessions/)
        let codex_root = dir.path().join("codex");
        let codex_day = codex_root.join("2026").join("12").join("23");
        fs::create_dir_all(&codex_day).unwrap();
        fs::write(
            codex_day.join("rollout-2026-12-23T01-10-00-019d0000-0000-7000-8000-000000000099.jsonl"),
            "{\"timestamp\":\"2026-12-23T01:10:00Z\",\"type\":\"session_meta\",\"payload\":{\"id\":\"019d0000-0000-7000-8000-000000000099\",\"cwd\":\"/tmp\"}}\n\
             {\"timestamp\":\"2026-12-23T01:10:01Z\",\"type\":\"turn_context\",\"payload\":{\"model\":\"gpt-5.4\"}}\n\
             {\"timestamp\":\"2026-12-23T01:10:02Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"info\":{\"total_token_usage\":{\"input_tokens\":1200,\"cached_input_tokens\":400,\"output_tokens\":250,\"total_tokens\":1450},\"last_token_usage\":{\"input_tokens\":1200,\"cached_input_tokens\":400,\"output_tokens\":250,\"total_tokens\":1450}}}}\n",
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

        let expected_agy_ts = chrono::DateTime::parse_from_rfc3339("2026-12-21T06:35:59Z")
            .unwrap()
            .timestamp();
        let expected_claude_ts = chrono::DateTime::parse_from_rfc3339("2026-12-22T07:31:37.635Z")
            .unwrap()
            .timestamp();
        let expected_codex_ts = chrono::DateTime::parse_from_rfc3339("2026-12-23T01:10:02Z")
            .unwrap()
            .timestamp();

        let conn = db.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT app_type, provider_id, model, data_source, created_at, latency_ms, first_token_ms FROM proxy_request_logs ORDER BY provider_id",
            )
            .unwrap();
        let rows: Vec<(String, String, String, String, i64, i64, Option<i64>)> = stmt
            .query_map([], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                ))
            })
            .unwrap()
            .map(|r| r.unwrap())
            .collect();

        assert_eq!(rows.len(), 3);
        assert_eq!(
            rows[0],
            (
                "my-agent".into(),
                "my-agent-agy".into(),
                "gemini-3.8-flash-high".into(),
                "custom_session".into(),
                expected_agy_ts,
                6000,
                None,
            )
        );
        assert_eq!(
            rows[1],
            (
                "my-agent".into(),
                "my-agent-claude".into(),
                "claude-opus-4-6".into(),
                "custom_session".into(),
                expected_claude_ts,
                7635,
                Some(1135),
            )
        );
        assert_eq!(
            (
                rows[2].0.as_str(),
                rows[2].1.as_str(),
                rows[2].2.as_str(),
                rows[2].3.as_str(),
                rows[2].4,
            ),
            (
                "my-agent",
                "my-agent-codex",
                "gpt-5.4",
                "custom_session",
                expected_codex_ts,
            )
        );
    }

    #[test]
    fn repairs_legacy_agy_created_at_when_parser_state_is_missing() {
        let db = Database::memory().expect("memory db");
        let dir = tempdir().expect("tempdir");

        let agy_root = dir.path().join("agy");
        let agy_logs = agy_root.join("sess-repair").join("logs");
        fs::create_dir_all(&agy_logs).unwrap();
        let transcript = agy_logs.join("transcript_full.jsonl");
        fs::write(
            &transcript,
            "{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"model\":\"gemini-4-neon-xhigh\",\"created_at\":\"2026-12-21T06:35:59Z\",\"input_tokens\":500,\"output_tokens\":250,\"cache_read_tokens\":0,\"cache_write_tokens\":0}\n\
             {\"step_index\":2,\"type\":\"GENERIC\",\"status\":\"DONE\",\"created_at\":\"2026-12-21T06:36:05Z\"}\n",
        )
        .unwrap();

        let meta = fs::metadata(&transcript).unwrap();
        let modified = metadata_modified_nanos(&meta);
        let size = i64::try_from(meta.len()).unwrap();
        let cursor_key = format!("custom:src-agy:{}", transcript.to_string_lossy());
        let request_id = "custom:src-agy:agy:sess-repair:1";
        let wrong_ts = 1_798_090_434i64;
        let expected_ts = chrono::DateTime::parse_from_rfc3339("2026-12-21T06:35:59Z")
            .unwrap()
            .timestamp();

        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO proxy_request_logs (
                    request_id, provider_id, app_type, model, request_model,
                    input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens,
                    input_cost_usd, output_cost_usd, cache_read_cost_usd, cache_creation_cost_usd, total_cost_usd,
                    latency_ms, status_code, session_id, provider_type, is_streaming, cost_multiplier,
                    created_at, data_source, input_token_semantics
                ) VALUES (?1, 'my-agent-agy', 'my-agent', 'gemini-4-neon-xhigh', 'gemini-4-neon-xhigh',
                    500, 100, 0, 0, '0', '0', '0', '0', '0',
                    0, 200, 'sess-repair', 'custom_session', 1, '1', ?2, 'custom_session', ?3)",
                params![request_id, wrong_ts, INPUT_TOKEN_SEMANTICS_FRESH],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO session_usage_dedup (data_source, request_id, semantic_id, has_entry_id)
                 VALUES ('custom_session', ?1, ?1, 1)",
                [request_id],
            )
            .unwrap();
            // Legacy v1 cursor with parser_state = NULL and matching mtime/size
            conn.execute(
                "INSERT INTO session_log_sync
                     (file_path, last_modified, last_line_offset, last_synced_at, last_byte_offset, parser_state, reasoning_effort_synced)
                 VALUES (?1, ?2, 0, ?3, ?4, NULL, 1)",
                params![cursor_key, modified, wrong_ts, size],
            )
            .unwrap();
        }

        let source = CustomAgentSource {
            id: "src-agy".into(),
            app_name: "my-agent".into(),
            provider_name: None,
            parser_type: CustomAgentParserType::Agy,
            log_dir: agy_root.to_string_lossy().into_owned(),
            file_pattern: Some("{sessionId}/logs/transcript_full.jsonl".into()),
            index_file: None,
            enabled: true,
        };

        let cursors = load_sync_cursors(&db).unwrap();
        let res = sync_custom_sources_with_cursors(&db, &cursors, &[source]).unwrap();
        assert_eq!(res.imported, 0);
        assert!(res.errors.is_empty());

        let conn = db.conn.lock().unwrap();
        let (count, fixed_ts, fixed_latency): (i64, i64, i64) = conn
            .query_row(
                "SELECT COUNT(*), MIN(created_at), MIN(latency_ms) FROM proxy_request_logs WHERE request_id = ?1",
                [request_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(count, 1);
        assert_eq!(fixed_ts, expected_ts);
        assert_eq!(fixed_latency, 6000);

        let parser_state: Option<String> = conn
            .query_row(
                "SELECT parser_state FROM session_log_sync WHERE file_path = ?1",
                [&cursor_key],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(parser_state.as_deref(), Some(CUSTOM_AGY_PARSER_STATE));
    }
}
