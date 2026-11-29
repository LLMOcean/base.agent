# AGENTS.md

Instructions for AI coding assistants (Claude Code, OpenAI Codex, OpenCode, Cursor, Gemini CLI,
GitHub Copilot, and others) working in this repository. This file is the **single source of
truth**; tool-specific files (`CLAUDE.md`, `GEMINI.md`, `.cursor/rules/`, `.github/copilot-instructions.md`)
only point here.

## Project

`base-agent` is a Rust **template repository** for messaging agents. Each agent runs as its own
process, connects to messaging channels (Matrix/Element as the backbone, plus Mattermost and NATS),
reads messages and responds — with or without an LLM. New agents are created by **forking** this repo.

Full design and milestones: [`docs/PLAN.md`](docs/PLAN.md). Read it before making structural changes.
Agent-to-agent wire format: [`docs/PROTOCOL.md`](docs/PROTOCOL.md) — keep it in sync with
`agent_core::a2a` and the Matrix adapter.
If this repo is a fork, also read [`agent/README.md`](agent/README.md) for agent-specific context.

## Repository zones (critical)

| Path | Owner | Rule |
|---|---|---|
| `crates/**` | Upstream framework | In a **fork**, do not edit. Framework changes go upstream. |
| `examples/**`, `deploy/**`, `scripts/**`, `.github/**`, `docs/**`, `templates/**`, `.agents/**`, `.claude/**` | Upstream | Same as above. |
| `agent/**` | Fork | The agent itself. Agent-specific code goes here only. |
| `config/agent.yaml`, `agent/README.md` | Fork | Agent config and description. |
| `config/agent.example.yaml` | Upstream | Reference config; keep in sync with config structs. |

To tell whether you are in the base repo or a fork: a fork has an `upstream` remote
(`git remote -v`) and a renamed `identity.id` in `config/agent.yaml` (the base repo's is
`echo-agent`). If unsure, ask. Fork workflow: [`docs/FORKING.md`](docs/FORKING.md).

In a fork:
- The crate stays named `agent` (upstream tooling builds `-p agent`); identity lives in
  `config/agent.yaml`. Rename with `scripts/new-agent.sh`, not by hand.
- Add dependencies to `agent/Cargo.toml` with versions, never to the workspace `Cargo.toml`.
- If a task needs a framework change, say so and suggest an upstream PR instead of editing
  `crates/`.

When working in the base repo, keep framework changes backward compatible where possible. Any
breaking change to the public API (`agent_core::prelude`, the `Agent`/`Handler`/`ChannelAdapter`/
`Middleware` traits, config keys) requires a `CHANGELOG.md` entry with migration notes.

## Hard rules

1. **No message persistence.** Never write message content (text, attachments, payloads) to disk,
   a database, or any external store. Conversation context is in-memory only, bounded by TTL and size.
