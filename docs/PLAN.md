# Base Agent — Plan

A Rust base repository for building messaging agents. Each agent runs as its **own process**,
connects to messaging channels (Matrix/Element as the backbone, plus Mattermost and NATS),
reads messages, and responds — with or without an LLM.

**This repo is a template.** New agents are created by forking it. The framework code lives
upstream; each fork adds only its own agent logic and pulls framework updates from upstream.

## Decisions

| Topic | Decision |
|---|---|
| Language | Rust (tokio async) |
| Backbone | Matrix (Element clients), E2EE on |
| Other channels | Mattermost, NATS — same adapter trait |
| Deployment | One process per agent (one binary, one Matrix identity) |
| Distribution | Fork this repo per agent; sync framework from `upstream` |
| Message storage | **None.** Only ephemeral in-memory context with TTL |
| LLM | Optional, feature-gated |

## 1. Fork model

The goal: a fork edits only fork-owned paths, so `git merge upstream/main` almost never conflicts.

```
base-agent/
├── crates/                 # FRAMEWORK — upstream-owned, forks do not edit
│   ├── agent-core/         # Envelope, traits, pipeline, router, prelude
│   ├── agent-context/      # ephemeral TTL context, dedupe cache
│   ├── channel-matrix/     # matrix-sdk adapter, E2EE, agent-card events
│   ├── channel-mattermost/ # REST v4 + websocket
│   ├── channel-nats/       # async-nats, core + JetStream
│   ├── channel-cli/        # stdin/stdout adapter for dev & tests
│   ├── agent-llm/          # optional: providers, tools, LlmAgent, knowledge, safety, evals, MCP
│   ├── agent-mcp/          # re-export of agent_llm::mcp (kept for existing imports)
│   ├── agent-telemetry/    # tracing + OpenTelemetry + metrics
│   └── agent-runtime/      # config, lifecycle, shutdown, health/agent-card HTTP
│
├── agent/                  # FORK-OWNED — the agent itself
│   ├── Cargo.toml          # package name, enabled features
│   ├── README.md           # FORK-OWNED description + agent-specific notes for AI tools
│   └── src/
│       ├── main.rs         # base_agent::run(MyAgent)
│       ├── lib.rs          # impl Agent for MyAgent
│       └── handlers/       # agent-specific handlers
├── config/
│   ├── agent.example.yaml  # upstream-owned reference
│   └── agent.yaml          # FORK-OWNED (gitignored secrets via env)
├── examples/               # upstream: echo, command, llm agents
├── deploy/                 # Dockerfile (generic, builds `agent/`), docker-compose dev stack
├── scripts/new-agent.sh    # rename package/agent id/Matrix user after forking
├── .github/workflows/ci.yml# fmt, clippy, test, docker build — inherited by forks
├── AGENTS.md               # AI-assistant rules (single source of truth)
├── CLAUDE.md, GEMINI.md, opencode.json, .cursor/rules/, .github/copilot-instructions.md
│                           # thin per-tool pointers to AGENTS.md
└── docs/
```

**Rules that keep forks mergeable**

- Forks touch only `agent/` and `config/agent.yaml`. Everything else is upstream's.
- Agent-specific config lives under an `agent:` section that the fork deserializes into its own
  typed struct; framework config keys stay upstream-defined.
- The framework exposes a small, stable public API via `agent_core::prelude`. Breaking changes
  are versioned (semver tags + `CHANGELOG.md`) with migration notes.
- Extension points are traits and registration, never "edit the framework file".
- Ships with the default handler set as an example (echo) so a fresh fork runs immediately.

**Creating a new agent**

```bash
# fork on the git host, then:
git clone <fork-url> my-agent && cd my-agent
git remote add upstream <base-agent-url>
./scripts/new-agent.sh my-agent        # sets package name, agent id, defaults
cargo run -p agent -- --channel cli    # talk to it locally
# later:
git fetch upstream && git merge upstream/main
```

## 2. The `Agent` trait (what a fork implements)

```rust
use agent_core::prelude::*;

pub struct WeatherAgent { /* fork state */ }

#[async_trait]
impl Agent for WeatherAgent {
    type Config = WeatherConfig;                       // from `agent:` section of YAML

    fn card(&self) -> AgentCard { /* name, skills, capabilities */ }

    async fn init(cfg: Self::Config, ctx: &InitContext) -> Result<Self>;

    fn routes(&self, r: &mut Router) {
        r.command("weather", WeatherCommand);
        r.mention(LlmHandler::default());              // optional, feature "llm"
        r.fallback(Ignore);
    }

    fn middleware(&self, m: &mut MiddlewareStack) { /* optional extra middleware */ }
}

// agent/src/main.rs
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    agent_runtime::run::<WeatherAgent>().await
}
```

