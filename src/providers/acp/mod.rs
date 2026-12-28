pub mod antigravity;
pub mod protocol;
pub mod session;

use std::fs;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tracing::{debug, trace};

use crate::contract::{
    Capabilities, HarnessEvent, ProviderId, ProviderStatus, SessionFilter, SessionId, SessionSpec,
    SessionSummary,
};
use crate::error::HarnessError;
use crate::provider::{EventReceiver, HarnessProvider, HarnessSession};
use crate::providers::acp::session::AcpSession;
use crate::providers::pi::resolve_binary_in_path;
use crate::providers::process;

pub type HistoryReaderFn =
    Box<dyn Fn(&SessionId) -> Result<Vec<HarnessEvent>, HarnessError> + Send + Sync>;

#[derive(Debug, Clone)]
pub struct AcpProviderConfig {
    pub provider_id: ProviderId,
    pub binary: PathBuf,
    pub base_args: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AcpLaunchOptions {
    #[serde(default)]
    pub extra_args: Vec<String>,
}

pub struct AcpProvider {
    config: AcpProviderConfig,
    history_reader: Option<HistoryReaderFn>,
    probed_fork: AtomicBool,
}

impl AcpProvider {
    pub fn new(config: AcpProviderConfig) -> Self {
        Self {
            config,
            history_reader: None,
            probed_fork: AtomicBool::new(false),
        }
    }

    pub fn with_history_reader(mut self, reader: HistoryReaderFn) -> Self {
        self.history_reader = Some(reader);
        self
    }

    fn run_oneshot_rpc(&self, calls: &[(&str, Value)]) -> Result<Vec<Value>, HarnessError> {
        let mut cmd = Command::new(&self.config.binary);
        cmd.args(&self.config.base_args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        process::isolate(&mut cmd);
        let mut child = cmd.spawn().map_err(|e| {
            HarnessError::Unavailable(format!(
                "failed to spawn {}: {e}",
                self.config.binary.display()
            ))
        })?;

        let mut writer = BufWriter::new(
            child
                .stdin
                .take()
                .ok_or_else(|| HarnessError::Protocol("acp stdin unavailable".into()))?,
        );
        let mut reader = BufReader::new(
            child
                .stdout
                .take()
                .ok_or_else(|| HarnessError::Protocol("acp stdout unavailable".into()))?,
        );

        let mut results = Vec::with_capacity(calls.len());
        let mut line = String::new();

        for (idx, (method, params)) in calls.iter().enumerate() {
            let req_id = (idx + 1) as u64;
            let req = json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "method": method,
                "params": params,
            });
            let encoded = serde_json::to_string(&req)?;
            trace!(target: "minah.acp.rpc", "-> {encoded}");
            writer.write_all(encoded.as_bytes())?;
            writer.write_all(b"\n")?;
            writer.flush()?;

            loop {
                line.clear();
                let n = reader.read_line(&mut line)?;
                if n == 0 {
                    process::terminate_process_group(&mut child);
                    return Err(HarnessError::Closed);
                }
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(frame) = serde_json::from_str::<Value>(trimmed) else {
                    continue;
                };
                if frame.get("id").and_then(Value::as_u64) == Some(req_id) {
                    if let Some(err) = frame.get("error") {
                        let code = err.get("code").and_then(Value::as_i64).unwrap_or(-1);
                        let msg = err
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("json-rpc error");
                        process::terminate_process_group(&mut child);
                        if code == -32601 {
                            return Err(HarnessError::Unsupported(format!("{method}: {msg}")));
                        }
                        return Err(HarnessError::Protocol(format!("{method} ({code}): {msg}")));
                    }
                    results.push(frame.get("result").cloned().unwrap_or(Value::Null));
                    break;
                }
            }
        }

        drop(writer);
        process::terminate_process_group(&mut child);
        Ok(results)
    }
}

