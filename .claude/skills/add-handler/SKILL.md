---
name: add-handler
description: Add deterministic behavior to a base-agent fork — a command, a task skill for other agents, or a workflow step that uses the model for one decision (classify/extract). Use when the agent must follow fixed logic instead of free-form chat.
---

# Add a handler (fixed logic)

- **Echo-style agent** (`impl Agent`): implement `Handler` in `agent/src/handlers/`, register it
  in `Agent::routes` (`r.command("name", H)`, `r.task("skill-id", H)`, `r.mention(H)`), list
  task skills in `Agent::card`.
- **LLM agent** (`LlmAgent<Extension>`): register in `LlmExtension::routes`
  (`fn routes(&self, r: &mut Router, chat: &LlmHandler)`); keep an `Llm` from
  `agent.llm()` in `init`.

Workflow steps with one model call (cheaper and more predictable than a chat):
```rust
let route = self.llm.classify("Route support requests.", &text, &["billing", "bug", "other"]).await?;
#[derive(Deserialize, JsonSchema)] struct Ticket { title: String, priority: u8 }
let ticket: Ticket = self.llm.extract("Turn the message into a ticket.", &text).await?;
```
Use a cheaper model for such steps: `agent.llm().with_model("claude-haiku-5-5")`.

Handler rules: reply through the return value or `ctx.send`/`ctx.edit` (never call the channel
directly); use `ctx.has_role(..)` for checks; peers via `ctx.find_peer(skill)` +
`ctx.request(..)`; never log message text.

Test with `TestAgent` (LLM agents) or `channel_cli::MemoryChannel` + `agent_runtime::run_with`
(see `agent/tests/`). Finish with `cargo run -q -p agent -- check --json`, `cargo clippy -p agent
--all-targets -- -D warnings`, `cargo test -p agent`.