## 3. Storage policy

| Data | Persisted? | Where | Why |
|---|---|---|---|
| Message content / history | **No** — in-memory only, TTL + size cap | Process memory | Policy |
| Dedupe IDs | In-memory, TTL | Process memory | At-least-once delivery |
| Matrix crypto keys / device identity | **Yes (required)** | Encrypted SQLite crypto store | Otherwise new device every restart, cannot decrypt, needs re-verification |
| Matrix sync token | **No** | — | Initial sync rebuilds state; only messages sent after start are handled (no replay) |
| Matrix device ID | Yes | `device_id` file next to the crypto store | The device belongs to the store; a new store gets a new device |
| Config / secrets | Yes | Env vars / config / secret manager | |

- `matrix-sdk` is configured with a **crypto-only** SQLite store (`matrix-sdk-sqlite` with only
  `crypto-store`); state, event cache and media use the in-memory defaults.
- Trade-off: messages sent while the agent is offline are not handled after restart.
- A test inspects the store after a conversation and asserts no message plaintext is present.
- Ephemeral context: per conversation, last N messages or T minutes (default 20 / 30 min).
  Lost on restart by design. If an agent needs more, it re-reads room history from the server.
- Audit log records **metadata only** (who, when, handler, outcome, latency) — never content.

## 4. Architecture

```
          Matrix (Element)           Mattermost          NATS
          [backbone]                 [adapter]           [adapter]
                 \                       |                  /
                  └──── ChannelAdapter trait (async) ──────┘
                                  |
                        Envelope (normalized message)
                                  |
     Pipeline: dedupe → filter(self/bots/edits) → authz → guardrails(in)
                                  |
                       Router (command/mention/room/pattern → handler)
                                  |
              Handler: Rule | Command | FSM | LLM(+tools/MCP)
                                  |
                  guardrails(out) → Responder → originating adapter
                                  |
     Ephemeral context (TTL) · tracing/OTel · metrics · audit (metadata only)
```

**Agent-to-agent over Matrix**

- Each agent = its own Matrix user (e.g. `@weather-agent:server`).
- Agent card published as a state event `io.baseagent.agent.card` in a registry room
  (A2A-card-shaped: name, skills, capabilities, endpoints); also served at
  `/.well-known/agent-card.json`.
- Structured agent messages: normal `m.room.message` with readable `body` plus a custom
  `io.baseagent.payload` field — humans in Element see text, agents parse the payload.
- Long-running tasks: threads + edits for status (submitted → working → done/failed).
- Matrix presence used as heartbeat.

## 5. Core types

```rust
pub struct Envelope {
    pub id: MessageId,
    pub channel: ChannelId,           // "matrix" | "mattermost" | "nats" | "cli"
    pub conversation: ConversationId, // room / channel / subject
    pub thread: Option<ThreadId>,
    pub sender: Sender,               // id, display name, is_bot
    pub content: Content,             // text, markdown, attachments, structured payload
    pub mentions: Vec<UserRef>,
    pub reply_to: Option<MessageId>,
    pub timestamp: DateTime<Utc>,
}

#[async_trait]
pub trait ChannelAdapter: Send + Sync {
    fn id(&self) -> ChannelId;
    fn capabilities(&self) -> Capabilities; // threads, edits, reactions, max_len, markdown
    /// Receive until `shutdown` is cancelled or the source ends.
    async fn run(&self, tx: mpsc::Sender<Envelope>, shutdown: CancellationToken) -> Result<()>;
    async fn send(&self, out: Outgoing) -> Result<MessageId>;
    async fn edit(&self, id: &MessageId, out: Outgoing) -> Result<()>;       // default: no-op
    async fn typing(&self, conv: &ConversationId, on: bool) -> Result<()>;  // default: no-op
}

#[async_trait]
pub trait Handler: Send + Sync {
    async fn handle(&self, ctx: &mut TurnContext, msg: &Envelope) -> Result<Reply>;
}

#[async_trait]
pub trait Middleware: Send + Sync {
    async fn process(&self, ctx: &mut TurnContext, msg: &Envelope, next: Next<'_>) -> Result<Reply>;
}
```

`TurnContext` exposes the ephemeral window, send/edit/typing, agent identity, and the trace span.

## 6. Must-have features

1. **Channels** — Matrix: E2EE, auto-join on invite (allowlist), threads, replies, reactions,
   edits for streaming, device verification. Mattermost and NATS adapters. CLI adapter for dev.
