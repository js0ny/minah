use std::collections::HashMap;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::process::{Child, ChildStdin, ChildStdout};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde_json::{Value, json};
use tracing::{trace, warn};

use crate::contract::{
    HarnessEvent, InteractionId, InteractionResponse, NoticeLevel, SessionConfig,
    SessionConfigPatch, SessionId, SessionState, TurnId, TurnInput, TurnMode, TurnReceipt,
};
use crate::error::HarnessError;
use crate::provider::HarnessSession;
use crate::providers::codex::protocol::{
    CodexTranslator, Incoming, METHOD_NOT_FOUND, PLAN_MODE, PendingServerRequest,
    ServerRequestOutcome, Skill, build_server_response, build_user_input, classify, interaction_id,
    rpc_error, rpc_error_message, rpc_notification, rpc_request, rpc_result, thinking_levels,
    translate_server_request,
};
use crate::providers::commands::{advertise_compact, parse_compact_command};
use crate::providers::interaction::take_reply;
use crate::providers::process::{EventSink, refuse_writes, shut_down};

pub const INITIALIZE_TIMEOUT: Duration = Duration::from_secs(60);
pub const RPC_TIMEOUT: Duration = Duration::from_secs(30);
const EXIT_GRACE: Duration = Duration::from_secs(3);
const TURN_START: &str = "turn/start";
const USAGE_UPDATED: &str = "thread/tokenUsage/updated";

type Stdin = Arc<Mutex<Option<BufWriter<ChildStdin>>>>;
type PendingRpc = Arc<Mutex<HashMap<u64, PendingCall>>>;
type PendingRequests = Arc<Mutex<HashMap<InteractionId, PendingServerRequest>>>;
type Translator = Arc<Mutex<ThreadSlot>>;

struct PendingCall {
    starts_turn: bool,
    reply: mpsc::SyncSender<Result<Value, Value>>,
}

#[derive(Default)]
struct ThreadSlot {
    translator: Option<CodexTranslator>,
    /// Resume and fork can report usage before a translator is attached.
    early_usage: Option<Value>,
}

/// A JSON-RPC connection to one `codex app-server` process.
pub struct Connection {
    stdin: Stdin,
    child: Mutex<Option<Child>>,
    pending_rpc: PendingRpc,
    pending_requests: PendingRequests,
    translator: Translator,
    events_tx: EventSink,
    next_id: AtomicU64,
    closed: Arc<AtomicBool>,
    reader_handle: Mutex<Option<JoinHandle<()>>>,
}

impl Connection {
    pub fn spawn(
        mut child: Child,
        events_tx: mpsc::Sender<HarnessEvent>,
    ) -> Result<Self, HarnessError> {
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| HarnessError::Protocol("codex stdin unavailable".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| HarnessError::Protocol("codex stdout unavailable".into()))?;
        let stdin: Stdin = Arc::new(Mutex::new(Some(BufWriter::new(stdin))));
        let pending_rpc: PendingRpc = Arc::new(Mutex::new(HashMap::new()));
        let pending_requests: PendingRequests = Arc::new(Mutex::new(HashMap::new()));
        let translator: Translator = Arc::new(Mutex::new(ThreadSlot::default()));
        let closed = Arc::new(AtomicBool::new(false));
        let events_tx = EventSink::new(events_tx);
        let reader_handle = spawn_reader(
            stdout,
            Reader {
                stdin: Arc::clone(&stdin),
                pending_rpc: Arc::clone(&pending_rpc),
                pending_requests: Arc::clone(&pending_requests),
                translator: Arc::clone(&translator),
                closed: Arc::clone(&closed),
                events_tx: events_tx.clone(),
            },
        );
        Ok(Self {
            stdin,
            child: Mutex::new(Some(child)),
            pending_rpc,
            pending_requests,
            translator,
            events_tx,
            next_id: AtomicU64::new(1),
            closed,
            reader_handle: Mutex::new(Some(reader_handle)),
        })
    }

    pub fn initialize(&self) -> Result<Value, HarnessError> {
        let result = self.call(
            "initialize",
            crate::providers::codex::protocol::initialize_params(env!("CARGO_PKG_VERSION")),
            INITIALIZE_TIMEOUT,
        )?;
        self.write_frame(&rpc_notification("initialized"))?;
        Ok(result)
    }

