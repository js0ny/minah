use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use serde_json::json;
use tempfile::tempdir;

use minah::contract::*;
use minah::providers::acp::antigravity::{
    parse_antigravity_transcript_jsonl, read_antigravity_transcript,
};
use minah::providers::acp::protocol::{
    AcpTranslator, build_acp_permission_response, build_acp_prompt_blocks,
    parse_acp_session_response,
};
use minah::providers::pi::history::{
    find_session_file, list_sessions_in_dir, parse_session_jsonl_history,
};
use minah::providers::pi::paths::{PiPathEnv, resolve_pi_paths};
use minah::providers::pi::rpc::{
    PiRpcTranslator, build_pi_extension_ui_response, build_pi_turn_command,
};

#[test]
fn session_options_are_backwards_compatible() {
    let old_spec = json!({"cwd": "/tmp", "resume": "old"});
    let spec: SessionSpec = serde_json::from_value(old_spec).unwrap();
    assert_eq!(spec.resume, Some("old".into()));
    assert!(spec.fork_from.is_none());
    assert!(spec.append_instructions.is_none());
    assert!(spec.additional_dirs.is_empty());
    let encoded = serde_json::to_value(&spec).unwrap();
    assert!(encoded.get("append_instructions").is_none());
    assert!(encoded.get("additional_dirs").is_none());
    assert!(
        serde_json::to_value(spec)
            .unwrap()
            .get("fork_from")
            .is_none()
    );

    let at_turn = json!({"session_id": "original", "at_turn_id": "last"});
    let spec: SessionSpec =
        serde_json::from_value(json!({"cwd": "/tmp", "fork_from": at_turn})).unwrap();
    assert_eq!(
        spec.fork_from.as_ref().unwrap().at_turn_id,
        Some("last".into())
    );
    assert_eq!(serde_json::to_value(spec).unwrap()["fork_from"], at_turn);
    let tip = json!({"session_id": "original"});
    let fork: ForkSource = serde_json::from_value(tip.clone()).unwrap();
    assert_eq!(serde_json::to_value(fork).unwrap(), tip);

    let mut old_caps = serde_json::to_value(Capabilities::default()).unwrap();
    let fields = old_caps.as_object_mut().unwrap();
    fields.remove("supports_append_instructions");
    fields.remove("supports_additional_dirs");
    fields.remove("supports_fork");
    fields.remove("supports_fork_at_turn");
    let caps: Capabilities = serde_json::from_value(old_caps).unwrap();
    assert!(!caps.supports_append_instructions);
    assert!(!caps.supports_additional_dirs);
    assert!(!caps.supports_fork);
    assert!(!caps.supports_fork_at_turn);
}

