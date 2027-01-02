use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::contract::{
    HarnessEvent, ItemDelta, ItemId, ItemKind, ItemStatus, MessageRole, SessionConfig, SessionId,
    TurnId, TurnStatus, Usage,
};
use crate::error::HarnessError;
use crate::providers::acp::{AcpProvider, AcpProviderConfig};

pub fn antigravity_provider() -> AcpProvider {
    let config = AcpProviderConfig {
        provider_id: "antigravity".into(),
        binary: PathBuf::from("agy"),
        base_args: vec!["acp".into(), "--stdio".into()],
    };
    AcpProvider::new(config).with_history_reader(Box::new(|session_id| {
        let brain_dir = resolve_antigravity_brain_dir();
        read_antigravity_transcript(&brain_dir, session_id)
    }))
}

pub fn resolve_antigravity_brain_dir() -> PathBuf {
    if let Ok(raw) = std::env::var("ANTIGRAVITY_BRAIN_DIR")
        && !raw.trim().is_empty()
    {
        return PathBuf::from(raw.trim());
    }
    match dirs::home_dir() {
        Some(home) => home.join(".gemini").join("antigravity-cli").join("brain"),
        None => PathBuf::from(".gemini")
            .join("antigravity-cli")
            .join("brain"),
    }
}

pub fn read_antigravity_transcript(
    brain_dir: &Path,
    session_id: &SessionId,
) -> Result<Vec<HarnessEvent>, HarnessError> {
    let transcript_path = brain_dir
        .join(session_id.as_str())
        .join(".system_generated")
        .join("logs")
        .join("transcript.jsonl");
    if !transcript_path.is_file() {
        return Err(HarnessError::SessionNotFound(session_id.to_string()));
    }
    let contents = fs::read_to_string(&transcript_path)?;
    parse_antigravity_transcript_jsonl(session_id, &contents)
}

pub fn parse_antigravity_transcript_jsonl(
    session_id: &SessionId,
    jsonl: &str,
) -> Result<Vec<HarnessEvent>, HarnessError> {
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
            "antigravity transcript contains no valid JSONL entries".into(),
        ));
    }

    let last_model = entries.iter().rev().find_map(|e| {
        e.get("model")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
    });

    let mut events = vec![HarnessEvent::SessionReady {
        session_id: session_id.clone(),
        config: SessionConfig {
            model: last_model,
            ..Default::default()
        },
        commands: Vec::new(),
    }];

    let mut current_turn_id: Option<TurnId> = None;
    let mut turn_counter: u64 = 0;
    let mut item_counter: u64 = 0;
    let mut turn_usage: Option<Usage> = None;
    let mut pending_tool_ids: Vec<ItemId> = Vec::new();

    let next_turn = |c: &mut u64| -> TurnId {
        *c += 1;
        TurnId::new(format!("turn-{}", *c))
    };
    let next_item = |c: &mut u64, prefix: &str| -> ItemId {
        *c += 1;
        ItemId::new(format!("{prefix}-{}", *c))
    };

    for entry in &entries {
        let entry_type = entry.get("type").and_then(Value::as_str).unwrap_or("");
        match entry_type {
            "USER_INPUT" => {
                if let Some(tid) = current_turn_id.take() {
                    finish_pending_tools(&tid, &mut pending_tool_ids, &mut events);
                    events.push(HarnessEvent::TurnFinished {
                        turn_id: tid,
                        status: TurnStatus::Completed,
                        usage: turn_usage.take(),
                    });
                }

                let tid = next_turn(&mut turn_counter);
                events.push(HarnessEvent::TurnStarted {
                    turn_id: tid.clone(),
                });
                current_turn_id = Some(tid.clone());

                let raw_content = entry.get("content").and_then(Value::as_str).unwrap_or("");
                let text = extract_user_request_text(raw_content);
                let item_id = next_item(&mut item_counter, "msg");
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
            "PLANNER_RESPONSE" => {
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

                if let Some(usage) = parse_transcript_usage(entry) {
                    turn_usage = Some(merge_usage(turn_usage.take(), usage));
                }

                if let Some(thinking) = entry
                    .get("thinking")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    let item_id = next_item(&mut item_counter, "reasoning");
                    events.push(HarnessEvent::ItemStarted {
                        turn_id: tid.clone(),
                        item_id: item_id.clone(),
                        parent_item_id: None,
                        kind: ItemKind::Reasoning,
                    });
                    events.push(HarnessEvent::ItemDelta {
                        turn_id: tid.clone(),
                        item_id: item_id.clone(),
                        delta: ItemDelta::Reasoning {
                            text: thinking.to_owned(),
                        },
                    });
                    events.push(HarnessEvent::ItemFinished {
                        turn_id: tid.clone(),
                        item_id,
                        status: ItemStatus::Completed,
                        output: None,
                    });
                }

                if let Some(content) = entry
                    .get("content")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    let item_id = next_item(&mut item_counter, "msg");
                    events.push(HarnessEvent::ItemStarted {
                        turn_id: tid.clone(),
                        item_id: item_id.clone(),
                        parent_item_id: None,
                        kind: ItemKind::Message {
                            role: MessageRole::Assistant,
                        },
                    });
                    events.push(HarnessEvent::ItemDelta {
                        turn_id: tid.clone(),
                        item_id: item_id.clone(),
                        delta: ItemDelta::Text {
                            text: content.to_owned(),
                        },
                    });
                    events.push(HarnessEvent::ItemFinished {
                        turn_id: tid.clone(),
                        item_id,
                        status: ItemStatus::Completed,
                        output: None,
                    });
                }

                if let Some(calls) = entry.get("tool_calls").and_then(Value::as_array) {
                    for call in calls {
                        let name = call
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("unknown")
                            .to_owned();
                        let arguments = call.get("args").cloned().unwrap_or(Value::Null);
                        let item_id = next_item(&mut item_counter, "tool");
                        pending_tool_ids.push(item_id.clone());
                        events.push(HarnessEvent::ItemStarted {
                            turn_id: tid.clone(),
                            item_id,
                            parent_item_id: None,
                            kind: ItemKind::ToolCall {
                                name,
                                arguments,
                                title: None,
                            },
                        });
                    }
                }
            }
            "GENERIC" => {
                if let Some(tid) = &current_turn_id
                    && !pending_tool_ids.is_empty()
                {
                    let item_id = pending_tool_ids.remove(0);
                    let output = entry.get("content").cloned().unwrap_or(Value::Null);
                    let status = match entry.get("status").and_then(Value::as_str) {
                        Some("ERROR" | "FAILED") => ItemStatus::Failed,
                        Some("CANCELLED" | "CANCELED") => ItemStatus::Cancelled,
                        _ => ItemStatus::Completed,
                    };
                    events.push(HarnessEvent::ItemDelta {
                        turn_id: tid.clone(),
                        item_id: item_id.clone(),
                        delta: ItemDelta::ToolOutput {
                            output: output.clone(),
                            is_error: status == ItemStatus::Failed,
                        },
                    });
                    events.push(HarnessEvent::ItemFinished {
                        turn_id: tid.clone(),
                        item_id,
                        status,
                        output: Some(output),
                    });
                }
            }
            "CHECKPOINT" => {
                events.push(compaction_event(entry));
                // Occupancy measured before the checkpoint no longer describes the session.
                if let Some(usage) = turn_usage.as_mut() {
                    usage.context_tokens = None;
                }
            }
            _ => {}
        }
    }

    if let Some(tid) = current_turn_id.take() {
        finish_pending_tools(&tid, &mut pending_tool_ids, &mut events);
        events.push(HarnessEvent::TurnFinished {
            turn_id: tid,
            status: TurnStatus::Completed,
            usage: turn_usage.take(),
        });
    }

    Ok(events)
}