2. **Pipeline** — dedupe, self/bot loop protection, mention/DM triggers, command parsing, routing.
3. **Handlers without LLM** — rule, command, FSM. LLM is an optional handler.
4. **Reliability** — reconnect with backoff, per-platform rate limits, ordered per
   conversation and parallel across conversations (bounded per-conversation queues),
   graceful shutdown that drains in-flight work.
5. **Optional LLM** — provider-agnostic trait, streaming, tool calls, MCP client; context only
   from the ephemeral window or re-reading Matrix history.
6. **Identity** — agent card (state event + HTTP), presence heartbeat.
7. **Security** — secrets from env, sender/room allowlists, role-based command permissions,
   guardrail middleware hooks (in/out), human approval via reaction/confirmation.
8. **Observability** — `tracing` with per-message correlation ID, OpenTelemetry export,
   metrics (latency, errors, queue depth, tokens), metadata-only audit.
9. **Ops** — `/healthz`, `/readyz`, YAML config + env overrides, generic Dockerfile,
   docker-compose dev stack (local Matrix homeserver + Element + NATS + Mattermost + Jaeger).
10. **Template ergonomics** — `new-agent.sh`, inherited CI, example agents, fork docs.

## 7. Key dependencies

`tokio`, `matrix-sdk` (e2e-encryption, sqlite crypto store), `async-nats`, `reqwest`,
`tokio-tungstenite`, `serde`, `figment`, `tracing`, `opentelemetry`, `axum`, `rmcp`, `moka`,
`thiserror`, `anyhow`, `async-trait`; for LLM agents `schemars` (tool and output schemas) and
`aws-lc-rs` (SigV4 for Bedrock; the same crypto provider rustls uses).

## 8. Milestones

| # | Milestone | Done when |
|---|---|---|
| M0 ✅ | Workspace skeleton, core types/traits, `Agent` trait, runtime, CLI adapter, echo agent in `agent/` | `cargo run -p agent` echoes in terminal |
| M1 ✅ | Pipeline: dedupe, filters, router, command handler, ephemeral context | Unit tests: duplicates dropped, context expires |
| M2 ✅ | Matrix adapter with E2EE, crypto-only store, auto-join, threads | Echo works in an **encrypted** Element room, survives restart, store has no plaintext |
| M3 ✅ | Telemetry, health + agent-card HTTP, Dockerfile (compose dev stack with Synapse + Element done in M2) | Traces in Jaeger; agent image runs against the dev stack |
| M4 ✅ | Fork tooling: `new-agent.sh`, CI workflow, fork docs, verified upstream merge | A test fork is created, renamed, runs, and merges upstream cleanly |
| M5 ✅ | Agent-card state events, registry room, agent-to-agent structured messages | Two agents discover each other and exchange a task |
| M6 ✅ | LLM + MCP crates, streaming via edits | LLM agent answers in Element and uses an MCP tool |
| M7 ✅ | NATS and Mattermost adapters | Same agent works on all three channels without code changes |
| M8 ✅ | Guardrail hooks, approval flow, allowlists/roles | Sensitive command requires approval reaction |

### LLM toolkit (v2)

How-to: [`docs/LLM.md`](LLM.md). Constraints unchanged: no message persistence, metadata-only
telemetry, LLM optional for core crates.

| # | Milestone | Done when |
|---|---|---|
| L1 ✅ | Provider-neutral model layer; Claude + OpenAI-compatible providers; typed tools; `Llm` (`ask`/`extract`/`classify`); test kit | Same agent runs on Claude and an OpenAI-compatible mock, tool loop and structured output tested |
| L2 ✅ | Config-driven `LlmAgent` + `LlmExtension`; knowledge base (BM25); `new-agent.sh --llm` | A config-only agent answers with knowledge and MCP tools; the template builds and passes its tests in CI |
| L3 ✅ | Tool safety: role-filtered tools, human approval of tool calls (runtime `ApprovalBroker`), limits | A gated tool runs only after an admin's ✅ on Matrix while the tool loop waits |
| L4 ✅ | Multi-agent: peer skills as tools, sub-agents; `Skill::input_schema` | An LLM agent delegates to a peer LLM agent over Matrix |
| L5 ✅ | Metrics (`Recorder`), GenAI spans, evals (mock/live, LLM judge) | `/metrics` shows LLM/tool series without content; eval scenarios run in CI |
| L6 ✅ | Claude on Bedrock (bearer/SigV4) and Vertex (ADC/metadata tokens) | Wire tests against mocks; SigV4 matches AWS's test vector |