2. **Matrix store is crypto-only.** The SQLite store holds encryption keys and device identity only
   (plus a `device_id` file). Room state, event cache and media stay in memory: never enable
   matrix-sdk's `sqlite` feature or `sqlite_store()`. Never reuse a device ID with a new store
   (device keys can't change); a new store gets a new device. Do not change this.
3. **Never log message content.** Logs, traces, metrics (incl. label values) and audit records carry metadata only
   (IDs, sender ID, channel, handler, outcome, latency). No message bodies, no LLM prompts or
   completions, unless behind an explicit debug flag that is off by default and documented.
4. **No secrets in the repo.** Tokens, passwords and keys come from environment variables or a
   secret manager (locally: `.env`, loaded at startup without overriding set variables; keep
   `.env.example` in sync with new secrets). Never commit `.env`, crypto stores, or real
   `config/agent.yaml` secrets, and never print secret values (errors name positions only).
5. **LLM is optional.** LLM and MCP code lives in `agent-llm` (MCP behind its `mcp` feature;
   `agent-mcp` re-exports it), which an agent depends on only if it uses it. Core crates must
   compile and work without it.
   `agent-llm` sends conversation text to the model provider — that is its purpose — but never
   logs prompts, completions or tool inputs/outputs (metadata only: tokens, timings, tool names).
6. **One process = one agent = one Matrix identity.** Do not add multi-agent hosting in one process.
7. **Channel independence.** `agent-core` must not depend on any channel crate. Handlers see only
   `Envelope`/`TurnContext`, never platform-specific types.

## Rust conventions

- Edition 2024, stable toolchain. Async runtime: `tokio`.
- Libraries use `thiserror` for errors; binaries/`agent-runtime` may use `anyhow`.
- No `unwrap()`/`expect()` outside tests and provably-infallible cases (comment why).
- Logging via `tracing` only — no `println!`/`eprintln!` outside the CLI adapter.
- Public items in framework crates get doc comments. Keep the public API small; re-export through
  `agent_core::prelude`.
- Prefer bounded channels (`tokio::sync::mpsc::channel(n)`) over unbounded ones.
- New dependencies: prefer well-maintained crates already in the plan (see `docs/PLAN.md` §7);
  add them to `[workspace.dependencies]` and reference with `workspace = true`.

## Commands

```bash
cargo fmt --all
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-features
cargo test --workspace --no-default-features   # core must work without optional features
cargo run -p agent -- --channel cli            # chat with the agent locally
./deploy/dev.sh up                             # local Synapse (:8018) + Element (:8088), dev users
./deploy/dev.sh agent                          # run the agent on Matrix with dev secrets
./deploy/dev.sh up-all                         # + Jaeger (:16686) and the agent container (:8090)
docker build -f deploy/Dockerfile -t my-agent .  # agent image
cargo test -p agent-runtime --test matrix_e2e -- --ignored   # E2EE test against the dev stack
cargo test -p llm-agent --test matrix_e2e -- --ignored        # LLM streaming on Matrix (mock Claude)
OPENAI_BASE_URL=http://localhost:11434/v1 LLM_MODEL=qwen3 \
  cargo test -p llm-agent --test live_openai -- --ignored     # real local model (Ollama), optional
./deploy/dev.sh mattermost                     # + Mattermost (:8065) with bot tokens
cargo test -p agent-runtime --test channels_e2e -- --ignored  # NATS, Mattermost, all three at once
```

All of fmt, clippy and tests must pass before a change is considered done.

## Testing

- Unit-test pipeline pieces (dedupe, filters, router, context TTL) in their crates.
- Use the CLI/mock adapter for handler and end-to-end tests; never require a live server in
  `cargo test`. Integration tests against the docker-compose stack go behind `#[ignore]` or a
  feature flag.
- Keep the "no plaintext in the Matrix store" test passing.
- LLM agents: behavior changes (prompts, tools, models) get an eval scenario
  (`agent/evals/*.yaml`, see `docs/LLM.md`); CI runs them with the mock model.

## Building an agent in a fork (start here)

1. Skills for the common tasks are in `.agents/skills/` (Codex) and `.claude/skills/` (Claude
   Code): `build-llm-agent`, `add-tool`, `add-handler`, `add-eval`, `debug-agent`,
   `update-from-upstream`. Use them.
2. After **every** change to `config/agent.yaml` or `agent/**`, run
   `cargo run -q -p agent -- check --json` and fix all `error`s and `warning`s (typos come with
   a "did you mean"). Claude Code does this automatically for config edits (project hook).
3. Test with `agent_llm::testing::TestAgent` (LLM agents) and eval scenarios in
   `agent/evals/`; `cargo test -p agent` must pass. Never call a real model in tests.
4. `cargo run -q -p agent -- doctor --json` checks the live setup (logins, API key, MCP).
   `cargo run -q -p agent -- dev` opens a browser playground (http://127.0.0.1:8099) with a
   per-turn inspector; it restarts on config/asset changes.
5. Only edit fork-owned files (`agent/**`, `config/agent.yaml`, `agent/README.md`,
   `.env.example`); refresh `config/agent.schema.json` with `cargo run -q -p agent -- schema`.

## Common tasks

- **Add a handler (fork):** implement `Handler` in `agent/src/handlers/`, register it in
  `Agent::routes`. Recent conversation messages are available via `ctx.history()`
  (in memory only; don't copy them anywhere persistent).
- **Serve a skill to other agents (fork):** list it in `Agent::card`, register
  `r.task("<skill-id>", Handler)`; the handler reads `ctx.task` and its reply becomes the output.
- **Use another agent (fork):** `ctx.find_peer("<skill>")`, then `ctx.request(&peer.user_id,
  skill, input, timeout)`. A `Failed` status is a normal result, not an error. LLM agents:
  `peers.enabled` turns discovered skills into tools; `subagents` add `delegate_<name>` tools
  (nested loop, tool subset of what the user may use, no further delegation).
- **LLM agent (fork):** start with `scripts/new-agent.sh <id> --llm`: the agent is
  `agent_llm::LlmAgent<Extension>`; behavior (model, instructions, commands, skills, knowledge,
  MCP) is config in the `agent:` section, Rust goes in the `LlmExtension` (`agent/src/lib.rs`).
  Lower level: embed `LlmConfig` in your config, `config.llm.build_provider()`
  (`llm.provider: anthropic | openai`), register `LlmHandler` routes. See `examples/llm-agent`
  and `docs/LLM.md`. Knowledge = operator documents loaded at startup, never messages. Own
  tools: `agent_llm::tool(name, desc, |args: T, ctx| async {..})` with
  `T: Deserialize + JsonSchema`. Workflow steps in handlers: `Llm::{ask, extract, classify}`.
  Code talks to providers only through the neutral `agent_llm::model` types. Claude via raw HTTP
  (no official Rust SDK): default model `claude-opus-5-5`, effort set explicitly, server-side
  refusal fallbacks on, streaming on, no `temperature`/`thinking` fields, tool inputs validated
  before running. Tests use `agent_llm::testing` (`MockProvider`, `MockServer`, feature
  `testing`); never call a real model API from `cargo test`.
- **Access & approvals:** prefer config (`access:`) over code; in code use
  `Router::restrict`, `restrict_skill`, `require_approval` (config overrides) and
  `ctx.has_role(..)`. Never bypass the router's checks by calling handlers directly. Approvals
  live in memory (lost on restart, by design). New channels must deliver reactions as
  `MessageKind::Reaction` envelopes (`Envelope::with_reaction`) and media as
  `Content::attachments` with `ChannelAdapter::fetch_attachment` (download on demand, enforce
  `max_bytes`, never cache to disk). A handler that must wait for a
  human mid-turn uses `ctx.approval_handle(msg)` (the runtime delivers decisions directly; never
  wait for them through the conversation). LLM tools: `tools.roles` / `tools.approval` /
  `limits` in the `LlmAgent` config (`agent_llm::safety`); approval-gated tools are refused in
  agent-to-agent tasks.
- **Guardrails:** inbound checks are `Middleware`; outbound checks implement `OutboundGuard`
  (return them from `Agent::outbound_guards`). Everything sent goes through `ctx.send`/`ctx.edit`
  so guards (incl. the built-in secret redaction) apply — don't call `ChannelAdapter::send` from
  handlers. Audit events use `target: "audit"` and carry metadata only.
- **Matrix tests:** every e2e test uses its own Matrix accounts (agents delete their account's
  old devices, so shared accounts break parallel tests).
- **Add a channel adapter (upstream):** new crate `crates/channel-<name>`, implement
  `ChannelAdapter`, declare honest `Capabilities`, map to/from `Envelope`, add a feature flag in
  `agent-runtime`, document config keys in `config/agent.example.yaml`. Carry the agent marker
  and payload (`agent_core::a2a::{AGENT_MARKER, PAYLOAD_FIELD}`) and set `Sender::is_bot` for
  agent senders; only deliver live messages (no replay after restart) unless the channel has a
  durable, acked queue; document the binding in `docs/PROTOCOL.md`. See `channel-nats` (simple)
  and `channel-mattermost` (REST + WebSocket) as templates.
- **TLS:** all crates must use rustls with the `aws-lc-rs` provider (`cargo tree -i ring` must
  be empty); two providers in one binary make rustls panic at runtime.
- **Add agent config (fork):** extend the fork's `Agent::Config` struct; values live under the
  `agent:` section of `config/agent.yaml`.

## Git

- Small, focused commits; Conventional Commit prefixes (`feat:`, `fix:`, `docs:`, `refactor:`,
  `test:`, `chore:`), with scope when useful (`feat(matrix): ...`).
- In a fork, keep framework updates as merges from `upstream/main`; don't rewrite upstream history.
