pub mod history;
pub mod paths;
pub mod rpc;

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc;

use tracing::debug;

use crate::contract::{
    Capabilities, HarnessEvent, ProviderId, ProviderStatus, SessionFilter, SessionId, SessionSpec,
    SessionSummary,
};
use crate::error::HarnessError;
use crate::provider::{EventReceiver, HarnessProvider, HarnessSession};
use crate::providers::pi::history::{
    find_session_file, list_sessions_in_dir, parse_session_file_history,
};
use crate::providers::pi::paths::{PiLaunchOptions, PiPathEnv, resolve_pi_paths};
use crate::providers::pi::rpc::PiSession;
use crate::providers::process;

pub struct PiProvider {
    id: ProviderId,
    binary: PathBuf,
    default_options: PiLaunchOptions,
}

impl Default for PiProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl PiProvider {
    pub fn new() -> Self {
        Self {
            id: ProviderId::new("pi"),
            binary: PathBuf::from("pi"),
            default_options: PiLaunchOptions::default(),
        }
    }

    pub fn with_binary(mut self, binary: impl Into<PathBuf>) -> Self {
        self.binary = binary.into();
        self
    }

    pub fn with_default_options(mut self, options: PiLaunchOptions) -> Self {
        self.default_options = options;
        self
    }

    fn effective_paths(&self, opts: Option<&PiLaunchOptions>) -> paths::ResolvedPiPaths {
        let env = PiPathEnv::from_system();
        let agent_override = opts
            .and_then(|o| o.agent_dir.as_deref())
            .or(self.default_options.agent_dir.as_deref());
        let session_override = opts
            .and_then(|o| o.session_dir.as_deref())
            .or(self.default_options.session_dir.as_deref());
        resolve_pi_paths(agent_override, session_override, &env)
    }

    fn parse_launch_options(&self, spec: &SessionSpec) -> Result<PiLaunchOptions, HarnessError> {
        let mut opts = if spec.provider_opts.is_null() {
            PiLaunchOptions::default()
        } else {
            serde_json::from_value::<PiLaunchOptions>(spec.provider_opts.clone()).map_err(|e| {
                HarnessError::InvalidArgument(format!("invalid pi provider_opts: {e}"))
            })?
        };

        if opts.agent_dir.is_none() {
            opts.agent_dir = self.default_options.agent_dir.clone();
        }
        if opts.session_dir.is_none() {
            opts.session_dir = self.default_options.session_dir.clone();
        }
        if !opts.no_extensions {
            opts.no_extensions = self.default_options.no_extensions;
        }
        if opts.extensions.is_empty() {
            opts.extensions = self.default_options.extensions.clone();
        }
        if !opts.no_session {
            opts.no_session = self.default_options.no_session;
        }
        if opts.thinking.is_none() {
            opts.thinking = self.default_options.thinking.clone();
        }
        if !opts.no_tools {
            opts.no_tools = self.default_options.no_tools;
        }
        if opts.extra_args.is_empty() {
            opts.extra_args = self.default_options.extra_args.clone();
        }

        Ok(opts)
    }

    pub fn build_command_args(
        &self,
        spec: &SessionSpec,
        opts: &PiLaunchOptions,
        resolved: &paths::ResolvedPiPaths,
    ) -> Vec<String> {
        let mut args = vec!["--mode".into(), "rpc".into()];

        if let Some(text) = spec.instructions() {
            args.extend(["--append-system-prompt".into(), text.to_owned()]);
        }
        if opts.no_extensions {
            args.push("--no-extensions".into());
        }
        for ext in &opts.extensions {
            args.push("--extension".into());
            args.push(ext.clone());
        }
        if opts.agent_dir.is_some() {
            args.push("--agent-dir".into());
            args.push(resolved.agent_dir.to_string_lossy().into_owned());
        }
        if opts.session_dir.is_some() {
            args.push("--session-dir".into());
            args.push(resolved.session_dir.to_string_lossy().into_owned());
        }
        if opts.no_session {
            args.push("--no-session".into());
        }
        if opts.no_tools {
            args.push("--no-tools".into());
        }
        if let Some(thinking) = &opts.thinking {
            args.push("--thinking".into());
            args.push(thinking.clone());
        }
        if let Some(model) = &spec.model {
            args.push("--model".into());
            args.push(model.clone());
        }
        if let Some(resume) = &spec.resume {
            args.extend(["--session".into(), resume.to_string()]);
        } else if let Some(fork) = &spec.fork_from {
            args.extend(["--fork".into(), fork.session_id.to_string()]);
        }
        args.extend(opts.extra_args.iter().cloned());
        args
    }
}

