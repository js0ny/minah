use super::*;

const THREAD: &str = "th-1";

fn note(tr: &mut CodexTranslator, method: &str, params: Value) -> Vec<HarnessEvent> {
    tr.translate(method, &params)
}

fn item_note(method: &str, item: Value) -> (String, Value) {
    (
        method.to_owned(),
        json!({ "threadId": THREAD, "turnId": "turn-1", "item": item }),
    )
}

fn delta(method: &str, item: &str, text: &str) -> (String, Value) {
    (
        method.to_owned(),
        json!({ "threadId": THREAD, "turnId": "turn-1", "itemId": item, "delta": text }),
    )
}

fn run(tr: &mut CodexTranslator, frames: Vec<(String, Value)>) -> Vec<HarnessEvent> {
    frames
        .into_iter()
        .flat_map(|(m, p)| tr.translate(&m, &p))
        .collect()
}

fn usage_note(total: u64, input: u64, cached: u64, output: u64, last: u64) -> (String, Value) {
    (
        "thread/tokenUsage/updated".into(),
        json!({
            "threadId": THREAD,
            "turnId": "turn-1",
            "tokenUsage": {
                "total": {
                    "totalTokens": total, "inputTokens": input, "cachedInputTokens": cached,
                    "cacheWriteInputTokens": 0, "outputTokens": output, "reasoningOutputTokens": 0,
                },
                "last": {
                    "totalTokens": last, "inputTokens": last, "cachedInputTokens": 0,
                    "outputTokens": 0, "reasoningOutputTokens": 0,
                },
                "modelContextWindow": 258400,
            },
        }),
    )
}

#[test]
fn frames_are_classified_without_a_jsonrpc_member() {
    assert_eq!(
        classify(json!({ "id": 3, "result": { "ok": true } })),
        Some(Incoming::Response {
            id: json!(3),
            result: Ok(json!({ "ok": true }))
        })
    );
    assert_eq!(
        classify(json!({ "id": 4, "error": { "code": -1, "message": "bad" } })),
        Some(Incoming::Response {
            id: json!(4),
            result: Err(json!({ "code": -1, "message": "bad" }))
        })
    );
    assert_eq!(
        classify(json!({ "id": 0, "method": "item/tool/requestUserInput", "params": {} })),
        Some(Incoming::Request {
            id: json!(0),
            method: "item/tool/requestUserInput".into(),
            params: json!({})
        })
    );
    assert_eq!(
        classify(json!({ "method": "turn/started", "params": { "a": 1 } })),
        Some(Incoming::Notification {
            method: "turn/started".into(),
            params: json!({ "a": 1 })
        })
    );
    assert_eq!(classify(json!([1])), None);
    assert_eq!(
        rpc_request(7, "model/list", json!({})),
        json!({ "id": 7, "method": "model/list", "params": {} })
    );
    assert_eq!(
        initialize_params("1.2.3"),
        json!({
            "clientInfo": { "name": "minah", "version": "1.2.3" },
            "capabilities": { "experimentalApi": true },
        })
    );
}