#[test]
fn contract_serde_round_trips() {
    let events = vec![
        HarnessEvent::SessionReady {
            session_id: SessionId::new("sess-1"),
            config: SessionConfig {
                model: Some("openai-codex/gpt-6.3-astra".into()),
                mode: Some("default".into()),
                thinking_level: Some("high".into()),
                available_models: vec![ModelInfo {
                    id: "gpt-6.3-astra".into(),
                    provider: Some("openai-codex".into()),
                    name: Some("GPT-6.3 Astra".into()),
                    context_window: Some(272000),
                }],
                available_modes: vec![ModeInfo {
                    id: "default".into(),
                    name: Some("Default".into()),
                    description: Some("Ask before edits".into()),
                }],
                extra: BTreeMap::new(),
            },
            commands: vec![CommandDescriptor {
                name: "review".into(),
                description: Some("Review changes".into()),
                source: Some("prompt".into()),
            }],
        },
        HarnessEvent::SessionStateChanged {
            state: SessionState::Running,
        },
        HarnessEvent::TurnStarted {
            turn_id: TurnId::new("turn-1"),
        },
        HarnessEvent::ItemStarted {
            turn_id: TurnId::new("turn-1"),
            item_id: ItemId::new("item-1"),
            parent_item_id: None,
            kind: ItemKind::ToolCall {
                name: "bash".into(),
                arguments: json!({"command": "ls"}),
                title: Some("Run ls".into()),
            },
        },
        HarnessEvent::ItemDelta {
            turn_id: TurnId::new("turn-1"),
            item_id: ItemId::new("item-1"),
            delta: ItemDelta::Diff {
                path: "src/lib.rs".into(),
                old_text: Some("old".into()),
                new_text: "new".into(),
            },
        },
        HarnessEvent::ItemFinished {
            turn_id: TurnId::new("turn-1"),
            item_id: ItemId::new("item-1"),
            status: ItemStatus::Completed,
            output: Some(json!({"exit_code": 0})),
        },
        HarnessEvent::InteractionRequested(InteractionRequest {
            id: InteractionId::new("int-1"),
            turn_id: Some(TurnId::new("turn-1")),
            item_id: Some(ItemId::new("item-1")),
            kind: InteractionKind::Permission {
                title: "Execute bash".into(),
                description: Some("rm -rf /tmp/demo".into()),
                options: vec![InteractionOption {
                    id: "allow_once".into(),
                    label: "Allow once".into(),
                    kind: Some("allow_once".into()),
                }],
            },
        }),
        HarnessEvent::InteractionResolved {
            id: InteractionId::new("int-1"),
        },
        HarnessEvent::ConfigUpdated(SessionConfig {
            model: Some("gemini-4-neon-high".into()),
            ..Default::default()
        }),
        HarnessEvent::Notice {
            level: NoticeLevel::Warning,
            message: "rate limited".into(),
        },
        HarnessEvent::Extension {
            namespace: "pi.compaction".into(),
            payload: json!({"tokens": 12000}),
        },
        HarnessEvent::TurnFinished {
            turn_id: TurnId::new("turn-1"),
            status: TurnStatus::Completed,
            usage: Some(Usage {
                input_tokens: Some(100),
                output_tokens: Some(42),
                cache_read_tokens: Some(10),
                cache_write_tokens: Some(0),
                reasoning_tokens: Some(5),
                total_tokens: Some(157),
                cost_usd: Some(0.012),
                context_tokens: Some(1200),
                context_window: Some(272000),
            }),
        },
    ];

    for event in &events {
        let encoded = serde_json::to_string(event).expect("serialize event");
        let parsed: serde_json::Value = serde_json::from_str(&encoded).expect("parse value");
        assert!(
            parsed.get("type").and_then(|v| v.as_str()).is_some(),
            "missing type tag in {encoded}"
        );
        let decoded: HarnessEvent = serde_json::from_str(&encoded).expect("deserialize event");
        assert_eq!(&decoded, event);
    }

    let turn_input = TurnInput {
        blocks: vec![
            ContentBlock::Text {
                text: "hello".into(),
            },
            ContentBlock::Blob {
                mime_type: "image/png".into(),
                data_base64: "iVBORw0KGgo=".into(),
            },
            ContentBlock::Resource {
                uri: "file:///tmp/a.rs".into(),
                label: Some("a.rs".into()),
                locator: Some(json!({"line": 12})),
                inline_text: Some("fn main() {}".into()),
            },
        ],
        mode: TurnMode::Steer,
    };
    let round_trip_input: TurnInput =
        serde_json::from_str(&serde_json::to_string(&turn_input).unwrap()).unwrap();
    assert_eq!(round_trip_input, turn_input);

    let cmd = StdioCommand::RespondInteraction {
        request_id: Some("req-9".into()),
        response: InteractionResponse {
            id: InteractionId::new("int-1"),
            answer: InteractionAnswer::Selected {
                option_id: "allow_once".into(),
            },
        },
    };
    let round_trip_cmd: StdioCommand =
        serde_json::from_str(&serde_json::to_string(&cmd).unwrap()).unwrap();
    assert_eq!(round_trip_cmd, cmd);
}

