//! MCP client for base-agent. Moved into `agent-llm` (feature `mcp`, on by default) so the
//! declarative `LlmAgent` can use it; this crate re-exports it for existing imports.

pub use agent_llm::mcp::*;
