use std::collections::HashMap;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::process::{Child, ChildStdin, ChildStdout};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde_json::{Value, json};
use tracing::{debug, warn};
use uuid::Uuid;

use crate::contract::{
    HarnessEvent, InteractionId, InteractionResponse, NoticeLevel, SessionConfigPatch, SessionId,
    SessionState, TurnId, TurnInput, TurnMode,
};
use crate::error::HarnessError;
use crate::provider::HarnessSession;
use crate::providers::claude::protocol::{
    ClaudeTranslator, PendingToolRequest, apply_settings_response, build_tool_response,
    build_user_message, control_error, control_request, control_success, parse_initialize,
    thinking_levels, translate_tool_request,
};
use crate::providers::process::{EventSink, shut_down};

const INITIALIZE_TIMEOUT: Duration = Duration::from_secs(60);
const CONTROL_TIMEOUT: Duration = Duration::from_secs(30);
const SETTINGS_TIMEOUT: Duration = Duration::from_secs(5);
const EXIT_GRACE: Duration = Duration::from_secs(3);

type Stdin = Arc<Mutex<Option<BufWriter<ChildStdin>>>>;
type PendingControl = Arc<Mutex<HashMap<String, mpsc::SyncSender<Value>>>>;
type PendingTools = Arc<Mutex<HashMap<InteractionId, PendingToolRequest>>>;

pub struct ClaudeSession {
    stdin: Stdin,
    session_id: SessionId,
    child: Mutex<Option<Child>>,
    pending_control: PendingControl,
    pending_tools: PendingTools,
    translator: Arc<Mutex<ClaudeTranslator>>,
    events_tx: EventSink,
    req_seq: AtomicU64,
    closed: Arc<AtomicBool>,
    reader_handle: Mutex<Option<JoinHandle<()>>>,
}

impl ClaudeSession {
    pub fn spawn(
        mut child: Child,
        session_id: SessionId,
        requested_mode: Option<&str>,
        events_tx: mpsc::Sender<HarnessEvent>,
    ) -> Result<Self, HarnessError> {
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| HarnessError::Protocol("claude stdin unavailable".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| HarnessError::Protocol("claude stdout unavailable".into()))?;

        let stdin: Stdin = Arc::new(Mutex::new(Some(BufWriter::new(stdin))));
        let pending_control: PendingControl = Arc::new(Mutex::new(HashMap::new()));
        let pending_tools: PendingTools = Arc::new(Mutex::new(HashMap::new()));
        let translator = Arc::new(Mutex::new(ClaudeTranslator::new(Default::default())));
        let closed = Arc::new(AtomicBool::new(false));
        let events_tx = EventSink::new(events_tx);

        let reader_handle = spawn_reader(
            stdout,
            Reader {
                stdin: Arc::clone(&stdin),
                pending_control: Arc::clone(&pending_control),
                pending_tools: Arc::clone(&pending_tools),
                translator: Arc::clone(&translator),
                closed: Arc::clone(&closed),
                events_tx: events_tx.clone(),
            },
        );

        let session = Self {
            stdin,
            session_id,
            child: Mutex::new(Some(child)),
            pending_control,
            pending_tools,
            translator,
            events_tx,
            req_seq: AtomicU64::new(1),
            closed,
            reader_handle: Mutex::new(Some(reader_handle)),
        };

        let init = session.call_control(json!({ "subtype": "initialize" }), INITIALIZE_TIMEOUT)?;
        let (mut config, commands) = parse_initialize(&init, requested_mode);
        // Only `get_settings` reports the effort level and the model an alias resolved to.
        match session.call_control(json!({ "subtype": "get_settings" }), SETTINGS_TIMEOUT) {
            Ok(settings) => apply_settings_response(&mut config, &settings),
            Err(err) => debug!(target: "minah.claude", "get_settings unavailable: {err}"),
        }
        {
            let mut translator = session.lock_translator()?;
            translator.config_mut().clone_from(&config);
            translator.set_commands(commands.clone());
        }

        let _ = session.events_tx.send(HarnessEvent::SessionReady {
            session_id: session.session_id.clone(),
            config,
            commands,
        });
        let _ = session.events_tx.send(HarnessEvent::SessionStateChanged {
            state: SessionState::Idle,
        });
        Ok(session)
    }

