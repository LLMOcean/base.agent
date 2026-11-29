---
name: build-llm-agent
description: Set up or change an LLM agent in a base-agent fork — model/provider, instructions, commands, skills, knowledge, MCP servers, web/HTTP tools, tool permissions and approvals. Use when asked to create, configure or change what an LLM agent does.
---

# Build an LLM agent (base-agent fork)

Most behavior is **config** in the `agent:` section of `config/agent.yaml`; Rust goes in the
extension in `agent/src/lib.rs`. Never edit `crates/**` in a fork (upstream code).

1. Not an LLM agent yet? `scripts/new-agent.sh <id> --llm` (once, in a fresh fork).
2. Edit `config/agent.yaml` → `agent:`. Keys (all optional; full reference with docs in
   `config/agent.schema.json`, guide in `docs/LLM.md`):
   - `llm`: `provider` (anthropic | openai | bedrock | vertex), `model`, `effort`, `base_url`.
   - `instructions`: `system` (inline) or `file`. `{name}`/`{agent_id}` placeholders only.
   - `commands`: `name: "prompt with {args}"` → `!name …` answered by the model.
   - `skills`: tasks other agents can send (`id`, `description`, `prompt` with `{text}`).
   - `knowledge`: `{path, include}` → `search_knowledge` tool over local documents.
   - `mcp.servers`, `web` (fetch/search), `http_tools` (REST endpoints), `files`.
   - `tools.roles` / `tools.approval` (who may use a tool / which need an approver's ✅),
     `limits`, `peers`, `subagents`.
3. Secrets never go in the config: put them in `.env` (`ANTHROPIC_API_KEY`,
   `BASE_AGENT__CHANNELS__MATRIX__PASSWORD`, `${env:NAME}` in `http_tools` headers) and list the
   names in `.env.example`.
4. Verify — always, after every change:
   ```bash
   cargo run -q -p agent -- check --json     # typos (with "did you mean"), secrets, files
   cargo test -p agent                       # TestAgent tests + eval scenarios (mock model)
   cargo run -q -p agent -- chat             # try it in the terminal (needs the API key)
   ```
   Fix every `error` and `warning` that `check` reports before finishing.
5. Behavior changed? Add or update an eval scenario (skill `add-eval`).

Rules: no message content in logs; never store messages (history is in memory only);
approval-gated tools are refused in agent-to-agent tasks.
