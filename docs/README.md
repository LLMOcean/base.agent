# base-agent

A Rust template for messaging agents: each agent is its own process, connects to Matrix/Element,
Mattermost and NATS, and answers with plain code or an LLM (Claude, Bedrock, Vertex, or any
OpenAI-compatible model). New agents are forks of this repository.

- New here? [Your first agent in 10 minutes](GETTING_STARTED.md).
- Building with an LLM: [LLM agents](LLM.md) — config, tools, knowledge, safety, multi-agent,
  evals.
- Running it: [Deploying](DEPLOY.md).
- How agents talk to each other: [Agent protocol](PROTOCOL.md).
- API reference: [Rust API docs](api/agent_llm/index.html) (published with the site).

Agents never store messages: conversation context lives in memory and expires.