impl HarnessProvider for PiProvider {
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
            supports_steer: true,
            supports_follow_up: true,
            supports_interrupt: true,
            supports_images: true,
            supports_audio: false,
            supports_resources: true,
            supports_extensions: true,
            supports_mcp: false,
            supports_interactions: true,
            supports_append_instructions: true,
            supports_additional_dirs: false,
        }
    }

    fn probe(&self) -> Result<ProviderStatus, HarnessError> {
        let resolved = self.effective_paths(None);
        let binary_path = resolve_binary_in_path(&self.binary);
        let output = Command::new(&self.binary)
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output();

        match output {
            Ok(out) if out.status.success() => {
                let version = String::from_utf8_lossy(&out.stdout)
                    .lines()
                    .next()
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty());
                Ok(ProviderStatus {
                    provider_id: self.id.clone(),
                    available: true,
                    version,
                    binary_path,
                    detail: Some(format!(
                        "agent_dir={}, session_dir={}",
                        resolved.agent_dir.display(),
                        resolved.session_dir.display()
                    )),
                    capabilities: self.capabilities(),
                })
            }
            Ok(out) => {
                let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
                Ok(ProviderStatus {
                    provider_id: self.id.clone(),
                    available: false,
                    version: None,
                    binary_path,
                    detail: Some(if stderr.is_empty() {
                        format!("pi exited with status {}", out.status)
                    } else {
                        stderr
                    }),
                    capabilities: self.capabilities(),
                })
            }
            Err(err) => Ok(ProviderStatus {
                provider_id: self.id.clone(),
                available: false,
                version: None,
                binary_path,
                detail: Some(err.to_string()),
                capabilities: self.capabilities(),
            }),
        }
    }

    fn list_native_sessions(
        &self,
        filter: &SessionFilter,
    ) -> Result<Vec<SessionSummary>, HarnessError> {
        let resolved = self.effective_paths(None);
        list_sessions_in_dir(&self.id, &resolved.session_dir, filter)
    }

    fn read_history(&self, session_id: &SessionId) -> Result<Vec<HarnessEvent>, HarnessError> {
        let resolved = self.effective_paths(None);
        let path = find_session_file(&resolved.session_dir, session_id)?;
        parse_session_file_history(&path)
    }

    fn open_session(
        &self,
        spec: SessionSpec,
    ) -> Result<(Box<dyn HarnessSession>, EventReceiver), HarnessError> {
        let caps = self.capabilities();
        spec.validate_context(&caps)?;
        spec.validate_fork_support(&caps)?;
        let opts = self.parse_launch_options(&spec)?;
        if spec.fork_from.is_some() && opts.no_session {
            return Err(HarnessError::InvalidArgument(
                "Pi cannot combine --fork with --no-session".into(),
            ));
        }
        let resolved = self.effective_paths(Some(&opts));
        let args = self.build_command_args(&spec, &opts, &resolved);

        debug!(
            target: "minah.pi",
            "spawning {} with options {:?} and {} MCP servers in {}",
            self.binary.display(),
            process::option_names(&args),
            spec.mcp_servers.len(),
            spec.cwd.display()
        );

        let mut cmd = Command::new(&self.binary);
        cmd.args(&args)
            .current_dir(&spec.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        process::configure(&mut cmd, &spec);

        if opts.agent_dir.is_some() {
            cmd.env("PI_CODING_AGENT_DIR", &resolved.agent_dir);
        }
        if opts.session_dir.is_some() {
            cmd.env("PI_CODING_AGENT_SESSION_DIR", &resolved.session_dir);
        }

        let child = cmd.spawn().map_err(|e| {
            HarnessError::Unavailable(format!("failed to spawn {}: {e}", self.binary.display()))
        })?;

        let (tx, rx) = mpsc::channel();
        let session = PiSession::spawn_with_source(child, spec.fork_from.as_ref(), tx)?;
        Ok((Box::new(session), EventReceiver::new(rx)))
    }
}

pub(crate) fn resolve_binary_in_path(binary: &std::path::Path) -> Option<PathBuf> {
    if binary.components().count() > 1 {
        return binary.exists().then(|| binary.to_path_buf());
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(binary);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pi_context_on_start_resume_and_fork() {
        let provider = PiProvider::new();
        let opts = PiLaunchOptions::default();
        let paths = provider.effective_paths(None);
        for (_, mut spec) in crate::providers::context_specs() {
            let build = |s: &SessionSpec| provider.build_command_args(s, &opts, &paths);
            let args = build(&spec);
            assert!(
                args.windows(2)
                    .any(|a| a == ["--append-system-prompt", "--extra text"])
            );

            spec.append_instructions = Some("  ".into());
            assert!(!build(&spec).iter().any(|a| a == "--append-system-prompt"));
        }
    }
}