#[test]
fn pi_path_resolution_precedence() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let env_agent = tmp.path().join("env_agent");
    let explicit_agent = tmp.path().join("explicit_agent");
    let env_sessions = tmp.path().join("env_sessions");
    let explicit_sessions = tmp.path().join("explicit_sessions");

    fs::create_dir_all(&env_agent).unwrap();
    fs::write(
        env_agent.join("settings.json"),
        json!({"sessionDir": "~/custom-from-settings"}).to_string(),
    )
    .unwrap();

    // 1. Default fallback: ~/.pi/agent and ~/.pi/agent/sessions
    let env_default = PiPathEnv {
        home_dir: Some(home.clone()),
        env_agent_dir: None,
        env_session_dir: None,
    };
    let resolved = resolve_pi_paths(None, None, &env_default);
    assert_eq!(resolved.agent_dir, home.join(".pi/agent"));
    assert_eq!(resolved.session_dir, home.join(".pi/agent/sessions"));

    // 2. PI_CODING_AGENT_DIR + settings.json sessionDir (with ~ expansion)
    let env_with_agent = PiPathEnv {
        home_dir: Some(home.clone()),
        env_agent_dir: Some(env_agent.to_string_lossy().into_owned()),
        env_session_dir: None,
    };
    let resolved = resolve_pi_paths(None, None, &env_with_agent);
    assert_eq!(resolved.agent_dir, env_agent);
    assert_eq!(resolved.session_dir, home.join("custom-from-settings"));

    // 3. PI_CODING_AGENT_SESSION_DIR overrides settings.json sessionDir
    let env_with_both = PiPathEnv {
        home_dir: Some(home.clone()),
        env_agent_dir: Some(env_agent.to_string_lossy().into_owned()),
        env_session_dir: Some(env_sessions.to_string_lossy().into_owned()),
    };
    let resolved = resolve_pi_paths(None, None, &env_with_both);
    assert_eq!(resolved.agent_dir, env_agent);
    assert_eq!(resolved.session_dir, env_sessions);

    // 4. Explicit overrides win over everything
    let resolved = resolve_pi_paths(
        Some(&explicit_agent),
        Some(&explicit_sessions),
        &env_with_both,
    );
    assert_eq!(resolved.agent_dir, explicit_agent);
    assert_eq!(resolved.session_dir, explicit_sessions);
}

#[test]
fn pi_cold_history_and_session_listing() {
    let tmp = tempdir().unwrap();
    let real_sessions = tmp.path().join("real-sessions");
    let project_sub = real_sessions.join("--tmp-proj--");
    fs::create_dir_all(&project_sub).unwrap();

    let session_jsonl = [
        json!({"type":"session","version":3,"id":"sess-abc","timestamp":"2026-12-01T10:00:00Z","cwd":"/tmp/proj"}),
        json!({"type":"model_change","id":"e1","parentId":null,"timestamp":"2026-12-01T10:00:01Z","provider":"openai-codex","modelId":"gpt-6.3-astra"}),
        json!({"type":"thinking_level_change","id":"e2","parentId":"e1","timestamp":"2026-12-01T10:00:01Z","thinkingLevel":"high"}),
        json!({"type":"message","id":"e3","parentId":"e2","timestamp":"2026-12-01T10:00:02Z","message":{"role":"user","content":[{"type":"text","text":"List files"}]}}),
        // Abandoned branch entry not referenced by final leaf
        json!({"type":"message","id":"abandoned","parentId":"e3","timestamp":"2026-12-01T10:00:03Z","message":{"role":"assistant","content":[{"type":"text","text":"Wrong branch"}]}}),
        json!({"type":"message","id":"e4","parentId":"e3","timestamp":"2026-12-01T10:00:04Z","message":{"role":"assistant","stopReason":"toolUse","usage":{"input":100,"output":20,"totalTokens":120,"cost":{"total":0.005}},"content":[{"type":"thinking","thinking":"I should run ls"},{"type":"toolCall","id":"call-1","name":"bash","arguments":{"command":"ls"}}]}}),
        json!({"type":"message","id":"e5","parentId":"e4","timestamp":"2026-12-01T10:00:05Z","message":{"role":"toolResult","toolCallId":"call-1","toolName":"bash","content":[{"type":"text","text":"Cargo.toml"}],"isError":false}}),
        json!({"type":"message","id":"e6","parentId":"e5","timestamp":"2026-12-01T10:00:06Z","message":{"role":"assistant","stopReason":"stop","usage":{"input":150,"output":30,"totalTokens":180,"cost":{"total":0.007}},"content":[{"type":"text","text":"Found Cargo.toml"}]}}),
        json!({"type":"session_info","id":"e7","parentId":"e6","timestamp":"2026-12-01T10:00:07Z","name":"Demo Session"}),
    ]
    .iter()
    .map(|v| v.to_string())
    .collect::<Vec<_>>()
    .join("\n");

    let file_path = project_sub.join("2026-12-01_sess-abc.jsonl");
    fs::write(&file_path, &session_jsonl).unwrap();

    // Symlinked sessions root (mirrors local NixOS Pi setup).
    let symlink_sessions = tmp.path().join("sessions-link");
    std::os::unix::fs::symlink(&real_sessions, &symlink_sessions).unwrap();

    let listed = list_sessions_in_dir(
        &ProviderId::new("pi"),
        &symlink_sessions,
        &SessionFilter {
            cwd: Some(PathBuf::from("/tmp/proj")),
            limit: None,
        },
    )
    .unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].session_id.as_str(), "sess-abc");
    assert_eq!(listed[0].title.as_deref(), Some("Demo Session"));
    assert_eq!(
        listed[0].model.as_deref(),
        Some("openai-codex/gpt-6.3-astra")
    );

    let found = find_session_file(&symlink_sessions, &SessionId::new("sess-a")).unwrap();
    assert_eq!(
        found,
        symlink_sessions.join("--tmp-proj--/2026-12-01_sess-abc.jsonl")
    );

    let events = parse_session_jsonl_history(&session_jsonl).unwrap();
    // Abandoned branch must not appear.
    assert!(!events.iter().any(|e| matches!(
        e,
        HarnessEvent::ItemDelta { delta: ItemDelta::Text { text }, .. } if text == "Wrong branch"
    )));
    // Tool call + tool result + final text + accumulated usage must appear.
    assert!(events.iter().any(|e| matches!(
        e,
        HarnessEvent::ItemStarted { item_id, kind: ItemKind::ToolCall { name, .. }, .. }
        if item_id.as_str() == "call-1" && name == "bash"
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        HarnessEvent::ItemFinished { item_id, status: ItemStatus::Completed, .. }
        if item_id.as_str() == "call-1"
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        HarnessEvent::TurnFinished { status: TurnStatus::Completed, usage: Some(u), .. }
        if u.total_tokens == Some(300)
    )));
}

