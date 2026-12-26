use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde_json::Value;
use walkdir::WalkDir;

use crate::contract::{
    HarnessEvent, ItemDelta, ItemId, ItemKind, ItemStatus, MessageRole, NoticeLevel, ProviderId,
    SessionConfig, SessionFilter, SessionId, SessionSummary, TurnId, TurnStatus, Usage,
};
use crate::error::HarnessError;

pub fn list_sessions_in_dir(
    provider_id: &ProviderId,
    session_dir: &Path,
    filter: &SessionFilter,
) -> Result<Vec<SessionSummary>, HarnessError> {
    if !session_dir.exists() {
        return Ok(Vec::new());
    }

    let filter_cwd = filter.cwd.as_deref().map(normalize_path_for_compare);

    let mut summaries = Vec::new();
    for entry in WalkDir::new(session_dir)
        .follow_links(true)
        .into_iter()
        .filter_map(Result::ok)
    {
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        if let Ok(Some(summary)) = parse_session_summary(provider_id, path) {
            if let Some(target_cwd) = &filter_cwd {
                let matches = summary
                    .cwd
                    .as_deref()
                    .map(normalize_path_for_compare)
                    .is_some_and(|c| &c == target_cwd);
                if !matches {
                    continue;
                }
            }
            summaries.push(summary);
        }
    }

    summaries.sort_by(|a, b| {
        let key_a = a
            .updated_at
            .as_deref()
            .or(a.created_at.as_deref())
            .unwrap_or("");
        let key_b = b
            .updated_at
            .as_deref()
            .or(b.created_at.as_deref())
            .unwrap_or("");
        key_b.cmp(key_a)
    });

    if let Some(limit) = filter.limit {
        summaries.truncate(limit);
    }

    Ok(summaries)
}

pub fn find_session_file(
    session_dir: &Path,
    session_id: &SessionId,
) -> Result<PathBuf, HarnessError> {
    let direct = Path::new(session_id.as_str());
    if direct.is_file() {
        return Ok(direct.to_path_buf());
    }

    if !session_dir.exists() {
        return Err(HarnessError::SessionNotFound(session_id.to_string()));
    }

    let mut prefix_matches = Vec::new();
    for entry in WalkDir::new(session_dir)
        .follow_links(true)
        .into_iter()
        .filter_map(Result::ok)
    {
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        if let Some(header_id) = read_session_header_id(path) {
            if header_id == session_id.as_str() {
                return Ok(path.to_path_buf());
            }
            if header_id.starts_with(session_id.as_str()) {
                prefix_matches.push(path.to_path_buf());
            }
        }
    }

    if prefix_matches.len() == 1 {
        return Ok(prefix_matches.remove(0));
    }

    Err(HarnessError::SessionNotFound(session_id.to_string()))
}

pub fn parse_session_file_history(path: &Path) -> Result<Vec<HarnessEvent>, HarnessError> {
    let contents = fs::read_to_string(path)?;
    parse_session_jsonl_history(&contents)
}

