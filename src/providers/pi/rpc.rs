use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::process::{Child, ChildStdin, ChildStdout};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde_json::{Value, json};
use tracing::{trace, warn};
use uuid::Uuid;

use crate::contract::{
    CommandDescriptor, ContentBlock, ForkSource, HarnessEvent, InteractionAnswer, InteractionId,
    InteractionKind, InteractionOption, InteractionRequest, InteractionResponse, ItemDelta, ItemId,
    ItemKind, ItemStatus, MessageRole, ModelInfo, NoticeLevel, SessionConfig, SessionConfigPatch,
    SessionId, SessionState, TurnId, TurnInput, TurnMode, TurnReceipt, TurnStatus, Usage,
};
use crate::error::HarnessError;
use crate::provider::HarnessSession;
use crate::providers::commands::{advertise_compact, parse_compact_command};
use crate::providers::pi::history::{accumulate_usage, parse_pi_usage, stop_reason_to_turn_status};
use crate::providers::process::{EventSink, refuse_writes, terminate_process_group};

const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(30);

pub struct PiRpcTranslator {
    pub active_turn_id: Option<TurnId>,
    pub pending_turn_id: Option<TurnId>,
    /// Between the first `turn_start` and `agent_settled`: further turns belong to the same run,
    /// not to a prompt submitted meanwhile.
    run_active: bool,
    compaction_running: bool,
    compact_request: Option<String>,
    active_text_item: Option<ItemId>,
    active_reasoning_item: Option<ItemId>,
    open_tools: HashSet<String>,
    tools_with_args: HashSet<String>,
    /// Usage reported for the current pi LLM step (`message_end` and `turn_end` carry the same
    /// message, so replacing here avoids double-counting before folding into `turn_usage`).
    step_usage: Option<Usage>,
    turn_usage: Option<Usage>,
    last_stop_reason: Option<String>,
    config: SessionConfig,
    context_window: Option<u64>,
}

impl PiRpcTranslator {
    pub fn new(initial_config: SessionConfig) -> Self {
        Self {
            active_turn_id: None,
            pending_turn_id: None,
            run_active: false,
            compaction_running: false,
            compact_request: None,
            active_text_item: None,
            active_reasoning_item: None,
            open_tools: HashSet::new(),
            tools_with_args: HashSet::new(),
            step_usage: None,
            turn_usage: None,
            last_stop_reason: None,
            config: initial_config,
            context_window: None,
        }
    }

    /// The active model's window, attached to every turn's usage.
    pub fn set_context_window(&mut self, window: Option<u64>) {
        self.context_window = window;
    }

    fn commit_step_usage(&mut self) {
        if let Some(step) = self.step_usage.take() {
            self.turn_usage = Some(accumulate_usage(self.turn_usage.take(), step));
        }
    }

    fn take_usage(&mut self) -> Option<Usage> {
        self.commit_step_usage();
        let mut usage = self.turn_usage.take().unwrap_or_default();
        usage.context_window = self.context_window;
        (usage != Usage::default()).then_some(usage)
    }

    fn finish_active_turn(&mut self, out: &mut Vec<HarnessEvent>) {
        if let Some(tid) = self.active_turn_id.take() {
            self.flush_open_items(&tid, out);
            out.push(HarnessEvent::TurnFinished {
                turn_id: tid,
                status: stop_reason_to_turn_status(self.last_stop_reason.as_deref()),
                usage: self.take_usage(),
            });
            self.last_stop_reason = None;
        }
    }

    pub fn set_pending_turn_id(&mut self, turn_id: TurnId) {
        self.pending_turn_id = Some(turn_id);
    }

    /// The id the next run's first turn will carry, and whether this call reserved it. A prompt
    /// still waiting for its run keeps its id: pi refuses or queues another one sent meanwhile.
    fn reserve_turn_id(&mut self) -> (TurnId, bool) {
        let reserved = self.pending_turn_id.is_none();
        let turn_id = self.pending_turn_id.get_or_insert_with(new_turn_id).clone();
        (turn_id, reserved)
    }

    fn next_turn_id(&mut self) -> TurnId {
        let pending = if self.run_active {
            None
        } else {
            self.pending_turn_id.take()
        };
        pending.unwrap_or_else(new_turn_id)
    }

    /// Takes back a pending turn pi did not start.
    fn clear_pending_turn(&mut self, turn_id: &TurnId) {
        if self.pending_turn_id.as_ref() == Some(turn_id) {
            self.pending_turn_id = None;
        }
    }