#[test]
fn handshake_builds_models_efforts_profiles_plan_and_skills() {
    let models = json!({
        "data": [
            {
                "id": "gpt-a", "model": "gpt-a", "displayName": "GPT-A", "hidden": false,
                "isDefault": true, "defaultReasoningEffort": "low",
                "supportedReasoningEfforts": [
                    { "reasoningEffort": "low", "description": "" },
                    { "reasoningEffort": "high", "description": "" },
                    { "reasoningEffort": "persistent", "description": "" },
                ],
            },
            {
                "id": "gpt-b", "model": "gpt-b", "displayName": "GPT-B", "hidden": false,
                "isDefault": false, "defaultReasoningEffort": "medium",
                "supportedReasoningEfforts": [
                    { "reasoningEffort": "medium", "description": "" },
                    { "reasoningEffort": "ultra", "description": "" },
                ],
            },
            {
                "id": "secret", "displayName": "Secret", "hidden": true, "isDefault": false,
                "defaultReasoningEffort": "low", "supportedReasoningEfforts": [],
            },
        ],
        "nextCursor": null,
    });
    let catalog = parse_model_list(&[models]);
    assert_eq!(
        catalog.models,
        vec![
            ModelInfo {
                id: "gpt-a".into(),
                provider: None,
                name: Some("GPT-A".into()),
                context_window: None,
            },
            ModelInfo {
                id: "gpt-b".into(),
                provider: None,
                name: Some("GPT-B".into()),
                context_window: None,
            },
        ]
    );
    assert_eq!(
        catalog.efforts,
        ["low", "high", "persistent", "medium", "ultra"]
    );
    assert_eq!(catalog.default_model.as_deref(), Some("gpt-a"));

    let profiles = json!({ "data": [
        { "id": ":read-only", "allowed": true },
        { "id": ":workspace", "allowed": true },
        { "id": ":danger-full-access", "allowed": true },
        { "id": "locked", "allowed": false },
    ] });
    let collaboration = json!({ "data": [
        { "name": "Plan", "mode": "plan" }, { "name": "Default", "mode": "default" },
    ] });
    let thread = json!({
        "thread": { "id": THREAD },
        "model": "gpt-b",
        "reasoningEffort": "high",
        "approvalPolicy": "on-request",
        "sandbox": { "type": "workspaceWrite" },
        "activePermissionProfile": { "id": ":workspace" },
    });
    let config = build_session_config(ConfigSources {
        models: &catalog,
        profiles: Some(&profiles),
        collaboration: Some(&collaboration),
        thread: &thread,
        requested_mode: None,
    });
    assert_eq!(config.model.as_deref(), Some("gpt-b"));
    assert_eq!(config.thinking_level.as_deref(), Some("high"));
    assert_eq!(config.mode.as_deref(), Some(":workspace"));
    let modes: Vec<(&str, Option<&str>)> = config
        .available_modes
        .iter()
        .map(|m| (m.id.as_str(), m.name.as_deref()))
        .collect();
    assert_eq!(
        modes,
        [
            (":read-only", Some("Read only")),
            (":workspace", Some("Workspace")),
            (":danger-full-access", Some("Full access")),
            ("plan", Some("Plan")),
        ]
    );
    assert_eq!(thinking_levels(&config), catalog.efforts);

    // Without the experimental profile field the sandbox policy still names the mode.
    let legacy = json!({ "model": "gpt-a", "sandbox": { "type": "readOnly" } });
    assert_eq!(active_profile(&legacy).as_deref(), Some(":read-only"));

    let skills = parse_skills(&json!({ "data": [
        { "cwd": "/w", "errors": [], "skills": [
            { "name": "bro", "description": "Restate", "path": "/s/bro/SKILL.md", "scope": "user", "enabled": true },
            { "name": "off", "description": "x", "path": "/s/off", "scope": "user", "enabled": false },
        ] },
        { "cwd": "/v", "errors": [], "skills": [
            { "name": "bro", "description": "dup", "path": "/s/bro2", "scope": "user", "enabled": true },
        ] },
    ] }));
    assert_eq!(skills.len(), 1);
    assert_eq!(
        skills[0].command(),
        CommandDescriptor {
            name: "bro".into(),
            description: Some("Restate".into()),
            source: Some("skill".into())
        }
    );
}

#[test]
fn user_input_maps_text_images_resources_and_skills() {
    let skills = vec![Skill {
        name: "bro".into(),
        path: "/s/bro/SKILL.md".into(),
        description: None,
    }];
    let items = build_user_input(
        &[
            ContentBlock::Text {
                text: "/bro explain this".into(),
            },
            ContentBlock::Blob {
                mime_type: "image/png".into(),
                data_base64: "QUJD".into(),
            },
            ContentBlock::Resource {
                uri: "file:///tmp/a.rs".into(),
                label: Some("a.rs".into()),
                locator: None,
                inline_text: None,
            },
            ContentBlock::Resource {
                uri: "file:///tmp/b.rs".into(),
                label: Some("b.rs".into()),
                locator: None,
                inline_text: Some("fn b() {}".into()),
            },
            ContentBlock::Blob {
                mime_type: "audio/wav".into(),
                data_base64: "AA".into(),
            },
        ],
        &skills,
    );
    assert_eq!(
        items,
        vec![
            json!({ "type": "skill", "name": "bro", "path": "/s/bro/SKILL.md" }),
            json!({ "type": "text", "text": "explain this" }),
            json!({ "type": "image", "url": "data:image/png;base64,QUJD" }),
            json!({ "type": "text", "text": "[File: /tmp/a.rs]" }),
            json!({ "type": "text", "text": "[Resource: b.rs (file:///tmp/b.rs)]\nfn b() {}" }),
            json!({ "type": "text", "text": "[Attachment of type audio/wav omitted: unsupported by Codex]" }),
        ]
    );
    // Unknown slash words stay plain text.
    assert_eq!(
        build_user_input(
            &[ContentBlock::Text {
                text: "/nope hi".into()
            }],
            &skills
        ),
        vec![json!({ "type": "text", "text": "/nope hi" })]
    );
}