pub fn parse_session_jsonl_history(jsonl: &str) -> Result<Vec<HarnessEvent>, HarnessError> {
    let mut entries = Vec::new();
    for line in jsonl.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
            entries.push(value);
        }
    }

    if entries.is_empty() {
        return Err(HarnessError::Protocol(
            "pi session file contains no valid JSONL entries".into(),
        ));
    }

    let mut session_id = String::new();
    let mut header_entries = Vec::new();
    let mut tree_entries = Vec::new();

    for entry in entries {
        match entry.get("type").and_then(Value::as_str) {
            Some("session") => {
                if let Some(id) = entry.get("id").and_then(Value::as_str) {
                    session_id = id.to_owned();
                }
                header_entries.push(entry);
            }
            _ => tree_entries.push(entry),
        }
    }

    if session_id.is_empty() {
        session_id = "unknown".to_owned();
    }

    let ordered = select_active_branch(&tree_entries);

    // Derive the session's active configuration from the most recent config entries.
    let mut initial_config = SessionConfig::default();
    for entry in &ordered {
        match entry.get("type").and_then(Value::as_str) {
            Some("model_change") => {
                if let Some(model) = format_model_change(entry) {
                    initial_config.model = Some(model);
                }
            }
            Some("thinking_level_change") => {
                if let Some(level) = entry.get("thinkingLevel").and_then(Value::as_str) {
                    initial_config.thinking_level = Some(level.to_owned());
                }
            }
            _ => {}
        }
    }

    let mut events = vec![HarnessEvent::SessionReady {
        session_id: SessionId::new(session_id),
        config: initial_config.clone(),
        commands: Vec::new(),
    }];

    let mut current_config = SessionConfig::default();
    let mut current_turn_id: Option<TurnId> = None;
    let mut turn_counter: u64 = 0;
    let mut item_counter: u64 = 0;
    let mut last_usage: Option<Usage> = None;
    let mut last_stop_reason: Option<String> = None;
    let mut open_tools: HashSet<String> = HashSet::new();

    let next_turn = |counter: &mut u64| -> TurnId {
        *counter += 1;
        TurnId::new(format!("turn-{}", *counter))
    };
    let next_item = |counter: &mut u64, prefix: &str| -> ItemId {
        *counter += 1;
        ItemId::new(format!("{}-{}", prefix, *counter))
    };

    for entry in &ordered {
        let entry_type = entry.get("type").and_then(Value::as_str).unwrap_or("");
        match entry_type {
            "model_change" => {
                if let Some(model) = format_model_change(entry) {
                    current_config.model = Some(model);
                    events.push(HarnessEvent::ConfigUpdated(current_config.clone()));
                }
            }
            "thinking_level_change" => {
                if let Some(level) = entry.get("thinkingLevel").and_then(Value::as_str) {
                    current_config.thinking_level = Some(level.to_owned());
                    events.push(HarnessEvent::ConfigUpdated(current_config.clone()));
                }
            }
            "compaction" => {
                events.push(HarnessEvent::Extension {
                    namespace: "pi.compaction".into(),
                    payload: entry.clone(),
                });
            }
            "message" => {
                let Some(message) = entry.get("message") else {
                    continue;
                };
                let role = message.get("role").and_then(Value::as_str).unwrap_or("");
                match role {
                    "system" => {
                        // System prompt snapshots are internal framing rather than user/assistant turns.
                    }
                    "user" => {
                        if let Some(tid) = current_turn_id.take() {
                            finish_open_tools(&tid, &mut open_tools, &mut events);
                            events.push(HarnessEvent::TurnFinished {
                                turn_id: tid,
                                status: stop_reason_to_turn_status(last_stop_reason.as_deref()),
                                usage: last_usage.take(),
                            });
                            last_stop_reason = None;
                        }

                        let tid = next_turn(&mut turn_counter);
                        events.push(HarnessEvent::TurnStarted {
                            turn_id: tid.clone(),
                        });
                        current_turn_id = Some(tid.clone());

                        let text = extract_message_text(message);
                        let item_id = entry
                            .get("id")
                            .and_then(Value::as_str)
                            .map(ItemId::new)
                            .unwrap_or_else(|| next_item(&mut item_counter, "msg"));
                        events.push(HarnessEvent::ItemStarted {
                            turn_id: tid.clone(),
                            item_id: item_id.clone(),
                            parent_item_id: None,
                            kind: ItemKind::Message {
                                role: MessageRole::User,
                            },
                        });
                        if !text.is_empty() {
                            events.push(HarnessEvent::ItemDelta {
                                turn_id: tid.clone(),
                                item_id: item_id.clone(),
                                delta: ItemDelta::Text { text },
                            });
                        }
                        events.push(HarnessEvent::ItemFinished {
                            turn_id: tid,
                            item_id,
                            status: ItemStatus::Completed,
                            output: None,
                        });
                    }
                    "assistant" => {
                        let tid = match &current_turn_id {
                            Some(existing) => existing.clone(),
                            None => {
                                let new_tid = next_turn(&mut turn_counter);
                                events.push(HarnessEvent::TurnStarted {
                                    turn_id: new_tid.clone(),
                                });
                                current_turn_id = Some(new_tid.clone());
                                new_tid
                            }
                        };

                        if let Some(usage) = message.get("usage").and_then(parse_pi_usage) {
                            last_usage = Some(accumulate_usage(last_usage.take(), usage));
                        }
                        if let Some(reason) = message.get("stopReason").and_then(Value::as_str) {
                            last_stop_reason = Some(reason.to_owned());
                        }

                        if let Some(blocks) = message.get("content").and_then(Value::as_array) {
                            for block in blocks {
                                let block_type =
                                    block.get("type").and_then(Value::as_str).unwrap_or("");
                                match block_type {
                                    "thinking" => {
                                        let text = block
                                            .get("thinking")
                                            .and_then(Value::as_str)
                                            .unwrap_or("")
                                            .to_owned();
                                        let item_id = next_item(&mut item_counter, "reasoning");
                                        events.push(HarnessEvent::ItemStarted {
                                            turn_id: tid.clone(),
                                            item_id: item_id.clone(),
                                            parent_item_id: None,
                                            kind: ItemKind::Reasoning,
                                        });
                                        if !text.is_empty() {
                                            events.push(HarnessEvent::ItemDelta {
                                                turn_id: tid.clone(),
                                                item_id: item_id.clone(),
                                                delta: ItemDelta::Reasoning { text },
                                            });
                                        }
                                        events.push(HarnessEvent::ItemFinished {
                                            turn_id: tid.clone(),
                                            item_id,
                                            status: ItemStatus::Completed,
                                            output: None,
                                        });
                                    }
                                    "text" => {
                                        let text = block
                                            .get("text")
                                            .and_then(Value::as_str)
                                            .unwrap_or("")
                                            .to_owned();
                                        let item_id = next_item(&mut item_counter, "msg");
                                        events.push(HarnessEvent::ItemStarted {
                                            turn_id: tid.clone(),
                                            item_id: item_id.clone(),
                                            parent_item_id: None,
                                            kind: ItemKind::Message {
                                                role: MessageRole::Assistant,
                                            },
                                        });
                                        if !text.is_empty() {
                                            events.push(HarnessEvent::ItemDelta {
                                                turn_id: tid.clone(),
                                                item_id: item_id.clone(),
                                                delta: ItemDelta::Text { text },
                                            });
                                        }
                                        events.push(HarnessEvent::ItemFinished {
                                            turn_id: tid.clone(),
                                            item_id,
                                            status: ItemStatus::Completed,
                                            output: None,
                                        });
                                    }
                                    "toolCall" => {
                                        let call_id = block
                                            .get("id")
                                            .and_then(Value::as_str)
                                            .map(ToOwned::to_owned)
                                            .unwrap_or_else(|| {
                                                next_item(&mut item_counter, "tool").0
                                            });
                                        let name = block
                                            .get("name")
                                            .and_then(Value::as_str)
                                            .unwrap_or("unknown")
                                            .to_owned();
                                        let arguments =
                                            block.get("arguments").cloned().unwrap_or(Value::Null);
                                        open_tools.insert(call_id.clone());
                                        events.push(HarnessEvent::ItemStarted {
                                            turn_id: tid.clone(),
                                            item_id: ItemId::new(call_id),
                                            parent_item_id: None,
                                            kind: ItemKind::ToolCall {
                                                name,
                                                arguments,
                                                title: None,
                                            },
                                        });
                                    }
                                    _ => {}
                                }
                            }
                        }

                        let stop_reason = message.get("stopReason").and_then(Value::as_str);
                        if stop_reason != Some("toolUse") {
                            let tid = current_turn_id.take().unwrap_or(tid);
                            finish_open_tools(&tid, &mut open_tools, &mut events);
                            events.push(HarnessEvent::TurnFinished {
                                turn_id: tid,
                                status: stop_reason_to_turn_status(stop_reason),
                                usage: last_usage.take(),
                            });
                            last_stop_reason = None;
                        }
                    }
                    "toolResult" => {
                        let tid = match &current_turn_id {
                            Some(existing) => existing.clone(),
                            None => {
                                let new_tid = next_turn(&mut turn_counter);
                                events.push(HarnessEvent::TurnStarted {
                                    turn_id: new_tid.clone(),
                                });
                                current_turn_id = Some(new_tid.clone());
                                new_tid
                            }
                        };
                        let call_id = message
                            .get("toolCallId")
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned)
                            .unwrap_or_else(|| next_item(&mut item_counter, "tool").0);
                        let is_error = message
                            .get("isError")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        let output = message.get("content").cloned().unwrap_or(Value::Null);

                        if !open_tools.remove(&call_id) {
                            let name = message
                                .get("toolName")
                                .and_then(Value::as_str)
                                .unwrap_or("unknown")
                                .to_owned();
                            events.push(HarnessEvent::ItemStarted {
                                turn_id: tid.clone(),
                                item_id: ItemId::new(call_id.clone()),
                                parent_item_id: None,
                                kind: ItemKind::ToolCall {
                                    name,
                                    arguments: Value::Null,
                                    title: None,
                                },
                            });
                        }

                        events.push(HarnessEvent::ItemDelta {
                            turn_id: tid.clone(),
                            item_id: ItemId::new(call_id.clone()),
                            delta: ItemDelta::ToolOutput {
                                output: output.clone(),
                                is_error,
                            },
                        });
                        events.push(HarnessEvent::ItemFinished {
                            turn_id: tid,
                            item_id: ItemId::new(call_id),
                            status: if is_error {
                                ItemStatus::Failed
                            } else {
                                ItemStatus::Completed
                            },
                            output: Some(output),
                        });
                    }
                    _ => {}
                }
            }
            "custom" => {
                events.push(HarnessEvent::Extension {
                    namespace: "pi.custom".into(),
                    payload: entry.clone(),
                });
            }
            "session_info" => {
                if let Some(name) = entry.get("name").and_then(Value::as_str) {
                    events.push(HarnessEvent::Notice {
                        level: NoticeLevel::Info,
                        message: format!("session renamed: {name}"),
                    });
                }
            }
            _ => {}
        }
    }

    if let Some(tid) = current_turn_id.take() {
        finish_open_tools(&tid, &mut open_tools, &mut events);
        events.push(HarnessEvent::TurnFinished {
            turn_id: tid,
            status: stop_reason_to_turn_status(last_stop_reason.as_deref()),
            usage: last_usage.take(),
        });
    }

    Ok(events)
}