    pub fn call(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, HarnessError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::sync_channel(1);
        let call = PendingCall {
            starts_turn: method == TURN_START,
            reply: tx,
        };
        lock(&self.pending_rpc)?.insert(id, call);
        let forget = || {
            if let Ok(mut map) = self.pending_rpc.lock() {
                map.remove(&id);
            }
        };
        if let Err(err) = self.write_frame(&rpc_request(id, method, params)) {
            forget();
            return Err(err);
        }
        match rx.recv_timeout(timeout) {
            Ok(Ok(result)) => Ok(result),
            Ok(Err(error)) => Err(HarnessError::Protocol(format!(
                "{method}: {}",
                rpc_error_message(&error)
            ))),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                forget();
                Err(HarnessError::Timeout(format!("codex {method}")))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(HarnessError::Closed),
        }
    }

    /// Follows `nextCursor` until the listing is exhausted.
    pub fn call_paged(
        &self,
        method: &str,
        params: Value,
        max_pages: usize,
    ) -> Result<Vec<Value>, HarnessError> {
        let mut pages = Vec::new();
        let mut params = params;
        for _ in 0..max_pages {
            let page = self.call(method, params.clone(), RPC_TIMEOUT)?;
            let next = page
                .get("nextCursor")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            pages.push(page);
            match next {
                Some(cursor) => params["cursor"] = json!(cursor),
                None => break,
            }
        }
        Ok(pages)
    }

    fn write_frame(&self, frame: &Value) -> Result<(), HarnessError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(HarnessError::Closed);
        }
        write_json_line(&self.stdin, frame)
    }

    /// Attaches the thread's translator and replays token usage that arrived before it.
    pub fn attach_thread(&self, mut translator: CodexTranslator) -> Result<(), HarnessError> {
        let mut slot = lock(&self.translator)?;
        if let Some(params) = slot.early_usage.take() {
            self.emit(translator.translate(USAGE_UPDATED, &params));
        }
        slot.translator = Some(translator);
        Ok(())
    }

    fn with_translator<R>(
        &self,
        f: impl FnOnce(&mut CodexTranslator) -> R,
    ) -> Result<R, HarnessError> {
        let mut guard = lock(&self.translator)?;
        let tr = guard
            .translator
            .as_mut()
            .ok_or_else(|| HarnessError::Protocol("codex thread not attached".into()))?;
        Ok(f(tr))
    }

    fn emit(&self, events: Vec<HarnessEvent>) {
        for event in events {
            let _ = self.events_tx.send(event);
        }
    }

    pub fn shutdown(&self, exit_grace: Duration) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        // EOF on stdin is the app-server's cue to exit. A held lock means a write is blocked on a
        // server that stopped reading, which only killing it releases.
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
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.shutdown(EXIT_GRACE);
    }
}

fn lock<T>(m: &Mutex<T>) -> Result<MutexGuard<'_, T>, HarnessError> {
    m.lock()
        .map_err(|_| HarnessError::Protocol("codex mutex poisoned".into()))
}

/// Per-turn overrides; Codex applies them on the next `turn/start`.
#[derive(Debug, Clone, Default)]
struct TurnSettings {
    model: Option<String>,
    effort: Option<String>,
    /// Set only once the user picks a profile, so Codex config otherwise stays in charge.
    profile: Option<String>,
    plan: bool,
    plan_on_server: bool,
}

pub struct CodexSession {
    conn: Connection,
    session_id: SessionId,
    thread_id: String,
    config: Mutex<SessionConfig>,
    settings: Mutex<TurnSettings>,
    skills: Vec<Skill>,
    /// Serialises normal turn and manual compaction starts.
    starting: Mutex<()>,
}

pub struct SessionParts {
    pub conn: Connection,
    pub thread_id: String,
    pub config: SessionConfig,
    pub skills: Vec<Skill>,
    pub requested_profile: Option<String>,
}

impl CodexSession {
    pub fn new(parts: SessionParts) -> Result<Self, HarnessError> {
        let mode = parts.config.mode.clone();
        let settings = TurnSettings {
            model: parts.config.model.clone(),
            effort: parts.config.thinking_level.clone(),
            profile: parts.requested_profile,
            plan: mode.as_deref() == Some(PLAN_MODE),
            plan_on_server: false,
        };
        let mut commands = parts.skills.iter().map(Skill::command).collect();
        advertise_compact(&mut commands);
        let session = Self {
            session_id: SessionId::new(parts.thread_id.clone()),
            thread_id: parts.thread_id,
            config: Mutex::new(parts.config.clone()),
            settings: Mutex::new(settings),
            skills: parts.skills,
            starting: Mutex::new(()),
            conn: parts.conn,
        };
        session.conn.emit(vec![
            HarnessEvent::SessionReady {
                session_id: session.session_id.clone(),
                config: parts.config,
                commands,
            },
            HarnessEvent::SessionStateChanged {
                state: SessionState::Idle,
            },
        ]);
        // After `SessionReady`, so a replayed context update reaches clients that know the session.
        session
            .conn
            .attach_thread(CodexTranslator::new(session.thread_id.clone()))?;
        Ok(session)
    }