#[test]
fn pi_rpc_frame_translation_and_commands() {
    let mut tr = PiRpcTranslator::new(SessionConfig::default());
    tr.set_pending_turn_id(TurnId::new("t-1"));

    let frames = vec![
        json!({"type": "agent_start"}),
        json!({"type": "turn_start"}),
        json!({"type": "message_update", "assistantMessageEvent": {"type": "thinking_start"}}),
        json!({"type": "message_update", "assistantMessageEvent": {"type": "thinking_delta", "delta": "step 1"}}),
        json!({"type": "message_update", "assistantMessageEvent": {"type": "thinking_end"}}),
        json!({"type": "message_update", "assistantMessageEvent": {"type": "text_start"}}),
        json!({"type": "message_update", "assistantMessageEvent": {"type": "text_delta", "delta": "hello"}}),
        json!({"type": "message_update", "assistantMessageEvent": {"type": "text_end"}}),
        json!({"type": "tool_execution_start", "toolCallId": "tc-1", "toolName": "read", "args": {"path": "a.txt"}}),
        json!({"type": "tool_execution_end", "toolCallId": "tc-1", "toolName": "read", "result": {"content": "ok"}, "isError": false}),
        json!({"type": "extension_ui_request", "id": "ui-1", "method": "select", "title": "Pick one", "options": ["A", "B"]}),
        json!({"type": "extension_ui_request", "id": "ui-2", "method": "notify", "message": "Heads up", "notifyType": "warning"}),
        json!({"type": "turn_end", "message": {"stopReason": "stop", "usage": {"input": 10, "output": 5, "totalTokens": 15}}}),
        json!({"type": "agent_end"}),
        json!({"type": "agent_settled", "aborted": false}),
    ];

    let all: Vec<HarnessEvent> = frames.iter().flat_map(|f| tr.translate_frame(f)).collect();

    assert!(all.iter().any(|e| matches!(
        e,
        HarnessEvent::SessionStateChanged {
            state: SessionState::Running
        }
    )));
    assert!(
        all.iter().any(
            |e| matches!(e, HarnessEvent::TurnStarted { turn_id } if turn_id.as_str() == "t-1")
        )
    );
    assert!(all.iter().any(|e| matches!(e, HarnessEvent::ItemDelta { delta: ItemDelta::Reasoning { text }, .. } if text == "step 1")));
    assert!(all.iter().any(|e| matches!(e, HarnessEvent::ItemDelta { delta: ItemDelta::Text { text }, .. } if text == "hello")));
    assert!(all.iter().any(|e| matches!(
        e,
        HarnessEvent::InteractionRequested(InteractionRequest {
            id,
            kind: InteractionKind::Select { title, options },
            ..
        }) if id.as_str() == "ui-1" && title == "Pick one" && options.len() == 2
    )));
    assert!(all.iter().any(|e| matches!(
        e,
        HarnessEvent::Notice { level: NoticeLevel::Warning, message } if message == "Heads up"
    )));
    assert!(all.iter().any(|e| matches!(
        e,
        HarnessEvent::TurnFinished { turn_id, status: TurnStatus::Completed, usage: Some(u) }
        if turn_id.as_str() == "t-1" && u.total_tokens == Some(15)
    )));
    assert!(all.iter().any(|e| matches!(
        e,
        HarnessEvent::SessionStateChanged {
            state: SessionState::Idle
        }
    )));

    let cmd = build_pi_turn_command(
        "r-1",
        &TurnInput {
            blocks: vec![
                ContentBlock::Text {
                    text: "steer now".into(),
                },
                ContentBlock::Blob {
                    mime_type: "image/png".into(),
                    data_base64: "AAAA".into(),
                },
            ],
            mode: TurnMode::Steer,
        },
    )
    .unwrap();
    assert_eq!(cmd["type"], "steer");
    assert_eq!(cmd["message"], "steer now");
    assert_eq!(cmd["images"][0]["mimeType"], "image/png");

    let ui_resp = build_pi_extension_ui_response(&InteractionResponse {
        id: InteractionId::new("ui-1"),
        answer: InteractionAnswer::Selected {
            option_id: "B".into(),
        },
    });
    assert_eq!(ui_resp["type"], "extension_ui_response");
    assert_eq!(ui_resp["id"], "ui-1");
    assert_eq!(ui_resp["value"], "B");
}