fn select_active_branch(entries: &[Value]) -> Vec<Value> {
    // Pi stores sessions as an append-only tree keyed by `id` / `parentId`.
    // Walking backwards from the last entry with an `id` reconstructs the active branch.
    let mut by_id: HashMap<&str, usize> = HashMap::new();
    let mut last_with_id: Option<usize> = None;

    for (idx, entry) in entries.iter().enumerate() {
        if let Some(id) = entry.get("id").and_then(Value::as_str) {
            by_id.insert(id, idx);
            last_with_id = Some(idx);
        }
    }

    let Some(leaf_idx) = last_with_id else {
        return entries.to_vec();
    };

    let mut branch_indices = Vec::new();
    let mut visited = HashSet::new();
    let mut cursor = Some(leaf_idx);

    while let Some(idx) = cursor {
        if !visited.insert(idx) {
            break;
        }
        branch_indices.push(idx);
        let parent_id = entries[idx].get("parentId").and_then(Value::as_str);
        cursor = parent_id.and_then(|pid| by_id.get(pid).copied());
    }

    branch_indices.reverse();
    branch_indices
        .into_iter()
        .map(|i| entries[i].clone())
        .collect()
}

fn finish_open_tools(
    turn_id: &TurnId,
    open_tools: &mut HashSet<String>,
    events: &mut Vec<HarnessEvent>,
) {
    let mut remaining: Vec<String> = open_tools.drain().collect();
    remaining.sort();
    for call_id in remaining {
        events.push(HarnessEvent::ItemFinished {
            turn_id: turn_id.clone(),
            item_id: ItemId::new(call_id),
            status: ItemStatus::Completed,
            output: None,
        });
    }
}

