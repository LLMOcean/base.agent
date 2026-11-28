# base-agent

Rust template for messaging agents. Each agent is one process that connects to messaging
channels (Matrix/Element, Mattermost, NATS), reads messages and responds — with or without an LLM.
Fork this repo to build a new agent.

- Design and milestones: [`docs/PLAN.md`](docs/PLAN.md)
- Rules for contributors and AI assistants: [`AGENTS.md`](AGENTS.md)
- This fork's agent: [`agent/README.md`](agent/README.md)

## Quick start

Requires Rust (stable) and a C toolchain (`build-essential` on Debian/Ubuntu).

```bash
cargo run -p agent            # chat with the echo agent in your terminal
cargo test --workspace
```

Type `hello`, `!echo hi` or `!help`. Ctrl-C or Ctrl-D to stop. Logs go to stderr
(`RUST_LOG=debug` for more).

## Layout

| Path | Owner | What |
|---|---|---|
| `crates/agent-core` | upstream | Envelope, traits, router, middleware |
| `crates/agent-runtime` | upstream | Config, message loop, shutdown |
| `crates/channel-cli` | upstream | Terminal + in-memory test channels |
| `agent/` | **fork** | Your agent |
| `config/agent.yaml` | **fork** | Your agent's config |
