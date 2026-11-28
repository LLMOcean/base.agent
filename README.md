# base-agent

Rust template for messaging agents. Each agent is one process that connects to messaging
channels (Matrix/Element, Mattermost, NATS), reads messages and responds — with or without an LLM.
Fork this repo to build a new agent.

- Design and milestones: [`docs/PLAN.md`](docs/PLAN.md)
- Rules for contributors and AI assistants: [`AGENTS.md`](AGENTS.md)
- This fork's agent: [`agent/README.md`](agent/README.md)

## Quick start

Requires Rust (stable, ≥ 1.96) and a C toolchain (`build-essential` on Debian/Ubuntu).

```bash
cargo run -p agent            # chat with the echo agent in your terminal
cargo test --workspace
```

Type `hello`, `!echo hi` or `!help`. Ctrl-C or Ctrl-D to stop. Logs go to stderr
(`RUST_LOG=debug` for more).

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

**What the agent stores:** only `data/matrix/` — the encrypted crypto store (keys, device
identity) and the device ID. No messages, no room state, no access token. If you delete it, the
agent starts over with a new device on next start and removes its old devices.

## Layout

| Path | Owner | What |
|---|---|---|
| `crates/agent-core` | upstream | Envelope, traits, router, middleware |
| `crates/agent-runtime` | upstream | Config, message loop, shutdown |
| `crates/agent-context` | upstream | Ephemeral in-memory history, dedupe |
| `crates/channel-cli` | upstream | Terminal + in-memory test channels |
| `crates/channel-matrix` | upstream | Matrix adapter (E2EE, crypto-only store) |
| `deploy/` | upstream | Dev stack: docker-compose, Synapse, Element, `dev.sh` |
| `agent/` | **fork** | Your agent |
| `config/agent.yaml` | **fork** | Your agent's config |
