//! Concurrent coding agents sharing a provider, tool executor and request budget.
pub mod actor;
pub mod cache;
pub mod engine;
pub mod llm;

pub use actor::{AgentReport, AgentSpec, AgentState, ToolExecutor};
pub use async_trait::async_trait;
pub use cache::shared_cache_env;
pub use engine::{SwarmEngine, SwarmSnapshot};
pub use llm::{
    AnthropicProvider, ChatMessage, LlmProvider, LlmResponse, OpenAiCompatProvider, ProviderConfig,
    ToolCall, ToolSchema,
};

#[cfg(test)]
mod tests;
