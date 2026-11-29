# Deploying an agent

One process is one agent with one identity. Deploy each agent as its own container; scale by
running more agents, not more replicas of one (two processes with the same Matrix account and
crypto store would fight over the device).

## The image

- Built from `deploy/Dockerfile` (`docker build -f deploy/Dockerfile -t my-agent .`), or pulled
  from GitHub Container Registry: every `v*` tag publishes `ghcr.io/<owner>/<repo>:<version>`
  (linux/amd64 and linux/arm64) via `.github/workflows/image.yml` — in forks too.
- Contents: the `agent` binary, `config/agent.yaml` → `/app/config/agent.yaml`, and
  `agent/assets/` → `/app/agent/assets/` (prompts, knowledge). Runs as a non-root user.
- State: `/app/data` holds only the Matrix crypto store (encryption keys and device ID, never
  messages). Mount a volume there and back it up: losing it means a new device (other users'
  clients then need to trust it again).

## Docker Compose

```bash
cd deploy/production
cp ../../.env.example .env            # fill in secrets; never commit .env
docker compose run --rm agent doctor  # checks logins, API key, MCP servers before going live
docker compose up -d
docker compose logs -f agent
```

`compose.yaml` runs the agent read-only, without capabilities, with a `/readyz` healthcheck
and log rotation; the HTTP endpoints are bound to `127.0.0.1:8090`. Set `AGENT_IMAGE` to run a
published image instead of building.

Monitoring and tracing are optional profiles:

```bash
GRAFANA_ADMIN_PASSWORD=... docker compose --profile monitoring up -d   # Prometheus + Grafana
docker compose --profile tracing up -d                                  # Jaeger
```

- Grafana (http://127.0.0.1:3000) has a provisioned **Agent** dashboard: traffic, outcomes,
  latency, model requests, tokens, cost, tool calls.
- Prometheus loads `prometheus/alerts.yml` (agent down, failing messages, slow replies, model
  errors, cost spike); connect Alertmanager or Grafana alerting to deliver them.
- Traces: set `OTEL_EXPORTER_OTLP_ENDPOINT=http://jaeger:4318` in `.env`; spans carry metadata
  only (GenAI conventions: model, tokens, tool names).

## Production checklist

- **Secrets** only in `.env` / your secret manager: Matrix password or token and store
  passphrase, API keys, `${env:...}` values of `http_tools`. `agent check` names what's missing.
- **Config**: `runtime.strict_config: true`; run `agent check --strict` in CI.
- **Access**: `access.roles` for admins and approvers; approval rules for risky tools and
  commands; `limits` (tool calls, daily tokens per user).
- **Cost**: `llm.pricing` for the cost metric; the `LlmCostSpike` alert.
- **Upgrades**: merge upstream (skill `update-from-upstream`), read the CHANGELOG migration
  notes, `agent check`, deploy. The crypto store survives upgrades.
- **Data**: nothing to delete on request — agents keep no messages (conversation context is in
  memory and expires). Logs, metrics and traces carry IDs and metadata, never message text.