#[test]
fn streams_text_reasoning_commands_file_changes_and_usage() {
    let mut tr = CodexTranslator::new(THREAD);
    // Usage reported on resume belongs to an old turn: it sets the spend baseline, and its
    // context occupancy is what the resumed thread holds now.
    assert_eq!(
        run(&mut tr, vec![usage_note(1000, 900, 400, 100, 700)]),
        vec![HarnessEvent::Extension {
            namespace: "context_usage".into(),
            payload: json!({ "context_tokens": 700, "context_window": 258400 }),
        }]
    );
    let events = run(
        &mut tr,
        vec![
            (
                "turn/started".into(),
                json!({ "threadId": THREAD, "turn": { "id": "turn-1", "status": "inProgress", "items": [] } }),
            ),
            item_note(
                "item/started",
                json!({ "type": "userMessage", "id": "u1", "content": [{ "type": "text", "text": "hi" }] }),
            ),
            item_note(
                "item/completed",
                json!({ "type": "userMessage", "id": "u1", "content": [{ "type": "text", "text": "hi" }] }),
            ),
            item_note(
                "item/started",
                json!({ "type": "reasoning", "id": "r1", "summary": [], "content": [] }),
            ),
            (
                "item/reasoning/summaryTextDelta".into(),
                json!({ "threadId": THREAD, "turnId": "turn-1", "itemId": "r1", "delta": "Plan", "summaryIndex": 0 }),
            ),
            (
                "item/reasoning/summaryTextDelta".into(),
                json!({ "threadId": THREAD, "turnId": "turn-1", "itemId": "r1", "delta": "Check", "summaryIndex": 1 }),
            ),
            item_note(
                "item/completed",
                json!({ "type": "reasoning", "id": "r1", "summary": ["Plan", "Check"], "content": [] }),
            ),
            item_note(
                "item/started",
                json!({ "type": "reasoning", "id": "r-empty", "summary": [], "content": [] }),
            ),
            item_note(
                "item/completed",
                json!({ "type": "reasoning", "id": "r-empty", "summary": [], "content": [] }),
            ),
            item_note(
                "item/started",
                json!({ "type": "agentMessage", "id": "m1", "text": "" }),
            ),
            delta("item/agentMessage/delta", "m1", "Run"),
            delta("item/agentMessage/delta", "m1", "ning"),
            item_note(
                "item/completed",
                json!({ "type": "agentMessage", "id": "m1", "text": "Running" }),
            ),
            item_note(
                "item/started",
                json!({
                    "type": "commandExecution", "id": "c1", "status": "inProgress", "cwd": "/w",
                    "command": "/bin/zsh -lc 'echo hi'", "commandActions": [{ "type": "unknown", "command": "echo hi" }],
                }),
            ),
            delta("item/commandExecution/outputDelta", "c1", "hi\n"),
            item_note(
                "item/completed",
                json!({
                    "type": "commandExecution", "id": "c1", "status": "completed", "cwd": "/w", "exitCode": 0,
                    "command": "/bin/zsh -lc 'echo hi'", "commandActions": [{ "type": "unknown", "command": "echo hi" }],
                    "aggregatedOutput": "hi\n",
                }),
            ),
            item_note(
                "item/started",
                json!({
                    "type": "fileChange", "id": "f1", "status": "inProgress",
                    "changes": [
                        { "path": "/w/new.txt", "kind": { "type": "add" }, "diff": "hello\n" },
                        { "path": "/w/old.txt", "kind": { "type": "update", "move_path": null }, "diff": "@@ -1 +1 @@\n-a\n+b\n" },
                    ],
                }),
            ),
            item_note(
                "item/completed",
                json!({
                    "type": "fileChange", "id": "f1", "status": "completed",
                    "changes": [
                        { "path": "/w/new.txt", "kind": { "type": "add" }, "diff": "hello\n" },
                        { "path": "/w/old.txt", "kind": { "type": "update", "move_path": null }, "diff": "@@ -1 +1 @@\n-a\n+b\n" },
                    ],
                }),
            ),
            usage_note(1600, 1400, 600, 200, 900),
            (
                "turn/completed".into(),
                json!({ "threadId": THREAD, "turn": { "id": "turn-1", "status": "completed", "items": [] } }),
            ),
        ],
    );
    let turn = TurnId::new("turn-1");
    let id = ItemId::new;
    let expected = vec![
        HarnessEvent::TurnStarted {
            turn_id: turn.clone(),
        },
        HarnessEvent::SessionStateChanged {
            state: SessionState::Running,
        },
        HarnessEvent::ItemStarted {
            turn_id: turn.clone(),
            item_id: id("r1"),
            parent_item_id: None,
            kind: ItemKind::Reasoning,
        },
        HarnessEvent::ItemDelta {
            turn_id: turn.clone(),
            item_id: id("r1"),
            delta: ItemDelta::Reasoning {
                text: "Plan".into(),
            },
        },
        HarnessEvent::ItemDelta {
            turn_id: turn.clone(),
            item_id: id("r1"),
            delta: ItemDelta::Reasoning {
                text: "\n\nCheck".into(),
            },
        },
        HarnessEvent::ItemFinished {
            turn_id: turn.clone(),
            item_id: id("r1"),
            status: ItemStatus::Completed,
            output: None,
        },
        HarnessEvent::ItemStarted {
            turn_id: turn.clone(),
            item_id: id("m1"),
            parent_item_id: None,
            kind: ItemKind::Message {
                role: MessageRole::Assistant,
            },
        },
        HarnessEvent::ItemDelta {
            turn_id: turn.clone(),
            item_id: id("m1"),
            delta: ItemDelta::Text { text: "Run".into() },
        },
        HarnessEvent::ItemDelta {
            turn_id: turn.clone(),
            item_id: id("m1"),
            delta: ItemDelta::Text {
                text: "ning".into(),
            },
        },
        HarnessEvent::ItemFinished {
            turn_id: turn.clone(),
            item_id: id("m1"),
            status: ItemStatus::Completed,
            output: None,
        },
        HarnessEvent::ItemStarted {
            turn_id: turn.clone(),
            item_id: id("c1"),
            parent_item_id: None,
            kind: ItemKind::ToolCall {
                name: "shell".into(),
                arguments: json!({ "command": "echo hi", "cwd": "/w" }),
                title: Some("echo hi".into()),
            },
        },
        HarnessEvent::ItemDelta {
            turn_id: turn.clone(),
            item_id: id("c1"),
            delta: ItemDelta::ToolOutput {
                output: json!("hi\n"),
                is_error: false,
            },
        },
        HarnessEvent::ItemFinished {
            turn_id: turn.clone(),
            item_id: id("c1"),
            status: ItemStatus::Completed,
            output: None,
        },
        HarnessEvent::ItemStarted {
            turn_id: turn.clone(),
            item_id: id("f1"),
            parent_item_id: None,
            kind: ItemKind::ToolCall {
                name: "apply_patch".into(),
                arguments: json!({ "changes": [{ "path": "/w/new.txt", "kind": "add" }, { "path": "/w/old.txt", "kind": "update" }] }),
                title: Some("Edit /w/new.txt, /w/old.txt".into()),
            },
        },
        HarnessEvent::ItemDelta {
            turn_id: turn.clone(),
            item_id: id("f1"),
            delta: ItemDelta::Diff {
                path: "/w/new.txt".into(),
                old_text: None,
                new_text: "hello\n".into(),
            },
        },
        HarnessEvent::ItemDelta {
            turn_id: turn.clone(),
            item_id: id("f1"),
            delta: ItemDelta::ToolOutput {
                output: json!("```diff\n@@ -1 +1 @@\n-a\n+b\n\n```"),
                is_error: false,
            },
        },
        HarnessEvent::ItemFinished {
            turn_id: turn.clone(),
            item_id: id("f1"),
            status: ItemStatus::Completed,
            output: None,
        },
        HarnessEvent::Extension {
            namespace: "context_usage".into(),
            payload: json!({ "context_tokens": 900, "context_window": 258400 }),
        },
        HarnessEvent::TurnFinished {
            turn_id: turn.clone(),
            status: TurnStatus::Completed,
            usage: Some(Usage {
                input_tokens: Some(300),
                output_tokens: Some(100),
                cache_read_tokens: Some(200),
                cache_write_tokens: Some(0),
                reasoning_tokens: Some(0),
                total_tokens: Some(600),
                cost_usd: None,
                context_tokens: Some(900),
                context_window: Some(258400),
            }),
        },
        HarnessEvent::SessionStateChanged {
            state: SessionState::Idle,
        },
    ];
    assert_eq!(events, expected);
    assert_eq!(tr.current_turn_id(), None);
}

