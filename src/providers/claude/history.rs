use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde_json::{Value, json};

use crate::contract::{
    HarnessEvent, ItemDelta, ItemId, ItemKind, ItemStatus, MessageRole, ProviderId, SessionConfig,
    SessionFilter, SessionId, SessionSummary, TurnId, TurnStatus, Usage,
};
use crate::error::HarnessError;
use crate::providers::claude::protocol::{available_modes, normalize_tool_result_content};

const INTERRUPT_MARKER: &str = "[Request interrupted by user";

/// Directories holding Claude Code's `projects/` transcripts: `CLAUDE_CONFIG_DIR` when set,
/// otherwise every existing one of `~/.config/claude` (XDG installs) and `~/.claude`.
pub fn projects_dirs() -> Vec<PathBuf> {
    if let Ok(raw) = std::env::var("CLAUDE_CONFIG_DIR")
        && !raw.trim().is_empty()
    {
        return vec![PathBuf::from(raw.trim()).join("projects")];
    }
    let Some(home) = dirs::home_dir() else {
        return Vec::new();
    };
    [home.join(".config").join("claude"), home.join(".claude")]
        .into_iter()
        .map(|dir| dir.join("projects"))
        .filter(|dir| dir.is_dir())
        .collect()
}

/// Claude Code names a project's transcript directory after its cwd with every
/// non-alphanumeric character replaced by `-`.
pub fn encode_project_dir(cwd: &Path) -> String {
    cwd.to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

pub fn list_sessions(
    provider_id: &ProviderId,
    projects_dirs: &[PathBuf],
    filter: &SessionFilter,
) -> Result<Vec<SessionSummary>, HarnessError> {
    let filter_cwd = filter.cwd.as_deref().map(normalize_path);
    let mut seen = HashSet::new();
    let mut summaries = Vec::new();

    for root in projects_dirs {
        let Ok(projects) = fs::read_dir(root) else {
            continue;
        };
        let mut project_dirs: Vec<PathBuf> = projects
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        if let Some(cwd) = &filter.cwd {
            let encoded = root.join(encode_project_dir(cwd));
            if encoded.is_dir() {
                project_dirs = vec![encoded];
            }
        }
        for dir in project_dirs {
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.filter_map(Result::ok) {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                    continue;
                }
                let Ok(Some(summary)) = summarize_session_file(provider_id, &path) else {
                    continue;
                };
                if let Some(target) = &filter_cwd
                    && summary.cwd.as_deref().map(normalize_path).as_ref() != Some(target)
                {
                    continue;
                }
                if seen.insert(summary.session_id.clone()) {
                    summaries.push(summary);
                }
            }
        }
    }

    summaries.sort_by(|a, b| {
        let key = |s: &SessionSummary| s.updated_at.clone().or_else(|| s.created_at.clone());
        key(b).cmp(&key(a))
    });
    if let Some(limit) = filter.limit {
        summaries.truncate(limit);
    }
    Ok(summaries)
}

pub fn find_session_file(projects_dirs: &[PathBuf], session_id: &SessionId) -> Option<PathBuf> {
    let file_name = format!("{}.jsonl", session_id.as_str());
    projects_dirs.iter().find_map(|root| {
        fs::read_dir(root)
            .ok()?
            .filter_map(Result::ok)
            .map(|e| e.path().join(&file_name))
            .find(|p| p.is_file())
    })
}