    fn turn_start_params(&self, input: Vec<Value>) -> Result<Value, HarnessError> {
        let mut settings = lock(&self.settings)?;
        let mut params = json!({ "threadId": self.thread_id, "input": input });
        if let Some(model) = &settings.model {
            params["model"] = json!(model);
        }
        if let Some(effort) = &settings.effort {
            params["effort"] = json!(effort);
        }
        if let Some(profile) = &settings.profile {
            params["permissions"] = json!(profile);
        }
        // Collaboration mode sticks to the thread, so it is sent on entering and leaving Plan.
        if settings.plan || settings.plan_on_server {
            let mode = if settings.plan { PLAN_MODE } else { "default" };
            params["collaborationMode"] = json!({
                "mode": mode,
                "settings": {
                    "model": settings.model,
                    "reasoning_effort": settings.effort,
                },
            });
            settings.plan_on_server = settings.plan;
        }
        Ok(params)
    }

    fn start_turn(&self, input: Vec<Value>) -> Result<TurnReceipt, HarnessError> {
        let _guard = lock(&self.starting)?;
        if self.conn.with_translator(|tr| tr.is_busy())? {
            return Err(HarnessError::InvalidArgument(
                "a codex turn is already in flight; steer it instead".into(),
            ));
        }
        let params = self.turn_start_params(input)?;
        let result = self.conn.call(TURN_START, params, RPC_TIMEOUT)?;
        let turn_id = result
            .pointer("/turn/id")
            .and_then(Value::as_str)
            .ok_or_else(|| HarnessError::Protocol("turn/start returned no turn id".into()))?;
        Ok(TurnReceipt::Started {
            turn_id: TurnId::new(turn_id),
        })
    }

    fn start_compaction(&self, instructions: Option<String>) -> Result<TurnReceipt, HarnessError> {
        if instructions.is_some() {
            return Err(HarnessError::InvalidArgument(
                "codex /compact does not accept custom instructions".into(),
            ));
        }
        let _guard = lock(&self.starting)?;
        if !self
            .conn
            .with_translator(CodexTranslator::reserve_compaction)?
        {
            return Err(HarnessError::InvalidArgument(
                "a codex turn is already in flight; wait for it to finish before compacting".into(),
            ));
        }
        if let Err(err) = self.conn.call(
            "thread/compact/start",
            json!({ "threadId": self.thread_id }),
            RPC_TIMEOUT,
        ) {
            let _ = self
                .conn
                .with_translator(CodexTranslator::clear_compaction_reservation);
            return Err(err);
        }
        Ok(TurnReceipt::Handled)
    }
}

impl HarnessSession for CodexSession {
    fn session_id(&self) -> &SessionId {
        &self.session_id
    }

    fn send_turn(&self, input: TurnInput) -> Result<TurnReceipt, HarnessError> {
        if let Some(instructions) = parse_compact_command(&input) {
            return self.start_compaction(instructions);
        }
        let items = build_user_input(&input.blocks, &self.skills);
        if items.is_empty() {
            return Err(HarnessError::InvalidArgument(
                "empty codex turn input".into(),
            ));
        }
        match input.mode {
            TurnMode::Normal => self.start_turn(items),
            TurnMode::Steer => {
                let Some(turn_id) = self.conn.with_translator(|tr| tr.steerable_turn_id())? else {
                    return self.start_turn(items);
                };
                let result = self.conn.call(
                    "turn/steer",
                    json!({
                        "threadId": self.thread_id,
                        "expectedTurnId": turn_id,
                        "input": items,
                    }),
                    RPC_TIMEOUT,
                )?;
                Ok(TurnReceipt::Steered {
                    turn_id: result
                        .get("turnId")
                        .and_then(Value::as_str)
                        .map(TurnId::new)
                        .unwrap_or(turn_id),
                })
            }
            TurnMode::FollowUp => Err(HarnessError::Unsupported(
                "codex app-server has no follow-up queue; steer or wait for the turn".into(),
            )),
        }
    }

