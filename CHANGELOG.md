# Changelog

Framework changes that affect forks. Breaking changes include migration notes.
Format: [Keep a Changelog](https://keepachangelog.com/), versions follow semver.

## [Unreleased]

## [2.4.0] - 2026-11-30

Proactive agents: scheduled events, messages outside a turn, and in-memory reminders.
Additive; reminders are off unless enabled, so existing agents behave the same.

### Added
- Scheduled events (`schedules:`): cron expression + IANA time zone; each firing sends a
  `MessageKind::Event` envelope (`Envelope::event`, `EventInfo { name, payload }`,
  `Envelope::with_event`) through the normal pipeline into the configured conversation. Route
  them with `Router::event("<id>", handler)`; events never reach chat handlers. Invalid
  schedules (cron, time zone, unknown channel) stop startup with a clear error.
- LLM agents: `agent.events.<name>: "<prompt>"` answers an event with the model (`{payload}` =
  the event's JSON, `{event}` = its name).
- `agent_core::notify`: `ConversationHandle` sends to a conversation after the turn has ended
  (outbound guards apply); get one with `TurnContext::conversation_handle(msg)`, or
  `TurnContext::conversation_on(channel, conversation)` for another channel.
- Reminders (`reminders:`, **off by default**): `!remind in <time> <text>`,
  `!reminders [cancel <id>]`, and the LLM `set_reminder` tool (chats only, subject to
  `tools.roles`). In memory only, bounded per user (`max_per_user`) and in time (`max_hours`).
  `agent_core::{Reminders, ReminderInfo}`, `notify::parse_delay`.
- Testing: `TestAgent::reminders()`, `RunningTestAgent::event(name, payload)`;
  `RunningTestAgent::next_message` is public.

## [2.3.0] - 2026-11-30

Dev playground, `agent dev`, a production Docker deploy kit and a docs site. Additive; no
breaking changes.

### Added
- Dev playground: the `dev` channel (`channels.dev`, loopback only) serves a browser chat at
  http://127.0.0.1:8099 — chat as any user, approve/deny tool calls with buttons, and a turn
  inspector (model rounds, tool calls, tokens, latency) from `agent_telemetry::turns`, a
  metadata-only tracing layer (last 50 turns, in memory, off unless the dev channel runs).
- `agent dev`: the playground plus an in-process restart when the config, `.env` or
  `agent/assets/` change (the runtime's HTTP endpoints stay off to avoid port clashes).
- Docker deploy kit: `deploy/production/compose.yaml` (read-only, no capabilities, `/readyz`
  healthcheck, log rotation, crypto-store volume) with optional `monitoring` (Prometheus with
  alert rules, Grafana with a provisioned dashboard) and `tracing` (Jaeger) profiles;
  `.github/workflows/image.yml` publishes multi-arch images (amd64 + arm64, built natively) to
  GHCR on tags; `docs/DEPLOY.md`.
- Docs site: mdBook (`docs/book.toml`, `docs/SUMMARY.md`) with the Rust API docs, published to
  GitHub Pages by `.github/workflows/docs.yml`; `docs/GETTING_STARTED.md` ("your first agent in
  10 minutes"); CI builds the book.

## [2.2.0] - 2026-11-29

Developer experience: configs are checked (typos with "did you mean", missing secrets), the
`agent` binary gets `check` / `doctor` / `schema` / `chat`, `TestAgent` makes agent tests short,
coding assistants (Claude Code, OpenAI Codex) get skills and checks, and forks can start from
working templates. Additive; no breaking changes.

### Added
- Config safety: a JSON Schema of the whole config (`agent schema` → `config/agent.schema.json`,
  editor autocomplete via `# yaml-language-server: $schema=`); unknown keys (typos) are
  reported with their path and a "did you mean" at startup and by `agent check`;
  `runtime.strict_config: true` refuses to start on them. `Agent::config_schema`,
  `LlmExtension::config_schema` (optional; without one the agent's own keys aren't checked).
- `agent` subcommands in every agent binary: `check` (offline), `doctor` (+ channel logins,
  model key/model via free endpoints, MCP servers), `schema`, `chat`; `--json` output.
  `Agent::doctor` hook, `agent_core::{Check, CheckStatus}`, `LlmProvider::check`.
- `agent_llm::testing::TestAgent`: test an `LlmAgent` (with its extension) in a few lines —
  `say`, `expect_tool`, `expect_reply_contains`, `approve`, `deny`. The `testing` feature now
  includes the runtime and the memory channel.
- Coding-assistant kit: skills (`build-llm-agent`, `add-tool`, `add-handler`, `add-eval`,
  `debug-agent`, `update-from-upstream`) in `.agents/skills/` (OpenAI Codex) and
  `.claude/skills/` (Claude Code, kept in sync by `scripts/sync-skills.sh`); a Claude Code hook
  running `agent check --strict` after config edits; an AGENTS.md "start here" section;
  `llms.txt`; `docs/benchmarks/assistants.md` + `scripts/assistant-benchmark.sh`.
- `new-agent.sh` refreshes `config/agent.schema.json`; the template config sets
  `runtime.strict_config: true`.
- Template gallery: `scripts/new-agent.sh <id> --template llm | support | research | ops |
  triage` (`templates/`); each with config, prompts/knowledge in `agent/assets/`, `TestAgent`
  tests and eval scenarios; CI generates and scores every template. The Docker image copies
  `agent/assets/`.
- `LlmAgentConfig::resolve_paths` and `agent_llm::project_root` (relative paths in tests and
  evals); `TestAgent::from_config_file` and evals use them. `${env:NAME:-fallback}` in
  `http_tools` headers. `MockProvider` reports Claude-API-like capabilities by default.

## [2.1.0] - 2026-11-29

Tool packs for LLM agents: web fetch and search, REST APIs as tools, and files & images from
chat. Additive; no breaking changes.

### Added
- Web tools (`agent_llm::web`, `agent.web`): `web_fetch` with SSRF protection (every resolved
  address and redirect checked, connection pinned to the vetted address, host allow/deny globs,
  size/time limits, HTML → text) and `web_search` via Claude's server-side search
  (`web_search_20260209`; basic version on Vertex), Brave, Tavily or SearXNG; optional native
  Claude `web_fetch`.
- `ModelRequest::server_tools`, `ProviderCapabilities::{server_web_search, server_web_fetch}`,
  `StopReason::PauseTurn` (the tool loop resends without a new user message);
  `LlmHandler::with_server_tools`. Server tools are role-filtered; approval rules can't target
  them.
- HTTP API tools (`agent_llm::http_tools`, `agent.http_tools`): REST endpoints as typed tools
  with a fixed host, percent-encoded placeholders, JSON body templates and `${env:NAME}`
  header secrets.
- Files & vision: `Content::attachments` (`Attachment`, `AttachmentKind`),
  `ChannelAdapter::fetch_attachment` and `TurnContext::fetch_attachment` (on demand, in
  memory). Matrix (`m.image`/`m.file`, encrypted media), Mattermost (post files) and NATS
  (inline base64 `attachments`) deliver them; `agent.files` passes images and PDFs to the model
  as `Part::Image` / `Part::Document` (OpenAI-compatible: images) and text files as text.
- Dev stack: Matrix account `e2e-vision` (encrypted image e2e test).

## [2.0.0] - 2026-11-29

The LLM toolkit: build LLM agents from config (Claude on the Claude API, Bedrock or Vertex, or
any OpenAI-compatible server), with tools, knowledge, tool safety, multi-agent delegation,
metrics and evals. Breaking changes are limited to `agent-llm` (see "Changed"); core, runtime
and channel APIs only gained additions. Guide: `docs/LLM.md`.

### Added
- `agent-llm`: provider-neutral model layer (`agent_llm::model`: `Message`/`Part`,
  `ModelRequest`, `Response`, `Usage`, `ProviderCapabilities`). Provider-specific blocks (Claude
  thinking, refusal-fallback markers) travel as `Part::Opaque` and are echoed only to their
  own provider.
- `OpenAiClient`: OpenAI Chat Completions and compatible servers (Ollama, vLLM, LM Studio,
  OpenRouter, ...): streaming, tool calls, strict tool schemas when compatible, `response_format`
  structured output. Config: `llm.provider: openai`, `llm.model`, `llm.base_url` /
  `OPENAI_BASE_URL`, optional `OPENAI_API_KEY`, `llm.openai.{reasoning_effort,
  max_tokens_field, structured_output}`. `LlmConfig::build_provider()` builds the configured one.
- Typed tools: `agent_llm::tool(name, description, |args: MyArgs, ctx| async { .. })`, schema
  from `#[derive(JsonSchema)]`, input parsed with serde. Tools receive a `ToolContext` (sender,
  roles, channel, conversation, peers).
- `Llm` handle for workflow steps in ordinary handlers: `ask`, typed `extract::<T>`,
  `classify(.., labels)` (native structured output where supported, prompted JSON + validation
  otherwise), per-handle model/effort overrides.
- `agent-llm` feature `testing`: in-process `MockProvider`/`MockReply` and HTTP mocks of both
  APIs (`MockServer::{anthropic, openai}` with `testing::{anthropic, openai}` builders).
- `LlmAgent<E: LlmExtension = NoExtension>` (`agent-llm`): a whole LLM agent from config —
  `llm`, `instructions` (inline or file; `{name}`, `{agent_id}`), `chat`, `commands` (prompt
  templates with `{args}`), `skills` (task routes, optional `prompt` with `{text}`/`{input}`),
  `knowledge`, `mcp`, `card` — extended in Rust via `LlmExtension` (tools, instructions,
  routes, card, guards; its config keys sit next to these). `LlmAgent::build` takes any
  provider (tests, evals).
- Knowledge base (`agent_llm::knowledge`): Markdown/text files loaded at startup, chunked by
  heading, ranked with built-in BM25, offered as the `search_knowledge` tool.
- `LlmHandler::{with_system_prompt, with_template, tools}`.
- `scripts/new-agent.sh --llm`: start a fork from the LLM agent template (CI checks it builds,
  lints and passes its test).
- Tool safety (`agent_llm::safety`, `LlmAgent` config `tools:` and `limits:`): tools filtered
  by the sender's roles (never offered to the model otherwise); approval-gated tools post a
  request and run only after an approver's ✅ / `!approve <id>` (❌, expiry and agent tasks
  return an error to the model); per-message tool-call cap; per-user daily token budget (in
  memory); tool output marked untrusted in the system prompt. `LlmHandler::{with_tool_policy,
  with_limits}`; `ToolContext::approvals`; `ToolSet::all`.
- Approvals while a handler waits (`agent_core::approval`): `TurnContext::approval_handle`,
  `ApprovalHandle::request`, `ApprovalClient`/`ApprovalWait`/`ApprovalDecision`,
  `approval_key`. The runtime's `ApprovalBroker` hands decisions straight to the waiting
  handler (the conversation worker is busy with it), using the `access:` roles and the
  no-self-approval rule.
- Multi-agent (`agent_llm::multi`, `LlmAgent` config `peers:` and `subagents:`): discovered
  agents' skills become tools `ask_<agent>__<skill>` run as A2A tasks (allow list, cached
  discovery, off in tasks by default to avoid loops); sub-agents as `delegate_<name>` tools with
  their own instructions, model/effort and a tool subset of what the user may use (no further
  delegation; tokens count towards the user's budget). `LlmHandler::{with_peer_tools,
  with_subagents}`.
- `Skill::input_schema` (optional, A2A-compatible card extension, see `docs/PROTOCOL.md`);
  config skills publish it via `skills[].input_schema`.
- LLM metrics (`agent_llm::metrics`): `agent_llm_requests_total`, `agent_llm_request_seconds`,
  `agent_llm_tokens_total`, `agent_tool_calls_total`, `agent_tool_call_seconds`, and
  `agent_llm_cost_usd_total` when `llm.pricing` is set (no built-in prices). Recorded through
  the new `agent_core::Recorder` (`InitContext::recorder`, set by the runtime).
- OpenTelemetry GenAI spans: `chat {model}` and `execute_tool {tool}` with `gen_ai.*`
  attributes (metadata only).
- Evals (`agent-llm` feature `eval`): YAML scenarios run against the real agent with a scripted
  mock model (CI) or the live model (`EVAL_LIVE=1`) — checks on tool calls, answer text, model
  calls, and an LLM judge; `eval::run_dir`. Turns with `approvals: approve | deny` answer
  approval requests of gated tools. The `--llm` template and `examples/llm-agent` ship
  scenarios.
- Claude on Amazon Bedrock and Google Cloud Vertex AI (`llm.provider: bedrock | vertex`,
  `agent_llm::cloud`): Bedrock's Messages endpoint (`bedrock-mantle`) with a Bedrock API key or
  SigV4 (signed with aws-lc-rs, no AWS SDK) and automatic `anthropic.` model prefix; Vertex
  `streamRawPredict` (global, multi-region or regional endpoints) with tokens from
  `GOOGLE_OAUTH_ACCESS_TOKEN`, `gcloud auth application-default print-access-token` or the
  metadata server. Server-side fallbacks are only sent to the Claude API. Provider names in
  metrics/traces: `anthropic`, `aws.bedrock`, `gcp.vertex_ai`. `llm.eager_input_streaming`
  (default on).
- `agent_runtime::run_built`: run an already-built agent (tests, evals).
- `docs/LLM.md`: building LLM agents (config, tools, knowledge, workflows, safety,
  multi-agent, evals, metrics).
- Dev stack: Matrix accounts `e2e-tools` (tool-approval e2e test), `e2e-orch` and `e2e-worker`
  (an LLM agent delegating to another through a peer-skill tool over Matrix).
- `agent-core`: `PeerClient` (`TurnContext::peer_client`), a cloneable handle for peer
  discovery and tasks.
- `agent-runtime`: `testing::start_ready` starts an agent and waits for `/readyz`; the Matrix
  e2e tests use it instead of fixed sleeps (fixes a flaky restart test on slower runners).

### Changed (breaking, `agent-llm` only)
- `LlmProvider` takes a `ModelRequest` and streams neutral `StreamEvent`s (`TextDelta`,
  `Notice`, `Done(Response)`); it also reports `name`, `model` and `capabilities`. `LlmRequest`,
  `sse::Turn` and `StreamEvent::FallbackBoundary` are gone.
- `run_chat(provider, tools, ctx, request, max_rounds, sink)`: takes a `&ToolContext` and a
  `ModelRequest`; `ChatOutcome` adds `usage`, `model` and `tool_calls`.
- `Tool::call(&self, input, ctx: &ToolContext)`; `ToolSet::definitions()` → `specs()`.
- `build_messages` returns `Vec<Message>`.
- The MCP client moved to `agent_llm::mcp` (feature `mcp`, default on); `agent-mcp` re-exports
  it, so existing imports keep working.
- `examples/llm-agent` is config-only: `llm_agent::{LlmAgent, LlmAgentConfig}` are the framework
  types (struct literals of `LlmAgentConfig` need `..Default::default()`).
- serde_json and schemars use `preserve_order` (JSON objects keep insertion order; struct field
  order is the generation order for structured output).

Migration: implement tools with `agent_llm::tool(..)` or add the `ctx` parameter to
`Tool::call`; replace `AnthropicClient::new(&cfg)` with `cfg.build_provider()` (returns
`Arc<dyn LlmProvider>`); tests that used `examples/llm-agent/tests/common` can use
`agent_llm::testing` (dev-dependency with `features = ["testing"]`).

## [1.0.1] - 2026-11-29

### Added
- `LICENSE` (MIT); all crates declare `license = "MIT"` (was the placeholder `MIT OR Apache-2.0`).

## [1.0.0] - 2026-11-29

First release: the base-agent template (milestones M0–M8).

### Added
- `.env` loading at startup (`BASE_AGENT_ENV_FILE` for another file): set variables take
  precedence; parse errors don't echo line contents. `.env.example`.
- `config/shared-dev.yaml`: the echo agent on the shared dev Matrix server.
- M8 permissions & safety: `access:` config (`AccessConfig`/`AccessPolicy`: roles from user
  patterns incl. `channel/` prefixes, default roles, chat/command/skill requirements) enforced by
  the router; `Router::{restrict, restrict_skill, require_approval}`; `TurnContext::{roles,
  has_role}`. Approvals: sensitive commands post a request and run only after an approver's
  reaction (✅/❌ and platform emoji names) or `!approve`/`!deny <id>`; no self-approval by
  default; expiring, in memory. Reactions on Matrix (`m.reaction`), Mattermost
  (`reaction_added`) and NATS (`reaction` field) as `MessageKind::Reaction` envelopes.
- Guardrails: `OutboundGuard` trait + `Agent::outbound_guards`, applied to every send/edit
  (replies, streamed edits, task results); built-in secret redaction (Anthropic/other `sk-`
  keys, AWS, GitHub, Slack, Synapse tokens, JWTs, private keys) and inbound checks
  (`max_input_chars`, `block_inbound`) via `guardrails:` config.
- Metadata-only `audit` events for access decisions, approvals, redactions and refusals.
- Echo agent: `!whoami`.
- M7 channels: `channel-nats` (inbox subjects `<prefix>.<name>.inbox`, shared subjects, JSON
  wire format v1, optional durable JetStream inbox with ack, discovery via a JetStream KV bucket
  with expiring, refreshed cards) and `channel-mattermost` (bot token, WebSocket events with
  reconnect, REST posts, edits for streaming, threads in channels, typing, DMs for tasks,
  marker/payload in post props). Default runtime features: `cli`, `matrix`, `nats`,
  `mattermost`. `agent_core::a2a::{AGENT_MARKER, PAYLOAD_FIELD}`, `agent_core::Timestamp`.
- Dev stack: NATS 2.15.3 (JetStream) in the default stack; Mattermost 11.11.5 + Postgres 16
  under the `mattermost` profile; `dev.sh mattermost` creates users, a team, bot accounts and
  tokens (gitignored); `dev.sh agent` enables NATS and Mattermost.
- E2E: NATS round trip + dedupe, JetStream offline delivery, KV discovery + task; Mattermost
  DM, threads, edits; one agent on Matrix + NATS + Mattermost.
- M6 LLM + MCP: `agent-llm` (Claude over the Messages API via raw HTTP: SSE streaming with
  blocks kept verbatim, tool loop with append-only history and the mid-output fallback echo
  rule, eager tool-input streaming with strict JSON parse + schema check, refusal/max_tokens
  handling that never runs that turn's tools, retries with `retry-after`, prompt caching,
  `fallbacks: "default"`; default `claude-opus-5-5`, effort `medium`), `LlmHandler` (streams
  the reply by editing one message, tool status line, one reply on channels without edits or
  for tasks), `agent-mcp` (stdio and streamable-HTTP MCP servers via `rmcp`, tools exposed as
  `<server>__<tool>`), `examples/llm-agent` with `mcp-demo-server`.
- `TurnContext::sent_messages()`: messages a handler sends itself (incl. edits) are added to the
  conversation history.
- `MemoryChannel` records edits.
- Dev users `e2e-llm`, `llm-agent`.
- M5 agent-to-agent: `agent_core::a2a` (`AgentMessage` task/task_status, `PeerAgent`,
  `TaskClient`); `Router::task(skill, handler)`; `TurnContext::{task, peers, find_peer,
  request}`; runtime task broker (statuses delivered to the waiting request only if they come
  from the peer the task went to). Matrix: registry room (`registry_room`,
  `create_registry_room`) with cards as owned state events, peers from room state, DMs for
  tasks, payloads in `io.baseagent.payload`, `io.baseagent.agent` marker on every agent
  message (agent messages count as bot messages: no agent-to-agent chat loops).
  Spec: `docs/PROTOCOL.md`. Echo agent serves `echo` as a task.
- `ChannelAdapter::{publish_card, peers, direct_conversation}` (defaults: no-op / none /
  unsupported); `Outgoing::mentions`.
- Warning when an agent deletes an old device that was recently active (likely a second
  instance on the same account).
- Dev users `e2e-agent`, `e2e-asker`, `e2e-peer` for the framework's e2e tests.
- M4 fork tooling: `scripts/new-agent.sh` (renames identity, Matrix user, device name, card and
  README in fork-owned files only; the crate stays `agent`), `docs/FORKING.md`, GitHub Actions
  CI (fmt, clippy with/without features, tests, shellcheck, rename-script check, MSRV 1.96,
  Matrix E2EE end-to-end test against the compose Synapse, Docker build).
- `dev.sh` and the compose `agent` service take the agent's Matrix user from
  `config/agent.yaml` (dev password `<localpart>-dev-password`); `echo-agent` is always created
  for the framework's e2e tests.
- M3 operations: `agent-telemetry` crate (text/JSON logs, OTLP/HTTP trace export via
  `telemetry.otlp_endpoint` or `OTEL_EXPORTER_OTLP_ENDPOINT`, Prometheus metrics: received,
  dropped by reason, handled by outcome, handling latency, in-flight, active conversations);
  HTTP endpoints `/healthz`, `/readyz`, `/.well-known/agent-card.json`, `/metrics`
  (`http:` config); `handle`/`send` spans per message; `telemetry.trace_filter` (default
  drops matrix-sdk/ruma/HTTP-stack spans); log and trace filters are independent.
- `ChannelAdapter::is_ready()` (Matrix: ready while syncing works).
- `deploy/Dockerfile` (generic agent image, non-root, `/app/data` volume); compose profiles
  `observability` (Jaeger 2.23.0) and `agent`; `dev.sh up-all`.
- Matrix: stale-store recovery when the device's keys are gone from the server (store moved to
  `<store_path>.stale-<ms>`); initial sync retried with backoff.
- M2 Matrix adapter (`channel-matrix`, default feature `matrix`): E2EE via matrix-sdk 0.20 with
  an encrypted crypto-only SQLite store (state, event cache, media in memory); device owned by
  the store (saved `device_id`, new device + old-device cleanup for a new store); cross-signing
  bootstrap/reset; auto-join with `invite_allowlist`; threads, replies, edits, typing, markdown;
  only messages sent after start are handled (no replay, even from cached syncs).
- `ChannelAdapter::connect()` and `ChannelAdapter::user_id()`; the runtime connects channels
  before starting and adds their user IDs to the agent identity.
- Dev stack: `deploy/docker-compose.yml` (Synapse v1.166.0, Element Web v1.12.36), `deploy/dev.sh`.
- Ignored-by-default E2EE end-to-end test `agent-runtime/tests/matrix_e2e.rs`.
- M1 pipeline: dedupe of redelivered messages, built-in filters (own messages, bots with
  allowlist, edits), per-conversation ordered workers running in parallel across
  conversations with a global concurrency limit and idle shutdown, graceful drain of
  in-flight messages.
- `agent-context` crate: ephemeral in-memory conversation history (size + age bounded),
  exposed to handlers as `TurnContext::history()`. `HistoryEntry`'s `Debug` redacts text.
- `Envelope::kind` (`MessageKind::{Message, Edit}`).
- Config sections `pipeline:` and `context:`; new `runtime:` keys.
- M0 skeleton: `agent-core` (envelope, `ChannelAdapter`, `Handler`, `Middleware`, `Router`,
  `Agent` trait, agent card), `agent-runtime` (config, message loop, shutdown), `channel-cli`
  (terminal and in-memory channels), echo agent in `agent/`.

### Changed
- The runtime sends a handler's reply through `TurnContext::send` (guards apply; recorded in
  history once).
- A channel failing for good now stops the agent with an error (non-zero exit) so supervisors
  restart it; previously the agent exited cleanly.
- Matrix ignores the login response's well-known homeserver hint: the configured `homeserver`
  always wins (the hint broke agents reaching Synapse via an internal address).
- Logging is initialized after config load (from `telemetry:`); `RUST_LOG` still wins.
- MSRV 1.96 (required by matrix-sdk 0.20).
- Default log filter quiets matrix-sdk's internal noise when `RUST_LOG` is unset.
- `run_with` takes `Settings` (runtime + pipeline + context) instead of `RuntimeConfig`.
