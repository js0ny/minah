use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PiLaunchOptions {
    #[serde(default)]
    pub no_extensions: bool,
    #[serde(default)]
    pub extensions: Vec<String>,
    #[serde(default)]
    pub agent_dir: Option<PathBuf>,
    #[serde(default)]
    pub session_dir: Option<PathBuf>,
    #[serde(default)]
    pub no_session: bool,
    #[serde(default)]
    pub thinking: Option<String>,
    #[serde(default)]
    pub no_tools: bool,
    #[serde(default)]
    pub extra_args: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct PiPathEnv {
    pub home_dir: Option<PathBuf>,
    pub env_agent_dir: Option<String>,
    pub env_session_dir: Option<String>,
}

impl PiPathEnv {
    pub fn from_system() -> Self {
        Self {
            home_dir: dirs::home_dir(),
            env_agent_dir: std::env::var("PI_CODING_AGENT_DIR").ok(),
            env_session_dir: std::env::var("PI_CODING_AGENT_SESSION_DIR").ok(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedPiPaths {
    pub agent_dir: PathBuf,
    pub session_dir: PathBuf,
}

pub fn resolve_pi_paths(
    agent_dir_override: Option<&Path>,
    session_dir_override: Option<&Path>,
    env: &PiPathEnv,
) -> ResolvedPiPaths {
    let agent_dir = resolve_agent_dir(agent_dir_override, env);
    let session_dir = resolve_session_dir(&agent_dir, session_dir_override, env);
    ResolvedPiPaths {
        agent_dir,
        session_dir,
    }
}

fn resolve_agent_dir(explicit: Option<&Path>, env: &PiPathEnv) -> PathBuf {
    if let Some(dir) = explicit.filter(|p| !p.as_os_str().is_empty()) {
        return expand_tilde(dir, env.home_dir.as_deref());
    }
    if let Some(raw) = env
        .env_agent_dir
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return expand_tilde(Path::new(raw), env.home_dir.as_deref());
    }
    match env.home_dir.as_deref() {
        Some(home) => home.join(".pi").join("agent"),
        None => PathBuf::from(".pi").join("agent"),
    }
}

fn resolve_session_dir(agent_dir: &Path, explicit: Option<&Path>, env: &PiPathEnv) -> PathBuf {
    if let Some(dir) = explicit.filter(|p| !p.as_os_str().is_empty()) {
        return expand_tilde(dir, env.home_dir.as_deref());
    }
    if let Some(raw) = env
        .env_session_dir
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return expand_tilde(Path::new(raw), env.home_dir.as_deref());
    }
    if let Some(from_settings) = read_settings_session_dir(agent_dir, env.home_dir.as_deref()) {
        return from_settings;
    }
    agent_dir.join("sessions")
}

fn read_settings_session_dir(agent_dir: &Path, home_dir: Option<&Path>) -> Option<PathBuf> {
    let settings_path = agent_dir.join("settings.json");
    let contents = fs::read_to_string(settings_path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&contents).ok()?;
    let raw = value
        .get("sessionDir")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let expanded = expand_tilde(Path::new(raw), home_dir);
    if expanded.is_absolute() {
        Some(expanded)
    } else {
        Some(agent_dir.join(expanded))
    }
}

pub fn expand_tilde(path: &Path, home_dir: Option<&Path>) -> PathBuf {
    let Some(raw) = path.to_str() else {
        return path.to_path_buf();
    };
    let Some(home) = home_dir else {
        return path.to_path_buf();
    };
    if raw == "~" {
        return home.to_path_buf();
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return home.join(rest);
    }
    path.to_path_buf()
}