    fn interrupt(&self) -> Result<(), HarnessError> {
        let Some(turn_id) = self.conn.with_translator(|tr| tr.current_turn_id())? else {
            return Ok(());
        };
        self.conn
            .call(
                "turn/interrupt",
                json!({ "threadId": self.thread_id, "turnId": turn_id }),
                RPC_TIMEOUT,
            )
            .map(|_| ())
    }

    fn respond_interaction(&self, resp: InteractionResponse) -> Result<(), HarnessError> {
        let frame = take_reply(&self.conn.pending_requests, &resp.id, |pending| {
            let result = build_server_response(pending, &resp.answer)?;
            Ok(rpc_result(&pending.rpc_id, result))
        })?;
        self.conn.write_frame(&frame)?;
        self.conn
            .emit(vec![HarnessEvent::InteractionResolved { id: resp.id }]);
        Ok(())
    }

    fn update_config(&self, patch: SessionConfigPatch) -> Result<(), HarnessError> {
        if !patch.options.is_empty() {
            return Err(HarnessError::Unsupported(
                "codex has no generic config options; use model, mode or thinking_level".into(),
            ));
        }
        let mut config = lock(&self.config)?;
        if let Some(level) = patch.thinking_level.as_deref() {
            let known = thinking_levels(&config);
            if !known.is_empty() && !known.iter().any(|k| k == level) {
                return Err(HarnessError::InvalidArgument(format!(
                    "unknown codex reasoning effort '{level}' (expected one of {})",
                    known.join(", ")
                )));
            }
        }
        if let Some(mode) = patch.mode.as_deref()
            && !config.available_modes.is_empty()
            && !config.available_modes.iter().any(|m| m.id == mode)
        {
            return Err(HarnessError::InvalidArgument(format!(
                "unknown codex mode '{mode}'"
            )));
        }

        let mut settings = lock(&self.settings)?;
        let before = config.clone();
        if let Some(model) = patch.model {
            settings.model = Some(model.clone());
            config.model = Some(model);
        }
        if let Some(level) = patch.thinking_level {
            settings.effort = Some(level.clone());
            config.thinking_level = Some(level);
        }
        if let Some(mode) = patch.mode {
            settings.plan = mode == PLAN_MODE;
            if !settings.plan {
                settings.profile = Some(mode.clone());
            }
            config.mode = Some(mode);
        }
        if *config != before {
            self.conn
                .emit(vec![HarnessEvent::ConfigUpdated(config.clone())]);
        }
        Ok(())
    }

    fn send_extension(&self, namespace: &str, payload: Value) -> Result<Value, HarnessError> {
        if namespace != "codex.rpc" {
            return Err(HarnessError::Unsupported(format!(
                "unsupported codex extension namespace: {namespace}"
            )));
        }
        let method = payload
            .get("method")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                HarnessError::InvalidArgument("codex.rpc payload requires a string 'method'".into())
            })?;
        let params = payload.get("params").cloned().unwrap_or_else(|| json!({}));
        self.conn.call(method, params, RPC_TIMEOUT)
    }

    fn close(&self) -> Result<(), HarnessError> {
        self.close_within(EXIT_GRACE)
    }

    fn terminate(&self) -> Result<(), HarnessError> {
        self.close_within(Duration::ZERO)
    }
}

impl CodexSession {
    fn close_within(&self, exit_grace: Duration) -> Result<(), HarnessError> {
        if self.conn.closed.load(Ordering::Acquire) {
            return Ok(());
        }
        self.conn.shutdown(exit_grace);
        self.conn.emit(vec![HarnessEvent::SessionStateChanged {
            state: SessionState::Closed,
        }]);
        self.conn.events_tx.close();
        Ok(())
    }
}

impl Drop for CodexSession {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

fn write_json_line(
    stdin: &Mutex<Option<BufWriter<ChildStdin>>>,
    frame: &Value,
) -> Result<(), HarnessError> {
    let mut guard = lock(stdin)?;
    let writer = guard.as_mut().ok_or(HarnessError::Closed)?;
    let line = serde_json::to_string(frame)?;
    trace!(target: "minah.codex.wire", "-> {line}");
    writer.write_all(line.as_bytes())?;
    writer.write_all(b"\n")?;
    writer.flush()?;
    Ok(())
}

struct Reader {
    stdin: Stdin,
    pending_rpc: PendingRpc,
    pending_requests: PendingRequests,
    translator: Translator,
    closed: Arc<AtomicBool>,
    events_tx: EventSink,
}

impl Reader {
    fn send(&self, events: Vec<HarnessEvent>) -> bool {
        events.into_iter().all(|e| self.events_tx.send(e).is_ok())
    }

