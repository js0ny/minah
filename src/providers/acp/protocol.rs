use std::collections::{BTreeMap, HashSet};

use serde_json::{Value, json};
use uuid::Uuid;

use crate::contract::{
    CommandDescriptor, ContentBlock, HarnessEvent, InteractionAnswer, InteractionId,
    InteractionKind, InteractionOption, InteractionRequest, InteractionResponse, ItemDelta, ItemId,
    ItemKind, ItemStatus, McpServerConfig, MessageRole, ModeInfo, ModelInfo, NoticeLevel,
    SessionConfig, SessionId, TurnId, TurnStatus, Usage,
};
use crate::error::HarnessError;

pub struct AcpTranslator {
    active_turn_id: Option<TurnId>,
    active_text_item: Option<ItemId>,
    active_reasoning_item: Option<ItemId>,
    open_tools: HashSet<String>,
    config: SessionConfig,
    context_tokens: Option<u64>,
    context_window: Option<u64>,
}

impl AcpTranslator {
    pub fn new(initial_config: SessionConfig) -> Self {
        Self {
            active_turn_id: None,
            active_text_item: None,
            active_reasoning_item: None,
            open_tools: HashSet::new(),
            config: initial_config,
            context_tokens: None,
            context_window: None,
        }
    }

    pub fn begin_turn(&mut self, turn_id: TurnId) {
        self.active_turn_id = Some(turn_id);
        self.active_text_item = None;
        self.active_reasoning_item = None;
        self.open_tools.clear();
    }

    pub fn current_turn_id(&self) -> Option<TurnId> {
        self.active_turn_id.clone()
    }

    pub fn current_config(&self) -> SessionConfig {
        self.config.clone()
    }

    pub fn update_config_snapshot(&mut self, config: SessionConfig) {
        self.config = config;
    }

    /// Records a `usage_update` (`used` tokens in a `size`-token window) and returns the
    /// matching `context_usage` event.
    pub fn observe_usage_update(&mut self, update: &Value) -> Option<HarnessEvent> {
        if let Some(used) = update.get("used").and_then(Value::as_u64) {
            self.context_tokens = Some(used);
        }
        if let Some(size) = update.get("size").and_then(Value::as_u64) {
            self.context_window = Some(size);
        }
        self.context_usage_event()
    }

    pub fn context_usage_event(&self) -> Option<HarnessEvent> {
        HarnessEvent::context_usage(self.context_tokens, self.context_window)
    }

    /// Fails whatever turn is active, for an agent process that is gone.
    pub fn abort_turn(&mut self, message: &str) -> Vec<HarnessEvent> {
        let Some(turn_id) = self.active_turn_id.take() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        self.flush_open_items(&turn_id, &mut out);
        for event in &mut out {
            if let HarnessEvent::ItemFinished { status, .. } = event {
                *status = ItemStatus::Failed;
            }
        }
        out.push(HarnessEvent::Notice {
            level: NoticeLevel::Error,
            message: message.to_owned(),
        });
        out.push(HarnessEvent::TurnFinished {
            turn_id,
            status: TurnStatus::Failed,
            usage: None,
        });
        out
    }

    pub fn finish_turn(
        &mut self,
        turn_id: TurnId,
        result_or_error: Result<&Value, &str>,
    ) -> Vec<HarnessEvent> {
        let mut out = Vec::new();
        self.flush_open_items(&turn_id, &mut out);
        self.active_turn_id = None;

        match result_or_error {
            Ok(result) => {
                let stop_reason = result.get("stopReason").and_then(Value::as_str);
                let status = match stop_reason {
                    Some("cancelled" | "canceled") => TurnStatus::Cancelled,
                    Some("error" | "refusal") => TurnStatus::Failed,
                    _ => TurnStatus::Completed,
                };
                let mut usage = extract_acp_usage(result).unwrap_or_default();
                usage.context_tokens = self.context_tokens;
                usage.context_window = self.context_window;
                let usage = (usage != Usage::default()).then_some(usage);
                out.push(HarnessEvent::TurnFinished {
                    turn_id,
                    status,
                    usage,
                });
            }
            Err(_) => {
                out.push(HarnessEvent::TurnFinished {
                    turn_id,
                    status: TurnStatus::Failed,
                    usage: None,
                });
            }
        }
        out
    }