    fn lock_translator(&self) -> Result<std::sync::MutexGuard<'_, ClaudeTranslator>, HarnessError> {
        self.translator
            .lock()
            .map_err(|_| HarnessError::Protocol("claude translator mutex poisoned".into()))
    }

    fn write_frame(&self, frame: &Value) -> Result<(), HarnessError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(HarnessError::Closed);
        }
        write_json_line(&self.stdin, frame)
    }

    fn call_control(&self, request: Value, timeout: Duration) -> Result<Value, HarnessError> {
        let subtype = request
            .get("subtype")
            .and_then(Value::as_str)
            .unwrap_or("control")
            .to_owned();
        let request_id = format!("minah-{}", self.req_seq.fetch_add(1, Ordering::Relaxed));
        let (tx, rx) = mpsc::sync_channel(1);
        self.pending_control
            .lock()
            .map_err(|_| HarnessError::Protocol("pending control map poisoned".into()))?
            .insert(request_id.clone(), tx);

        let forget = || {
            if let Ok(mut map) = self.pending_control.lock() {
                map.remove(&request_id);
            }
        };
        if let Err(err) = self.write_frame(&control_request(&request_id, request)) {
            forget();
            return Err(err);
        }
        let response = match rx.recv_timeout(timeout) {
            Ok(v) => v,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                forget();
                return Err(HarnessError::Timeout(format!("claude {subtype}")));
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return Err(HarnessError::Closed),
        };

        if response.get("subtype").and_then(Value::as_str) == Some("error") {
            let message = response
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("control request failed");
            if response.get("error_code").and_then(Value::as_str) == Some("unsupported_request") {
                return Err(HarnessError::Unsupported(format!("{subtype}: {message}")));
            }
            return Err(HarnessError::Protocol(format!("{subtype}: {message}")));
        }
        Ok(response.get("response").cloned().unwrap_or(Value::Null))
    }

    fn emit_config_change(
        &self,
        model: Option<&str>,
        mode: Option<&str>,
        thinking_level: Option<&str>,
    ) -> Result<(), HarnessError> {
        if let Some(config) = self
            .lock_translator()?
            .apply_patch(model, mode, thinking_level)
        {
            let _ = self.events_tx.send(HarnessEvent::ConfigUpdated(config));
        }
        Ok(())
    }
}

impl HarnessSession for ClaudeSession {
    fn session_id(&self) -> &SessionId {
        &self.session_id
    }

    fn send_turn(&self, input: TurnInput) -> Result<TurnId, HarnessError> {
        if input.mode != TurnMode::Normal {
            return Err(HarnessError::Unsupported(
                "claude does not support mid-turn steer or follow-up inputs".into(),
            ));
        }
        let turn_id = TurnId::new(Uuid::new_v4().to_string());
        {
            let mut translator = self.lock_translator()?;
            if translator.current_turn_id().is_some() {
                return Err(HarnessError::InvalidArgument(
                    "a claude turn is already in flight".into(),
                ));
            }
            translator.begin_turn(turn_id.clone());
        }
        let _ = self.events_tx.send(HarnessEvent::TurnStarted {
            turn_id: turn_id.clone(),
        });
        let _ = self.events_tx.send(HarnessEvent::SessionStateChanged {
            state: SessionState::Running,
        });

        if let Err(err) = self.write_frame(&build_user_message(&input.blocks)) {
            for event in self.lock_translator()?.abort_turn(&err.to_string()) {
                let _ = self.events_tx.send(event);
            }
            return Err(err);
        }
        Ok(turn_id)
    }

    fn interrupt(&self) -> Result<(), HarnessError> {
        self.lock_translator()?.mark_interrupt_requested();
        self.call_control(json!({ "subtype": "interrupt" }), CONTROL_TIMEOUT)
            .map(|_| ())
    }

