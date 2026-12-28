pub mod protocol;
pub mod session;

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tracing::debug;

use crate::contract::{
    Capabilities, HarnessEvent, ProviderId, ProviderStatus, SessionFilter, SessionId, SessionSpec,
    SessionSummary,
};
use crate::error::HarnessError;
use crate::provider::{EventReceiver, HarnessProvider, HarnessSession};
use crate::providers::codex::protocol::{
    ConfigSources, PLAN_MODE, build_mcp_config, build_session_config, history_events,
    parse_model_list, parse_skills, thread_title, unix_to_rfc3339,
};
use crate::providers::codex::session::{CodexSession, Connection, RPC_TIMEOUT, SessionParts};
use crate::providers::pi::resolve_binary_in_path;
use crate::providers::process;

const MAX_PAGES: usize = 50;

#[derive(Debug, Clone)]
pub struct CodexConfig {
    pub binary: PathBuf,
}

impl Default for CodexConfig {
    fn default() -> Self {
        Self {
            binary: PathBuf::from("codex"),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CodexLaunchOptions {
    /// Keeps the thread out of Codex's session list; it cannot be resumed.
    #[serde(alias = "no_session")]
    pub ephemeral: bool,
    /// Initial reasoning effort; change it later with `thinking_level`.
    pub effort: Option<String>,
    /// Raw Codex config overrides passed as the thread request's `config`.
    pub config: Option<Value>,
}

pub struct CodexProvider {
    id: ProviderId,
    config: CodexConfig,
}

impl Default for CodexProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl CodexProvider {
    pub fn new() -> Self {
        Self::with_config(CodexConfig::default())
    }

    pub fn with_config(config: CodexConfig) -> Self {
        Self {
            id: ProviderId::new("codex"),
            config,
        }
    }

    fn connect(
        &self,
        spec: Option<&SessionSpec>,
        events_tx: mpsc::Sender<HarnessEvent>,
    ) -> Result<Connection, HarnessError> {
        let mut command = Command::new(&self.config.binary);
        command
            .args(["app-server", "--listen", "stdio://"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        match spec {
            Some(spec) => {
                command.current_dir(&spec.cwd);
                process::configure(&mut command, spec);
            }
            None => process::isolate(&mut command),
        }
        let child = command.spawn().map_err(|e| {
            HarnessError::Unavailable(format!(
                "failed to spawn {} app-server: {e}",
                self.config.binary.display()
            ))
        })?;
        let conn = Connection::spawn(child, events_tx)?;
        conn.initialize()?;
        Ok(conn)
    }

    /// A short-lived app-server for listing and reading threads.
    fn one_shot(&self) -> Result<Connection, HarnessError> {
        let (tx, _rx) = mpsc::channel();
        self.connect(None, tx)
    }

    /// `thread/start`, `thread/resume` or `thread/fork` parameters for a session spec.
    pub fn thread_params(spec: &SessionSpec, opts: &CodexLaunchOptions) -> (&'static str, Value) {
        let mut params = json!({ "cwd": spec.cwd });
        if let Some(text) = spec.instructions() {
            params["developerInstructions"] = json!(text);
        }
        if !spec.additional_dirs.is_empty() {
            // Named permission profiles ignore sandbox_workspace_write.writable_roots.
            // Runtime roots replace the workspace, so retain cwd explicitly.
            let roots = std::iter::once(&spec.cwd)
                .chain(spec.unique_dirs().filter(|dir| *dir != &spec.cwd))
                .collect::<Vec<_>>();
            params["runtimeWorkspaceRoots"] = json!(roots);
        }
        if let Some(model) = &spec.model {
            params["model"] = json!(model);
        }
        if let Some(mode) = spec.mode.as_deref().filter(|m| *m != PLAN_MODE) {
            params["permissions"] = json!(mode);
        }
        let mut config = opts.config.clone().unwrap_or_else(|| json!({}));
        if let Some(effort) = &opts.effort {
            config["model_reasoning_effort"] = json!(effort);
        }
        if let Some(mcp) = build_mcp_config(&spec.mcp_servers) {
            config["mcp_servers"] = mcp;
        }
        if config.as_object().is_some_and(|c| !c.is_empty()) {
            params["config"] = config;
        }
        if let Some(fork) = &spec.fork_from {
            params["threadId"] = json!(fork.session_id);
            if let Some(turn) = &fork.at_turn_id {
                params["lastTurnId"] = json!(turn);
            }
            params["excludeTurns"] = json!(true);
            if opts.ephemeral {
                params["ephemeral"] = json!(true);
            }
            return ("thread/fork", params);
        }
        match &spec.resume {
            Some(id) => {
                params["threadId"] = json!(id);
                // History is read separately; skip the deprecated full hydration.
                params["excludeTurns"] = json!(true);
                ("thread/resume", params)
            }
            None => {
                if opts.ephemeral {
                    params["ephemeral"] = json!(true);
                }
                ("thread/start", params)
            }
        }
    }
}

impl HarnessProvider for CodexProvider {
    fn id(&self) -> &ProviderId {
        &self.id
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            supports_session_listing: true,
            supports_history_read: true,
            supports_resume: true,
            supports_fork: true,
            supports_fork_at_turn: true,
            supports_steer: true,
            supports_follow_up: false,
            supports_interrupt: true,
            supports_images: true,
            supports_audio: false,
            supports_resources: true,
            supports_extensions: true,
            supports_mcp: true,
            supports_interactions: true,
            supports_append_instructions: true,
            supports_additional_dirs: true,
        }
    }

    fn probe(&self) -> Result<ProviderStatus, HarnessError> {
        let binary_path = resolve_binary_in_path(&self.config.binary);
        let output = Command::new(&self.config.binary)
            .arg("--version")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output();
        let (available, version, detail) = match output {
            Ok(out) if out.status.success() => {
                let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
                let version = text.split_whitespace().last().map(ToOwned::to_owned);
                (true, version, Some(text))
            }
            Ok(out) => (
                false,
                None,
                Some(format!("codex --version exited with {}", out.status)),
            ),
            Err(err) => (
                false,
                None,
                Some(format!(
                    "failed to run {}: {err}",
                    self.config.binary.display()
                )),
            ),
        };
        Ok(ProviderStatus {
            provider_id: self.id.clone(),
            available,
            version,
            binary_path,
            detail,
            capabilities: self.capabilities(),
        })
    }

    fn list_native_sessions(
        &self,
        filter: &SessionFilter,
    ) -> Result<Vec<SessionSummary>, HarnessError> {
        let conn = self.one_shot()?;
        let mut params = json!({ "sortKey": "updated_at" });
        if let Some(cwd) = &filter.cwd {
            params["cwd"] = json!(cwd);
        }
        let limit = filter.limit.unwrap_or(usize::MAX);
        if let Some(limit) = filter.limit {
            params["limit"] = json!(limit.min(u32::MAX as usize));
        }
        let mut sessions = Vec::new();
        for page in conn.call_paged("thread/list", params, MAX_PAGES)? {
            for thread in page
                .get("data")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let Some(id) = thread.get("id").and_then(Value::as_str) else {
                    continue;
                };
                let s = |key: &str| thread.get(key).and_then(Value::as_str);
                sessions.push(SessionSummary {
                    provider_id: self.id.clone(),
                    session_id: SessionId::new(id),
                    cwd: s("cwd").map(PathBuf::from),
                    title: thread_title(thread),
                    created_at: unix_to_rfc3339(thread.get("createdAt").and_then(Value::as_i64)),
                    updated_at: unix_to_rfc3339(thread.get("updatedAt").and_then(Value::as_i64)),
                    model: s("model").map(ToOwned::to_owned),
                    message_count: None,
                    storage_path: s("path").map(PathBuf::from),
                });
                if sessions.len() >= limit {
                    return Ok(sessions);
                }
            }
        }
        Ok(sessions)
    }

    fn read_history(&self, session_id: &SessionId) -> Result<Vec<HarnessEvent>, HarnessError> {
        let conn = self.one_shot()?;
        let pages = conn
            .call_paged(
                "thread/turns/list",
                json!({
                    "threadId": session_id,
                    "itemsView": "full",
                    "sortDirection": "asc",
                }),
                MAX_PAGES,
            )
            .map_err(|err| match err {
                // Codex reports unknown thread ids as "thread not loaded".
                HarnessError::Protocol(msg)
                    if msg.contains("not found") || msg.contains("not loaded") =>
                {
                    HarnessError::SessionNotFound(session_id.to_string())
                }
                other => other,
            })?;
        let turns: Vec<Value> = pages
            .iter()
            .filter_map(|p| p.get("data").and_then(Value::as_array))
            .flatten()
            .cloned()
            .collect();
        Ok(history_events(session_id.as_str(), &turns))
    }

    fn open_session(
        &self,
        mut spec: SessionSpec,
    ) -> Result<(Box<dyn HarnessSession>, EventReceiver), HarnessError> {
        let caps = self.capabilities();
        spec.validate_context(&caps)?;
        spec.validate_fork_support(&caps)?;
        if !spec.additional_dirs.is_empty() {
            spec.cwd = std::path::absolute(&spec.cwd)?;
        }
        let opts = if spec.provider_opts.is_null() {
            CodexLaunchOptions::default()
        } else {
            serde_json::from_value::<CodexLaunchOptions>(spec.provider_opts.clone()).map_err(
                |e| HarnessError::InvalidArgument(format!("invalid codex provider_opts: {e}")),
            )?
        };
        let (tx, rx) = mpsc::channel();
        let conn = self.connect(Some(&spec), tx)?;
        let cwd = spec.cwd.to_string_lossy().into_owned();

        // Catalogue requests are best effort: a missing one only trims the picker.
        let models = conn
            .call_paged("model/list", json!({}), MAX_PAGES)
            .unwrap_or_default();
        let profiles = conn
            .call("permissionProfile/list", json!({ "cwd": cwd }), RPC_TIMEOUT)
            .ok();
        let collaboration = conn
            .call("collaborationMode/list", json!({}), RPC_TIMEOUT)
            .ok();
        let skills = conn
            .call("skills/list", json!({ "cwds": [cwd] }), RPC_TIMEOUT)
            .map(|r| parse_skills(&r))
            .unwrap_or_default();

        let (method, params) = Self::thread_params(&spec, &opts);
        debug!(
            target: "minah.codex",
            "{method} with {} MCP servers",
            spec.mcp_servers.len()
        );
        let thread = conn.call(method, params, RPC_TIMEOUT)?;
        let response_id = thread.pointer("/thread/id").and_then(Value::as_str);
        if let Some(fork) = &spec.fork_from {
            fork.validate_result(response_id)?;
        }
        let thread_id = response_id
            .ok_or_else(|| HarnessError::Protocol(format!("{method} returned no thread id")))?
            .to_owned();

        let catalog = parse_model_list(&models);
        let config = build_session_config(ConfigSources {
            models: &catalog,
            profiles: profiles.as_ref(),
            collaboration: collaboration.as_ref(),
            thread: &thread,
            requested_mode: spec.mode.as_deref(),
        });
        let session = CodexSession::new(SessionParts {
            conn,
            thread_id,
            config,
            skills,
            requested_profile: spec.mode.clone().filter(|m| m != PLAN_MODE),
        })?;
        Ok((Box::new(session), EventReceiver::new(rx)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> SessionSpec {
        SessionSpec {
            cwd: PathBuf::from("/tmp/w"),
            resume: None,
            fork_from: None,
            model: None,
            mode: None,
            mcp_servers: Vec::new(),
            provider_opts: Value::Null,
            env: Default::default(),
            append_instructions: None,
            additional_dirs: Vec::new(),
            env_remove: Vec::new(),
        }
    }

    #[test]
    fn codex_context_on_start_resume_and_fork() {
        let config = json!({
            "approval_policy": "never",
            "sandbox_workspace_write": {"writable_roots": ["/existing"], "network_access": false}
        });
        let opts = CodexLaunchOptions {
            config: Some(config.clone()),
            ..Default::default()
        };
        for (action, mut spec) in crate::providers::context_specs() {
            spec.additional_dirs = vec!["/z".into(), "/a".into(), "/z".into()];
            spec.mode = Some(":read-only".into());
            let (method, params) = CodexProvider::thread_params(&spec, &opts);
            assert_eq!(method, format!("thread/{action}"));
            assert_eq!(params["developerInstructions"], "--extra text");
            assert_eq!(
                params["runtimeWorkspaceRoots"],
                json!(["/work", "/z", "/a"])
            );
            assert_eq!(params["config"], config);
            assert_eq!(params["permissions"], ":read-only");
            assert!(params.get("sandbox").is_none());
            spec.append_instructions = Some("  ".into());
            assert!(
                CodexProvider::thread_params(&spec, &opts)
                    .1
                    .get("developerInstructions")
                    .is_none()
            );
        }
    }

    #[test]
    fn fork_params_keep_thread_overrides_and_skip_history_hydration() {
        let spec = SessionSpec {
            fork_from: Some(crate::contract::ForkSource {
                session_id: "source".into(),
                at_turn_id: Some("last".into()),
            }),
            model: Some("gpt-x".into()),
            mode: Some(":read-only".into()),
            ..spec()
        };
        let opts: CodexLaunchOptions = serde_json::from_value(json!({
            "ephemeral": true,
            "effort": "low",
            "config": { "approval_policy": "never" },
        }))
        .unwrap();
        let (method, params) = CodexProvider::thread_params(&spec, &opts);
        assert_eq!(method, "thread/fork");
        assert_eq!(
            params,
            json!({
                "threadId": "source",
                "lastTurnId": "last",
                "excludeTurns": true,
                "cwd": "/tmp/w",
                "model": "gpt-x",
                "permissions": ":read-only",
                "ephemeral": true,
                "config": {"approval_policy": "never", "model_reasoning_effort": "low"},
            })
        );
    }

    #[test]
    fn thread_params_start_ephemeral_or_resume_without_hydration() {
        let opts: CodexLaunchOptions =
            serde_json::from_value(json!({ "no_session": true, "effort": "low" })).unwrap();
        let (method, params) = CodexProvider::thread_params(&spec(), &opts);
        assert_eq!(method, "thread/start");
        assert_eq!(
            params,
            json!({
                "cwd": "/tmp/w",
                "ephemeral": true,
                "config": { "model_reasoning_effort": "low" },
            })
        );

        let resumed = SessionSpec {
            resume: Some(SessionId::new("t-1")),
            model: Some("gpt-x".into()),
            mode: Some(":read-only".into()),
            mcp_servers: vec![crate::contract::McpServerConfig::Http {
                name: "docs".into(),
                url: "https://example.test/mcp".into(),
                headers: Default::default(),
            }],
            ..spec()
        };
        let (method, params) = CodexProvider::thread_params(&resumed, &opts);
        assert_eq!(method, "thread/resume");
        assert_eq!(params["threadId"], "t-1");
        assert_eq!(params["excludeTurns"], true);
        assert_eq!(params["model"], "gpt-x");
        assert_eq!(params["permissions"], ":read-only");
        assert_eq!(
            params["config"]["mcp_servers"]["docs"]["url"],
            "https://example.test/mcp"
        );
        assert!(params.get("ephemeral").is_none());

        let plan = SessionSpec {
            mode: Some("plan".into()),
            ..spec()
        };
        let (_, params) = CodexProvider::thread_params(&plan, &CodexLaunchOptions::default());
        assert!(params.get("permissions").is_none());
        assert!(params.get("config").is_none());
    }
}