fn compaction_event(entry: &Value) -> HarnessEvent {
    let mut payload = serde_json::Map::new();
    // The output tokens are the summary itself, so only the prompt side counts as "before".
    let tokens_before: u64 = ["input_tokens", "cache_read_tokens"]
        .iter()
        .filter_map(|key| entry.get(*key).and_then(Value::as_u64))
        .sum();
    if tokens_before > 0 {
        payload.insert("tokensBefore".into(), tokens_before.into());
    }
    if let Some(summary) = entry
        .get("content")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        payload.insert("summary".into(), summary.into());
    }
    HarnessEvent::Extension {
        namespace: "antigravity.compaction".into(),
        payload: Value::Object(payload),
    }
}

fn finish_pending_tools(
    turn_id: &TurnId,
    pending_tool_ids: &mut Vec<ItemId>,
    events: &mut Vec<HarnessEvent>,
) {
    for item_id in pending_tool_ids.drain(..) {
        events.push(HarnessEvent::ItemFinished {
            turn_id: turn_id.clone(),
            item_id,
            status: ItemStatus::Completed,
            output: None,
        });
    }
}

fn extract_user_request_text(raw: &str) -> String {
    if let Some(start) = raw.find("<USER_REQUEST>")
        && let Some(end) = raw[start..].find("</USER_REQUEST>")
    {
        let inner = &raw[start + "<USER_REQUEST>".len()..start + end];
        return inner.trim().to_owned();
    }
    raw.trim().to_owned()
}

fn parse_transcript_usage(entry: &Value) -> Option<Usage> {
    let input = entry.get("input_tokens").and_then(Value::as_u64);
    let output = entry.get("output_tokens").and_then(Value::as_u64);
    let cache_read = entry.get("cache_read_tokens").and_then(Value::as_u64);
    if input.is_none() && output.is_none() && cache_read.is_none() {
        return None;
    }
    let total = match (input, output) {
        (Some(i), Some(o)) => Some(i + o + cache_read.unwrap_or(0)),
        _ => None,
    };
    Some(Usage {
        input_tokens: input,
        output_tokens: output,
        cache_read_tokens: cache_read,
        cache_write_tokens: None,
        reasoning_tokens: None,
        total_tokens: total,
        // Each step's prompt is the whole conversation so far, so its total is the occupancy.
        context_tokens: total,
        ..Default::default()
    })
}

