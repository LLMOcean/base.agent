# Building LLM agents

`agent-llm` turns a base-agent into an LLM agent. Most agents are **config only**
(`agent_llm::LlmAgent`); Rust goes in an `LlmExtension` when you need your own tools or
workflow steps. Start a fork with `scripts/new-agent.sh <id> --llm`, or from a complete example:
`--template support` (knowledge + shop API + approved refunds), `research` (web search, fetch,
sub-agent), `ops` (role-restricted API tools, approved restarts) or `triage` (a Rust workflow).

Try it with `cargo run -q -p agent -- dev`: a browser playground (http://127.0.0.1:8099) where
you chat as any user, approve tool calls with buttons, and see every turn's model calls, tool
calls, tokens and latency; it restarts when you change the config or `agent/assets/`.

Before you finish any change: `cargo run -q -p agent -- check` (typos, secrets, files),
`cargo test -p agent` (`TestAgent` tests and evals). Coding assistants find step-by-step skills
in `.agents/skills/` and `.claude/skills/`.

The same rules as every agent apply: no message persistence (conversation context is in
memory), no message content in logs, metrics or traces, secrets from the environment.

## 1. A chat agent

```yaml
# config/agent.yaml
agent:
  llm:
    provider: anthropic          # or openai (OpenAI, Ollama, vLLM, LM Studio, OpenRouter, ...)
    model: claude-opus-5-5
    effort: medium
  instructions:
    system: >-
      You are {name}, the support assistant of ACME. Answer briefly and politely.
```

DMs, mentions and `!ask …` go to the model with the conversation's recent history. Replies
stream by editing one message where the channel supports edits. `ANTHROPIC_API_KEY` (or
`OPENAI_API_KEY` / `OPENAI_BASE_URL`) comes from `.env`.

Local model: `provider: openai`, `base_url: http://localhost:11434/v1`, `model: qwen3` (any
model with tool calling).

Claude in your cloud account:

| `provider` | Settings | Credentials |
|---|---|---|
| `bedrock` | `bedrock.region` (or `AWS_REGION`); model IDs get the `anthropic.` prefix | `AWS_BEARER_TOKEN_BEDROCK`, or `AWS_ACCESS_KEY_ID` / `AWS_SECRET_ACCESS_KEY` (/ `AWS_SESSION_TOKEN`) — SigV4 |
| `vertex` | `vertex.project` (or `GOOGLE_CLOUD_PROJECT`), `vertex.region` (default `global`) | `gcloud auth application-default login`, the GCP metadata server (GKE, Cloud Run, GCE), or `GOOGLE_OAUTH_ACCESS_TOKEN` |

Server-side refusal fallbacks exist only on the Claude API; on Bedrock and Vertex a refusal ends
the turn with a short "can't help" reply. Older Bedrock deployments may reject
`eager_input_streaming` on tools: set `llm.eager_input_streaming: false` there.

## 2. Commands and skills from prompts

```yaml
agent:
  commands:                      # !summarize focus on decisions
    summarize: "Summarize the recent conversation in 5 bullets. Focus: {args}"
  skills:                        # tasks other agents can send; listed on the agent card
    - id: translate
      description: 'Translates text to German. Input: {"text": "..."}.'
      prompt: "Translate to German, output only the translation: {text}"
```

## 3. Tools

From MCP servers (`mcp.servers`), the knowledge base, peers, sub-agents — or Rust:

```rust
#[derive(Deserialize, JsonSchema)]
struct Lookup {
    /// The order number, e.g. "4711".
    order_id: String,
}

// LlmExtension::init
agent.tool(agent_llm::tool("lookup_order", "Look up an order's status.",
    |args: Lookup, ctx| async move { shop.status(&args.order_id, &ctx.sender.id).await }));
```

The schema comes from the type (doc comments become descriptions), inputs are validated before
the function runs, and `Err(e)` goes back to the model as an error it can recover from. Tools
see a `ToolContext`: sender, roles, conversation, peers.

## 4. Web, APIs and files

```yaml
agent:
  web:
    fetch: { enabled: true, deny_domains: ["*.corp.example.com"] }  # web_fetch tool
    search: { backend: claude }       # claude | brave | tavily | searxng
  http_tools:                         # your REST APIs as typed tools
    - name: get_order
      description: Look up an order by its number.
      url: "https://shop.internal/api/orders/{order_id}"
      headers: { Authorization: "Bearer ${env:SHOP_TOKEN}" }
  files: { enabled: true, max_bytes: 10000000 }   # images/PDFs/text files sent in chat
```

- `web_fetch` reaches only public addresses (every resolved address and every redirect is
  checked, and the connection is pinned to the checked address), returns readable text, and
  honors `allow_domains` / `deny_domains`.
- `web_search` with `backend: claude` is Claude's server-side search (Claude API; the basic
  version on Vertex; not on Bedrock). `brave` (`BRAVE_API_KEY`), `tavily` (`TAVILY_API_KEY`) and
  `searxng` (`base_url`, self-hostable) run as normal tools. `fetch.native: true` uses Claude's
  server-side fetch instead.
