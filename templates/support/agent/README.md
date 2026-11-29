# Support agent

Answers customer questions from `agent/assets/knowledge`, looks up orders (`get_order`) and
refunds them (`refund_order`) after a support lead approves (✅ on the request).

- Behavior: `config/agent.yaml` (`agent:`), prompt in `agent/assets/prompts/support.md`.
- Point `http_tools` at your shop API and set `SHOP_API_TOKEN` in `.env`.
- Approvers: `access.roles.support-lead`.
- Tests: `cargo test -p agent` (mock model); evals in `agent/evals/`.