    pub fn translate_notification(&mut self, method: &str, params: &Value) -> Vec<HarnessEvent> {
        if method != "session/update" {
            return vec![HarnessEvent::Extension {
                namespace: format!("acp.{method}"),
                payload: params.clone(),
            }];
        }

        let Some(update) = params.get("update") else {
            return Vec::new();
        };
        let kind = update
            .get("sessionUpdate")
            .and_then(Value::as_str)
            .unwrap_or("");
        let mut out = Vec::new();

        match kind {
            "agent_message_chunk" => {
                let tid = self.ensure_turn(&mut out);
                let text = extract_acp_content_text(update.get("content"));
                self.finish_active_reasoning(&tid, &mut out);
                let item_id = match &self.active_text_item {
                    Some(id) => id.clone(),
                    None => {
                        let id = ItemId::new(Uuid::new_v4().to_string());
                        self.active_text_item = Some(id.clone());
                        out.push(HarnessEvent::ItemStarted {
                            turn_id: tid.clone(),
                            item_id: id.clone(),
                            parent_item_id: None,
                            kind: ItemKind::Message {
                                role: MessageRole::Assistant,
                            },
                        });
                        id
                    }
                };
                if !text.is_empty() {
                    out.push(HarnessEvent::ItemDelta {
                        turn_id: tid,
                        item_id,
                        delta: ItemDelta::Text { text },
                    });
                }
            }
            "agent_thought_chunk" => {
                let tid = self.ensure_turn(&mut out);
                let text = extract_acp_content_text(update.get("content"));
                self.finish_active_text(&tid, &mut out);
                let item_id = match &self.active_reasoning_item {
                    Some(id) => id.clone(),
                    None => {
                        let id = ItemId::new(Uuid::new_v4().to_string());
                        self.active_reasoning_item = Some(id.clone());
                        out.push(HarnessEvent::ItemStarted {
                            turn_id: tid.clone(),
                            item_id: id.clone(),
                            parent_item_id: None,
                            kind: ItemKind::Reasoning,
                        });
                        id
                    }
                };
                if !text.is_empty() {
                    out.push(HarnessEvent::ItemDelta {
                        turn_id: tid,
                        item_id,
                        delta: ItemDelta::Reasoning { text },
                    });
                }
            }
            "user_message_chunk" => {
                let tid = self.ensure_turn(&mut out);
                let text = extract_acp_content_text(update.get("content"));
                let item_id = ItemId::new(Uuid::new_v4().to_string());
                out.push(HarnessEvent::ItemStarted {
                    turn_id: tid.clone(),
                    item_id: item_id.clone(),
                    parent_item_id: None,
                    kind: ItemKind::Message {
                        role: MessageRole::User,
                    },
                });
                if !text.is_empty() {
                    out.push(HarnessEvent::ItemDelta {
                        turn_id: tid.clone(),
                        item_id: item_id.clone(),
                        delta: ItemDelta::Text { text },
                    });
                }
                out.push(HarnessEvent::ItemFinished {
                    turn_id: tid,
                    item_id,
                    status: ItemStatus::Completed,
                    output: None,
                });
            }
            "tool_call" => {
                let tid = self.ensure_turn(&mut out);
                self.finish_active_text(&tid, &mut out);
                self.finish_active_reasoning(&tid, &mut out);
                let call_id = update
                    .get("toolCallId")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| Uuid::new_v4().to_string());
                let title = update
                    .get("title")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
                let name = update
                    .get("kind")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
                    .or_else(|| title.clone())
                    .unwrap_or_else(|| "tool".to_owned());
                let arguments = update
                    .get("rawInput")
                    .or_else(|| update.get("args"))
                    .cloned()
                    .unwrap_or(Value::Null);
                if self.open_tools.insert(call_id.clone()) {
                    out.push(HarnessEvent::ItemStarted {
                        turn_id: tid.clone(),
                        item_id: ItemId::new(call_id.clone()),
                        parent_item_id: None,
                        kind: ItemKind::ToolCall {
                            name,
                            arguments,
                            title,
                        },
                    });
                }
                self.emit_tool_update_details(&tid, &call_id, update, &mut out);
            }
            "tool_call_update" => {
                let tid = self.ensure_turn(&mut out);
                let call_id = update
                    .get("toolCallId")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| Uuid::new_v4().to_string());
                if !self.open_tools.contains(&call_id) {
                    let title = update
                        .get("title")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned);
                    let name = update
                        .get("kind")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned)
                        .or_else(|| title.clone())
                        .unwrap_or_else(|| "tool".to_owned());
                    self.open_tools.insert(call_id.clone());
                    out.push(HarnessEvent::ItemStarted {
                        turn_id: tid.clone(),
                        item_id: ItemId::new(call_id.clone()),
                        parent_item_id: None,
                        kind: ItemKind::ToolCall {
                            name,
                            arguments: update
                                .get("rawInput")
                                .or_else(|| update.get("args"))
                                .cloned()
                                .unwrap_or(Value::Null),
                            title,
                        },
                    });
                }
                self.emit_tool_update_details(&tid, &call_id, update, &mut out);
            }
            "current_mode_update" => {
                if let Some(mode) = update.get("currentModeId").and_then(Value::as_str) {
                    self.config.mode = Some(mode.to_owned());
                    out.push(HarnessEvent::ConfigUpdated(self.config.clone()));
                }
            }
            "config_option_update" | "config_options_update" => {
                if let Some(options) = update.get("configOptions").and_then(Value::as_array) {
                    apply_acp_config_options(&mut self.config, options);
                    out.push(HarnessEvent::ConfigUpdated(self.config.clone()));
                }
            }
            "available_commands_update" => {
                out.push(HarnessEvent::Extension {
                    namespace: "acp.available_commands".into(),
                    payload: update.clone(),
                });
            }
            "plan" => {
                out.push(HarnessEvent::Extension {
                    namespace: "acp.plan".into(),
                    payload: update.clone(),
                });
            }
            "usage_update" => out.extend(self.observe_usage_update(update)),
            _ => {
                out.push(HarnessEvent::Extension {
                    namespace: "acp.update".into(),
                    payload: update.clone(),
                });
            }
        }

        out
    }

    pub fn translate_permission_request(
        &self,
        interaction_id: InteractionId,
        params: &Value,
    ) -> InteractionRequest {
        let tool_call = params.get("toolCall");
        let item_id = tool_call
            .and_then(|tc| tc.get("toolCallId"))
            .and_then(Value::as_str)
            .map(ItemId::new);
        let title = tool_call
            .and_then(|tc| tc.get("title"))
            .and_then(Value::as_str)
            .unwrap_or("Permission requested")
            .to_owned();
        let description = tool_call
            .and_then(|tc| tc.get("rawInput"))
            .filter(|v| !v.is_null())
            .map(|v| v.to_string());

        let options = params
            .get("options")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|opt| {
                        let id = opt.get("optionId").and_then(Value::as_str)?.to_owned();
                        let label = opt
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or(&id)
                            .to_owned();
                        let kind = opt
                            .get("kind")
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned);
                        Some(InteractionOption { id, label, kind })
                    })
                    .collect()
            })
            .unwrap_or_default();

        InteractionRequest {
            id: interaction_id,
            turn_id: self.active_turn_id.clone(),
            item_id,
            kind: InteractionKind::Permission {
                title,
                description,
                options,
            },
        }
    }

    pub fn translate_elicitation_request(
        &self,
        interaction_id: InteractionId,
        params: &Value,
    ) -> InteractionRequest {
        let item_id = params
            .get("toolCallId")
            .and_then(Value::as_str)
            .map(ItemId::new);
        InteractionRequest {
            id: interaction_id,
            turn_id: self.active_turn_id.clone(),
            item_id,
            kind: InteractionKind::Custom {
                method: "elicitation/create".to_owned(),
                payload: params.clone(),
            },
        }
    }

    fn emit_tool_update_details(
        &mut self,
        turn_id: &TurnId,
        call_id: &str,
        update: &Value,
        out: &mut Vec<HarnessEvent>,
    ) {
        let status_str = update.get("status").and_then(Value::as_str);
        let is_error = matches!(status_str, Some("failed" | "error"));

        if let Some(content) = update.get("content").and_then(Value::as_array) {
            for item in content {
                match item.get("type").and_then(Value::as_str) {
                    Some("diff") => {
                        let path = item
                            .get("path")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        let old_text = item
                            .get("oldText")
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned);
                        let new_text = item
                            .get("newText")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        out.push(HarnessEvent::ItemDelta {
                            turn_id: turn_id.clone(),
                            item_id: ItemId::new(call_id),
                            delta: ItemDelta::Diff {
                                path,
                                old_text,
                                new_text,
                            },
                        });
                    }
                    _ => {
                        out.push(HarnessEvent::ItemDelta {
                            turn_id: turn_id.clone(),
                            item_id: ItemId::new(call_id),
                            delta: ItemDelta::ToolOutput {
                                output: item.clone(),
                                is_error,
                            },
                        });
                    }
                }
            }
        } else if let Some(raw_output) = update.get("rawOutput")
            && !raw_output.is_null()
        {
            out.push(HarnessEvent::ItemDelta {
                turn_id: turn_id.clone(),
                item_id: ItemId::new(call_id),
                delta: ItemDelta::ToolOutput {
                    output: raw_output.clone(),
                    is_error,
                },
            });
        }

        match status_str {
            Some("completed") => {
                self.open_tools.remove(call_id);
                out.push(HarnessEvent::ItemFinished {
                    turn_id: turn_id.clone(),
                    item_id: ItemId::new(call_id),
                    status: ItemStatus::Completed,
                    output: update.get("rawOutput").cloned(),
                });
            }
            Some("failed" | "error") => {
                self.open_tools.remove(call_id);
                out.push(HarnessEvent::ItemFinished {
                    turn_id: turn_id.clone(),
                    item_id: ItemId::new(call_id),
                    status: ItemStatus::Failed,
                    output: update.get("rawOutput").cloned(),
                });
            }
            Some("cancelled" | "canceled") => {
                self.open_tools.remove(call_id);
                out.push(HarnessEvent::ItemFinished {
                    turn_id: turn_id.clone(),
                    item_id: ItemId::new(call_id),
                    status: ItemStatus::Cancelled,
                    output: update.get("rawOutput").cloned(),
                });
            }
            _ => {}
        }
    }

    fn ensure_turn(&mut self, out: &mut Vec<HarnessEvent>) -> TurnId {
        if let Some(tid) = &self.active_turn_id {
            return tid.clone();
        }
        let tid = TurnId::new(Uuid::new_v4().to_string());
        self.active_turn_id = Some(tid.clone());
        out.push(HarnessEvent::TurnStarted {
            turn_id: tid.clone(),
        });
        tid
    }

    fn finish_active_text(&mut self, turn_id: &TurnId, out: &mut Vec<HarnessEvent>) {
        if let Some(item_id) = self.active_text_item.take() {
            out.push(HarnessEvent::ItemFinished {
                turn_id: turn_id.clone(),
                item_id,
                status: ItemStatus::Completed,
                output: None,
            });
        }
    }

    fn finish_active_reasoning(&mut self, turn_id: &TurnId, out: &mut Vec<HarnessEvent>) {
        if let Some(item_id) = self.active_reasoning_item.take() {
            out.push(HarnessEvent::ItemFinished {
                turn_id: turn_id.clone(),
                item_id,
                status: ItemStatus::Completed,
                output: None,
            });
        }
    }

    fn flush_open_items(&mut self, turn_id: &TurnId, out: &mut Vec<HarnessEvent>) {
        self.finish_active_text(turn_id, out);
        self.finish_active_reasoning(turn_id, out);
        let mut remaining: Vec<String> = self.open_tools.drain().collect();
        remaining.sort();
        for call_id in remaining {
            out.push(HarnessEvent::ItemFinished {
                turn_id: turn_id.clone(),
                item_id: ItemId::new(call_id),
                status: ItemStatus::Completed,
                output: None,
            });
        }
    }
}

