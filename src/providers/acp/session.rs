use std::collections::HashMap;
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
    HarnessEvent, InteractionId, InteractionOption, InteractionResponse, NoticeLevel,
    SessionConfigPatch, SessionId, SessionSpec, SessionState, TurnId, TurnInput, TurnMode,
    TurnReceipt,
};
use crate::error::HarnessError;
use crate::provider::HarnessSession;
use crate::providers::acp::capabilities_from_initialize;
use crate::providers::acp::protocol::{
    AcpTranslator, build_acp_elicitation_response, build_acp_mcp_servers,
    build_acp_permission_response, build_acp_prompt_blocks, parse_acp_session_response,
};
use crate::providers::interaction::take_reply;
use crate::providers::process::{EventSink, refuse_writes, terminate_process_group};

const DEFAULT_ACP_TIMEOUT: Duration = Duration::from_secs(30);
const CLOSE_NOTICE_TIMEOUT: Duration = Duration::from_millis(250);

enum PendingInteraction {
    Permission {
        jsonrpc_id: Value,
        options: Vec<InteractionOption>,
    },
    Elicitation {
        jsonrpc_id: Value,
    },
}

struct InFlightPrompt {
    jsonrpc_id: u64,
    turn_id: TurnId,
}

pub struct AcpSession {
    stdin: Arc<Mutex<Option<BufWriter<ChildStdin>>>>,
    session_id: SessionId,
    child: Mutex<Option<Child>>,
    pending_rpc: Arc<Mutex<HashMap<u64, mpsc::SyncSender<Value>>>>,
    pending_interactions: Arc<Mutex<HashMap<InteractionId, PendingInteraction>>>,
    in_flight_prompt: Arc<Mutex<Option<InFlightPrompt>>>,
    translator: Arc<Mutex<AcpTranslator>>,
    events_tx: EventSink,
    req_seq: AtomicU64,
    closed: Arc<AtomicBool>,
    reader_handle: Mutex<Option<JoinHandle<()>>>,
}

