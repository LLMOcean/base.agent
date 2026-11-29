# base-agent

Rust template for messaging agents. Each agent is one process that connects to messaging
channels (Matrix/Element, Mattermost, NATS), reads messages and responds — with or without an LLM.
Fork this repo to build a new agent.

- Design and milestones: [`docs/PLAN.md`](docs/PLAN.md)
- Rules for contributors and AI assistants: [`AGENTS.md`](AGENTS.md)
- This fork's agent: [`agent/README.md`](agent/README.md)
- **First agent in 10 minutes:** [`docs/GETTING_STARTED.md`](docs/GETTING_STARTED.md) — template, `agent check`, `agent dev` playground, tests
- **Start a new agent:** [`docs/FORKING.md`](docs/FORKING.md) — fork, `scripts/new-agent.sh`, stay in sync
- **Deploy:** [`docs/DEPLOY.md`](docs/DEPLOY.md) — Docker Compose, published images, Grafana dashboard
- **LLM agents:** [`docs/LLM.md`](docs/LLM.md) — config-only agents, tools, knowledge, safety, multi-agent, evals
- Agents talking to agents: [`docs/PROTOCOL.md`](docs/PROTOCOL.md) — registry room, tasks
- LLM agents (Claude + MCP tools, streaming replies): [`examples/llm-agent`](examples/llm-agent)

## Quick start

Requires Rust (stable, ≥ 1.96) and a C toolchain (`build-essential` on Debian/Ubuntu).

```bash
cargo run -p agent            # chat with the echo agent in your terminal
cargo test --workspace
```

Type `hello`, `!echo hi` or `!help`. Ctrl-C or Ctrl-D to stop. Logs go to stderr
(`RUST_LOG=debug` for more).

**Secrets** (passwords, tokens, API keys) come from environment variables. For local runs, put
them in `.env` (copy `.env.example`; it's gitignored): the agent loads it from the current folder
at startup, and variables already set in the environment win.

## Matrix (local dev stack)

Requires Docker. Starts Synapse and Element Web on ports 8018/8088 (not 8008/8080, so it can
run next to another local Matrix stack).

```bash
./deploy/dev.sh up        # Synapse + Element, creates @admin, @alice, @echo-agent (dev passwords)
./deploy/dev.sh agent     # run the agent on Matrix (and the terminal) with dev secrets
```

Open http://localhost:8088, log in as `alice` / `alice-dev-password`, start a DM with
`@echo-agent:localhost` — the agent joins, and answers in the encrypted room.

End-to-end test (encrypted DM, restart, store wipe, no plaintext on disk):

```bash
cargo test -p agent-runtime --test matrix_e2e -- --ignored --nocapture
```

`./deploy/dev.sh down` stops the stack, `./deploy/dev.sh reset` deletes its data.

### Agent in a container, with tracing

```bash
./deploy/dev.sh up-all    # + Jaeger and the agent container (built from deploy/Dockerfile)
./deploy/dev.sh logs agent
```

| URL | What |
|---|---|
| http://localhost:8090/healthz | liveness |
| http://localhost:8090/readyz | readiness (agent started, every channel connected) |
| http://localhost:8090/.well-known/agent-card.json | agent card |
| http://localhost:8090/metrics | Prometheus / OpenMetrics |
| http://localhost:16686 | Jaeger: one trace per handled message (`handle`, `send` spans) |

Run either the container or `./deploy/dev.sh agent`, not both: they share `@echo-agent` (both
would reply) and port 8090. The first image build is slow (release build of matrix-sdk);
rebuilds reuse a cache.

Build an image of your agent: `docker build -f deploy/Dockerfile -t my-agent .`

**What the agent stores:** only `data/matrix/` — the encrypted crypto store (keys, device
identity) and the device ID. No messages, no room state, no access token. If you delete it, the
agent starts over with a new device on next start and removes its old devices. If the device
was deleted on the server, the agent notices, moves the store to `data/matrix.stale-<time>` and
starts over the same way.

## Channels

| Channel | Enable (`config/agent.yaml`) | Secrets (env) | Notes |
|---|---|---|---|
| Terminal | `channels.cli.enabled` | — | development |
| Matrix | `channels.matrix.enabled` | `…__MATRIX__PASSWORD`, `…__STORE_PASSPHRASE` | E2EE, edits, threads, discovery |
| NATS | `channels.nats.enabled` | `…__NATS__TOKEN` (optional) | inbox subjects, JetStream, KV discovery |
| Mattermost | `channels.mattermost.enabled` | `…__MATTERMOST__TOKEN` | bot token, edits, threads |

One agent can run on any combination at once, without code changes. `./deploy/dev.sh up`
includes NATS; `./deploy/dev.sh mattermost` adds Mattermost (http://localhost:8065, alice /
alice-dev-password) with bot accounts and tokens for the dev agents, and `./deploy/dev.sh agent`
then runs the agent on all channels.

## Permissions and safety

- **Access:** roles from user patterns; restrict chat, commands and task skills to roles
  (`access:` in the config).
- **Approvals:** sensitive commands wait for an approver's ✅ reaction (or `!approve <id>`).
- **Guardrails:** oversized/blocked input is refused; secrets (API keys, tokens, private keys)
  are redacted from everything the agent sends; forks add their own checks.
- **Audit:** access decisions are logged as metadata-only `audit` events.

## Layout

| Path | Owner | What |
|---|---|---|
| `crates/agent-core` | upstream | Envelope, traits, router, middleware |
| `crates/agent-runtime` | upstream | Config, message loop, shutdown |
| `crates/agent-context` | upstream | Ephemeral in-memory history, dedupe |
| `crates/channel-cli` | upstream | Terminal + in-memory test channels |
| `crates/agent-telemetry` | upstream | Logs (text/JSON), OTLP traces, Prometheus metrics |
| `crates/channel-matrix` | upstream | Matrix adapter (E2EE, crypto-only store) |
| `crates/channel-nats` | upstream | NATS adapter (inboxes, JetStream, KV registry) |
| `crates/channel-mattermost` | upstream | Mattermost adapter (REST v4 + WebSocket) |
| `crates/agent-llm` | upstream | Optional: Claude + OpenAI-compatible providers, tools, `LlmAgent` (config-driven), knowledge, MCP |
| `crates/agent-mcp` | upstream | Re-export of `agent_llm::mcp` (kept for existing imports) |
| `examples/llm-agent` | upstream | Config-only LLM agent + `mcp-demo-server` |
| `deploy/` | upstream | Dockerfile; dev stack: Synapse, Element, Jaeger, `dev.sh` |
| `agent/` | **fork** | Your agent |
| `config/agent.yaml` | **fork** | Your agent's config |

## License

MIT, see [LICENSE](LICENSE).