pub fn build_acp_prompt_blocks(blocks: &[ContentBlock]) -> Vec<Value> {
    blocks
        .iter()
        .map(|block| match block {
            ContentBlock::Text { text } => json!({
                "type": "text",
                "text": text,
            }),
            ContentBlock::Blob {
                mime_type,
                data_base64,
            } => {
                if mime_type.starts_with("image/") {
                    json!({
                        "type": "image",
                        "mimeType": mime_type,
                        "data": data_base64,
                    })
                } else if mime_type.starts_with("audio/") {
                    json!({
                        "type": "audio",
                        "mimeType": mime_type,
                        "data": data_base64,
                    })
                } else {
                    json!({
                        "type": "resource",
                        "resource": {
                            "uri": "data:application/octet-stream",
                            "mimeType": mime_type,
                            "blob": data_base64,
                        }
                    })
                }
            }
            ContentBlock::Resource {
                uri,
                label,
                inline_text,
                ..
            } => {
                if let Some(text) = inline_text {
                    json!({
                        "type": "resource",
                        "resource": {
                            "uri": uri,
                            "text": text,
                        }
                    })
                } else {
                    json!({
                        "type": "resource_link",
                        "uri": uri,
                        "name": label.as_deref().unwrap_or(uri.as_str()),
                    })
                }
            }
        })
        .collect()
}

