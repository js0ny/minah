pub mod acp;
pub mod claude;
pub mod codex;
mod commands;
mod interaction;
pub mod pi;
pub(crate) mod process;

use crate::provider::ProviderRegistry;
use crate::providers::acp::antigravity::antigravity_provider;
use crate::providers::claude::ClaudeProvider;
use crate::providers::codex::CodexProvider;
use crate::providers::pi::PiProvider;

pub fn default_registry() -> ProviderRegistry {
    let mut registry = ProviderRegistry::new();
    registry.register(Box::new(PiProvider::new()));
    registry.register(Box::new(antigravity_provider()));
    registry.register(Box::new(ClaudeProvider::new()));
    registry.register(Box::new(CodexProvider::new()));
    registry
}