impl AcpSession {
    pub fn spawn(
        mut child: Child,
        spec: &SessionSpec,
        events_tx: mpsc::Sender<HarnessEvent>,
    ) -> Result<Self, HarnessError> {
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| HarnessError::Protocol("acp child stdin unavailable".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| HarnessError::Protocol("acp child stdout unavailable".into()))?;

        let stdin_shared = Arc::new(Mutex::new(Some(BufWriter::new(stdin))));
        let pending_rpc: Arc<Mutex<HashMap<u64, mpsc::SyncSender<Value>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let pending_interactions: Arc<Mutex<HashMap<InteractionId, PendingInteraction>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let in_flight_prompt: Arc<Mutex<Option<InFlightPrompt>>> = Arc::new(Mutex::new(None));
        let translator = Arc::new(Mutex::new(AcpTranslator::new(Default::default())));
        let closed = Arc::new(AtomicBool::new(false));
        let events_tx = EventSink::new(events_tx);
        let suppressing_history_replay = Arc::new(AtomicBool::new(
            spec.resume.is_some() || spec.fork_from.is_some(),
        ));

        let reader_handle = spawn_reader(
            stdout,
            ReaderState {
                stdin: Arc::clone(&stdin_shared),
                pending_rpc: Arc::clone(&pending_rpc),
                pending_interactions: Arc::clone(&pending_interactions),
                in_flight_prompt: Arc::clone(&in_flight_prompt),
                translator: Arc::clone(&translator),
                suppressing_history_replay: Arc::clone(&suppressing_history_replay),
                closed: Arc::clone(&closed),
                events_tx: events_tx.clone(),
            },
        );

        let mut session = Self {
            stdin: stdin_shared,
            session_id: SessionId::new(""),
            child: Mutex::new(Some(child)),
            pending_rpc,
            pending_interactions,
            in_flight_prompt,
            translator,
            events_tx,
            req_seq: AtomicU64::new(1),
            closed,
            reader_handle: Mutex::new(Some(reader_handle)),
        };

        let init_result = session.call_rpc(
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientCapabilities": {
                    "elicitation": {
                        "form": {}
                    }
                },
                "clientInfo": {
                    "name": "minah",
                    "version": env!("CARGO_PKG_VERSION"),
                }
            }),
        )?;

        let mut params = json!({
            "cwd": spec.cwd.to_string_lossy(),
            "mcpServers": build_acp_mcp_servers(&spec.mcp_servers),
        });
        let method = if let Some(fork) = &spec.fork_from {
            spec.validate_fork_support(&capabilities_from_initialize(&init_result, false))?;
            params["sessionId"] = json!(fork.session_id);
            "session/fork"
        } else if let Some(resume_id) = &spec.resume {
            params["sessionId"] = json!(resume_id);
            "session/load"
        } else {
            "session/new"
        };
        let session_result = session.call_rpc(method, params)?;
        // Load or fork may send historical session/update frames before the response.
        suppressing_history_replay.store(false, Ordering::Release);
        if let Some(fork) = &spec.fork_from {
            fork.validate_result(session_result.get("sessionId").and_then(Value::as_str))?;
        }

        let (mut session_id, config, commands) = parse_acp_session_response(&session_result);
        if let Some(resume_id) = &spec.resume
            && session_result.get("sessionId").is_none()
        {
            session_id = resume_id.clone();
        }
        session.session_id = session_id.clone();
        let context_usage = match session.translator.lock() {
            Ok(mut tr) => {
                tr.update_config_snapshot(config.clone());
                tr.context_usage_event()
            }
            Err(_) => None,
        };

        let _ = session.events_tx.send(HarnessEvent::SessionReady {
            session_id,
            config: config.clone(),
            commands,
        });
        let _ = session.events_tx.send(HarnessEvent::SessionStateChanged {
            state: SessionState::Idle,
        });
        if let Some(event) = context_usage {
            let _ = session.events_tx.send(event);
        }

        let patch = SessionConfigPatch {
            model: spec
                .model
                .clone()
                .filter(|m| config.model.as_deref() != Some(m.as_str())),
            mode: spec
                .mode
                .clone()
                .filter(|m| config.mode.as_deref() != Some(m.as_str())),
            thinking_level: None,
            options: Default::default(),
        };
        if patch.model.is_some() || patch.mode.is_some() {
            session.update_config(patch)?;
        }

        Ok(session)
    }

    fn next_id(&self) -> u64 {
        self.req_seq.fetch_add(1, Ordering::Relaxed)
    }

    fn write_frame(&self, frame: &Value) -> Result<(), HarnessError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(HarnessError::Closed);
        }
        write_json_line(&self.stdin, frame)
    }

    fn call_rpc(&self, method: &str, params: Value) -> Result<Value, HarnessError> {
        let id = self.next_id();
        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });

        let (tx, rx) = mpsc::sync_channel(1);
        {
            let mut map = self
                .pending_rpc
                .lock()
                .map_err(|_| HarnessError::Protocol("pending rpc map poisoned".into()))?;
            map.insert(id, tx);
        }

        if let Err(err) = self.write_frame(&req) {
            if let Ok(mut map) = self.pending_rpc.lock() {
                map.remove(&id);
            }
            return Err(err);
        }

        let resp = match rx.recv_timeout(DEFAULT_ACP_TIMEOUT) {
            Ok(v) => v,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if let Ok(mut map) = self.pending_rpc.lock() {
                    map.remove(&id);
                }
                return Err(HarnessError::Timeout(format!("acp {method}")));
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return Err(HarnessError::Closed),
        };

        if let Some(error) = resp.get("error") {
            let code = error.get("code").and_then(Value::as_i64).unwrap_or(-1);
            let msg = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("json-rpc error");
            if code == -32601 {
                return Err(HarnessError::Unsupported(format!("{method}: {msg}")));
            }
            return Err(HarnessError::Protocol(format!("{method} ({code}): {msg}")));
        }

        Ok(resp.get("result").cloned().unwrap_or(Value::Null))
    }

    fn send_notification(&self, method: &str, params: Value) -> Result<(), HarnessError> {
        let frame = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        self.write_frame(&frame)
    }
}

impl HarnessSession for AcpSession {
    fn session_id(&self) -> &SessionId {
        &self.session_id
    }

