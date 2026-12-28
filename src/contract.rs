use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::error::HarnessError;

macro_rules! define_id {
    ($name:ident) => {
        #[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(pub String);

        impl $name {
            pub fn new(value: impl Into<String>) -> Self {
                Self(value.into())
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl From<String> for $name {
            fn from(value: String) -> Self {
                Self(value)
            }
        }

        impl From<&str> for $name {
            fn from(value: &str) -> Self {
                Self(value.to_owned())
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

define_id!(ProviderId);
define_id!(SessionId);
define_id!(TurnId);
define_id!(ItemId);
define_id!(InteractionId);

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    pub supports_session_listing: bool,
    pub supports_history_read: bool,
    pub supports_resume: bool,
    #[serde(default)]
    pub supports_fork: bool,
    #[serde(default)]
    pub supports_fork_at_turn: bool,
    pub supports_steer: bool,
    pub supports_follow_up: bool,
    pub supports_interrupt: bool,
    pub supports_images: bool,
    pub supports_audio: bool,
    pub supports_resources: bool,
    pub supports_extensions: bool,
    pub supports_mcp: bool,
    pub supports_interactions: bool,
    #[serde(default)]
    pub supports_append_instructions: bool,
    #[serde(default)]
    pub supports_additional_dirs: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderStatus {
    pub provider_id: ProviderId,
    pub available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binary_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub capabilities: Capabilities,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    Text {
        text: String,
    },
    Blob {
        mime_type: String,
        data_base64: String,
    },
    Resource {
        uri: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        locator: Option<serde_json::Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        inline_text: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnMode {
    #[default]
    Normal,
    Steer,
    FollowUp,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TurnInput {
    pub blocks: Vec<ContentBlock>,
    #[serde(default)]
    pub mode: TurnMode,
}

/// What became of an accepted `TurnInput`.
///
/// A provider may run several turns for one input, e.g. one per round of tool calls, so
/// `TurnFinished` for `turn_id` does not mean the work is done: `SessionState::Idle` does.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TurnReceipt {
    /// Opens a turn of its own; `turn_id` is the first one.
    Started { turn_id: TurnId },
    /// Joined a turn that was already running.
    Steered { turn_id: TurnId },
    /// Waits for the provider to pick it up, in a turn not known yet. An idle provider may hold
    /// it until the next normal input.
    Queued,
    /// Consumed without a turn, e.g. by a provider-side command. No turn events follow.
    Handled,
}

impl TurnReceipt {
    pub fn turn_id(&self) -> Option<&TurnId> {
        match self {
            Self::Started { turn_id } | Self::Steered { turn_id } => Some(turn_id),
            Self::Queued | Self::Handled => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum McpServerConfig {
    Stdio {
        name: String,
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: BTreeMap<String, String>,
    },
    Http {
        name: String,
        url: String,
        #[serde(default)]
        headers: BTreeMap<String, String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForkSource {
    pub session_id: SessionId,
    /// Optional last turn ID to include in the fork (inclusive). `None` forks from the latest tip.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at_turn_id: Option<TurnId>,
}

impl ForkSource {
    pub(crate) fn validate_result(&self, id: Option<&str>) -> Result<(), HarnessError> {
        match id {
            Some(id) if id == self.session_id.as_str() => Err(HarnessError::Protocol(
                "fork returned the source session ID".into(),
            )),
            Some(id) if !id.is_empty() => Ok(()),
            _ => Err(HarnessError::Protocol("fork returned no session ID".into())),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionSpec {
    pub cwd: PathBuf,
    /// Extra instructions appended to the harness's default system/developer prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub append_instructions: Option<String>,
    /// Additional absolute directories the session may access alongside `cwd`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub additional_dirs: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume: Option<SessionId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fork_from: Option<ForkSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(default)]
    pub mcp_servers: Vec<McpServerConfig>,
    #[serde(default)]
    pub provider_opts: serde_json::Value,
    /// Set on the provider process, after `env_remove`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Inherited variables the provider process must not see.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env_remove: Vec<String>,
}

impl SessionSpec {
    pub(crate) fn instructions(&self) -> Option<&str> {
        self.append_instructions
            .as_deref()
            .filter(|s| !s.trim().is_empty())
    }

    pub(crate) fn unique_dirs(&self) -> impl Iterator<Item = &PathBuf> {
        let mut seen = std::collections::HashSet::new();
        self.additional_dirs
            .iter()
            .filter(move |dir| seen.insert(*dir))
    }

    pub(crate) fn validate_context(&self, caps: &Capabilities) -> Result<(), HarnessError> {
        if let Some(dir) = self.additional_dirs.iter().find(|dir| !dir.is_absolute()) {
            return Err(HarnessError::InvalidArgument(format!(
                "additional_dirs requires absolute paths: {}",
                dir.display()
            )));
        }
        if self.instructions().is_some() && !caps.supports_append_instructions {
            return Err(HarnessError::Unsupported(
                "context.instructions.append".into(),
            ));
        }
        if !self.additional_dirs.is_empty() && !caps.supports_additional_dirs {
            return Err(HarnessError::Unsupported("sandbox.additional_dirs".into()));
        }
        Ok(())
    }

    pub(crate) fn validate_fork_options(&self, supports_at_turn: bool) -> Result<(), HarnessError> {
        if let Some(fork) = &self.fork_from {
            if self.resume.is_some() {
                return Err(HarnessError::InvalidArgument(
                    "resume and fork_from are mutually exclusive".into(),
                ));
            }
            if fork.at_turn_id.is_some() && !supports_at_turn {
                return Err(HarnessError::Unsupported("session.fork_at_turn".into()));
            }
        }
        Ok(())
    }

    pub(crate) fn validate_fork_support(&self, caps: &Capabilities) -> Result<(), HarnessError> {
        self.validate_fork_options(caps.supports_fork_at_turn)?;
        if self.fork_from.is_some() && !caps.supports_fork {
            return Err(HarnessError::Unsupported("session.fork".into()));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSummary {
    pub provider_id: ProviderId,
    pub session_id: SessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage_path: Option<PathBuf>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionFilter {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelInfo {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModeInfo {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_level: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub available_models: Vec<ModelInfo>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub available_modes: Vec<ModeInfo>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionConfigPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_level: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub options: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandDescriptor {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    Starting,
    Idle,
    Running,
    Closed,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnStatus {
    Completed,
    Cancelled,
    Failed,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Usage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    /// Context window occupancy after the turn, not the cumulative spend
    /// across its model calls.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
}

pub const CONTEXT_USAGE_NAMESPACE: &str = "context_usage";

impl HarnessEvent {
    /// Standalone context-window update outside `TurnFinished`; `None` when
    /// neither figure is known. Unknown fields are omitted from the payload.
    pub fn context_usage(
        context_tokens: Option<u64>,
        context_window: Option<u64>,
    ) -> Option<HarnessEvent> {
        let mut payload = serde_json::Map::new();
        if let Some(tokens) = context_tokens {
            payload.insert("context_tokens".into(), tokens.into());
        }
        if let Some(window) = context_window {
            payload.insert("context_window".into(), window.into());
        }
        (!payload.is_empty()).then(|| HarnessEvent::Extension {
            namespace: CONTEXT_USAGE_NAMESPACE.into(),
            payload: serde_json::Value::Object(payload),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageRole {
    System,
    User,
    Assistant,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ItemKind {
    Message {
        role: MessageRole,
    },
    Reasoning,
    ToolCall {
        name: String,
        #[serde(default)]
        arguments: serde_json::Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
    },
    Subagent {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prompt: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ItemDelta {
    Text {
        text: String,
    },
    Reasoning {
        text: String,
    },
    ToolInput {
        arguments: serde_json::Value,
    },
    ToolOutput {
        output: serde_json::Value,
        #[serde(default)]
        is_error: bool,
    },
    Diff {
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        old_text: Option<String>,
        new_text: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemStatus {
    Completed,
    Cancelled,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InteractionOption {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum InteractionKind {
    Permission {
        title: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        options: Vec<InteractionOption>,
    },
    Confirm {
        title: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
    Select {
        title: String,
        options: Vec<InteractionOption>,
    },
    TextInput {
        title: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        placeholder: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prefill: Option<String>,
        #[serde(default)]
        multiline: bool,
    },
    Custom {
        method: String,
        payload: serde_json::Value,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InteractionRequest {
    pub id: InteractionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<TurnId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_id: Option<ItemId>,
    pub kind: InteractionKind,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum InteractionAnswer {
    Selected { option_id: String },
    Confirmed { confirmed: bool },
    Text { value: String },
    Cancelled,
    Custom { payload: serde_json::Value },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InteractionResponse {
    pub id: InteractionId,
    pub answer: InteractionAnswer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeLevel {
    Info,
    Warning,
    Error,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HarnessEvent {
    SessionReady {
        session_id: SessionId,
        config: SessionConfig,
        #[serde(default)]
        commands: Vec<CommandDescriptor>,
    },
    SessionStateChanged {
        state: SessionState,
    },
    TurnStarted {
        turn_id: TurnId,
    },
    TurnFinished {
        turn_id: TurnId,
        status: TurnStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<Usage>,
    },
    ItemStarted {
        turn_id: TurnId,
        item_id: ItemId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_item_id: Option<ItemId>,
        kind: ItemKind,
    },
    ItemDelta {
        turn_id: TurnId,
        item_id: ItemId,
        delta: ItemDelta,
    },
    ItemFinished {
        turn_id: TurnId,
        item_id: ItemId,
        status: ItemStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output: Option<serde_json::Value>,
    },
    InteractionRequested(InteractionRequest),
    InteractionResolved {
        id: InteractionId,
    },
    ConfigUpdated(SessionConfig),
    Notice {
        level: NoticeLevel,
        message: String,
    },
    Extension {
        namespace: String,
        payload: serde_json::Value,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StdioCommand {
    SendTurn {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        input: TurnInput,
    },
    Interrupt {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
    },
    RespondInteraction {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        response: InteractionResponse,
    },
    UpdateConfig {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        patch: SessionConfigPatch,
    },
    SendExtension {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        namespace: String,
        payload: serde_json::Value,
    },
    Close {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StdioEnvelope {
    Event {
        event: HarnessEvent,
    },
    Response {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        ok: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        data: Option<serde_json::Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
}
