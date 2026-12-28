pub mod history;
pub mod protocol;
pub mod session;

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc;

use serde::{Deserialize, Serialize};
use tracing::debug;
use uuid::Uuid;

use crate::contract::{
    Capabilities, HarnessEvent, ProviderId, ProviderStatus, SessionFilter, SessionId, SessionSpec,
    SessionSummary,
};
use crate::error::HarnessError;
use crate::provider::{EventReceiver, HarnessProvider, HarnessSession};
use crate::providers::claude::protocol::{DEFAULT_PERMISSION_MODE, build_mcp_config};
use crate::providers::claude::session::ClaudeSession;
use crate::providers::pi::resolve_binary_in_path;
use crate::providers::process;

#[derive(Debug, Clone)]
pub struct ClaudeConfig {
    pub binary: PathBuf,
    /// Overrides the transcript roots otherwise derived from `CLAUDE_CONFIG_DIR` and `$HOME`.
    pub projects_dirs: Option<Vec<PathBuf>>,
}

impl Default for ClaudeConfig {
    fn default() -> Self {
        Self {
            binary: PathBuf::from("claude"),
            projects_dirs: None,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ClaudeLaunchOptions {
    /// Keeps the session off disk (`--no-session-persistence`); it cannot be resumed.
    #[serde(alias = "no_session")]
    pub no_session_persistence: bool,
    /// Initial effort level (`--effort`); change it later with `thinking_level`.
    pub effort: Option<String>,
    pub extra_args: Vec<String>,
}

pub struct ClaudeProvider {
    id: ProviderId,
    config: ClaudeConfig,
}

impl Default for ClaudeProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl ClaudeProvider {
    pub fn new() -> Self {
        Self::with_config(ClaudeConfig::default())
    }

    pub fn with_config(config: ClaudeConfig) -> Self {
        Self {
            id: ProviderId::new("claude"),
            config,
        }
    }

    fn projects_dirs(&self) -> Vec<PathBuf> {
        self.config
            .projects_dirs
            .clone()
            .unwrap_or_else(history::projects_dirs)
    }

    /// Arguments for a live session; returns them with the session id they pin.
    pub fn build_command_args(
        spec: &SessionSpec,
        opts: &ClaudeLaunchOptions,
    ) -> (Vec<String>, SessionId) {
        let mut args: Vec<String> = [
            "-p",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--verbose",
            "--include-partial-messages",
            "--permission-prompt-tool",
            "stdio",
            "--permission-mode",
        ]
        .map(ToOwned::to_owned)
        .to_vec();
        args.push(
            spec.mode
                .clone()
                .unwrap_or_else(|| DEFAULT_PERMISSION_MODE.to_owned()),
        );

        if let Some(text) = spec.instructions() {
            args.extend(["--append-system-prompt".into(), text.to_owned()]);
            if spec.resume.is_some() || spec.fork_from.is_some() {
                // A recorded prompt otherwise takes precedence over new instructions.
                args.extend(["--system-prompt-snapshot".into(), "off".into()]);
            }
        }
        // Follow variadic --add-dir with a flag, never a positional argument.
        for dir in spec.unique_dirs() {
            args.extend(["--add-dir".into(), dir.to_string_lossy().into_owned()]);
        }

        // Pin the new ID before the first turn; Claude's system/init is emitted on a prompt.
        let session_id = if let Some(id) = &spec.resume {
            args.extend(["--resume".to_owned(), id.to_string()]);
            id.clone()
        } else {
            if let Some(fork) = &spec.fork_from {
                args.extend([
                    "--resume".to_owned(),
                    fork.session_id.to_string(),
                    "--fork-session".to_owned(),
                ]);
            }
            let id = SessionId::new(Uuid::new_v4().to_string());
            args.extend(["--session-id".to_owned(), id.to_string()]);
            id
        };
        if let Some(model) = &spec.model {
            args.extend(["--model".to_owned(), model.clone()]);
        }
        if let Some(effort) = &opts.effort {
            args.extend(["--effort".to_owned(), effort.clone()]);
        }
        if let Some(mcp) = build_mcp_config(&spec.mcp_servers) {
            args.extend(["--mcp-config".to_owned(), mcp]);
        }
        if opts.no_session_persistence {
            args.push("--no-session-persistence".to_owned());
        }
        args.extend(opts.extra_args.iter().cloned());
        (args, session_id)
    }
}

impl HarnessProvider for ClaudeProvider {
    fn id(&self) -> &ProviderId {
        &self.id
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            supports_session_listing: true,
            supports_history_read: true,
            supports_resume: true,
            supports_fork: true,
            supports_fork_at_turn: false,
            supports_steer: false,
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
                let text = String::from_utf8_lossy(&out.stdout);
                let version = text.split_whitespace().next().map(ToOwned::to_owned);
                (true, version, Some(text.trim().to_owned()))
            }
            Ok(out) => (
                false,
                None,
                Some(format!("claude --version exited with {}", out.status)),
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
        history::list_sessions(&self.id, &self.projects_dirs(), filter)
    }

    fn read_history(&self, session_id: &SessionId) -> Result<Vec<HarnessEvent>, HarnessError> {
        let path = history::find_session_file(&self.projects_dirs(), session_id)
            .ok_or_else(|| HarnessError::SessionNotFound(session_id.to_string()))?;
        history::read_session_file(&path, session_id)
    }

    fn open_session(
        &self,
        spec: SessionSpec,
    ) -> Result<(Box<dyn HarnessSession>, EventReceiver), HarnessError> {
        let caps = self.capabilities();
        spec.validate_context(&caps)?;
        spec.validate_fork_support(&caps)?;
        let opts = if spec.provider_opts.is_null() {
            ClaudeLaunchOptions::default()
        } else {
            serde_json::from_value::<ClaudeLaunchOptions>(spec.provider_opts.clone()).map_err(
                |e| HarnessError::InvalidArgument(format!("invalid claude provider_opts: {e}")),
            )?
        };
        let (args, session_id) = Self::build_command_args(&spec, &opts);
        debug!(
            target: "minah.claude",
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
        let session = ClaudeSession::spawn(child, session_id, spec.mode.as_deref(), tx)?;
        Ok((Box::new(session), EventReceiver::new(rx)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> SessionSpec {
        SessionSpec {
            cwd: PathBuf::from("/tmp"),
            resume: None,
            fork_from: None,
            model: None,
            mode: None,
            mcp_servers: Vec::new(),
            provider_opts: serde_json::Value::Null,
            env: Default::default(),
            append_instructions: None,
            additional_dirs: Vec::new(),
            env_remove: Vec::new(),
        }
    }

    fn flag_value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
        let at = args.iter().position(|a| a == flag)?;
        args.get(at + 1).map(String::as_str)
    }

    #[test]
    fn claude_context_on_start_resume_and_fork() {
        for (action, mut spec) in crate::providers::context_specs() {
            spec.additional_dirs = vec!["/z".into(), "/a".into(), "/z".into()];
            let build =
                |s: &SessionSpec| ClaudeProvider::build_command_args(s, &Default::default()).0;
            let args = build(&spec);
            assert_eq!(
                flag_value(&args, "--system-prompt-snapshot"),
                (action != "start").then_some("off")
            );
            assert!(
                args.windows(2)
                    .any(|a| a == ["--append-system-prompt", "--extra text"])
            );
            assert!(args.windows(5).any(
                |a| a[..4] == ["--add-dir", "/z", "--add-dir", "/a"] && a[4].starts_with("--")
            ));
            spec.append_instructions = Some("  ".into());
            assert!(!build(&spec).iter().any(|a| a == "--append-system-prompt"));
        }
    }

    #[test]
    fn launch_pins_a_new_id_when_forking() {
        let spec = SessionSpec {
            fork_from: Some(crate::contract::ForkSource {
                session_id: "12345678-1234-1234-1234-123456789abc".into(),
                at_turn_id: None,
            }),
            ..spec()
        };
        let (args, session_id) = ClaudeProvider::build_command_args(&spec, &Default::default());
        assert_ne!(session_id, spec.fork_from.as_ref().unwrap().session_id);
        assert!(Uuid::parse_str(session_id.as_str()).is_ok());
        assert_eq!(flag_value(&args, "--session-id"), Some(session_id.as_str()));
        assert_eq!(
            flag_value(&args, "--resume"),
            Some("12345678-1234-1234-1234-123456789abc")
        );
        assert!(args.iter().any(|a| a == "--fork-session"));
    }

    #[test]
    fn launch_defaults_to_auto_mode_and_a_pinned_session_id() {
        let (args, session_id) =
            ClaudeProvider::build_command_args(&spec(), &ClaudeLaunchOptions::default());
        assert_eq!(flag_value(&args, "--permission-mode"), Some("auto"));
        assert_eq!(flag_value(&args, "--permission-prompt-tool"), Some("stdio"));
        assert_eq!(flag_value(&args, "--session-id"), Some(session_id.as_str()));
        assert!(Uuid::parse_str(session_id.as_str()).is_ok());
        assert!(!args.iter().any(|a| a == "--resume" || a == "--mcp-config"));

        let resumed = SessionSpec {
            resume: Some(SessionId::new("abc")),
            model: Some("claude-sonnet-5-5".into()),
            mode: Some("plan".into()),
            ..spec()
        };
        let opts: ClaudeLaunchOptions =
            serde_json::from_value(serde_json::json!({ "no_session": true, "effort": "low" }))
                .unwrap();
        let (args, session_id) = ClaudeProvider::build_command_args(&resumed, &opts);
        assert_eq!(session_id.as_str(), "abc");
        assert_eq!(flag_value(&args, "--resume"), Some("abc"));
        assert_eq!(flag_value(&args, "--model"), Some("claude-sonnet-5-5"));
        assert_eq!(flag_value(&args, "--permission-mode"), Some("plan"));
        assert_eq!(flag_value(&args, "--effort"), Some("low"));
        assert!(args.iter().any(|a| a == "--no-session-persistence"));
        assert!(!args.iter().any(|a| a == "--session-id"));
    }
}