#[test]
fn unstreamed_messages_steered_input_and_interrupts() {
    let mut tr = CodexTranslator::new(THREAD);
    // The RPC response opens the turn; the later notification is a no-op.
    let opened = tr.begin_turn("turn-1");
    assert_eq!(opened.len(), 2);
    let events = run(
        &mut tr,
        vec![
            (
                "turn/started".into(),
                json!({ "threadId": THREAD, "turn": { "id": "turn-1" } }),
            ),
            // A steered message is echoed inside the running turn and is not re-shown.
            item_note(
                "item/completed",
                json!({ "type": "userMessage", "id": "u2", "content": [{ "type": "text", "text": "also" }] }),
            ),
            // Plan-mode questions arrive complete, without deltas.
            item_note(
                "item/completed",
                json!({
                    "type": "agentMessage", "id": "q1", "text": "Red or blue?",
                    "questions": [{ "title": "Red or blue?", "options": ["Red", "Blue"] }],
                }),
            ),
            item_note(
                "item/started",
                json!({
                    "type": "commandExecution", "id": "c1", "status": "inProgress", "cwd": "/w",
                    "command": "sleep 30", "commandActions": [],
                }),
            ),
            // Another thread's activity (not a child of this one) is ignored.
            (
                "item/agentMessage/delta".into(),
                json!({ "threadId": "other", "turnId": "x", "itemId": "z", "delta": "nope" }),
            ),
            (
                "turn/completed".into(),
                json!({ "threadId": THREAD, "turn": { "id": "turn-1", "status": "interrupted", "items": [] } }),
            ),
        ],
    );
    let turn = TurnId::new("turn-1");
    assert_eq!(
        events,
        vec![
            HarnessEvent::ItemStarted {
                turn_id: turn.clone(),
                item_id: ItemId::new("q1"),
                parent_item_id: None,
                kind: ItemKind::Message {
                    role: MessageRole::Assistant
                }
            },
            HarnessEvent::ItemDelta {
                turn_id: turn.clone(),
                item_id: ItemId::new("q1"),
                delta: ItemDelta::Text {
                    text: "Red or blue?".into()
                }
            },
            HarnessEvent::ItemFinished {
                turn_id: turn.clone(),
                item_id: ItemId::new("q1"),
                status: ItemStatus::Completed,
                output: None
            },
            HarnessEvent::ItemStarted {
                turn_id: turn.clone(),
                item_id: ItemId::new("c1"),
                parent_item_id: None,
                kind: ItemKind::ToolCall {
                    name: "shell".into(),
                    arguments: json!({ "command": "sleep 30", "cwd": "/w" }),
                    title: Some("sleep 30".into())
                },
            },
            HarnessEvent::ItemFinished {
                turn_id: turn.clone(),
                item_id: ItemId::new("c1"),
                status: ItemStatus::Cancelled,
                output: None
            },
            HarnessEvent::TurnFinished {
                turn_id: turn.clone(),
                status: TurnStatus::Cancelled,
                usage: None
            },
            HarnessEvent::SessionStateChanged {
                state: SessionState::Idle
            },
        ]
    );

    // Failed turns surface the error and fail open items.
    tr.begin_turn("turn-2");
    let failed = note(
        &mut tr,
        "turn/completed",
        json!({ "threadId": THREAD, "turn": { "id": "turn-2", "status": "failed", "error": { "message": "quota" } } }),
    );
    assert_eq!(
        failed[0],
        HarnessEvent::Notice {
            level: NoticeLevel::Error,
            message: "quota".into()
        }
    );
    assert!(matches!(
        failed[1],
        HarnessEvent::TurnFinished {
            status: TurnStatus::Failed,
            ..
        }
    ));
}

