---
name: debug-agent
description: Find out why a base-agent fork doesn't start, doesn't answer, or misbehaves — config typos, missing secrets, Matrix login, model API key, MCP servers. Use when the agent fails or someone reports it "doesn't work".
---

# Debug an agent

1. `cargo run -q -p agent -- check --json` — offline: config syntax, unknown keys (typos, with
   "did you mean"), missing secrets, missing files. Fix every `error`; fix `warning`s too.
2. `cargo run -q -p agent -- doctor --json` — also connects: each channel logs in, the model API
   key and model are valid (no tokens spent), MCP servers start. Each failure has a `hint`.
3. Common causes:
   - `.env` not loaded: it must be in the directory the agent runs in (or `BASE_AGENT_ENV_FILE`);
     variables already set in the shell win over the file (the startup log says which).
   - Matrix `M_FORBIDDEN`: wrong user/password; values with `$`, quotes or `\` must be quoted
     in `.env`.
   - "crypto store has no device_id file": a first login failed; the next start resets it.
   - Agent ignores messages: in group rooms it answers mentions, DMs and `!commands` only;
     messages sent before it started are skipped.
   - Tool not offered: `tools.roles` hides it from that user; approval tools are refused in tasks.
4. Logs: `RUST_LOG=info,agent_llm=debug cargo run -p agent` (metadata only, never message text).
   Metrics at `http://127.0.0.1:<http.bind port>/metrics`.
5. Reproduce in a test with `TestAgent` or an eval scenario, then fix.