pub fn summarize_session_file(
    provider_id: &ProviderId,
    path: &Path,
) -> Result<Option<SessionSummary>, HarnessError> {
    let Some(session_id) = path.file_stem().and_then(|s| s.to_str()) else {
        return Ok(None);
    };
    let file = File::open(path)?;
    let modified = file.metadata().ok().and_then(|m| m.modified().ok());

    let mut cwd = None;
    let mut created_at: Option<String> = None;
    let mut updated_at: Option<String> = None;
    let mut custom_title = None;
    let mut ai_title = None;
    let mut first_prompt = None;
    let mut model = None;
    let mut message_ids = HashSet::new();
    let mut prompts = 0u64;

    for line in BufReader::new(file).lines() {
        let Ok(line) = line else {
            break;
        };
        let Ok(record) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let text = |key: &str| {
            record
                .get(key)
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
        };
        match record.get("type").and_then(Value::as_str) {
            Some("custom-title") => custom_title = text("customTitle").or(custom_title),
            Some("ai-title") => ai_title = text("aiTitle").or(ai_title),
            Some("user" | "assistant") if is_conversation_record(&record) => {
                if cwd.is_none() {
                    cwd = text("cwd").map(PathBuf::from);
                }
                if let Some(ts) = text("timestamp") {
                    created_at.get_or_insert_with(|| ts.clone());
                    updated_at = Some(ts);
                }
                let message = record.get("message");
                if record.get("type").and_then(Value::as_str) == Some("assistant") {
                    if let Some(id) = message.and_then(|m| m.get("id")).and_then(Value::as_str) {
                        message_ids.insert(id.to_owned());
                    }
                    if let Some(m) = message.and_then(|m| m.get("model")).and_then(Value::as_str)
                        && !m.starts_with('<')
                    {
                        model = Some(m.to_owned());
                    }
                } else if let Some(prompt) = message.and_then(user_prompt_text) {
                    prompts += 1;
                    if first_prompt.is_none() {
                        first_prompt = Some(first_line_snippet(&prompt, 80));
                    }
                }
            }
            _ => {}
        }
    }

    if prompts == 0 && message_ids.is_empty() {
        return Ok(None);
    }
    Ok(Some(SessionSummary {
        provider_id: provider_id.clone(),
        session_id: SessionId::new(session_id),
        cwd,
        title: custom_title.or(ai_title).or(first_prompt),
        created_at,
        updated_at: updated_at.or_else(|| modified.map(|t| DateTime::<Utc>::from(t).to_rfc3339())),
        model,
        message_count: Some(prompts + message_ids.len() as u64),
        storage_path: Some(path.to_path_buf()),
    }))
}

fn is_conversation_record(record: &Value) -> bool {
    let flag = |key: &str| record.get(key).and_then(Value::as_bool).unwrap_or(false);
    !(flag("isSidechain")
        || flag("isMeta")
        || flag("isCompactSummary")
        || flag("isVisibleInTranscriptOnly"))
}

/// The text a user typed, `None` for tool-result echoes and Claude's own markers.
fn user_prompt_text(message: &Value) -> Option<String> {
    let text = match message.get("content")? {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => return None,
    };
    let trimmed = text.trim();
    (!trimmed.is_empty() && !trimmed.starts_with(INTERRUPT_MARKER)).then_some(text)
}

pub fn read_session_file(
    path: &Path,
    session_id: &SessionId,
) -> Result<Vec<HarnessEvent>, HarnessError> {
    parse_transcript(session_id, &fs::read_to_string(path)?)
}

/// Follows the `parentUuid` chain back from the last conversation record, so turns abandoned by
/// a rewind are left out; compaction boundaries link through `logicalParentUuid`.
fn active_branch(records: &[Value]) -> Vec<&Value> {
    let by_uuid: HashMap<&str, &Value> = records
        .iter()
        .filter_map(|r| Some((r.get("uuid")?.as_str()?, r)))
        .collect();
    let Some(leaf) = records.iter().rev().find(|r| {
        matches!(
            r.get("type").and_then(Value::as_str),
            Some("user" | "assistant")
        ) && r.get("uuid").is_some()
    }) else {
        return Vec::new();
    };
    let mut chain = vec![leaf];
    let mut visited = HashSet::new();
    let mut current = leaf;
    loop {
        let parent = current
            .get("parentUuid")
            .and_then(Value::as_str)
            .or_else(|| current.get("logicalParentUuid").and_then(Value::as_str));
        let Some(next) = parent.and_then(|id| by_uuid.get(id)) else {
            break;
        };
        if !visited.insert(parent) {
            break;
        }
        chain.push(next);
        current = next;
    }
    chain.reverse();
    chain
}

struct HistoryBuilder {
    events: Vec<HarnessEvent>,
    turn_id: Option<TurnId>,
    turn_counter: u64,
    open_tools: Vec<String>,
    usage_by_message: Vec<(String, Usage)>,
    block_counter: HashMap<String, usize>,
}

impl HistoryBuilder {
    fn ensure_turn(&mut self) -> TurnId {
        if let Some(id) = &self.turn_id {
            return id.clone();
        }
        self.turn_counter += 1;
        let id = TurnId::new(format!("turn-{}", self.turn_counter));
        self.events.push(HarnessEvent::TurnStarted {
            turn_id: id.clone(),
        });
        self.turn_id = Some(id.clone());
        id
    }

