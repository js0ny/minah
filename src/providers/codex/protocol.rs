//! Wire shapes for `codex app-server --listen stdio://` (codex-cli 0.179).
//!
//! The server speaks JSON-RPC 2.0 without the `jsonrpc` member, so frames are
//! classified purely by the presence of `method` and `id`.

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value, json};

use crate::contract::{
    CommandDescriptor, ContentBlock, HarnessEvent, InteractionAnswer, InteractionId,
    InteractionKind, InteractionOption, InteractionRequest, ItemDelta, ItemId, ItemKind,
    ItemStatus, McpServerConfig, MessageRole, ModeInfo, ModelInfo, NoticeLevel, SessionConfig,
    SessionState, TurnId, TurnStatus, Usage,
};
use crate::error::HarnessError;

pub const ELICITATION_METHOD: &str = "elicitation/create";
pub const PLAN_MODE: &str = "plan";
pub const METHOD_NOT_FOUND: i64 = -32601;

// ---------------------------------------------------------------------------
// Framing
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub enum Incoming {
    Response {
        id: Value,
        result: Result<Value, Value>,
    },
    Request {
        id: Value,
        method: String,
        params: Value,
    },
    Notification {
        method: String,
        params: Value,
    },
}

pub fn classify(frame: Value) -> Option<Incoming> {
    let Value::Object(mut obj) = frame else {
        return None;
    };
    let id = obj.remove("id");
    let params = obj.remove("params").unwrap_or(Value::Null);
    match (obj.remove("method"), id) {
        (Some(Value::String(method)), Some(id)) => Some(Incoming::Request { id, method, params }),
        (Some(Value::String(method)), None) => Some(Incoming::Notification { method, params }),
        (None, Some(id)) => {
            let result = match obj.remove("error") {
                Some(err) => Err(err),
                None => Ok(obj.remove("result").unwrap_or(Value::Null)),
            };
            Some(Incoming::Response { id, result })
        }
        _ => None,
    }
}

pub fn rpc_request(id: u64, method: &str, params: Value) -> Value {
    json!({ "id": id, "method": method, "params": params })
}

pub fn rpc_notification(method: &str) -> Value {
    json!({ "method": method })
}

pub fn rpc_result(id: &Value, result: Value) -> Value {
    json!({ "id": id, "result": result })
}

pub fn rpc_error(id: &Value, code: i64, message: &str) -> Value {
    json!({ "id": id, "error": { "code": code, "message": message } })
}

pub fn rpc_error_message(error: &Value) -> String {
    error
        .get("message")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| error.to_string())
}

pub fn initialize_params(version: &str) -> Value {
    // `experimentalApi` unlocks per-turn `collaborationMode` (Plan) and `permissions` profiles.
    json!({
        "clientInfo": { "name": "minah", "version": version },
        "capabilities": { "experimentalApi": true },
    })
}

// ---------------------------------------------------------------------------
// Session configuration
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ModelCatalog {
    pub models: Vec<ModelInfo>,
    pub efforts: Vec<String>,
    pub default_model: Option<String>,
    pub default_effort: Option<String>,
}

pub fn parse_model_list(pages: &[Value]) -> ModelCatalog {
    let mut catalog = ModelCatalog::default();
    for model in pages
        .iter()
        .filter_map(|page| page.get("data").and_then(Value::as_array))
        .flatten()
    {
        if model
            .get("hidden")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            continue;
        }
        let Some(id) = model.get("id").and_then(Value::as_str) else {
            continue;
        };
        for effort in model
            .get("supportedReasoningEfforts")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|e| e.get("reasoningEffort").and_then(Value::as_str))
        {
            if !catalog.efforts.iter().any(|e| e == effort) {
                catalog.efforts.push(effort.to_owned());
            }
        }
        if model.get("isDefault").and_then(Value::as_bool) == Some(true) {
            catalog.default_model = Some(id.to_owned());
            catalog.default_effort = model
                .get("defaultReasoningEffort")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
        }
        // Left without a provider so clients pass the bare id back to `turn/start`.
        catalog.models.push(ModelInfo {
            id: id.to_owned(),
            provider: None,
            name: model
                .get("displayName")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            // `model/list` has no window; Codex reports it per thread in token usage.
            context_window: None,
        });
    }
    catalog
}

fn profile_name(id: &str) -> String {
    match id {
        ":read-only" => "Read only".into(),
        ":workspace" => "Workspace".into(),
        ":danger-full-access" => "Full access".into(),
        other => other.trim_start_matches(':').to_owned(),
    }
}