    fn respond_interaction(&self, resp: InteractionResponse) -> Result<(), HarnessError> {
        let pending = self
            .pending_tools
            .lock()
            .map_err(|_| HarnessError::Protocol("pending tools mutex poisoned".into()))?
            .remove(&resp.id)
            .ok_or_else(|| {
                HarnessError::InvalidArgument(format!(
                    "unknown pending interaction id: {}",
                    resp.id
                ))
            })?;
        let response = build_tool_response(&pending, &resp.answer)?;
        self.write_frame(&control_success(&pending.request_id, response))?;
        let _ = self
            .events_tx
            .send(HarnessEvent::InteractionResolved { id: resp.id });
        Ok(())
    }

    fn update_config(&self, patch: SessionConfigPatch) -> Result<(), HarnessError> {
        if !patch.options.is_empty() {
            return Err(HarnessError::Unsupported(
                "claude has no generic config options; use model, mode or thinking_level".into(),
            ));
        }
        if let Some(level) = patch.thinking_level.as_deref() {
            let known = thinking_levels(self.lock_translator()?.config());
            if !known.is_empty() && !known.iter().any(|k| k == level) {
                return Err(HarnessError::InvalidArgument(format!(
                    "unknown claude effort level '{level}' (expected one of {})",
                    known.join(", ")
                )));
            }
        }

        if let Some(mode) = patch.mode.as_deref() {
            self.call_control(
                json!({ "subtype": "set_permission_mode", "mode": mode }),
                CONTROL_TIMEOUT,
            )?;
            self.emit_config_change(None, Some(mode), None)?;
        }
        if let Some(model) = patch.model.as_deref() {
            self.call_control(
                json!({ "subtype": "set_model", "model": model }),
                CONTROL_TIMEOUT,
            )?;
            self.emit_config_change(Some(model), None, None)?;
        }
        if let Some(level) = patch.thinking_level.as_deref() {
            // Claude 2.1.x has no dedicated effort request; flag settings apply live.
            self.call_control(
                json!({ "subtype": "apply_flag_settings", "settings": { "effortLevel": level } }),
                CONTROL_TIMEOUT,
            )?;
            self.emit_config_change(None, None, Some(level))?;
        }
        Ok(())
    }

    fn send_extension(&self, namespace: &str, payload: Value) -> Result<Value, HarnessError> {
        if namespace != "claude.control" {
            return Err(HarnessError::Unsupported(format!(
                "unsupported claude extension namespace: {namespace}"
            )));
        }
        if payload.get("subtype").and_then(Value::as_str).is_none() {
            return Err(HarnessError::InvalidArgument(
                "claude.control payload requires a string 'subtype'".into(),
            ));
        }
        self.call_control(payload, CONTROL_TIMEOUT)
    }

    fn close(&self) -> Result<(), HarnessError> {
        self.close_within(EXIT_GRACE)
    }

    fn terminate(&self) -> Result<(), HarnessError> {
        self.close_within(Duration::ZERO)
    }
}

impl ClaudeSession {
    fn close_within(&self, exit_grace: Duration) -> Result<(), HarnessError> {
        if self.closed.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        // EOF on stdin lets Claude flush its transcript and exit on its own. A held lock means a
        // write is blocked on a Claude that stopped reading, which only killing it releases.
        let exit_grace = match self.stdin.try_lock() {
            Ok(mut stdin) => {
                stdin.take();
                exit_grace
            }
            Err(_) => Duration::ZERO,
        };
        if let Ok(mut guard) = self.child.lock()
            && let Some(mut child) = guard.take()
        {
            shut_down(&mut child, exit_grace);
        }
        if let Ok(mut guard) = self.reader_handle.lock()
            && let Some(handle) = guard.take()
        {
            let _ = handle.join();
        }
        let _ = self.events_tx.send(HarnessEvent::SessionStateChanged {
            state: SessionState::Closed,
        });
        Ok(())
    }
}