#[test]
fn spawned_agents_nest_their_thread_activity() {
    let mut tr = CodexTranslator::new(THREAD);
    tr.begin_turn("turn-1");
    let events = run(
        &mut tr,
        vec![
            item_note(
                "item/started",
                json!({
                    "type": "collabAgentToolCall", "id": "a1", "tool": "spawnAgent", "status": "inProgress",
                    "prompt": "Find bugs", "model": "gpt-b", "senderThreadId": THREAD,
                    "receiverThreadIds": ["child"], "agentsStates": {},
                }),
            ),
            (
                "item/started".into(),
                json!({ "threadId": "child", "turnId": "ct", "item": { "type": "agentMessage", "id": "cm", "text": "" } }),
            ),
            (
                "item/agentMessage/delta".into(),
                json!({ "threadId": "child", "turnId": "ct", "itemId": "cm", "delta": "found" }),
            ),
            (
                "turn/completed".into(),
                json!({ "threadId": "child", "turn": { "id": "ct", "status": "completed" } }),
            ),
        ],
    );
    let turn = TurnId::new("turn-1");
    assert_eq!(
        events,
        vec![
            HarnessEvent::ItemStarted {
                turn_id: turn.clone(),
                item_id: ItemId::new("a1"),
                parent_item_id: None,
                kind: ItemKind::Subagent {
                    name: "gpt-b".into(),
                    prompt: Some("Find bugs".into())
                },
            },
            HarnessEvent::ItemStarted {
                turn_id: turn.clone(),
                item_id: ItemId::new("cm"),
                parent_item_id: Some(ItemId::new("a1")),
                kind: ItemKind::Message {
                    role: MessageRole::Assistant
                },
            },
            HarnessEvent::ItemDelta {
                turn_id: turn.clone(),
                item_id: ItemId::new("cm"),
                delta: ItemDelta::Text {
                    text: "found".into()
                }
            },
        ]
    );
    assert_eq!(tr.current_turn_id(), Some(turn));
}

#[test]
fn compaction_items_do_not_open_turns_or_duplicate_legacy_notices() {
    for methods in [
        ["item/completed", "thread/compacted"],
        ["thread/compacted", "item/completed"],
    ] {
        let mut tr = CodexTranslator::new(THREAD);
        let item = json!({ "threadId": THREAD, "turnId": "t1", "item": { "type": "contextCompaction", "id": "c1" } });
        let legacy = json!({ "threadId": THREAD, "turnId": "t1" });
        let params = |method| {
            if method == "thread/compacted" {
                &legacy
            } else {
                &item
            }
        };
        assert!(tr.translate("item/started", &item).is_empty());
        assert_eq!(
            tr.translate(methods[0], params(methods[0])),
            [HarnessEvent::Notice {
                level: NoticeLevel::Info,
                message: "Codex compacted the conversation context".into(),
            }],
        );
        assert!(tr.translate(methods[1], params(methods[1])).is_empty());
        assert!(!tr.is_busy());
        assert!(!tr.begin_turn("next").is_empty());
    }
}