- `http_tools`: the scheme and host are fixed in config; the model fills `{placeholders}`
  (percent-encoded in the path and query; `"{x}"` in `body` keeps x's JSON type). `${env:NAME}`
  values are read at startup and never logged. Default input schema: every placeholder as a
  string; set `input_schema` for types, enums and descriptions.
- Files: images (PNG, JPEG, GIF, WebP) and PDFs sent with a message go to the model as image /
  document blocks (OpenAI-compatible: images only), text files as text. They are downloaded on
  demand, in memory, never stored; history keeps an `[image: name]` placeholder.

All of these are ordinary tools for the tool policy: `tools.roles` and `tools.approval` apply
(server-side tools can be role-restricted, not approval-gated). Fetched pages and API
responses are untrusted input.

## 5. Knowledge

```yaml
agent:
  knowledge: { path: knowledge, include: ["**/*.md"] }
```

Files are loaded at startup, split at headings and searched with BM25 through the
`search_knowledge` tool; answers cite `[source: file § heading]`. These are documents you ship,
never chat messages. For large or changing corpora, use an MCP server for your search system.

## 6. Workflows in code

Not everything should be an open-ended agent. `Llm` gives single, typed model calls for
handlers you write yourself (keep it from `LlmAgentBuilder::llm()`):

```rust
// Routing: pick a path, then run ordinary code.
let route = llm.classify("Route support requests.", &text, &["billing", "bug", "other"]).await?;

// Extraction: structured output, validated by serde.
#[derive(Deserialize, JsonSchema)]
struct Ticket { title: String, priority: u8, tags: Vec<String> }
let ticket: Ticket = llm.extract("Turn the message into a ticket.", &text).await?;

// Evaluator-optimizer: draft, critique with a cheaper model, revise.
let draft = llm.ask("Write a release note.", &changes).await?;
let critic = llm.clone().with_model("claude-haiku-5-5");
let review = critic.ask("List concrete problems with this release note.", &draft).await?;
let final_text = llm.ask("Revise the release note.", &format!("{draft}\n\nReview:\n{review}")).await?;
```

Register such handlers in `LlmExtension::routes` (e.g. `r.command("triage", Triage { llm })`).

## 7. Safety

```yaml
agent:
  tools:
    roles: { "tickets__close_*": [support-lead] }            # others never see these tools
    approval: { "tickets__refund": { approvers: [admin] } }  # runs after an approver's ✅
  limits: { max_tool_calls: 25, daily_tokens_per_user: 200000 }
access:
  roles: { admin: ["@ops:example.org"], support-lead: ["*:example.org"] }
```

Approval-gated calls post a request in the conversation; ✅ (or `!approve <id>`) runs the tool,
❌ or expiry returns an error to the model. Agent-to-agent tasks can't use them (no human to
ask). Tool output is marked untrusted in the system prompt; the outbound secret redaction and
inbound guardrails apply to everything the agent sends and receives.

## 8. Multi-agent

```yaml
agent:
  peers: { enabled: true, allow: [billing-agent] }   # ask_billing_agent__<skill> tools
  subagents:                                         # delegate_<name> tools
    - name: researcher
      description: Researches a question in the knowledge base and reports findings.
      instructions: You research questions thoroughly and answer with sources.
      model: claude-haiku-5-5
      tools: [search_knowledge]
```

Peer tools run as agent-to-agent tasks over the channel (Matrix, NATS, Mattermost); a skill's
`input_schema` on its card becomes the tool's input schema. Sub-agents run their own tool loop
with a subset of the tools the current user may use, see only the task (not the chat), and can't
delegate further.

## 9. Evals

```yaml
# agent/evals/order-status.yaml
name: looks up an order before answering
mock:                                 # the model's replies in mock mode
  - tool: lookup_order
    input: { order_id: "4711" }
  - text: Order 4711 has shipped.
turns:
  - user: Where is my order 4711?
    expect:
      tool_calls: [lookup_order]
      contains: [shipped]
      judge: States the shipping status from the tool result and invents nothing.
```

For approval-gated tools, add `approvals: approve` (or `deny`) to the turn: an eval approver
answers each request.

`cargo test -p agent --test evals` runs every scenario against the real agent (config, tools,
policy, runtime) with the scripted mock model: free and deterministic, for CI. `EVAL_LIVE=1`
runs them against the configured model and grades `judge` rubrics with an LLM
(`EVAL_JUDGE_MODEL` to use another model) — use it when you change prompts or models.

## 10. Metrics and traces

`/metrics` (Prometheus): `agent_llm_requests_total{provider,model,outcome}`,
`agent_llm_request_seconds`, `agent_llm_tokens_total{model,kind}`,
`agent_tool_calls_total{tool,outcome}`, `agent_tool_call_seconds`, and
`agent_llm_cost_usd_total{model}` when `llm.pricing` sets prices (USD per million tokens; none
are built in). Traces (OTLP) have `chat {model}` and `execute_tool {tool}` spans with
OpenTelemetry GenAI attributes (`gen_ai.provider.name`, `gen_ai.request.model`,
`gen_ai.usage.*`, `gen_ai.tool.name`, ...). No prompts, completions or tool data anywhere.

## Testing

Never call a real model from `cargo test`. `agent_llm::testing` has `MockProvider` (in-process,
scripted) and `MockServer::{anthropic, openai}` (HTTP mocks of both APIs); the `--llm` template's
tests show both styles.