pub fn parse_pi_usage(value: &Value) -> Option<Usage> {
    let obj = value.as_object()?;
    let cost_usd = obj
        .get("cost")
        .and_then(|c| c.get("total"))
        .and_then(Value::as_f64);
    let field = |key: &str| obj.get(key).and_then(Value::as_u64);
    let parts: Vec<u64> = ["input", "output", "cacheRead", "cacheWrite"]
        .into_iter()
        .filter_map(field)
        .collect();
    let total = field("totalTokens");
    Some(Usage {
        input_tokens: field("input"),
        output_tokens: field("output"),
        cache_read_tokens: field("cacheRead"),
        cache_write_tokens: field("cacheWrite"),
        reasoning_tokens: field("reasoning"),
        total_tokens: total,
        cost_usd,
        // One assistant message's prompt plus reply: what the context held after it.
        context_tokens: total.or_else(|| (!parts.is_empty()).then(|| parts.iter().sum())),
        context_window: None,
    })
}

pub(crate) fn accumulate_usage(prev: Option<Usage>, next: Usage) -> Usage {
    let Some(p) = prev else {
        return next;
    };
    let add_u64 = |a: Option<u64>, b: Option<u64>| match (a, b) {
        (Some(x), Some(y)) => Some(x + y),
        (Some(x), None) => Some(x),
        (None, Some(y)) => Some(y),
        (None, None) => None,
    };
    let add_f64 = |a: Option<f64>, b: Option<f64>| match (a, b) {
        (Some(x), Some(y)) => Some(x + y),
        (Some(x), None) => Some(x),
        (None, Some(y)) => Some(y),
        (None, None) => None,
    };
    Usage {
        input_tokens: add_u64(p.input_tokens, next.input_tokens),
        output_tokens: add_u64(p.output_tokens, next.output_tokens),
        cache_read_tokens: add_u64(p.cache_read_tokens, next.cache_read_tokens),
        cache_write_tokens: add_u64(p.cache_write_tokens, next.cache_write_tokens),
        reasoning_tokens: add_u64(p.reasoning_tokens, next.reasoning_tokens),
        total_tokens: add_u64(p.total_tokens, next.total_tokens),
        cost_usd: add_f64(p.cost_usd, next.cost_usd),
        context_tokens: next.context_tokens.or(p.context_tokens),
        context_window: next.context_window.or(p.context_window),
    }
}