#[test]
fn manual_compaction_releases_the_session_if_codex_reports_an_error() {
    let mut tr = CodexTranslator::new(THREAD);
    let error = json!({ "threadId": THREAD, "turnId": "t1", "error": { "message": "compaction failed" }, "willRetry": false });
    assert!(tr.reserve_compaction());
    assert!(!tr.reserve_compaction());
    assert_eq!(
        tr.translate("error", &error),
        [HarnessEvent::Notice {
            level: NoticeLevel::Error,
            message: "compaction failed".into()
        }],
    );
    assert!(!tr.is_busy());

    assert!(tr.reserve_compaction());
    assert_eq!(
        tr.translate(
            "turn/started",
            &json!({ "threadId": THREAD, "turn": { "id": "t1" } })
        ),
        [HarnessEvent::SessionStateChanged {
            state: SessionState::Running
        }],
    );
    assert!(tr.is_busy());
    assert!(tr.steerable_turn_id().is_none());
    assert_eq!(
        tr.translate("error", &error),
        [HarnessEvent::Notice {
            level: NoticeLevel::Error,
            message: "compaction failed".into()
        }],
    );
    assert_eq!(
        tr.translate("turn/completed", &json!({
            "threadId": THREAD,
            "turn": { "id": "t1", "status": "failed", "error": { "message": "compaction failed" } },
        })),
        [HarnessEvent::SessionStateChanged { state: SessionState::Idle }],
    );
    assert!(!tr.is_busy());
}

#[test]
fn command_approvals_offer_the_decisions_codex_lists() {
    let params = json!({
        "threadId": THREAD, "turnId": "turn-1", "itemId": "c1", "kind": "command",
        "command": "/bin/zsh -lc 'touch a'", "commandActions": [{ "type": "unknown", "command": "touch a" }],
        "reason": "Sandbox is read-only",
        "availableDecisions": [
            "accept",
            { "acceptWithExecpolicyAmendment": { "execpolicy_amendment": ["touch", "a"] } },
            "cancel",
        ],
    });
    let ServerRequestOutcome::Ask(request, pending) = translate_server_request(
        &json!(0),
        "item/commandExecution/requestApproval",
        &params,
        None,
    ) else {
        panic!("expected a prompt");
    };
    assert_eq!(request.id, InteractionId::new("codex-0"));
    assert_eq!(request.turn_id, Some(TurnId::new("turn-1")));
    assert_eq!(request.item_id, Some(ItemId::new("c1")));
    let InteractionKind::Permission {
        title,
        description,
        options,
    } = &request.kind
    else {
        panic!("expected a permission prompt");
    };
    assert_eq!(title, "Run command");
    assert_eq!(
        description.as_deref(),
        Some("`touch a`\n\nSandbox is read-only")
    );
    let labels: Vec<(&str, &str)> = options
        .iter()
        .map(|o| (o.id.as_str(), o.label.as_str()))
        .collect();
    assert_eq!(
        labels,
        [
            ("0", "Allow once"),
            ("1", "Always allow `touch a`"),
            ("2", "Decline and stop the turn")
        ]
    );

    let pick = |id: &str| InteractionAnswer::Selected {
        option_id: id.into(),
    };
    assert_eq!(
        build_server_response(&pending, &pick("0")).unwrap(),
        json!({ "decision": "accept" })
    );
    assert_eq!(
        build_server_response(&pending, &pick("1")).unwrap(),
        json!({ "decision": { "acceptWithExecpolicyAmendment": { "execpolicy_amendment": ["touch", "a"] } } })
    );
    assert_eq!(
        build_server_response(&pending, &InteractionAnswer::Cancelled).unwrap(),
        json!({ "decision": "decline" })
    );
    assert!(build_server_response(&pending, &pick("9")).is_err());

    // File changes fall back to the default decisions and name the files from the item.
    let detail = json!({ "type": "fileChange", "changes": [{ "path": "/w/a.rs", "kind": { "type": "add" }, "diff": "" }] });
    let ServerRequestOutcome::Ask(request, pending) = translate_server_request(
        &json!(5),
        "item/fileChange/requestApproval",
        &json!({ "threadId": THREAD, "turnId": "turn-1", "itemId": "f1", "startedAtMs": 1 }),
        Some(&detail),
    ) else {
        panic!("expected a prompt");
    };
    let InteractionKind::Permission {
        description,
        options,
        ..
    } = &request.kind
    else {
        panic!("expected a permission prompt");
    };
    assert_eq!(description.as_deref(), Some("/w/a.rs"));
    assert_eq!(options.len(), 3);
    assert_eq!(
        build_server_response(&pending, &pick("1")).unwrap(),
        json!({ "decision": "acceptForSession" })
    );

    // Permission grants echo the requested profile with the chosen scope.
    let ServerRequestOutcome::Ask(_, pending) = translate_server_request(
        &json!(6),
        "item/permissions/requestApproval",
        &json!({ "threadId": THREAD, "turnId": "turn-1", "itemId": "p1", "cwd": "/w", "startedAtMs": 1,
                 "permissions": { "network": { "enabled": true } } }),
        None,
    ) else {
        panic!("expected a prompt");
    };
    assert_eq!(
        build_server_response(&pending, &pick("session")).unwrap(),
        json!({ "permissions": { "network": { "enabled": true } }, "scope": "session" })
    );
    assert_eq!(
        build_server_response(&pending, &pick("decline")).unwrap(),
        json!({ "permissions": {}, "scope": "turn" })
    );
}

