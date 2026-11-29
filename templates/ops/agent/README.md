# Ops agent

Reports service status (`get_service_status`) and restarts services (`restart_service`) via
your ops API. Only the `ops` role sees the tools; each restart waits for an `ops-lead`'s ✅.

- Behavior: `config/agent.yaml` (`agent:` and `access:`). Point `http_tools` at your API and
  set `OPS_API_TOKEN` in `.env`.
- Tests: `cargo test -p agent` (mock model); evals in `agent/evals/`.