    fn on_frame(&self, frame: Value) -> bool {
        match classify(frame) {
            Some(Incoming::Response { id, result }) => {
                let call = id
                    .as_u64()
                    .and_then(|id| self.pending_rpc.lock().ok()?.remove(&id));
                let Some(call) = call else {
                    return true;
                };
                let mut open = true;
                // Opened here rather than by the caller: the turn may complete, or the process
                // die, in the very next frames.
                if call.starts_turn
                    && let Ok(result) = &result
                    && let Some(turn_id) = result.pointer("/turn/id").and_then(Value::as_str)
                {
                    let events = match self.translator.lock() {
                        Ok(mut slot) => slot
                            .translator
                            .as_mut()
                            .map(|tr| tr.begin_turn(turn_id))
                            .unwrap_or_default(),
                        Err(_) => Vec::new(),
                    };
                    open = self.send(events);
                }
                let _ = call.reply.send(result);
                open
            }
            Some(Incoming::Request { id, method, params }) => {
                self.on_server_request(&id, &method, &params)
            }
            Some(Incoming::Notification { method, params }) => {
                if method == "serverRequest/resolved" {
                    return self.on_request_resolved(&params);
                }
                let events = match self.translator.lock() {
                    Ok(mut slot) => match slot.translator.as_mut() {
                        Some(tr) => tr.translate(&method, &params),
                        None => {
                            if method == USAGE_UPDATED {
                                slot.early_usage = Some(params);
                            }
                            Vec::new()
                        }
                    },
                    Err(_) => Vec::new(),
                };
                self.send(events)
            }
            None => true,
        }
    }

    fn on_server_request(&self, id: &Value, method: &str, params: &Value) -> bool {
        let detail = params
            .get("itemId")
            .and_then(Value::as_str)
            .and_then(|item| {
                self.translator
                    .lock()
                    .ok()?
                    .translator
                    .as_ref()?
                    .item_detail(item)
                    .cloned()
            });
        match translate_server_request(id, method, params, detail.as_ref()) {
            ServerRequestOutcome::Reply(result) => {
                let _ = write_json_line(&self.stdin, &rpc_result(id, result));
                true
            }
            ServerRequestOutcome::Reject(message) => {
                let _ = write_json_line(&self.stdin, &rpc_error(id, METHOD_NOT_FOUND, &message));
                true
            }
            ServerRequestOutcome::Ask(request, pending) => {
                if let Ok(mut map) = self.pending_requests.lock() {
                    map.insert(request.id.clone(), pending);
                }
                self.send(vec![HarnessEvent::InteractionRequested(request)])
            }
        }
    }

    /// Codex withdraws pending requests itself, e.g. when the turn is interrupted.
    fn on_request_resolved(&self, params: &Value) -> bool {
        let Some(rpc_id) = params.get("requestId") else {
            return true;
        };
        let id = interaction_id(rpc_id);
        let removed = self
            .pending_requests
            .lock()
            .ok()
            .and_then(|mut map| map.remove(&id))
            .is_some();
        !removed || self.send(vec![HarnessEvent::InteractionResolved { id }])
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
            trace!(target: "minah.codex.wire", "<- {trimmed}");
            let frame: Value = match serde_json::from_str(trimmed) {
                Ok(v) => v,
                Err(err) => {
                    warn!(target: "minah.codex.wire", "ignoring non-json stdout line: {err}");
                    continue;
                }
            };
            if !reader.on_frame(frame) {
                return;
            }
        }

        refuse_writes(&reader.stdin);
        if let Ok(mut map) = reader.pending_rpc.lock() {
            map.clear();
        }
        if reader.closed.load(Ordering::Acquire) {
            return;
        }
        let mut events = match reader.translator.lock() {
            Ok(mut guard) => guard
                .translator
                .as_mut()
                .map(|tr| tr.abort_turn("codex app-server exited unexpectedly"))
                .unwrap_or_default(),
            Err(_) => Vec::new(),
        };
        if events.is_empty() {
            events.push(HarnessEvent::Notice {
                level: NoticeLevel::Error,
                message: "codex app-server exited unexpectedly".into(),
            });
        }
        events.push(HarnessEvent::SessionStateChanged {
            state: SessionState::Error,
        });
        reader.send(events);
        reader.events_tx.close();
    })
}