    fn finish_turn(&mut self) {
        let Some(turn_id) = self.turn_id.take() else {
            return;
        };
        for id in self.open_tools.drain(..) {
            self.events.push(HarnessEvent::ItemFinished {
                turn_id: turn_id.clone(),
                item_id: ItemId::new(id),
                status: ItemStatus::Completed,
                output: None,
            });
        }
        // Every message's total is its whole prompt plus reply, so the last one is what the
        // context window held when the turn ended.
        let context_tokens = self
            .usage_by_message
            .last()
            .and_then(|(_, u)| u.total_tokens);
        let usage = self
            .usage_by_message
            .drain(..)
            .map(|(_, u)| u)
            .reduce(sum_usage)
            .map(|u| Usage {
                context_tokens,
                ..u
            });
        self.events.push(HarnessEvent::TurnFinished {
            turn_id,
            status: TurnStatus::Completed,
            usage,
        });
    }

    fn push_item(
        &mut self,
        item_id: ItemId,
        kind: ItemKind,
        delta: ItemDelta,
        output: Option<Value>,
    ) {
        let turn_id = self.ensure_turn();
        self.events.push(HarnessEvent::ItemStarted {
            turn_id: turn_id.clone(),
            item_id: item_id.clone(),
            parent_item_id: None,
            kind,
        });
        self.events.push(HarnessEvent::ItemDelta {
            turn_id: turn_id.clone(),
            item_id: item_id.clone(),
            delta,
        });
        self.events.push(HarnessEvent::ItemFinished {
            turn_id,
            item_id,
            status: ItemStatus::Completed,
            output,
        });
    }

    fn on_user(&mut self, record: &Value) {
        let Some(message) = record.get("message") else {
            return;
        };
        if let Some(blocks) = message.get("content").and_then(Value::as_array) {
            for block in blocks {
                if block.get("type").and_then(Value::as_str) != Some("tool_result") {
                    continue;
                }
                let Some(id) = block.get("tool_use_id").and_then(Value::as_str) else {
                    continue;
                };
                let turn_id = self.ensure_turn();
                let is_error = block
                    .get("is_error")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if let Some(output) = normalize_tool_result_content(block.get("content")) {
                    self.events.push(HarnessEvent::ItemDelta {
                        turn_id: turn_id.clone(),
                        item_id: ItemId::new(id),
                        delta: ItemDelta::ToolOutput { output, is_error },
                    });
                }
                self.open_tools.retain(|open| open != id);
                self.events.push(HarnessEvent::ItemFinished {
                    turn_id,
                    item_id: ItemId::new(id),
                    status: if is_error {
                        ItemStatus::Failed
                    } else {
                        ItemStatus::Completed
                    },
                    output: None,
                });
            }
        }

        let Some(text) = user_prompt_text(message) else {
            return;
        };
        self.finish_turn();
        let item_id = record
            .get("uuid")
            .and_then(Value::as_str)
            .map(ItemId::new)
            .unwrap_or_else(|| ItemId::new(format!("user-{}", self.turn_counter + 1)));
        self.push_item(
            item_id,
            ItemKind::Message {
                role: MessageRole::User,
            },
            ItemDelta::Text { text: text.clone() },
            user_message_blocks(message, &text),
        );
    }