impl Drop for ClaudeSession {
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
    let writer = guard.as_mut().ok_or(HarnessError::Closed)?;
    let line = serde_json::to_string(frame)?;
    debug!(target: "minah.claude.wire", "-> {line}");
    writer.write_all(line.as_bytes())?;
    writer.write_all(b"\n")?;
    writer.flush()?;
    Ok(())
}

struct Reader {
    stdin: Stdin,
    pending_control: PendingControl,
    pending_tools: PendingTools,
    translator: Arc<Mutex<ClaudeTranslator>>,
    closed: Arc<AtomicBool>,
    events_tx: EventSink,
}

impl Reader {
    fn send(&self, events: Vec<HarnessEvent>) -> bool {
        events.into_iter().all(|e| self.events_tx.send(e).is_ok())
    }

    fn on_frame(&self, frame: Value) -> bool {
        match frame.get("type").and_then(Value::as_str) {
            Some("control_response") => {
                let response = frame.get("response").cloned().unwrap_or(Value::Null);
                if let Some(id) = response.get("request_id").and_then(Value::as_str)
                    && let Ok(mut map) = self.pending_control.lock()
                    && let Some(tx) = map.remove(id)
                {
                    let _ = tx.send(response);
                }
                true
            }
            Some("control_request") => self.on_control_request(&frame),
            Some("control_cancel_request") => {
                let Some(id) = frame.get("request_id").and_then(Value::as_str) else {
                    return true;
                };
                let id = InteractionId::new(id);
                let removed = self
                    .pending_tools
                    .lock()
                    .ok()
                    .and_then(|mut map| map.remove(&id))
                    .is_some();
                !removed || self.send(vec![HarnessEvent::InteractionResolved { id }])
            }
            _ => {
                let events = match self.translator.lock() {
                    Ok(mut tr) => tr.translate(&frame),
                    Err(_) => Vec::new(),
                };
                self.send(events)
            }
        }
    }

    fn on_control_request(&self, frame: &Value) -> bool {
        let request_id = frame
            .get("request_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let request = frame.get("request").cloned().unwrap_or(Value::Null);
        let subtype = request.get("subtype").and_then(Value::as_str).unwrap_or("");
        if subtype != "can_use_tool" {
            // Answer at once so Claude never waits on a request this client cannot serve.
            let _ = write_json_line(
                &self.stdin,
                &control_error(
                    request_id,
                    &format!("unsupported control request: {subtype}"),
                ),
            );
            return true;
        }
        let pending = PendingToolRequest::from_request(request_id, &request);
        let turn_id = self
            .translator
            .lock()
            .ok()
            .and_then(|tr| tr.current_turn_id());
        let interaction = translate_tool_request(&pending, &request, turn_id);
        if let Ok(mut map) = self.pending_tools.lock() {
            map.insert(interaction.id.clone(), pending);
        }
        self.send(vec![HarnessEvent::InteractionRequested(interaction)])
    }
}

fn spawn_reader(stdout: ChildStdout, reader: Reader) -> JoinHandle<()> {
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else {
                break;
            };
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            debug!(target: "minah.claude.wire", "<- {trimmed}");
            let frame: Value = match serde_json::from_str(trimmed) {
                Ok(v) => v,
                Err(err) => {
                    warn!(target: "minah.claude.wire", "ignoring non-json stdout line: {err}");
                    continue;
                }
            };
            if !reader.on_frame(frame) {
                return;
            }
        }

        if let Ok(mut map) = reader.pending_control.lock() {
            map.clear();
        }
        if reader.closed.load(Ordering::Acquire) {
            return;
        }
        let mut events = match reader.translator.lock() {
            Ok(mut tr) => tr.abort_turn("claude process exited unexpectedly"),
            Err(_) => Vec::new(),
        };
        if events.is_empty() {
            events.push(HarnessEvent::Notice {
                level: NoticeLevel::Error,
                message: "claude process exited unexpectedly".into(),
            });
        }
        events.push(HarnessEvent::SessionStateChanged {
            state: SessionState::Error,
        });
        reader.send(events);
        reader.events_tx.close();
    })
}