impl HarnessProvider for AcpProvider {
    fn id(&self) -> &ProviderId {
        &self.config.provider_id
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            supports_session_listing: true,
            supports_history_read: self.history_reader.is_some(),
            supports_resume: true,
            supports_fork: self.probed_fork.load(Ordering::Relaxed),
            supports_fork_at_turn: false,
            supports_steer: false,
            supports_follow_up: false,
            supports_interrupt: true,
            supports_images: true,
            supports_audio: true,
            supports_resources: true,
            supports_extensions: true,
            supports_mcp: true,
            supports_interactions: true,
            supports_append_instructions: false,
            supports_additional_dirs: false,
        }
    }

    fn probe(&self) -> Result<ProviderStatus, HarnessError> {
        let binary_path = resolve_binary_in_path(&self.config.binary);
        let init_params = json!({
            "protocolVersion": 1,
            "clientCapabilities": {},
            "clientInfo": {
                "name": "minah",
                "version": env!("CARGO_PKG_VERSION"),
            }
        });

        match self.run_oneshot_rpc(&[("initialize", init_params)]) {
            Ok(results) => {
                let init = results.first().cloned().unwrap_or(Value::Null);
                let version = init
                    .get("agentInfo")
                    .and_then(|i| i.get("version"))
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
                let name = init
                    .get("agentInfo")
                    .and_then(|i| i.get("name"))
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
                let caps = capabilities_from_initialize(&init, self.history_reader.is_some());
                self.probed_fork
                    .store(caps.supports_fork, Ordering::Relaxed);
                Ok(ProviderStatus {
                    provider_id: self.config.provider_id.clone(),
                    available: true,
                    version,
                    binary_path,
                    detail: name,
                    capabilities: caps,
                })
            }
            Err(err) => {
                self.probed_fork.store(false, Ordering::Relaxed);
                Ok(ProviderStatus {
                    provider_id: self.config.provider_id.clone(),
                    available: false,
                    version: None,
                    binary_path,
                    detail: Some(err.to_string()),
                    capabilities: self.capabilities(),
                })
            }
        }
    }

    fn list_native_sessions(
        &self,
        filter: &SessionFilter,
    ) -> Result<Vec<SessionSummary>, HarnessError> {
        let init_params = json!({
            "protocolVersion": 1,
            "clientCapabilities": {},
            "clientInfo": {
                "name": "minah",
                "version": env!("CARGO_PKG_VERSION"),
            }
        });
        let mut list_params = json!({});
        if let Some(cwd) = &filter.cwd
            && let Some(obj) = list_params.as_object_mut()
        {
            obj.insert(
                "cwd".into(),
                Value::String(cwd.to_string_lossy().into_owned()),
            );
        }

        let results =
            self.run_oneshot_rpc(&[("initialize", init_params), ("session/list", list_params)])?;
        let list_result = results.get(1).cloned().unwrap_or(Value::Null);

        let filter_cwd = filter.cwd.as_deref().map(normalize_path_for_compare);
        let mut summaries = Vec::new();
        if let Some(arr) = list_result.get("sessions").and_then(Value::as_array) {
            for item in arr {
                let Some(sid) = item.get("sessionId").and_then(Value::as_str) else {
                    continue;
                };
                let cwd = item.get("cwd").and_then(Value::as_str).map(PathBuf::from);
                if let Some(target) = &filter_cwd {
                    let matches = cwd
                        .as_deref()
                        .map(normalize_path_for_compare)
                        .is_some_and(|c| &c == target);
                    if !matches {
                        continue;
                    }
                }
                summaries.push(SessionSummary {
                    provider_id: self.config.provider_id.clone(),
                    session_id: SessionId::new(sid),
                    cwd,
                    title: item
                        .get("title")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                    created_at: item
                        .get("createdAt")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                    updated_at: item
                        .get("updatedAt")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                    model: None,
                    message_count: None,
                    storage_path: None,
                });
            }
        }

        summaries.sort_by(|a, b| {
            let key_a = a
                .updated_at
                .as_deref()
                .or(a.created_at.as_deref())
                .unwrap_or("");
            let key_b = b
                .updated_at
                .as_deref()
                .or(b.created_at.as_deref())
                .unwrap_or("");
            key_b.cmp(key_a)
        });

        if let Some(limit) = filter.limit {
            summaries.truncate(limit);
        }

        Ok(summaries)
    }

    fn read_history(&self, session_id: &SessionId) -> Result<Vec<HarnessEvent>, HarnessError> {
        match &self.history_reader {
            Some(reader) => reader(session_id),
            None => Err(HarnessError::Unsupported(format!(
                "provider '{}' does not support cold history reading",
                self.config.provider_id
            ))),
        }
    }

    fn open_session(
        &self,
        spec: SessionSpec,
    ) -> Result<(Box<dyn HarnessSession>, EventReceiver), HarnessError> {
        let caps = self.capabilities();
        spec.validate_context(&caps)?;
        spec.validate_fork_options(caps.supports_fork_at_turn)?;
        let opts = if spec.provider_opts.is_null() {
            AcpLaunchOptions::default()
        } else {
            serde_json::from_value::<AcpLaunchOptions>(spec.provider_opts.clone()).map_err(|e| {
                HarnessError::InvalidArgument(format!("invalid acp provider_opts: {e}"))
            })?
        };

        let mut args = self.config.base_args.clone();
        args.extend(opts.extra_args);

        debug!(
            target: "minah.acp",
            "spawning {} with options {:?} and {} MCP servers in {}",
            self.config.binary.display(),
            process::option_names(&args),
            spec.mcp_servers.len(),
            spec.cwd.display()
        );

        let mut cmd = Command::new(&self.config.binary);
        cmd.args(&args)
            .current_dir(&spec.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        process::configure(&mut cmd, &spec);
        let child = cmd.spawn().map_err(|e| {
            HarnessError::Unavailable(format!(
                "failed to spawn {}: {e}",
                self.config.binary.display()
            ))
        })?;

        let (tx, rx) = mpsc::channel();
        let session = AcpSession::spawn(child, &spec, tx)?;
        Ok((Box::new(session), EventReceiver::new(rx)))
    }
}