    fn on_assistant(&mut self, record: &Value) {
        let Some(message) = record.get("message") else {
            return;
        };
        let message_id = message
            .get("id")
            .and_then(Value::as_str)
            .or_else(|| record.get("uuid").and_then(Value::as_str))
            .unwrap_or("assistant")
            .to_owned();
        self.ensure_turn();
        if let Some(usage) = message.get("usage").and_then(parse_message_usage) {
            // Each content block of one message is its own record repeating that message's usage.
            match self
                .usage_by_message
                .iter_mut()
                .find(|(id, _)| *id == message_id)
            {
                Some((_, slot)) => *slot = usage,
                None => self.usage_by_message.push((message_id.clone(), usage)),
            }
        }
        let Some(blocks) = message.get("content").and_then(Value::as_array) else {
            return;
        };
        for block in blocks {
            match block.get("type").and_then(Value::as_str) {
                Some(kind @ ("text" | "thinking")) => {
                    let text = block
                        .get(kind)
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    if text.trim().is_empty() {
                        continue;
                    }
                    let counter = self.block_counter.entry(message_id.clone()).or_default();
                    let item_id = ItemId::new(format!("{message_id}:{counter}"));
                    *counter += 1;
                    let (item_kind, delta) = if kind == "text" {
                        (
                            ItemKind::Message {
                                role: MessageRole::Assistant,
                            },
                            ItemDelta::Text { text },
                        )
                    } else {
                        (ItemKind::Reasoning, ItemDelta::Reasoning { text })
                    };
                    self.push_item(item_id, item_kind, delta, None);
                }
                Some("tool_use" | "server_tool_use" | "mcp_tool_use") => {
                    let Some(id) = block.get("id").and_then(Value::as_str) else {
                        continue;
                    };
                    let turn_id = self.ensure_turn();
                    self.open_tools.push(id.to_owned());
                    self.events.push(HarnessEvent::ItemStarted {
                        turn_id,
                        item_id: ItemId::new(id),
                        parent_item_id: None,
                        kind: ItemKind::ToolCall {
                            name: block
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or("tool")
                                .to_owned(),
                            arguments: block.get("input").cloned().unwrap_or_else(|| json!({})),
                            title: None,
                        },
                    });
                }
                _ => {}
            }
        }
    }
}

/// Structured blocks for a user message that carried images, so they survive a cold read.
fn user_message_blocks(message: &Value, text: &str) -> Option<Value> {
    let blocks = message.get("content")?.as_array()?;
    let images: Vec<Value> = blocks
        .iter()
        .filter(|b| b.get("type").and_then(Value::as_str) == Some("image"))
        .filter_map(|b| {
            let source = b.get("source")?;
            (source.get("type")?.as_str()? == "base64").then(|| {
                json!({
                    "type": "blob",
                    "mime_type": source.get("media_type").and_then(Value::as_str).unwrap_or("image/png"),
                    "data_base64": source.get("data").and_then(Value::as_str).unwrap_or_default(),
                })
            })
        })
        .collect();
    if images.is_empty() {
        return None;
    }
    let mut out = vec![json!({ "type": "text", "text": text })];
    out.extend(images);
    Some(Value::Array(out))
}

pub fn parse_transcript(
    session_id: &SessionId,
    jsonl: &str,
) -> Result<Vec<HarnessEvent>, HarnessError> {
    let records: Vec<Value> = jsonl
        .lines()
        .filter_map(|line| serde_json::from_str(line.trim()).ok())
        .collect();
    if records.is_empty() {
        return Err(HarnessError::Protocol(
            "claude transcript contains no valid JSONL records".into(),
        ));
    }

    let mut config = SessionConfig {
        available_modes: available_modes(),
        ..Default::default()
    };
    for record in &records {
        match record.get("type").and_then(Value::as_str) {
            Some("permission-mode") => {
                if let Some(mode) = record.get("permissionMode").and_then(Value::as_str) {
                    config.mode = Some(mode.to_owned());
                }
            }
            Some("assistant") => {
                if let Some(model) = record
                    .get("message")
                    .and_then(|m| m.get("model"))
                    .and_then(Value::as_str)
                    .filter(|m| !m.starts_with('<'))
                {
                    config.model = Some(model.to_owned());
                }
            }
            _ => {}
        }
    }

    let mut builder = HistoryBuilder {
        events: vec![HarnessEvent::SessionReady {
            session_id: session_id.clone(),
            config,
            commands: Vec::new(),
        }],
        turn_id: None,
        turn_counter: 0,
        open_tools: Vec::new(),
        usage_by_message: Vec::new(),
        block_counter: HashMap::new(),
    };

    for record in active_branch(&records) {
        match record.get("type").and_then(Value::as_str) {
            Some("user") if is_conversation_record(record) => builder.on_user(record),
            Some("assistant") if is_conversation_record(record) => builder.on_assistant(record),
            Some("system")
                if record.get("subtype").and_then(Value::as_str) == Some("compact_boundary") =>
            {
                builder.events.push(HarnessEvent::Extension {
                    namespace: "claude.compact_boundary".into(),
                    payload: record.clone(),
                });
            }
            _ => {}
        }
    }
    builder.finish_turn();
    Ok(builder.events)
}

