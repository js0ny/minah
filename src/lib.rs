pub mod contract;
pub mod error;
pub mod provider;
pub mod providers;

pub use contract::{
    Capabilities, CommandDescriptor, ContentBlock, ForkSource, HarnessEvent, InteractionAnswer,
    InteractionId, InteractionKind, InteractionOption, InteractionRequest, InteractionResponse,
    ItemDelta, ItemId, ItemKind, ItemStatus, McpServerConfig, MessageRole, ModeInfo, ModelInfo,
    NoticeLevel, ProviderId, ProviderStatus, SessionConfig, SessionConfigPatch, SessionFilter,
    SessionId, SessionSpec, SessionState, SessionSummary, StdioCommand, StdioEnvelope, TurnId,
    TurnInput, TurnMode, TurnReceipt, TurnStatus, Usage,
};
pub use error::HarnessError;
pub use provider::{EventReceiver, HarnessProvider, HarnessSession, ProviderRegistry};
pub use providers::default_registry;