fn capabilities_from_initialize(init: &Value, has_history_reader: bool) -> Capabilities {
    let agent_caps = init.get("agentCapabilities");
    let prompt_caps = agent_caps.and_then(|c| c.get("promptCapabilities"));
    let session_caps = agent_caps.and_then(|c| {
        c.get("sessionCapabilities")
            .or_else(|| c.get("session_capabilities"))
    });
    let supports_fork = session_caps
        .and_then(|s| s.get("fork"))
        .is_some_and(Value::is_object);

    Capabilities {
        supports_session_listing: session_caps.and_then(|s| s.get("list")).is_some(),
        supports_history_read: has_history_reader,
        supports_resume: agent_caps
            .and_then(|c| c.get("loadSession"))
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || session_caps.and_then(|s| s.get("load")).is_some(),
        supports_fork,
        supports_fork_at_turn: false,
        supports_steer: false,
        supports_follow_up: false,
        supports_interrupt: true,
        supports_images: prompt_caps
            .and_then(|p| p.get("image"))
            .and_then(Value::as_bool)
            .unwrap_or(false),
        supports_audio: prompt_caps
            .and_then(|p| p.get("audio"))
            .and_then(Value::as_bool)
            .unwrap_or(false),
        supports_resources: prompt_caps
            .and_then(|p| p.get("embeddedContext"))
            .and_then(Value::as_bool)
            .unwrap_or(true),
        supports_extensions: true,
        supports_mcp: agent_caps.and_then(|c| c.get("mcpCapabilities")).is_some(),
        supports_interactions: true,
        supports_append_instructions: false,
        supports_additional_dirs: false,
    }
}

fn normalize_path_for_compare(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_advertised_fork_capability_object_enables_fork() {
        for (caps, expected) in [
            (json!({"sessionCapabilities": {"fork": {}}}), true),
            (json!({"session_capabilities": {"fork": {}}}), true),
            (json!({"sessionCapabilities": {"fork": null}}), false),
            (json!({"sessionCapabilities": {"load": {}}}), false),
        ] {
            let init = json!({"agentCapabilities": caps});
            let caps = capabilities_from_initialize(&init, false);
            assert_eq!(caps.supports_fork, expected);
            assert!(!caps.supports_fork_at_turn);
        }
    }
}