/// Permission profiles become modes; Codex's Plan collaboration mode is appended as `plan`.
pub fn parse_modes(profiles: Option<&Value>, collaboration: Option<&Value>) -> Vec<ModeInfo> {
    let mut modes: Vec<ModeInfo> = profiles
        .and_then(|p| p.get("data"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|p| p.get("allowed").and_then(Value::as_bool) != Some(false))
        .filter_map(|p| {
            let id = p.get("id").and_then(Value::as_str)?;
            Some(ModeInfo {
                id: id.to_owned(),
                name: Some(profile_name(id)),
                description: p
                    .get("description")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
            })
        })
        .collect();
    let has_plan = collaboration
        .and_then(|c| c.get("data"))
        .and_then(Value::as_array)
        .is_some_and(|data| {
            data.iter()
                .any(|m| m.get("mode").and_then(Value::as_str) == Some(PLAN_MODE))
        });
    if has_plan {
        modes.push(ModeInfo {
            id: PLAN_MODE.into(),
            name: Some("Plan".into()),
            description: Some("Plan before acting, keeping the current permissions".into()),
        });
    }
    modes
}

/// The permission profile the thread response settled on.
pub fn active_profile(thread_response: &Value) -> Option<String> {
    if let Some(id) = thread_response
        .get("activePermissionProfile")
        .and_then(|p| p.get("id"))
        .and_then(Value::as_str)
    {
        return Some(id.to_owned());
    }
    let profile = match thread_response
        .get("sandbox")
        .and_then(|s| s.get("type"))
        .and_then(Value::as_str)?
    {
        "readOnly" => ":read-only",
        "workspaceWrite" => ":workspace",
        "dangerFullAccess" => ":danger-full-access",
        _ => return None,
    };
    Some(profile.to_owned())
}

pub fn parse_skills(response: &Value) -> Vec<Skill> {
    let mut seen = HashSet::new();
    response
        .get("data")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.get("skills").and_then(Value::as_array))
        .flatten()
        .filter(|s| s.get("enabled").and_then(Value::as_bool) != Some(false))
        .filter_map(|s| {
            let name = s.get("name").and_then(Value::as_str)?;
            let path = s.get("path").and_then(Value::as_str)?;
            seen.insert(name.to_owned()).then(|| Skill {
                name: name.to_owned(),
                path: path.to_owned(),
                description: s
                    .get("shortDescription")
                    .or_else(|| s.get("description"))
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
            })
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skill {
    pub name: String,
    pub path: String,
    pub description: Option<String>,
}

impl Skill {
    pub fn command(&self) -> CommandDescriptor {
        CommandDescriptor {
            name: self.name.clone(),
            description: self.description.clone(),
            source: Some("skill".into()),
        }
    }
}

pub struct ConfigSources<'a> {
    pub models: &'a ModelCatalog,
    pub profiles: Option<&'a Value>,
    pub collaboration: Option<&'a Value>,
    pub thread: &'a Value,
    pub requested_mode: Option<&'a str>,
}

pub fn build_session_config(src: ConfigSources<'_>) -> SessionConfig {
    let model = src
        .thread
        .get("model")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .or_else(|| src.models.default_model.clone());
    let thinking_level = src
        .thread
        .get("reasoningEffort")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .or_else(|| src.models.default_effort.clone());
    let mut extra = std::collections::BTreeMap::new();
    if !src.models.efforts.is_empty() {
        extra.insert("thinking_levels".into(), json!(src.models.efforts));
    }
    SessionConfig {
        model,
        mode: src
            .requested_mode
            .map(ToOwned::to_owned)
            .or_else(|| active_profile(src.thread)),
        thinking_level,
        available_models: src.models.models.clone(),
        available_modes: parse_modes(src.profiles, src.collaboration),
        extra,
    }
}

pub fn thinking_levels(config: &SessionConfig) -> Vec<String> {
    config
        .extra
        .get("thinking_levels")
        .and_then(Value::as_array)
        .map(|levels| {
            levels
                .iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// Codex `config.mcp_servers` overrides for `thread/start`.
pub fn build_mcp_config(servers: &[McpServerConfig]) -> Option<Value> {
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
                    json!({ "command": command, "args": args, "env": env }),
                );
            }
            McpServerConfig::Http { name, url, headers } => {
                map.insert(name.clone(), json!({ "url": url, "http_headers": headers }));
            }
        }
    }
    Some(Value::Object(map))
}

// ---------------------------------------------------------------------------
// Turn input
// ---------------------------------------------------------------------------

/// Maps content blocks to Codex `UserInput` items. A leading `/name` that names a
/// known skill becomes a `skill` item, which is how Codex invokes skills natively.
pub fn build_user_input(blocks: &[ContentBlock], skills: &[Skill]) -> Vec<Value> {
    let mut items = Vec::new();
    for (index, block) in blocks.iter().enumerate() {
        match block {
            ContentBlock::Text { text } => {
                let mut text = text.as_str();
                if index == 0
                    && let Some((skill, rest)) = leading_skill(text, skills)
                {
                    items.push(json!({ "type": "skill", "name": skill.name, "path": skill.path }));
                    text = rest;
                }
                if !text.is_empty() {
                    items.push(json!({ "type": "text", "text": text }));
                }
            }
            ContentBlock::Blob {
                mime_type,
                data_base64,
            } if mime_type.starts_with("image/") => {
                items.push(json!({
                    "type": "image",
                    "url": format!("data:{mime_type};base64,{data_base64}"),
                }));
            }
            ContentBlock::Blob { mime_type, .. } => items.push(json!({
                "type": "text",
                "text": format!("[Attachment of type {mime_type} omitted: unsupported by Codex]"),
            })),
            ContentBlock::Resource {
                uri,
                label,
                inline_text,
                ..
            } => {
                let heading = label.as_deref().unwrap_or(uri.as_str());
                let text = match (inline_text, uri.strip_prefix("file://")) {
                    (Some(inline), _) => format!("[Resource: {heading} ({uri})]\n{inline}"),
                    (None, Some(path)) => format!("[File: {path}]"),
                    (None, None) => format!("[Resource: {heading} ({uri})]"),
                };
                items.push(json!({ "type": "text", "text": text }));
            }
        }
    }
    items
}

fn leading_skill<'a, 's>(text: &'a str, skills: &'s [Skill]) -> Option<(&'s Skill, &'a str)> {
    let rest = text.strip_prefix('/')?;
    let (name, tail) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    let skill = skills.iter().find(|s| s.name == name)?;
    Some((skill, tail.trim_start()))
}

// ---------------------------------------------------------------------------
// Usage
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TokenTotals {
    pub input: u64,
    pub cached_input: u64,
    pub cache_write: u64,
    pub output: u64,
    pub reasoning: u64,
    pub total: u64,
}

impl TokenTotals {
    pub fn from_breakdown(value: &Value) -> Self {
        let field = |key: &str| value.get(key).and_then(Value::as_u64).unwrap_or(0);
        Self {
            input: field("inputTokens"),
            cached_input: field("cachedInputTokens"),
            cache_write: field("cacheWriteInputTokens"),
            output: field("outputTokens"),
            reasoning: field("reasoningOutputTokens"),
            total: field("totalTokens"),
        }
    }

    fn since(self, base: Self) -> Self {
        Self {
            input: self.input.saturating_sub(base.input),
            cached_input: self.cached_input.saturating_sub(base.cached_input),
            cache_write: self.cache_write.saturating_sub(base.cache_write),
            output: self.output.saturating_sub(base.output),
            reasoning: self.reasoning.saturating_sub(base.reasoning),
            total: self.total.saturating_sub(base.total),
        }
    }

    /// Codex counts cached tokens inside `inputTokens`; minah reports them apart.
    fn into_usage(self) -> Usage {
        Usage {
            input_tokens: Some(self.input.saturating_sub(self.cached_input)),
            output_tokens: Some(self.output),
            cache_read_tokens: Some(self.cached_input),
            cache_write_tokens: Some(self.cache_write),
            reasoning_tokens: Some(self.reasoning),
            total_tokens: Some(self.total),
            ..Default::default()
        }
    }
}

// ---------------------------------------------------------------------------
// Streaming translation
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ItemClass {
    Message,
    Reasoning,
    Tool,
}

#[derive(Debug)]
struct OpenItem {
    turn_id: TurnId,
    class: ItemClass,
    started: bool,
    streamed: bool,
    reasoning_part: Option<i64>,
    parent: Option<ItemId>,
}

/// Turns Codex notifications for one thread into minah events.
pub struct CodexTranslator {
    thread_id: String,
    include_user_messages: bool,
    turn: Option<TurnId>,
    /// The server uses a turn for manual compaction, but `Handled` must not expose turn events.
    compacting: bool,
    compaction_error_reported: bool,
    reported_compaction_turn: Option<TurnId>,
    items: HashMap<String, OpenItem>,
    /// Item metadata kept for approval prompts that only reference an item id.
    item_details: HashMap<String, Value>,
    /// Child threads spawned by collab tool calls, nested under that call.
    child_threads: HashMap<String, ItemId>,
    totals: TokenTotals,
    turn_base: TokenTotals,
    context_tokens: Option<u64>,
    context_window: Option<u64>,
}

impl CodexTranslator {
    pub fn new(thread_id: impl Into<String>) -> Self {
        Self {
            thread_id: thread_id.into(),
            include_user_messages: false,
            turn: None,
            compacting: false,
            compaction_error_reported: false,
            reported_compaction_turn: None,
            items: HashMap::new(),
            item_details: HashMap::new(),
            child_threads: HashMap::new(),
            totals: TokenTotals::default(),
            turn_base: TokenTotals::default(),
            context_tokens: None,
            context_window: None,
        }
    }

    /// For cold history, where user messages are not already shown by the client.
    pub fn for_history(thread_id: impl Into<String>) -> Self {
        Self {
            include_user_messages: true,
            ..Self::new(thread_id)
        }
    }

    pub fn current_turn_id(&self) -> Option<TurnId> {
        self.turn.clone()
    }

    pub fn steerable_turn_id(&self) -> Option<TurnId> {
        if self.compacting {
            None
        } else {
            self.current_turn_id()
        }
    }

    pub fn is_busy(&self) -> bool {
        self.turn.is_some() || self.compacting
    }

    pub fn reserve_compaction(&mut self) -> bool {
        if self.is_busy() {
            return false;
        }
        self.compacting = true;
        true
    }

    pub fn clear_compaction_reservation(&mut self) {
        if self.turn.is_none() {
            self.compacting = false;
        }
    }

    pub fn item_detail(&self, item_id: &str) -> Option<&Value> {
        self.item_details.get(item_id)
    }

    /// Opens a turn the first time it is seen, via either the RPC response or `turn/started`.
    pub fn begin_turn(&mut self, turn_id: &str) -> Vec<HarnessEvent> {
        if self.turn.as_ref().is_some_and(|t| t.as_str() == turn_id) {
            return Vec::new();
        }
        let mut out = Vec::new();
        if let Some(previous) = self.turn.take() {
            self.finish_open_items(&previous, ItemStatus::Cancelled, &mut out);
            out.push(HarnessEvent::TurnFinished {
                turn_id: previous,
                status: TurnStatus::Cancelled,
                usage: None,
            });
        }
        let turn_id = TurnId::new(turn_id);
        self.turn = Some(turn_id.clone());
        self.turn_base = self.totals;
        if !self.compacting {
            out.push(HarnessEvent::TurnStarted { turn_id });
        }
        out.push(HarnessEvent::SessionStateChanged {
            state: SessionState::Running,
        });
        out
    }

    /// Closes the open turn locally, e.g. when the app-server dies mid-turn.
    pub fn abort_turn(&mut self, message: &str) -> Vec<HarnessEvent> {
        let compacting = std::mem::take(&mut self.compacting);
        self.compaction_error_reported = false;
        let Some(turn_id) = self.turn.take() else {
            return Vec::new();
        };
        if compacting {
            return vec![HarnessEvent::Notice {
                level: NoticeLevel::Error,
                message: message.to_owned(),
            }];
        }
        let mut out = Vec::new();
        self.finish_open_items(&turn_id, ItemStatus::Failed, &mut out);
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

    pub fn translate(&mut self, method: &str, params: &Value) -> Vec<HarnessEvent> {
        let mut out = Vec::new();
        let thread = params.get("threadId").and_then(Value::as_str);
        let parent = match thread {
            Some(t) if t != self.thread_id => match self.child_threads.get(t) {
                Some(parent) => Some(parent.clone()),
                None => return out,
            },
            _ => None,
        };
        if parent.is_some() && !method.starts_with("item/") {
            return out;
        }

        match method {
            "turn/started" => {
                if let Some(id) = params.pointer("/turn/id").and_then(Value::as_str) {
                    out.extend(self.begin_turn(id));
                }
            }
            "turn/completed" => self.on_turn_completed(params, &mut out),
            "item/started" | "item/completed" => {
                if let Some(item) = params.get("item") {
                    if item.get("type").and_then(Value::as_str) == Some("contextCompaction") {
                        if parent.is_none() {
                            if method == "item/started" {
                                self.reported_compaction_turn = None;
                            } else {
                                self.report_compaction(params, &mut out);
                            }
                        }
                    } else {
                        let turn = self.turn_for(params, &mut out);
                        if method == "item/started" {
                            self.on_item_started(&turn, item, parent, &mut out);
                        } else {
                            self.on_item_completed(&turn, item, parent, &mut out);
                        }
                    }
                }
            }
            "item/agentMessage/delta" | "item/plan/delta" => {
                self.on_delta(params, ItemClass::Message, None, &mut out);
            }
            "item/reasoning/summaryTextDelta" => {
                let part = params.get("summaryIndex").and_then(Value::as_i64);
                self.on_delta(params, ItemClass::Reasoning, part, &mut out);
            }
            "item/reasoning/textDelta" => {
                self.on_delta(params, ItemClass::Reasoning, None, &mut out);
            }
            "item/commandExecution/outputDelta" | "item/fileChange/outputDelta" => {
                self.on_delta(params, ItemClass::Tool, None, &mut out);
            }
            "item/fileChange/patchUpdated" => {
                if let (Some(id), Some(changes)) = (
                    params.get("itemId").and_then(Value::as_str),
                    params.get("changes"),
                ) && let Some(detail) = self.item_details.get_mut(id)
                {
                    detail["changes"] = changes.clone();
                }
            }
            "thread/tokenUsage/updated" => {
                let Some(usage) = params.get("tokenUsage") else {
                    return out;
                };
                if let Some(total) = usage.get("total") {
                    self.totals = TokenTotals::from_breakdown(total);
                }
                // `last` is the latest model call, whose prompt is the whole context so far.
                if let Some(last) = usage.get("last") {
                    self.context_tokens = Some(TokenTotals::from_breakdown(last).total);
                }
                if let Some(window) = usage.get("modelContextWindow").and_then(Value::as_u64) {
                    self.context_window = Some(window);
                }
                out.extend(HarnessEvent::context_usage(
                    self.context_tokens,
                    self.context_window,
                ));
            }
            "turn/plan/updated" => out.push(HarnessEvent::Extension {
                namespace: "codex.plan".into(),
                payload: json!({
                    "turn_id": params.get("turnId"),
                    "explanation": params.get("explanation"),
                    "plan": params.get("plan"),
                }),
            }),
            "error" => {
                let message = params
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .unwrap_or("codex reported an error");
                let retrying = params.get("willRetry").and_then(Value::as_bool) == Some(true);
                if self.compacting && !retrying {
                    if self.turn.is_some() {
                        self.compaction_error_reported = true;
                    } else {
                        self.clear_compaction_reservation();
                    }
                }
                out.push(HarnessEvent::Notice {
                    level: if retrying {
                        NoticeLevel::Warning
                    } else {
                        NoticeLevel::Error
                    },
                    message: message.to_owned(),
                });
            }
            "warning" | "configWarning" => {
                if let Some(message) = params
                    .get("message")
                    .or_else(|| params.get("summary"))
                    .and_then(Value::as_str)
                {
                    if method == "warning" && message.starts_with("Cannot start /compact.") {
                        self.clear_compaction_reservation();
                    }
                    out.push(HarnessEvent::Notice {
                        level: NoticeLevel::Warning,
                        message: message.to_owned(),
                    });
                }
            }
            "model/rerouted" => out.push(HarnessEvent::Notice {
                level: NoticeLevel::Info,
                message: format!(
                    "Codex rerouted the request to {}",
                    params
                        .get("toModel")
                        .and_then(Value::as_str)
                        .unwrap_or("another model")
                ),
            }),
            "thread/compacted" => self.report_compaction(params, &mut out),
            _ => {}
        }
        out
    }

    fn report_compaction(&mut self, params: &Value, out: &mut Vec<HarnessEvent>) {
        let turn_id = params
            .get("turnId")
            .and_then(Value::as_str)
            .map(TurnId::new);
        // Modern servers report the item; older ones can also emit the deprecated notification.
        if turn_id.is_some() && turn_id == self.reported_compaction_turn {
            return;
        }
        self.reported_compaction_turn = turn_id;
        out.push(HarnessEvent::Notice {
            level: NoticeLevel::Info,
            message: "Codex compacted the conversation context".into(),
        });
    }

    /// Item notifications may outrun `turn/started`; adopt their turn id if none is open.
    fn turn_for(&mut self, params: &Value, out: &mut Vec<HarnessEvent>) -> TurnId {
        if let Some(turn) = &self.turn {
            return turn.clone();
        }
        let id = params
            .get("turnId")
            .and_then(Value::as_str)
            .unwrap_or("codex-turn")
            .to_owned();
        out.extend(self.begin_turn(&id));
        TurnId::new(id)
    }

    fn on_turn_completed(&mut self, params: &Value, out: &mut Vec<HarnessEvent>) {
        let Some(turn) = params.get("turn") else {
            return;
        };
        let turn_id = match (&self.turn, turn.get("id").and_then(Value::as_str)) {
            (Some(open), Some(id)) if open.as_str() == id => open.clone(),
            (Some(_), Some(_)) | (None, _) => return,
            (Some(open), None) => open.clone(),
        };
        let status = match turn.get("status").and_then(Value::as_str) {
            Some("interrupted") => TurnStatus::Cancelled,
            Some("failed") => TurnStatus::Failed,
            _ => TurnStatus::Completed,
        };
        if self.compacting {
            self.compacting = false;
            let error_reported = std::mem::take(&mut self.compaction_error_reported);
            match status {
                TurnStatus::Failed if !error_reported => out.push(HarnessEvent::Notice {
                    level: NoticeLevel::Error,
                    message: turn
                        .pointer("/error/message")
                        .and_then(Value::as_str)
                        .unwrap_or("Codex compaction failed")
                        .into(),
                }),
                TurnStatus::Cancelled => out.push(HarnessEvent::Notice {
                    level: NoticeLevel::Warning,
                    message: "Codex compaction aborted".into(),
                }),
                _ => {}
            }
            self.turn = None;
            out.push(HarnessEvent::SessionStateChanged {
                state: SessionState::Idle,
            });
            return;
        }
        if status == TurnStatus::Failed
            && let Some(message) = turn.pointer("/error/message").and_then(Value::as_str)
        {
            out.push(HarnessEvent::Notice {
                level: NoticeLevel::Error,
                message: message.to_owned(),
            });
        }
        let item_status = match status {
            TurnStatus::Completed | TurnStatus::Cancelled => ItemStatus::Cancelled,
            TurnStatus::Failed => ItemStatus::Failed,
        };
        self.finish_open_items(&turn_id, item_status, out);
        let spent = self.totals.since(self.turn_base);
        let mut usage = if spent == TokenTotals::default() {
            Usage::default()
        } else {
            spent.into_usage()
        };
        usage.context_tokens = self.context_tokens;
        usage.context_window = self.context_window;
        out.push(HarnessEvent::TurnFinished {
            turn_id,
            status,
            usage: (usage != Usage::default()).then_some(usage),
        });
        out.push(HarnessEvent::SessionStateChanged {
            state: SessionState::Idle,
        });
        self.turn = None;
        self.child_threads.clear();
    }

    fn finish_open_items(
        &mut self,
        turn_id: &TurnId,
        status: ItemStatus,
        out: &mut Vec<HarnessEvent>,
    ) {
        let mut open: Vec<(String, OpenItem)> = self.items.drain().collect();
        open.sort_by(|a, b| a.0.cmp(&b.0));
        for (id, item) in open {
            if item.started && &item.turn_id == turn_id {
                out.push(HarnessEvent::ItemFinished {
                    turn_id: turn_id.clone(),
                    item_id: ItemId::new(id),
                    status,
                    output: None,
                });
            }
        }
    }

    fn on_item_started(
        &mut self,
        turn: &TurnId,
        item: &Value,
        parent: Option<ItemId>,
        out: &mut Vec<HarnessEvent>,
    ) {
        let Some(id) = item.get("id").and_then(Value::as_str) else {
            return;
        };
        if self.items.contains_key(id) {
            return;
        }
        let kind_name = item.get("type").and_then(Value::as_str).unwrap_or("");
        self.track_child_threads(id, item);
        let (class, kind) = match kind_name {
            "agentMessage" | "plan" => (
                ItemClass::Message,
                Some(ItemKind::Message {
                    role: MessageRole::Assistant,
                }),
            ),
            "userMessage" if self.include_user_messages => (
                ItemClass::Message,
                Some(ItemKind::Message {
                    role: MessageRole::User,
                }),
            ),
            // Reasoning starts lazily so empty (hidden) reasoning items never surface.
            "reasoning" => (ItemClass::Reasoning, None),
            _ => match tool_kind(item) {
                Some(kind) => (ItemClass::Tool, Some(kind)),
                None => return,
            },
        };
        if class == ItemClass::Tool {
            self.item_details.insert(id.to_owned(), item.clone());
        }
        let started = kind.is_some();
        if let Some(kind) = kind {
            out.push(HarnessEvent::ItemStarted {
                turn_id: turn.clone(),
                item_id: ItemId::new(id),
                parent_item_id: parent.clone(),
                kind,
            });
        }
        self.items.insert(
            id.to_owned(),
            OpenItem {
                turn_id: turn.clone(),
                class,
                started,
                streamed: false,
                reasoning_part: None,
                parent,
            },
        );
    }

    fn track_child_threads(&mut self, id: &str, item: &Value) {
        if item.get("type").and_then(Value::as_str) != Some("collabAgentToolCall") {
            return;
        }
        for thread in item
            .get("receiverThreadIds")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            self.child_threads
                .entry(thread.to_owned())
                .or_insert_with(|| ItemId::new(id));
        }
    }

    fn ensure_started(&mut self, id: &str, out: &mut Vec<HarnessEvent>) {
        let Some(item) = self.items.get_mut(id) else {
            return;
        };
        if item.started {
            return;
        }
        item.started = true;
        out.push(HarnessEvent::ItemStarted {
            turn_id: item.turn_id.clone(),
            item_id: ItemId::new(id),
            parent_item_id: item.parent.clone(),
            kind: match item.class {
                ItemClass::Reasoning => ItemKind::Reasoning,
                _ => ItemKind::Message {
                    role: MessageRole::Assistant,
                },
            },
        });
    }

    fn on_delta(
        &mut self,
        params: &Value,
        class: ItemClass,
        reasoning_part: Option<i64>,
        out: &mut Vec<HarnessEvent>,
    ) {
        let (Some(id), Some(delta)) = (
            params.get("itemId").and_then(Value::as_str),
            params.get("delta").and_then(Value::as_str),
        ) else {
            return;
        };
        if delta.is_empty() {
            return;
        }
        if !self.items.contains_key(id) {
            // A delta without `item/started`: synthesise the item so text is not lost.
            let mut sink = Vec::new();
            let turn = self.turn_for(params, &mut sink);
            out.extend(sink);
            let stub = json!({
                "id": id,
                "type": match class {
                    ItemClass::Reasoning => "reasoning",
                    ItemClass::Message => "agentMessage",
                    ItemClass::Tool => return,
                },
            });
            self.on_item_started(&turn, &stub, None, out);
        }
        self.ensure_started(id, out);
        let Some(item) = self.items.get_mut(id) else {
            return;
        };
        let mut text = delta.to_owned();
        if class == ItemClass::Reasoning && reasoning_part.is_some() {
            if item.streamed && item.reasoning_part != reasoning_part {
                text.insert_str(0, "\n\n");
            }
            item.reasoning_part = reasoning_part;
        }
        item.streamed = true;
        let turn_id = item.turn_id.clone();
        let delta = match class {
            ItemClass::Message => ItemDelta::Text { text },
            ItemClass::Reasoning => ItemDelta::Reasoning { text },
            ItemClass::Tool => ItemDelta::ToolOutput {
                output: Value::String(text),
                is_error: false,
            },
        };
        out.push(HarnessEvent::ItemDelta {
            turn_id,
            item_id: ItemId::new(id),
            delta,
        });
    }

    fn on_item_completed(
        &mut self,
        turn: &TurnId,
        item: &Value,
        parent: Option<ItemId>,
        out: &mut Vec<HarnessEvent>,
    ) {
        let Some(id) = item.get("id").and_then(Value::as_str) else {
            return;
        };
        if !self.items.contains_key(id) {
            self.on_item_started(turn, item, parent, out);
        }
        self.track_child_threads(id, item);
        let Some(open) = self.items.get(id) else {
            return;
        };
        let (class, streamed, turn_id) = (open.class, open.streamed, open.turn_id.clone());
        let item_id = ItemId::new(id);
        let mut status = ItemStatus::Completed;
        let mut output = None;

        match class {
            ItemClass::Message => {
                if !streamed {
                    let text = message_text(item);
                    if !text.is_empty() {
                        out.push(HarnessEvent::ItemDelta {
                            turn_id: turn_id.clone(),
                            item_id: item_id.clone(),
                            delta: ItemDelta::Text { text },
                        });
                    }
                }
                if item.get("type").and_then(Value::as_str) == Some("userMessage") {
                    output = Some(user_message_blocks(item));
                }
            }
            ItemClass::Reasoning => {
                if !streamed {
                    let text = reasoning_text(item);
                    if text.is_empty() {
                        self.items.remove(id);
                        return;
                    }
                    self.ensure_started(id, out);
                    out.push(HarnessEvent::ItemDelta {
                        turn_id: turn_id.clone(),
                        item_id: item_id.clone(),
                        delta: ItemDelta::Reasoning { text },
                    });
                }
            }
            ItemClass::Tool => {
                self.item_details.insert(id.to_owned(), item.clone());
                let (deltas, tool_status) = tool_completion(item, streamed);
                status = tool_status;
                for delta in deltas {
                    out.push(HarnessEvent::ItemDelta {
                        turn_id: turn_id.clone(),
                        item_id: item_id.clone(),
                        delta,
                    });
                }
            }
        }

        self.items.remove(id);
        out.push(HarnessEvent::ItemFinished {
            turn_id,
            item_id,
            status,
            output,
        });
    }
}

fn message_text(item: &Value) -> String {
    match item.get("type").and_then(Value::as_str) {
        Some("userMessage") => item
            .get("content")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|c| match c.get("type").and_then(Value::as_str) {
                Some("text") => c.get("text").and_then(Value::as_str).map(ToOwned::to_owned),
                Some("skill") => c
                    .get("name")
                    .and_then(Value::as_str)
                    .map(|n| format!("/{n}")),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join(" "),
        _ => item
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
    }
}

fn user_message_blocks(item: &Value) -> Value {
    let blocks: Vec<Value> = item
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|c| match c.get("type").and_then(Value::as_str) {
            Some("text") => Some(json!({ "type": "text", "text": c.get("text")? })),
            Some("skill") => Some(json!({
                "type": "text",
                "text": format!("/{}", c.get("name")?.as_str()?),
            })),
            Some("image") => {
                let url = c.get("url")?.as_str()?;
                let (meta, data) = url.strip_prefix("data:")?.split_once(',')?;
                let mime = meta.strip_suffix(";base64")?;
                Some(json!({ "type": "blob", "mime_type": mime, "data_base64": data }))
            }
            Some("localImage") => Some(json!({
                "type": "resource",
                "uri": format!("file://{}", c.get("path")?.as_str()?),
            })),
            _ => None,
        })
        .collect();
    Value::Array(blocks)
}

fn reasoning_text(item: &Value) -> String {
    let join = |key: &str| {
        item.get(key)
            .and_then(Value::as_array)
            .map(|parts| {
                parts
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n\n")
            })
            .unwrap_or_default()
    };
    let summary = join("summary");
    if summary.is_empty() {
        join("content")
    } else {
        summary
    }
}

/// The command as the model wrote it, without the login-shell wrapper Codex adds.
fn display_command(item: &Value) -> String {
    let actions: Vec<&str> = item
        .get("commandActions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|a| a.get("command").and_then(Value::as_str))
        .collect();
    if actions.is_empty() {
        item.get("command")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    } else {
        actions.join(" && ")
    }
}

fn change_paths(item: &Value) -> Vec<String> {
    item.get("changes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|c| c.get("path").and_then(Value::as_str).map(ToOwned::to_owned))
        .collect()
}

fn tool_kind(item: &Value) -> Option<ItemKind> {
    let s = |key: &str| item.get(key).and_then(Value::as_str);
    let kind = match s("type")? {
        "commandExecution" => {
            let command = display_command(item);
            ItemKind::ToolCall {
                name: "shell".into(),
                arguments: json!({ "command": command, "cwd": item.get("cwd") }),
                title: Some(command),
            }
        }
        "fileChange" => {
            let paths = change_paths(item);
            let changes: Vec<Value> = item
                .get("changes")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .map(|c| json!({ "path": c.get("path"), "kind": c.pointer("/kind/type") }))
                .collect();
            ItemKind::ToolCall {
                name: "apply_patch".into(),
                arguments: json!({ "changes": changes }),
                title: (!paths.is_empty()).then(|| format!("Edit {}", paths.join(", "))),
            }
        }
        "mcpToolCall" => {
            let (server, tool) = (s("server").unwrap_or("mcp"), s("tool").unwrap_or("tool"));
            ItemKind::ToolCall {
                name: format!("mcp__{server}__{tool}"),
                arguments: item.get("arguments").cloned().unwrap_or(Value::Null),
                title: Some(format!("{server}: {tool}")),
            }
        }
        "dynamicToolCall" => ItemKind::ToolCall {
            name: s("tool").unwrap_or("tool").to_owned(),
            arguments: item.get("arguments").cloned().unwrap_or(Value::Null),
            title: None,
        },
        "webSearch" => ItemKind::ToolCall {
            name: "web_search".into(),
            arguments: json!({ "query": s("query"), "action": item.get("action") }),
            title: s("query").filter(|q| !q.is_empty()).map(ToOwned::to_owned),
        },
        "imageView" => ItemKind::ToolCall {
            name: "view_image".into(),
            arguments: json!({ "path": s("path") }),
            title: s("path").map(ToOwned::to_owned),
        },
        "imageGeneration" => ItemKind::ToolCall {
            name: "image_generation".into(),
            arguments: json!({ "prompt": s("revisedPrompt") }),
            title: None,
        },
        "collabAgentToolCall" if s("tool") == Some("spawnAgent") => ItemKind::Subagent {
            name: s("model").unwrap_or("agent").to_owned(),
            prompt: s("prompt").map(ToOwned::to_owned),
        },
        "collabAgentToolCall" => ItemKind::ToolCall {
            name: format!("agent.{}", s("tool").unwrap_or("call")),
            arguments: json!({ "prompt": s("prompt"), "threads": item.get("receiverThreadIds") }),
            title: None,
        },
        _ => return None,
    };
    Some(kind)
}

fn tool_status(item: &Value) -> ItemStatus {
    match item.get("status").and_then(Value::as_str) {
        Some("failed" | "declined") => ItemStatus::Failed,
        Some("interrupted") => ItemStatus::Cancelled,
        _ => ItemStatus::Completed,
    }
}

/// Final output deltas for a tool item; `streamed` output is not repeated.
fn tool_completion(item: &Value, streamed: bool) -> (Vec<ItemDelta>, ItemStatus) {
    let status = tool_status(item);
    let failed = status == ItemStatus::Failed;
    let mut deltas = Vec::new();
    let text_output = |text: &str, is_error: bool| ItemDelta::ToolOutput {
        output: Value::String(text.to_owned()),
        is_error,
    };
    match item.get("type").and_then(Value::as_str) {
        Some("commandExecution") => {
            let exit_error = item
                .get("exitCode")
                .and_then(Value::as_i64)
                .is_some_and(|code| code != 0);
            if !streamed
                && let Some(out) = item
                    .get("aggregatedOutput")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            {
                deltas.push(text_output(out, failed || exit_error));
            }
            if item.get("status").and_then(Value::as_str) == Some("declined") {
                deltas.push(text_output("Command declined", true));
            }
        }
        Some("fileChange") => {
            for change in item
                .get("changes")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let path = change
                    .get("path")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let diff = change
                    .get("diff")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                // Added files carry their content; updates and deletions carry a unified diff.
                if change.pointer("/kind/type").and_then(Value::as_str) == Some("add") {
                    deltas.push(ItemDelta::Diff {
                        path: path.to_owned(),
                        old_text: None,
                        new_text: diff.to_owned(),
                    });
                } else if !diff.is_empty() {
                    deltas.push(text_output(&format!("```diff\n{diff}\n```"), false));
                }
            }
            if item.get("status").and_then(Value::as_str) == Some("declined") {
                deltas.push(text_output("Patch declined", true));
            }
        }
        Some("mcpToolCall") => {
            if let Some(message) = item.pointer("/error/message").and_then(Value::as_str) {
                deltas.push(text_output(message, true));
            } else if let Some(content) = item.pointer("/result/content") {
                deltas.push(ItemDelta::ToolOutput {
                    output: content.clone(),
                    is_error: failed,
                });
            }
        }
        Some("dynamicToolCall") => {
            if let Some(content) = item.get("contentItems").filter(|c| !c.is_null()) {
                deltas.push(ItemDelta::ToolOutput {
                    output: content.clone(),
                    is_error: item.get("success").and_then(Value::as_bool) == Some(false),
                });
            }
        }
        Some("webSearch") => {
            if let Some(results) = item.get("results").filter(|r| !r.is_null()) {
                deltas.push(ItemDelta::ToolOutput {
                    output: results.clone(),
                    is_error: false,
                });
            }
        }
        Some("imageGeneration") => {
            if let Some(path) = item.get("savedPath").and_then(Value::as_str) {
                deltas.push(text_output(path, false));
            }
        }
        _ => {}
    }
    (deltas, status)
}

// ---------------------------------------------------------------------------
// Server requests (approvals and user input)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub enum PendingKind {
    /// Command or file-change approval; options index into the decisions offered.
    Decision(Vec<Value>),
    Permissions(Value),
    UserInput(Vec<Value>),
    McpElicitation,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PendingServerRequest {
    pub rpc_id: Value,
    pub kind: PendingKind,
}

pub enum ServerRequestOutcome {
    Ask(InteractionRequest, PendingServerRequest),
    /// Answered at once with this result, without asking the user.
    Reply(Value),
    /// Rejected with a JSON-RPC error so the app-server never waits on it.
    Reject(String),
}

pub fn interaction_id(rpc_id: &Value) -> InteractionId {
    match rpc_id {
        Value::String(s) => InteractionId::new(format!("codex-{s}")),
        other => InteractionId::new(format!("codex-{other}")),
    }
}

const DEFAULT_DECISIONS: [&str; 3] = ["accept", "acceptForSession", "decline"];

fn decision_option(index: usize, decision: &Value) -> InteractionOption {
    let (label, kind) = match decision {
        Value::String(s) => match s.as_str() {
            "accept" => ("Allow once".to_owned(), "allow_once"),
            "acceptForSession" => ("Allow for this session".to_owned(), "allow_always"),
            "decline" => ("Decline".to_owned(), "reject_once"),
            "cancel" => ("Decline and stop the turn".to_owned(), "reject_once"),
            other => (other.to_owned(), "allow_once"),
        },
        Value::Object(obj) => {
            if let Some(cmd) = obj
                .get("acceptWithExecpolicyAmendment")
                .and_then(|a| a.get("execpolicy_amendment"))
                .and_then(Value::as_array)
            {
                let prefix: Vec<&str> = cmd.iter().filter_map(Value::as_str).collect();
                (
                    format!("Always allow `{}`", prefix.join(" ")),
                    "allow_always",
                )
            } else if let Some(amend) = obj
                .get("applyNetworkPolicyAmendment")
                .and_then(|a| a.get("network_policy_amendment"))
            {
                let host = amend.get("host").and_then(Value::as_str).unwrap_or("host");
                match amend.get("action").and_then(Value::as_str) {
                    Some("deny") => (format!("Always block {host}"), "reject_always"),
                    _ => (format!("Always allow {host}"), "allow_always"),
                }
            } else {
                ("Other decision".to_owned(), "allow_once")
            }
        }
        _ => ("Unknown decision".to_owned(), "allow_once"),
    };
    InteractionOption {
        id: index.to_string(),
        label,
        kind: Some(kind.into()),
    }
}

fn decision_request(
    params: &Value,
    title: String,
    description: Option<String>,
) -> (InteractionKind, PendingKind) {
    let decisions: Vec<Value> = params
        .get("availableDecisions")
        .and_then(Value::as_array)
        .filter(|d| !d.is_empty())
        .cloned()
        .unwrap_or_else(|| DEFAULT_DECISIONS.iter().map(|d| json!(d)).collect());
    let options = decisions
        .iter()
        .enumerate()
        .map(|(i, d)| decision_option(i, d))
        .collect();
    (
        InteractionKind::Permission {
            title,
            description,
            options,
        },
        PendingKind::Decision(decisions),
    )
}

fn join_lines(parts: impl IntoIterator<Item = Option<String>>) -> Option<String> {
    let lines: Vec<String> = parts
        .into_iter()
        .flatten()
        .filter(|s| !s.is_empty())
        .collect();
    (!lines.is_empty()).then(|| lines.join("\n\n"))
}

pub fn translate_server_request(
    rpc_id: &Value,
    method: &str,
    params: &Value,
    item_detail: Option<&Value>,
) -> ServerRequestOutcome {
    let s = |key: &str| {
        params
            .get(key)
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
    };
    let (kind, pending) = match method {
        "item/commandExecution/requestApproval" => {
            let command = s("command").map(|_| display_command(params));
            let host = params
                .pointer("/networkApprovalContext/host")
                .and_then(Value::as_str);
            let title = match host {
                Some(host) => format!("Allow network access to {host}"),
                None => "Run command".to_owned(),
            };
            decision_request(
                params,
                title,
                join_lines([command.map(|c| format!("`{c}`")), s("reason")]),
            )
        }
        "item/fileChange/requestApproval" => {
            let paths = item_detail.map(change_paths).unwrap_or_default();
            decision_request(
                params,
                "Apply file changes".to_owned(),
                join_lines([
                    (!paths.is_empty()).then(|| paths.join("\n")),
                    s("reason"),
                    s("grantRoot").map(|root| format!("Grant write access to {root}")),
                ]),
            )
        }
        "item/permissions/requestApproval" => (
            InteractionKind::Permission {
                title: "Grant additional permissions".into(),
                description: join_lines([
                    s("reason"),
                    params
                        .get("permissions")
                        .map(|p| format!("```json\n{p}\n```")),
                ]),
                options: vec![
                    InteractionOption {
                        id: "turn".into(),
                        label: "Allow for this turn".into(),
                        kind: Some("allow_once".into()),
                    },
                    InteractionOption {
                        id: "session".into(),
                        label: "Allow for this session".into(),
                        kind: Some("allow_always".into()),
                    },
                    InteractionOption {
                        id: "decline".into(),
                        label: "Decline".into(),
                        kind: Some("reject_once".into()),
                    },
                ],
            },
            PendingKind::Permissions(params.get("permissions").cloned().unwrap_or(json!({}))),
        ),
        "item/tool/requestUserInput" => {
            let questions = params
                .get("questions")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            (
                InteractionKind::Custom {
                    method: ELICITATION_METHOD.into(),
                    payload: question_form(&questions, params.get("itemId")),
                },
                PendingKind::UserInput(questions),
            )
        }
        "mcpServer/elicitation/request" if s("mode").as_deref() == Some("form") => (
            InteractionKind::Custom {
                method: ELICITATION_METHOD.into(),
                payload: json!({
                    "mode": "form",
                    "message": params.get("message"),
                    "requestedSchema": params.get("requestedSchema"),
                    "serverName": params.get("serverName"),
                }),
            },
            PendingKind::McpElicitation,
        ),
        "mcpServer/elicitation/request" => {
            return ServerRequestOutcome::Reply(json!({ "action": "decline" }));
        }
        _ => {
            return ServerRequestOutcome::Reject(format!("minah does not handle {method}"));
        }
    };
    let request = InteractionRequest {
        id: interaction_id(rpc_id),
        turn_id: s("turnId").map(TurnId::new),
        item_id: s("itemId").map(ItemId::new),
        kind,
    };
    ServerRequestOutcome::Ask(
        request,
        PendingServerRequest {
            rpc_id: rpc_id.clone(),
            kind: pending,
        },
    )
}

/// The same form shape Claude's `AskUserQuestion` uses, keyed by Codex question ids.
fn question_form(questions: &[Value], item_id: Option<&Value>) -> Value {
    let mut properties = Map::new();
    for question in questions {
        let Some(id) = question.get("id").and_then(Value::as_str) else {
            continue;
        };
        let text = question
            .get("question")
            .and_then(Value::as_str)
            .unwrap_or("Question");
        let choices: Vec<Value> = question
            .get("options")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|o| {
                let label = o.get("label").and_then(Value::as_str)?;
                let mut choice = json!({ "const": label, "title": label });
                if let Some(desc) = o.get("description").and_then(Value::as_str) {
                    choice["description"] = json!(desc);
                }
                Some(choice)
            })
            .collect();
        let mut field = json!({ "type": "string", "title": text });
        if !choices.is_empty() {
            field["oneOf"] = Value::Array(choices);
        }
        if let Some(header) = question.get("header").and_then(Value::as_str) {
            field["description"] = json!(header);
        }
        let has_choices = field.get("oneOf").is_some();
        properties.insert(id.to_owned(), field);
        if has_choices && question.get("isOther").and_then(Value::as_bool) == Some(true) {
            properties.insert(
                format!("{id}_other"),
                json!({ "type": "string", "title": "Other" }),
            );
        }
    }
    let count = questions.len();
    json!({
        "mode": "form",
        "message": format!("Codex has {count} question{}.", if count == 1 { "" } else { "s" }),
        "toolCallId": item_id,
        "requestedSchema": { "type": "object", "properties": properties },
    })
}

/// The JSON-RPC result for the user's answer to a pending server request.
pub fn build_server_response(
    pending: &PendingServerRequest,
    answer: &InteractionAnswer,
) -> Result<Value, HarnessError> {
    match &pending.kind {
        PendingKind::Decision(decisions) => {
            let decision = match answer {
                InteractionAnswer::Selected { option_id } => option_id
                    .parse::<usize>()
                    .ok()
                    .and_then(|i| decisions.get(i).cloned())
                    .or_else(|| {
                        decisions
                            .iter()
                            .find(|d| d.as_str() == Some(option_id.as_str()))
                            .cloned()
                    })
                    .ok_or_else(|| {
                        HarnessError::InvalidArgument(format!("unknown option: {option_id}"))
                    })?,
                InteractionAnswer::Confirmed { confirmed: true } => json!("accept"),
                InteractionAnswer::Confirmed { confirmed: false }
                | InteractionAnswer::Cancelled => {
                    json!("decline")
                }
                InteractionAnswer::Custom { payload } => return Ok(payload.clone()),
                InteractionAnswer::Text { .. } => {
                    return Err(HarnessError::InvalidArgument(
                        "codex approvals expect a selected option".into(),
                    ));
                }
            };
            Ok(json!({ "decision": decision }))
        }
        PendingKind::Permissions(requested) => {
            let scope = match answer {
                InteractionAnswer::Selected { option_id } if option_id == "turn" => Some("turn"),
                InteractionAnswer::Selected { option_id } if option_id == "session" => {
                    Some("session")
                }
                InteractionAnswer::Confirmed { confirmed: true } => Some("turn"),
                InteractionAnswer::Custom { payload } => return Ok(payload.clone()),
                _ => None,
            };
            Ok(match scope {
                Some(scope) => json!({ "permissions": requested, "scope": scope }),
                None => json!({ "permissions": {}, "scope": "turn" }),
            })
        }
        PendingKind::UserInput(questions) => {
            let content = match answer {
                InteractionAnswer::Custom { payload }
                    if payload.get("action").and_then(Value::as_str) == Some("accept") =>
                {
                    payload.get("content").cloned().unwrap_or_else(|| json!({}))
                }
                InteractionAnswer::Custom { .. }
                | InteractionAnswer::Cancelled
                | InteractionAnswer::Confirmed { confirmed: false } => {
                    return Ok(json!({ "answers": {} }));
                }
                InteractionAnswer::Text { value } if questions.len() == 1 => {
                    let id = questions[0].get("id").and_then(Value::as_str).unwrap_or("");
                    json!({ id: value })
                }
                _ => {
                    return Err(HarnessError::InvalidArgument(
                        "codex user input expects a custom elicitation answer or cancel".into(),
                    ));
                }
            };
            let mut answers = Map::new();
            for question in questions {
                let Some(id) = question.get("id").and_then(Value::as_str) else {
                    continue;
                };
                let mut parts: Vec<Value> = match content.get(id) {
                    Some(Value::String(s)) if !s.is_empty() => vec![json!(s)],
                    Some(Value::Array(items)) => items.clone(),
                    _ => Vec::new(),
                };
                if let Some(other) = content
                    .get(format!("{id}_other"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    parts.push(json!(other));
                }
                answers.insert(id.to_owned(), json!({ "answers": parts }));
            }
            Ok(json!({ "answers": answers }))
        }
        PendingKind::McpElicitation => Ok(match answer {
            InteractionAnswer::Custom { payload } => json!({
                "action": payload.get("action").and_then(Value::as_str).unwrap_or("accept"),
                "content": payload.get("content").cloned().unwrap_or(Value::Null),
            }),
            InteractionAnswer::Confirmed { confirmed: true } => json!({ "action": "accept" }),
            _ => json!({ "action": "cancel" }),
        }),
    }
}

// ---------------------------------------------------------------------------
// Cold history
// ---------------------------------------------------------------------------

pub fn history_events(thread_id: &str, turns: &[Value]) -> Vec<HarnessEvent> {
    let mut tr = CodexTranslator::for_history(thread_id);
    let mut out = Vec::new();
    for turn in turns {
        let Some(turn_id) = turn.get("id").and_then(Value::as_str) else {
            continue;
        };
        out.extend(
            tr.begin_turn(turn_id)
                .into_iter()
                .filter(|e| !matches!(e, HarnessEvent::SessionStateChanged { .. })),
        );
        let tid = TurnId::new(turn_id);
        for item in turn
            .get("items")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            tr.on_item_completed(&tid, item, None, &mut out);
        }
        out.extend(
            tr.translate(
                "turn/completed",
                &json!({ "threadId": thread_id, "turn": turn }),
            )
            .into_iter()
            .filter(|e| !matches!(e, HarnessEvent::SessionStateChanged { .. })),
        );
    }
    out
}

pub fn thread_title(thread: &Value) -> Option<String> {
    let name = thread
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let preview = || {
        thread
            .get("preview")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|p| {
                let line = p.lines().next().unwrap_or(p);
                match line.char_indices().nth(80) {
                    Some((at, _)) => format!("{}…", &line[..at]),
                    None => line.to_owned(),
                }
            })
    };
    name.map(ToOwned::to_owned).or_else(preview)
}

pub fn unix_to_rfc3339(seconds: Option<i64>) -> Option<String> {
    chrono::DateTime::from_timestamp(seconds?, 0).map(|t| t.to_rfc3339())
}

#[cfg(test)]
mod tests;