pub fn stop_reason_to_turn_status(reason: Option<&str>) -> TurnStatus {
    match reason {
        Some("aborted" | "cancelled" | "canceled") => TurnStatus::Cancelled,
        Some("error") => TurnStatus::Failed,
        _ => TurnStatus::Completed,
    }
}

fn format_model_change(entry: &Value) -> Option<String> {
    let model_id = entry.get("modelId").and_then(Value::as_str)?;
    match entry.get("provider").and_then(Value::as_str) {
        Some(provider) if !provider.is_empty() => Some(format!("{provider}/{model_id}")),
        _ => Some(model_id.to_owned()),
    }
}

fn extract_message_text(message: &Value) -> String {
    match message.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter_map(|b| {
                if b.get("type").and_then(Value::as_str) == Some("text") {
                    b.get("text").and_then(Value::as_str)
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn read_session_header_id(path: &Path) -> Option<String> {
    let file = File::open(path).ok()?;
    let reader = BufReader::new(file);
    for line in reader.lines().take(5).flatten() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(value) = serde_json::from_str::<Value>(trimmed)
            && value.get("type").and_then(Value::as_str) == Some("session")
        {
            return value
                .get("id")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
        }
    }
    None
}

fn parse_session_summary(
    provider_id: &ProviderId,
    path: &Path,
) -> Result<Option<SessionSummary>, HarnessError> {
    let file = File::open(path)?;
    let metadata = file.metadata().ok();
    let reader = BufReader::new(file);

    let mut session_id: Option<String> = None;
    let mut cwd: Option<PathBuf> = None;
    let mut created_at: Option<String> = None;
    let mut updated_at: Option<String> = None;
    let mut explicit_title: Option<String> = None;
    let mut fallback_title: Option<String> = None;
    let mut model: Option<String> = None;
    let mut message_count: u64 = 0;

    for line in reader.lines() {
        let Ok(line) = line else {
            break;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };

        if let Some(ts) = value.get("timestamp").and_then(Value::as_str) {
            updated_at = Some(ts.to_owned());
        }

        match value.get("type").and_then(Value::as_str) {
            Some("session") => {
                session_id = value
                    .get("id")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
                cwd = value.get("cwd").and_then(Value::as_str).map(PathBuf::from);
                created_at = value
                    .get("timestamp")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
            }
            Some("session_info") => {
                if let Some(name) = value
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    explicit_title = Some(name.to_owned());
                }
            }
            Some("model_change") => {
                if let Some(formatted) = format_model_change(&value) {
                    model = Some(formatted);
                }
            }
            Some("message") => {
                if let Some(message) = value.get("message") {
                    let role = message.get("role").and_then(Value::as_str).unwrap_or("");
                    if matches!(role, "user" | "assistant") {
                        message_count += 1;
                    }
                    if role == "user" && fallback_title.is_none() {
                        let text = extract_message_text(message);
                        let snippet = first_line_snippet(&text, 80);
                        if !snippet.is_empty() {
                            fallback_title = Some(snippet);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    let Some(session_id) = session_id else {
        return Ok(None);
    };

    if updated_at.is_none() {
        updated_at = metadata
            .and_then(|m| m.modified().ok())
            .map(|t| DateTime::<Utc>::from(t).to_rfc3339());
    }

    Ok(Some(SessionSummary {
        provider_id: provider_id.clone(),
        session_id: SessionId::new(session_id),
        cwd,
        title: explicit_title.or(fallback_title),
        created_at,
        updated_at,
        model,
        message_count: Some(message_count),
        storage_path: Some(path.to_path_buf()),
    }))
}

fn first_line_snippet(text: &str, max_chars: usize) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    let mut out: String = line.chars().take(max_chars).collect();
    if line.chars().count() > max_chars {
        out.push('…');
    }
    out
}

fn normalize_path_for_compare(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turns_sum_spend_but_report_the_last_messages_context_occupancy() {
        let jsonl = r#"
{"type":"session","id":"s1"}
{"type":"message","id":"a","parentId":null,"message":{"role":"user","content":"hi"}}
{"type":"message","id":"b","parentId":"a","message":{"role":"assistant","content":[],"stopReason":"toolUse","usage":{"input":100,"output":10,"cacheRead":0,"cacheWrite":0,"totalTokens":110}}}
{"type":"message","id":"c","parentId":"b","message":{"role":"assistant","content":[{"type":"text","text":"ok"}],"stopReason":"stop","usage":{"input":20,"output":5,"cacheRead":100,"cacheWrite":10}}}
"#;
        let events = parse_session_jsonl_history(jsonl).unwrap();
        let usage = events
            .iter()
            .find_map(|e| match e {
                HarnessEvent::TurnFinished { usage, .. } => usage.clone(),
                _ => None,
            })
            .unwrap();
        assert_eq!(usage.input_tokens, Some(120));
        assert_eq!(usage.context_tokens, Some(135));
    }
}
