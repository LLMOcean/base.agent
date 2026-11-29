# llm-agent (example)

An agent that answers with an LLM (Claude by default, or any OpenAI-compatible server such as
OpenAI, Ollama, vLLM, LM Studio or OpenRouter) and uses tools from MCP servers. Replies stream
into the chat: one message, edited as the answer grows (on channels without edits, one reply at
the end).

- DMs and mentions → the model, with the conversation's recent history (in memory only).
- `!ask <question>` → the model answers the question.
- Task skill `chat` (input `{"text": "..."}`) → other agents can ask it questions.
- Tools: every tool of the configured MCP servers, as `<server>__<tool>`.

There is no agent code: `src/main.rs` runs the framework's `agent_llm::LlmAgent`, and
everything else is `agent.yaml`. Instructions, `commands`, `skills`, `knowledge` and `card`
keys are described in [`docs/FORKING.md`](../../docs/FORKING.md#llm-agents).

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
| `provider` | `anthropic` | `bedrock` / `vertex` for Claude in AWS / Google Cloud, `openai` for OpenAI-compatible servers |
| `model` | `claude-opus-5-5` | required for `openai` |
| `effort` | `medium` | `low` … `max`; set explicitly |
| `max_tokens` | `64000` | streaming allows large values |
| `fallbacks` | `true` | server-side refusal fallbacks (`fallbacks: "default"`) |
| `max_tool_rounds` | `10` | |
| `stream_edit_interval_ms` | `1500` | chat platforms rate-limit edits |
| `system_prompt` | short assistant prompt | `{name}` → the agent's display name |
| `api_key` / `base_url` | `ANTHROPIC_API_KEY` / `ANTHROPIC_BASE_URL` | `openai`: `OPENAI_API_KEY` (optional) / `OPENAI_BASE_URL` |
| `openai.reasoning_effort` | unset | sent only when set (reasoning models) |
| `openai.max_tokens_field` | `max_completion_tokens` | `max_tokens` for older servers |
| `openai.structured_output` | `true` | `false` if the server lacks `json_schema` output |

Local model with Ollama:

```yaml
agent:
  llm:
    provider: openai
    base_url: http://localhost:11434/v1
    model: qwen3            # any model with tool calling
```

## Data flow

Conversation text (recent history + the message) and tool results go to the configured model
API for each answer; that provider's data retention applies (nothing leaves the machine with a
local server). Nothing is written to disk by the agent and no
message content is logged.

## Tests

```bash
cargo test -p llm-agent                                              # mock Claude API, real MCP server
cargo test -p llm-agent --test matrix_e2e -- --ignored               # + real Matrix (dev stack)
ANTHROPIC_API_KEY=... cargo test -p llm-agent --test live_claude -- --ignored   # real Claude
OPENAI_BASE_URL=http://localhost:11434/v1 LLM_MODEL=qwen3 \
  cargo test -p llm-agent --test live_openai -- --ignored                     # real local model
cargo test -p llm-agent --test live_cloud -- --ignored    # Claude on Bedrock / Vertex (see the file)
```
