# Your first agent in 10 minutes

You need Rust (stable), Git and, for chat platforms, Docker.

## 1. Fork and pick a template

```bash
git clone <your fork of base-agent> my-agent && cd my-agent
git remote add upstream <base-agent repository URL>
scripts/new-agent.sh support-bot --template support
```

Templates: `llm` (empty LLM agent), `support`, `research`, `ops`, `triage` — see
[templates](../templates/README.md). Without `--template` you get a plain echo agent (no LLM).

## 2. Add your key and check the setup

```bash
cp .env.example .env
echo 'ANTHROPIC_API_KEY=sk-ant-...' >> .env    # or use an OpenAI-compatible/local model
cargo run -q -p agent -- check                 # typos, missing secrets, missing files
```

`check` lists every problem with a fix. Your editor autocompletes `config/agent.yaml` from
`config/agent.schema.json`.

## 3. Talk to it

```bash
cargo run -q -p agent -- dev                   # browser playground: http://127.0.0.1:8099
```

Chat as any user, approve tool calls with buttons, and watch each turn's model and tool calls
in the inspector. Edit `config/agent.yaml` or the files in `agent/assets/` and it restarts.
(`cargo run -q -p agent -- chat` does the same in the terminal.)

## 4. Make it yours

Change the behavior in config first (the `agent:` section): instructions, commands, knowledge,
`http_tools` for your APIs, who may use which tool, what needs approval. Rust goes in
`agent/src/lib.rs` when config isn't enough. Guide: [LLM agents](LLM.md).

With a coding assistant (Claude Code, OpenAI Codex), just ask — the repository ships skills
(`build-llm-agent`, `add-tool`, `add-eval`, `debug-agent`, ...) and the assistant checks its
work with `agent check` and the tests.

## 5. Test it

```bash
cargo test -p agent        # TestAgent tests and eval scenarios, with a mock model
```

Add a scenario in `agent/evals/` for every behavior you care about. `EVAL_LIVE=1` runs them
against the real model.

## 6. Put it in a chat

```bash
./deploy/dev.sh up         # local Matrix (Synapse + Element at http://localhost:8088)
./deploy/dev.sh agent      # run your agent there; DM it from Element as alice
```

For your own server: set `channels.matrix` (or `mattermost`, `nats`) in the config, the
password in `.env`, then `cargo run -q -p agent -- doctor` to check the login.

## 7. Deploy

`deploy/production/compose.yaml` runs the image with healthchecks and optional monitoring.
See [Deploying](DEPLOY.md).
