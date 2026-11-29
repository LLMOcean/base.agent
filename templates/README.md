# Agent templates

Start a fork from one: `scripts/new-agent.sh <agent-id> --template <name>`.

| Template | What it shows |
|---|---|
| `llm` | An empty LLM agent with one example Rust tool (`--llm`). |
| `support` | Knowledge base, shop API as `http_tools`, refunds approved by a support lead. |
| `research` | Claude web search, `web_fetch`, a researcher sub-agent on a cheaper model. |
| `ops` | Role-restricted ops API tools, restarts approved by an ops lead, budgets. |
| `triage` | A Rust workflow command (`Llm::classify` + `Llm::extract`) with fixed replies. |

Each has a config (`config.yaml`: the `agent:` section and, if needed, `access:`), runtime files
in `agent/assets/`, `TestAgent` tests and eval scenarios. CI generates every template and runs
`scripts/assistant-benchmark.sh` on it. Without a template you get the echo agent.
