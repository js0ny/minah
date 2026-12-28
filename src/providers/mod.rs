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

#[cfg(test)]
fn context_specs() -> [(&'static str, crate::contract::SessionSpec); 3] {
    use crate::contract::{ForkSource, SessionSpec};
    let start: SessionSpec = serde_json::from_value(serde_json::json!({
        "cwd": "/work", "append_instructions": "--extra text"
    }))
    .unwrap();
    let resume = SessionSpec {
        resume: Some("source".into()),
        ..start.clone()
    };
    let fork = SessionSpec {
        fork_from: Some(ForkSource {
            session_id: "source".into(),
            at_turn_id: None,
        }),
        ..start.clone()
    };
    [("start", start), ("resume", resume), ("fork", fork)]
}