pub fn build_acp_mcp_servers(servers: &[McpServerConfig]) -> Vec<Value> {
    servers
        .iter()
        .map(|srv| match srv {
            McpServerConfig::Stdio {
                name,
                command,
                args,
                env,
            } => {
                let env_arr: Vec<Value> = env
                    .iter()
                    .map(|(k, v)| json!({ "name": k, "value": v }))
                    .collect();
                json!({
                    "name": name,
                    "command": command,
                    "args": args,
                    "env": env_arr,
                })
            }
            McpServerConfig::Http { name, url, headers } => {
                let headers_arr: Vec<Value> = headers
                    .iter()
                    .map(|(k, v)| json!({ "name": k, "value": v }))
                    .collect();
                json!({
                    "type": "http",
                    "name": name,
                    "url": url,
                    "headers": headers_arr,
                })
            }
        })
        .collect()
}

pub fn build_acp_permission_response(
    jsonrpc_id: &Value,
    resp: &InteractionResponse,
    available_options: &[InteractionOption],
) -> Result<Value, HarnessError> {
    let outcome = match &resp.answer {
        InteractionAnswer::Selected { option_id } => {
            if !available_options.iter().any(|o| &o.id == option_id) {
                return Err(HarnessError::InvalidArgument(format!(
                    "unknown option: {option_id}"
                )));
            }
            json!({
                "outcome": "selected",
                "optionId": option_id,
            })
        }
        InteractionAnswer::Cancelled => json!({
            "outcome": "cancelled",
        }),
        InteractionAnswer::Confirmed { confirmed: true } => {
            // A bare confirmation must never widen into a lasting grant.
            let option = available_options
                .iter()
                .find(|o| o.kind.as_deref() == Some("allow_once"))
                .ok_or_else(|| {
                    HarnessError::InvalidArgument(
                        "no one-time permission is offered; select an option explicitly".into(),
                    )
                })?;
            json!({
                "outcome": "selected",
                "optionId": option.id,
            })
        }
        InteractionAnswer::Confirmed { confirmed: false } => json!({
            "outcome": "cancelled",
        }),
        InteractionAnswer::Custom { payload } => payload.clone(),
        InteractionAnswer::Text { .. } => {
            return Err(HarnessError::InvalidArgument(
                "acp permission requests expect selected, confirmed, or cancelled answers".into(),
            ));
        }
    };

    Ok(json!({
        "jsonrpc": "2.0",
        "id": jsonrpc_id,
        "result": {
            "outcome": outcome,
        }
    }))
}