#[test]
fn user_input_requests_become_elicitation_forms() {
    let params = json!({
        "threadId": THREAD, "turnId": "turn-1", "itemId": "call-1", "isBlocking": true,
        "questions": [
            { "id": "colour", "header": "Colour", "question": "Favourite colour?", "isOther": true,
              "options": [{ "label": "Red", "description": "warm" }, { "label": "Blue", "description": "cool" }] },
            { "id": "name", "header": "Name", "question": "Your name?", "options": null },
        ],
    });
    let ServerRequestOutcome::Ask(request, pending) =
        translate_server_request(&json!(2), "item/tool/requestUserInput", &params, None)
    else {
        panic!("expected a prompt");
    };
    let InteractionKind::Custom { method, payload } = &request.kind else {
        panic!("expected an elicitation form");
    };
    assert_eq!(method, ELICITATION_METHOD);
    assert_eq!(payload["mode"], "form");
    assert_eq!(payload["toolCallId"], "call-1");
    let props = &payload["requestedSchema"]["properties"];
    assert_eq!(props["colour"]["title"], "Favourite colour?");
    assert_eq!(props["colour"]["description"], "Colour");
    assert_eq!(
        props["colour"]["oneOf"][1],
        json!({ "const": "Blue", "title": "Blue", "description": "cool" })
    );
    assert_eq!(props["colour_other"]["type"], "string");
    assert_eq!(
        props["name"],
        json!({ "type": "string", "title": "Your name?", "description": "Name" })
    );
    assert!(props.get("name_other").is_none());

    let accept = InteractionAnswer::Custom {
        payload: json!({ "action": "accept", "content": { "colour": "Red", "colour_other": "Teal", "name": "Ada" } }),
    };
    assert_eq!(
        build_server_response(&pending, &accept).unwrap(),
        json!({ "answers": {
            "colour": { "answers": ["Red", "Teal"] },
            "name": { "answers": ["Ada"] },
        } })
    );
    assert_eq!(
        build_server_response(&pending, &InteractionAnswer::Cancelled).unwrap(),
        json!({ "answers": {} })
    );

    // MCP form elicitations pass straight through; URL ones are declined at once.
    let ServerRequestOutcome::Ask(request, pending) = translate_server_request(
        &json!(3),
        "mcpServer/elicitation/request",
        &json!({ "threadId": THREAD, "serverName": "docs", "mode": "form", "message": "Pick",
                 "requestedSchema": { "type": "object", "properties": {} } }),
        None,
    ) else {
        panic!("expected a prompt");
    };
    assert!(matches!(request.kind, InteractionKind::Custom { .. }));
    assert_eq!(
        build_server_response(
            &pending,
            &InteractionAnswer::Custom {
                payload: json!({ "action": "accept", "content": { "a": 1 } })
            }
        )
        .unwrap(),
        json!({ "action": "accept", "content": { "a": 1 } })
    );
    assert!(matches!(
        translate_server_request(&json!(4), "mcpServer/elicitation/request", &json!({ "mode": "url" }), None),
        ServerRequestOutcome::Reply(v) if v == json!({ "action": "decline" })
    ));
    assert!(matches!(
        translate_server_request(
            &json!(9),
            "account/chatgptAuthTokens/refresh",
            &json!({}),
            None
        ),
        ServerRequestOutcome::Reject(_)
    ));
}

