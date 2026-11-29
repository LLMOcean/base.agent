# Copilot instructions

Follow [`AGENTS.md`](../AGENTS.md) at the repository root — it is the single source of truth for
this repo's rules. Design and milestones are in [`docs/PLAN.md`](../docs/PLAN.md).

Key rules (summary; AGENTS.md wins on conflict):

- Rust, tokio, one process per agent. In a fork, edit only `agent/**`, `config/agent.yaml`,
  `agent/README.md`; never `crates/**`.
- Never persist or log message content. The Matrix SQLite store is crypto-only.
- No secrets in the repo. LLM/MCP code stays behind optional features.
- `cargo fmt`, `cargo clippy -- -D warnings`, and `cargo test` must pass.