fn merge_usage(prev: Option<Usage>, next: Usage) -> Usage {
    let Some(p) = prev else {
        return next;
    };
    let add = |a: Option<u64>, b: Option<u64>| match (a, b) {
        (Some(x), Some(y)) => Some(x + y),
        (Some(x), None) => Some(x),
        (None, Some(y)) => Some(y),
        (None, None) => None,
    };
    Usage {
        input_tokens: add(p.input_tokens, next.input_tokens),
        output_tokens: add(p.output_tokens, next.output_tokens),
        cache_read_tokens: add(p.cache_read_tokens, next.cache_read_tokens),
        cache_write_tokens: add(p.cache_write_tokens, next.cache_write_tokens),
        reasoning_tokens: add(p.reasoning_tokens, next.reasoning_tokens),
        total_tokens: add(p.total_tokens, next.total_tokens),
        context_tokens: next.context_tokens.or(p.context_tokens),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transcript_turns_report_the_last_steps_context_occupancy() {
        let jsonl = r#"
{"type":"USER_INPUT","content":"<USER_REQUEST>hi</USER_REQUEST>"}
{"type":"PLANNER_RESPONSE","model":"gemini","input_tokens":100,"cache_read_tokens":900,"output_tokens":10,"tool_calls":[]}
{"type":"PLANNER_RESPONSE","model":"gemini","input_tokens":30,"cache_read_tokens":1000,"output_tokens":5,"content":"done"}
"#;
        let events = parse_antigravity_transcript_jsonl(&SessionId::new("s"), jsonl).unwrap();
        let usage = events
            .iter()
            .find_map(|e| match e {
                HarnessEvent::TurnFinished { usage, .. } => usage.clone(),
                _ => None,
            })
            .unwrap();
        assert_eq!(usage.total_tokens, Some(2045));
        assert_eq!(usage.context_tokens, Some(1035));
        assert_eq!(usage.context_window, None);
    }

    #[test]
    fn checkpoints_become_compaction_events_inside_their_turn() {
        let jsonl = r##"
{"type":"USER_INPUT","content":"<USER_REQUEST>long task</USER_REQUEST>"}
{"type":"PLANNER_RESPONSE","input_tokens":2000,"cache_read_tokens":508000,"output_tokens":100,"content":"working"}
{"type":"CHECKPOINT","source":"SYSTEM","input_tokens":4000,"cache_read_tokens":510000,"output_tokens":6000,"content":"# Resuming from a compaction\n\nProgress."}
{"type":"PLANNER_RESPONSE","input_tokens":36000,"cache_read_tokens":0,"output_tokens":200,"content":"done"}
{"type":"USER_INPUT","content":"<USER_REQUEST>/compact</USER_REQUEST>"}
{"type":"CHECKPOINT","source":"SYSTEM"}
"##;
        let events = parse_antigravity_transcript_jsonl(&SessionId::new("s"), jsonl).unwrap();
        let outline: Vec<Value> = events
            .iter()
            .filter_map(|event| match event {
                HarnessEvent::TurnStarted { .. } => Some("start".into()),
                HarnessEvent::TurnFinished { usage, .. } => Some(serde_json::json!({
                    "finish": usage.as_ref().and_then(|u| u.context_tokens)
                })),
                HarnessEvent::Extension { namespace, payload } => {
                    assert_eq!(namespace, "antigravity.compaction");
                    Some(payload.clone())
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            outline,
            [
                "start".into(),
                serde_json::json!({
                    "tokensBefore": 514_000,
                    "summary": "# Resuming from a compaction\n\nProgress.",
                }),
                serde_json::json!({ "finish": 36_200 }),
                "start".into(),
                serde_json::json!({}),
                serde_json::json!({ "finish": null }),
            ]
        );
    }

    #[test]
    fn a_turn_ending_at_a_checkpoint_reports_no_stale_occupancy() {
        let jsonl = r#"
{"type":"USER_INPUT","content":"hi"}
{"type":"PLANNER_RESPONSE","input_tokens":10,"output_tokens":5,"content":"x"}
{"type":"CHECKPOINT","input_tokens":20}
"#;
        let events = parse_antigravity_transcript_jsonl(&SessionId::new("s"), jsonl).unwrap();
        let Some(HarnessEvent::TurnFinished {
            usage: Some(usage), ..
        }) = events.last()
        else {
            panic!("expected a finished turn with usage");
        };
        assert_eq!(usage.total_tokens, Some(15));
        assert_eq!(usage.context_tokens, None);
    }
}
