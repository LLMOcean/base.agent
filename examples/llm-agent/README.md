# llm-agent (example)

An agent that answers with Claude and uses tools from MCP servers. Replies stream into the
chat: one message, edited as the answer grows (on channels without edits, one reply at the end).

- DMs and mentions → Claude, with the conversation's recent history (in memory only).
- `!ask <question>` → Claude answers the question.
- Task skill `chat` (input `{"text": "..."}`) → other agents can ask it questions.
- Tools: every tool of the configured MCP servers, as `<server>__<tool>`.

## Run it

```bash
cargo build -p llm-agent              # builds llm-agent and target/debug/mcp-demo-server
./deploy/dev.sh up
export ANTHROPIC_API_KEY=...
BASE_AGENT__CHANNELS__MATRIX__PASSWORD=llm-agent-dev-password \
BASE_AGENT__CHANNELS__MATRIX__STORE_PASSPHRASE=dev-store-passphrase \
  cargo run -p llm-agent -- --config examples/llm-agent/agent.yaml
```

DM `@llm-agent:localhost` in Element (http://localhost:8088, alice / alice-dev-password) and ask
*"Where is order 4711?"* — it calls the demo MCP server's `lookup_order` tool.

## Settings (`agent.llm`)

| Key | Default | |
|---|---|---|
| `model` | `claude-opus-5-5` | |
| `effort` | `medium` | `low` … `max`; set explicitly |
| `max_tokens` | `64000` | streaming allows large values |
| `fallbacks` | `true` | server-side refusal fallbacks (`fallbacks: "default"`) |
| `max_tool_rounds` | `10` | |
| `stream_edit_interval_ms` | `1500` | chat platforms rate-limit edits |
| `system_prompt` | short assistant prompt | `{name}` → the agent's display name |
| `api_key` / `base_url` | `ANTHROPIC_API_KEY` / `ANTHROPIC_BASE_URL` | |

## Data flow

Conversation text (recent history + the message) and tool results go to the Claude API for
each answer; Anthropic's data retention applies. Nothing is written to disk by the agent and no
message content is logged.

## Tests

```bash
cargo test -p llm-agent                                              # mock Claude API, real MCP server
cargo test -p llm-agent --test matrix_e2e -- --ignored               # + real Matrix (dev stack)
ANTHROPIC_API_KEY=... cargo test -p llm-agent --test live_claude -- --ignored   # real Claude
```