    fn send_turn(&self, input: TurnInput) -> Result<TurnReceipt, HarnessError> {
        if input.mode != TurnMode::Normal {
            return Err(HarnessError::Unsupported(
                "acp does not support mid-turn steer or follow-up inputs".into(),
            ));
        }

        let turn_id = TurnId::new(Uuid::new_v4().to_string());
        let req_id = self.next_id();
        let prompt = build_acp_prompt_blocks(&input.blocks);

        {
            let mut slot = self
                .in_flight_prompt
                .lock()
                .map_err(|_| HarnessError::Protocol("in_flight_prompt mutex poisoned".into()))?;
            if slot.is_some() {
                return Err(HarnessError::InvalidArgument(
                    "an acp turn is already in flight".into(),
                ));
            }
            *slot = Some(InFlightPrompt {
                jsonrpc_id: req_id,
                turn_id: turn_id.clone(),
            });
        }

        if let Ok(mut tr) = self.translator.lock() {
            tr.begin_turn(turn_id.clone());
        }
        let _ = self.events_tx.send(HarnessEvent::SessionStateChanged {
            state: SessionState::Running,
        });
        let _ = self.events_tx.send(HarnessEvent::TurnStarted {
            turn_id: turn_id.clone(),
        });

        let frame = json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "method": "session/prompt",
            "params": {
                "sessionId": self.session_id.as_str(),
                "prompt": prompt,
            }
        });

        if let Err(err) = self.write_frame(&frame) {
            if let Ok(mut slot) = self.in_flight_prompt.lock() {
                *slot = None;
            }
            if let Ok(mut tr) = self.translator.lock() {
                for event in tr.abort_turn(&err.to_string()) {
                    let _ = self.events_tx.send(event);
                }
            }
            return Err(err);
        }

        Ok(TurnReceipt::Started { turn_id })
    }

    fn interrupt(&self) -> Result<(), HarnessError> {
        self.send_notification(
            "session/cancel",
            json!({
                "sessionId": self.session_id.as_str(),
            }),
        )
    }

    fn respond_interaction(&self, resp: InteractionResponse) -> Result<(), HarnessError> {
        let frame = take_reply(
            &self.pending_interactions,
            &resp.id,
            |pending| match pending {
                PendingInteraction::Permission {
                    jsonrpc_id,
                    options,
                } => build_acp_permission_response(jsonrpc_id, &resp, options),
                PendingInteraction::Elicitation { jsonrpc_id } => {
                    build_acp_elicitation_response(jsonrpc_id, &resp)
                }
            },
        )?;
        self.write_frame(&frame)?;
        let _ = self
            .events_tx
            .send(HarnessEvent::InteractionResolved { id: resp.id });
        Ok(())
    }

    fn update_config(&self, patch: SessionConfigPatch) -> Result<(), HarnessError> {
        if let Some(mode) = patch.mode {
            let _ = self.call_rpc(
                "session/set_mode",
                json!({
                    "sessionId": self.session_id.as_str(),
                    "modeId": mode,
                }),
            )?;
            if let Ok(mut tr) = self.translator.lock() {
                let mut cfg = tr.current_config();
                if cfg.mode.as_deref() != Some(mode.as_str()) {
                    cfg.mode = Some(mode);
                    tr.update_config_snapshot(cfg.clone());
                    let _ = self.events_tx.send(HarnessEvent::ConfigUpdated(cfg));
                }
            }
        }

        if let Some(model) = patch.model {
            let res = self.call_rpc(
                "session/set_config_option",
                json!({
                    "sessionId": self.session_id.as_str(),
                    "configId": "model",
                    "value": model,
                }),
            );
            if let Err(HarnessError::Unsupported(_)) = res {
                let _ = self.call_rpc(
                    "session/set_model",
                    json!({
                        "sessionId": self.session_id.as_str(),
                        "modelId": model,
                    }),
                )?;
            } else {
                let _ = res?;
            }
            if let Ok(mut tr) = self.translator.lock() {
                let mut cfg = tr.current_config();
                cfg.model = Some(model);
                tr.update_config_snapshot(cfg.clone());
                let _ = self.events_tx.send(HarnessEvent::ConfigUpdated(cfg));
            }
        }

        for (config_id, value) in patch.options {
            let _ = self.call_rpc(
                "session/set_config_option",
                json!({
                    "sessionId": self.session_id.as_str(),
                    "configId": config_id,
                    "value": value,
                }),
            )?;
        }

        if patch.thinking_level.is_some() {
            return Err(HarnessError::Unsupported(
                "acp does not expose a generic thinking_level setting; select a model or config option instead".into(),
            ));
        }

        Ok(())
    }

    fn send_extension(&self, namespace: &str, payload: Value) -> Result<Value, HarnessError> {
        if namespace == "acp.rpc" {
            let method = payload
                .get("method")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    HarnessError::InvalidArgument(
                        "acp.rpc payload requires a string 'method'".into(),
                    )
                })?;
            let params = payload.get("params").cloned().unwrap_or_else(|| json!({}));
            return self.call_rpc(method, params);
        }
        Err(HarnessError::Unsupported(format!(
            "unsupported acp extension namespace: {namespace}"
        )))
    }

    fn close(&self) -> Result<(), HarnessError> {
        self.end(true)
    }

    fn terminate(&self) -> Result<(), HarnessError> {
        self.end(false)
    }
}