    /// Fails the running turn, or one pi was given but had not started.
    pub fn abort_turn(&mut self, message: &str) -> Vec<HarnessEvent> {
        let mut out = Vec::new();
        let pending = self.pending_turn_id.take();
        let Some(turn_id) = self.active_turn_id.take().or(pending) else {
            return out;
        };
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
            usage: self.take_usage(),
        });
        self.last_stop_reason = None;
        out
    }

    pub fn update_config_snapshot(&mut self, config: SessionConfig) {
        self.config = config;
    }

    pub fn current_config(&self) -> SessionConfig {
        self.config.clone()
    }

    fn has_open_run(&self) -> bool {
        self.run_active || self.active_turn_id.is_some()
    }

    fn finish_compaction(
        &mut self,
        notice: HarnessEvent,
        retry: bool,
        out: &mut Vec<HarnessEvent>,
    ) {
        self.compaction_running = false;
        out.push(notice);
        if !retry && !self.has_open_run() {
            out.push(HarnessEvent::SessionStateChanged {
                state: SessionState::Idle,
            });
        }
    }

    fn compact_response(&mut self, frame: &Value) -> Vec<HarnessEvent> {
        let Some(request_id) = self.compact_request.as_deref() else {
            return Vec::new();
        };
        if frame.get("command").and_then(Value::as_str) != Some("compact")
            || frame.get("id").and_then(Value::as_str) != Some(request_id)
        {
            return Vec::new();
        }
        self.compact_request = None;
        let notice = if frame.get("success").and_then(Value::as_bool) != Some(true) {
            compaction_failure(
                frame
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown error"),
            )
        } else {
            compaction_success(frame.get("data"))
        };
        let mut out = Vec::new();
        self.finish_compaction(notice, false, &mut out);
        out
    }

    pub fn translate_frame(&mut self, frame: &Value) -> Vec<HarnessEvent> {
        let mut out = Vec::new();
        let Some(frame_type) = frame.get("type").and_then(Value::as_str) else {
            return out;
        };

        match frame_type {
            "agent_start" => {
                out.push(HarnessEvent::SessionStateChanged {
                    state: SessionState::Running,
                });
            }
            "agent_end" => {
                self.finish_active_turn(&mut out);
            }
            // `agent_end` may still be followed by a retry, a compaction or queued input.
            "agent_settled" => {
                self.finish_active_turn(&mut out);
                self.run_active = false;
                out.push(HarnessEvent::SessionStateChanged {
                    state: SessionState::Idle,
                });
            }
            // Pi emits `turn_start`/`turn_end` around every LLM tool-calling step inside one
            // `agent_start`..`agent_end` run; keep them under one minah turn to match cold history
            // and the other providers.
            "turn_start" => {
                if self.active_turn_id.is_none() {
                    let tid = self.next_turn_id();
                    self.active_turn_id = Some(tid.clone());
                    out.push(HarnessEvent::TurnStarted { turn_id: tid });
                }
                self.run_active = true;
            }
            "turn_end" => {
                if let Some(msg) = frame.get("message") {
                    if let Some(usage) = msg.get("usage").and_then(parse_pi_usage) {
                        self.step_usage = Some(usage);
                    }
                    if let Some(reason) = msg.get("stopReason").and_then(Value::as_str) {
                        self.last_stop_reason = Some(reason.to_owned());
                    }
                }
                self.commit_step_usage();
                if let Some(tid) = self.active_turn_id.clone() {
                    self.flush_open_items(&tid, &mut out);
                }
            }
            "message_start" => {
                let tid = self.ensure_turn(&mut out);
                if let Some(msg) = frame.get("message")
                    && msg.get("role").and_then(Value::as_str) == Some("user")
                {
                    let item_id = ItemId::new(Uuid::new_v4().to_string());
                    out.push(HarnessEvent::ItemStarted {
                        turn_id: tid.clone(),
                        item_id: item_id.clone(),
                        parent_item_id: None,
                        kind: ItemKind::Message {
                            role: MessageRole::User,
                        },
                    });
                    let text = extract_text_from_message(msg);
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
            }
            "message_update" => {
                if let Some(evt) = frame.get("assistantMessageEvent") {
                    self.translate_assistant_message_event(evt, &mut out);
                }
            }
            "message_end" => {
                if let Some(msg) = frame.get("message") {
                    if let Some(usage) = msg.get("usage").and_then(parse_pi_usage) {
                        self.step_usage = Some(usage);
                    }
                    if let Some(reason) = msg.get("stopReason").and_then(Value::as_str) {
                        self.last_stop_reason = Some(reason.to_owned());
                    }
                }
                if let Some(tid) = self.active_turn_id.clone() {
                    self.finish_active_text(&tid, &mut out);
                    self.finish_active_reasoning(&tid, &mut out);
                }
            }
            "tool_execution_start" => {
                let tid = self.ensure_turn(&mut out);
                let call_id = frame
                    .get("toolCallId")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| Uuid::new_v4().to_string());
                let name = frame
                    .get("toolName")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                let arguments = frame.get("args").cloned().unwrap_or(Value::Null);
                self.ensure_tool_started(&tid, &call_id, name, arguments, &mut out);
            }
            "tool_execution_update" => {
                let tid = self.ensure_turn(&mut out);
                let call_id = frame
                    .get("toolCallId")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| Uuid::new_v4().to_string());
                let partial = frame.get("partialResult").cloned().unwrap_or(Value::Null);
                out.push(HarnessEvent::ItemDelta {
                    turn_id: tid,
                    item_id: ItemId::new(call_id),
                    delta: ItemDelta::ToolOutput {
                        output: partial,
                        is_error: false,
                    },
                });
            }
            "tool_execution_end" => {
                let tid = self.ensure_turn(&mut out);
                let call_id = frame
                    .get("toolCallId")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| Uuid::new_v4().to_string());
                let is_error = frame
                    .get("isError")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let result = frame.get("result").cloned().unwrap_or(Value::Null);
                self.tools_with_args.remove(&call_id);
                if !self.open_tools.remove(&call_id) {
                    let name = frame
                        .get("toolName")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown")
                        .to_owned();
                    out.push(HarnessEvent::ItemStarted {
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
                out.push(HarnessEvent::ItemDelta {
                    turn_id: tid.clone(),
                    item_id: ItemId::new(call_id.clone()),
                    delta: ItemDelta::ToolOutput {
                        output: result.clone(),
                        is_error,
                    },
                });
                out.push(HarnessEvent::ItemFinished {
                    turn_id: tid,
                    item_id: ItemId::new(call_id),
                    status: if is_error {
                        ItemStatus::Failed
                    } else {
                        ItemStatus::Completed
                    },
                    output: Some(result),
                });
            }
            "thinking_level_changed" => {
                if let Some(level) = frame.get("level").and_then(Value::as_str) {
                    self.config.thinking_level = Some(level.to_owned());
                    out.push(HarnessEvent::ConfigUpdated(self.config.clone()));
                }
            }
            "extension_ui_request" => {
                self.translate_extension_ui_request(frame, &mut out);
            }
            "extension_error" => {
                let msg = frame
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("pi extension error")
                    .to_owned();
                out.push(HarnessEvent::Notice {
                    level: NoticeLevel::Error,
                    message: msg,
                });
            }
            "compaction_start" | "auto_compaction_start" => {
                out.push(pi_extension(frame_type, frame));
                if !self.compaction_running && !self.has_open_run() {
                    out.push(HarnessEvent::SessionStateChanged {
                        state: SessionState::Running,
                    });
                }
                self.compaction_running = true;
            }
            "compaction_end" | "auto_compaction_end" => {
                out.push(pi_extension(frame_type, frame));
                if matches!(
                    frame.get("reason").and_then(Value::as_str),
                    None | Some("manual")
                ) {
                    // The end event already reports the outcome; ignore the subsequent RPC reply.
                    self.compact_request = None;
                }
                let notice = if frame.get("aborted").and_then(Value::as_bool) == Some(true) {
                    HarnessEvent::Notice {
                        level: NoticeLevel::Warning,
                        message: "Compaction aborted".into(),
                    }
                } else if let Some(message) = frame
                    .get("errorMessage")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|message| !message.is_empty())
                {
                    compaction_failure(message)
                } else {
                    compaction_success(frame.get("result"))
                };
                let retry = frame.get("willRetry").and_then(Value::as_bool) == Some(true);
                self.finish_compaction(notice, retry, &mut out);
            }
            "auto_retry_start" | "auto_retry_end" | "queue_update" => {
                out.push(pi_extension(frame_type, frame));
            }
            _ => {}
        }

        out
    }

    fn translate_assistant_message_event(&mut self, evt: &Value, out: &mut Vec<HarnessEvent>) {
        let Some(kind) = evt.get("type").and_then(Value::as_str) else {
            return;
        };
        let tid = self.ensure_turn(out);

        match kind {
            "text_start" => {
                self.finish_active_text(&tid, out);
                let item_id = ItemId::new(Uuid::new_v4().to_string());
                self.active_text_item = Some(item_id.clone());
                out.push(HarnessEvent::ItemStarted {
                    turn_id: tid,
                    item_id,
                    parent_item_id: None,
                    kind: ItemKind::Message {
                        role: MessageRole::Assistant,
                    },
                });
            }
            "text_delta" => {
                let delta = evt
                    .get("delta")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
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
                if !delta.is_empty() {
                    out.push(HarnessEvent::ItemDelta {
                        turn_id: tid,
                        item_id,
                        delta: ItemDelta::Text { text: delta },
                    });
                }
            }
            "text_end" => {
                self.finish_active_text(&tid, out);
            }
            "thinking_start" => {
                self.finish_active_reasoning(&tid, out);
                let item_id = ItemId::new(Uuid::new_v4().to_string());
                self.active_reasoning_item = Some(item_id.clone());
                out.push(HarnessEvent::ItemStarted {
                    turn_id: tid,
                    item_id,
                    parent_item_id: None,
                    kind: ItemKind::Reasoning,
                });
            }
            "thinking_delta" => {
                let delta = evt
                    .get("delta")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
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
                if !delta.is_empty() {
                    out.push(HarnessEvent::ItemDelta {
                        turn_id: tid,
                        item_id,
                        delta: ItemDelta::Reasoning { text: delta },
                    });
                }
            }
            "thinking_end" => {
                self.finish_active_reasoning(&tid, out);
            }
            "toolcall_start" => {
                self.finish_active_text(&tid, out);
                self.finish_active_reasoning(&tid, out);
                let (id, name) = extract_toolcall_start(evt);
                if let Some(id) = id {
                    self.ensure_tool_started(
                        &tid,
                        &id,
                        name.as_deref().unwrap_or("unknown"),
                        Value::Null,
                        out,
                    );
                }
            }
            "toolcall_end" => {
                if let Some(call) = evt.get("toolCall")
                    && let Some(id) = call.get("id").and_then(Value::as_str)
                {
                    let name = call
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown");
                    let arguments = call.get("arguments").cloned().unwrap_or(Value::Null);
                    self.ensure_tool_started(&tid, id, name, arguments, out);
                }
            }
            "error" => {
                if let Some(reason) = evt.get("reason").and_then(Value::as_str) {
                    self.last_stop_reason = Some(reason.to_owned());
                }
                let message = evt
                    .get("error")
                    .and_then(|e| e.get("errorMessage").or(Some(e)))
                    .and_then(Value::as_str)
                    .unwrap_or("assistant stream error")
                    .to_owned();
                out.push(HarnessEvent::Notice {
                    level: NoticeLevel::Error,
                    message,
                });
            }
            "done" => {
                if let Some(reason) = evt.get("reason").and_then(Value::as_str) {
                    self.last_stop_reason = Some(reason.to_owned());
                }
            }
            _ => {}
        }
    }

    fn translate_extension_ui_request(&self, frame: &Value, out: &mut Vec<HarnessEvent>) {
        let method = frame.get("method").and_then(Value::as_str).unwrap_or("");
        let id = frame
            .get("id")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);

        match method {
            "notify" => {
                let message = frame
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let level = match frame.get("notifyType").and_then(Value::as_str) {
                    Some("error") => NoticeLevel::Error,
                    Some("warning") => NoticeLevel::Warning,
                    _ => NoticeLevel::Info,
                };
                out.push(HarnessEvent::Notice { level, message });
            }
            "setStatus" | "setWidget" | "setTitle" | "set_editor_text" => {
                out.push(HarnessEvent::Extension {
                    namespace: "pi.extension_ui".into(),
                    payload: frame.clone(),
                });
            }
            "select" => {
                let id = InteractionId::new(id.unwrap_or_else(|| Uuid::new_v4().to_string()));
                let title = frame
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("Select an option")
                    .to_owned();
                let options = frame
                    .get("options")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(|opt| InteractionOption {
                                id: opt.to_owned(),
                                label: opt.to_owned(),
                                kind: None,
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                out.push(HarnessEvent::InteractionRequested(InteractionRequest {
                    id,
                    turn_id: self.active_turn_id.clone(),
                    item_id: None,
                    kind: InteractionKind::Select { title, options },
                }));
            }
            "confirm" => {
                let id = InteractionId::new(id.unwrap_or_else(|| Uuid::new_v4().to_string()));
                let title = frame
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("Confirm")
                    .to_owned();
                let message = frame
                    .get("message")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
                out.push(HarnessEvent::InteractionRequested(InteractionRequest {
                    id,
                    turn_id: self.active_turn_id.clone(),
                    item_id: None,
                    kind: InteractionKind::Confirm { title, message },
                }));
            }
            "input" => {
                let id = InteractionId::new(id.unwrap_or_else(|| Uuid::new_v4().to_string()));
                let title = frame
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("Input")
                    .to_owned();
                let placeholder = frame
                    .get("placeholder")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
                out.push(HarnessEvent::InteractionRequested(InteractionRequest {
                    id,
                    turn_id: self.active_turn_id.clone(),
                    item_id: None,
                    kind: InteractionKind::TextInput {
                        title,
                        placeholder,
                        prefill: None,
                        multiline: false,
                    },
                }));
            }
            "editor" => {
                let id = InteractionId::new(id.unwrap_or_else(|| Uuid::new_v4().to_string()));
                let title = frame
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("Editor")
                    .to_owned();
                let prefill = frame
                    .get("prefill")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
                out.push(HarnessEvent::InteractionRequested(InteractionRequest {
                    id,
                    turn_id: self.active_turn_id.clone(),
                    item_id: None,
                    kind: InteractionKind::TextInput {
                        title,
                        placeholder: None,
                        prefill,
                        multiline: true,
                    },
                }));
            }
            _ => {
                if let Some(id) = id {
                    out.push(HarnessEvent::InteractionRequested(InteractionRequest {
                        id: InteractionId::new(id),
                        turn_id: self.active_turn_id.clone(),
                        item_id: None,
                        kind: InteractionKind::Custom {
                            method: method.to_owned(),
                            payload: frame.clone(),
                        },
                    }));
                } else {
                    out.push(HarnessEvent::Extension {
                        namespace: "pi.extension_ui".into(),
                        payload: frame.clone(),
                    });
                }
            }
        }
    }

    fn ensure_turn(&mut self, out: &mut Vec<HarnessEvent>) -> TurnId {
        if let Some(tid) = &self.active_turn_id {
            return tid.clone();
        }
        let tid = self.next_turn_id();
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

    fn ensure_tool_started(
        &mut self,
        turn_id: &TurnId,
        call_id: &str,
        name: &str,
        arguments: Value,
        out: &mut Vec<HarnessEvent>,
    ) {
        if call_id.is_empty() {
            return;
        }
        let has_args = !arguments.is_null();
        if self.open_tools.insert(call_id.to_owned()) {
            if has_args {
                self.tools_with_args.insert(call_id.to_owned());
            }
            out.push(HarnessEvent::ItemStarted {
                turn_id: turn_id.clone(),
                item_id: ItemId::new(call_id),
                parent_item_id: None,
                kind: ItemKind::ToolCall {
                    name: name.to_owned(),
                    arguments,
                    title: None,
                },
            });
        } else if has_args && self.tools_with_args.insert(call_id.to_owned()) {
            out.push(HarnessEvent::ItemDelta {
                turn_id: turn_id.clone(),
                item_id: ItemId::new(call_id),
                delta: ItemDelta::ToolInput { arguments },
            });
        }
    }

    fn flush_open_items(&mut self, turn_id: &TurnId, out: &mut Vec<HarnessEvent>) {
        self.finish_active_text(turn_id, out);
        self.finish_active_reasoning(turn_id, out);
        self.tools_with_args.clear();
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

fn new_turn_id() -> TurnId {
    TurnId::new(Uuid::new_v4().to_string())
}

/// Pi older than 0.99 reports no disposition.
fn turn_receipt(data: &Value, mode: TurnMode, turn_id: TurnId) -> TurnReceipt {
    match (data.get("disposition").and_then(Value::as_str), mode) {
        (Some("handled"), _) => TurnReceipt::Handled,
        (Some("queued"), _) | (_, TurnMode::Steer | TurnMode::FollowUp) => TurnReceipt::Queued,
        (_, TurnMode::Normal) => TurnReceipt::Started { turn_id },
    }
}

pub fn build_pi_turn_command(req_id: &str, input: &TurnInput) -> Result<Value, HarnessError> {
    let mut text_parts = Vec::new();
    let mut images = Vec::new();

    for block in &input.blocks {
        match block {
            ContentBlock::Text { text } => text_parts.push(text.clone()),
            ContentBlock::Blob {
                mime_type,
                data_base64,
            } => {
                if mime_type.starts_with("image/") {
                    images.push(json!({
                        "type": "image",
                        "data": data_base64,
                        "mimeType": mime_type,
                    }));
                } else {
                    return Err(HarnessError::Unsupported(format!(
                        "pi does not support non-image blob mime type: {mime_type}"
                    )));
                }
            }
            ContentBlock::Resource {
                uri,
                label,
                inline_text,
                ..
            } => {
                if let Some(inline) = inline_text {
                    let heading = label.as_deref().unwrap_or(uri.as_str());
                    text_parts.push(format!("[Resource: {heading} ({uri})]\n{inline}"));
                } else {
                    let heading = label.as_deref().unwrap_or(uri.as_str());
                    text_parts.push(format!("[Resource: {heading} ({uri})]"));
                }
            }
        }
    }

    let message = text_parts.join("\n\n");
    let mut payload = match input.mode {
        TurnMode::Normal => json!({
            "id": req_id,
            "type": "prompt",
            "message": message,
        }),
        TurnMode::Steer => json!({
            "id": req_id,
            "type": "steer",
            "message": message,
        }),
        TurnMode::FollowUp => json!({
            "id": req_id,
            "type": "follow_up",
            "message": message,
        }),
    };

    if !images.is_empty()
        && let Some(obj) = payload.as_object_mut()
    {
        obj.insert("images".into(), Value::Array(images));
    }

    Ok(payload)
}

pub fn build_pi_extension_ui_response(resp: &InteractionResponse) -> Value {
    match &resp.answer {
        InteractionAnswer::Selected { option_id } => json!({
            "type": "extension_ui_response",
            "id": resp.id.as_str(),
            "value": option_id,
        }),
        InteractionAnswer::Confirmed { confirmed } => json!({
            "type": "extension_ui_response",
            "id": resp.id.as_str(),
            "confirmed": confirmed,
        }),
        InteractionAnswer::Text { value } => json!({
            "type": "extension_ui_response",
            "id": resp.id.as_str(),
            "value": value,
        }),
        InteractionAnswer::Cancelled => json!({
            "type": "extension_ui_response",
            "id": resp.id.as_str(),
            "cancelled": true,
        }),
        InteractionAnswer::Custom { payload } => {
            let mut obj = payload.as_object().cloned().unwrap_or_default();
            obj.insert("type".into(), json!("extension_ui_response"));
            obj.insert("id".into(), json!(resp.id.as_str()));
            Value::Object(obj)
        }
    }
}

pub fn parse_pi_state_config(
    state_data: &Value,
    available_models: Vec<ModelInfo>,
) -> (SessionId, SessionConfig) {
    let session_id = state_data
        .get("sessionId")
        .and_then(Value::as_str)
        .map(SessionId::new)
        .unwrap_or_else(|| SessionId::new(Uuid::new_v4().to_string()));

    let model = state_data.get("model").and_then(|m| {
        let id = m.get("id").and_then(Value::as_str)?;
        match m.get("provider").and_then(Value::as_str) {
            Some(provider) if !provider.is_empty() => Some(format!("{provider}/{id}")),
            _ => Some(id.to_owned()),
        }
    });

    let thinking_level = state_data
        .get("thinkingLevel")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);

    let config = SessionConfig {
        model,
        mode: None,
        thinking_level,
        available_models,
        available_modes: Vec::new(),
        extra: Default::default(),
    };

    (session_id, config)
}

pub fn parse_pi_commands(data: &Value) -> Vec<CommandDescriptor> {
    data.get("commands")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    let name = item.get("name").and_then(Value::as_str)?.to_owned();
                    Some(CommandDescriptor {
                        name,
                        description: item
                            .get("description")
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned),
                        source: item
                            .get("source")
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

pub fn parse_pi_models(data: &Value) -> Vec<ModelInfo> {
    data.get("models")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    let id = item.get("id").and_then(Value::as_str)?.to_owned();
                    Some(ModelInfo {
                        id,
                        provider: item
                            .get("provider")
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned),
                        name: item
                            .get("name")
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned),
                        context_window: model_context_window(item),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// `contextWindow` of a Pi model object, as `get_state`, `set_model` and
/// `get_available_models` return it.
pub fn model_context_window(model: &Value) -> Option<u64> {
    model.get("contextWindow").and_then(Value::as_u64)
}

fn extract_toolcall_start(evt: &Value) -> (Option<String>, Option<String>) {
    let id = evt
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let name = evt
        .get("toolName")
        .or_else(|| evt.get("name"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    if id.is_some() {
        return (id, name);
    }
    let idx = evt
        .get("contentIndex")
        .and_then(Value::as_u64)
        .map(|n| n as usize);
    let block = idx.and_then(|i| {
        evt.get("partial")
            .and_then(|p| p.get("content"))
            .and_then(Value::as_array)
            .and_then(|arr| arr.get(i))
    });
    let fallback_id = block
        .and_then(|b| b.get("id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let fallback_name = name.or_else(|| {
        block
            .and_then(|b| b.get("name"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
    });
    (fallback_id, fallback_name)
}

fn pi_extension(frame_type: &str, frame: &Value) -> HarnessEvent {
    HarnessEvent::Extension {
        namespace: format!("pi.{frame_type}"),
        payload: frame.clone(),
    }
}

fn compaction_success(result: Option<&Value>) -> HarnessEvent {
    let mut message = "Compacted conversation context".to_owned();
    if let Some(result) = result
        && let (Some(before), Some(after)) = (
            result.get("tokensBefore").and_then(Value::as_u64),
            result.get("estimatedTokensAfter").and_then(Value::as_u64),
        )
    {
        message = format!("{message} ({before} -> {after} tokens)");
    }
    HarnessEvent::Notice {
        level: NoticeLevel::Info,
        message,
    }
}

fn compaction_failure(message: &str) -> HarnessEvent {
    HarnessEvent::Notice {
        level: NoticeLevel::Error,
        message: format!("Compaction failed: {message}"),
    }
}

fn extract_text_from_message(msg: &Value) -> String {
    match msg.get("content") {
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

pub struct PiSession {
    session_id: SessionId,
    stdin: Arc<Mutex<Option<BufWriter<ChildStdin>>>>,
    child: Mutex<Option<Child>>,
    pending: Arc<Mutex<HashMap<String, mpsc::SyncSender<Value>>>>,
    translator: Arc<Mutex<PiRpcTranslator>>,
    events_tx: EventSink,
    req_seq: AtomicU64,
    closed: Arc<AtomicBool>,
    reader_handle: Mutex<Option<JoinHandle<()>>>,
}

impl PiSession {
    pub fn spawn(
        child: Child,
        events_tx: mpsc::Sender<HarnessEvent>,
    ) -> Result<Self, HarnessError> {
        Self::spawn_with_source(child, None, events_tx)
    }

    pub(crate) fn spawn_with_source(
        mut child: Child,
        fork: Option<&ForkSource>,
        events_tx: mpsc::Sender<HarnessEvent>,
    ) -> Result<Self, HarnessError> {
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| HarnessError::Protocol("pi child stdin unavailable".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| HarnessError::Protocol("pi child stdout unavailable".into()))?;

        let pending: Arc<Mutex<HashMap<String, mpsc::SyncSender<Value>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let translator = Arc::new(Mutex::new(PiRpcTranslator::new(SessionConfig::default())));
        let closed = Arc::new(AtomicBool::new(false));
        let events_tx = EventSink::new(events_tx);

        let stdin = Arc::new(Mutex::new(Some(BufWriter::new(stdin))));
        let reader_handle = spawn_reader(
            stdout,
            Arc::clone(&stdin),
            Arc::clone(&pending),
            Arc::clone(&translator),
            Arc::clone(&closed),
            events_tx.clone(),
        );

        let mut session = Self {
            session_id: SessionId::new("pending"),
            stdin,
            child: Mutex::new(Some(child)),
            pending,
            translator,
            events_tx,
            req_seq: AtomicU64::new(1),
            closed,
            reader_handle: Mutex::new(Some(reader_handle)),
        };

        let state_resp = session.call_rpc("get_state", json!({}))?;
        if let Some(fork) = fork {
            fork.validate_result(state_resp.get("sessionId").and_then(Value::as_str))?;
        }
        let mut commands = session
            .call_rpc("get_commands", json!({}))
            .map(|v| parse_pi_commands(&v))
            .unwrap_or_default();
        advertise_compact(&mut commands);
        let models = session
            .call_rpc("get_available_models", json!({}))
            .map(|v| parse_pi_models(&v))
            .unwrap_or_default();

        let (session_id, config) = parse_pi_state_config(&state_resp, models);
        session.session_id = session_id.clone();
        if let Ok(mut tr) = session.translator.lock() {
            tr.update_config_snapshot(config.clone());
            tr.set_context_window(state_resp.get("model").and_then(model_context_window));
        }

        let _ = session.events_tx.send(HarnessEvent::SessionReady {
            session_id,
            config,
            commands,
        });
        let _ = session.events_tx.send(HarnessEvent::SessionStateChanged {
            state: SessionState::Idle,
        });

        Ok(session)
    }

    fn next_req_id(&self) -> String {
        let n = self.req_seq.fetch_add(1, Ordering::Relaxed);
        format!("minah-pi-{n}")
    }

    fn write_frame(&self, frame: &Value) -> Result<(), HarnessError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(HarnessError::Closed);
        }
        let mut guard = self
            .stdin
            .lock()
            .map_err(|_| HarnessError::Protocol("stdin mutex poisoned".into()))?;
        let Some(writer) = guard.as_mut() else {
            return Err(HarnessError::Closed);
        };
        let line = serde_json::to_string(frame)?;
        trace!(target: "minah.pi.rpc", "-> {line}");
        writer.write_all(line.as_bytes())?;
        writer.write_all(b"\n")?;
        writer.flush()?;
        Ok(())
    }

    fn call_rpc(&self, command_type: &str, mut body: Value) -> Result<Value, HarnessError> {
        let req_id = self.next_req_id();
        let Some(obj) = body.as_object_mut() else {
            return Err(HarnessError::InvalidArgument(
                "pi rpc body must be a JSON object".into(),
            ));
        };
        obj.insert("id".into(), Value::String(req_id.clone()));
        obj.insert("type".into(), Value::String(command_type.to_owned()));

        self.exchange(&req_id, command_type, &body)
    }

    fn exchange(
        &self,
        req_id: &str,
        command_type: &str,
        frame: &Value,
    ) -> Result<Value, HarnessError> {
        let (tx, rx) = mpsc::sync_channel(1);
        {
            let mut map = self
                .pending
                .lock()
                .map_err(|_| HarnessError::Protocol("pending map poisoned".into()))?;
            map.insert(req_id.to_owned(), tx);
        }

        if let Err(err) = self.write_frame(frame) {
            if let Ok(mut map) = self.pending.lock() {
                map.remove(req_id);
            }
            return Err(err);
        }

        let resp = match rx.recv_timeout(DEFAULT_RPC_TIMEOUT) {
            Ok(v) => v,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if let Ok(mut map) = self.pending.lock() {
                    map.remove(req_id);
                }
                return Err(HarnessError::Timeout(format!("pi rpc {command_type}")));
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return Err(HarnessError::Closed),
        };

        let success = resp
            .get("success")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !success {
            let msg = resp
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("pi rpc command failed");
            return Err(HarnessError::Protocol(format!("{command_type}: {msg}")));
        }

        Ok(resp.get("data").cloned().unwrap_or(Value::Null))
    }

    fn start_compaction(&self, instructions: Option<String>) -> Result<TurnReceipt, HarnessError> {
        let req_id = self.next_req_id();
        let mut frame = json!({ "id": req_id, "type": "compact" });
        if let Some(instructions) = instructions {
            frame["customInstructions"] = json!(instructions);
        }
        {
            let mut tr = self
                .translator
                .lock()
                .map_err(|_| HarnessError::Protocol("translator mutex poisoned".into()))?;
            if tr.has_open_run() || tr.pending_turn_id.is_some() {
                return Err(HarnessError::InvalidArgument(
                    "a pi turn is already in flight; wait for it to finish before compacting"
                        .into(),
                ));
            }
            if tr.compact_request.is_some() || tr.compaction_running {
                return Err(HarnessError::InvalidArgument(
                    "pi compaction is already in flight".into(),
                ));
            }
            tr.compact_request = Some(req_id.clone());
        }
        // Pi replies only after summarisation. The reader handles the outcome without an RPC timeout.
        if let Err(err) = self.write_frame(&frame) {
            if let Ok(mut tr) = self.translator.lock()
                && tr.compact_request.as_deref() == Some(&req_id)
            {
                tr.compact_request = None;
            }
            return Err(err);
        }
        Ok(TurnReceipt::Handled)
    }

    fn resolve_model_provider(&self, model_spec: &str) -> (Option<String>, String) {
        if let Some((provider, model_id)) = model_spec.split_once('/') {
            return (Some(provider.to_owned()), model_id.to_owned());
        }
        if let Ok(tr) = self.translator.lock() {
            let cfg = tr.current_config();
            if let Some(found) = cfg.available_models.iter().find(|m| m.id == model_spec) {
                return (found.provider.clone(), found.id.clone());
            }
            if let Some(cur) = cfg.model.as_deref()
                && let Some((provider, _)) = cur.split_once('/')
            {
                return (Some(provider.to_owned()), model_spec.to_owned());
            }
        }
        (None, model_spec.to_owned())
    }
}

impl HarnessSession for PiSession {
    fn session_id(&self) -> &SessionId {
        &self.session_id
    }

    fn send_turn(&self, input: TurnInput) -> Result<TurnReceipt, HarnessError> {
        if let Some(instructions) = parse_compact_command(&input) {
            return self.start_compaction(instructions);
        }
        let req_id = self.next_req_id();
        let frame = build_pi_turn_command(&req_id, &input)?;
        let (command, (turn_id, reserved)) = match input.mode {
            TurnMode::Normal => {
                let mut tr = self
                    .translator
                    .lock()
                    .map_err(|_| HarnessError::Protocol("translator mutex poisoned".into()))?;
                if tr.compact_request.is_some() {
                    return Err(HarnessError::InvalidArgument(
                        "pi compaction is already in flight".into(),
                    ));
                }
                ("prompt", tr.reserve_turn_id())
            }
            TurnMode::Steer => ("steer", (new_turn_id(), false)),
            TurnMode::FollowUp => ("follow_up", (new_turn_id(), false)),
        };
        let receipt = self
            .exchange(&req_id, command, &frame)
            .map(|data| turn_receipt(&data, input.mode, turn_id.clone()));
        if reserved
            && !matches!(receipt, Ok(TurnReceipt::Started { .. }))
            && let Ok(mut tr) = self.translator.lock()
        {
            tr.clear_pending_turn(&turn_id);
        }
        receipt
    }

    fn interrupt(&self) -> Result<(), HarnessError> {
        let _ = self.call_rpc("abort", json!({}))?;
        Ok(())
    }

    fn respond_interaction(&self, resp: InteractionResponse) -> Result<(), HarnessError> {
        let frame = build_pi_extension_ui_response(&resp);
        self.write_frame(&frame)?;
        let _ = self
            .events_tx
            .send(HarnessEvent::InteractionResolved { id: resp.id });
        Ok(())
    }

    fn update_config(&self, patch: SessionConfigPatch) -> Result<(), HarnessError> {
        let mut updated = false;
        if let Some(model_spec) = patch.model {
            let (provider, model_id) = self.resolve_model_provider(&model_spec);
            let mut body = json!({ "modelId": model_id });
            if let Some(p) = provider
                && let Some(obj) = body.as_object_mut()
            {
                obj.insert("provider".into(), Value::String(p));
            }
            let data = self.call_rpc("set_model", body)?;
            if let Ok(mut tr) = self.translator.lock() {
                let mut cfg = tr.current_config();
                if let Some(id) = data.get("id").and_then(Value::as_str) {
                    cfg.model = match data.get("provider").and_then(Value::as_str) {
                        Some(p) if !p.is_empty() => Some(format!("{p}/{id}")),
                        _ => Some(id.to_owned()),
                    };
                } else {
                    cfg.model = Some(model_spec);
                }
                let window = model_context_window(&data).or_else(|| {
                    cfg.available_models
                        .iter()
                        .find(|m| m.id == model_id)
                        .and_then(|m| m.context_window)
                });
                tr.set_context_window(window);
                tr.update_config_snapshot(cfg.clone());
                let _ = self.events_tx.send(HarnessEvent::ConfigUpdated(cfg));
            }
            updated = true;
        }

        if let Some(level) = patch.thinking_level {
            let _ = self.call_rpc("set_thinking_level", json!({ "level": level }))?;
            if let Ok(mut tr) = self.translator.lock() {
                let mut cfg = tr.current_config();
                if cfg.thinking_level.as_deref() != Some(level.as_str()) {
                    cfg.thinking_level = Some(level);
                    tr.update_config_snapshot(cfg.clone());
                    let _ = self.events_tx.send(HarnessEvent::ConfigUpdated(cfg));
                }
            }
            updated = true;
        }

        if patch.mode.is_some() && !updated {
            return Err(HarnessError::Unsupported(
                "pi does not support session modes".into(),
            ));
        }

        Ok(())
    }

    fn send_extension(&self, namespace: &str, payload: Value) -> Result<Value, HarnessError> {
        if namespace == "pi.rpc" {
            let cmd_type = payload
                .get("type")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    HarnessError::InvalidArgument("pi.rpc payload requires a string 'type'".into())
                })?
                .to_owned();
            return self.call_rpc(&cmd_type, payload);
        }
        Err(HarnessError::Unsupported(format!(
            "unsupported pi extension namespace: {namespace}"
        )))
    }

    fn close(&self) -> Result<(), HarnessError> {
        if self.closed.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        // Before stdin: a write blocked on a pi that stopped reading holds that lock.
        if let Ok(mut child_guard) = self.child.lock()
            && let Some(mut child) = child_guard.take()
        {
            terminate_process_group(&mut child);
        }
        if let Ok(mut stdin_guard) = self.stdin.lock() {
            let _ = stdin_guard.take();
        }
        if let Ok(mut handle_guard) = self.reader_handle.lock()
            && let Some(handle) = handle_guard.take()
        {
            let _ = handle.join();
        }
        let _ = self.events_tx.send(HarnessEvent::SessionStateChanged {
            state: SessionState::Closed,
        });
        self.events_tx.close();
        Ok(())
    }
}

impl Drop for PiSession {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

fn spawn_reader(
    stdout: ChildStdout,
    stdin: Arc<Mutex<Option<BufWriter<ChildStdin>>>>,
    pending: Arc<Mutex<HashMap<String, mpsc::SyncSender<Value>>>>,
    translator: Arc<Mutex<PiRpcTranslator>>,
    closed: Arc<AtomicBool>,
    events_tx: EventSink,
) -> JoinHandle<()> {
    thread::spawn(move || {
        let reader = BufReader::new(stdout);
        for line in reader.lines() {
            let Ok(line) = line else {
                break;
            };
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            trace!(target: "minah.pi.rpc", "<- {trimmed}");
            let frame: Value = match serde_json::from_str(trimmed) {
                Ok(v) => v,
                Err(err) => {
                    warn!(target: "minah.pi.rpc", "ignoring non-json stdout line: {err}");
                    continue;
                }
            };

            let is_response = frame.get("type").and_then(Value::as_str) == Some("response");
            if is_response
                && let Some(tx) = frame
                    .get("id")
                    .and_then(Value::as_str)
                    .and_then(|id| pending.lock().ok()?.remove(id))
            {
                let _ = tx.send(frame);
                continue;
            }

            let translated = if let Ok(mut tr) = translator.lock() {
                if is_response {
                    tr.compact_response(&frame)
                } else {
                    tr.translate_frame(&frame)
                }
            } else {
                Vec::new()
            };
            for evt in translated {
                if events_tx.send(evt).is_err() {
                    return;
                }
            }
        }

        refuse_writes(&stdin);
        if !closed.load(Ordering::Acquire) {
            const CRASHED: &str = "pi process exited unexpectedly";
            let mut events = match translator.lock() {
                Ok(mut tr) => tr.abort_turn(CRASHED),
                Err(_) => Vec::new(),
            };
            if events.is_empty() {
                events.push(HarnessEvent::Notice {
                    level: NoticeLevel::Error,
                    message: CRASHED.into(),
                });
            }
            events.push(HarnessEvent::SessionStateChanged {
                state: SessionState::Error,
            });
            for event in events {
                let _ = events_tx.send(event);
            }
            events_tx.close();
        }
        if let Ok(mut map) = pending.lock() {
            map.clear();
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standalone_compaction_translates_current_and_legacy_events() {
        for (start_type, end_type) in [
            ("compaction_start", "compaction_end"),
            ("auto_compaction_start", "auto_compaction_end"),
        ] {
            let mut tr = PiRpcTranslator::new(SessionConfig::default());
            let start = json!({ "type": start_type });
            assert_eq!(
                tr.translate_frame(&start),
                [
                    HarnessEvent::Extension {
                        namespace: format!("pi.{start_type}"),
                        payload: start
                    },
                    HarnessEvent::SessionStateChanged {
                        state: SessionState::Running
                    },
                ],
            );
            let end =
                json!({ "type": end_type, "aborted": true, "errorMessage": "aborted by user" });
            assert_eq!(
                tr.translate_frame(&end),
                [
                    HarnessEvent::Extension {
                        namespace: format!("pi.{end_type}"),
                        payload: end
                    },
                    HarnessEvent::Notice {
                        level: NoticeLevel::Warning,
                        message: "Compaction aborted".into()
                    },
                    HarnessEvent::SessionStateChanged {
                        state: SessionState::Idle
                    },
                ],
            );
        }
    }

    #[test]
    fn compaction_does_not_settle_a_retry_or_an_open_pi_run() {
        let mut tr = PiRpcTranslator::new(SessionConfig::default());
        tr.translate_frame(&json!({ "type": "compaction_start" }));
        let end = json!({ "type": "compaction_end", "reason": "overflow", "willRetry": true });
        assert_eq!(
            tr.translate_frame(&end),
            [
                HarnessEvent::Extension {
                    namespace: "pi.compaction_end".into(),
                    payload: end
                },
                HarnessEvent::Notice {
                    level: NoticeLevel::Info,
                    message: "Compacted conversation context".into()
                },
            ],
        );

        tr.translate_frame(&json!({ "type": "agent_start" }));
        tr.translate_frame(&json!({ "type": "turn_start" }));
        let start = json!({ "type": "compaction_start", "reason": "threshold" });
        assert_eq!(
            tr.translate_frame(&start),
            [HarnessEvent::Extension {
                namespace: "pi.compaction_start".into(),
                payload: start
            }],
        );
        let end = json!({ "type": "compaction_end", "reason": "threshold", "errorMessage": "failed", "willRetry": false });
        assert_eq!(
            tr.translate_frame(&end),
            [
                HarnessEvent::Extension {
                    namespace: "pi.compaction_end".into(),
                    payload: end
                },
                HarnessEvent::Notice {
                    level: NoticeLevel::Error,
                    message: "Compaction failed: failed".into()
                },
            ],
        );
        let settled = tr.translate_frame(&json!({ "type": "agent_settled" }));
        assert!(matches!(
            settled.as_slice(),
            [
                HarnessEvent::TurnFinished { .. },
                HarnessEvent::SessionStateChanged {
                    state: SessionState::Idle
                },
            ]
        ));
    }

    #[test]
    fn models_and_turn_usage_carry_the_context_window() {
        let models = parse_pi_models(&json!({ "models": [
            { "id": "m1", "provider": "p", "name": "M1", "contextWindow": 272000 },
            { "id": "m2", "provider": "p" },
        ] }));
        assert_eq!(models[0].context_window, Some(272000));
        assert_eq!(models[1].context_window, None);

        let mut tr = PiRpcTranslator::new(SessionConfig::default());
        tr.set_context_window(model_context_window(
            &json!({ "id": "m1", "contextWindow": 272000 }),
        ));
        tr.set_pending_turn_id(TurnId::new("t1"));
        tr.translate_frame(&json!({ "type": "agent_start" }));
        tr.translate_frame(&json!({ "type": "turn_start" }));
        // Same message on `message_end` and `turn_end` must only be counted once.
        let step1_msg = json!({
            "role": "assistant", "stopReason": "toolUse",
            "usage": { "input": 20, "output": 5, "cacheRead": 100, "cacheWrite": 10, "totalTokens": 135, "cost": { "total": 0.004 } }
        });
        tr.translate_frame(&json!({ "type": "message_end", "message": step1_msg }));
        let mid = tr.translate_frame(&json!({ "type": "turn_end", "message": step1_msg }));
        assert!(
            !mid.iter()
                .any(|e| matches!(e, HarnessEvent::TurnFinished { .. })),
            "tool round turn_end must not finish the minah turn early: {mid:?}"
        );

        let step2_start = tr.translate_frame(&json!({ "type": "turn_start" }));
        assert!(
            !step2_start
                .iter()
                .any(|e| matches!(e, HarnessEvent::TurnStarted { .. })),
            "second tool round must reuse the active turn: {step2_start:?}"
        );
        let step2_msg = json!({
            "role": "assistant", "stopReason": "stop",
            "usage": { "input": 30, "output": 15, "cacheRead": 120, "cacheWrite": 0, "totalTokens": 165, "cost": { "total": 0.006 } }
        });
        tr.translate_frame(&json!({ "type": "message_end", "message": step2_msg }));
        tr.translate_frame(&json!({ "type": "turn_end", "message": step2_msg }));
        let events = tr.translate_frame(&json!({ "type": "agent_end" }));
        let usage = events
            .iter()
            .find_map(|e| match e {
                HarnessEvent::TurnFinished {
                    turn_id,
                    status,
                    usage,
                } => {
                    assert_eq!(turn_id.as_str(), "t1");
                    assert_eq!(*status, TurnStatus::Completed);
                    usage.clone()
                }
                _ => None,
            })
            .unwrap();
        assert_eq!(usage.input_tokens, Some(50));
        assert_eq!(usage.output_tokens, Some(20));
        assert_eq!(usage.cache_read_tokens, Some(220));
        assert_eq!(usage.cache_write_tokens, Some(10));
        assert_eq!(usage.total_tokens, Some(300));
        assert!((usage.cost_usd.unwrap() - 0.010).abs() < 1e-9);
        assert_eq!(usage.context_tokens, Some(165));
        assert_eq!(usage.context_window, Some(272000));
    }

    fn lifecycle(events: Vec<HarnessEvent>) -> Vec<String> {
        events
            .into_iter()
            .filter_map(|event| match event {
                HarnessEvent::TurnStarted { turn_id } => Some(format!("started {turn_id}")),
                HarnessEvent::TurnFinished { turn_id, .. } => Some(format!("finished {turn_id}")),
                HarnessEvent::SessionStateChanged { state } => Some(format!("{state:?}")),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_run_is_idle_only_once_settled_and_never_takes_the_id_of_a_later_prompt() {
        let mut tr = PiRpcTranslator::new(SessionConfig::default());
        let play = |tr: &mut PiRpcTranslator, frames: &[&str]| {
            lifecycle(
                frames
                    .iter()
                    .flat_map(|kind| tr.translate_frame(&json!({ "type": kind })))
                    .collect(),
            )
        };

        let (first, reserved) = tr.reserve_turn_id();
        assert!(reserved);
        assert_eq!(tr.reserve_turn_id(), (first.clone(), false));
        assert_eq!(
            play(&mut tr, &["agent_start", "turn_start", "turn_end"]),
            ["Running".to_owned(), format!("started {first}")]
        );

        let (later, reserved) = tr.reserve_turn_id();
        assert!(reserved);
        // Second tool round finishes the same turn at `agent_end`; a follow-up run before
        // `agent_settled` opens its own turn without taking `later` or emitting `Idle`.
        let same_run = play(&mut tr, &["turn_start", "turn_end", "agent_end"]);
        assert_eq!(same_run, [format!("finished {first}")]);

        let follow_up = play(
            &mut tr,
            &["agent_start", "turn_start", "turn_end", "agent_end"],
        );
        assert_eq!(follow_up.len(), 3, "{follow_up:?}");
        assert_eq!(follow_up[0], "Running");
        assert!(follow_up[1].starts_with("started "), "{follow_up:?}");
        assert!(follow_up[2].starts_with("finished "), "{follow_up:?}");
        assert!(
            !follow_up
                .iter()
                .any(|e| e == "Idle" || e.contains(later.as_str()) || e.contains(first.as_str())),
            "{follow_up:?}"
        );
        assert_eq!(play(&mut tr, &["agent_settled"]), ["Idle"]);
        assert_eq!(play(&mut tr, &["turn_start"]), [format!("started {later}")]);
    }

    #[test]
    fn receipts_follow_the_disposition_and_fall_back_to_the_mode() {
        let receipt = |data: Value, mode| turn_receipt(&data, mode, TurnId::new("t"));
        let started = TurnReceipt::Started {
            turn_id: TurnId::new("t"),
        };
        for (data, mode, expected) in [
            (
                json!({ "disposition": "started" }),
                TurnMode::Normal,
                started.clone(),
            ),
            (
                json!({ "disposition": "queued" }),
                TurnMode::Normal,
                TurnReceipt::Queued,
            ),
            (
                json!({ "disposition": "handled" }),
                TurnMode::Normal,
                TurnReceipt::Handled,
            ),
            (
                json!({ "disposition": "handled" }),
                TurnMode::Steer,
                TurnReceipt::Handled,
            ),
            (Value::Null, TurnMode::Normal, started),
            (Value::Null, TurnMode::Steer, TurnReceipt::Queued),
            (Value::Null, TurnMode::FollowUp, TurnReceipt::Queued),
        ] {
            assert_eq!(receipt(data, mode), expected);
        }
    }

    #[test]
    fn streams_toolcall_start_and_populates_arguments_once() {
        let mut tr = PiRpcTranslator::new(SessionConfig::default());
        tr.translate_frame(&json!({ "type": "agent_start" }));
        tr.translate_frame(&json!({ "type": "turn_start" }));

        let started = tr.translate_frame(&json!({
            "type": "message_update",
            "assistantMessageEvent": {
                "type": "toolcall_start",
                "contentIndex": 0,
                "id": "call_read_1",
                "toolName": "read"
            }
        }));
        assert_eq!(started.len(), 1);
        assert!(matches!(
            &started[0],
            HarnessEvent::ItemStarted {
                item_id,
                kind: ItemKind::ToolCall { name, arguments, .. },
                ..
            } if item_id.as_str() == "call_read_1" && name == "read" && arguments.is_null()
        ));

        let ended = tr.translate_frame(&json!({
            "type": "message_update",
            "assistantMessageEvent": {
                "type": "toolcall_end",
                "contentIndex": 0,
                "toolCall": {
                    "id": "call_read_1",
                    "name": "read",
                    "arguments": { "path": "src/main.rs", "offset": 1, "limit": 20 }
                }
            }
        }));
        assert_eq!(ended.len(), 1);
        assert!(matches!(
            &ended[0],
            HarnessEvent::ItemDelta {
                item_id,
                delta: ItemDelta::ToolInput { arguments },
                ..
            } if item_id.as_str() == "call_read_1"
                && arguments == &json!({ "path": "src/main.rs", "offset": 1, "limit": 20 })
        ));

        // Execution start repeats the call id and args; must not emit duplicate events.
        let exec_start = tr.translate_frame(&json!({
            "type": "tool_execution_start",
            "toolCallId": "call_read_1",
            "toolName": "read",
            "args": { "path": "src/main.rs", "offset": 1, "limit": 20 }
        }));
        assert!(
            exec_start.is_empty(),
            "unexpected duplicate events: {exec_start:?}"
        );

        let exec_end = tr.translate_frame(&json!({
            "type": "tool_execution_end",
            "toolCallId": "call_read_1",
            "toolName": "read",
            "result": { "content": [{ "type": "text", "text": "fn main() {}" }] },
            "isError": false
        }));
        assert_eq!(exec_end.len(), 2);
        assert!(matches!(exec_end[0], HarnessEvent::ItemDelta { .. }));
        assert!(matches!(
            &exec_end[1],
            HarnessEvent::ItemFinished {
                item_id,
                status: ItemStatus::Completed,
                ..
            } if item_id.as_str() == "call_read_1"
        ));
    }
}