#[test]
fn cold_history_replays_turns_with_user_messages_and_tool_output() {
    let turns = vec![
        json!({ "id": "t1", "status": "completed", "items": [
            { "type": "userMessage", "id": "u1", "content": [
                { "type": "text", "text": "Run it" },
                { "type": "image", "url": "data:image/png;base64,QUJD" },
            ] },
            { "type": "reasoning", "id": "r1", "summary": [], "content": [] },
            { "type": "commandExecution", "id": "c1", "status": "failed", "cwd": "/w", "exitCode": 1,
              "command": "false", "commandActions": [], "aggregatedOutput": "boom" },
            { "type": "agentMessage", "id": "m1", "text": "It failed." },
        ] }),
        json!({ "id": "t2", "status": "interrupted", "items": [
            { "type": "userMessage", "id": "u2", "content": [{ "type": "skill", "name": "bro", "path": "/s" }] },
        ] }),
    ];
    let events = history_events(THREAD, &turns);
    let t1 = TurnId::new("t1");
    let t2 = TurnId::new("t2");
    assert_eq!(
        events,
        vec![
            HarnessEvent::TurnStarted {
                turn_id: t1.clone()
            },
            HarnessEvent::ItemStarted {
                turn_id: t1.clone(),
                item_id: ItemId::new("u1"),
                parent_item_id: None,
                kind: ItemKind::Message {
                    role: MessageRole::User
                }
            },
            HarnessEvent::ItemDelta {
                turn_id: t1.clone(),
                item_id: ItemId::new("u1"),
                delta: ItemDelta::Text {
                    text: "Run it".into()
                }
            },
            HarnessEvent::ItemFinished {
                turn_id: t1.clone(),
                item_id: ItemId::new("u1"),
                status: ItemStatus::Completed,
                output: Some(json!([
                    { "type": "text", "text": "Run it" },
                    { "type": "blob", "mime_type": "image/png", "data_base64": "QUJD" },
                ])),
            },
            HarnessEvent::ItemStarted {
                turn_id: t1.clone(),
                item_id: ItemId::new("c1"),
                parent_item_id: None,
                kind: ItemKind::ToolCall {
                    name: "shell".into(),
                    arguments: json!({ "command": "false", "cwd": "/w" }),
                    title: Some("false".into())
                },
            },
            HarnessEvent::ItemDelta {
                turn_id: t1.clone(),
                item_id: ItemId::new("c1"),
                delta: ItemDelta::ToolOutput {
                    output: json!("boom"),
                    is_error: true
                }
            },
            HarnessEvent::ItemFinished {
                turn_id: t1.clone(),
                item_id: ItemId::new("c1"),
                status: ItemStatus::Failed,
                output: None
            },
            HarnessEvent::ItemStarted {
                turn_id: t1.clone(),
                item_id: ItemId::new("m1"),
                parent_item_id: None,
                kind: ItemKind::Message {
                    role: MessageRole::Assistant
                }
            },
            HarnessEvent::ItemDelta {
                turn_id: t1.clone(),
                item_id: ItemId::new("m1"),
                delta: ItemDelta::Text {
                    text: "It failed.".into()
                }
            },
            HarnessEvent::ItemFinished {
                turn_id: t1.clone(),
                item_id: ItemId::new("m1"),
                status: ItemStatus::Completed,
                output: None
            },
            HarnessEvent::TurnFinished {
                turn_id: t1,
                status: TurnStatus::Completed,
                usage: None
            },
            HarnessEvent::TurnStarted {
                turn_id: t2.clone()
            },
            HarnessEvent::ItemStarted {
                turn_id: t2.clone(),
                item_id: ItemId::new("u2"),
                parent_item_id: None,
                kind: ItemKind::Message {
                    role: MessageRole::User
                }
            },
            HarnessEvent::ItemDelta {
                turn_id: t2.clone(),
                item_id: ItemId::new("u2"),
                delta: ItemDelta::Text {
                    text: "/bro".into()
                }
            },
            HarnessEvent::ItemFinished {
                turn_id: t2.clone(),
                item_id: ItemId::new("u2"),
                status: ItemStatus::Completed,
                output: Some(json!([{ "type": "text", "text": "/bro" }])),
            },
            HarnessEvent::TurnFinished {
                turn_id: t2,
                status: TurnStatus::Cancelled,
                usage: None
            },
        ]
    );

    assert_eq!(
        thread_title(&json!({ "name": null, "preview": "first line\nsecond" })).as_deref(),
        Some("first line")
    );
    assert_eq!(
        thread_title(&json!({ "name": "Named", "preview": "x" })).as_deref(),
        Some("Named")
    );
    assert_eq!(
        unix_to_rfc3339(Some(0)).as_deref(),
        Some("1970-01-01T00:00:00+00:00")
    );
}

#[test]
fn mcp_overrides_use_codex_config_keys() {
    let servers = vec![
        McpServerConfig::Stdio {
            name: "fs".into(),
            command: "mcp-fs".into(),
            args: vec!["--root".into(), "/w".into()],
            env: [("K".to_owned(), "V".to_owned())].into(),
        },
        McpServerConfig::Http {
            name: "web".into(),
            url: "https://example.test".into(),
            headers: [("Authorization".to_owned(), "Bearer x".to_owned())].into(),
        },
    ];
    assert_eq!(
        build_mcp_config(&servers),
        Some(json!({
            "fs": { "command": "mcp-fs", "args": ["--root", "/w"], "env": { "K": "V" } },
            "web": { "url": "https://example.test", "http_headers": { "Authorization": "Bearer x" } },
        }))
    );
    assert_eq!(build_mcp_config(&[]), None);
}