impl AcpSession {
    /// Writes `session/close` from a thread of its own: an agent that stopped reading would block
    /// the write until it is killed.
    fn announce_close(&self) {
        let stdin = Arc::clone(&self.stdin);
        let frame = json!({
            "jsonrpc": "2.0",
            "method": "session/close",
            "params": { "sessionId": self.session_id.as_str() }
        });
        let (tx, rx) = mpsc::sync_channel(1);
        thread::spawn(move || {
            let _ = write_json_line(&stdin, &frame);
            let _ = tx.send(());
        });
        let _ = rx.recv_timeout(CLOSE_NOTICE_TIMEOUT);
    }

    fn end(&self, announce: bool) -> Result<(), HarnessError> {
        if self.closed.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        if announce && !self.session_id.as_str().is_empty() {
            self.announce_close();
        }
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

impl Drop for AcpSession {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

fn write_json_line(
    stdin: &Mutex<Option<BufWriter<ChildStdin>>>,
    frame: &Value,
) -> Result<(), HarnessError> {
    let mut guard = stdin
        .lock()
        .map_err(|_| HarnessError::Protocol("stdin mutex poisoned".into()))?;
    let Some(writer) = guard.as_mut() else {
        return Err(HarnessError::Closed);
    };
    let line = serde_json::to_string(frame)?;
    trace!(target: "minah.acp.rpc", "-> {line}");
    writer.write_all(line.as_bytes())?;
    writer.write_all(b"\n")?;
    writer.flush()?;
    Ok(())
}

struct ReaderState {
    stdin: Arc<Mutex<Option<BufWriter<ChildStdin>>>>,
    pending_rpc: Arc<Mutex<HashMap<u64, mpsc::SyncSender<Value>>>>,
    pending_interactions: Arc<Mutex<HashMap<InteractionId, PendingInteraction>>>,
    in_flight_prompt: Arc<Mutex<Option<InFlightPrompt>>>,
    translator: Arc<Mutex<AcpTranslator>>,
    suppressing_history_replay: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
    events_tx: EventSink,
}

fn spawn_reader(stdout: ChildStdout, state: ReaderState) -> JoinHandle<()> {
    let ReaderState {
        stdin,
        pending_rpc,
        pending_interactions,
        in_flight_prompt,
        translator,
        suppressing_history_replay,
        closed,
        events_tx,
    } = state;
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
            trace!(target: "minah.acp.rpc", "<- {trimmed}");
            let frame: Value = match serde_json::from_str(trimmed) {
                Ok(v) => v,
                Err(err) => {
                    warn!(target: "minah.acp.rpc", "ignoring non-json stdout line: {err}");
                    continue;
                }
            };

            let has_method = frame.get("method").and_then(Value::as_str).is_some();
            let has_id = frame.get("id").is_some();

            if has_method && has_id {
                // Server-to-client JSON-RPC request.
                let method = frame.get("method").and_then(Value::as_str).unwrap_or("");
                let jsonrpc_id = frame.get("id").cloned().unwrap_or(Value::Null);
                let params = frame.get("params").cloned().unwrap_or(Value::Null);

                if method == "session/request_permission" {
                    let interaction_id = InteractionId::new(Uuid::new_v4().to_string());
                    let request = if let Ok(tr) = translator.lock() {
                        tr.translate_permission_request(interaction_id.clone(), &params)
                    } else {
                        continue;
                    };
                    let options = match &request.kind {
                        crate::contract::InteractionKind::Permission { options, .. } => {
                            options.clone()
                        }
                        _ => Vec::new(),
                    };
                    if let Ok(mut map) = pending_interactions.lock() {
                        map.insert(
                            interaction_id,
                            PendingInteraction::Permission {
                                jsonrpc_id,
                                options,
                            },
                        );
                    }
                    if events_tx
                        .send(HarnessEvent::InteractionRequested(request))
                        .is_err()
                    {
                        return;
                    }
                } else if method == "elicitation/create" {
                    let interaction_id = InteractionId::new(Uuid::new_v4().to_string());
                    let request = if let Ok(tr) = translator.lock() {
                        tr.translate_elicitation_request(interaction_id.clone(), &params)
                    } else {
                        continue;
                    };
                    if let Ok(mut map) = pending_interactions.lock() {
                        map.insert(
                            interaction_id,
                            PendingInteraction::Elicitation { jsonrpc_id },
                        );
                    }
                    if events_tx
                        .send(HarnessEvent::InteractionRequested(request))
                        .is_err()
                    {
                        return;
                    }
                } else {
                    // Reject unsupported client methods immediately so the ACP server never stalls.
                    let reply = json!({
                        "jsonrpc": "2.0",
                        "id": jsonrpc_id,
                        "error": {
                            "code": -32601,
                            "message": format!("unsupported client method: {method}"),
                        }
                    });
                    let _ = write_json_line(&stdin, &reply);
                }
                continue;
            }

            if has_method && !has_id {
                // Server-to-client notification.
                let method = frame.get("method").and_then(Value::as_str).unwrap_or("");
                let params = frame.get("params").cloned().unwrap_or(Value::Null);
                if suppressing_history_replay.load(Ordering::Acquire)
                    && is_history_replay_notification(method, &params)
                {
                    // Preserve context usage from replay and announce it after `SessionReady`.
                    if let Some(update) = params.get("update")
                        && update.get("sessionUpdate").and_then(Value::as_str)
                            == Some("usage_update")
                        && let Ok(mut tr) = translator.lock()
                    {
                        tr.observe_usage_update(update);
                    }
                    continue;
                }
                let events = if let Ok(mut tr) = translator.lock() {
                    tr.translate_notification(method, &params)
                } else {
                    Vec::new()
                };
                for evt in events {
                    if events_tx.send(evt).is_err() {
                        return;
                    }
                }
                continue;
            }

            if !has_method && has_id {
                // Response to a client JSON-RPC request.
                let Some(id_num) = frame.get("id").and_then(Value::as_u64) else {
                    continue;
                };

                // Check if this completes an asynchronous `session/prompt` turn.
                let completed_turn = if let Ok(mut slot) = in_flight_prompt.lock() {
                    if slot.as_ref().is_some_and(|p| p.jsonrpc_id == id_num) {
                        slot.take().map(|p| p.turn_id)
                    } else {
                        None
                    }
                } else {
                    None
                };

                if let Some(turn_id) = completed_turn {
                    let result_or_err = if let Some(err) = frame.get("error") {
                        let msg = err
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("session/prompt failed");
                        let _ = events_tx.send(HarnessEvent::Notice {
                            level: NoticeLevel::Error,
                            message: msg.to_owned(),
                        });
                        Err(msg)
                    } else {
                        Ok(frame.get("result").unwrap_or(&Value::Null))
                    };
                    let events = if let Ok(mut tr) = translator.lock() {
                        tr.finish_turn(turn_id, result_or_err)
                    } else {
                        Vec::new()
                    };
                    for evt in events {
                        if events_tx.send(evt).is_err() {
                            return;
                        }
                    }
                    let _ = events_tx.send(HarnessEvent::SessionStateChanged {
                        state: SessionState::Idle,
                    });
                    continue;
                }

                if let Ok(mut map) = pending_rpc.lock()
                    && let Some(tx) = map.remove(&id_num)
                {
                    let _ = tx.send(frame);
                }
            }
        }

        refuse_writes(&stdin);
        if !closed.load(Ordering::Acquire) {
            const CRASHED: &str = "acp agent exited unexpectedly";
            if let Ok(mut slot) = in_flight_prompt.lock() {
                *slot = None;
            }
            if let Ok(mut map) = pending_interactions.lock() {
                map.clear();
            }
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
        if let Ok(mut map) = pending_rpc.lock() {
            map.clear();
        }
    })
}

fn is_history_replay_notification(method: &str, params: &Value) -> bool {
    if method != "session/update" {
        return false;
    }
    matches!(
        params
            .get("update")
            .and_then(|u| u.get("sessionUpdate"))
            .and_then(Value::as_str),
        Some(
            "user_message_chunk"
                | "agent_message_chunk"
                | "agent_thought_chunk"
                | "tool_call"
                | "tool_call_update"
                | "plan"
                | "usage_update"
        )
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suppresses_only_conversation_replay_updates_during_load_or_fork() {
        let replay = json!({
            "update": { "sessionUpdate": "agent_message_chunk", "content": { "text": "old" } }
        });
        assert!(is_history_replay_notification("session/update", &replay));

        let tool_replay = json!({
            "update": { "sessionUpdate": "tool_call", "toolCallId": "call_1" }
        });
        assert!(is_history_replay_notification(
            "session/update",
            &tool_replay
        ));

        let commands = json!({
            "update": { "sessionUpdate": "available_commands_update", "availableCommands": [] }
        });
        assert!(!is_history_replay_notification("session/update", &commands));

        let config = json!({
            "update": { "sessionUpdate": "config_option_update", "configOptions": [] }
        });
        assert!(!is_history_replay_notification("session/update", &config));
    }
}