fn parse_message_usage(usage: &Value) -> Option<Usage> {
    let field = |key: &str| usage.get(key).and_then(Value::as_u64);
    let parts = [
        field("input_tokens"),
        field("output_tokens"),
        field("cache_read_input_tokens"),
        field("cache_creation_input_tokens"),
    ];
    if parts.iter().all(Option::is_none) {
        return None;
    }
    Some(Usage {
        input_tokens: parts[0],
        output_tokens: parts[1],
        cache_read_tokens: parts[2],
        cache_write_tokens: parts[3],
        reasoning_tokens: None,
        total_tokens: Some(parts.iter().flatten().sum()),
        ..Default::default()
    })
}

fn sum_usage(a: Usage, b: Usage) -> Usage {
    let add = |x: Option<u64>, y: Option<u64>| match (x, y) {
        (None, None) => None,
        (x, y) => Some(x.unwrap_or(0) + y.unwrap_or(0)),
    };
    Usage {
        input_tokens: add(a.input_tokens, b.input_tokens),
        output_tokens: add(a.output_tokens, b.output_tokens),
        cache_read_tokens: add(a.cache_read_tokens, b.cache_read_tokens),
        cache_write_tokens: add(a.cache_write_tokens, b.cache_write_tokens),
        reasoning_tokens: add(a.reasoning_tokens, b.reasoning_tokens),
        total_tokens: add(a.total_tokens, b.total_tokens),
        ..Default::default()
    }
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

fn normalize_path(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    const TRANSCRIPT: &str = r#"{"type":"permission-mode","permissionMode":"auto","sessionId":"s1"}
{"type":"user","uuid":"u1","parentUuid":null,"isSidechain":false,"cwd":"/work","timestamp":"2026-12-22T10:00:00Z","message":{"role":"user","content":[{"type":"text","text":"Read note.txt"},{"type":"image","source":{"type":"base64","media_type":"image/png","data":"AAAA"}}]}}
{"type":"attachment","uuid":"att","parentUuid":"u1"}
{"type":"user","uuid":"meta","parentUuid":"att","isMeta":true,"message":{"role":"user","content":[{"type":"text","text":"[Image: source]"}]}}
{"type":"assistant","uuid":"a1","parentUuid":"meta","timestamp":"2026-12-22T10:00:01Z","message":{"id":"msg_1","model":"claude-haiku-5-5","content":[{"type":"tool_use","id":"toolu_1","name":"Read","input":{"file_path":"note.txt"}}],"usage":{"input_tokens":2,"output_tokens":5}}}
{"type":"user","uuid":"r1","parentUuid":"a1","message":{"role":"user","content":[{"tool_use_id":"toolu_1","type":"tool_result","content":"hello"}]}}
{"type":"assistant","uuid":"a2","parentUuid":"r1","message":{"id":"msg_2","model":"claude-haiku-5-5","content":[{"type":"thinking","thinking":"","signature":"x"}],"usage":{"input_tokens":3,"output_tokens":1}}}
{"type":"assistant","uuid":"a3","parentUuid":"a2","timestamp":"2026-12-22T10:00:02Z","message":{"id":"msg_2","model":"claude-haiku-5-5","content":[{"type":"text","text":"It says hello."}],"usage":{"input_tokens":3,"output_tokens":7}}}
{"type":"user","uuid":"abandoned","parentUuid":"a3","message":{"role":"user","content":"rewound prompt"}}
{"type":"assistant","uuid":"abandoned-a","parentUuid":"abandoned","message":{"id":"msg_x","content":[{"type":"text","text":"never shown"}]}}
{"type":"system","subtype":"compact_boundary","uuid":"cb","parentUuid":null,"logicalParentUuid":"a3"}
{"type":"user","uuid":"cs","parentUuid":"cb","isCompactSummary":true,"message":{"role":"user","content":"Summary of earlier work"}}
{"type":"user","uuid":"u2","parentUuid":"cs","timestamp":"2026-12-22T10:05:00Z","message":{"role":"user","content":"Thanks"}}
{"type":"ai-title","aiTitle":"Reading note.txt","sessionId":"s1"}
"#;

    fn text_deltas(events: &[HarnessEvent]) -> Vec<String> {
        events
            .iter()
            .filter_map(|e| match e {
                HarnessEvent::ItemDelta {
                    delta: ItemDelta::Text { text },
                    ..
                } => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn transcript_follows_the_active_branch_into_turns() {
        let events = parse_transcript(&SessionId::new("s1"), TRANSCRIPT).unwrap();
        let HarnessEvent::SessionReady {
            session_id, config, ..
        } = &events[0]
        else {
            panic!("expected SessionReady first");
        };
        assert_eq!(session_id.as_str(), "s1");
        assert_eq!(config.model.as_deref(), Some("claude-haiku-5-5"));
        assert_eq!(config.mode.as_deref(), Some("auto"));

        assert_eq!(
            text_deltas(&events),
            ["Read note.txt", "It says hello.", "Thanks"]
        );
        let turns = events
            .iter()
            .filter(|e| matches!(e, HarnessEvent::TurnStarted { .. }))
            .count();
        assert_eq!(turns, 2);
        assert!(events.iter().any(|e| matches!(
            e,
            HarnessEvent::ItemStarted { item_id, kind: ItemKind::ToolCall { name, .. }, .. }
                if item_id.as_str() == "toolu_1" && name == "Read"
        )));
        assert!(events.contains(&HarnessEvent::ItemDelta {
            turn_id: TurnId::new("turn-1"),
            item_id: ItemId::new("toolu_1"),
            delta: ItemDelta::ToolOutput {
                output: json!("hello"),
                is_error: false
            },
        }));
        assert!(!events.iter().any(|e| matches!(
            e,
            HarnessEvent::ItemStarted {
                kind: ItemKind::Reasoning,
                ..
            }
        )));
        let user_output = events.iter().find_map(|e| match e {
            HarnessEvent::ItemFinished {
                item_id,
                output: Some(out),
                ..
            } if item_id.as_str() == "u1" => Some(out.clone()),
            _ => None,
        });
        assert_eq!(user_output.unwrap()[1]["type"], "blob");
        // msg_2's usage is counted once, from its last record.
        assert!(events.contains(&HarnessEvent::TurnFinished {
            turn_id: TurnId::new("turn-1"),
            status: TurnStatus::Completed,
            usage: Some(Usage {
                input_tokens: Some(5),
                output_tokens: Some(12),
                total_tokens: Some(17),
                context_tokens: Some(10),
                ..Default::default()
            }),
        }));
        assert!(events.iter().any(|e| matches!(
            e,
            HarnessEvent::Extension { namespace, .. } if namespace == "claude.compact_boundary"
        )));
    }

    #[test]
    fn sessions_are_listed_with_titles_and_found_by_id() {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join(encode_project_dir(Path::new("/work")));
        fs::create_dir_all(project.join("s1")).unwrap();
        fs::write(project.join("s1.jsonl"), TRANSCRIPT).unwrap();
        fs::write(
            project.join("empty.jsonl"),
            "{\"type\":\"queue-operation\"}\n",
        )
        .unwrap();
        let roots = vec![root.path().to_path_buf()];
        let provider = ProviderId::new("claude");

        let all = list_sessions(&provider, &roots, &SessionFilter::default()).unwrap();
        assert_eq!(all.len(), 1);
        let summary = &all[0];
        assert_eq!(summary.session_id.as_str(), "s1");
        assert_eq!(summary.title.as_deref(), Some("Reading note.txt"));
        assert_eq!(summary.cwd.as_deref(), Some(Path::new("/work")));
        assert_eq!(summary.created_at.as_deref(), Some("2026-12-22T10:00:00Z"));
        assert_eq!(summary.updated_at.as_deref(), Some("2026-12-22T10:05:00Z"));
        assert_eq!(summary.model.as_deref(), Some("claude-haiku-5-5"));

        let elsewhere = SessionFilter {
            cwd: Some(PathBuf::from("/elsewhere")),
            limit: None,
        };
        assert!(
            list_sessions(&provider, &roots, &elsewhere)
                .unwrap()
                .is_empty()
        );

        assert_eq!(
            find_session_file(&roots, &SessionId::new("s1")),
            Some(project.join("s1.jsonl"))
        );
        assert!(find_session_file(&roots, &SessionId::new("missing")).is_none());
        assert_eq!(encode_project_dir(Path::new("/a/b.c_d")), "-a-b-c-d");
    }
}