pub fn build_acp_elicitation_response(
    jsonrpc_id: &Value,
    resp: &InteractionResponse,
) -> Result<Value, HarnessError> {
    let result = match &resp.answer {
        InteractionAnswer::Custom { payload } => payload.clone(),
        InteractionAnswer::Cancelled => json!({ "action": "cancel" }),
        InteractionAnswer::Confirmed { confirmed: false } => json!({ "action": "decline" }),
        InteractionAnswer::Confirmed { confirmed: true } => {
            json!({ "action": "accept", "content": {} })
        }
        InteractionAnswer::Selected { .. } | InteractionAnswer::Text { .. } => {
            return Err(HarnessError::InvalidArgument(
                "acp elicitation requests expect custom, confirmed, or cancelled answers".into(),
            ));
        }
    };

    Ok(json!({
        "jsonrpc": "2.0",
        "id": jsonrpc_id,
        "result": result,
    }))
}

pub fn parse_acp_session_response(
    result: &Value,
) -> (SessionId, SessionConfig, Vec<CommandDescriptor>) {
    let session_id = result
        .get("sessionId")
        .and_then(Value::as_str)
        .map(SessionId::new)
        .unwrap_or_else(|| SessionId::new(Uuid::new_v4().to_string()));

    let mut config = SessionConfig::default();

    if let Some(models) = result.get("models") {
        config.model = models
            .get("currentModelId")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        if let Some(arr) = models.get("availableModels").and_then(Value::as_array) {
            config.available_models = arr
                .iter()
                .filter_map(|m| {
                    let id = m.get("modelId").and_then(Value::as_str)?.to_owned();
                    Some(ModelInfo {
                        id,
                        provider: None,
                        name: m.get("name").and_then(Value::as_str).map(ToOwned::to_owned),
                        context_window: None,
                    })
                })
                .collect();
        }
    }

    if let Some(modes) = result.get("modes") {
        config.mode = modes
            .get("currentModeId")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        if let Some(arr) = modes.get("availableModes").and_then(Value::as_array) {
            config.available_modes = arr
                .iter()
                .filter_map(|m| {
                    let id = m.get("id").and_then(Value::as_str)?.to_owned();
                    Some(ModeInfo {
                        id,
                        name: m.get("name").and_then(Value::as_str).map(ToOwned::to_owned),
                        description: m
                            .get("description")
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned),
                    })
                })
                .collect();
        }
    }

    if let Some(options) = result.get("configOptions").and_then(Value::as_array) {
        apply_acp_config_options(&mut config, options);
    }

    let commands = result
        .get("availableCommands")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|c| {
                    let name = c.get("name").and_then(Value::as_str)?.to_owned();
                    Some(CommandDescriptor {
                        name,
                        description: c
                            .get("description")
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned),
                        source: None,
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    (session_id, config, commands)
}

fn apply_acp_config_options(config: &mut SessionConfig, options: &[Value]) {
    let mut extras: BTreeMap<String, Value> = config.extra.clone();
    for opt in options {
        let Some(id) = opt.get("id").and_then(Value::as_str) else {
            continue;
        };
        let current = opt.get("currentValue").cloned();
        match id {
            "model" => {
                if let Some(Value::String(v)) = &current {
                    config.model = Some(v.clone());
                }
            }
            "mode" => {
                if let Some(Value::String(v)) = &current {
                    config.mode = Some(v.clone());
                }
            }
            _ => {
                if let Some(v) = current {
                    extras.insert(id.to_owned(), v);
                }
            }
        }
    }
    config.extra = extras;
}

fn extract_acp_content_text(content: Option<&Value>) -> String {
    let Some(content) = content else {
        return String::new();
    };
    if let Some(text) = content.get("text").and_then(Value::as_str) {
        return text.to_owned();
    }
    if let Some(arr) = content.as_array() {
        return arr
            .iter()
            .filter_map(|item| item.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("");
    }
    String::new()
}

fn extract_acp_usage(result: &Value) -> Option<Usage> {
    let usage = result
        .get("usage")
        .or_else(|| result.get("_meta").and_then(|m| m.get("usage")))
        .or_else(|| {
            result
                .get("_meta")
                .and_then(|m| m.get("antigravity"))
                .and_then(|a| a.get("usage"))
        })?;
    let obj = usage.as_object()?;
    Some(Usage {
        input_tokens: obj
            .get("inputTokens")
            .or_else(|| obj.get("input_tokens"))
            .and_then(Value::as_u64),
        output_tokens: obj
            .get("outputTokens")
            .or_else(|| obj.get("output_tokens"))
            .and_then(Value::as_u64),
        cache_read_tokens: obj
            .get("cacheReadTokens")
            .or_else(|| obj.get("cachedReadTokens"))
            .or_else(|| obj.get("cache_read_tokens"))
            .and_then(Value::as_u64),
        cache_write_tokens: obj
            .get("cacheWriteTokens")
            .or_else(|| obj.get("cachedWriteTokens"))
            .or_else(|| obj.get("cache_write_tokens"))
            .and_then(Value::as_u64),
        reasoning_tokens: obj
            .get("reasoningTokens")
            .or_else(|| obj.get("thoughtTokens"))
            .or_else(|| obj.get("reasoning_tokens"))
            .and_then(Value::as_u64),
        total_tokens: obj
            .get("totalTokens")
            .or_else(|| obj.get("total_tokens"))
            .and_then(Value::as_u64),
        cost_usd: obj
            .get("costUsd")
            .or_else(|| obj.get("cost_usd"))
            .and_then(Value::as_f64),
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translates_and_responds_to_acp_elicitation_create() {
        let translator = AcpTranslator::new(SessionConfig::default());
        let params = json!({
            "sessionId": "s1",
            "toolCallId": "call_99",
            "mode": "form",
            "message": "The agent has 1 question.",
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "q1": {
                        "type": "string",
                        "title": "Pick one",
                        "oneOf": [{ "const": "1", "title": "A" }]
                    }
                }
            }
        });

        let req = translator.translate_elicitation_request(InteractionId::new("ix-1"), &params);
        assert_eq!(req.item_id, Some(ItemId::new("call_99")));
        assert_eq!(
            req.kind,
            InteractionKind::Custom {
                method: "elicitation/create".into(),
                payload: params,
            }
        );

        let accept = build_acp_elicitation_response(
            &json!("1"),
            &InteractionResponse {
                id: InteractionId::new("ix-1"),
                answer: InteractionAnswer::Custom {
                    payload: json!({ "action": "accept", "content": { "q1": "1" } }),
                },
            },
        )
        .expect("accept frame");
        assert_eq!(
            accept,
            json!({
                "jsonrpc": "2.0",
                "id": "1",
                "result": { "action": "accept", "content": { "q1": "1" } }
            })
        );

        let cancel = build_acp_elicitation_response(
            &json!("2"),
            &InteractionResponse {
                id: InteractionId::new("ix-2"),
                answer: InteractionAnswer::Cancelled,
            },
        )
        .expect("cancel frame");
        assert_eq!(
            cancel,
            json!({
                "jsonrpc": "2.0",
                "id": "2",
                "result": { "action": "cancel" }
            })
        );
    }

    fn answer_permission(
        options: &[(&str, &str)],
        answer: InteractionAnswer,
    ) -> Result<Value, HarnessError> {
        let options: Vec<InteractionOption> = options
            .iter()
            .map(|(id, kind)| InteractionOption {
                id: (*id).into(),
                label: (*id).into(),
                kind: Some((*kind).into()),
            })
            .collect();
        build_acp_permission_response(
            &json!(1),
            &InteractionResponse {
                id: InteractionId::new("ix"),
                answer,
            },
            &options,
        )
        .map(|frame| frame["result"]["outcome"].clone())
    }

    #[test]
    fn plain_confirmation_only_grants_a_one_time_permission() {
        let once = ("o", "allow_once");
        let always = ("a", "allow_always");
        let reject = ("r", "reject_once");
        let confirm = InteractionAnswer::Confirmed { confirmed: true };

        for options in [[once, always, reject], [reject, always, once]] {
            assert_eq!(
                answer_permission(&options, confirm.clone()).unwrap(),
                json!({ "outcome": "selected", "optionId": "o" })
            );
        }
        for options in [&[always][..], &[reject], &[always, reject], &[]] {
            let result = answer_permission(options, confirm.clone());
            assert!(
                matches!(result, Err(HarnessError::InvalidArgument(_))),
                "{options:?}: {result:?}"
            );
        }
    }

    #[test]
    fn selected_permission_must_be_an_offered_option() {
        let select = |id: &str| {
            answer_permission(
                &[("a", "allow_always")],
                InteractionAnswer::Selected {
                    option_id: id.into(),
                },
            )
        };
        assert_eq!(
            select("a").unwrap(),
            json!({ "outcome": "selected", "optionId": "a" })
        );
        assert!(matches!(
            select("allow_once"),
            Err(HarnessError::InvalidArgument(_))
        ));
    }

    #[test]
    fn usage_updates_become_context_usage_and_reach_the_turn_result() {
        let mut tr = AcpTranslator::new(SessionConfig::default());
        let update = |used: u64| {
            json!({ "sessionId": "s1", "update": {
                "sessionUpdate": "usage_update", "used": used, "size": 1048576 } })
        };
        assert_eq!(
            tr.translate_notification("session/update", &update(13579)),
            vec![HarnessEvent::Extension {
                namespace: "context_usage".into(),
                payload: json!({ "context_tokens": 13579, "context_window": 1048576 }),
            }]
        );

        let turn = TurnId::new("t1");
        tr.begin_turn(turn.clone());
        let result = json!({ "stopReason": "end_turn", "usage": {
            "inputTokens": 13556, "outputTokens": 23, "cachedReadTokens": 5,
            "cachedWriteTokens": 0, "thoughtTokens": 21, "totalTokens": 13579 } });
        assert_eq!(
            tr.finish_turn(turn.clone(), Ok(&result)),
            vec![HarnessEvent::TurnFinished {
                turn_id: turn,
                status: TurnStatus::Completed,
                usage: Some(Usage {
                    input_tokens: Some(13556),
                    output_tokens: Some(23),
                    cache_read_tokens: Some(5),
                    cache_write_tokens: Some(0),
                    reasoning_tokens: Some(21),
                    total_tokens: Some(13579),
                    cost_usd: None,
                    context_tokens: Some(13579),
                    context_window: Some(1048576),
                }),
            }]
        );
    }
}
