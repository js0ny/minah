use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::contract::{
    CommandDescriptor, ContentBlock, HarnessEvent, InteractionAnswer, InteractionId,
    InteractionKind, InteractionOption, InteractionRequest, ItemDelta, ItemId, ItemKind,
    ItemStatus, McpServerConfig, MessageRole, ModeInfo, ModelInfo, NoticeLevel, SessionConfig,
    SessionState, TurnId, TurnStatus, Usage,
};
use crate::error::HarnessError;

pub const DEFAULT_PERMISSION_MODE: &str = "auto";
pub const THINKING_LEVELS_KEY: &str = "thinking_levels";
pub const ASK_USER_QUESTION_TOOL: &str = "AskUserQuestion";
pub const ELICITATION_METHOD: &str = "elicitation/create";

const PERMISSION_MODES: [(&str, &str, &str); 5] = [
    ("auto", "Auto", "Auto-approve safe actions via classifier"),
    ("default", "Default", "Prompt before edits and commands"),
    ("acceptEdits", "Accept Edits", "Auto-accept file edits"),
    ("plan", "Plan", "Read-only planning mode"),
    (
        "bypassPermissions",
        "Bypass Permissions",
        "Skip permission checks",
    ),
];

const ALLOW_OPTION: &str = "allow";
const DENY_OPTION: &str = "deny";

pub fn available_modes() -> Vec<ModeInfo> {
    PERMISSION_MODES
        .iter()
        .map(|(id, name, description)| ModeInfo {
            id: (*id).to_owned(),
            name: Some((*name).to_owned()),
            description: Some((*description).to_owned()),
        })
        .collect()
}

/// Claude Code reports its pre-`auto` prompt-everything mode as either `default` or `manual`.
fn canonical_mode(mode: &str) -> &str {
    if mode == "manual" { "default" } else { mode }
}

/// Builds the session config and command list from the `initialize` control response.
pub fn parse_initialize(
    response: &Value,
    requested_mode: Option<&str>,
) -> (SessionConfig, Vec<CommandDescriptor>) {
    let mut config = SessionConfig {
        available_modes: available_modes(),
        ..Default::default()
    };

    let mut effort_levels: Vec<String> = Vec::new();
    if let Some(models) = response.get("models").and_then(Value::as_array) {
        for model in models {
            let Some(id) = model
                .get("resolvedModel")
                .or_else(|| model.get("value"))
                .and_then(Value::as_str)
            else {
                continue;
            };
            if model.get("value").and_then(Value::as_str) == Some("default") {
                config.model = Some(id.to_owned());
            }
            if let Some(levels) = model.get("supportedEffortLevels").and_then(Value::as_array) {
                for level in levels.iter().filter_map(Value::as_str) {
                    if !effort_levels.iter().any(|known| known == level) {
                        effort_levels.push(level.to_owned());
                    }
                }
            }
            // `default` is an alias of another listed model; one entry per real model.
            if config.available_models.iter().any(|m| m.id == id) {
                continue;
            }
            config.available_models.push(ModelInfo {
                id: id.to_owned(),
                provider: None,
                name: model_display_name(model),
                context_window: model.get("contextWindow").and_then(Value::as_u64),
            });
        }
    }
    if !effort_levels.is_empty() {
        config
            .extra
            .insert(THINKING_LEVELS_KEY.to_owned(), json!(effort_levels));
    }

    config.mode = Some(
        response
            .get("current_permission_mode")
            .and_then(Value::as_str)
            .or(requested_mode)
            .map(canonical_mode)
            .unwrap_or(DEFAULT_PERMISSION_MODE)
            .to_owned(),
    );

    let commands = response
        .get("commands")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(parse_command).collect())
        .unwrap_or_default();

    (config, commands)
}

/// Concrete entries carry the real name in `displayName`, while `description` may open with a
/// notice ("Newer version available · …"). The `default` alias only says "Default (recommended)"
/// in `displayName`, so its `description` ("Opus 5.5 · For complex work") names the model instead.
fn model_display_name(model: &Value) -> Option<String> {
    let display = model
        .get("displayName")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let is_alias = model.get("value").and_then(Value::as_str) == Some("default");
    let generic_display = display.is_some_and(|d| d.to_ascii_lowercase().starts_with("default"));
    if !is_alias && !generic_display && display.is_some() {
        return display.map(ToOwned::to_owned);
    }

    model
        .get("description")
        .and_then(Value::as_str)
        .and_then(|d| d.split(" · ").next())
        .map(str::trim)
        .filter(|s| {
            !s.is_empty()
                && !s
                    .to_ascii_lowercase()
                    .starts_with("newer version available")
        })
        .or(display)
        .map(ToOwned::to_owned)
}

pub fn parse_command(value: &Value) -> Option<CommandDescriptor> {
    let name = value.get("name").and_then(Value::as_str)?.to_owned();
    let mut description = value
        .get("description")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    if let (Some(desc), Some(ending)) = (
        description.as_mut(),
        value.get("descriptionEnding").and_then(Value::as_str),
    ) && !ending.is_empty()
        && desc.ends_with(ending)
    {
        desc.truncate(desc.len() - ending.len());
    }
    Some(CommandDescriptor {
        name,
        description: description.filter(|d| !d.is_empty()),
        source: value
            .get("source")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
    })
}

/// Fills the model and effort Claude actually applied, from a `get_settings` control response.
pub fn apply_settings_response(config: &mut SessionConfig, response: &Value) {
    let Some(applied) = response.get("applied") else {
        return;
    };
    if let Some(model) = applied.get("model").and_then(Value::as_str) {
        config.model = Some(model.to_owned());
    }
    if let Some(effort) = applied.get("effort").and_then(Value::as_str) {
        config.thinking_level = Some(effort.to_owned());
    }
}

