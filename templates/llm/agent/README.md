# LLM agent

An LLM agent built on `agent_llm::LlmAgent`.

- Settings: the `agent:` section of `config/agent.yaml` (model, instructions, commands, skills,
  knowledge, MCP servers). API key: `ANTHROPIC_API_KEY` in `.env`.
- Rust tools and handlers: `agent/src/lib.rs` (`Extension`).
- Tests: `cargo test -p agent` (mock model API). Evals: `agent/evals/*.yaml`, run by
  `cargo test -p agent --test evals`; `EVAL_LIVE=1` runs them against the real model.