#[test]
fn acp_frame_translation_and_antigravity_transcript() {
    let session_new = json!({
        "sessionId": "agy-sess-1",
        "models": {
            "currentModelId": "gemini-4-neon-high",
            "availableModels": [{"modelId": "gemini-4-neon-high", "name": "Gemini 4 Neon (High)"}]
        },
        "modes": {
            "currentModeId": "default",
            "availableModes": [{"id": "default", "name": "Default", "description": "Ask first"}]
        }
    });
    let (sid, cfg, _) = parse_acp_session_response(&session_new);
    assert_eq!(sid.as_str(), "agy-sess-1");
    assert_eq!(cfg.model.as_deref(), Some("gemini-4-neon-high"));
    assert_eq!(cfg.mode.as_deref(), Some("default"));

    let mut tr = AcpTranslator::new(cfg);
    tr.begin_turn(TurnId::new("acp-t-1"));

    let mut events = Vec::new();
    events.extend(tr.translate_notification(
        "session/update",
        &json!({
            "sessionId": "agy-sess-1",
            "update": {
                "sessionUpdate": "agent_thought_chunk",
                "content": {"type": "text", "text": "thinking..."}
            }
        }),
    ));
    events.extend(tr.translate_notification(
        "session/update",
        &json!({
            "sessionId": "agy-sess-1",
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "call-9",
                "title": "Edit main.rs",
                "kind": "edit",
                "rawInput": {"path": "src/main.rs"}
            }
        }),
    ));
    events.extend(tr.translate_notification(
        "session/update",
        &json!({
            "sessionId": "agy-sess-1",
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "call-9",
                "status": "completed",
                "content": [{"type": "diff", "path": "src/main.rs", "oldText": "a", "newText": "b"}]
            }
        }),
    ));
    events.extend(tr.translate_notification(
        "session/update",
        &json!({
            "sessionId": "agy-sess-1",
            "update": {
                "sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": "Done!"}
            }
        }),
    ));
    events.extend(tr.finish_turn(
        TurnId::new("acp-t-1"),
        Ok(&json!({
            "stopReason": "end_turn",
            "_meta": {"usage": {"inputTokens": 200, "outputTokens": 50}}
        })),
    ));

    assert!(events.iter().any(|e| matches!(e, HarnessEvent::ItemDelta { delta: ItemDelta::Reasoning { text }, .. } if text == "thinking...")));
    assert!(events.iter().any(|e| matches!(e, HarnessEvent::ItemDelta { delta: ItemDelta::Diff { path, new_text, .. }, .. } if path == "src/main.rs" && new_text == "b")));
    assert!(events.iter().any(|e| matches!(e, HarnessEvent::ItemDelta { delta: ItemDelta::Text { text }, .. } if text == "Done!")));
    assert!(events.iter().any(|e| matches!(e, HarnessEvent::TurnFinished { status: TurnStatus::Completed, usage: Some(u), .. } if u.input_tokens == Some(200) && u.output_tokens == Some(50))));

    // Permission request + response translation
    let perm = tr.translate_permission_request(
        InteractionId::new("perm-1"),
        &json!({
            "toolCall": {"toolCallId": "call-10", "title": "Run tests"},
            "options": [
                {"optionId": "allow_once", "name": "Allow once", "kind": "allow_once"},
                {"optionId": "reject_once", "name": "Reject", "kind": "reject_once"}
            ]
        }),
    );
    let options = match &perm.kind {
        InteractionKind::Permission { options, .. } => options.clone(),
        _ => panic!("expected permission kind"),
    };
    let reply = build_acp_permission_response(
        &json!(42),
        &InteractionResponse {
            id: InteractionId::new("perm-1"),
            answer: InteractionAnswer::Confirmed { confirmed: true },
        },
        &options,
    )
    .unwrap();
    assert_eq!(reply["id"], 42);
    assert_eq!(reply["result"]["outcome"]["outcome"], "selected");
    assert_eq!(reply["result"]["outcome"]["optionId"], "allow_once");

    // Prompt block conversion
    let blocks = build_acp_prompt_blocks(&[
        ContentBlock::Text { text: "hi".into() },
        ContentBlock::Resource {
            uri: "file:///tmp/x".into(),
            label: Some("x".into()),
            locator: None,
            inline_text: Some("content".into()),
        },
    ]);
    assert_eq!(blocks[0]["type"], "text");
    assert_eq!(blocks[1]["type"], "resource");
    assert_eq!(blocks[1]["resource"]["text"], "content");

    // Antigravity cold transcript parsing
    let tmp = tempdir().unwrap();
    let sid = SessionId::new("conv-123");
    let logs = tmp.path().join("conv-123/.system_generated/logs");
    fs::create_dir_all(&logs).unwrap();
    let tx_jsonl = [
        json!({"step_index": 0, "type": "USER_INPUT", "content": "<USER_REQUEST>\nFix bug\n</USER_REQUEST>"}),
        json!({"step_index": 1, "type": "PLANNER_RESPONSE", "model": "gemini-4-neon-high", "input_tokens": 500, "output_tokens": 80, "thinking": "Inspecting code", "tool_calls": [{"name": "read_file", "args": {"Path": "/tmp/x"}}]}),
        json!({"step_index": 2, "type": "GENERIC", "status": "DONE", "content": "file contents"}),
        json!({"step_index": 3, "type": "PLANNER_RESPONSE", "model": "gemini-4-neon-high", "input_tokens": 600, "output_tokens": 40, "content": "Fixed!"}),
    ]
    .iter()
    .map(|v| v.to_string())
    .collect::<Vec<_>>()
    .join("\n");
    fs::write(logs.join("transcript.jsonl"), &tx_jsonl).unwrap();

    let parsed = read_antigravity_transcript(tmp.path(), &sid).unwrap();
    assert!(parsed.iter().any(|e| matches!(e, HarnessEvent::ItemDelta { delta: ItemDelta::Text { text }, .. } if text == "Fix bug")));
    assert!(parsed.iter().any(|e| matches!(e, HarnessEvent::ItemStarted { kind: ItemKind::ToolCall { name, .. }, .. } if name == "read_file")));
    assert!(parsed.iter().any(|e| matches!(e, HarnessEvent::ItemDelta { delta: ItemDelta::Text { text }, .. } if text == "Fixed!")));
    assert_eq!(
        parsed,
        parse_antigravity_transcript_jsonl(&sid, &tx_jsonl).unwrap()
    );
}

#[test]
fn context_usage_extension_omits_unknown_fields() {
    assert_eq!(HarnessEvent::context_usage(None, None), None);
    assert_eq!(
        serde_json::to_value(HarnessEvent::context_usage(Some(1200), None).unwrap()).unwrap(),
        json!({ "type": "extension", "namespace": "context_usage", "payload": { "context_tokens": 1200 } })
    );
    assert_eq!(
        serde_json::to_value(Usage::default()).unwrap(),
        json!({}),
        "absent context fields stay off the wire"
    );
}