pub fn thinking_levels(config: &SessionConfig) -> Vec<String> {
    config
        .extra
        .get(THINKING_LEVELS_KEY)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

pub fn build_user_message(blocks: &[ContentBlock]) -> Value {
    let content: Vec<Value> = blocks.iter().map(content_block_to_claude).collect();
    json!({
        "type": "user",
        "message": { "role": "user", "content": content },
        "parent_tool_use_id": null,
    })
}

fn content_block_to_claude(block: &ContentBlock) -> Value {
    match block {
        ContentBlock::Text { text } => json!({ "type": "text", "text": text }),
        ContentBlock::Blob {
            mime_type,
            data_base64,
        } => {
            let kind = if mime_type.starts_with("image/") {
                "image"
            } else if mime_type == "application/pdf" {
                "document"
            } else {
                return json!({
                    "type": "text",
                    "text": format!("[Attachment of type {mime_type} omitted: unsupported by Claude Code]"),
                });
            };
            json!({
                "type": kind,
                "source": { "type": "base64", "media_type": mime_type, "data": data_base64 },
            })
        }
        ContentBlock::Resource {
            uri,
            label,
            inline_text,
            ..
        } => {
            let heading = label.as_deref().unwrap_or(uri.as_str());
            let text = match (inline_text, uri.strip_prefix("file://")) {
                (Some(inline), _) => format!("[Resource: {heading} ({uri})]\n{inline}"),
                // Claude Code expands `@path` mentions into file reads.
                (None, Some(path)) => format!("@{path}"),
                (None, None) => format!("[Resource: {heading} ({uri})]"),
            };
            json!({ "type": "text", "text": text })
        }
    }
}

pub fn build_mcp_config(servers: &[McpServerConfig]) -> Option<String> {
    if servers.is_empty() {
        return None;
    }
    let mut map = Map::new();
    for server in servers {
        match server {
            McpServerConfig::Stdio {
                name,
                command,
                args,
                env,
            } => {
                map.insert(
                    name.clone(),
                    json!({ "type": "stdio", "command": command, "args": args, "env": env }),
                );
            }
            McpServerConfig::Http { name, url, headers } => {
                map.insert(
                    name.clone(),
                    json!({ "type": "http", "url": url, "headers": headers }),
                );
            }
        }
    }
    Some(json!({ "mcpServers": map }).to_string())
}

pub fn control_request(request_id: &str, request: Value) -> Value {
    json!({ "type": "control_request", "request_id": request_id, "request": request })
}

pub fn control_success(request_id: &str, response: Value) -> Value {
    json!({
        "type": "control_response",
        "response": { "subtype": "success", "request_id": request_id, "response": response },
    })
}

pub fn control_error(request_id: &str, message: &str) -> Value {
    json!({
        "type": "control_response",
        "response": { "subtype": "error", "request_id": request_id, "error": message },
    })
}

/// A `can_use_tool` request waiting for the user's answer.
#[derive(Debug, Clone)]
pub struct PendingToolRequest {
    pub request_id: String,
    pub tool_name: String,
    pub input: Value,
}

impl PendingToolRequest {
    pub fn from_request(request_id: &str, request: &Value) -> Self {
        Self {
            request_id: request_id.to_owned(),
            tool_name: request
                .get("tool_name")
                .and_then(Value::as_str)
                .unwrap_or("tool")
                .to_owned(),
            input: request.get("input").cloned().unwrap_or_else(|| json!({})),
        }
    }

    fn is_question(&self) -> bool {
        self.tool_name == ASK_USER_QUESTION_TOOL && self.questions().is_some()
    }

    fn questions(&self) -> Option<&Vec<Value>> {
        self.input
            .get("questions")
            .and_then(Value::as_array)
            .filter(|q| !q.is_empty())
    }
}

/// Translates a `can_use_tool` request into a permission prompt, or into the ACP-style
/// `elicitation/create` form for `AskUserQuestion`.
pub fn translate_tool_request(
    pending: &PendingToolRequest,
    request: &Value,
    turn_id: Option<TurnId>,
) -> InteractionRequest {
    let item_id = request
        .get("tool_use_id")
        .and_then(Value::as_str)
        .map(ItemId::new);
    let kind = if pending.is_question() {
        InteractionKind::Custom {
            method: ELICITATION_METHOD.to_owned(),
            payload: question_form(pending, item_id.as_ref()),
        }
    } else {
        let tool = request
            .get("display_name")
            .and_then(Value::as_str)
            .unwrap_or(&pending.tool_name);
        let title = match request.get("description").and_then(Value::as_str) {
            Some(desc) if !desc.is_empty() => format!("{tool}: {desc}"),
            _ => format!("Allow {tool}?"),
        };
        InteractionKind::Permission {
            title,
            description: describe_tool_input(&pending.input),
            options: vec![
                InteractionOption {
                    id: ALLOW_OPTION.into(),
                    label: "Allow".into(),
                    kind: Some("allow_once".into()),
                },
                InteractionOption {
                    id: DENY_OPTION.into(),
                    label: "Deny".into(),
                    kind: Some("reject_once".into()),
                },
            ],
        }
    };
    InteractionRequest {
        id: InteractionId::new(pending.request_id.clone()),
        turn_id,
        item_id,
        kind,
    }
}

fn describe_tool_input(input: &Value) -> Option<String> {
    for key in ["command", "file_path", "path", "url", "pattern"] {
        if let Some(text) = input.get(key).and_then(Value::as_str) {
            return Some(text.to_owned());
        }
    }
    match input {
        Value::Null => None,
        Value::Object(map) if map.is_empty() => None,
        other => serde_json::to_string_pretty(other).ok(),
    }
}

fn question_key(index: usize) -> String {
    format!("q{}", index + 1)
}

fn question_form(pending: &PendingToolRequest, item_id: Option<&ItemId>) -> Value {
    let questions = pending.questions().cloned().unwrap_or_default();
    let mut properties = Map::new();
    for (index, question) in questions.iter().enumerate() {
        let text = question
            .get("question")
            .and_then(Value::as_str)
            .unwrap_or("Question");
        let choices: Vec<Value> = question
            .get("options")
            .and_then(Value::as_array)
            .map(|opts| {
                opts.iter()
                    .filter_map(|opt| opt.get("label").and_then(Value::as_str))
                    .map(|label| json!({ "const": label, "title": label }))
                    .collect()
            })
            .unwrap_or_default();
        let multi = question
            .get("multiSelect")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mut field = if multi {
            json!({ "type": "array", "title": text, "items": { "anyOf": choices } })
        } else {
            json!({ "type": "string", "title": text, "oneOf": choices })
        };
        if let Some(header) = question.get("header").and_then(Value::as_str) {
            field["description"] = json!(header);
        }
        let key = question_key(index);
        properties.insert(
            format!("{key}_other"),
            json!({ "type": "string", "title": "Other" }),
        );
        properties.insert(key, field);
    }
    let count = questions.len();
    json!({
        "mode": "form",
        "message": format!("Claude has {count} question{}.", if count == 1 { "" } else { "s" }),
        "toolCallId": item_id.map(ItemId::as_str),
        "requestedSchema": { "type": "object", "properties": properties },
    })
}

/// The `can_use_tool` response for the user's answer.
pub fn build_tool_response(
    pending: &PendingToolRequest,
    answer: &InteractionAnswer,
) -> Result<Value, HarnessError> {
    if pending.is_question() {
        return build_question_response(pending, answer);
    }
    let allow = match answer {
        InteractionAnswer::Selected { option_id } => option_id == ALLOW_OPTION,
        InteractionAnswer::Confirmed { confirmed } => *confirmed,
        InteractionAnswer::Cancelled => false,
        InteractionAnswer::Custom { payload } => return Ok(payload.clone()),
        InteractionAnswer::Text { .. } => {
            return Err(HarnessError::InvalidArgument(
                "claude permission requests expect selected, confirmed, or cancelled answers"
                    .into(),
            ));
        }
    };
    Ok(if allow {
        json!({ "behavior": "allow", "updatedInput": pending.input })
    } else {
        json!({ "behavior": "deny", "message": "User denied" })
    })
}

fn build_question_response(
    pending: &PendingToolRequest,
    answer: &InteractionAnswer,
) -> Result<Value, HarnessError> {
    let declined = json!({ "behavior": "deny", "message": "User declined to answer" });
    let content = match answer {
        InteractionAnswer::Custom { payload } => {
            if payload.get("action").and_then(Value::as_str) != Some("accept") {
                return Ok(declined);
            }
            payload.get("content").cloned().unwrap_or_else(|| json!({}))
        }
        InteractionAnswer::Cancelled | InteractionAnswer::Confirmed { confirmed: false } => {
            return Ok(declined);
        }
        _ => {
            return Err(HarnessError::InvalidArgument(
                "AskUserQuestion expects a custom elicitation answer or cancel".into(),
            ));
        }
    };

    let mut answers = Map::new();
    for (index, question) in pending.questions().into_iter().flatten().enumerate() {
        let Some(text) = question.get("question").and_then(Value::as_str) else {
            continue;
        };
        let key = question_key(index);
        let mut parts: Vec<String> = match content.get(&key) {
            Some(Value::String(s)) if !s.is_empty() => vec![s.clone()],
            Some(Value::Array(items)) => items
                .iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect(),
            _ => Vec::new(),
        };
        if let Some(other) = content
            .get(format!("{key}_other"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            parts.push(other.to_owned());
        }
        if !parts.is_empty() {
            answers.insert(text.to_owned(), Value::String(parts.join(", ")));
        }
    }

    let mut updated = pending.input.clone();
    if let Some(obj) = updated.as_object_mut() {
        obj.insert("answers".into(), Value::Object(answers));
    }
    Ok(json!({ "behavior": "allow", "updatedInput": updated }))
}

/// Claude tool results carry Anthropic content blocks; images become the MCP-style
/// `{type: "image", data, mimeType}` entries that clients already render as media.
pub fn normalize_tool_result_content(content: Option<&Value>) -> Option<Value> {
    match content? {
        Value::String(s) if s.is_empty() => None,
        Value::String(s) => Some(Value::String(s.clone())),
        Value::Array(items) if items.is_empty() => None,
        Value::Array(items) => Some(Value::Array(
            items.iter().map(normalize_result_entry).collect(),
        )),
        Value::Null => None,
        other => Some(other.clone()),
    }
}

fn normalize_result_entry(entry: &Value) -> Value {
    if entry.get("type").and_then(Value::as_str) == Some("image")
        && let Some(source) = entry.get("source")
        && source.get("type").and_then(Value::as_str) == Some("base64")
    {
        return json!({
            "type": "image",
            "data": source.get("data").cloned().unwrap_or(Value::Null),
            "mimeType": source.get("media_type").cloned().unwrap_or(json!("image/png")),
        });
    }
    entry.clone()
}

pub fn parse_result_usage(result: &Value) -> Option<Usage> {
    let usage = result.get("usage")?;
    let field = |key: &str| usage.get(key).and_then(Value::as_u64);
    let input = field("input_tokens");
    let output = field("output_tokens");
    let cache_read = field("cache_read_input_tokens");
    let cache_write = field("cache_creation_input_tokens");
    let parts = [input, output, cache_read, cache_write];
    let total = parts
        .iter()
        .any(Option::is_some)
        .then(|| parts.iter().flatten().sum());
    Some(Usage {
        input_tokens: input,
        output_tokens: output,
        cache_read_tokens: cache_read,
        cache_write_tokens: cache_write,
        reasoning_tokens: usage
            .get("output_tokens_details")
            .and_then(|d| d.get("thinking_tokens"))
            .and_then(Value::as_u64),
        total_tokens: total,
        cost_usd: result.get("total_cost_usd").and_then(Value::as_f64),
        ..Default::default()
    })
}

/// Tokens one model call occupied in the context window: its whole prompt plus its reply.
pub fn message_context_tokens(usage: &Value) -> Option<u64> {
    let parts: Vec<u64> = [
        "input_tokens",
        "cache_read_input_tokens",
        "cache_creation_input_tokens",
        "output_tokens",
    ]
    .iter()
    .filter_map(|key| usage.get(key).and_then(Value::as_u64))
    .collect();
    (!parts.is_empty()).then(|| parts.iter().sum())
}

/// `modelUsage` can list helper models (e.g. a subagent's) beside the session model; prefer the
/// session model's entry, else the one that consumed the most input.
fn result_context_window(result: &Value, model: Option<&str>) -> Option<u64> {
    let entries = result.get("modelUsage")?.as_object()?;
    let window = |entry: &Value| entry.get("contextWindow").and_then(Value::as_u64);
    if let Some(entry) = model.and_then(|m| entries.get(m)) {
        return window(entry);
    }
    entries
        .values()
        .filter(|entry| window(entry).is_some())
        .max_by_key(|entry| {
            [
                "inputTokens",
                "cacheReadInputTokens",
                "cacheCreationInputTokens",
            ]
            .iter()
            .filter_map(|key| entry.get(key).and_then(Value::as_u64))
            .sum::<u64>()
        })
        .and_then(window)
}

enum StreamBlock {
    Text {
        item_id: ItemId,
        started: bool,
    },
    Thinking {
        item_id: ItemId,
        started: bool,
    },
    Tool {
        id: String,
        name: String,
        json: String,
    },
}

/// Per-turn translation of Claude Code `stream-json` frames into harness events.
pub struct ClaudeTranslator {
    turn_id: Option<TurnId>,
    blocks: HashMap<(Option<String>, u64), StreamBlock>,
    current_message: HashMap<Option<String>, String>,
    streamed_messages: HashSet<String>,
    fallback_counter: HashMap<String, usize>,
    started_tools: HashSet<String>,
    open_tools: Vec<String>,
    interrupt_requested: bool,
    /// Occupancy after the turn's latest top-level model call; `result.usage` instead sums
    /// every call of the turn, so it overcounts once tools run.
    context_tokens: Option<u64>,
    config: SessionConfig,
    commands: Vec<CommandDescriptor>,
}

impl ClaudeTranslator {
    pub fn new(config: SessionConfig) -> Self {
        Self {
            turn_id: None,
            blocks: HashMap::new(),
            current_message: HashMap::new(),
            streamed_messages: HashSet::new(),
            fallback_counter: HashMap::new(),
            started_tools: HashSet::new(),
            open_tools: Vec::new(),
            interrupt_requested: false,
            context_tokens: None,
            config,
            commands: Vec::new(),
        }
    }

    /// The command list `SessionReady` announced; later identical lists are not re-emitted.
    pub fn set_commands(&mut self, commands: Vec<CommandDescriptor>) {
        self.commands = commands;
    }

    pub fn config(&self) -> &SessionConfig {
        &self.config
    }

    pub fn config_mut(&mut self) -> &mut SessionConfig {
        &mut self.config
    }

    pub fn current_turn_id(&self) -> Option<TurnId> {
        self.turn_id.clone()
    }

    pub fn begin_turn(&mut self, turn_id: TurnId) {
        self.turn_id = Some(turn_id);
        self.blocks.clear();
        self.current_message.clear();
        self.open_tools.clear();
        self.interrupt_requested = false;
        self.context_tokens = None;
    }

    pub fn mark_interrupt_requested(&mut self) {
        self.interrupt_requested = true;
    }

    pub fn translate(&mut self, frame: &Value) -> Vec<HarnessEvent> {
        let mut out = Vec::new();
        let parent = frame
            .get("parent_tool_use_id")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        match frame.get("type").and_then(Value::as_str) {
            Some("stream_event") => {
                if let Some(event) = frame.get("event") {
                    self.on_stream_event(parent, event, &mut out);
                }
            }
            Some("assistant") => self.on_assistant(parent, frame, &mut out),
            Some("user") => self.on_user(frame, &mut out),
            Some("result") => self.on_result(frame, &mut out),
            Some("system") => self.on_system(frame, &mut out),
            _ => {}
        }
        out
    }

    /// Ends the active turn as failed, e.g. when the Claude process exits mid-turn.
    pub fn abort_turn(&mut self, message: &str) -> Vec<HarnessEvent> {
        let mut out = Vec::new();
        let Some(turn_id) = self.turn_id.take() else {
            return out;
        };
        self.flush(&turn_id, ItemStatus::Failed, &mut out);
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

    fn ensure_turn(&mut self, out: &mut Vec<HarnessEvent>) -> TurnId {
        if let Some(turn_id) = &self.turn_id {
            return turn_id.clone();
        }
        // Claude can act without a prompt from us (background task wake-ups, scheduled jobs).
        let turn_id = TurnId::new(Uuid::new_v4().to_string());
        self.begin_turn(turn_id.clone());
        out.push(HarnessEvent::SessionStateChanged {
            state: SessionState::Running,
        });
        out.push(HarnessEvent::TurnStarted {
            turn_id: turn_id.clone(),
        });
        turn_id
    }

    fn on_stream_event(
        &mut self,
        parent: Option<String>,
        event: &Value,
        out: &mut Vec<HarnessEvent>,
    ) {
        let index = event.get("index").and_then(Value::as_u64).unwrap_or(0);
        match event.get("type").and_then(Value::as_str) {
            Some("message_start") => {
                if let Some(id) = event
                    .get("message")
                    .and_then(|m| m.get("id"))
                    .and_then(Value::as_str)
                {
                    self.streamed_messages.insert(id.to_owned());
                    self.current_message.insert(parent, id.to_owned());
                }
            }
            // Carries the final output count; the `assistant` frame's is only partial.
            Some("message_delta") if parent.is_none() => {
                if let Some(tokens) = event.get("usage").and_then(message_context_tokens) {
                    self.context_tokens = Some(tokens);
                }
            }
            Some("content_block_start") => {
                let Some(block) = event.get("content_block") else {
                    return;
                };
                let message_id = self
                    .current_message
                    .get(&parent)
                    .cloned()
                    .unwrap_or_else(|| Uuid::new_v4().to_string());
                let item_id = ItemId::new(format!("{message_id}:{index}"));
                let state = match block.get("type").and_then(Value::as_str) {
                    Some("text") => StreamBlock::Text {
                        item_id,
                        started: false,
                    },
                    Some("thinking") => StreamBlock::Thinking {
                        item_id,
                        started: false,
                    },
                    Some("tool_use" | "server_tool_use" | "mcp_tool_use") => StreamBlock::Tool {
                        id: block
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned(),
                        name: block
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("tool")
                            .to_owned(),
                        json: String::new(),
                    },
                    _ => return,
                };
                let key = (parent.clone(), index);
                self.blocks.insert(key.clone(), state);
                let initial = block
                    .get("text")
                    .or_else(|| block.get("thinking"))
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if !initial.is_empty() {
                    self.push_block_text(&key, parent.as_deref(), initial, out);
                }
            }
            Some("content_block_delta") => {
                let Some(delta) = event.get("delta") else {
                    return;
                };
                let key = (parent.clone(), index);
                match delta.get("type").and_then(Value::as_str) {
                    Some("text_delta") | Some("thinking_delta") => {
                        let text = delta
                            .get("text")
                            .or_else(|| delta.get("thinking"))
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        if !text.is_empty() {
                            self.push_block_text(&key, parent.as_deref(), text, out);
                        }
                    }
                    Some("input_json_delta") => {
                        if let Some(StreamBlock::Tool { json, .. }) = self.blocks.get_mut(&key) {
                            json.push_str(
                                delta
                                    .get("partial_json")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default(),
                            );
                        }
                    }
                    _ => {}
                }
            }
            Some("content_block_stop") => {
                let Some(block) = self.blocks.remove(&(parent.clone(), index)) else {
                    return;
                };
                match block {
                    StreamBlock::Text { item_id, started }
                    | StreamBlock::Thinking { item_id, started } => {
                        if started {
                            let turn_id = self.ensure_turn(out);
                            out.push(HarnessEvent::ItemFinished {
                                turn_id,
                                item_id,
                                status: ItemStatus::Completed,
                                output: None,
                            });
                        }
                    }
                    StreamBlock::Tool { id, name, json } => {
                        let arguments = if json.trim().is_empty() {
                            json!({})
                        } else {
                            serde_json::from_str(&json).unwrap_or(Value::String(json))
                        };
                        self.start_tool(parent.as_deref(), &id, &name, arguments, out);
                    }
                }
            }
            _ => {}
        }
    }

    fn push_block_text(
        &mut self,
        key: &(Option<String>, u64),
        parent: Option<&str>,
        text: &str,
        out: &mut Vec<HarnessEvent>,
    ) {
        let turn_id = self.ensure_turn(out);
        let Some(block) = self.blocks.get_mut(key) else {
            return;
        };
        let (item_id, started, kind, delta) = match block {
            StreamBlock::Text { item_id, started } => (
                item_id,
                started,
                ItemKind::Message {
                    role: MessageRole::Assistant,
                },
                ItemDelta::Text {
                    text: text.to_owned(),
                },
            ),
            StreamBlock::Thinking { item_id, started } => (
                item_id,
                started,
                ItemKind::Reasoning,
                ItemDelta::Reasoning {
                    text: text.to_owned(),
                },
            ),
            StreamBlock::Tool { .. } => return,
        };
        // Started lazily: Claude often streams thinking blocks whose text is redacted to "".
        if !*started {
            *started = true;
            out.push(HarnessEvent::ItemStarted {
                turn_id: turn_id.clone(),
                item_id: item_id.clone(),
                parent_item_id: parent.map(ItemId::new),
                kind,
            });
        }
        out.push(HarnessEvent::ItemDelta {
            turn_id,
            item_id: item_id.clone(),
            delta,
        });
    }

    fn start_tool(
        &mut self,
        parent: Option<&str>,
        id: &str,
        name: &str,
        arguments: Value,
        out: &mut Vec<HarnessEvent>,
    ) {
        if id.is_empty() || !self.started_tools.insert(id.to_owned()) {
            return;
        }
        let turn_id = self.ensure_turn(out);
        self.open_tools.push(id.to_owned());
        out.push(HarnessEvent::ItemStarted {
            turn_id,
            item_id: ItemId::new(id),
            parent_item_id: parent.map(ItemId::new),
            kind: ItemKind::ToolCall {
                name: name.to_owned(),
                arguments,
                title: None,
            },
        });
    }

    /// Complete `assistant` frames repeat what was streamed; only tool calls not yet started and
    /// messages that were never streamed (e.g. a subagent's) produce events here.
    fn on_assistant(&mut self, parent: Option<String>, frame: &Value, out: &mut Vec<HarnessEvent>) {
        let Some(message) = frame.get("message") else {
            return;
        };
        let message_id = message
            .get("id")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| Uuid::new_v4().to_string());
        let streamed = self.streamed_messages.contains(&message_id);
        // Subagents run in their own context window.
        if parent.is_none()
            && let Some(tokens) = message.get("usage").and_then(message_context_tokens)
        {
            self.context_tokens = Some(tokens);
        }
        let Some(content) = message.get("content").and_then(Value::as_array) else {
            return;
        };
        for block in content {
            match block.get("type").and_then(Value::as_str) {
                Some("tool_use" | "server_tool_use" | "mcp_tool_use") => {
                    let id = block.get("id").and_then(Value::as_str).unwrap_or_default();
                    let name = block.get("name").and_then(Value::as_str).unwrap_or("tool");
                    let input = block.get("input").cloned().unwrap_or_else(|| json!({}));
                    self.start_tool(parent.as_deref(), id, name, input, out);
                }
                Some(kind @ ("text" | "thinking")) if !streamed => {
                    let text = block
                        .get(kind)
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    if text.is_empty() {
                        continue;
                    }
                    let counter = self.fallback_counter.entry(message_id.clone()).or_default();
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
                    let turn_id = self.ensure_turn(out);
                    out.push(HarnessEvent::ItemStarted {
                        turn_id: turn_id.clone(),
                        item_id: item_id.clone(),
                        parent_item_id: parent.as_deref().map(ItemId::new),
                        kind: item_kind,
                    });
                    out.push(HarnessEvent::ItemDelta {
                        turn_id: turn_id.clone(),
                        item_id: item_id.clone(),
                        delta,
                    });
                    out.push(HarnessEvent::ItemFinished {
                        turn_id,
                        item_id,
                        status: ItemStatus::Completed,
                        output: None,
                    });
                }
                _ => {}
            }
        }
    }

    /// `user` frames echo tool results; any plain text in them (e.g. the interrupt marker) is
    /// Claude's own bookkeeping, not something the user typed.
    fn on_user(&mut self, frame: &Value, out: &mut Vec<HarnessEvent>) {
        let Some(content) = frame
            .get("message")
            .and_then(|m| m.get("content"))
            .and_then(Value::as_array)
        else {
            return;
        };
        for block in content {
            if block.get("type").and_then(Value::as_str) != Some("tool_result") {
                continue;
            }
            let Some(tool_use_id) = block.get("tool_use_id").and_then(Value::as_str) else {
                continue;
            };
            let turn_id = self.ensure_turn(out);
            let is_error = block
                .get("is_error")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let item_id = ItemId::new(tool_use_id);
            if let Some(output) = normalize_tool_result_content(block.get("content")) {
                out.push(HarnessEvent::ItemDelta {
                    turn_id: turn_id.clone(),
                    item_id: item_id.clone(),
                    delta: ItemDelta::ToolOutput { output, is_error },
                });
            }
            self.open_tools.retain(|id| id != tool_use_id);
            out.push(HarnessEvent::ItemFinished {
                turn_id,
                item_id,
                status: if is_error {
                    ItemStatus::Failed
                } else {
                    ItemStatus::Completed
                },
                output: None,
            });
        }
    }

    fn on_result(&mut self, frame: &Value, out: &mut Vec<HarnessEvent>) {
        let turn_id = self.ensure_turn(out);
        let is_error = frame
            .get("is_error")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let subtype = frame.get("subtype").and_then(Value::as_str);
        let aborted = frame
            .get("terminal_reason")
            .and_then(Value::as_str)
            .is_some_and(|r| r.starts_with("aborted"));
        let status = if subtype == Some("success") && !is_error {
            TurnStatus::Completed
        } else if aborted || self.interrupt_requested {
            TurnStatus::Cancelled
        } else {
            TurnStatus::Failed
        };

        let open_status = match status {
            TurnStatus::Completed => ItemStatus::Completed,
            TurnStatus::Cancelled => ItemStatus::Cancelled,
            TurnStatus::Failed => ItemStatus::Failed,
        };
        self.flush(&turn_id, open_status, out);

        if status == TurnStatus::Failed {
            out.push(HarnessEvent::Notice {
                level: NoticeLevel::Error,
                message: result_error_message(frame),
            });
        }
        let mut usage = parse_result_usage(frame).unwrap_or_default();
        usage.context_tokens = self.context_tokens.take();
        usage.context_window = result_context_window(frame, self.config.model.as_deref());
        let usage = (usage != Usage::default()).then_some(usage);
        out.push(HarnessEvent::TurnFinished {
            turn_id,
            status,
            usage,
        });
        out.push(HarnessEvent::SessionStateChanged {
            state: SessionState::Idle,
        });
        self.turn_id = None;
        self.interrupt_requested = false;
    }

    fn flush(&mut self, turn_id: &TurnId, tool_status: ItemStatus, out: &mut Vec<HarnessEvent>) {
        let mut pending: Vec<_> = self.blocks.drain().collect();
        pending.sort_by_key(|((_, index), _)| *index);
        for (_, block) in pending {
            if let StreamBlock::Text {
                item_id,
                started: true,
            }
            | StreamBlock::Thinking {
                item_id,
                started: true,
            } = block
            {
                out.push(HarnessEvent::ItemFinished {
                    turn_id: turn_id.clone(),
                    item_id,
                    status: ItemStatus::Completed,
                    output: None,
                });
            }
        }
        for id in self.open_tools.drain(..) {
            out.push(HarnessEvent::ItemFinished {
                turn_id: turn_id.clone(),
                item_id: ItemId::new(id),
                status: tool_status,
                output: None,
            });
        }
    }

    fn on_system(&mut self, frame: &Value, out: &mut Vec<HarnessEvent>) {
        match frame.get("subtype").and_then(Value::as_str) {
            Some("init") => {
                let mut changed = false;
                if let Some(model) = frame.get("model").and_then(Value::as_str)
                    && self.config.model.as_deref() != Some(model)
                {
                    self.config.model = Some(model.to_owned());
                    changed = true;
                }
                changed |= self.observe_mode(frame.get("permissionMode"));
                if changed {
                    out.push(HarnessEvent::ConfigUpdated(self.config.clone()));
                }
            }
            Some("status") => {
                if self.observe_mode(frame.get("permissionMode")) {
                    out.push(HarnessEvent::ConfigUpdated(self.config.clone()));
                }
            }
            Some("commands_changed") => {
                if let Some(commands) = frame.get("commands").and_then(Value::as_array) {
                    let commands: Vec<CommandDescriptor> =
                        commands.iter().filter_map(parse_command).collect();
                    if commands == self.commands {
                        return;
                    }
                    self.commands = commands.clone();
                    out.push(HarnessEvent::Extension {
                        namespace: "claude.commands".into(),
                        payload: json!({ "commands": commands }),
                    });
                }
            }
            Some("compact_boundary") => {
                out.push(HarnessEvent::Extension {
                    namespace: "claude.compact_boundary".into(),
                    payload: frame.clone(),
                });
            }
            _ => {}
        }
    }

    fn observe_mode(&mut self, mode: Option<&Value>) -> bool {
        let Some(mode) = mode.and_then(Value::as_str).map(canonical_mode) else {
            return false;
        };
        if self.config.mode.as_deref() == Some(mode) {
            return false;
        }
        self.config.mode = Some(mode.to_owned());
        true
    }

    /// Records a config change made through a control request; `None` when nothing changed.
    pub fn apply_patch(
        &mut self,
        model: Option<&str>,
        mode: Option<&str>,
        thinking_level: Option<&str>,
    ) -> Option<SessionConfig> {
        let mut changed = false;
        let mut set = |slot: &mut Option<String>, value: Option<&str>| {
            if let Some(v) = value
                && slot.as_deref() != Some(v)
            {
                *slot = Some(v.to_owned());
                changed = true;
            }
        };
        set(&mut self.config.model, model);
        set(&mut self.config.mode, mode.map(canonical_mode));
        set(&mut self.config.thinking_level, thinking_level);
        changed.then(|| self.config.clone())
    }
}

fn result_error_message(frame: &Value) -> String {
    if let Some(errors) = frame.get("errors").and_then(Value::as_array) {
        let joined: Vec<String> = errors
            .iter()
            .map(|e| {
                e.as_str()
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| e.to_string())
            })
            .collect();
        if !joined.is_empty() {
            return joined.join("; ");
        }
    }
    if let Some(result) = frame.get("result").and_then(Value::as_str)
        && !result.is_empty()
    {
        return result.to_owned();
    }
    format!(
        "claude turn failed ({})",
        frame
            .get("subtype")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::InteractionAnswer;

    fn translate_all(tr: &mut ClaudeTranslator, frames: &[Value]) -> Vec<HarnessEvent> {
        frames.iter().flat_map(|f| tr.translate(f)).collect()
    }

    fn stream(event: Value) -> Value {
        json!({ "type": "stream_event", "event": event, "parent_tool_use_id": null })
    }

    #[test]
    fn model_display_name_prefers_display_name_over_notice_description() {
        let name = |m: Value| model_display_name(&m);
        assert_eq!(
            name(json!({ "value": "sonnet", "displayName": "Sonnet 5.5",
                "description": "Newer version available · Consider upgrading" }))
            .as_deref(),
            Some("Sonnet 5.5")
        );
        assert_eq!(
            name(json!({ "value": "opus", "displayName": "Opus 5.5",
                "description": "Newer version available" }))
            .as_deref(),
            Some("Opus 5.5")
        );
        assert_eq!(
            name(
                json!({ "value": "default", "displayName": "Default (recommended)",
                "description": "Opus 5.6 · Most capable for complex work" })
            )
            .as_deref(),
            Some("Opus 5.6")
        );
    }

    #[test]
    fn initialize_yields_deduplicated_models_efforts_modes_and_commands() {
        let levels = json!(["low", "medium", "high", "xhigh", "max"]);
        let response = json!({
            "commands": [
                { "name": "bro", "description": "Restate it. (user)", "descriptionEnding": " (user)", "source": "user" },
                { "name": "compact", "description": "Compact the conversation" }
            ],
            "models": [
                { "value": "default", "resolvedModel": "claude-opus-5-5", "displayName": "Default (recommended)",
                  "description": "Opus 5.5 · For complex work", "supportedEffortLevels": levels },
                { "value": "opus", "resolvedModel": "claude-opus-5-5", "displayName": "Opus",
                  "description": "Opus 5.5 · For complex work", "supportedEffortLevels": levels },
                { "value": "haiku", "resolvedModel": "claude-haiku-5-5", "displayName": "Haiku",
                  "description": "Haiku 5.5 · Fastest", "supportedEffortLevels": ["low", "high"] }
            ],
            "current_permission_mode": "auto"
        });

        let (config, commands) = parse_initialize(&response, None);
        assert_eq!(config.model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(config.mode.as_deref(), Some("auto"));
        let ids: Vec<_> = config
            .available_models
            .iter()
            .map(|m| m.id.as_str())
            .collect();
        assert_eq!(ids, ["claude-opus-5-5", "claude-haiku-5-5"]);
        assert_eq!(config.available_models[0].name.as_deref(), Some("Opus 5.5"));
        assert_eq!(config.available_models[0].provider, None);
        assert_eq!(
            config.extra[THINKING_LEVELS_KEY],
            json!(["low", "medium", "high", "xhigh", "max"])
        );
        let modes: Vec<_> = config
            .available_modes
            .iter()
            .map(|m| m.id.as_str())
            .collect();
        assert_eq!(
            modes,
            [
                "auto",
                "default",
                "acceptEdits",
                "plan",
                "bypassPermissions"
            ]
        );
        assert_eq!(commands.len(), 2);
        assert_eq!(commands[0].description.as_deref(), Some("Restate it."));
        assert_eq!(commands[0].source.as_deref(), Some("user"));

        let (config, _) = parse_initialize(&json!({}), Some("plan"));
        assert_eq!(config.mode.as_deref(), Some("plan"));
        let (config, _) = parse_initialize(&json!({ "current_permission_mode": "manual" }), None);
        assert_eq!(config.mode.as_deref(), Some("default"));
        let (config, _) = parse_initialize(&json!({}), None);
        assert_eq!(config.mode.as_deref(), Some(DEFAULT_PERMISSION_MODE));

        let mut config = SessionConfig::default();
        apply_settings_response(
            &mut config,
            &json!({ "applied": { "model": "claude-haiku-5-5", "effort": "medium" } }),
        );
        assert_eq!(config.model.as_deref(), Some("claude-haiku-5-5"));
        assert_eq!(config.thinking_level.as_deref(), Some("medium"));
    }

    #[test]
    fn streams_thinking_text_tool_calls_results_and_usage() {
        let mut tr = ClaudeTranslator::new(SessionConfig::default());
        let turn = TurnId::new("t1");
        tr.begin_turn(turn.clone());
        let image = json!({ "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": "AAAA" } });

        let events = translate_all(
            &mut tr,
            &[
                stream(json!({ "type": "message_start", "message": { "id": "msg_1" } })),
                stream(json!({ "type": "content_block_start", "index": 0,
                    "content_block": { "type": "tool_use", "id": "toolu_1", "name": "Read", "input": {} } })),
                stream(json!({ "type": "content_block_delta", "index": 0,
                    "delta": { "type": "input_json_delta", "partial_json": "{\"file_" } })),
                stream(json!({ "type": "content_block_delta", "index": 0,
                    "delta": { "type": "input_json_delta", "partial_json": "path\": \"a.png\"}" } })),
                // The complete frame arrives before content_block_stop and must not duplicate the call.
                json!({ "type": "assistant", "parent_tool_use_id": null, "message": { "id": "msg_1",
                    "content": [{ "type": "tool_use", "id": "toolu_1", "name": "Read", "input": { "file_path": "a.png" } }],
                    "usage": { "input_tokens": 2, "cache_read_input_tokens": 50, "cache_creation_input_tokens": 10, "output_tokens": 3 } } }),
                stream(json!({ "type": "content_block_stop", "index": 0 })),
                json!({ "type": "user", "parent_tool_use_id": null, "message": { "role": "user",
                    "content": [{ "type": "tool_result", "tool_use_id": "toolu_1", "content": [image] }] } }),
                stream(json!({ "type": "message_start", "message": { "id": "msg_2" } })),
                stream(json!({ "type": "content_block_start", "index": 0,
                    "content_block": { "type": "thinking", "thinking": "" } })),
                stream(json!({ "type": "content_block_delta", "index": 0,
                    "delta": { "type": "thinking_delta", "thinking": "" } })),
                stream(json!({ "type": "content_block_stop", "index": 0 })),
                stream(json!({ "type": "content_block_start", "index": 1,
                    "content_block": { "type": "thinking", "thinking": "" } })),
                stream(json!({ "type": "content_block_delta", "index": 1,
                    "delta": { "type": "thinking_delta", "thinking": "Looking." } })),
                stream(json!({ "type": "content_block_stop", "index": 1 })),
                stream(json!({ "type": "content_block_start", "index": 2,
                    "content_block": { "type": "text", "text": "" } })),
                stream(json!({ "type": "content_block_delta", "index": 2,
                    "delta": { "type": "text_delta", "text": "It is " } })),
                stream(json!({ "type": "content_block_delta", "index": 2,
                    "delta": { "type": "text_delta", "text": "red." } })),
                // The complete frame's output count is partial; message_delta carries the final one.
                json!({ "type": "assistant", "parent_tool_use_id": null, "message": { "id": "msg_2",
                    "content": [{ "type": "text", "text": "It is red." }],
                    "usage": { "input_tokens": 2, "cache_read_input_tokens": 50, "cache_creation_input_tokens": 10, "output_tokens": 1 } } }),
                stream(json!({ "type": "content_block_stop", "index": 2 })),
                stream(json!({ "type": "message_delta",
                    "usage": { "input_tokens": 2, "cache_read_input_tokens": 50, "cache_creation_input_tokens": 10, "output_tokens": 7 } })),
                json!({ "type": "result", "subtype": "success", "is_error": false, "total_cost_usd": 0.5,
                    "usage": { "input_tokens": 4, "output_tokens": 10, "cache_read_input_tokens": 100,
                               "cache_creation_input_tokens": 20, "output_tokens_details": { "thinking_tokens": 3 } },
                    "modelUsage": {
                        "claude-haiku-5-5": { "inputTokens": 1, "contextWindow": 1000000 },
                        "claude-opus-5-5": { "inputTokens": 3, "cacheReadInputTokens": 100, "contextWindow": 200000 } } }),
            ],
        );

        let tool = ItemId::new("toolu_1");
        let reasoning = ItemId::new("msg_2:1");
        let text = ItemId::new("msg_2:2");
        let expected = vec![
            HarnessEvent::ItemStarted {
                turn_id: turn.clone(),
                item_id: tool.clone(),
                parent_item_id: None,
                kind: ItemKind::ToolCall {
                    name: "Read".into(),
                    arguments: json!({ "file_path": "a.png" }),
                    title: None,
                },
            },
            HarnessEvent::ItemDelta {
                turn_id: turn.clone(),
                item_id: tool.clone(),
                delta: ItemDelta::ToolOutput {
                    output: json!([{ "type": "image", "data": "AAAA", "mimeType": "image/png" }]),
                    is_error: false,
                },
            },
            HarnessEvent::ItemFinished {
                turn_id: turn.clone(),
                item_id: tool,
                status: ItemStatus::Completed,
                output: None,
            },
            HarnessEvent::ItemStarted {
                turn_id: turn.clone(),
                item_id: reasoning.clone(),
                parent_item_id: None,
                kind: ItemKind::Reasoning,
            },
            HarnessEvent::ItemDelta {
                turn_id: turn.clone(),
                item_id: reasoning.clone(),
                delta: ItemDelta::Reasoning {
                    text: "Looking.".into(),
                },
            },
            HarnessEvent::ItemFinished {
                turn_id: turn.clone(),
                item_id: reasoning,
                status: ItemStatus::Completed,
                output: None,
            },
            HarnessEvent::ItemStarted {
                turn_id: turn.clone(),
                item_id: text.clone(),
                parent_item_id: None,
                kind: ItemKind::Message {
                    role: MessageRole::Assistant,
                },
            },
            HarnessEvent::ItemDelta {
                turn_id: turn.clone(),
                item_id: text.clone(),
                delta: ItemDelta::Text {
                    text: "It is ".into(),
                },
            },
            HarnessEvent::ItemDelta {
                turn_id: turn.clone(),
                item_id: text.clone(),
                delta: ItemDelta::Text {
                    text: "red.".into(),
                },
            },
            HarnessEvent::ItemFinished {
                turn_id: turn.clone(),
                item_id: text,
                status: ItemStatus::Completed,
                output: None,
            },
            HarnessEvent::TurnFinished {
                turn_id: turn,
                status: TurnStatus::Completed,
                usage: Some(Usage {
                    input_tokens: Some(4),
                    output_tokens: Some(10),
                    cache_read_tokens: Some(100),
                    cache_write_tokens: Some(20),
                    reasoning_tokens: Some(3),
                    total_tokens: Some(134),
                    cost_usd: Some(0.5),
                    context_tokens: Some(69),
                    context_window: Some(200000),
                }),
            },
            HarnessEvent::SessionStateChanged {
                state: SessionState::Idle,
            },
        ];
        assert_eq!(events, expected);
        assert!(tr.current_turn_id().is_none());
    }

    #[test]
    fn context_usage_ignores_subagents_and_prefers_the_session_models_window() {
        let config = SessionConfig {
            model: Some("claude-haiku-5-5".into()),
            ..Default::default()
        };
        let mut tr = ClaudeTranslator::new(config);
        tr.begin_turn(TurnId::new("t1"));
        let events = translate_all(
            &mut tr,
            &[
                json!({ "type": "assistant", "parent_tool_use_id": null, "message": { "id": "msg_1",
                    "content": [], "usage": { "input_tokens": 40, "output_tokens": 2 } } }),
                json!({ "type": "assistant", "parent_tool_use_id": "toolu_task", "message": { "id": "msg_sub",
                    "content": [], "usage": { "input_tokens": 9000, "output_tokens": 9 } } }),
                json!({ "type": "result", "subtype": "success", "is_error": false,
                    "modelUsage": {
                        "claude-haiku-5-5": { "inputTokens": 1, "contextWindow": 1000000 },
                        "claude-opus-5-5": { "inputTokens": 9000, "contextWindow": 200000 } } }),
            ],
        );
        assert!(events.contains(&HarnessEvent::TurnFinished {
            turn_id: TurnId::new("t1"),
            status: TurnStatus::Completed,
            usage: Some(Usage {
                context_tokens: Some(42),
                context_window: Some(1000000),
                ..Default::default()
            }),
        }));
    }

    #[test]
    fn interrupted_turn_cancels_open_items_and_ignores_the_interrupt_marker() {
        let mut tr = ClaudeTranslator::new(SessionConfig::default());
        let turn = TurnId::new("t1");
        tr.begin_turn(turn.clone());
        tr.mark_interrupt_requested();
        let events = translate_all(
            &mut tr,
            &[
                json!({ "type": "assistant", "parent_tool_use_id": null, "message": { "id": "m",
                    "content": [{ "type": "tool_use", "id": "toolu_9", "name": "Bash", "input": { "command": "sleep 9" } }] } }),
                json!({ "type": "user", "message": { "role": "user",
                    "content": [{ "type": "text", "text": "[Request interrupted by user]" }] } }),
                json!({ "type": "result", "subtype": "error_during_execution", "is_error": true,
                    "terminal_reason": "aborted_streaming", "usage": { "input_tokens": 1, "output_tokens": 0 } }),
            ],
        );
        assert!(events.contains(&HarnessEvent::ItemFinished {
            turn_id: turn.clone(),
            item_id: ItemId::new("toolu_9"),
            status: ItemStatus::Cancelled,
            output: None,
        }));
        assert!(events.iter().any(|e| matches!(
            e,
            HarnessEvent::TurnFinished {
                status: TurnStatus::Cancelled,
                ..
            }
        )));
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, HarnessEvent::Notice { .. }))
        );
        assert!(!events.iter().any(|e| matches!(
            e,
            HarnessEvent::ItemStarted {
                kind: ItemKind::Message {
                    role: MessageRole::User
                },
                ..
            }
        )));
    }

    #[test]
    fn unprompted_activity_opens_a_turn_and_subagent_messages_nest() {
        let mut tr = ClaudeTranslator::new(SessionConfig::default());
        let events = tr.translate(&json!({
            "type": "assistant", "parent_tool_use_id": "toolu_task",
            "message": { "id": "sub_1", "content": [{ "type": "text", "text": "child says hi" }] }
        }));
        assert!(matches!(
            events[0],
            HarnessEvent::SessionStateChanged {
                state: SessionState::Running
            }
        ));
        assert!(matches!(events[1], HarnessEvent::TurnStarted { .. }));
        assert!(matches!(
            &events[2],
            HarnessEvent::ItemStarted { parent_item_id: Some(p), kind: ItemKind::Message { .. }, .. }
                if p.as_str() == "toolu_task"
        ));
        assert!(tr.current_turn_id().is_some());
    }

    #[test]
    fn system_frames_track_mode_changes_without_duplicates() {
        let mut tr = ClaudeTranslator::new(SessionConfig {
            mode: Some("auto".into()),
            ..Default::default()
        });
        let status = json!({ "type": "system", "subtype": "status", "permissionMode": "plan" });
        let events = tr.translate(&status);
        assert!(
            matches!(&events[0], HarnessEvent::ConfigUpdated(c) if c.mode.as_deref() == Some("plan"))
        );
        assert!(tr.translate(&status).is_empty());

        let listed = json!({ "type": "system", "subtype": "commands_changed",
                             "commands": [{ "name": "bro", "source": "user" }] });
        tr.set_commands(vec![CommandDescriptor {
            name: "bro".into(),
            description: None,
            source: Some("user".into()),
        }]);
        assert!(tr.translate(&listed).is_empty());
        let grown = json!({ "type": "system", "subtype": "commands_changed",
                            "commands": [{ "name": "bro", "source": "user" }, { "name": "new" }] });
        assert!(matches!(
            &tr.translate(&grown)[0],
            HarnessEvent::Extension { namespace, payload }
                if namespace == "claude.commands" && payload["commands"][1]["name"] == "new"
        ));
        assert!(tr.apply_patch(None, Some("plan"), None).is_none());
        let updated = tr
            .apply_patch(Some("claude-sonnet-5-5"), None, Some("low"))
            .unwrap();
        assert_eq!(updated.model.as_deref(), Some("claude-sonnet-5-5"));
        assert_eq!(updated.thinking_level.as_deref(), Some("low"));
    }

    #[test]
    fn permission_requests_round_trip_allow_and_deny() {
        let request = json!({
            "subtype": "can_use_tool", "tool_name": "Bash", "display_name": "Bash",
            "input": { "command": "touch x", "description": "Create x" },
            "description": "Create x", "tool_use_id": "toolu_1"
        });
        let pending = PendingToolRequest::from_request("req-1", &request);
        let interaction = translate_tool_request(&pending, &request, Some(TurnId::new("t1")));
        assert_eq!(interaction.id.as_str(), "req-1");
        assert_eq!(interaction.item_id, Some(ItemId::new("toolu_1")));
        let InteractionKind::Permission {
            title,
            description,
            options,
        } = &interaction.kind
        else {
            panic!("expected a permission prompt");
        };
        assert_eq!(title, "Bash: Create x");
        assert_eq!(description.as_deref(), Some("touch x"));
        assert_eq!(options.len(), 2);

        let allow = build_tool_response(
            &pending,
            &InteractionAnswer::Selected {
                option_id: "allow".into(),
            },
        )
        .unwrap();
        assert_eq!(
            allow,
            json!({ "behavior": "allow", "updatedInput": { "command": "touch x", "description": "Create x" } })
        );
        let deny = build_tool_response(&pending, &InteractionAnswer::Cancelled).unwrap();
        assert_eq!(
            deny,
            json!({ "behavior": "deny", "message": "User denied" })
        );
        assert_eq!(
            control_success("req-1", deny.clone()),
            json!({ "type": "control_response",
                    "response": { "subtype": "success", "request_id": "req-1", "response": deny } })
        );
        assert!(
            build_tool_response(&pending, &InteractionAnswer::Text { value: "x".into() }).is_err()
        );
    }

    #[test]
    fn ask_user_question_becomes_an_elicitation_form_and_answers_by_question() {
        let request = json!({
            "subtype": "can_use_tool", "tool_name": "AskUserQuestion", "tool_use_id": "toolu_q",
            "input": { "questions": [
                { "question": "Which fruit?", "header": "Fruit", "multiSelect": false,
                  "options": [{ "label": "Apple", "description": "Red" }, { "label": "Banana", "description": "Yellow" }] },
                { "question": "Which toppings?", "header": "Toppings", "multiSelect": true,
                  "options": [{ "label": "Nuts" }, { "label": "Honey" }] }
            ] }
        });
        let pending = PendingToolRequest::from_request("req-q", &request);
        let interaction = translate_tool_request(&pending, &request, None);
        let InteractionKind::Custom { method, payload } = &interaction.kind else {
            panic!("expected an elicitation form");
        };
        assert_eq!(method, ELICITATION_METHOD);
        assert_eq!(payload["mode"], "form");
        assert_eq!(payload["toolCallId"], "toolu_q");
        let props = &payload["requestedSchema"]["properties"];
        assert_eq!(props["q1"]["type"], "string");
        assert_eq!(props["q1"]["title"], "Which fruit?");
        assert_eq!(
            props["q1"]["oneOf"][1],
            json!({ "const": "Banana", "title": "Banana" })
        );
        assert_eq!(props["q1_other"]["type"], "string");
        assert_eq!(props["q2"]["type"], "array");
        assert_eq!(props["q2"]["items"]["anyOf"][0]["const"], "Nuts");

        let answer = InteractionAnswer::Custom {
            payload: json!({ "action": "accept",
                             "content": { "q1": "Banana", "q2": ["Nuts", "Honey"], "q2_other": "Jam" } }),
        };
        let response = build_tool_response(&pending, &answer).unwrap();
        assert_eq!(response["behavior"], "allow");
        assert_eq!(
            response["updatedInput"]["answers"],
            json!({ "Which fruit?": "Banana", "Which toppings?": "Nuts, Honey, Jam" })
        );
        assert_eq!(
            response["updatedInput"]["questions"],
            request["input"]["questions"]
        );

        let declined = build_tool_response(&pending, &InteractionAnswer::Cancelled).unwrap();
        assert_eq!(declined["behavior"], "deny");
        let declined = build_tool_response(
            &pending,
            &InteractionAnswer::Custom {
                payload: json!({ "action": "decline" }),
            },
        )
        .unwrap();
        assert_eq!(declined["behavior"], "deny");
    }

    #[test]
    fn user_messages_and_mcp_config_use_claude_wire_shapes() {
        let frame = build_user_message(&[
            ContentBlock::Text {
                text: "look".into(),
            },
            ContentBlock::Blob {
                mime_type: "image/png".into(),
                data_base64: "AAAA".into(),
            },
            ContentBlock::Resource {
                uri: "file:///tmp/a.rs".into(),
                label: None,
                locator: None,
                inline_text: None,
            },
            ContentBlock::Resource {
                uri: "file:///tmp/b.rs".into(),
                label: Some("b.rs".into()),
                locator: None,
                inline_text: Some("fn b() {}".into()),
            },
        ]);
        assert_eq!(frame["type"], "user");
        assert_eq!(frame["message"]["role"], "user");
        let content = &frame["message"]["content"];
        assert_eq!(content[0], json!({ "type": "text", "text": "look" }));
        assert_eq!(
            content[1],
            json!({ "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": "AAAA" } })
        );
        assert_eq!(content[2]["text"], "@/tmp/a.rs");
        assert_eq!(
            content[3]["text"],
            "[Resource: b.rs (file:///tmp/b.rs)]\nfn b() {}"
        );

        assert!(build_mcp_config(&[]).is_none());
        let raw = build_mcp_config(&[McpServerConfig::Stdio {
            name: "fs".into(),
            command: "mcp-fs".into(),
            args: vec!["--root".into()],
            env: Default::default(),
        }])
        .unwrap();
        let parsed: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed["mcpServers"]["fs"]["type"], "stdio");
        assert_eq!(parsed["mcpServers"]["fs"]["args"][0], "--root");
    }
}
